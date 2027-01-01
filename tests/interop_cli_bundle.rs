//! Bundle round trips and incremental offline transfers with Git.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::PathBuf;
use support::*;

fn source(ctx: &Ctx, extra: &[&str]) -> PathBuf {
    let src = ctx.dir("source");
    ctx.git_init(&src, extra);
    write(&src, "a", "first\n");
    ctx.git_ok(&src, &["add", "a"]);
    ctx.git_ok(&src, &["commit", "-qm", "first"]);
    ctx.git_ok(&src, &["tag", "base"]);
    write(&src, "a", "second\n");
    ctx.git_ok(&src, &["commit", "-qam", "second"]);
    src
}

#[test]
fn round_trip_versions_and_clone() {
    let Some(ctx) = Ctx::new("bundle-full") else {
        return;
    };
    let src = source(&ctx, &[]);
    for version in ["--version=2", "--version=3"] {
        let git = ctx.git(&src, &["bundle", "create", version, "git.bundle", "--all"]);
        if git.code != 0 && version == "--version=3" {
            continue;
        }
        assert_eq!(git.code, 0, "{}", git.err());
        ctx.pure_ok(&src, &["bundle", "create", version, "pure.bundle", "--all"]);
        for file in ["git.bundle", "pure.bundle"] {
            ctx.same(&src, &src, &["bundle", "list-heads", file]);
            ctx.same(
                &src,
                &src,
                &["bundle", "list-heads", file, "refs/heads/main"],
            );
            ctx.same(&src, &src, &["bundle", "verify", file]);
            ctx.same(&src, &src, &["bundle", "verify", "-q", file]);
        }
        assert_eq!(
            ctx.git_ok(&src, &["bundle", "list-heads", "git.bundle"]),
            ctx.git_ok(&src, &["bundle", "list-heads", "pure.bundle"])
        );
    }
    let head = ctx.git_ok(&src, &["rev-parse", "HEAD"]);
    ctx.git_ok(&src, &["clone", "-q", "pure.bundle", "from-pure"]);
    ctx.pure_ok(&src, &["clone", "-q", "git.bundle", "from-git"]);
    for copy in ["from-pure", "from-git"] {
        let dir = src.join(copy);
        assert_eq!(ctx.git_ok(&dir, &["rev-parse", "HEAD"]), head);
        assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"second\n");
        ctx.git_ok(&dir, &["fsck", "--full"]);
    }
}

#[test]
fn incremental_and_missing_prerequisites() {
    let Some(ctx) = Ctx::new("bundle-incremental") else {
        return;
    };
    let src = source(&ctx, &[]);
    ctx.git_ok(&src, &["bundle", "create", "base.bundle", "base"]);
    ctx.git_ok(&src, &["bundle", "create", "git.bundle", "base..main"]);
    ctx.pure_ok(&src, &["bundle", "create", "pure.bundle", "base..main"]);
    let dir = ctx.dir("recipient");
    ctx.git_init(&dir, &[]);
    for path in ["../source/git.bundle", "../source/pure.bundle"] {
        ctx.same(&dir, &dir, &["bundle", "verify", path]);
        ctx.same(&dir, &dir, &["bundle", "unbundle", path]);
        assert_ne!(ctx.pure(&dir, &["fetch", path, "main:main"]).code, 0);
        assert_ne!(ctx.git(&dir, &["rev-parse", "--verify", "main"]).code, 0);
    }
    ctx.pure_ok(
        &dir,
        &[
            "fetch",
            "../source/base.bundle",
            "refs/tags/base:refs/tags/base",
        ],
    );
    for path in ["../source/git.bundle", "../source/pure.bundle"] {
        ctx.same(&dir, &dir, &["bundle", "verify", path]);
    }
    ctx.pure_ok(&dir, &["fetch", "../source/git.bundle", "main:topic"]);
    assert_eq!(
        ctx.git_ok(&dir, &["rev-parse", "topic"]),
        ctx.git_ok(&src, &["rev-parse", "HEAD"])
    );
    ctx.git_ok(&dir, &["bundle", "unbundle", "../source/pure.bundle"]);
    ctx.git_ok(&dir, &["fsck", "--full"]);
}

#[test]
fn bundle_stdio_and_failed_create_do_not_replace_files() {
    let Some(ctx) = Ctx::new("bundle-stdio") else {
        return;
    };
    let src = source(&ctx, &[]);
    let out = ctx.pure(&src, &["bundle", "create", "-", "HEAD"]);
    assert!(out.ok(), "{}", out.err());
    let dest = ctx.dir("dest");
    ctx.git_init(&dest, &[]);
    let result = ctx.run_full(
        Tool::Pure,
        &dest,
        &["bundle", "unbundle", "-"],
        Some(&out.stdout),
        &[],
    );
    assert!(result.ok(), "{}", result.err());
    let head = ctx.git_ok(&src, &["rev-parse", "HEAD"]);
    ctx.git_ok(&dest, &["cat-file", "-e", head.trim()]);
    write(&src, "old.bundle", "keep");
    assert_ne!(
        ctx.pure(&src, &["bundle", "create", "old.bundle", "HEAD..main"])
            .code,
        0
    );
    assert_eq!(std::fs::read(src.join("old.bundle")).unwrap(), b"keep");
    assert!(!src.join("old.bundle.lock").exists());
}

#[test]
fn sha256_and_invalid_tips() {
    let Some(ctx) = Ctx::new("bundle-sha256") else {
        return;
    };
    let probe = ctx.dir("probe");
    if !ctx.git(&probe, &["init", "--object-format=sha256"]).ok() {
        return;
    }
    let src = source(&ctx, &["--object-format=sha256"]);
    ctx.pure_ok(&src, &["bundle", "create", "bundle", "--all"]);
    ctx.git_ok(&src, &["bundle", "verify", "bundle"]);
    ctx.git_ok(&src, &["clone", "-q", "bundle", "copy"]);
    ctx.git_ok(&src.join("copy"), &["fsck", "--full"]);
    let bytes = ctx.git(&src, &["bundle", "create", "-", "main"]).stdout;
    let mut invalid = bytes.clone();
    let hash = ctx.git_ok(&src, &["rev-parse", "HEAD"]);
    let offset = invalid
        .windows(64)
        .position(|w| w == hash.trim().as_bytes())
        .unwrap();
    invalid[offset..offset + 64].fill(b'1');
    std::fs::write(src.join("broken"), invalid).unwrap();
    let dest = ctx.dir("dest");
    ctx.git_init(&dest, &["--object-format=sha256"]);
    assert_ne!(
        ctx.pure(&dest, &["fetch", "../source/broken", "main:topic"])
            .code,
        0
    );
    assert_ne!(ctx.git(&dest, &["rev-parse", "--verify", "topic"]).code, 0);
    for header in [
        "# v2 git bundle\n1111111111111111111111111111111111111111 refs/heads/../../bad\n\n",
        "# v3 git bundle\n@unknown\n1111111111111111111111111111111111111111 HEAD\n\n",
        "# v3 git bundle\n@object-format=sha256\n1234 HEAD\n\n",
    ] {
        let out = ctx.run_full(
            Tool::Pure,
            &src,
            &["bundle", "list-heads", "-"],
            Some(header.as_bytes()),
            &[],
        );
        assert_ne!(out.code, 0);
    }
}

#[test]
fn clone_seeds_bundles_before_origin() {
    let Some(c) = Ctx::new("seed-bundle") else {
        return;
    };
    let src = source(&c, &[]);
    c.git_ok(&src, &["branch", "previous", "base"]);
    c.git_ok(
        &src,
        &["bundle", "create", "base.bundle", "previous", "base"],
    );
    c.git_ok(&src, &["bundle", "create", "more.bundle", "base..main"]);
    write(
        &src,
        "list",
        r#"[bundle]
    version = 1
    mode = all
[bundle "more"]
    uri = more.bundle
[bundle "base"]
    uri = base.bundle
"#,
    );
    let (g, p) = (c.dir("git"), c.dir("pure"));
    let mut legacy = false;
    for file in ["base.bundle", "list"] {
        let uri = src.join(file);
        let args = [
            "clone",
            "-q",
            "--no-local",
            "--bundle-uri",
            uri.to_str().unwrap(),
            src.to_str().unwrap(),
            file,
        ];
        let git = c.git(&g, &args);
        if git.code == 129 {
            return;
        } // Git before 2.38
        assert!(git.ok(), "{}", git.err());
        c.pure_ok(&p, &args);
        let (gd, pd) = (g.join(file), p.join(file));
        let expected = c.git_ok(&gd, &["show-ref"]);
        let actual = c.git_ok(&pd, &["show-ref"]);
        // Git 2.39 imports only branches under refs/bundles/<name>
        // and can skip a relative-URI list entirely. Detect that layout
        // on the standalone bundle. Check every seeded ref against the
        // source and compare all ordinary refs with Git in either case.
        if file == "base.bundle" {
            legacy = expected
                .lines()
                .any(|line| line.ends_with(" refs/bundles/previous"));
        }
        if legacy {
            let base = c.git_ok(&src, &["rev-parse", "base"]);
            let mut seeded = String::new();
            if file == "list" {
                let tip = c.git_ok(&src, &["rev-parse", "main"]);
                seeded.push_str(&format!("{} refs/bundles/heads/main\n", tip.trim()));
            }
            seeded.push_str(&format!(
                "{0} refs/bundles/heads/previous\n{0} refs/bundles/tags/base\n",
                base.trim()
            ));
            for line in expected
                .lines()
                .filter(|line| line.contains(" refs/bundles/"))
            {
                let branch = line.replace(" refs/bundles/", " refs/bundles/heads/");
                assert!(seeded.lines().any(|entry| entry == branch));
            }
            for line in expected
                .lines()
                .filter(|line| !line.contains(" refs/bundles/"))
            {
                seeded.push_str(line);
                seeded.push('\n');
            }
            assert_eq!(seeded, actual);
        } else {
            assert_eq!(expected, actual);
        }
        assert_eq!(std::fs::read(pd.join("a")).unwrap(), b"second\n");
        c.git_ok(&pd, &["fsck", "--strict"]);
    }
    let uri = src.join("base.bundle");
    let result = c.pure(
        &p,
        &[
            "clone",
            "--depth=1",
            "--bundle-uri",
            uri.to_str().unwrap(),
            src.to_str().unwrap(),
            "bad",
        ],
    );
    assert_eq!(result.code, 128);
    assert!(!p.join("bad").exists());
}

#[test]
fn broken_bundle_cannot_supply_a_false_tip() {
    let Some(c) = Ctx::new("seed-broken") else {
        return;
    };
    let src = source(&c, &[]);
    c.git_ok(&src, &["bundle", "create", "source.bundle", "main"]);
    let mut data = std::fs::read(src.join("source.bundle")).unwrap();
    let start = data.iter().position(|&b| b == b'\n').unwrap() + 1;
    data[start..start + 40].fill(b'1');
    let uri = src.join("broken.bundle");
    std::fs::write(&uri, data).unwrap();
    let p = c.dir("pure");
    let res = c.pure(
        &p,
        &[
            "clone",
            "-q",
            "--bundle-uri",
            uri.to_str().unwrap(),
            src.to_str().unwrap(),
            ".",
        ],
    );
    assert!(res.ok(), "{}", res.err());
    assert!(
        res.err()
            .contains("failed to fetch objects from bundle URI")
    );
    assert!(c.git_ok(&p, &["for-each-ref", "refs/bundles"]).is_empty());
    assert_eq!(
        c.git_ok(&src, &["rev-parse", "HEAD"]),
        c.git_ok(&p, &["rev-parse", "HEAD"])
    );
    c.git_ok(&p, &["fsck", "--strict"]);
}

#[cfg(feature = "http")]
#[test]
fn http_bundle_list_uses_same_origin_relative_links() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let Some(c) = Ctx::new("http-seed") else {
        return;
    };
    let src = source(&c, &[]);
    c.git_ok(&src, &["bundle", "create", "source.bundle", "main"]);
    let body = std::fs::read(src.join("source.bundle")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}/dir/list", listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let list=b"[bundle]\nversion=1\nmode=any\n[bundle \"first\"]\nuri=file:///absent\n[bundle \"next\"]\nuri=seed.bundle\n";
        for (path, bytes) in [
            ("/dir/list", list.as_slice()),
            ("/dir/seed.bundle", body.as_slice()),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&stream).lines();
            let first = lines.next().unwrap().unwrap();
            assert!(first.starts_with(&format!("GET {path} ")), "{first}");
            for line in lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            stream.write_all(bytes).unwrap();
        }
    });
    let p = c.dir("pure");
    let res = c.pure(
        &p,
        &[
            "clone",
            "-q",
            "--bundle-uri",
            &uri,
            src.to_str().unwrap(),
            ".",
        ],
    );
    assert!(res.ok(), "{}", res.err());
    assert_eq!(
        c.git_ok(&src, &["rev-parse", "HEAD"]),
        c.git_ok(&p, &["rev-parse", "refs/bundles/heads/main"])
    );
    worker.join().unwrap();
}

#[test]
fn nested_lists_share_prerequisites_and_stop_cycles() {
    let Some(c) = Ctx::new("seed-nested") else {
        return;
    };
    let src = source(&c, &[]);
    std::fs::create_dir(src.join("parts")).unwrap();
    c.git_ok(&src, &["bundle", "create", "base.bundle", "base"]);
    c.git_ok(
        &src,
        &["bundle", "create", "parts/more.bundle", "base..main"],
    );
    write(
        &src,
        "list",
        "[bundle]\nversion = 1\nmode = all\n[bundle \"a\"]\nuri=parts/list\n[bundle \"b\"]\nuri=base.bundle\n",
    );
    write(
        &src,
        "parts/list",
        "[bundle]\nversion = 1\nmode = any\n[bundle \"a\"]\nuri=list\n[bundle \"b\"]\nuri=more.bundle\n",
    );
    let dest = c.dir("nested");
    c.pure_ok(
        &dest,
        &[
            "clone",
            "-q",
            "--bundle-uri",
            src.join("list").to_str().unwrap(),
            src.to_str().unwrap(),
            ".",
        ],
    );
    for (name, rev) in [("tags/base", "base"), ("heads/main", "main")] {
        assert_eq!(
            c.git_ok(&dest, &["rev-parse", &format!("refs/bundles/{name}")]),
            c.git_ok(&src, &["rev-parse", rev])
        );
    }
    c.git_ok(&dest, &["fsck", "--strict"]);
}

#[test]
fn filtered_lists_only_install_matching_promisor_packs() {
    let Some(c) = Ctx::new("seed-filter") else {
        return;
    };
    let src = source(&c, &[]);
    c.git_ok(&src, &["config", "uploadpack.allowfilter", "true"]);
    c.git_ok(&src, &["bundle", "create", "full.bundle", "base"]);
    if !c
        .git(
            &src,
            &[
                "bundle",
                "create",
                "partial.bundle",
                "--filter=blob:none",
                "main",
            ],
        )
        .ok()
    {
        return;
    }
    write(
        &src,
        "list",
        "[bundle]\nversion=1\nmode=all\n[bundle \"full\"]\nuri=full.bundle\n[bundle \"partial\"]\nfilter=blob:none\nuri=partial.bundle\n",
    );
    let list = src.join("list");
    let mut args = vec![
        "clone",
        "--no-local",
        "--no-checkout",
        "-q",
        "--bundle-uri",
        list.to_str().unwrap(),
        src.to_str().unwrap(),
        ".",
    ];
    let full = c.dir("complete");
    c.pure_ok(&full, &args);
    assert_eq!(
        c.git_ok(
            &full,
            &["for-each-ref", "--format=%(refname)", "refs/bundles"]
        ),
        "refs/bundles/tags/base\n"
    );
    let partial = c.dir("partial");
    args.insert(1, "--filter=blob:none");
    c.pure_ok(&partial, &args);
    assert_eq!(
        c.git_ok(
            &partial,
            &["for-each-ref", "--format=%(refname)", "refs/bundles"]
        ),
        "refs/bundles/heads/main\n"
    );
    let missing = c.git_ok(
        &partial,
        &["rev-list", "--objects", "--missing=print", "HEAD"],
    );
    assert_eq!(
        missing.lines().filter(|line| line.starts_with('?')).count(),
        2,
        "{missing}"
    );
    assert!(
        std::fs::read_dir(partial.join(".git/objects/pack"))
            .unwrap()
            .flatten()
            .any(|e| e.path().extension().is_some_and(|x| x == "promisor"))
    );
    c.git_ok(&partial, &["fsck", "--strict"]);
    assert_eq!(c.pure_ok(&partial, &["show", "HEAD:a"]), "second\n");

    // A blobless header cannot excuse a missing tree.
    c.git_ok(
        &src,
        &[
            "bundle",
            "create",
            "treeless.bundle",
            "--filter=tree:0",
            "main",
        ],
    );
    let mut data = std::fs::read(src.join("treeless.bundle")).unwrap();
    let n = data.windows(6).position(|v| v == b"tree:0").unwrap();
    data.splice(n..n + 6, b"blob:none".iter().copied());
    std::fs::write(src.join("partial.bundle"), data).unwrap();
    let fallback = c.dir("incomplete");
    c.pure_ok(&fallback, &args);
    assert!(
        c.git_ok(&fallback, &["for-each-ref", "refs/bundles"])
            .is_empty()
    );
    c.git_ok(&fallback, &["fsck", "--strict"]);
}

#[test]
fn creation_tokens_skip_old_bundles_and_retry_unavailable_updates() {
    let Some(c) = Ctx::new("seed-tokens") else {
        return;
    };
    let src = source(&c, &[]);
    c.git_ok(&src, &["bundle", "create", "old.bundle", "main"]);
    let initial = "[bundle]\nversion=1\nmode=all\nheuristic=creationToken\n[bundle \"old\"]\nuri=old.bundle\ncreationToken=10\n";
    write(&src, "list", initial);
    let dest = c.dir("tokens");
    c.pure_ok(
        &dest,
        &[
            "clone",
            "-q",
            "--bundle-uri",
            src.join("list").to_str().unwrap(),
            src.to_str().unwrap(),
            ".",
        ],
    );
    let get_token = || c.git_ok(&dest, &["config", "fetch.bundleCreationToken"]);
    assert_eq!(get_token(), "10\n");
    assert_eq!(
        c.git_ok(&dest, &["config", "fetch.bundleURI"]).trim(),
        src.join("list").to_str().unwrap()
    );
    let prev = c.git_ok(&src, &["rev-parse", "main"]);
    let bundled = || c.git_ok(&dest, &["rev-parse", "refs/bundles/heads/main"]);
    assert_eq!(bundled(), prev);
    // Old entries are unavailable, but the previously recorded token
    // makes them unnecessary. An unavailable new bundle must be retried.
    std::fs::remove_file(src.join("old.bundle")).unwrap();
    write(&src, "a", "third\n");
    c.git_ok(&src, &["commit", "-qam", "third"]);
    write(
        &src,
        "list",
        &format!("{initial}[bundle \"new\"]\nuri=new.bundle\ncreationToken=20\n"),
    );
    c.pure_ok(&dest, &["fetch", "-q"]);
    let next = c.git_ok(&src, &["rev-parse", "main"]);
    assert_eq!(c.git_ok(&dest, &["rev-parse", "origin/main"]), next);
    assert_eq!(get_token(), "10\n");
    assert_eq!(bundled(), prev);
    c.git_ok(&src, &["bundle", "create", "new.bundle", "main~1..main"]);
    c.pure_ok(&dest, &["fetch", "--dry-run"]);
    assert_eq!(get_token(), "10\n");
    assert_eq!(bundled(), prev);
    c.pure_ok(&dest, &["fetch", "-q"]);
    assert_eq!(get_token(), "20\n");
    assert_eq!(bundled(), next);
    c.git_ok(&dest, &["fsck", "--strict"]);
}
