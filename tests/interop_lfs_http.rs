//! Exercise LFS transfers and compare locking with git-lfs over loopback.
#![cfg(all(feature = "client", feature = "http"))]
#[path = "interop_cli_support/mod.rs"]
mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use support::{Ctx, Tool, write};

const LOCK: &str = r#"{"id":"15","path":"asset file","owner":{"name":"A U Thor"},"locked_at":"2026-01-01T00:00:00Z"}"#;

fn run(
    c: &Ctx,
    tool: Tool,
    args: &[&str],
    responses: Vec<String>,
) -> (support::Out, Vec<(String, String)>) {
    let dir = c.fixture();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let remote = format!("http://{}/project", listener.local_addr().unwrap());
    c.git_ok(dir, &["config", "remote.origin.url", &remote]);
    if args.first() == Some(&"push") {
        c.git_ok(dir, &["config", "lfs.url", &remote]);
    }
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let worker = std::thread::spawn(move || {
        let mut requests = Vec::new();
        let mut responses = responses.into_iter();
        while !stop.load(Ordering::Relaxed) {
            let (mut connection, _) = match listener.accept() {
                Ok(socket) => socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("{error}"),
            };
            connection.set_nonblocking(false).unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut input = BufReader::new(&connection);
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            let command = line
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            let mut len = 0;
            loop {
                line.clear();
                assert_ne!(input.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(length) = line.to_lowercase().strip_prefix("content-length:") {
                    len = length.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            input.read_exact(&mut body).unwrap();
            let status = if command.ends_with("/locks") && command.starts_with("POST ") {
                "201 Created"
            } else {
                "200 OK"
            };
            requests.push((command, String::from_utf8(body).unwrap()));
            let data = responses
                .next()
                .unwrap_or_else(|| "{}".into())
                .replace("@BASE@", &remote);
            write!(connection,"HTTP/1.1 {status}\r\nContent-Type: application/vnd.git-lfs+json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{data}",data.len()).unwrap();
        }
        requests
    });
    let out = c.run_full(
        tool,
        dir,
        args,
        None,
        &[("NO_PROXY", "*"), ("no_proxy", "*")],
    );
    done.store(true, Ordering::Relaxed);
    (out, worker.join().unwrap())
}

#[test]
fn create_verify_list_and_release() {
    let Some(c) = Ctx::new("lock-api") else {
        return;
    };
    let dir = c.fixture();
    write(dir, "asset file", "x");
    write(dir, ".gitattributes", "\"asset file\" lockable\n");
    c.git_ok(dir, &["add", "."]);
    c.git_ok(dir, &["commit", "-qm", "prepare"]);
    let compare = c.git(dir, &["lfs", "version"]).ok();
    let one = format!("{{\"lock\":{LOCK}}}");
    let list = format!("{{\"locks\":[{LOCK}]}}");
    let verify = format!("{{\"ours\":[{LOCK}],\"theirs\":[]}}");
    for (args, replies) in [
        (&["lfs", "lock", "asset file"][..], vec![one.clone()]),
        (&["lfs", "lock", "--json", "asset file"], vec![one.clone()]),
        (
            &["lfs", "locks", "--path=asset file", "--limit=1"],
            vec![list.clone()],
        ),
        (&["lfs", "locks", "--json"], vec![list.clone()]),
        (&["lfs", "locks", "--verify"], vec![verify.clone()]),
        (&["lfs", "locks", "--verify", "--json"], vec![verify]),
        (
            &["lfs", "unlock", "asset file"],
            vec![list.clone(), one.clone()],
        ),
        (
            &["lfs", "unlock", "--json", "--force", "--id=15"],
            vec![list, one],
        ),
    ] {
        let (actual, requests) = run(&c, Tool::Pure, args, replies.clone());
        assert!(actual.ok(), "{args:?} {}", actual.err());
        assert_eq!(requests.len(), replies.len());
        assert!(
            requests
                .iter()
                .all(|(r, _)| r.contains("/project.git/info/lfs/locks"))
        );
        if compare {
            let (git, reference) = run(&c, Tool::Git, args, replies);
            support::assert_same(args, &git, &actual);
            assert_eq!(reference, requests, "{args:?}");
        }
    }
}

#[test]
fn pagination_and_unambiguous_unlock() {
    let Some(c) = Ctx::new("lock-pages") else {
        return;
    };
    let page = format!("{{\"locks\":[{LOCK}],\"next_cursor\":\"one / two\"}}");
    let another = LOCK.replace("\"15\"", "\"16\"");
    let end = format!("{{\"locks\":[{another}]}}");
    let (out, requests) = run(
        &c,
        Tool::Pure,
        &["lfs", "locks", "--json"],
        vec![page.clone(), end.clone()],
    );
    assert!(out.ok(), "{}", out.err());
    assert_eq!(out.out(), format!("[{LOCK},{another}]\n"));
    assert!(requests[1].0.contains("cursor=one+%2F+two"));
    for replies in [
        vec![page.clone(), end],
        vec![page.clone(), page],
        vec!["{\"locks\":[]}".into()],
    ] {
        let (out, requests) = run(&c, Tool::Pure, &["lfs", "unlock", "asset file"], replies);
        assert!(!out.ok());
        assert!(requests.iter().all(|(cmd, _)| cmd.starts_with("GET ")));
    }
}

#[test]
fn fetch_streams_verified_batches_without_changing_the_checkout() {
    use puregit::lfs::{
        Pointer,
        batch::{self, Action, ObjectResult},
    };
    let Some(c) = Ctx::new("lfs-fetch") else {
        return;
    };
    let dir = c.fixture();
    write(dir, ".gitattributes", "*.bin filter=lfs\n");
    let mut data = ["abc\n".repeat(50000), "other".into()]
        .map(|body| (Pointer::for_content(body.as_bytes()), body));
    data.sort_by(|a, b| a.0.oid.cmp(&b.0.oid));
    let [(first, first_data), (second, second_data)] = &data;
    for (path, pointer) in [("a.bin", first), ("same.bin", first), ("other.bin", second)] {
        write(dir, path, &String::from_utf8(pointer.serialize()).unwrap());
    }
    c.git_ok(dir, &["add", "."]);
    c.git_ok(dir, &["commit", "-qm", "pointers"]);
    write(dir, "a.bin", "local edit");
    let action = |ptr: &Pointer| ObjectResult {
        oid: ptr.oid.clone(),
        size: ptr.size,
        error: None,
        upload: None,
        download: Some(Action {
            href: format!("@BASE@/download/{}", ptr.oid),
            headers: vec![],
        }),
    };
    let reply = batch::build_response(&[action(second), action(first)]);
    let args = &["lfs", "fetch", "origin", "HEAD", "HEAD"];
    let path = dir
        .join(".git/lfs/objects")
        .join(first.storage_path().unwrap());
    for bad in ["too short".into(), "x".repeat(first_data.len())] {
        let (out, _) = run(&c, Tool::Pure, args, vec![reply.clone(), bad]);
        assert!(!out.ok());
        assert!(!path.exists() && !path.with_extension("lock").exists());
    }
    let (out, requests) = run(
        &c,
        Tool::Pure,
        args,
        vec![reply.clone(), first_data.clone(), second_data.clone()],
    );
    assert!(out.ok(), "{}", out.err());
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].0, "POST /project.git/info/lfs/objects/batch");
    assert_eq!(
        batch::parse_request(&requests[0].1).unwrap().1,
        [first.clone(), second.clone()]
    );
    assert_eq!(std::fs::read(path).unwrap(), first_data.as_bytes());
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"local edit");
    assert_eq!(
        std::fs::read(dir.join("other.bin")).unwrap(),
        second.serialize()
    );
    let (out, requests) = run(&c, Tool::Pure, args, Vec::new());
    assert!(out.ok() && requests.is_empty());
    c.pure_ok(dir, &["lfs", "checkout", "other.bin"]);
    assert_eq!(
        std::fs::read(dir.join("other.bin")).unwrap(),
        second_data.as_bytes()
    );
    std::fs::remove_dir_all(dir.join(".git/lfs/objects")).unwrap();
    std::fs::write(dir.join("other.bin"), second.serialize()).unwrap();
    let (out, requests) = run(
        &c,
        Tool::Pure,
        &["lfs", "pull"],
        vec![reply, first_data.clone(), second_data.clone()],
    );
    assert!(out.ok(), "{}", out.err());
    assert_eq!(requests.len(), 3);
    assert_eq!(
        batch::parse_request(&requests[0].1).unwrap().1,
        [first.clone(), second.clone()]
    );
    assert_eq!(
        std::fs::read(dir.join("same.bin")).unwrap(),
        first_data.as_bytes()
    );
    assert_eq!(
        std::fs::read(dir.join("other.bin")).unwrap(),
        second_data.as_bytes()
    );
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"local edit");
}

#[test]
fn push_verifies_the_outgoing_commits_before_updating_refs() {
    let Some(c) = Ctx::new("push-locks") else {
        return;
    };
    let dir = c.fixture();
    let target = c.dir("target.git");
    c.git_ok(&target, &["init", "--bare", "-q"]);
    c.git_ok(dir, &["remote", "add", "origin", target.to_str().unwrap()]);
    c.git_ok(
        dir,
        &["config", "remote.origin.pushurl", target.to_str().unwrap()],
    );
    c.git_ok(dir, &["push", "origin", "main"]);
    let head = || c.git_ok(&target, &["rev-parse", "refs/heads/main"]);
    let initial = head();
    let commit = |name, data| {
        write(dir, name, data);
        c.git_ok(dir, &["add", name]);
        c.git_ok(dir, &["commit", "-qm", name]);
    };
    commit("dir/locked", "content");
    // The change to the locked path is in an intermediate commit.
    commit("unrelated", "more");
    let lock = LOCK.replace("asset file", "dir/locked");
    let theirs = format!(r#"{{"ours":[],"theirs":[{lock}]}}"#);
    let ours = format!(r#"{{"ours":[{lock}],"theirs":[]}}"#);
    let args = ["push", "origin", "main"];
    c.git_ok(dir, &["config", "lfs.locksverify", "true"]);
    let (result, requests) = run(
        &c,
        Tool::Pure,
        &args,
        vec![
            r#"{"ours":[],"theirs":[],"next_cursor":"continue"}"#.into(),
            theirs.clone(),
        ],
    );
    assert!(!result.ok());
    assert!(result.err().contains("dir/locked"), "{}", result.err());
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, "POST /project/locks/verify");
    assert!(requests[0].1.contains("refs/heads/main"));
    assert!(requests[1].1.contains("continue"));
    assert_eq!(head(), initial);
    let (result, _) = run(&c, Tool::Pure, &args, vec!["{}".into()]);
    assert!(!result.ok());
    assert_eq!(head(), initial);
    let (result, _) = run(&c, Tool::Pure, &args, vec![ours]);
    assert!(result.ok(), "{}", result.err());
    assert_ne!(head(), initial);
    // Locks on pre-existing unchanged content do not reject further pushes.
    commit("unrelated", "other");
    let (result, _) = run(&c, Tool::Pure, &args, vec![theirs.clone()]);
    assert!(result.ok(), "{}", result.err());
    c.git_ok(dir, &["config", "--unset", "lfs.locksverify"]);
    commit("dir/locked", "warn");
    let (result, _) = run(&c, Tool::Pure, &args, vec![theirs]);
    assert!(
        result.ok() && result.err().contains("warning:"),
        "{}",
        result.err()
    );
    for (verify, args) in [
        ("false", &args[..]),
        ("true", &["push", "--no-verify", "origin", "main"]),
    ] {
        commit("dir/locked", verify);
        c.git_ok(dir, &["config", "lfs.locksverify", verify]);
        let (result, requests) = run(&c, Tool::Pure, args, vec![]);
        assert!(result.ok(), "{}", result.err());
        assert!(requests.is_empty());
        assert_eq!(head(), c.git_ok(dir, &["rev-parse", "HEAD"]));
    }
}

#[test]
fn lfs_push_selects_outgoing_history_and_explicit_objects() {
    use puregit::lfs::Pointer;
    let Some(c) = Ctx::new("lfs-push-selection") else {
        return;
    };
    let dir = c.fixture();
    c.git_ok(dir, &["remote", "add", "origin", "http://127.0.0.1:1/test"]);
    c.git_ok(dir, &["config", "lfs.locksverify", "false"]);
    let old = Pointer::for_content(b"one");
    let new = Pointer::for_content(b"two");
    for (pointer, body) in [(&old, "one"), (&new, "two")] {
        write(
            dir,
            "dir/a.bin",
            &String::from_utf8(pointer.serialize()).unwrap(),
        );
        write(
            dir,
            &format!(".git/lfs/objects/{}", pointer.storage_path().unwrap()),
            body,
        );
        c.git_ok(dir, &["add", "dir/a.bin"]);
        c.git_ok(dir, &["commit", "-qm", body]);
    }
    c.git_ok(dir, &["tag", "-am", "nested", "latest"]);
    c.git_ok(dir, &["update-ref", "refs/remotes/origin/main", "HEAD^"]);
    let compare = c.git(dir, &["lfs", "version"]).ok();
    let newest = format!("push {} => dir/a.bin\n", new.oid);
    let both = format!("{newest}push {} => dir/a.bin\n", old.oid);
    for (args, expected) in [
        (
            &["lfs", "push", "--dry-run", "origin", "HEAD", "HEAD"][..],
            newest.as_str(),
        ),
        (&["lfs", "push", "--dry-run", "origin", "latest"], &newest),
        (&["lfs", "push", "--dry-run", "origin", "HEAD^"], ""),
        (
            &["lfs", "push", "--dry-run", "--all", "origin", "main"],
            &both,
        ),
        (&["lfs", "push", "--dry-run", "--all", "origin"], &both),
    ] {
        let out = c.pure(dir, args);
        assert!(out.ok(), "{}", out.err());
        assert_eq!(out.out(), expected);
        if compare {
            support::assert_same(args, &c.git(dir, args), &out);
        }
    }
    let args = &[
        "lfs",
        "push",
        "--dry-run",
        "--object-id",
        "origin",
        &new.oid,
    ];
    let out = c.pure(dir, args);
    assert!(out.ok(), "{}", out.err());
    assert!(out.out().starts_with(&format!("push {} => ", new.oid)));
    if compare && !cfg!(windows) {
        support::assert_same(args, &c.git(dir, args), &out);
    }
    let args = &["lfs", "push", "--dry-run", "--stdin", "origin"];
    let out = c.run_full(Tool::Pure, dir, args, Some(b"main\nmain\n"), &[]);
    assert_eq!(out.out(), newest);
    assert_eq!(c.pure(dir, &["lfs", "push", "origin"]).code, 1);
    assert!(
        !c.pure(dir, &["lfs", "push", "--object-id", "origin", "../data"])
            .ok()
    );
}

#[test]
fn lfs_push_checks_content_and_verifies_uploads() {
    use puregit::lfs::{
        Pointer,
        batch::{self, Operation},
    };
    let Some(c) = Ctx::new("lfs-push-transfer") else {
        return;
    };
    let dir = c.fixture();
    let body = "binary\0\n".repeat(160000);
    let pointer = Pointer::for_content(body.as_bytes());
    let path = format!(".git/lfs/objects/{}", pointer.storage_path().unwrap());
    write(
        dir,
        "asset",
        &String::from_utf8(pointer.serialize()).unwrap(),
    );
    c.git_ok(dir, &["add", "asset"]);
    c.git_ok(dir, &["commit", "-qm", "asset"]);
    c.git_ok(dir, &["config", "lfs.locksverify", "false"]);
    let args = &["lfs", "push", "origin", "HEAD"];
    let fields = format!(r#""oid":"{}","size":{}"#, pointer.oid, pointer.size);
    let present = format!(r#"{{"objects":[{{{fields}}}]}}"#);
    let actions = r#""upload":{"href":"@BASE@/put"},"verify":{"href":"@BASE@/check"}"#;
    let object = format!(r#"{{{fields},"actions":{{{actions}}}}}"#);
    let upload = format!(r#"{{"objects":[{object}]}}"#);
    let (out, requests) = run(&c, Tool::Pure, args, vec![present]);
    assert!(out.ok(), "{}", out.err());
    assert_eq!(requests.len(), 1);
    for invalid in [
        r#"{"objects":[]}"#.into(),
        format!(r#"{{"objects":[{object},{object}]}}"#),
        format!(r#"{{"objects":[{{{fields},"error":{{"code":403}}}}]}}"#),
        upload.replace("@BASE@/check", "https://example.invalid/check"),
        upload.replace("\"upload\":{\"href\":\"@BASE@/put\"}", "\"upload\":{}"),
        upload.replace(&pointer.size.to_string(), "5"),
    ] {
        write(dir, &path, &body);
        let (out, requests) = run(&c, Tool::Pure, args, vec![invalid]);
        assert!(!out.ok());
        assert_eq!(requests.len(), 1);
    }
    for bad in [
        "x".repeat(body.len()),
        "short".into(),
        format!("{body}extra"),
    ] {
        write(dir, &path, &bad);
        let (out, requests) = run(&c, Tool::Pure, args, vec![upload.clone()]);
        assert!(!out.ok());
        assert_eq!(requests.len(), 1);
    }
    write(dir, &path, &body);
    write(dir, "asset", "local edits");
    let (out, requests) = run(&c, Tool::Pure, args, vec![upload, "".into(), "".into()]);
    assert!(out.ok(), "{}", out.err());
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].0, "POST /project.git/info/lfs/objects/batch");
    assert_eq!(
        batch::parse_request(&requests[0].1).unwrap(),
        (Operation::Upload, vec![pointer])
    );
    assert_eq!(requests[1], ("PUT /project/put".into(), body));
    assert_eq!(
        requests[2],
        ("POST /project/check".into(), format!("{{{fields}}}"))
    );
    assert_eq!(std::fs::read(dir.join("asset")).unwrap(), b"local edits");
}
