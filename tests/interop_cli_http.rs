//! Compare Git's HTTP settings against local, disposable HTTP endpoints.
#![cfg(all(feature = "client", feature = "http"))]
#[path = "interop_cli_support/mod.rs"]
mod support;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use support::{Ctx, Tool};

#[test]
fn cookie_file_matches_git_across_a_redirect() {
    let Some(c) = Ctx::new("cookies") else { return };
    let d = c.copy("cookie-client");
    let path = c.root().join("cookies.txt");
    c.git_ok(&d, &["config", "http.cookieFile", path.to_str().unwrap()]);
    let initial = "# Netscape HTTP Cookie File\n\
        127.0.0.1\tFALSE\t/project\tFALSE\t0\tfirst\tone\n\
        127.0.0.1\tFALSE\t/elsewhere\tFALSE\t0\tother\tpath\n\
        example.invalid\tFALSE\t/\tFALSE\t0\tother\tdomain\n\
        127.0.0.1\tFALSE\t/\tFALSE\t1\told\texpired\n";
    for save in ["true", "false"] {
        c.git_ok(&d, &["config", "http.saveCookies", save]);
        for tool in [Tool::Git, Tool::Pure] {
            fs::write(&path, initial).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/project", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let done = Arc::new(AtomicBool::new(false));
            let stop = done.clone();
            let server = std::thread::spawn(move || {
                let mut requests = Vec::new();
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
                    let mut cookies = Vec::new();
                    for line in BufReader::new(&socket).lines() {
                        let line = line.unwrap();
                        if line.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("Cookie")
                        {
                            cookies.extend(value.trim().split("; ").map(str::to_owned));
                        }
                    }
                    cookies.sort();
                    requests.push(cookies);
                    if requests.len() == 1 {
                        write!(socket, "HTTP/1.1 302 Found\r\nConnection: close\r\nContent-Length: 0\r\nLocation: /project/new/info/refs?service=git-upload-pack\r\nSet-Cookie: second=two; Path=/project/new; HttpOnly\r\n\r\n").unwrap();
                    } else {
                        let body = "001e# service=git-upload-pack\n00000000";
                        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                    }
                }
                requests
            });
            let result = c.run_full(
                tool,
                &d,
                &["ls-remote", &url],
                None,
                &[("NO_PROXY", "*"), ("no_proxy", "*")],
            );
            done.store(true, Ordering::Relaxed);
            let seen = server.join().unwrap();
            assert!(result.ok(), "{}", result.err());
            assert_eq!(seen, [vec!["first=one"], vec!["first=one", "second=two"]]);
            let stored = fs::read_to_string(&path).unwrap();
            if save == "true" {
                assert!(stored.contains("\tsecond\ttwo"), "{stored}");
                assert!(stored.contains("\tother\tdomain"));
                assert!(!stored.contains("\told\texpired"));
                #[cfg(unix)]
                if matches!(tool, Tool::Pure) {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
                }
            } else {
                assert_eq!(stored, initial);
            }
        }
    }
}

#[test]
fn low_speed_transfer_aborts_like_git() {
    let Some(c) = Ctx::new("low-speed") else {
        return;
    };
    let d = c.copy("slow-client");
    c.git_ok(&d, &["config", "http.lowSpeedLimit", "1k"]);
    c.git_ok(&d, &["config", "http.lowSpeedTime", "1"]);
    for tool in [Tool::Git, Tool::Pure] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/project", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            let mut socket = loop {
                if let Ok((socket, _)) = listener.accept() {
                    break socket;
                }
                assert!(std::time::Instant::now() < until, "no request");
                std::thread::sleep(Duration::from_millis(5));
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            for line in BufReader::new(&socket).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let body = b"001e# service=git-upload-pack\n00000000";
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
            for chunk in body.chunks(2) {
                if socket.write_all(chunk).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        let result = c.run_full(
            tool,
            &d,
            &["ls-remote", &url],
            None,
            &[("NO_PROXY", "*"), ("no_proxy", "*")],
        );
        server.join().unwrap();
        assert!(!result.ok());
        assert!(result.err().contains("bytes/sec"), "{}", result.err());
    }
}
