//! Exchange push certificates with real Git over a loopback connection.
#![cfg(all(unix, feature = "client", feature = "std"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::{
    fs,
    io::Read,
    net::TcpListener,
    os::{fd::OwnedFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use support::Ctx;

fn fixture(c: &Ctx) -> Option<(PathBuf, PathBuf)> {
    let src = c.dir("source");
    let dst = c.dir("receiver");
    c.git_init(&src, &[]);
    c.git_ok(&dst, &["init", "-q", "--bare"]);
    let key = c.root().join("signkey");
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .ok()?;
    assert!(status.success());
    let public = fs::read_to_string(key.with_extension("pub")).unwrap();
    let allowed = c.root().join("allowed");
    fs::write(
        &allowed,
        format!("test@example.org namespaces=\"git\" {public}"),
    )
    .unwrap();
    c.git_ok(&src, &["config", "user.signingKey", key.to_str().unwrap()]);
    c.git_ok(&src, &["config", "gpg.format", "ssh"]);
    c.git_ok(&src, &["commit", "--allow-empty", "-qm", "initial"]);
    c.git_ok(&dst, &["config", "receive.certNonceSeed", "test-only"]);
    c.git_ok(&dst, &["config", "receive.advertisePushOptions", "true"]);
    c.git_ok(
        &dst,
        &[
            "config",
            "gpg.ssh.allowedSignersFile",
            allowed.to_str().unwrap(),
        ],
    );
    let hook = dst.join("hooks/pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook,br#"#!/bin/sh
set -e
git cat-file blob "$GIT_PUSH_CERT" >certificate
echo "$GIT_PUSH_CERT_STATUS $GIT_PUSH_CERT_NONCE_STATUS $GIT_PUSH_OPTION_COUNT $GIT_PUSH_OPTION_0" >result
test "$GIT_PUSH_CERT_STATUS" = G
test "$GIT_PUSH_CERT_NONCE_STATUS" = OK
"#).unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
    Some((src, dst))
}

fn receiver(dst: &Path) -> (String, std::thread::JoinHandle<std::process::ExitStatus>) {
    let dst = dst.to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("git://{}/test", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(15);
        let mut socket = loop {
            if let Ok((socket, _)) = listener.accept() {
                break socket;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let mut head = [0; 4];
        socket.read_exact(&mut head).unwrap();
        let len = usize::from_str_radix(std::str::from_utf8(&head).unwrap(), 16).unwrap();
        let mut greeting = vec![0; len - 4];
        socket.read_exact(&mut greeting).unwrap();
        assert!(greeting.starts_with(b"git-receive-pack /test\0"));
        Command::new("git")
            .arg("receive-pack")
            .arg(&dst)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(OwnedFd::from(socket.try_clone().unwrap()))
            .stdout(OwnedFd::from(socket))
            .status()
            .unwrap()
    });
    (url, handle)
}

fn accepted(c: &Ctx, src: &Path, dst: &Path) {
    assert_eq!(
        fs::read_to_string(dst.join("result")).unwrap().trim(),
        "G OK 1 release"
    );
    let cert = fs::read_to_string(dst.join("certificate")).unwrap();
    assert!(cert.starts_with("certificate version 0.1\npusher SHA256:"));
    assert!(cert.contains("\npush-option release\n\n"));
    assert!(cert.contains(" refs/heads/main\n-----BEGIN SSH SIGNATURE-----"));
    assert_eq!(
        c.git_ok(dst, &["rev-parse", "refs/heads/main"]),
        c.git_ok(src, &["rev-parse", "HEAD"])
    );
}

#[test]
fn signed_push_to_git() {
    let Some(c) = Ctx::new("signed-receive") else {
        return;
    };
    let Some((src, dst)) = fixture(&c) else {
        return;
    };
    let (url, server) = receiver(&dst);
    let result = c.pure(
        &src,
        &[
            "push", "--signed", "--atomic", "-o", "release", &url, "main",
        ],
    );
    let status = server.join().unwrap();
    assert!(result.ok() && status.success(), "{}", result.err());
    accepted(&c, &src, &dst);
}

#[test]
fn required_signing_never_falls_back_to_unsigned() {
    let Some(c) = Ctx::new("required-sign") else {
        return;
    };
    let src = c.copy("fresh");
    let dst = c.dir("empty");
    c.git_ok(&dst, &["init", "-q", "--bare"]);
    c.git_ok(&src, &["config", "push.gpgSign", "true"]);
    let path = dst.to_str().unwrap();
    assert!(!c.pure(&src, &["push", path, "HEAD:refs/heads/topic"]).ok());
    assert!(!c.git(&dst, &["show-ref"]).ok());
    c.pure_ok(
        &src,
        &["push", "--signed=if-asked", path, "HEAD:refs/heads/topic"],
    );
    c.pure_ok(
        &src,
        &["push", "--no-signed", path, "HEAD:refs/heads/other"],
    );
}

#[test]
fn signed_local_push_checks_trust_before_publishing() {
    let Some(c) = Ctx::new("local-cert") else {
        return;
    };
    let Some((src, dst)) = fixture(&c) else {
        return;
    };
    let allowed = c.root().join("allowed");
    let valid = fs::read(&allowed).unwrap();
    fs::write(&allowed, b"").unwrap();
    let post = dst.join("hooks/post-receive");
    fs::write(
        &post,
        br#"#!/bin/sh
set -e
git cat-file blob "$GIT_PUSH_CERT" >post-certificate
echo "$GIT_PUSH_CERT_SIGNER $GIT_PUSH_CERT_KEY $GIT_PUSH_CERT_STATUS" >post-info
"#,
    )
    .unwrap();
    fs::set_permissions(post, fs::Permissions::from_mode(0o755)).unwrap();
    let args = [
        "push",
        "--signed",
        "-o",
        "release",
        dst.to_str().unwrap(),
        "main",
    ];
    let rejected = c.pure(&src, &args);
    assert!(!rejected.ok(), "unexpected success");
    assert!(!c.git(&dst, &["show-ref"]).ok());
    assert!(!dst.join("certificate").exists());
    fs::write(&allowed, valid).unwrap();
    c.pure_ok(&src, &args);
    accepted(&c, &src, &dst);
    assert_eq!(
        fs::read(dst.join("post-certificate")).unwrap(),
        fs::read(dst.join("certificate")).unwrap()
    );
    let info = fs::read_to_string(dst.join("post-info")).unwrap();
    assert!(
        info.starts_with("test@example.org SHA256:") && info.trim_end().ends_with(" G"),
        "{info}"
    );
}

#[test]
#[cfg(feature = "server")]
fn git_pushes_a_certificate_to_puregit() {
    let Some(c) = Ctx::new("git-cert") else {
        return;
    };
    let Some((src, dst)) = fixture(&c) else {
        return;
    };
    let bin = env!("CARGO_BIN_EXE_puregit").replace('\'', "'\\''");
    let receive = format!("--receive-pack='{bin}' receive-pack");
    c.git_ok(
        &src,
        &[
            "push",
            &receive,
            "--signed",
            "--atomic",
            "-o",
            "release",
            dst.to_str().unwrap(),
            "main",
        ],
    );
    accepted(&c, &src, &dst);
}
