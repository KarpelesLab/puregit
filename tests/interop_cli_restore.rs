//! Single-file operations in the work tree and index.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::fs;
use support::{Ctx, write};

#[test]
fn restore_worktree_index_and_both() {
    let Some(c) = Ctx::new("restore") else { return };
    let (g, p) = c.pair("restore");
    let head = c.git_ok(&p, &["rev-parse", "HEAD"]);
    for dir in [&g, &p] {
        write(dir, "a.txt", "first\n");
        write(dir, "dir/d.txt", "also staged\n");
        write(dir, "new", "new contents\n");
        c.git_ok(dir, &["add", "a.txt", "dir/d.txt", "new"]);
        write(dir, "a.txt", "changed after staging\n");
        write(dir, "dir/d.txt", "remaining change\n");
    }
    for args in [
        &["restore", "a.txt"][..],
        &["restore", "--staged", "a.txt"],
        &["restore", "--source=v1", "--worktree", "--", "a.txt"],
        &["checkout", "--", "dir/d.txt"],
        &["checkout", "v1", "--", "a.txt"],
        &["reset", "HEAD", "--", "a.txt"],
        &["reset", "--", "new"],
        &["restore", "-SW", "--source=v1", "--", "dir"],
        &["restore", "--staged", "--", "dir"],
        &["checkout", "HEAD", "--", "dir"],
        &["restore", "--", "unknown"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(c.state(&g), c.state(&p), "{args:?}");
        for file in ["a.txt", "dir/d.txt", "new", "dir/sub/c.txt"] {
            assert_eq!(
                fs::read(g.join(file)).ok(),
                fs::read(p.join(file)).ok(),
                "{args:?}: {file}"
            );
        }
        assert_eq!(head, c.git_ok(&p, &["rev-parse", "HEAD"]));
    }
}

#[test]
fn checkout_index_and_restore_stages() {
    let Some(c) = Ctx::new("stages") else { return };
    let (g, p) = c.pair("test");
    for dir in [&g, &p] {
        write(dir, "a.txt", "dirty");
    }
    c.same(&g, &p, &["checkout-index", "a.txt"]);
    assert_eq!(fs::read(p.join("a.txt")).unwrap(), b"dirty");
    c.same(&g, &p, &["checkout-index", "-f", "--", "a.txt"]);
    for dir in [&g, &p] {
        c.git_ok(dir, &["checkout", "-qb", "left"]);
        write(dir, "a.txt", "left\n");
        c.git_ok(dir, &["commit", "-am", "left"]);
        c.git_ok(dir, &["checkout", "-q", "main"]);
        write(dir, "a.txt", "right\n");
        c.git_ok(dir, &["commit", "-am", "right"]);
        assert!(!c.git(dir, &["merge", "left"]).ok());
    }
    for args in [
        &["restore", "a.txt"][..],
        &["restore", "--ours", "a.txt"],
        &["checkout", "--theirs", "--", "a.txt"],
        &["restore", "-SW", "a.txt"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(
            fs::read(g.join("a.txt")).unwrap(),
            fs::read(p.join("a.txt")).unwrap()
        );
        assert_eq!(c.state(&g), c.state(&p));
    }
}

#[test]
fn selection_is_checked_before_writing() {
    let Some(c) = Ctx::new("restore-check") else {
        return;
    };
    let p = c.copy("protect");
    write(&p, "a.txt", "keep this");
    let before = c.state(&p);
    assert!(!c.pure(&p, &["restore", "a.txt", "absent"]).ok());
    assert_eq!(fs::read(p.join("a.txt")).unwrap(), b"keep this");
    assert_eq!(before, c.state(&p));
    #[cfg(unix)]
    {
        let out = c.dir("outside");
        write(&out, "b.txt", "outside");
        fs::rename(p.join("dir"), p.join("other")).unwrap();
        std::os::unix::fs::symlink(&out, p.join("dir")).unwrap();
        assert!(!c.pure(&p, &["restore", "dir/b.txt"]).ok());
        assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"outside");
    }
}

#[test]
fn previous_checkout_uses_branch_names_and_detached_commits() {
    let Some(c) = Ctx::new("previous-checkout") else {
        return;
    };
    let (g, p) = c.pair("previous");
    for args in [
        &["switch", "-c", "sample", "HEAD~1"][..],
        &["rev-parse", "@{-1}", "@{-1}^", "@{-1}:a.txt"],
        &["rev-parse", "--symbolic-full-name", "@{-1}"],
        &["switch", "-"],
        &["rev-parse", "--abbrev-ref", "@{-1}"],
        &["checkout", "-"],
        &["checkout", "--detach", "main"],
        &["switch", "@{-1}"],
        &["rev-parse", "@{-1}", "@{-2}", "@{-3}"],
        &["rev-parse", "--abbrev-ref", "@{-1}"],
        &["checkout", "-"],
        &["switch", "-"],
    ] {
        let (git, pure) = c.same(&g, &p, args);
        assert!(git.ok(), "{args:?} {} {}", git.err(), pure.err());
        c.same(&g, &p, &["rev-parse", "--abbrev-ref", "HEAD"]);
        c.same(&g, &p, &["rev-parse", "HEAD"]);
    }
    c.same(&g, &p, &["switch", "main"]);
    c.same(&g, &p, &["switch", "sample"]);
    let (a, b) = c.same(&g, &p, &["merge", "--ff-only", "-"]);
    assert!(a.ok(), "{} {}", a.err(), b.err());
    c.same(&g, &p, &["rev-parse", "HEAD"]);
    for spec in [
        "@{-0}",
        "@{-999}",
        "@{-999999999999999999999999}",
        "HEAD@{18446744073709551615}",
    ] {
        assert_eq!(c.pure(&p, &["rev-parse", "--verify", "-q", spec]).code, 1);
    }
}
