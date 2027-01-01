//! All signing keys here are freshly generated in the fixture directory.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::Ctx;

#[test]
fn unsigned_and_wrong_object_types() {
    let Some(c) = Ctx::new("unsigned") else {
        return;
    };
    let d = c.copy("r");
    for args in [
        &["verify-commit", "HEAD"][..],
        &["verify-commit", "-v", "v2"],
        &["verify-tag", "-v", "v2"],
        &["verify-tag", "HEAD"],
        &["verify-tag", "missing"],
        &["tag", "-v", "v2"],
    ] {
        c.same_err(&d, &d, args);
    }
}

#[cfg(unix)]
#[test]
fn ssh_sign_and_verify_both_directions() {
    use std::{fs, process::Command};
    use support::{Tool, write};
    let Some(c) = Ctx::new("signssh") else { return };
    for (key_type, algo) in [("ed25519", "sha1"), ("ecdsa", "sha256")] {
        let d = c.dir(algo);
        c.git_init(&d, &[&format!("--object-format={algo}")]);
        let key = c.root().join(key_type);
        let Ok(status) = Command::new("ssh-keygen")
            .args(["-q", "-t", key_type, "-N", "", "-f"])
            .arg(&key)
            .status()
        else {
            return;
        };
        assert!(status.success());
        let allowed = c.root().join("signers");
        let public = fs::read_to_string(key.with_extension("pub")).unwrap();
        fs::write(
            &allowed,
            format!("test@example.org namespaces=\"git\",valid-before=\"20240101\" {public}"),
        )
        .unwrap();
        c.git_ok(&d, &["config", "user.signingKey", key.to_str().unwrap()]);
        c.git_ok(&d, &["config", "gpg.format", "ssh"]);
        c.git_ok(
            &d,
            &[
                "config",
                "gpg.ssh.allowedSignersFile",
                allowed.to_str().unwrap(),
            ],
        );
        c.pure_ok(&d, &["commit", "--allow-empty", "-qS", "-m", "signed"]);
        c.pure_ok(&d, &["tag", "-s", "-m", "message", "pure"]);
        c.git_ok(&d, &["commit", "--allow-empty", "-qS", "-m", "other"]);
        c.git_ok(&d, &["tag", "-s", "-m", "another", "real"]);
        for args in [
            &["verify-commit", "-v", "HEAD", "HEAD^"][..],
            &["verify-tag", "-v", "pure", "real"],
            &["tag", "-v", "pure"],
        ] {
            let (git, pure) = c.same_err(&d, &d, args);
            assert!(git.ok(), "{} {}", git.err(), pure.err());
        }
        let tree = c.pure_ok(&d, &["commit-tree", "-S", "HEAD^{tree}", "-m", "test"]);
        c.git_ok(&d, &["verify-commit", tree.trim()]);
        c.pure_ok(
            &d,
            &[
                "-c",
                "commit.gpgSign=true",
                "commit",
                "--amend",
                "--allow-empty",
                "-m",
                "amended",
            ],
        );
        c.git_ok(&d, &["verify-commit", "HEAD"]);
        let before = c.git_ok(&d, &["rev-parse", "HEAD"]);
        let mut changed = c.git_ok(&d, &["cat-file", "commit", "HEAD"]);
        changed.push_str("different message\n");
        let bad = c.run_full(
            Tool::Git,
            &d,
            &["hash-object", "-w", "-t", "commit", "--stdin"],
            Some(changed.as_bytes()),
            &[],
        );
        assert!(bad.ok());
        assert!(!c.same(&d, &d, &["verify-commit", bad.out().trim()]).1.ok());
        let revoked = format!("gpg.ssh.revocationFile={}.pub", key.display());
        assert!(
            !c.same(&d, &d, &["-c", &revoked, "verify-commit", "HEAD"])
                .1
                .ok()
        );
        fs::write(&allowed, "").unwrap();
        assert!(!c.same(&d, &d, &["verify-tag", "real"]).1.ok());
        write(&d, "tracked", "content");
        c.git_ok(&d, &["add", "tracked"]);
        let index = fs::read(d.join(".git/index")).unwrap();
        write(&d, "tracked", "changed");
        assert!(
            !c.pure(
                &d,
                &[
                    "-c",
                    "gpg.ssh.program=no-such-signer",
                    "commit",
                    "-aS",
                    "-m",
                    "fail"
                ]
            )
            .ok()
        );
        assert_eq!(before, c.git_ok(&d, &["rev-parse", "HEAD"]));
        assert_eq!(index, fs::read(d.join(".git/index")).unwrap());
        assert!(!d.join(".git/index.lock").exists());
        c.pure_ok(
            &d,
            &[
                "-c",
                "commit.gpgSign=true",
                "commit",
                "--no-gpg-sign",
                "-m",
                "off",
            ],
        );
        assert!(!c.git(&d, &["verify-commit", "HEAD"]).ok());
        assert!(!fs::read_dir(d.join(".git")).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("puregit-tmp-")
        }));
    }
}

#[cfg(unix)]
#[test]
fn openpgp_with_a_disposable_home() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};
    use support::Tool;
    let Some(c) = Ctx::new("pgp") else { return };
    let d = c.copy("r");
    let home = c.dir("gpg");
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let Ok(key) = Command::new("gpg")
        .env("GNUPGHOME", &home)
        .args([
            "--batch",
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            "A U Thor <author@example.com>",
            "ed25519",
            "sign",
            "1d",
        ])
        .output()
    else {
        return;
    };
    if !key.status.success() {
        eprintln!(
            "skipping disposable GnuPG key: {}",
            String::from_utf8_lossy(&key.stderr)
        );
        return;
    }
    let env = [("GNUPGHOME", home.to_str().unwrap())];
    let run = |tool, args: &[&str]| {
        let out = c.run_full(tool, &d, args, None, &env);
        assert!(out.ok(), "{tool:?} {args:?}: {}", out.err());
        out
    };
    c.git_ok(&d, &["config", "user.signingKey", "author@example.com"]);
    run(
        Tool::Pure,
        &["commit", "-S", "--allow-empty", "-m", "signed"],
    );
    run(Tool::Git, &["verify-commit", "HEAD"]);
    run(Tool::Git, &["tag", "-s", "-m", "signed", "release"]);
    run(Tool::Pure, &["verify-tag", "release"]);
    run(
        Tool::Pure,
        &["-c", "tag.gpgSign=true", "tag", "-m", "signed", "another"],
    );
    run(Tool::Git, &["verify-tag", "another"]);
    let out = run(Tool::Pure, &["verify-commit", "--raw", "HEAD"]);
    assert!(out.err().contains("[GNUPG:] VALIDSIG"));
    let _ = Command::new("gpgconf")
        .env("GNUPGHOME", &home)
        .args(["--kill", "gpg-agent"])
        .status();
}

#[cfg(all(unix, feature = "signing"))]
#[test]
fn native_ssh_checks_git_commits() {
    use puregit::{HashAlgo, object::Commit, signing::verify_ssh};
    use std::{fs, process::Command};
    let Some(c) = Ctx::new("native-ssh") else {
        return;
    };
    let d = c.copy("repo");
    c.git_ok(&d, &["config", "gpg.format", "ssh"]);
    let allowed = c.root().join("signers");
    c.git_ok(
        &d,
        &[
            "config",
            "gpg.ssh.allowedSignersFile",
            allowed.to_str().unwrap(),
        ],
    );
    for (kind, bits) in [
        ("ed25519", "256"),
        ("rsa", "2048"),
        ("ecdsa", "256"),
        ("ecdsa", "384"),
        ("ecdsa", "521"),
    ] {
        let key = c.root().join(format!("{kind}-{bits}"));
        let Ok(status) = Command::new("ssh-keygen")
            .args(["-q", "-t", kind, "-b", bits, "-N", "", "-f"])
            .arg(&key)
            .status()
        else {
            return;
        };
        assert!(status.success());
        let public = fs::read_to_string(key.with_extension("pub")).unwrap();
        fs::write(
            &allowed,
            format!("test@example.org namespaces=\"git\" {public}"),
        )
        .unwrap();
        c.git_ok(&d, &["config", "user.signingKey", key.to_str().unwrap()]);
        c.git_ok(&d, &["commit", "--allow-empty", "-qS", "-m", "signed"]);
        c.git_ok(&d, &["verify-commit", "HEAD"]);
        let raw = c.git(&d, &["cat-file", "commit", "HEAD"]).stdout;
        let commit = Commit::parse(HashAlgo::Sha1, &raw).unwrap();
        let armor = commit.signature().unwrap();
        let mut bytes = commit.signed_payload();
        let signer = verify_ssh(&bytes, &armor).unwrap();
        let rules = fs::read_to_string(&allowed).unwrap();
        assert!(signer.is_allowed(&rules, "test@example.org", commit.committer.time));
        assert!(!signer.is_allowed(&rules, "other@example.org", commit.committer.time));
        assert_eq!(
            signer.openssh_line(),
            public
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        );
        bytes.push(b'!');
        assert!(verify_ssh(&bytes, &armor).is_err());
    }
}

#[cfg(all(unix, feature = "signing"))]
#[test]
fn git_accepts_native_rsa_and_ecdsa_commits_and_tags() {
    use purecrypto::{ec::BoxedEcdsaPrivateKey, rsa::BoxedRsaPrivateKey};
    use puregit::{
        Repository,
        object::{Commit, ObjectType, Tag},
        signing::{SshSigningKey, verify_ssh},
    };
    use std::{fs, process::Command};
    let Some(c) = Ctx::new("ssh-output") else {
        return;
    };
    let d = c.copy("repo");
    let repo = Repository::open(&d).unwrap();
    let raw = c.git(&d, &["cat-file", "commit", "HEAD"]).stdout;
    let commit = Commit::parse(repo.algo(), &raw).unwrap();
    let allowed = c.root().join("allowed");
    c.git_ok(
        &d,
        &[
            "config",
            "gpg.ssh.allowedSignersFile",
            allowed.to_str().unwrap(),
        ],
    );
    for (kind, bits) in [
        ("rsa", "2048"),
        ("ecdsa", "256"),
        ("ecdsa", "384"),
        ("ecdsa", "521"),
    ] {
        let key = c.root().join(format!("{kind}-{bits}"));
        let Ok(status) = Command::new("ssh-keygen")
            .args(["-q", "-m", "PEM", "-t", kind, "-b", bits, "-N", "", "-f"])
            .arg(&key)
            .status()
        else {
            return;
        };
        assert!(status.success());
        let public = fs::read_to_string(key.with_extension("pub")).unwrap();
        fs::write(
            &allowed,
            format!("test@example.org namespaces=\"git\" {public}"),
        )
        .unwrap();
        let pem = fs::read_to_string(key).unwrap();
        let (rsa, ec);
        let signing = if kind == "rsa" {
            rsa = BoxedRsaPrivateKey::from_pkcs1_pem(&pem).unwrap();
            SshSigningKey::Rsa(&rsa)
        } else {
            ec = BoxedEcdsaPrivateKey::from_sec1_pem(&pem).unwrap();
            SshSigningKey::Ecdsa(&ec)
        };
        let signed = signing.sign_commit(&commit).unwrap();
        assert!(signing.sign_commit(&signed).is_err());
        let signer = verify_ssh(&raw, &signed.signature().unwrap()).unwrap();
        assert!(public.starts_with(&signer.openssh_line()));
        let id = repo
            .write_object(ObjectType::Commit, &signed.serialize())
            .unwrap();
        c.git_ok(&d, &["verify-commit", &id.to_hex()]);
        let tag = Tag {
            name: b"demo".to_vec(),
            object: id,
            object_type: ObjectType::Commit,
            tagger: Some(commit.committer.clone()),
            message: b"annotated tag".to_vec(),
        };
        let tag = signing.sign_tag(&tag).unwrap();
        assert!(signing.sign_tag(&tag).is_err());
        let id = repo
            .write_object(ObjectType::Tag, &tag.serialize())
            .unwrap();
        c.git_ok(&d, &["verify-tag", &id.to_hex()]);
    }
}

#[cfg(all(unix, feature = "ssh", feature = "signing"))]
#[test]
fn native_certificate_trust_and_revocation_agree_with_git() {
    use puregit::{
        Repository,
        object::{Commit, ObjectType},
        signing::{SshRevocationList, verify_ssh},
    };
    use puressh::{
        cert::Certificate,
        key::PrivateKey,
        sshsig::{HashAlg, Signature},
    };
    use std::{fs, process::Command};
    let Some(c) = Ctx::new("cert-signing") else {
        return;
    };
    let d = c.copy("repo");
    let keygen = |args: &[&str]| {
        Command::new("ssh-keygen")
            .current_dir(c.root())
            .args(args)
            .status()
    };
    for name in ["authority", "signer"] {
        let Ok(status) = keygen(&["-q", "-t", "ed25519", "-N", "", "-f", name]) else {
            return;
        };
        assert!(status.success());
    }
    let principal = "test@example.org";
    assert!(
        keygen(&[
            "-q",
            "-s",
            "authority",
            "-I",
            "git-test",
            "-z",
            "42",
            "-n",
            principal,
            "-V",
            "20200101:20300101",
            "signer.pub"
        ])
        .unwrap()
        .success()
    );
    let read = |path| fs::read_to_string(c.root().join(path)).unwrap();
    let cert_line = read("signer-cert.pub");
    let cert = Certificate::parse_openssh_line(&cert_line).unwrap();
    let key = PrivateKey::parse_openssh_pem(&read("signer"), None)
        .unwrap()
        .into_host_key()
        .unwrap();
    let repo = Repository::open(&d).unwrap();
    let raw = c.git(&d, &["cat-file", "commit", "HEAD"]).stdout;
    let mut commit = Commit::parse(repo.algo(), &raw).unwrap();
    let time = commit.committer.time;
    let hash = HashAlg::Sha512;
    let digest = hash.digest(&raw);
    let sig = Signature::create(cert.raw.clone(), "git", hash, &digest, |message| {
        key.sign(message)
    })
    .unwrap();
    let armor = sig.to_armored();
    let signer = verify_ssh(&raw, armor.as_bytes()).unwrap();
    assert!(cert_line.starts_with(&signer.openssh_line()));
    let ca = read("authority.pub");
    let allowed = format!("*@example.org cert-authority,namespaces=\"git\" {ca}");
    assert!(signer.is_allowed(&allowed, principal, time));
    assert!(!signer.is_allowed(&allowed, principal, cert.valid_before as i64));
    assert!(!signer.is_allowed(&allowed, principal, cert.valid_after as i64 - 1));
    assert!(!signer.is_allowed(&allowed, "other@example.org", time));
    assert!(!signer.is_allowed(&format!("* {ca}"), principal, time));
    assert!(!signer.is_allowed(&allowed.replace("git", "file"), principal, time));
    assert!(!signer.is_allowed(
        &format!("* cert-authority {}", read("signer.pub")),
        principal,
        time
    ));
    assert!(verify_ssh(b"other", armor.as_bytes()).is_err());
    let mut bad = sig.clone();
    *bad.public_key.last_mut().unwrap() ^= 1;
    assert!(verify_ssh(&raw, bad.to_armored().as_bytes()).is_err());

    commit.append_signature(armor.as_bytes());
    let id = repo
        .write_object(ObjectType::Commit, &commit.serialize())
        .unwrap()
        .to_hex();
    fs::write(c.root().join("allowed"), &allowed).unwrap();
    c.git_ok(
        &d,
        &[
            "config",
            "gpg.ssh.allowedSignersFile",
            c.root().join("allowed").to_str().unwrap(),
        ],
    );
    c.git_ok(&d, &["verify-commit", &id]);
    let empty = SshRevocationList::parse(b"# empty\n").unwrap();
    assert!(signer.is_allowed_with_revocations(&allowed, principal, time, &empty));
    assert!(SshRevocationList::parse(b"malformed").is_err());
    assert!(
        keygen(&[
            "-q",
            "-k",
            "-f",
            "revoked",
            "-s",
            "authority.pub",
            "signer-cert.pub"
        ])
        .unwrap()
        .success()
    );
    for file in ["revoked", "authority.pub", "signer.pub"] {
        let path = c.root().join(file);
        let revoked = SshRevocationList::parse(&fs::read(&path).unwrap()).unwrap();
        assert!(!signer.is_allowed_with_revocations(&allowed, principal, time, &revoked));
        c.git_ok(
            &d,
            &["config", "gpg.ssh.revocationFile", path.to_str().unwrap()],
        );
        assert!(!c.git(&d, &["verify-commit", &id]).ok(), "{file}");
    }
}
