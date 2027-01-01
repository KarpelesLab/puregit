//! Compare line attribution, rename handling, merge parents and raw output.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::{Path, PathBuf};
use support::*;

// Before 2.56 Git always reserved one column for marks. For these small
// fixtures, ask older Git for the current width and still compare every byte.
fn compare(ctx: &Ctx, dir: &Path, args: &[&str]) -> (Out, Out) {
    let (mut git, pure) = ctx.both(dir, dir, args);
    if git.ok()
        && git.stdout != pure.stdout
        && ctx
            .git_ok(dir, &["--version"])
            .strip_prefix("git version 2.")
            .and_then(|v| v.split('.').next()?.parse::<u32>().ok())
            .is_some_and(|minor| minor < 56)
    {
        let marks = git
            .stdout
            .split(|b| *b == b'\n')
            .map(|line| line.iter().take_while(|b| b"^*?".contains(b)).count())
            .max()
            .unwrap_or(0);
        if marks != 1 {
            let width = format!("core.abbrev={}", 6 + marks);
            git = ctx.git(dir, &[&["-c", &width][..], args].concat());
            assert!(git.ok());
        }
    }
    assert_same(args, &git, &pure);
    (git, pure)
}

fn fixture(ctx: &Ctx) -> PathBuf {
    let d = ctx.dir("repo");
    ctx.git_init(&d, &[]);
    write(
        &d,
        "file",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\nlast",
    );
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "first"]);
    write(
        &d,
        "file",
        "one\nsecond\nthird\nfour\nfive\nsix\nseven\neight\nnine\nten\nlast",
    );
    ctx.git_ok_env(
        &d,
        &["commit", "-qam", "second"],
        &[
            ("GIT_AUTHOR_NAME", "Jack"),
            ("GIT_AUTHOR_DATE", "1710000000 +0530"),
        ],
    );
    ctx.git_ok(&d, &["mv", "file", "name"]);
    ctx.git_ok(&d, &["commit", "-qm", "renamed"]);
    write(
        &d,
        "name",
        "one\nsecond\nthird\nfour\n  five\nsix\nseven\neight\nhere\nnine\nten\nlast",
    );
    ctx.git_ok(&d, &["commit", "-qam", "last"]);
    d
}

#[test]
fn blame_display_and_ranges() {
    let Some(ctx) = Ctx::new("blame") else { return };
    let d = fixture(&ctx);
    for args in [
        &["blame", "name"][..],
        &["blame", "-e", "-f", "-n", "-l", "name"],
        &["blame", "--root", "-s", "name"],
        &["blame", "--abbrev=0", "name"],
        &["blame", "--abbrev=3", "name"],
        &["blame", "-b", "-c", "name"],
        &["blame", "--no-follow", "-p", "name"],
        &["blame", "-w", "-t", "HEAD", "--", "name"],
        &["blame", "-p", "name"],
        &["blame", "--line-porcelain", "name"],
        &["blame", "--incremental", "HEAD", "name"],
        &["blame", "-L", "2,+3", "-L8,10", "--date=short", "name"],
        &["blame", "-L", "4,-2", "--abbrev=10", "name"],
        &["blame", "-L", "/second/,/four/", "--date=raw", "name"],
        &["blame", "-L", "7,99", "--date=unix", "name"],
        &["blame", "--date=iso-strict", "name"],
        &["blame", "-b", "HEAD~2", "file"],
        &["blame", "HEAD~2..HEAD", "--", "name"],
        &["annotate", "HEAD", "name"],
    ] {
        let (o, _) = compare(&ctx, &d, args);
        assert!(o.ok(), "{args:?} {}", o.err());
    }
    let root = ctx.pure_ok(&d, &["blame", "--root", "--abbrev=10", "name"]);
    let id = ctx.git_ok(&d, &["rev-parse", "HEAD~3"]);
    assert!(root.starts_with(&format!("{} ", &id[..10])));
    for args in [
        &["blame", "missing"][..],
        &["blame", "-L", "100,101", "name"],
        &["blame", "HEAD", "--", "missing"],
    ] {
        compare(&ctx, &d, args);
    }
    write(&d, "name", "one\ndirty\nthird\nfour\nfive\n");
    compare(&ctx, &d, &["blame", "-s", "name"]);
    compare(&ctx, &d, &["blame", "--date=short", "name"]);
    compare(&ctx, &d, &["blame", "--date=short", "HEAD", "name"]);
    let args = ["blame", "--contents", "-", "-s", "--", "name"];
    let (g, p) = ctx.both_stdin(&d, &d, &args, b"one\nsecond\nsomething else\n");
    assert_same(&args, &g, &p);
}

#[test]
fn blame_through_merge_and_mailmap() {
    let Some(ctx) = Ctx::new("blame-merge") else {
        return;
    };
    let d = fixture(&ctx);
    let file = std::fs::read_to_string(d.join("name")).unwrap();
    ctx.git_ok(&d, &["checkout", "-qb", "side"]);
    write(&d, "name", &file.replace("last", "side change"));
    ctx.git_ok(&d, &["commit", "-qam", "side"]);
    ctx.git_ok(&d, &["checkout", "-q", "main"]);
    write(&d, "name", &file.replace("one", "main change"));
    ctx.git_ok(&d, &["commit", "-qam", "main"]);
    ctx.git_ok(&d, &["merge", "-qm", "merge", "side"]);
    write(
        &d,
        ".mailmap",
        "Canonical <canon@example.com> <author@example.com>\n",
    );
    for arg in ["--first-parent", "-p", "-e", "--line-porcelain", "-w"] {
        compare(&ctx, &d, &["blame", arg, "--", "name"]);
        compare(
            &ctx,
            &d,
            &["blame", "--reverse", arg, "HEAD~2..HEAD", "--", "name"],
        );
    }
}

#[test]
fn blame_with_bloom_filters_and_function_ranges() {
    let Some(ctx) = Ctx::new("blame-graph") else {
        return;
    };
    let d = fixture(&ctx);
    write(&d, ".gitattributes", "*.rs diff=rust\n");
    write(
        &d,
        "code.rs",
        "impl Example {\n    fn first() {\n        run();\n    }\n    fn second() {}\n}\n",
    );
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "code"]);
    for i in 0..5 {
        write(&d, "other", &format!("{i}"));
        ctx.git_ok(&d, &["add", "."]);
        ctx.git_ok(&d, &["commit", "-qm", "other"]);
    }
    ctx.git_ok(
        &d,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    );
    for args in [
        &["blame", "-L:first", "code.rs"][..],
        &["blame", "--line-porcelain", "name"],
        &["blame", "-L1,3", "HEAD~3..HEAD", "name"],
    ] {
        assert!(compare(&ctx, &d, args).0.ok());
    }
}

#[test]
fn reverse_blame_across_rename_and_deletion() {
    let Some(ctx) = Ctx::new("blame-reverse") else {
        return;
    };
    let d = fixture(&ctx);
    for args in [
        &["blame", "--reverse", "HEAD~3", "file"][..],
        &[
            "blame",
            "--reverse",
            "--no-follow",
            "HEAD~3..HEAD",
            "--",
            "file",
        ],
        &[
            "blame",
            "--reverse",
            "--root",
            "-n",
            "HEAD~3..",
            "--",
            "file",
        ],
        &["blame", "--reverse", "-p", "HEAD~3..HEAD", "--", "file"],
        &[
            "blame",
            "-L2,8",
            "--reverse",
            "--line-porcelain",
            "HEAD~3..HEAD~1",
            "file",
        ],
        &["blame", "--reverse", "-w", "HEAD~3", "file"],
        &["blame", "--reverse", "HEAD", "name"],
        &["blame", "--reverse", "HEAD..HEAD~1", "name"],
    ] {
        assert!(compare(&ctx, &d, args).0.ok());
    }
    for args in [
        &["blame", "--reverse", "--", "name"][..],
        &["blame", "--reverse", "--contents=-", "HEAD", "name"],
        &[
            "blame",
            "--reverse",
            "--first-parent",
            "HEAD..HEAD~1",
            "name",
        ],
        &["blame", "--reverse", "HEAD..HEAD", "name"],
    ] {
        ctx.same_err(&d, &d, args);
    }
    ctx.git_ok(&d, &["rm", "name"]);
    ctx.git_ok(&d, &["commit", "-qm", "delete"]);
    ctx.git_ok(
        &d,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    );
    compare(
        &ctx,
        &d,
        &["blame", "--reverse", "-p", "HEAD~4..HEAD", "--", "file"],
    );
}

#[test]
fn ignored_revisions_and_annotations() {
    let Some(ctx) = Ctx::new("blame-ignore") else {
        return;
    };
    let d = fixture(&ctx);
    let second = ctx.git_ok(&d, &["rev-parse", "HEAD~2"]);
    write(
        &d,
        "ignore",
        &format!("# Formatting\n\n  {}  # skip\n", second.trim()),
    );
    write(&d, "bad", "HEAD\n");
    for args in [
        &["blame", "--ignore-rev", "missing", "name"][..],
        &["blame", "--ignore-rev", "HEAD:name", "name"],
        &["blame", "--ignore-revs-file", "bad", "name"],
        &["blame", "--ignore-revs-file", "missing", "name"],
    ] {
        ctx.same_err(&d, &d, args);
    }
    for config in ["false", "true"] {
        ctx.git_ok(&d, &["config", "blame.markIgnoredLines", config]);
        ctx.git_ok(&d, &["config", "blame.markUnblamableLines", config]);
        for flags in [
            &["--ignore-rev", "HEAD"][..],
            &["--ignore-rev", "HEAD~2", "-n"],
            &["--ignore-rev", "HEAD", "--line-porcelain"],
            &["--ignore-rev", "HEAD", "--incremental"],
            &["--ignore-revs-file=ignore", "-p"],
            &["--ignore-revs-file", "ignore", "-b"],
            &["--ignore-rev", "HEAD", "--ignore-revs-file", "ignore", "-l"],
            &["--ignore-rev=HEAD~2", "--no-ignore-rev"],
        ] {
            let args = [&["blame"][..], flags, &["--", "name"]].concat();
            assert!(compare(&ctx, &d, &args).0.ok());
        }
    }
    ctx.git_ok(&d, &["config", "blame.ignoreRevsFile", "ignore"]);
    compare(&ctx, &d, &["blame", "name"]);
    compare(&ctx, &d, &["blame", "--ignore-revs-file", "", "name"]);
}

#[test]
fn ignore_line_splits_and_reformatting() {
    let Some(ctx) = Ctx::new("blame-splits") else {
        return;
    };
    let d = ctx.dir("repo");
    ctx.git_init(&d, &[]);
    ctx.git_ok(&d, &["config", "blame.markIgnoredLines", "true"]);
    ctx.git_ok(&d, &["config", "blame.markUnblamableLines", "true"]);
    write(
        &d,
        "f",
        "alpha bravo charlie delta\nstable\nfn hello() {\nlet message = 123;\n}\n",
    );
    ctx.git_ok(&d, &["add", "f"]);
    ctx.git_ok(&d, &["commit", "-qm", "first"]);
    write(
        &d,
        "f",
        "alpha bravo\ncharlie delta\nstable\nfn hello() {\n    let message = 123;\n}\nalpha bravo charlie delta\n",
    );
    ctx.git_ok(&d, &["commit", "-qam", "reformat"]);
    for arg in ["-p", "-n", "--root", "-L2,4"] {
        compare(&ctx, &d, &["blame", arg, "--ignore-rev=HEAD", "f"]);
    }
}

#[test]
fn moved_lines_and_copy_search_depths() {
    let Some(ctx) = Ctx::new("blame-moves") else {
        return;
    };
    let d = ctx.dir("repo");
    ctx.git_init(&d, &[]);
    let a = "alpha bravo charlie delta echo foxtrot golf hotel india\n";
    let b = "abcdefghijklmnopqrst\n";
    let c = "1234567890123456789\n";
    let s = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";
    let files = [("f", a), ("g", b), ("h", c)];
    for (path, line) in files {
        write(&d, path, &format!("{line}{s}"));
    }
    write(&d, "keep", &format!("{a}{b}{c}{s}"));
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "first"]);
    for (path, line) in files {
        write(&d, path, &format!("{s}{line}"));
    }
    write(&d, "new", &format!("{a}{b}{c}"));
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "moves and copies"]);
    write(&d, "new", &format!("{a}{b}{c}{s}"));
    ctx.git_ok(&d, &["commit", "-qam", "another copy"]);
    for args in [
        &["-M", "f"][..],
        &["-M", "g"],
        &["-M", "h"],
        &["-M19", "h"],
        &["-M0", "h"],
        &["-M", "-L10,10", "f"],
        &["-C", "HEAD~1", "new"],
        &["-C20", "HEAD~1", "new"],
        &["-C1", "HEAD~1", "new"],
        &["-C", "-C", "HEAD~1", "new"],
        &["-C", "-C1", "new"],
        &["-C", "-C", "-C1", "new"],
        &["-M", "--reverse", "HEAD~2..HEAD", "f"],
    ] {
        for opt in ["-p", "-n", "--line-porcelain"] {
            let command = [&["blame", opt][..], args].concat();
            assert!(compare(&ctx, &d, &command).0.ok());
        }
    }
    write(&d, "g", &format!("{s}  {b}"));
    compare(&ctx, &d, &["blame", "-M", "-w", "-n", "g"]);
}
