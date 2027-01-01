//! Compare both the displayed choices and the selected index/worktree snapshots.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::PathBuf;
use support::*;

fn fixture(ctx: &Ctx, name: &str) -> PathBuf {
    let d = ctx.dir(name);
    ctx.git_init(&d, &[]);
    let text: String = (1..=30).map(|i| format!("{i}\n")).collect();
    write(&d, "f", &text);
    write(&d, "g", "foo\n");
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "first"]);
    let mut lines: Vec<_> = text.lines().collect();
    lines[1] = "aa";
    lines[5] = "bb";
    lines[19] = "cc";
    write(&d, "f", &(lines.join("\n") + "\n"));
    write(&d, "g", "bar\n");
    d
}

#[test]
fn stage_split_unstage_and_discard() {
    let Some(ctx) = Ctx::new("patch") else { return };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    for (args, input) in [
        (&["add", "-p"][..], "s\ny\nn\nn\ny\n"),
        (&["reset", "-p"], "n\ny\n"),
        (&["add", "-p", "--", "f"], "j\ny\nn\n"),
        (&["restore", "-p", "--staged"], "n\ny\n"),
        (&["restore", "-p", "--", "f"], "y\nn\n"),
        (&["checkout", "-p", "--", "g"], "n\n"),
        (&["add", "-p"], "q\n"),
        (&["add", "-p"], "a\na\n"),
        (&["add", "-p"], ""),
        (&["reset", "-p"], "a\na\n"),
        (&["commit", "-p", "-qm", "chosen"], "n\ny\ny\n"),
    ] {
        let (a, b) = ctx.both_stdin(&g, &p, args, input.as_bytes());
        assert_same(args, &a, &b);
        assert_eq!(
            ctx.git_ok(&g, &["write-tree"]),
            ctx.git_ok(&p, &["write-tree"]),
            "{args:?}"
        );
        assert_eq!(
            ctx.git_ok(&g, &["diff"]),
            ctx.git_ok(&p, &["diff"]),
            "{args:?}"
        );
        assert_eq!(
            ctx.git_ok(&g, &["rev-parse", "HEAD"]),
            ctx.git_ok(&p, &["rev-parse", "HEAD"]),
            "{args:?}"
        );
    }
}
#[test]
fn deletion_addition_binary_and_no_final_newline() {
    let Some(ctx) = Ctx::new("patch-edge") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    for d in [&g, &p] {
        write(d, "new", "new data");
        ctx.git_ok(d, &["add", "-N", "new"]);
        std::fs::remove_file(d.join("g")).unwrap();
        write(d, "bin", "\0before");
        ctx.git_ok(d, &["add", "bin"]);
        write(d, "bin", "\0after");
    }
    for path in ["bin", "new", "g", "missing"] {
        let args = ["add", "-p", path];
        let (a, b) = ctx.both_stdin(&g, &p, &args, b"y\n");
        assert_same(&args, &a, &b);
        assert_eq!(
            ctx.git_ok(&g, &["ls-files", "-s"]),
            ctx.git_ok(&p, &["ls-files", "-s"])
        );
    }
}

#[test]
fn failed_commit_keeps_index_untouched() {
    let Some(ctx) = Ctx::new("patch-failed") else {
        return;
    };
    let d = fixture(&ctx, "repo");
    let before = std::fs::read(d.join(".git/index")).unwrap();
    let head = ctx.git_ok(&d, &["rev-parse", "HEAD"]);
    let o = ctx.run_full(
        Tool::Pure,
        &d,
        &["commit", "-p"],
        Some(b"y\nn\nn\n"),
        &[("GIT_EDITOR", "false")],
    );
    assert!(!o.ok());
    assert_eq!(std::fs::read(d.join(".git/index")).unwrap(), before);
    assert_eq!(ctx.git_ok(&d, &["rev-parse", "HEAD"]), head);
    assert!(!d.join(".git/index.lock").exists());
}

#[cfg(unix)]
#[test]
fn concurrent_worktree_edit_survives_discard() {
    use std::os::unix::fs::PermissionsExt;
    let Some(ctx) = Ctx::new("patch-changed") else {
        return;
    };
    let d = fixture(&ctx, "repo");
    let editor = ctx.root().join("editor");
    std::fs::write(&editor, b"#!/bin/sh\necho concurrent >g\n").unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let o = ctx.run_full(
        Tool::Pure,
        &d,
        &["restore", "-p", "g"],
        Some(b"e\n"),
        &[("GIT_EDITOR", editor.to_str().unwrap())],
    );
    assert!(!o.ok());
    assert!(o.err().contains("changed while selecting"), "{}", o.err());
    assert_eq!(std::fs::read(d.join("g")).unwrap(), b"concurrent\n");
}

#[test]
fn git_applies_binary_patch_and_reverse() {
    let Some(ctx) = Ctx::new("binary-patch") else {
        return;
    };
    let d = ctx.dir("repo");
    ctx.git_init(&d, &[]);
    let data: Vec<_> = (0..=255u8).cycle().take(8192).collect();
    std::fs::write(d.join("data"), &data).unwrap();
    std::fs::write(d.join("old"), b"\0foo").unwrap();
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "before"]);
    let mut edited = data.clone();
    edited[1024..1027].copy_from_slice(b"new");
    std::fs::write(d.join("data"), &edited).unwrap();
    std::fs::remove_file(d.join("old")).unwrap();
    std::fs::write(d.join("new"), b"\0hello").unwrap();
    ctx.git_ok(&d, &["add", "."]);
    let expected = ctx.git_ok(&d, &["write-tree"]);
    let patch = ctx.pure(&d, &["diff", "--binary", "--cached"]);
    assert!(patch.ok(), "{}", patch.err());
    assert!(patch.out().contains("GIT binary patch\ndelta "));
    ctx.git_ok(&d, &["reset", "--hard", "HEAD"]);
    for args in [
        &["apply", "--index", "-"][..],
        &["apply", "--index", "-R", "-"],
    ] {
        let o = ctx.run_full(Tool::Git, &d, args, Some(&patch.stdout), &[]);
        assert!(o.ok(), "{args:?} {}", o.err());
        let tree = if args.len() == 3 {
            expected.clone()
        } else {
            ctx.git_ok(&d, &["rev-parse", "HEAD^{tree}"])
        };
        assert_eq!(ctx.git_ok(&d, &["write-tree"]), tree);
    }
}

#[test]
fn patch_checkout_and_index_together() {
    let Some(ctx) = Ctx::new("patch-both") else {
        return;
    };
    for answer in ["y\nn\n", "n\ny\ny\n", "n\ny\nn\n"] {
        let g = fixture(&ctx, "git");
        let p = fixture(&ctx, "pure");
        for d in [&g, &p] {
            ctx.git_ok(d, &["add", "f"]);
            let bytes = std::fs::read_to_string(d.join("f"))
                .unwrap()
                .replace("cc", "other");
            write(d, "f", &bytes);
        }
        let args = ["restore", "--staged", "--worktree", "-p", "--", "f"];
        let (a, b) = ctx.both_stdin(&g, &p, &args, answer.as_bytes());
        assert_same(&args, &a, &b);
        for args in [&["diff"][..], &["diff", "--cached"], &["write-tree"]] {
            assert_eq!(ctx.git_ok(&g, args), ctx.git_ok(&p, args), "{answer}");
        }
    }
}

#[test]
fn patch_from_tree() {
    let Some(ctx) = Ctx::new("patch-source") else {
        return;
    };
    for args in [
        &["checkout", "-p", "HEAD~", "--", "f"][..],
        &["restore", "-p", "--source=HEAD~", "--worktree", "--", "f"],
        &["restore", "-p", "--source=HEAD~", "--staged", "--", "f"],
        &["restore", "-p", "--source=HEAD~", "-SW", "--", "f"],
        &["reset", "-p", "HEAD~", "--", "f"],
        &["checkout", "-p", "HEAD", "--", "f"],
        &["restore", "-p", "--source=HEAD", "--", "f"],
    ] {
        let g = fixture(&ctx, "git");
        let p = fixture(&ctx, "pure");
        for d in [&g, &p] {
            if args.contains(&"HEAD") || args.contains(&"--source=HEAD") {
                ctx.git_ok(d, &["add", "f"]);
            } else {
                ctx.git_ok(d, &["commit", "-qam", "second"]);
            }
        }
        let (a, b) = ctx.both_stdin(&g, &p, args, b"y\nn\n");
        assert_same(args, &a, &b);
        for what in [&["diff"][..], &["diff", "--cached"], &["write-tree"]] {
            assert_eq!(ctx.git_ok(&g, what), ctx.git_ok(&p, what), "{args:?}");
        }
    }
}

#[test]
fn stash_selected_changes() {
    let Some(ctx) = Ctx::new("patch-stash") else {
        return;
    };
    for (args, answer) in [
        (&["stash", "-p"][..], "y\nn\ny\n"),
        (
            &["stash", "push", "--patch", "-m", "mine", "--", "f"],
            "n\ny\n",
        ),
        (
            &["stash", "push", "-p", "--no-keep-index"],
            "s\nn\ny\nn\ny\n",
        ),
        (&["stash", "-p"], "q\n"),
        (&["stash", "-p", "-u"], ""),
    ] {
        let g = fixture(&ctx, "git");
        let p = fixture(&ctx, "pure");
        for d in [&g, &p] {
            ctx.git_ok(d, &["add", "g"]);
            let bytes = std::fs::read_to_string(d.join("g")).unwrap() + "again\n";
            write(d, "g", &bytes);
        }
        let (a, b) = ctx.both_stdin(&g, &p, args, answer.as_bytes());
        assert_same(args, &a, &b);
        for what in [
            &["diff"][..],
            &["diff", "--cached"],
            &["write-tree"],
            &["stash", "list"],
        ] {
            assert_eq!(ctx.git_ok(&g, what), ctx.git_ok(&p, what), "{args:?}");
        }
        if b.ok() {
            assert_eq!(
                ctx.git_ok(&g, &["rev-parse", "refs/stash"]),
                ctx.git_ok(&p, &["rev-parse", "refs/stash"]),
                "{args:?}"
            );
        }
    }
}

#[test]
fn staging_menu() {
    let Some(ctx) = Ctx::new("menu") else { return };
    for script in [
        "q\n",
        "s\n2\n1-2\n-2\n\n6\n1\nr\n*\ns\nq\n",
        "a\n1,2\n\nr\n1\n\nh\nq\n",
        "p\n*\ny\nn\ny\ns\nq\n",
        "u\nf\n\ns\nq\n",
    ] {
        let g = fixture(&ctx, "git");
        let p = fixture(&ctx, "pure");
        for d in [&g, &p] {
            write(d, "abc1", "new\n");
            write(d, "abcde", "two\n");
        }
        let args = ["add", "-i"];
        let (a, b) = ctx.both_stdin(&g, &p, &args, script.as_bytes());
        assert_same(&args, &a, &b);
        assert_eq!(
            ctx.git_ok(&g, &["write-tree"]),
            ctx.git_ok(&p, &["write-tree"])
        );
        assert_eq!(ctx.git_ok(&g, &["diff"]), ctx.git_ok(&p, &["diff"]));
    }
}
