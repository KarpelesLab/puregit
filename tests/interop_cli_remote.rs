//! CLI remote management, discovery and transfers.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::Ctx;

#[test]
fn remote_config_and_url_selection() {
    let Some(c) = Ctx::new("remote-config") else {
        return;
    };
    let (g, p) = c.pair("remotes");
    for d in [&g, &p] {
        c.git_ok(
            d,
            &["config", "url.https://example.test/.insteadOf", "team:"],
        );
        c.git_ok(
            d,
            &["config", "url.https://other.test/.insteadOf", "team:sub/"],
        );
        c.git_ok(
            d,
            &["config", "url.ssh://example.test/.pushInsteadOf", "team:"],
        );
    }
    for args in [
        &["remote", "add", "central", "team:sub/repo"][..],
        &["remote", "add", "central", "nothing"],
        &["remote", "-v"],
        &["remote", "get-url", "central"],
        &["ls-remote", "--get-url", "central"],
        &["remote", "get-url", "--push", "central"],
        &["remote", "set-url", "--push", "central", "private"],
        &["remote", "set-url", "--add", "--push", "central", "extra"],
        &["remote", "set-url", "central", "updated"],
        &["remote", "get-url", "--all", "--push", "central"],
        &["remote", "-v"],
        &["remote", "show", "-n", "central"],
        &["remote", "rename", "central", "new"],
        &["remote", "-v"],
        &["remote", "rm", "new"],
        &["remote", "remove", "missing"],
        &["remote"],
    ] {
        c.same(&g, &p, args);
    }
}

#[test]
fn discovery_tracking_and_rename_packed_refs() {
    let Some(c) = Ctx::new("remote-refs") else {
        return;
    };
    let url = c.fixture().to_str().unwrap();
    let (g, p) = (c.dir("git"), c.dir("pure"));
    for d in [&g, &p] {
        c.git_ok(d, &["clone", "-q", url, "."]);
        c.git_ok(d, &["pack-refs", "--all"]);
    }
    for args in [
        &["ls-remote", "origin"][..],
        &["ls-remote", "--symref", "origin", "HEAD"],
        &["ls-remote", "--tags", "--refs", "origin"],
        &["ls-remote", "--heads", "origin", "f*"],
        &["ls-remote", "--exit-code", "origin", "none"],
        &["remote", "show", "origin"],
        &["remote", "show", "-n", "origin"],
        &["branch", "-u", "origin/feature"],
        &["remote", "rename", "origin", "central"],
        &["config", "branch.main.remote"],
        &["config", "branch.main.merge"],
        &["config", "remote.central.fetch"],
        &["branch", "--unset-upstream"],
        &["branch", "--set-upstream-to=central/main", "main"],
        &["remote", "remove", "central"],
        &["config", "branch.main.remote"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(
            c.git_ok(
                &g,
                &["for-each-ref", "--format=%(refname) %(symref) %(upstream)"]
            ),
            c.git_ok(
                &p,
                &["for-each-ref", "--format=%(refname) %(symref) %(upstream)"]
            ),
            "{args:?}"
        );
    }
}

#[test]
fn remote_rename_cannot_clobber_an_existing_ref() {
    let Some(c) = Ctx::new("remote-protect") else {
        return;
    };
    let p = c.copy("protect");
    c.pure_ok(&p, &["remote", "add", "old", "somewhere"]);
    c.git_ok(&p, &["update-ref", "refs/remotes/old/main", "HEAD"]);
    c.git_ok(&p, &["update-ref", "refs/remotes/new/main", "HEAD~1"]);
    let before = c.state(&p);
    assert!(!c.pure(&p, &["remote", "rename", "old", "new"]).ok());
    assert_eq!(before, c.state(&p));
    assert_eq!(c.pure_ok(&p, &["remote"]).trim(), "old");
}

#[test]
fn fetch_prune_tags_explicit_refspec_and_pull() {
    use support::write;
    let Some(c) = Ctx::new("fetch") else { return };
    let src = c.copy("source");
    let url = src.to_str().unwrap();
    let (g, p) = (c.dir("git"), c.dir("pure"));
    for d in [&g, &p] {
        c.git_ok(d, &["clone", "-q", url, "."]);
    }
    write(&src, "added", "fresh\n");
    c.git_ok(&src, &["add", "added"]);
    c.git_ok(&src, &["commit", "-qm", "new tip"]);
    c.git_ok(&src, &["tag", "newtag"]);
    c.git_ok(&src, &["branch", "second"]);
    c.git_ok(&src, &["branch", "-D", "feature"]);
    for args in [
        &["fetch", "-q", "--prune", "--tags"][..],
        &["rev-parse", "FETCH_HEAD"],
        &["rev-parse", "@{u}"],
        &["fetch", "-q", "origin", "second:saved"],
        &["fetch", "-q", "--append", "origin", "main"],
        &["fetch", "-q", "--no-tags", "origin", "main:main"],
        &["fetch", "-q", "origin", "missing"],
        &["pull", "--ff-only", "-q"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(c.state(&g), c.state(&p), "{args:?}");
        if !args.contains(&"missing") {
            assert_eq!(
                std::fs::read_to_string(g.join(".git/FETCH_HEAD")).ok(),
                std::fs::read_to_string(p.join(".git/FETCH_HEAD")).ok(),
                "{args:?}"
            );
        }
    }
    assert_eq!(std::fs::read(p.join("added")).unwrap(), b"fresh\n");
    c.fsck_clean(&p);
}

#[test]
fn selective_fetch_leaves_unrelated_branches_and_worktrees_alone() {
    let Some(c) = Ctx::new("fetch-selective") else {
        return;
    };
    let src = c.fixture();
    let (g, p) = (c.dir("git"), c.dir("pure"));
    for d in [&g, &p] {
        c.git_init(d, &[]);
        c.git_ok(d, &["remote", "add", "origin", src.to_str().unwrap()]);
    }
    c.same(
        &g,
        &p,
        &["fetch", "-q", "--no-tags", "origin", "feature:side"],
    );
    let other = c.git_ok(src, &["rev-parse", "refs/heads/main"]);
    for (repo, tree) in [(&g, "wg"), (&p, "wp")] {
        assert!(!c.git(repo, &["cat-file", "-e", other.trim()]).ok());
        c.git_ok(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                c.root().join(tree).to_str().unwrap(),
                "side",
            ],
        );
    }
    c.same(&g, &p, &["fetch", "-q", "origin", "+main:side"]);
    assert_eq!(c.git_ok(&g, &["show-ref"]), c.git_ok(&p, &["show-ref"]));
}

#[test]
fn push_branches_tags_deletes_and_leases() {
    use support::write;
    let Some(c) = Ctx::new("push") else { return };
    let (g, p) = c.pair("push");
    let (remote_g, remote_p) = (c.dir("git.git"), c.dir("pure.git"));
    for (d, remote) in [(&g, &remote_g), (&p, &remote_p)] {
        c.git_ok(remote, &["init", "--bare", "-q", "-b", "main"]);
        c.git_ok(remote, &["config", "receive.denyNonFastForwards", "false"]);
        c.git_ok(d, &["remote", "add", "origin", remote.to_str().unwrap()]);
    }
    let compare = |args: &[&str]| {
        c.same(&g, &p, args);
        assert_eq!(
            c.git_ok(&remote_g, &["show-ref"]),
            c.git_ok(&remote_p, &["show-ref"]),
            "{args:?}"
        );
        assert_eq!(
            c.git_ok(
                &g,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(objectname) %(upstream)"
                ]
            ),
            c.git_ok(
                &p,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(objectname) %(upstream)"
                ]
            ),
            "{args:?}"
        );
    };
    compare(&["push", "-qu", "origin", "main"]);
    compare(&[
        "push",
        "-q",
        "--atomic",
        "origin",
        "feature",
        "refs/tags/v1",
    ]);
    compare(&["push", "-q", "--tags", "origin"]);
    compare(&["push", "-q", "--delete", "origin", "feature"]);
    for d in [&g, &p] {
        write(d, "added", "new\n");
        c.git_ok(d, &["add", "added"]);
        c.git_ok(d, &["commit", "-qm", "another"]);
    }
    compare(&["push", "-q"]);
    compare(&["push", "-q", "origin", "HEAD~1:refs/heads/main"]);
    compare(&[
        "push",
        "-q",
        "--force-with-lease=main:HEAD~1",
        "origin",
        "HEAD~1:refs/heads/main",
    ]);
    compare(&[
        "push",
        "-q",
        "--force-with-lease",
        "origin",
        "HEAD~1:refs/heads/main",
    ]);
    compare(&[
        "push",
        "-q",
        "--force-with-lease=main:HEAD~1",
        "origin",
        "main",
    ]);
    compare(&["push", "-q", "--dry-run", "origin", "feature"]);
    c.git_ok(&remote_p, &["fsck", "--strict"]);
}

#[test]
fn rejecting_a_stale_lease_preserves_the_other_writers_tip() {
    let Some(c) = Ctx::new("lease") else { return };
    let d = c.copy("local");
    let bare = c.dir("bare");
    c.git_ok(&bare, &["init", "--bare", "-q", "-b", "main"]);
    c.git_ok(&bare, &["config", "receive.denyNonFastForwards", "false"]);
    c.git_ok(&d, &["remote", "add", "origin", bare.to_str().unwrap()]);
    c.git_ok(&d, &["push", "-q", "origin", "main"]);
    c.git_ok(&bare, &["update-ref", "refs/heads/main", "HEAD~1"]);
    let before = c.git_ok(&bare, &["show-ref"]);
    let result = c.pure(&d, &["push", "--force-with-lease", "origin", "main"]);
    assert_eq!(result.code, 1);
    assert!(result.err().contains("stale info"));
    assert_eq!(before, c.git_ok(&bare, &["show-ref"]));
}

#[test]
fn pull_divergence_and_rebase() {
    let Some(c) = Ctx::new("pull-divergence") else {
        return;
    };
    let src = c.copy("source");
    let initial = c.git_ok(&src, &["rev-parse", "HEAD"]);
    support::write(&src, "remote", "theirs\n");
    c.git_ok(&src, &["add", "remote"]);
    c.git_ok(&src, &["commit", "-qm", "remote work"]);
    let version = c.git_ok(&src, &["--version"]);
    for (i, (policy, local, args)) in [
        (None, true, &["pull", "-q"][..]),
        (None, true, &["pull", "-q", "--ff-only"]),
        (None, true, &["pull", "-q", "--rebase", "--ff-only"]),
        (None, true, &["pull", "-q", "--no-rebase"]),
        (None, true, &["pull", "-q", "--ff"]),
        (None, true, &["pull", "-q", "--rebase"]),
        (None, true, &["pull", "-q", "--rebase=interactive"]),
        (None, true, &["pull", "-q", "--rebase=merges"]),
        (None, true, &["pull", "-q", "-r", "origin", "main"]),
        (None, false, &["pull", "--rebase"]),
        (Some(("pull.rebase", "true")), true, &["pull", "--quiet"]),
        (
            Some(("branch.main.rebase", "true")),
            true,
            &["pull", "--quiet"],
        ),
        (
            Some(("branch.main.rebase", "false")),
            true,
            &["pull", "--quiet"],
        ),
        (
            Some(("pull.ff", "only")),
            true,
            &["pull", "--quiet", "--rebase"],
        ),
        (
            Some(("pull.ff", "only")),
            true,
            &["pull", "--quiet", "--no-rebase"],
        ),
        (Some(("pull.ff", "only")), true, &["pull", "--quiet"]),
        (Some(("pull.ff", "false")), false, &["pull", "--quiet"]),
        (None, true, &["pull", "--rebase", "--autostash", "-q"]),
        (None, true, &["pull", "--rebase", "--no-autostash", "-q"]),
    ]
    .into_iter()
    .enumerate()
    {
        let [g, p] = ["g", "p"].map(|label| {
            let d = c.dir(&format!("pull-{label}-{i}"));
            c.git_ok(&d, &["clone", "-q", src.to_str().unwrap(), "."]);
            c.git_ok(&d, &["reset", "--hard", initial.trim()]);
            if local {
                support::write(&d, "local", "mine\n");
                c.git_ok(&d, &["add", "local"]);
                c.git_ok(&d, &["commit", "-qm", "local work"]);
            }
            if args.iter().any(|s| s.ends_with("autostash")) {
                support::write(&d, "local", "unsaved\n");
            }
            if let Some((key, value)) = policy {
                c.git_ok(&d, &["config", key, value]);
            }
            d
        });
        let (git, pure) = c.same(&g, &p, args);
        if version.starts_with("git version 2.55.") {
            assert_eq!(git.err(), pure.err(), "args {args:?} config {policy:?}");
        }
        assert_eq!(c.state(&g), c.state(&p), "args {args:?} config {policy:?}");
        for file in ["local", "remote", ".git/FETCH_HEAD", ".git/ORIG_HEAD"] {
            assert_eq!(
                std::fs::read(g.join(file)).ok(),
                std::fs::read(p.join(file)).ok(),
                "args {args:?} file {file}"
            );
        }
        for name in ["HEAD", "main"] {
            let log = ["reflog", "--format=%H %gs", name];
            assert_eq!(c.git_ok(&g, &log), c.git_ok(&p, &log), "args {args:?}");
        }
    }
}

#[test]
fn rebase_pull_after_upstream_rewrite() {
    let Some(c) = Ctx::new("pull-rewrite") else {
        return;
    };
    let src = c.copy("source");
    support::write(&src, "obsolete", "removed upstream\n");
    c.git_ok(&src, &["add", "obsolete"]);
    c.git_ok(&src, &["commit", "-qm", "old upstream"]);
    let [g, p] = ["git", "pure"].map(|name| {
        let d = c.dir(name);
        c.git_ok(&d, &["clone", "-q", src.to_str().unwrap(), "."]);
        support::write(&d, "local", "mine\n");
        c.git_ok(&d, &["add", "local"]);
        c.git_ok(&d, &["commit", "-qm", "my change"]);
        d
    });
    c.git_ok(&src, &["reset", "--hard", "HEAD^"]);
    support::write(&src, "replacement", "new upstream\n");
    c.git_ok(&src, &["add", "replacement"]);
    c.git_ok(&src, &["commit", "-qm", "rewritten"]);
    let (_, pure) = c.same(&g, &p, &["pull", "-q", "--rebase"]);
    assert!(pure.ok(), "{}", pure.err());
    assert_eq!(c.state(&g), c.state(&p));
    assert!(!p.join("obsolete").exists());
    assert_eq!(std::fs::read(p.join("local")).unwrap(), b"mine\n");
    assert_eq!(
        std::fs::read(p.join("replacement")).unwrap(),
        b"new upstream\n"
    );
    c.fsck_clean(&p);
}

#[cfg(feature = "http")]
#[test]
fn http_settings_reach_proxy() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::Duration;
    let Some(c) = Ctx::new("http-options") else {
        return;
    };
    let p = &c.copy("via-proxy");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    for (key, value) in [
        ("remote.origin.url", "http://repo.invalid/team/project"),
        ("http.proxy", "http://127.0.0.1:1"),
        ("remote.origin.proxy", &proxy),
        ("http.userAgent", "test-client/1"),
        ("http.version", "HTTP/1.1"),
        ("http.http://repo.invalid/team.extraHeader", "X-Team: blue"),
        (
            "http.http://repo.invalid/other.extraHeader",
            "X-Other: unrelated",
        ),
    ] {
        c.git_ok(p, &["config", key, value]);
    }
    let worker = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut head = String::new();
            let mut reader = BufReader::new(&socket);
            while !head.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut head).unwrap(), 0);
            }
            let mut reply =
                puregit::protocol::pktline::encode_data(b"# service=git-upload-pack\n").unwrap();
            reply.extend_from_slice(b"0000");
            reply.extend(
                puregit::protocol::pktline::encode_data(
                    b"1111111111111111111111111111111111111111 refs/heads/main\0ofs-delta\n",
                )
                .unwrap(),
            );
            reply.extend_from_slice(b"0000");
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",reply.len()).unwrap();
            socket.write_all(&reply).unwrap();
            let head = head.to_ascii_lowercase();
            assert!(head.starts_with("get http://repo.invalid/team/project/info/refs?service=git-upload-pack http/1.1"),"{head}");
            assert!(head.contains("user-agent: test-client/1"), "{head}");
            assert!(head.contains("x-team: blue"), "{head}");
            assert!(!head.contains("x-other:"), "{head}");
        }
    });
    let args = &["ls-remote", "origin"];
    let run = |tool| c.run_full(tool, p, args, None, &[("NO_PROXY", ""), ("no_proxy", "")]);
    let a = run(support::Tool::Git);
    assert!(a.ok(), "{}", a.err());
    let b = run(support::Tool::Pure);
    support::assert_same(args, &a, &b);
    worker.join().unwrap();
}

#[test]
fn fetch_reports_rejections_and_transactional_pruning() {
    let Some(c) = Ctx::new("fetch-report") else {
        return;
    };
    let src = c.copy("upstream.git");
    let [g, p] = ["git", "pure"].map(|name| {
        let d = c.dir(name);
        c.git_ok(&d, &["clone", "-q", src.to_str().unwrap(), "."]);
        d
    });
    c.git_ok(&src, &["branch", "-D", "feature"]);
    c.git_ok(&src, &["branch", "added"]);
    c.git_ok(&src, &["commit", "--allow-empty", "-qm", "addition"]);
    c.git_ok(&src, &["tag", "-f", "v1"]);
    let modern = c
        .git_ok(&g, &["--version"])
        .starts_with("git version 2.55.");
    for args in [
        &["ls-remote"][..],
        &["ls-remote", "-q"],
        &["fetch", "--prune", "--dry-run", "--no-tags"],
        &["fetch", "--atomic", "--prune", "--tags"],
        &["fetch", "--prune", "--tags"],
        &["fetch", "--force", "--tags"],
        &["fetch", "-v", "origin", "main"],
        &["fetch", "origin", "added:saved"],
        &["-c", "fetch.output=compact", "fetch", "-v"],
        &["fetch", "--porcelain", "-v", "origin", "main"],
    ] {
        if args.contains(&"--porcelain")
            && c.git(&g, &["fetch", "--porcelain", "--dry-run"]).code == 129
        {
            continue;
        }
        let (a, b) = c.same(&g, &p, args);
        if modern && cfg!(unix) {
            assert_eq!(a.err(), b.err(), "{args:?}");
        }
        assert_eq!(
            c.git_ok(&g, &["show-ref"]),
            c.git_ok(&p, &["show-ref"]),
            "{args:?}"
        );
    }
    c.fsck_clean(&p);
}

#[test]
fn push_reports_and_partial_success() {
    let Some(c) = Ctx::new("push-reports") else {
        return;
    };
    let (g, p) = c.pair("reports");
    let bare = c.dir("remote.git");
    c.git_ok(&bare, &["init", "-q", "--bare", "-b", "main"]);
    for d in [&g, &p] {
        c.git_ok(d, &["remote", "add", "origin", bare.to_str().unwrap()]);
    }
    c.git_ok(&g, &["push", "-q", "origin", "main", "v1"]);
    for args in [
        &["push", "--dry-run", "origin", "main"][..],
        &[
            "push",
            "-n",
            "--porcelain",
            "origin",
            "main",
            "feature",
            "v2",
        ],
        &["push", "-n", "-u", "origin", "feature"],
        &["push", "-n", "--porcelain", "origin", ":v1"],
        &[
            "push",
            "-n",
            "--force-with-lease=main:",
            "origin",
            "feature:main",
        ],
        &[
            "push",
            "-n",
            "--atomic",
            "origin",
            "HEAD~1:refs/heads/main",
            "feature",
        ],
        &[
            "push",
            "-n",
            "--porcelain",
            "origin",
            "HEAD~1:refs/heads/main",
            "feature",
        ],
        &["push", "-n", "-f", "origin", "HEAD~1:refs/heads/main"],
        &["push", "-n", "origin", "main:refs/tags/v1"],
        &["push", "-n", "origin", "absent"],
    ] {
        let (a, b) = c.same(&g, &p, args);
        if cfg!(unix)
            && c.git_ok(&g, &["--version"])
                .starts_with("git version 2.55.")
        {
            assert_eq!(a.err(), b.err(), "{args:?}");
        }
    }
    let before = c.git_ok(&bare, &["show-ref"]);
    let args = [
        "push",
        "--atomic",
        "origin",
        "HEAD~1:refs/heads/main",
        "feature",
    ];
    assert_eq!(c.pure(&p, &args).code, 1);
    assert_eq!(before, c.git_ok(&bare, &["show-ref"]));
    let result = c.pure(&p, &["push", "origin", "HEAD~1:refs/heads/main", "feature"]);
    assert_eq!(result.code, 1, "{}", result.err());
    assert_eq!(
        c.git_ok(&bare, &["rev-parse", "feature"]),
        c.git_ok(&p, &["rev-parse", "origin/feature"])
    );
    assert_eq!(
        c.git_ok(&bare, &["rev-parse", "main"]),
        c.git_ok(&p, &["rev-parse", "main"])
    );
}

#[test]
fn local_pack_limit_and_recovery() {
    let Some(c) = Ctx::new("push-limit") else {
        return;
    };
    let src = c.copy("work");
    let remote = c.dir("receiver.git");
    c.git_ok(&remote, &["init", "--bare", "-b", "main"]);
    c.git_ok(&remote, &["config", "receive.maxInputSize", "15"]);
    c.git_ok(&remote, &["config", "receive.unpackLimit", "1"]);
    let args = ["push", remote.to_str().unwrap(), "main"];
    let out = c.pure(&src, &args);
    assert_eq!(out.code, 1, "{}", out.err());
    assert!(out.err().contains("maximum allowed size"), "{}", out.err());
    let files = || {
        std::fs::read_dir(remote.join("objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>()
    };
    assert!(files().is_empty());
    assert!(c.git_ok(&remote, &["for-each-ref"]).is_empty());
    c.git_ok(&remote, &["config", "receive.maxInputSize", "0"]);
    c.pure_ok(&src, &args);
    let saved = files();
    assert_eq!(saved.len(), 2, "{saved:?}");
    assert!(saved.iter().all(|name| name.starts_with("pack-")));
    c.git_ok(&remote, &["fsck", "--strict"]);
}

#[test]
fn shallow_sender_and_receiver_preserve_existing_history() {
    let Some(c) = Ctx::new("shallow-push") else {
        return;
    };
    let d = c.dir("shallow");
    let source = c.fixture();
    c.git_ok(
        &d,
        &[
            "clone",
            "--depth=1",
            "--no-local",
            "-q",
            source.to_str().unwrap(),
            ".",
        ],
    );
    c.git_ok(&d, &["commit", "--allow-empty", "-qm", "new tip"]);
    let remote = c.dir("empty.git");
    c.git_ok(&remote, &["init", "-q", "--bare", "-b", "main"]);
    let args = ["push", remote.to_str().unwrap(), "main"];
    let result = c.pure(&d, &args);
    assert!(
        result.err().contains("shallow update not allowed"),
        "{}",
        result.err()
    );
    assert!(!remote.join("shallow").exists());
    c.git_ok(&remote, &["config", "receive.shallowUpdate", "true"]);
    std::fs::write(remote.join("shallow.lock"), b"busy").unwrap();
    assert!(!c.pure(&d, &args).ok());
    assert!(c.git_ok(&remote, &["for-each-ref"]).is_empty());
    assert_eq!(std::fs::read(remote.join("shallow.lock")).unwrap(), b"busy");
    std::fs::remove_file(remote.join("shallow.lock")).unwrap();
    c.pure_ok(&d, &args);
    assert_eq!(
        std::fs::read(remote.join("shallow")).unwrap(),
        std::fs::read(d.join(".git/shallow")).unwrap()
    );
    c.git_ok(&remote, &["fsck", "--strict"]);
    let full = c.dir("full.git");
    c.git_ok(
        &full,
        &["clone", "-q", "--bare", source.to_str().unwrap(), "."],
    );
    c.git_ok(&full, &["config", "receive.shallowUpdate", "true"]);
    c.pure_ok(&d, &["push", full.to_str().unwrap(), "main"]);
    assert!(!full.join("shallow").exists());
    c.git_ok(&full, &["fsck", "--strict"]);
}
