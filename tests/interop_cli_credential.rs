//! Git credential protocol tests use only synthetic records, isolated
//! configuration and helpers created in a disposable directory.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::{Ctx, Tool, assert_same};

#[test]
fn credential_input_and_url_decoding() {
    let Some(c) = Ctx::new("cred-input") else {
        return;
    };
    let d = c.dir("empty");
    let args = ["credential", "fill"];
    for input in [
        "url=https://u%20s:p%3Dword@example.invalid:443/a%20b/\n\n",
        "protocol=https\nhost=demo.invalid\nusername=test\npassword=demo\npassword_expiry_utc=4000000000\noauth_refresh_token=example\n\n",
        "protocol=ssh\r\nhost=host.invalid\r\nusername=example\r\npassword=abc=def\r\n\r\nignored\n",
    ] {
        let (git, pure) = c.both_stdin(&d, &d, &args, input.as_bytes());
        assert!(git.ok(), "{}", git.err());
        assert_same(&args, &git, &pure);
    }
    for input in [
        "url=https://u:dummy@test.invalid%0apath=x/\n",
        "host=x\n",
        "protocol=https\n",
        "broken=dummy\rdata\n",
    ] {
        let result = c.run_full(Tool::Pure, &d, &args, Some(input.as_bytes()), &[]);
        assert!(!result.ok());
        assert!(result.stdout.is_empty() && !result.err().contains("dummy"));
    }
}

#[cfg(unix)]
#[test]
fn ordered_helpers_reset_scope_and_receive_the_same_records() {
    use support::{set_exec, write};
    let Some(c) = Ctx::new("cred-helper") else {
        return;
    };
    let (g, p) = c.pair("helpers");
    let helper = c.root().join("helper");
    write(
        c.root(),
        "helper",
        r#"#!/bin/sh
echo "$1 $2" >>requests
cat >>requests
if test "$2" = get; then
  case "$1" in
    first) echo username=demo ;;
    second) echo password=example ;;
  esac
fi
"#,
    );
    set_exec(&helper);
    for dir in [&g, &p] {
        for value in [
            "!echo unexpected",
            "",
            &format!("{} first", helper.display()),
        ] {
            c.git_ok(dir, &["config", "--add", "credential.helper", value]);
        }
        c.git_ok(
            dir,
            &[
                "config",
                "credential.https://example.invalid/path.helper",
                &format!("{} second", helper.display()),
            ],
        );
        c.git_ok(
            dir,
            &[
                "config",
                "credential.https://example.invalid/path.useHttpPath",
                "true",
            ],
        );
        c.git_ok(
            dir,
            &[
                "config",
                "credential.https://example.invalid/other.helper",
                "false",
            ],
        );
    }
    for (action, input) in [
        ("fill", "url=https://example.invalid/path/repo\n\n"),
        (
            "approve",
            "url=https://demo:example@example.invalid/path/repo\n\n",
        ),
        ("reject", "url=https://demo@example.invalid/path/repo\n\n"),
    ] {
        let args = ["credential", action];
        let (git, pure) = c.both_stdin(&g, &p, &args, input.as_bytes());
        assert!(git.ok(), "{}", git.err());
        assert_same(&args, &git, &pure);
        let requests =
            |dir: &std::path::Path| std::fs::read_to_string(dir.join("requests")).unwrap();
        assert_eq!(requests(&g), requests(&p));
        assert!(requests(&p).contains("path=path/repo"));
    }
}

#[cfg(unix)]
#[test]
fn shell_helpers_and_capability_negotiation() {
    let Some(c) = Ctx::new("cred-shell") else {
        return;
    };
    let d = c.dir("outside");
    let caps = ["credential", "capability"];
    let modern = c.git(&d, &caps).ok();
    if modern {
        c.same(&d, &d, &caps);
    }
    for (mode, output) in [
        ("", "echo username=test; echo password=demo"),
        (
            "state",
            "echo 'capability[]=state'; echo 'state[]=abc'; echo username=test; echo password=demo",
        ),
        (
            "authtype",
            "echo 'capability[]=authtype'; echo authtype=Bearer; echo credential=test",
        ),
    ] {
        if !modern && !mode.is_empty() {
            continue;
        }
        let script = format!("credential.helper=!f() {{ cat >/dev/null; {output}; }}; f");
        let args = ["-c", &script, "credential", "fill"];
        let input = format!("url=https://example.invalid/p\ncapability[]={mode}\n\n");
        let (git, pure) = c.both_stdin(&d, &d, &args, input.as_bytes());
        assert!(git.ok(), "{}", git.err());
        assert_same(&args, &git, &pure);
    }
    let args = [
        "-c",
        "credential.helper=!f() { cat >/dev/null; echo quit=true; }; f",
        "-c",
        "credential.helper=!f() { cat >/dev/null; echo username=test; echo password=demo; }; f",
        "credential",
        "fill",
    ];
    let (git, pure) = c.both_stdin(&d, &d, &args, b"url=https://example.invalid/p\n\n");
    assert!(!git.ok());
    assert_same(&args, &git, &pure);
}

#[cfg(all(unix, feature = "http"))]
#[test]
fn http_challenge_reports_success_rejection_and_unrelated_errors() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    let Some(c) = Ctx::new("cred-http") else {
        return;
    };
    let d = c.copy("http");
    let helper = r#"!f() { echo "$1" >>actions; cat >/dev/null; if test "$1" = get; then echo username=demo; echo password=example; fi; }; f"#;
    c.git_ok(&d, &["config", "credential.helper", helper]);
    for (status, expected) in [(200, "get\nstore\n"), (401, "get\nerase\n"), (500, "get\n")] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/project.git", listener.local_addr().unwrap());
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let worker = std::thread::spawn(move || {
            let mut offers = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let mut socket = match listener.accept() {
                    Ok((socket, _)) => socket,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut offered = false;
                for line in BufReader::new(&socket).lines() {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("authorization")
                    {
                        assert_eq!(value.trim(), "Basic ZGVtbzpleGFtcGxl");
                        offered = true;
                    }
                }
                offers.push(offered);
                let code = if offered { status } else { 401 };
                let (content, body) = if code == 200 {
                    (
                        "application/x-git-upload-pack-advertisement",
                        "001e# service=git-upload-pack\n00000000",
                    )
                } else {
                    ("text/plain", "")
                };
                write!(socket, "HTTP/1.1 {code} Result\r\nConnection: close\r\nWWW-Authenticate: Basic realm=\"test\"\r\nContent-Type: {content}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
            offers
        });
        for tool in [Tool::Git, Tool::Pure] {
            std::fs::write(d.join("actions"), []).unwrap();
            let result = c.run_full(
                tool,
                &d,
                &["ls-remote", &url],
                None,
                &[("NO_PROXY", "*"), ("no_proxy", "*")],
            );
            assert_eq!(result.ok(), status == 200, "{}", result.err());
            assert!(!result.err().contains("example"));
            assert_eq!(
                std::fs::read_to_string(d.join("actions")).unwrap(),
                expected,
                "{status} {}",
                result.err()
            );
        }
        done.store(true, Ordering::Relaxed);
        assert_eq!(worker.join().unwrap(), [false, true, false, true]);
    }
}
