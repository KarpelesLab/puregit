//! Exercise the public C signatures from Rust, with Git as the oracle.
#![cfg(feature = "ffi")]
#[path = "interop_git_disk_support/mod.rs"]
mod support;
use puregit::{HashAlgo, Repository, ffi::*};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use support::{Git, TempDir};

struct Handle(*mut Repository);
impl Drop for Handle {
    fn drop(&mut self) {
        // Each successful init allocates one owned handle.
        unsafe { git_repository_free(self.0) }
    }
}
fn init(path: &std::path::Path, bare: bool) -> Handle {
    let mut repo = ptr::null_mut();
    let path = CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(
        unsafe { git_repository_init(&mut repo, path.as_ptr(), bare.into()) },
        0
    );
    Handle(repo)
}

// All callbacks below copy their borrowed inputs into the Vec supplied as payload.
unsafe extern "C" fn entry(
    p: *const u8,
    n: usize,
    mode: u32,
    id: *const c_char,
    stage: u8,
    data: *mut c_void,
) -> c_int {
    let out = unsafe { &mut *data.cast::<Vec<u8>>() };
    let id = unsafe { CStr::from_ptr(id) }.to_string_lossy();
    out.extend(format!("{mode:06o} {id} {stage}\t").bytes());
    out.extend(unsafe { std::slice::from_raw_parts(p, n) });
    out.push(0);
    0
}
unsafe extern "C" fn change(p: *const u8, n: usize, x: u8, y: u8, data: *mut c_void) -> c_int {
    let out = unsafe { &mut *data.cast::<Vec<u8>>() };
    out.extend([x, y, b' ']);
    out.extend(unsafe { std::slice::from_raw_parts(p, n) });
    out.push(0);
    0
}
unsafe extern "C" fn remote(name: *const c_char, url: *const c_char, data: *mut c_void) -> c_int {
    let out = unsafe { &mut *data.cast::<Vec<u8>>() };
    out.extend(unsafe { CStr::from_ptr(name) }.to_bytes());
    out.push(b' ');
    out.extend(unsafe { CStr::from_ptr(url) }.to_bytes());
    42
}

#[test]
fn writes_and_visitors() {
    require_git!();
    for algo in [HashAlgo::Sha1, HashAlgo::Sha256] {
        let tmp = TempDir::new("ffi");
        let git = Git::new(&tmp);
        let dir = tmp.join("src");
        git.init(&dir, algo);
        git.run(&dir, &["config", "user.name", "Test"]);
        git.run(&dir, &["config", "user.email", "test@example.org"]);
        git.run(&dir, &["remote", "add", "one", "../other"]);
        git.run(&dir, &["remote", "add", "two", "../another"]);
        let handle = init(&dir, false);
        let repo = handle.0;
        let mut buf = [0 as c_char; 65];
        let mut tree = [0 as c_char; 65];
        let mut out = Vec::<u8>::new();
        let data = ptr::from_mut(&mut out).cast();
        let bytes = b"test\0binary";
        std::fs::write(dir.join("test"), bytes).unwrap();
        // Buffers and handles stay live for each call. A rejected output
        // size must neither write the index nor publish a new commit.
        unsafe {
            assert_eq!(git_remote_foreach(repo, Some(remote), data), 42);
            assert_eq!(out, b"one ../other");
            out.clear();
            assert_eq!(
                git_index_add_bypath(buf.as_mut_ptr(), algo.hex_len(), repo, c"test".as_ptr()),
                GIT_EINVALID
            );
            assert!(git.run(&dir, &["ls-files"]).is_empty());
            assert_eq!(
                git_index_add_bypath(buf.as_mut_ptr(), 65, repo, c"../bad".as_ptr()),
                GIT_EINVALID
            );
            assert_eq!(
                git_blob_create_from_buffer(
                    buf.as_mut_ptr(),
                    65,
                    repo,
                    bytes.as_ptr(),
                    bytes.len()
                ),
                0
            );
            let blob = CStr::from_ptr(buf.as_ptr()).to_owned();
            assert_eq!(
                git.run(&dir, &["cat-file", "blob", blob.to_str().unwrap()]),
                bytes
            );
            assert_eq!(
                git_index_add_bypath(buf.as_mut_ptr(), 65, repo, c"test".as_ptr()),
                0
            );
            assert_eq!(CStr::from_ptr(buf.as_ptr()), blob.as_c_str());
            assert_eq!(git_index_write_tree(tree.as_mut_ptr(), 65, repo), 0);
            assert_eq!(
                CStr::from_ptr(tree.as_ptr()).to_str().unwrap(),
                git.line(&dir, &["write-tree"])
            );
            let expected = git.run(&dir, &["ls-files", "-sz"]);
            assert_eq!(git_index_foreach(repo, Some(entry), data), 0);
            assert_eq!(out, expected);
            out.clear();
            assert_eq!(git_tree_foreach(repo, tree.as_ptr(), Some(entry), data), 0);
            assert_eq!(out, expected);
            out.clear();
            assert_eq!(
                git_diff_tree_to_tree(repo, ptr::null(), tree.as_ptr(), Some(change), data),
                0
            );
            assert_eq!(out, b"A  test\0");
            out.clear();
            std::fs::write(dir.join("test"), b"new content").unwrap();
            std::fs::write(dir.join("other"), b"more").unwrap();
            assert_eq!(git_status_foreach(repo, Some(change), data), 0);
            assert_eq!(out, git.run(&dir, &["status", "--porcelain", "-zuall"]));
            assert_eq!(
                git_commit_index(buf.as_mut_ptr(), 1, repo, c"msg\n".as_ptr()),
                GIT_EINVALID
            );
            assert!(
                !git.output(&dir, &["rev-parse", "--verify", "HEAD"])
                    .status
                    .success()
            );
            assert_eq!(
                git_commit_index(buf.as_mut_ptr(), 65, repo, c"msg\n".as_ptr()),
                0
            );
            assert_eq!(
                CStr::from_ptr(buf.as_ptr()).to_str().unwrap(),
                git.line(&dir, &["rev-parse", "HEAD"])
            );
        }
        git.assert_fsck_clean(&dir);
    }
}

#[cfg(feature = "client")]
#[test]
fn local_transfers_respect_branch_tips() {
    require_git!();
    let tmp = TempDir::new("ffi-remote");
    let git = Git::new(&tmp);
    let dir = tmp.join("src");
    let bare = tmp.join("bare");
    let dst = tmp.join("dst");
    let a = init(&dir, false);
    let b = init(&bare, true);
    let c = init(&dst, false);
    std::fs::write(dir.join("one"), "one").unwrap();
    let first = git.commit_all(&dir, "one");
    let name = c"refs/heads/main".as_ptr();
    unsafe {
        assert_eq!(git_remote_push_local(a.0, b.0, name, name), 0);
        assert_eq!(git.line(&bare, &["rev-parse", "HEAD"]), first);
        assert_eq!(
            git_remote_fetch_local(c.0, b.0, c"../bad".as_ptr()),
            GIT_EINVALID
        );
        assert_eq!(git_remote_fetch_local(c.0, b.0, c"origin".as_ptr()), 0);
        assert_eq!(
            git.line(&dst, &["rev-parse", "refs/remotes/origin/main"]),
            first
        );
        std::fs::write(dir.join("two"), "two").unwrap();
        let second = git.commit_all(&dir, "two");
        assert_eq!(git_remote_push_local(a.0, b.0, name, name), 0);
        git.run(&dir, &["reset", "--soft", &first]);
        assert_eq!(git_remote_push_local(a.0, b.0, name, name), GIT_ERROR);
        assert_eq!(git.line(&bare, &["rev-parse", "HEAD"]), second);
        git.assert_fsck_clean(&bare);
    }
}
