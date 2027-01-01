//! Apply real patches in both directions and compare worktree and index state.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::PathBuf;
use support::*;

fn fixture(ctx: &Ctx, name: &str) -> PathBuf {
    let d = ctx.dir(name);
    ctx.git_init(&d, &[]);
    write(&d, "a", "hello\n");
    write(&d, "space file", "rename\n");
    write(&d, "t", "a\nb\n");
    write(&d, "empty", "");
    write(&d, "tail", "no newline");
    let data: Vec<_> = (0..=255u8).cycle().take(4096).collect();
    std::fs::write(d.join("bin"), data).unwrap();
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "before"]);
    d
}

fn patch(ctx: &Ctx) -> Vec<u8> {
    let d = fixture(ctx, "source");
    write(&d, "a", "hello\nworld\n");
    write(&d, "tail", "new tail");
    ctx.git_ok(&d, &["mv", "space file", "another file"]);
    ctx.git_ok(&d, &["rm", "-q", "t", "empty"]);
    write(&d, "nested/file", "new\n");
    write(&d, "other", "");
    write(&d, "ü.txt", "test\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("a", d.join("link")).unwrap();
    let mut data = std::fs::read(d.join("bin")).unwrap();
    data[28..33].copy_from_slice(b"hello");
    std::fs::write(d.join("bin"), data).unwrap();
    ctx.git_ok(&d, &["add", "."]);
    ctx.git(&d, &["diff", "--cached", "--binary"]).stdout
}

#[test]
fn apply_and_reverse() {
    let Some(ctx) = Ctx::new("apply") else { return };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    let patch = patch(&ctx);
    for args in [
        &["apply", "--stat", "--summary", "--numstat"][..],
        &["apply", "--numstat", "-z"],
        &["apply", "--check"],
        &["apply", "--check", "--index"],
        &["apply", "--index"],
        &["apply", "--check", "-R", "--index"],
        &["apply", "--index", "-R"],
        &["apply", "--cached"],
        &["apply", "-R", "--cached"],
        &["apply"],
        &["apply", "-R"],
    ] {
        let (a, b) = ctx.both_stdin(&g, &p, args, &patch);
        assert_same(args, &a, &b);
        assert!(a.ok(), "{args:?}: {}", a.err());
        for inspect in [
            &["write-tree"][..],
            &["diff", "--binary"],
            &["status", "--porcelain"],
            &["ls-files", "-s"],
        ] {
            assert_eq!(
                ctx.git_ok(&g, inspect),
                ctx.git_ok(&p, inspect),
                "{args:?} {inspect:?}"
            );
        }
    }
}

#[test]
fn check_and_reject_unsafe_or_incomplete_patches() {
    let Some(ctx) = Ctx::new("apply-safety") else {
        return;
    };
    let d = fixture(&ctx, "pure");
    let orig = ctx.git_ok(&d, &["write-tree"]);
    for bad in [
        "../outside",
        ".git/config",
        "nested/../../escape",
        "nested/.git/config",
    ] {
        let data = format!("--- /dev/null\n+++ b/{bad}\n@@ -0,0 +1 @@\n+overwrite\n");
        let o = ctx.run_full(
            Tool::Pure,
            &d,
            &["apply", "--index"],
            Some(data.as_bytes()),
            &[],
        );
        assert!(!o.ok());
    }
    let input=b"--- a/a\n+++ b/a\n@@ -1 +1 @@\n-hello\n+bye\n--- a/t\n+++ b/t\n@@ -1,2 +1 @@\n-a\n-b\n+replaced\n";
    let mut corrupt = input.to_vec();
    let n = corrupt.len();
    corrupt[n - 15] = b'z';
    let result = ctx.run_full(Tool::Pure, &d, &["apply", "--index"], Some(&corrupt), &[]);
    assert!(!result.ok());
    assert_eq!(std::fs::read(d.join("a")).unwrap(), b"hello\n");
    write(&d, "t.lock", "another writer");
    let result = ctx.run_full(Tool::Pure, &d, &["apply", "--index"], Some(input), &[]);
    assert!(!result.ok());
    assert_eq!(std::fs::read(d.join("t.lock")).unwrap(), b"another writer");
    assert_eq!(std::fs::read(d.join("a")).unwrap(), b"hello\n");
    assert_eq!(std::fs::read(d.join("t")).unwrap(), b"a\nb\n");
    assert_eq!(ctx.git_ok(&d, &["write-tree"]), orig);
    assert!(!d.join(".git/index.lock").exists());
    assert!(!ctx.root().join("outside").exists());
}

#[test]
fn plain_unified_paths_and_whitespace() {
    let Some(ctx) = Ctx::new("apply-unified") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    let data = b"--- a\n+++ a\n@@ -1 +1,2 @@\n hello\n+added   \n";
    let args = ["apply", "--whitespace=fix", "-p0", "-"];
    let (a, b) = ctx.both_stdin(&g, &p, &args, data);
    assert_same(&args, &a, &b);
    assert_eq!(ctx.git_ok(&g, &["diff"]), ctx.git_ok(&p, &["diff"]));
    let args = ["apply", "--index", "-p0"];
    let (a, b) = ctx.both_stdin(&g, &p, &args, data);
    assert_same(&args, &a, &b);
    assert!(!a.ok());
}

#[cfg(unix)]
#[test]
fn refuses_symlink_parent_and_untracked_destinations() {
    let Some(ctx) = Ctx::new("apply-links") else {
        return;
    };
    let d = fixture(&ctx, "pure");
    let outside = ctx.dir("other");
    std::os::unix::fs::symlink(&outside, d.join("link")).unwrap();
    write(&d, "untracked", "keep\n");
    for path in ["link/file", "untracked"] {
        let data = format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+new\n");
        let result = ctx.run_full(Tool::Pure, &d, &["apply"], Some(data.as_bytes()), &[]);
        assert!(!result.ok());
    }
    assert!(!outside.join("file").exists());
    assert_eq!(std::fs::read(d.join("untracked")).unwrap(), b"keep\n");
}

#[test]
fn apply_copies_and_selected_paths() {
    let Some(ctx) = Ctx::new("apply-copy") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    let data=b"diff --git a/a b/copy\nsimilarity index 100%\ncopy from a\ncopy to copy\ndiff --git a/t b/t\n--- a/t\n+++ b/t\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n";
    for args in [
        &["apply", "--index", "--include=copy"][..],
        &["apply", "--index", "--exclude=copy"],
        &["apply", "-R", "--include=copy"],
    ] {
        let (a, b) = ctx.both_stdin(&g, &p, args, data);
        assert_same(args, &a, &b);
        assert_eq!(
            ctx.git_ok(&g, &["write-tree"]),
            ctx.git_ok(&p, &["write-tree"])
        );
    }
    assert_eq!(std::fs::read(p.join("copy")).unwrap(), b"hello\n");
}

fn diverged(ctx: &Ctx, name: &str, local: usize) -> (PathBuf, Vec<u8>) {
    let d = ctx.dir(name);
    ctx.git_init(&d, &[]);
    let text = |edits: &[(usize, &str)]| {
        (1..=20)
            .map(|i| {
                let line = edits
                    .iter()
                    .find(|(n, _)| *n == i)
                    .map_or_else(|| i.to_string(), |(_, s)| s.to_string());
                format!("{line}\n")
            })
            .collect::<String>()
    };
    write(&d, "a", &text(&[]));
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "base"]);
    write(&d, "a", &text(&[(2, "second"), (17, "seventeen")]));
    let patch = ctx.git(&d, &["diff"]).stdout;
    write(&d, "a", &text(&[(local, "other")]));
    ctx.git_ok(&d, &["commit", "-qam", "local"]);
    (d, patch)
}

#[test]
fn rejected_hunks() {
    let Some(ctx) = Ctx::new("reject") else {
        return;
    };
    for option in ["--index", "--cached", "--check", "--verbose", "-R"] {
        let (g, patch) = diverged(&ctx, "git", 2);
        let (p, _) = diverged(&ctx, "pure", 2);
        let args = ["apply", "--reject", option];
        let (a, b) = ctx.both_stdin(&g, &p, &args, &patch);
        assert_same(&args, &a, &b);
        for f in ["a", "a.rej"] {
            assert_eq!(
                std::fs::read(g.join(f)).ok(),
                std::fs::read(p.join(f)).ok(),
                "{option} {f}"
            );
        }
        assert_eq!(
            ctx.git_ok(&g, &["ls-files", "-s"]),
            ctx.git_ok(&p, &["ls-files", "-s"])
        );
    }
    let (p, patch) = diverged(&ctx, "existing", 2);
    write(&p, "a.rej", "keep");
    let out = ctx.run_full(Tool::Pure, &p, &["apply", "--reject"], Some(&patch), &[]);
    assert_eq!(out.code, 1);
    assert_eq!(std::fs::read(p.join("a.rej")).unwrap(), b"keep");
    assert_eq!(ctx.git_ok(&p, &["diff"]), "");
}
