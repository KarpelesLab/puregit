//! C adapters for the worktree, index and object database.
use super::*;
use crate::repository::identity::Role;
use crate::status::{ChangeKind, StatusOptions, UnmergedKind, UntrackedFiles};
use crate::walk::TreeVisit;
use core::ffi::c_void;

pub(super) fn operation(
    f: impl FnOnce() -> crate::Result<c_int> + core::panic::UnwindSafe,
) -> c_int {
    guard(|| match f() {
        Ok(status) => status,
        Err(e) => fail(
            match e {
                crate::Error::NotFound(_) => GIT_ENOTFOUND,
                crate::Error::InvalidOid(_) | crate::Error::UnexpectedType { .. } => GIT_EINVALID,
                _ => GIT_ERROR,
            },
            e.to_string(),
        ),
    })
}

/// Callback receiving a raw path, numeric mode, NUL-terminated hex id, index
/// stage (zero for tree entries), and user data. All data is borrowed.
pub type git_entry_cb =
    unsafe extern "C" fn(*const u8, usize, u32, *const c_char, u8, *mut c_void) -> c_int;

/// Callback receiving a raw path, two porcelain status bytes and user data.
pub type git_change_cb = unsafe extern "C" fn(*const u8, usize, u8, u8, *mut c_void) -> c_int;

/// Callback receiving NUL-terminated remote name and URL, and user data.
pub type git_remote_cb = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void) -> c_int;

/// Visits the immediate entries of a tree in Git order.
///
/// # Safety
/// Pass a live handle and a valid C string. The callback must accept the
/// payload and only borrow the supplied data during the call. It must not
/// free or mutate the repository, unwind or longjmp out of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_tree_foreach(
    repo: *const Repository,
    tree: *const c_char,
    cb: Option<git_entry_cb>,
    payload: *mut c_void,
) -> c_int {
    operation(|| {
        let (Some(repo), Some(tree), Some(cb)) =
            (unsafe { repo.as_ref() }, unsafe { cstr(tree) }, cb)
        else {
            return Ok(fail(
                GIT_EINVALID,
                "expected repository, tree id and callback",
            ));
        };
        let id = ObjectId::from_hex(repo.algo(), tree)?;
        let data = repo.history().read_typed(&id, ObjectType::Tree)?;
        for e in crate::object::Tree::parse(repo.algo(), &data)?.entries {
            let oid = CString::new(e.id.to_hex()).unwrap();
            let code = unsafe {
                cb(
                    e.name.as_ptr(),
                    e.name.len(),
                    crate::repository::mode_bits(e.mode),
                    oid.as_ptr(),
                    0,
                    payload,
                )
            };
            if code != 0 {
                return Ok(code);
            }
        }
        Ok(GIT_OK)
    })
}

/// Visits all index entries, including each stage of unresolved paths.
///
/// # Safety
/// Handle and callback must satisfy the requirements of [`git_tree_foreach`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_index_foreach(
    repo: *const Repository,
    cb: Option<git_entry_cb>,
    payload: *mut c_void,
) -> c_int {
    operation(|| {
        let (Some(repo), Some(cb)) = (unsafe { repo.as_ref() }, cb) else {
            return Ok(fail(GIT_EINVALID, "expected repository and callback"));
        };
        for e in repo.index()?.entries {
            let oid = CString::new(e.id.to_hex()).unwrap();
            let code = unsafe {
                cb(
                    e.path.as_ptr(),
                    e.path.len(),
                    e.mode,
                    oid.as_ptr(),
                    e.stage,
                    payload,
                )
            };
            if code != 0 {
                return Ok(code);
            }
        }
        Ok(GIT_OK)
    })
}

/// Visits changed paths in two trees. NULL denotes an empty side. The first
/// status byte is A, M or D and the second is a space.
///
/// # Safety
/// As for [`git_tree_foreach`]. Non-null ids must be valid C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_diff_tree_to_tree(
    repo: *const Repository,
    old: *const c_char,
    new: *const c_char,
    cb: Option<git_change_cb>,
    payload: *mut c_void,
) -> c_int {
    operation(|| {
        let (Some(repo), Some(cb)) = (unsafe { repo.as_ref() }, cb) else {
            return Ok(fail(GIT_EINVALID, "expected repository and callback"));
        };
        let parse = |p: *const c_char| {
            if p.is_null() {
                return Ok(None);
            }
            ObjectId::from_hex(repo.algo(), unsafe { cstr(p) }.unwrap_or_default()).map(Some)
        };
        let mut code = GIT_OK;
        crate::walk::visit_tree_changes(
            repo.history(),
            parse(old)?,
            parse(new)?,
            |path, old, new| {
                if old.or(new).is_some_and(|(mode, _)| mode.is_tree()) {
                    return TreeVisit::Descend;
                }
                let x = match (old, new) {
                    (None, _) => b'A',
                    (_, None) => b'D',
                    _ => b'M',
                };
                code = unsafe { cb(path.as_ptr(), path.len(), x, b' ', payload) };
                if code == 0 {
                    TreeVisit::Skip
                } else {
                    TreeVisit::Stop
                }
            },
        )?;
        Ok(code)
    })
}

/// Visits staged and unstaged changes (XY), conflicts and untracked files.
/// Renames appear as separate deletion and addition records. A deleted path
/// recreated in the worktree is also emitted as untracked.
///
/// # Safety
/// Handle and callback must satisfy the requirements of [`git_tree_foreach`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_status_foreach(
    repo: *const Repository,
    cb: Option<git_change_cb>,
    payload: *mut c_void,
) -> c_int {
    operation(|| {
        let (Some(repo), Some(cb)) = (unsafe { repo.as_ref() }, cb) else {
            return Ok(fail(GIT_EINVALID, "expected repository and callback"));
        };
        let opts = StatusOptions::new()
            .with_renames(None)
            .with_untracked(UntrackedFiles::All);
        let status = crate::status::status_with(repo, &opts)?;
        let mut paths = std::collections::BTreeMap::new();
        for (column, changes) in [status.staged, status.unstaged].into_iter().enumerate() {
            for e in changes {
                paths.entry(e.path).or_insert(*b"  ")[column] = match e.kind {
                    ChangeKind::Added => b'A',
                    ChangeKind::Modified => b'M',
                    ChangeKind::Deleted => b'D',
                    ChangeKind::TypeChanged => b'T',
                    ChangeKind::Renamed => b'R',
                };
            }
        }
        for e in status.unmerged {
            paths.insert(
                e.path,
                *match e.kind {
                    UnmergedKind::BothDeleted => b"DD",
                    UnmergedKind::AddedByUs => b"AU",
                    UnmergedKind::DeletedByThem => b"UD",
                    UnmergedKind::AddedByThem => b"UA",
                    UnmergedKind::DeletedByUs => b"DU",
                    UnmergedKind::BothAdded => b"AA",
                    UnmergedKind::BothModified => b"UU",
                },
            );
        }
        for (path, [x, y]) in paths
            .into_iter()
            .chain(status.untracked.into_iter().map(|p| (p, *b"??")))
        {
            let code = unsafe { cb(path.as_ptr(), path.len(), x, y, payload) };
            if code != 0 {
                return Ok(code);
            }
        }
        Ok(GIT_OK)
    })
}

/// Visits configured remotes with fetch URLs.
///
/// # Safety
/// Handle and callback must satisfy the requirements of [`git_tree_foreach`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_remote_foreach(
    repo: *const Repository,
    cb: Option<git_remote_cb>,
    payload: *mut c_void,
) -> c_int {
    operation(|| {
        let (Some(repo), Some(cb)) = (unsafe { repo.as_ref() }, cb) else {
            return Ok(fail(GIT_EINVALID, "expected repository and callback"));
        };
        let config = repo.effective_config()?;
        for name in config.subsections("remote") {
            let Some(url) = config.get("remote", Some(name), "url") else {
                continue;
            };
            let (Ok(name), Ok(url)) = (CString::new(name), CString::new(url)) else {
                return Ok(fail(GIT_EINVALID, "NUL in remote name or URL"));
            };
            let code = unsafe { cb(name.as_ptr(), url.as_ptr(), payload) };
            if code != 0 {
                return Ok(code);
            }
        }
        Ok(GIT_OK)
    })
}

// Validate the output *before* touching refs, objects or the index.
// Safety: the caller guarantees a live repository and writable buffer.
unsafe fn write_result(
    buf: *mut c_char,
    len: usize,
    repo: *mut Repository,
    f: impl FnOnce(&Repository) -> crate::Result<ObjectId> + core::panic::UnwindSafe,
) -> c_int {
    operation(|| {
        let Some(repo) = (unsafe { repo.as_ref() }) else {
            return Ok(fail(GIT_EINVALID, "repository is null"));
        };
        if buf.is_null() || len <= repo.algo().hex_len() {
            return Ok(fail(
                GIT_EINVALID,
                "object id output buffer missing or too small",
            ));
        }
        let id = f(repo)?;
        Ok(unsafe { write_hex(buf, len, &id.to_hex()) })
    })
}

/// Stores a blob and returns its hex id.
///
/// # Safety
/// Pass a live handle, `len` writable output bytes, and `size` readable data
/// bytes. The buffers must not overlap. Empty data may be NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_blob_create_from_buffer(
    buf: *mut c_char,
    len: usize,
    repo: *mut Repository,
    data: *const u8,
    size: usize,
) -> c_int {
    if size > isize::MAX as usize || (size > 0 && data.is_null()) {
        return fail(GIT_EINVALID, "invalid blob buffer");
    }
    let bytes = if size == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(data, size) }
    };
    unsafe { write_result(buf, len, repo, |r| r.write_object(ObjectType::Blob, bytes)) }
}

/// Stages a worktree file and returns its hex id.
///
/// # Safety
/// Pass a live handle, `len` writable bytes and a separate NUL-terminated
/// repository-relative path. Path bytes need not be UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_index_add_bypath(
    buf: *mut c_char,
    len: usize,
    repo: *mut Repository,
    path: *const c_char,
) -> c_int {
    if path.is_null() {
        return fail(GIT_EINVALID, "path is null");
    }
    let path = unsafe { CStr::from_ptr(path) }.to_bytes();
    if !crate::index::is_safe_index_path(path) {
        return fail(GIT_EINVALID, "invalid index path");
    }
    unsafe { write_result(buf, len, repo, |r| r.add_path_bytes(path)) }
}

/// Writes the index as a tree and returns its hex id.
///
/// # Safety
/// Pass a live handle and `len` writable output bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_index_write_tree(
    buf: *mut c_char,
    len: usize,
    repo: *mut Repository,
) -> c_int {
    unsafe {
        write_result(buf, len, repo, |r| {
            crate::tree_builder::write_tree_from_index(r.objects(), &r.index()?)
        })
    }
}

/// Commits the index to HEAD with configured author and committer identities.
///
/// # Safety
/// Pass a live handle, `len` writable bytes and a separate NUL-terminated message.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_commit_index(
    buf: *mut c_char,
    len: usize,
    repo: *mut Repository,
    message: *const c_char,
) -> c_int {
    if message.is_null() {
        return fail(GIT_EINVALID, "message is null");
    }
    let message = unsafe { CStr::from_ptr(message) }.to_bytes();
    unsafe {
        write_result(buf, len, repo, |r| {
            r.commit(
                message,
                r.identity(Role::Author)?.signature,
                r.identity(Role::Committer)?.signature,
            )
        })
    }
}
