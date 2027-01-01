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
