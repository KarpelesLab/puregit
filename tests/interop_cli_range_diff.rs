//! Compare successive versions of a series, including exact matches,
//! reordered changes, edits, drops, new commits and merge resolutions.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::PathBuf;
use support::*;

fn fixture(ctx: &Ctx) -> PathBuf {
    let d = ctx.dir("series");
    ctx.git_init(&d, &[]);
    let git = |args: &[&str]| ctx.git_ok(&d, args);
    let base = "one\ntwo\nthree\nfour\nfive\nsix\n";
    write(&d, "a", base);
    git(&["add", "."]);
    git(&["commit", "-qm", "start"]);
    git(&["tag", "base"]);
    write(&d, "a", &format!("{base}seven foo\n"));
    git(&["commit", "-qam", "Added stuff", "-m", "Some body"]);
    for path in ["b", "c"] {
        write(&d, path, &format!("{path}\n"));
        git(&["add", "."]);
        git(&["commit", "-qm", &format!("Add {path}")]);
    }
    git(&["switch", "-qc", "other", "base"]);
    git(&["cherry-pick", "main~1"]);
    write(&d, "a", &format!("{base}seven foobar\n"));
    git(&["commit", "-qam", "Added more stuff", "-m", "Some body"]);
    write(&d, "x", "xyz\n");
    git(&["add", "."]);
    git(&["commit", "-qm", "Add x"]);
    d
}

#[test]
fn reordered_series_and_formats() {
    let Some(ctx) = Ctx::new("range") else { return };
    let d = fixture(&ctx);
    for args in [
        &["base", "main", "other"][..],
        &["main...other"],
        &["base..other", "base..main"],
        &["base..main~2", "other~2..other~1"],
        &["base", "main", "other", "--", "a"],
        &["base", "base", "main"],
        &["main...main"],
    ] {
        for opts in [
            &[][..],
            &["--abbrev=10", "--no-patch"],
            &["--creation-factor=1000", "-U0"],
        ] {
            ctx.same(&d, &d, &[&["range-diff"][..], opts, args].concat());
        }
    }
    for opt in [
        "--stat",
        "--shortstat",
        "--numstat",
        "--raw",
        "--patch-with-stat",
        "--patch-with-raw",
        "--name-only",
        "--name-status",
        "--word-diff",
        "--word-diff=porcelain",
        "--no-abbrev",
        "--left-only",
        "--right-only",
        "--color",
        "--quiet",
    ] {
        let args = ["range-diff", "--creation-factor=100", opt, "main...other"];
        if ctx.run(Tool::Git, &d, &args).ok() {
            ctx.same(&d, &d, &args);
        }
    }
    for opt in ["--raw", "--numstat", "--name-only", "--name-status"] {
        ctx.same(
            &d,
            &d,
            &[
                "range-diff",
                "-z",
                "--creation-factor=100",
                opt,
                "main...other",
            ],
        );
    }
}

#[test]
fn metadata_notes_and_invalid_ranges() {
    let Some(ctx) = Ctx::new("range-notes") else {
        return;
    };
    let d = fixture(&ctx);
    ctx.git_ok(&d, &["switch", "-qc", "changed", "main"]);
    ctx.git_ok(
        &d,
        &[
            "commit",
            "--amend",
            "--author",
            "Another <other@example.org>",
            "-qm",
            "New subject",
        ],
    );
    ctx.git_ok(&d, &["notes", "add", "-m", "extra note"]);
    for opt in [
        "--notes",
        "--no-notes",
        "--color",
        "--no-color",
        "--creation-factor=0",
    ] {
        ctx.same(&d, &d, &["range-diff", opt, "main~1", "main", "changed"]);
    }
    for args in [
        &["range-diff", "main"][..],
        &["range-diff", "main..main", "base..other"],
        &["range-diff", "--max-memory=1", "base", "main", "other"],
        &["range-diff", "--left-only", "--right-only", "main...other"],
    ] {
        let git = ctx.run(Tool::Git, &d, args);
        if !git.err_line().contains("unknown option") {
            ctx.same_err(&d, &d, args);
        }
    }
}

#[test]
fn merges_and_multiple_parents() {
    let Some(ctx) = Ctx::new("range-merges") else {
        return;
    };
    let d = fixture(&ctx);
    ctx.git_ok(&d, &["switch", "-qc", "left", "main~2"]);
    ctx.git_ok(&d, &["merge", "--no-ff", "other~2", "-m", "merge side"]);
    ctx.git_ok(&d, &["switch", "-qc", "right", "main~2"]);
    assert_eq!(ctx.run(Tool::Git, &d, &["merge", "other~1"]).code, 1);
    write(&d, "a", "resolved\n");
    ctx.git_ok(&d, &["commit", "-qam", "resolve conflict"]);
    for opt in [
        "--no-patch",
        "--diff-merges=first-parent",
        "--diff-merges=separate",
        "--diff-merges=off",
        "--remerge-diff",
    ] {
        let args = ["range-diff", opt, "base", "left", "right"];
        if ctx.run(Tool::Git, &d, &args).ok() {
            ctx.same(&d, &d, &args);
        }
    }
    assert!(ctx.git_ok(&d, &["status", "--porcelain"]).is_empty());
}
