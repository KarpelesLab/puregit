//! Script-oriented staging operations compared with Git.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::*;

fn check(ctx: &Ctx, cmd: &[&str], input: Option<&[u8]>) {
    let (g, p) = (ctx.root().join("g"), ctx.root().join("p"));
    let git = ctx.run_full(Tool::Git, &g, cmd, input, &[]);
    let pure = ctx.run_full(Tool::Pure, &p, cmd, input, &[]);
    assert_eq!(
        (git.code, git.out()),
        (pure.code, pure.out()),
        "{cmd:?}\ngit {}\npuregit {}",
        git.err(),
        pure.err()
    );
    for args in [
        &["ls-files", "-svz"][..],
        &["ls-files", "--unmerged"],
        &["ls-files", "-t"],
    ] {
        let expected = ctx.git_ok(&g, args);
        assert_eq!(
            expected,
            ctx.git_ok(&p, args),
            "git reading both after {cmd:?}"
        );
        assert_eq!(
            expected,
            ctx.pure_ok(&p, args),
            "puregit reading its index after {cmd:?}"
        );
    }
}

fn setup(ctx: &Ctx) {
    for dir in [ctx.dir("g"), ctx.dir("p")] {
        ctx.git_init(&dir, &[]);
        write(&dir, "a", "one\n");
        write(&dir, "d/b", "two\n");
        ctx.git_ok(&dir, &["add", "."]);
        ctx.git_ok(&dir, &["commit", "-qm", "initial"]);
        write(&dir, "a", "another\n");
        write(&dir, "new", "three\n");
    }
}

#[test]
fn staging_and_flags() {
    let Some(ctx) = Ctx::new("index-flags") else {
        return;
    };
    setup(&ctx);
    let run = |args: &[&str]| check(&ctx, &[&["update-index"][..], args].concat(), None);
    run(&["--refresh"]);
    run(&["--assume-unchanged", "a"]);
    run(&["--refresh"]);
    run(&["--really-refresh"]);
    run(&["--no-assume-unchanged", "a"]);
    run(&["--skip-worktree", "d/b"]);
    run(&["--index-version=4"]);
    run(&["--show-index-version"]);
    run(&["--no-skip-worktree", "d/b"]);
    run(&["new"]);
    run(&["--verbose", "--add", "new", "a"]);
    run(&["--chmod=+x", "a"]);
    run(&["--chmod=-x", "a"]);
    run(&["--force-remove", "new"]);
    for dir in [ctx.root().join("g"), ctx.root().join("p")] {
        std::fs::remove_file(dir.join("d/b")).unwrap();
    }
    run(&["--remove", "d/b"]);
    run(&["--refresh"]);
    check(
        &ctx,
        &["update-index", "--add", "-z", "--stdin"],
        Some(b"new\0a\0"),
    );
    run(&["--index-version", "2"]);
    run(&["--show-index-version"]);
}

#[test]
fn direct_cache_and_stages() {
    let Some(ctx) = Ctx::new("index-info") else {
        return;
    };
    setup(&ctx);
    let g = ctx.root().join("g");
    let a = ctx.git_ok(&g, &["rev-parse", "HEAD:a"]);
    let b = ctx.git_ok(&g, &["rev-parse", "HEAD:d/b"]);
    let (a, b) = (a.trim(), b.trim());
    check(
        &ctx,
        &["update-index", "--add", "--cacheinfo", "100644", a, "other"],
        None,
    );
    check(
        &ctx,
        &["update-index", "--cacheinfo", &format!("100755,{b},other")],
        None,
    );
    let info = format!(
        "0 {}\ta\n100644 {a} 1\ta\n100644 {b} 2\ta\n100644 {a} 3\ta\n100644 blob {b}\tx\n",
        "0".repeat(40)
    );
    check(
        &ctx,
        &["update-index", "--index-info"],
        Some(info.as_bytes()),
    );
    let info = format!("0 {}\ta\0100644 {b}\ta\0", "0".repeat(40));
    check(
        &ctx,
        &["update-index", "-z", "--index-info"],
        Some(info.as_bytes()),
    );
    let p = ctx.root().join("p");
    let previous = std::fs::read(p.join(".git/index")).unwrap();
    check(
        &ctx,
        &["update-index", "--index-info"],
        Some(format!("100644 {b}\tadded\nbad\n").as_bytes()),
    );
    assert_eq!(previous, std::fs::read(p.join(".git/index")).unwrap());
    assert!(!p.join(".git/index.lock").exists());
}

#[test]
fn split_index_updates() {
    let Some(ctx) = Ctx::new("split-index") else {
        return;
    };
    setup(&ctx);
    let (g, p) = (ctx.root().join("g"), ctx.root().join("p"));
    for d in [&g, &p] {
        ctx.git_ok(d, &["config", "splitIndex.maxPercentChange", "100"]);
        for n in 0..150 {
            write(d, &format!("dir/{n:03}"), "base\n");
        }
        ctx.git_ok(d, &["add", "dir"]);
        ctx.git_ok(d, &["update-index", "--index-version=4"]);
        ctx.git_ok(d, &["update-index", "--split-index"]);
        ctx.git_ok(d, &["update-index", "--force-remove", "dir/051", "dir/128"]);
        ctx.git_ok(d, &["add", "a"]);
    }
    let shared = |dir: &std::path::Path| {
        let args = ["rev-parse", "--shared-index-path"];
        let name = ctx.git_ok(dir, &args);
        assert_eq!(name, ctx.pure_ok(dir, &args));
        name
    };
    let original = shared(&p);
    assert!(!original.is_empty());
    ctx.same(&g, &p, &["ls-files", "-ts"]);
    check(&ctx, &["update-index", "--add", "new"], None);
    assert_eq!(original, shared(&p));
    check(&ctx, &["update-index", "--force-remove", "dir/071"], None);
    check(
        &ctx,
        &["update-index", "--assume-unchanged", "dir/146"],
        None,
    );
    check(&ctx, &["update-index", "--skip-worktree", "dir/003"], None);
    ctx.same(&g, &p, &["write-tree"]);
    ctx.same(&g, &p, &["status", "--porcelain"]);
    check(&ctx, &["update-index", "--no-split-index"], None);
    assert!(shared(&p).is_empty());
    check(&ctx, &["update-index", "--split-index"], None);
    let base = shared(&p);
    assert!(!base.is_empty());
    let size = |name: &str| std::fs::metadata(p.join(name.trim())).unwrap().len();
    assert!(size(".git/index") * 4 < size(&base));
    let id = ctx.git_ok(&g, &["rev-parse", "HEAD:a"]);
    let id = id.trim();
    let rows = format!(
        "0 {}\ta\n100644 {id} 1\ta\n100644 {id} 3\ta\n",
        "0".repeat(40)
    );
    check(
        &ctx,
        &["update-index", "--index-info"],
        Some(rows.as_bytes()),
    );
    check(&ctx, &["update-index", "--split-index"], None);
    check(&ctx, &["add", "a"], None);
    ctx.same(&g, &p, &["write-tree"]);
    ctx.git_ok(&p, &["fsck", "--no-dangling"]);
}

#[test]
fn configured_split_index_and_missing_base() {
    let Some(ctx) = Ctx::new("split-config") else {
        return;
    };
    for algo in ["sha1", "sha256"] {
        let p = ctx.dir(algo);
        if !ctx
            .git(&p, &["init", "-q", &format!("--object-format={algo}")])
            .ok()
        {
            continue;
        }
        ctx.pin_config(&p);
        ctx.git_ok(&p, &["config", "core.splitIndex", "true"]);
        write(&p, "a", "one\n");
        ctx.pure_ok(&p, &["add", "a"]);
        let shared = || {
            ctx.git_ok(&p, &["rev-parse", "--shared-index-path"])
                .trim()
                .to_owned()
        };
        let original = shared();
        assert!(!original.is_empty());
        write(&p, "b", "two\n");
        ctx.pure_ok(&p, &["add", "b"]);
        let name = shared();
        assert_ne!(original, name);
        assert_eq!(ctx.git_ok(&p, &["ls-files"]), "a\nb\n");
        ctx.git_ok(&p, &["commit", "-qm", "base"]);
        ctx.pure_ok(&p, &["fsck"]);
        let name = shared();
        let before = std::fs::read(p.join(".git/index")).unwrap();
        let bytes = std::fs::read(p.join(&name)).unwrap();
        std::fs::remove_file(p.join(&name)).unwrap();
        assert!(!ctx.pure(&p, &["add", "a"]).ok());
        assert_eq!(std::fs::read(p.join(".git/index")).unwrap(), before);
        std::fs::write(p.join(&name), std::fs::read(p.join(original)).unwrap()).unwrap();
        assert!(!ctx.pure(&p, &["ls-files"]).ok());
        std::fs::write(p.join(name), bytes).unwrap();
        ctx.git_ok(&p, &["config", "core.splitIndex", "false"]);
        ctx.pure_ok(&p, &["update-index", "--force-write-index"]);
        assert!(shared().is_empty());
        assert_eq!(ctx.git_ok(&p, &["ls-files"]), "a\nb\n");
    }
}

#[test]
fn alternate_split_index() {
    let Some(ctx) = Ctx::new("split-alternate") else {
        return;
    };
    let p = ctx.dir("repo");
    ctx.git_init(&p, &[]);
    ctx.git_ok(&p, &["config", "core.splitIndex", "true"]);
    let env = [("GIT_INDEX_FILE", "alternate-index")];
    write(&p, "first", "one\n");
    ctx.git_ok_env(&p, &["add", "first"], &env);
    write(&p, "second", "two\n");
    for args in [
        &["ls-files", "--stage"][..],
        &["add", "second"],
        &["fsck", "--no-dangling"],
        &["write-tree"],
    ] {
        let out = ctx.run_full(Tool::Pure, &p, args, None, &env);
        assert!(out.ok(), "{args:?} {}", out.err());
        if args[0] != "add" {
            assert_eq!(out.out(), ctx.git_ok_env(&p, args, &env));
        }
    }
    assert!(!p.join(".git/index").exists());
    assert_eq!(ctx.git_ok_env(&p, &["ls-files"], &env), "first\nsecond\n");
}

#[test]
fn write_tree_prefix_and_missing_objects() {
    let Some(ctx) = Ctx::new("tree-prefix") else {
        return;
    };
    setup(&ctx);
    let (g, p) = (ctx.root().join("g"), ctx.root().join("p"));
    for d in [&g, &p] {
        for path in ["d.rs", "d-a", "d0", "d/child/file", "d/child.txt"] {
            write(d, path, path);
        }
        ctx.git_ok(d, &["add", "."]);
    }
    for prefix in [
        "",
        "d",
        "d/",
        "d/child",
        "d//child/",
        "d/b",
        "./d",
        "/d/",
        "missing",
    ] {
        ctx.same_err(&g, &p, &["write-tree", &format!("--prefix={prefix}")]);
    }
    ctx.same(&g, &p, &["write-tree", "--prefix", "d/"]);
    for d in [&g, &p] {
        ctx.git_ok(
            d,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "100644,abcd000000000000000000000000000000000000,absent",
            ],
        );
    }
    ctx.same_err(&g, &p, &["write-tree"]);
    ctx.same(&g, &p, &["write-tree", "--missing-ok"]);
}

#[test]
fn staging_with_filemode_disabled() {
    let Some(ctx) = Ctx::new("index-filemode") else {
        return;
    };
    setup(&ctx);
    for name in ["g", "p"] {
        let d = ctx.root().join(name);
        ctx.git_ok(&d, &["config", "core.filemode", "false"]);
        ctx.git_ok(&d, &["update-index", "--chmod=+x", "a", "d/b"]);
        write(&d, "a", "small update\n");
        write(&d, "d/b", &"b".repeat(160 * 1024));
        set_exec(&d.join("new"));
    }
    check(&ctx, &["add", "a", "d/b", "new"], None);
    check(&ctx, &["update-index", "--chmod=-x", "a"], None);
    check(&ctx, &["add", "--renormalize", "a", "d/b"], None);

    // Resolve with our version, the common ancestor, or only their
    // version available. The settings apply even without an executable bit.
    let id = ctx.git_ok(&ctx.root().join("g"), &["rev-parse", "HEAD:a"]);
    let info = format!(
        "0 {z}\ta\n100755 {id} 1\ta\n100644 {id} 3\ta\n\
         0 {z}\td/b\n100755 {id} 3\td/b\n\
         0 {z}\tnew\n100644 {id} 1\tnew\n100755 {id} 2\tnew\n",
        z = "0".repeat(40),
        id = id.trim(),
    );
    check(
        &ctx,
        &["update-index", "--index-info"],
        Some(info.as_bytes()),
    );
    check(&ctx, &["add", "a", "d/b", "new"], None);
}

#[test]
fn resolve_undo_cross_tool_round_trip() {
    let Some(ctx) = Ctx::new("resolve-undo") else {
        return;
    };
    setup(&ctx);
    let (g, p) = (ctx.root().join("g"), ctx.root().join("p"));
    let a = ctx.git_ok(&g, &["rev-parse", "HEAD:a"]);
    let b = ctx.git_ok(&g, &["rev-parse", "HEAD:d/b"]);
    let (a, b) = (a.trim(), b.trim());
    let info = format!(
        "0 {z}\ta\n100644 {a} 1\ta\n100755 {b} 2\ta\n100644 {a} 3\ta\n0 {z}\td/b\n100644 {a} 2\td/b\n100644 {b} 3\td/b\n",
        z = "0".repeat(40)
    );
    check(
        &ctx,
        &["update-index", "--index-info"],
        Some(info.as_bytes()),
    );
    check(&ctx, &["add", "a", "d/b"], None);
    let args = ["ls-files", "--resolve-undo"];
    let expected = ctx.git_ok(&g, &args);
    assert_eq!(expected.lines().count(), 5);
    assert_eq!(ctx.git_ok(&p, &args), expected);
    assert_eq!(ctx.pure_ok(&g, &args), expected);
    for flag in ["-z", "-s", "-t", "--cached", "--unmerged"] {
        ctx.same(&g, &p, &["ls-files", "--resolve-undo", flag]);
    }
    check(&ctx, &["update-index", "--unresolve", "a"], None);
    ctx.same(&g, &p, &args);
    assert_eq!(ctx.git_ok(&p, &args).lines().count(), 2);
    assert_eq!(std::fs::read(p.join("a")).unwrap(), b"another\n");
    check(&ctx, &["update-index", "--clear-resolve-undo"], None);
    assert!(ctx.git_ok(&p, &args).is_empty());
}

#[test]
fn staged_file_times_and_link_placeholders() {
    let Some(c) = Ctx::new("link-placeholder") else {
        return;
    };
    let (g, p) = (c.dir("g"), c.dir("p"));
    for d in [&g, &p] {
        c.git_init(d, &[]);
        c.git_ok(d, &["config", "core.symlinks", "false"]);
        write(d, "target", "test\n");
        let oid = c
            .run_full(
                Tool::Git,
                d,
                &["hash-object", "-w", "--stdin"],
                Some(b"target"),
                &[],
            )
            .out();
        c.git_ok(
            d,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "120000",
                oid.trim(),
                "link",
            ],
        );
    }
    assert!(c.same(&g, &p, &["checkout-index", "link"]).1.ok());
    for d in [&g, &p] {
        assert!(d.join("link").symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read(d.join("link")).unwrap(), b"target");
        write(d, "link", "changed");
    }
    c.same(&g, &p, &["status", "--porcelain"]);
    c.same(&g, &p, &["diff"]);
    c.same(&g, &p, &["add", "link", "target"]);
    assert_eq!(
        c.git_ok(&g, &["ls-files", "-s"]),
        c.git_ok(&p, &["ls-files", "-s"])
    );
    let index = puregit::Repository::open(&p).unwrap().index().unwrap();
    for entry in index.entries {
        let path = p.join(std::str::from_utf8(&entry.path).unwrap());
        let stamp = path
            .metadata()
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(entry.mtime, (stamp.as_secs() as u32, stamp.subsec_nanos()));
        assert_ne!(entry.ctime, (0, 0));
    }
}

#[cfg(any(unix, windows))]
#[test]
fn native_links_when_enabled() {
    let Some(c) = Ctx::new("native-links") else {
        return;
    };
    let d = c.dir("repo");
    c.git_init(&d, &[]);
    write(&d, "dir/target", "test\n");
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file("dir/target", d.join("probe")).is_err() {
        return;
    }
    c.git_ok(&d, &["config", "core.symlinks", "true"]);
    let oid = c
        .run_full(
            Tool::Git,
            &d,
            &["hash-object", "-w", "--stdin"],
            Some(b"dir/target"),
            &[],
        )
        .out();
    c.git_ok(
        &d,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "120000",
            oid.trim(),
            "link",
        ],
    );
    c.pure_ok(&d, &["checkout-index", "link"]);
    assert!(d.join("link").is_symlink());
    assert_eq!(std::fs::read(d.join("link")).unwrap(), b"test\n");
    c.pure_ok(&d, &["add", "link"]);
    assert_eq!(c.git_ok(&d, &["rev-parse", ":link"]), oid);
}
