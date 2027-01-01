//! Compare sparse definitions, skip-worktree bits and physical checkouts with Git.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::{Path, PathBuf};
use support::*;

const PATHS: &[&str] = &[
    "root",
    "a/f",
    "a/b/file",
    "a/b/c/sub",
    "a/d/text",
    "a/d/c/sub",
    "e/f/g/x",
    "top/x",
    "a/with[]/x",
];
fn fixture(ctx: &Ctx, name: &str) -> PathBuf {
    let d = ctx.dir(name);
    ctx.git_init(&d, &[]);
    for p in PATHS {
        write(&d, p, &format!("{p}\n"));
    }
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "base"]);
    ctx.git_ok(&d, &["switch", "-qc", "other"]);
    write(&d, "e/f/g/x", "changed\n");
    write(&d, "top/new", "new\n");
    write(&d, "a/b/file", "included\n");
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "change inside and out"]);
    ctx.git_ok(&d, &["switch", "-q", "main"]);
    d
}
fn compare(ctx: &Ctx, g: &Path, p: &Path) {
    for f in PATHS
        .iter()
        .chain(["top/new", ".git/info/sparse-checkout"].iter())
    {
        assert_eq!(
            std::fs::read(g.join(f)).ok(),
            std::fs::read(p.join(f)).ok(),
            "{f}"
        );
    }
    for args in [
        &["ls-files", "-t", "-s"][..],
        &["status", "--porcelain"],
        &["write-tree"],
        &["config", "--get", "core.sparsecheckout"],
        &["config", "--get", "core.sparsecheckoutcone"],
    ] {
        assert_eq!(ctx.git_ok(g, args), ctx.git_ok(p, args), "{args:?}");
    }
    ctx.same(g, p, &["sparse-checkout", "list"]);
    ctx.same(g, p, &["ls-files", "-t"]);
    ctx.same(g, p, &["status", "--porcelain"]);
    ctx.same(g, p, &["status"]);
}

#[test]
fn cone_and_noncone() {
    let Some(ctx) = Ctx::new("sparse") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    for args in [
        &["init", "--cone"][..],
        &["set", "a/b", "e/f/g"],
        &["add", "a/d"],
        &["set", "--skip-checks", "a/with[]", "a/b"],
        &["add", "a"],
        &["set", "--no-cone", "/*", "!/*/", "/a/", "!/a/*/", "/a/b/"],
        &["add", "top"],
        &["reapply"],
        &["disable"],
    ] {
        let args = [&["sparse-checkout"][..], args].concat();
        let (_, o) = ctx.same(&g, &p, &args);
        assert!(o.ok(), "{}", o.err());
        compare(&ctx, &g, &p);
    }
}

#[test]
fn paths_and_switch() {
    let Some(ctx) = Ctx::new("sparse-switch") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    let args = ["sparse-checkout", "set", "--stdin"];
    let (a, b) = ctx.both_stdin(&g, &p, &args, b"a/b\n");
    assert_same(&args, &a, &b);
    compare(&ctx, &g, &p);
    for nul in [false, true] {
        let mut args = vec!["sparse-checkout", "check-rules"];
        if nul {
            args.push("-z");
        }
        let files = PATHS.join(if nul { "\0" } else { "\n" });
        let (a, b) = ctx.both_stdin(&g, &p, &args, files.as_bytes());
        if a.ok() {
            assert_same(&args, &a, &b);
        }
    }
    for name in ["other", "main"] {
        ctx.same(&g, &p, &["switch", "-q", name]);
        compare(&ctx, &g, &p);
    }
    for d in [&g, &p] {
        write(d, "a/b/file", "dirty\n");
        write(d, "a/d/text", "unstaged outside\n");
        write(d, "a/f", "staged\n");
        ctx.git_ok(d, &["add", "a/f"]);
    }
    ctx.same(&g, &p, &["sparse-checkout", "set", "top"]);
    compare(&ctx, &g, &p);
    for d in [&g, &p] {
        assert_eq!(std::fs::read(d.join("a/b/file")).unwrap(), b"dirty\n");
        assert_eq!(
            std::fs::read(d.join("a/d/text")).unwrap(),
            b"unstaged outside\n"
        );
    }
    ctx.same(&g, &p, &["sparse-checkout", "disable"]);
    compare(&ctx, &g, &p);
}

#[test]
fn sparse_preflight() {
    let Some(ctx) = Ctx::new("sparse-safe") else {
        return;
    };
    let p = fixture(&ctx, "pure");
    let before = std::fs::read(p.join(".git/index")).unwrap();
    write(&p, ".git/config.worktree.lock", "held");
    assert!(!ctx.pure(&p, &["sparse-checkout", "set", "a/b"]).ok());
    assert_eq!(std::fs::read(p.join(".git/index")).unwrap(), before);
    assert!(!p.join(".git/info/sparse-checkout").exists());
    assert_eq!(
        std::fs::read(p.join(".git/config.worktree.lock")).unwrap(),
        b"held"
    );
    for f in PATHS {
        assert!(p.join(f).is_file());
    }
    std::fs::remove_file(p.join(".git/config.worktree.lock")).unwrap();
    ctx.pure_ok(&p, &["sparse-checkout", "set", "a/b"]);
    #[cfg(unix)]
    {
        let outside = ctx.dir("outside");
        std::os::unix::fs::symlink(&outside, p.join("top")).unwrap();
        assert!(!ctx.pure(&p, &["sparse-checkout", "disable"]).ok());
        assert!(!outside.join("x").exists());
        assert!(p.join("top").is_symlink());
    }
}

#[test]
fn staging_and_reset() {
    let Some(ctx) = Ctx::new("sparse-stage") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    ctx.same(&g, &p, &["sparse-checkout", "set", "a/b"]);
    for d in [&g, &p] {
        write(d, "a/b/file", "edited\n");
    }
    ctx.same(&g, &p, &["add", "-u"]);
    compare(&ctx, &g, &p);
    for d in [&g, &p] {
        write(d, "root", "edited root\n");
    }
    ctx.same(&g, &p, &["commit", "-qam", "edit"]);
    ctx.same(&g, &p, &["rev-parse", "HEAD"]);
    compare(&ctx, &g, &p);
    ctx.same(&g, &p, &["reset", "--hard", "other"]);
    compare(&ctx, &g, &p);
}

#[test]
fn linked_checkout_isolation() {
    let Some(ctx) = Ctx::new("sparse-linked") else {
        return;
    };
    let p = fixture(&ctx, "pure");
    ctx.git_ok(&p, &["config", "core.worktree", ".."]);
    let other = ctx.dir("linked");
    ctx.git_ok(
        &p,
        &["worktree", "add", "-q", other.to_str().unwrap(), "other"],
    );
    ctx.pure_ok(&other, &["sparse-checkout", "set", "a/b"]);
    assert_eq!(
        ctx.git_ok(&p, &["config", "--get", "core.worktree"]).trim(),
        ".."
    );
    assert!(!ctx.git(&other, &["config", "--get", "core.worktree"]).ok());
    for d in [&p, &other] {
        assert_eq!(ctx.git_ok(d, &["status"]), ctx.pure_ok(d, &["status"]));
    }
    assert!(p.join("top/x").is_file());
    assert!(!other.join("top/x").exists());
    assert!(!p.join(".git/info/sparse-checkout").exists());
}

#[test]
fn sparse_index_both_directions() {
    let Some(ctx) = Ctx::new("sparse-index") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    let setup = ["sparse-checkout", "set", "--sparse-index", "a/b"];
    if !ctx.git(&g, &setup).ok() {
        return;
    }
    ctx.pure_ok(&p, &setup);
    let raw = ["ls-files", "--sparse", "-ts"];
    let verify = || {
        let want = ctx.git_ok(&g, &raw);
        assert!(want.contains("S 040000"));
        assert_eq!(want, ctx.pure_ok(&p, &raw));
        assert_eq!(want, ctx.git_ok(&p, &raw));
        ctx.same(&g, &p, &["write-tree"]);
        compare(&ctx, &g, &p);
        ctx.git_ok(&p, &["fsck", "--no-dangling"]);
    };
    verify();
    ctx.same(&g, &p, &["switch", "-q", "other"]);
    verify();
    for d in [&g, &p] {
        ctx.git_ok(d, &["update-index", "--index-version=4"]);
        write(d, "a/b/file", "edited in cone\n");
    }
    ctx.same(&g, &p, &["add", "a/b/file"]);
    verify();
    ctx.same(&g, &p, &["commit", "-qm", "inside"]);
    verify();
    ctx.same(&g, &p, &["sparse-checkout", "reapply", "--no-sparse-index"]);
    assert!(!ctx.pure_ok(&p, &raw).contains("S 040000"));
    compare(&ctx, &g, &p);
    ctx.same(&g, &p, &["sparse-checkout", "reapply", "--sparse-index"]);
    verify();
    ctx.same(&g, &p, &["sparse-checkout", "disable"]);
    compare(&ctx, &g, &p);
}

#[test]
fn compact_sha256() {
    let Some(ctx) = Ctx::new("sparse256") else {
        return;
    };
    let p = ctx.dir("repo");
    if !ctx.git(&p, &["init", "-q", "--object-format=sha256"]).ok() {
        return;
    }
    ctx.pin_config(&p);
    write(&p, "dir/sub/file", "example\n");
    write(&p, "root", "root\n");
    ctx.git_ok(&p, &["add", "."]);
    ctx.git_ok(&p, &["commit", "-qm", "one"]);
    if !ctx
        .git(&p, &["sparse-checkout", "set", "--sparse-index"])
        .ok()
    {
        return;
    }
    let raw = ["ls-files", "--sparse", "-ts"];
    let orig = std::fs::read(p.join(".git/index")).unwrap();
    let idx = puregit::index::Index::parse(puregit::oid::HashAlgo::Sha256, &orig).unwrap();
    assert!(idx.is_sparse());
    assert_eq!(idx.serialize(), orig);
    assert_eq!(ctx.git_ok(&p, &raw), ctx.pure_ok(&p, &raw));
    let tree = ctx.git_ok(&p, &["write-tree"]);
    assert_eq!(tree, ctx.pure_ok(&p, &["write-tree"]));
    ctx.pure_ok(&p, &["sparse-checkout", "reapply"]);
    assert!(ctx.git_ok(&p, &raw).contains("S 040000"));
    assert_eq!(tree, ctx.git_ok(&p, &["write-tree"]));
    assert!(ctx.pure_ok(&p, &["status", "--porcelain"]).is_empty());
    write(&p, "dir/sub/file", "visible edit\n");
    assert_eq!(
        ctx.pure_ok(&p, &["status", "--porcelain"]),
        " M dir/sub/file\n"
    );
}
