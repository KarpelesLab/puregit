//! Compare lock requests and the CLI with git-lfs over loopback.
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
            let data = responses.next().unwrap_or_else(|| "{}".into());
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
