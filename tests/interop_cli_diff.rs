//! Interoperability tests for what the `puregit` CLI prints about changes:
//! renames and copies, the output formats, path limiting and history
//! simplification in `log`, content that is not UTF-8, and which of several
//! possible diffs is shown. Each scenario runs the same command with real `git`
//! and compares, byte for byte.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use support::{Ctx, Tool, write};

/// Creates the context or skips the test when git is missing.
macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(c) => c,
            None => return,
        }
    };
}

/// Writes bytes to `dir/rel`, creating parent directories.
fn put(dir: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// An empty repository, where commits are made with [`commit`].
fn repo(ctx: &Ctx, name: &str) -> PathBuf {
    let dir = ctx.dir(name);
    ctx.git_init(&dir, &[]);
    // Names and modes as in the commits, on every platform.
    ctx.git_ok(&dir, &["config", "core.fileMode", "false"]);
    dir
}

/// Commits everything in the work tree, `n` minutes after the start of time.
fn commit(ctx: &Ctx, dir: &Path, message: &str, n: u32) {
    let date = format!("{} +0000", 1_700_000_000 + n * 60);
    ctx.git_ok(dir, &["add", "-A"]);
    ctx.git_ok_env(
        dir,
        &["commit", "-q", "--allow-empty", "-m", message],
        &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
    );
}

/// Numbered lines.
fn lines(range: std::ops::Range<usize>) -> String {
    range.map(|n| format!("line {n}\n")).collect()
}

/// Requires the same exit code and output. git words its complaints differently
/// from version to version, so of those only that there is one is compared.
fn same(ctx: &Ctx, dir: &Path, args: &[&str]) {
    let (git, pure) = ctx.same(dir, dir, args);
    assert_eq!(
        git.stderr.is_empty(),
        pure.stderr.is_empty(),
        "stderr for {args:?}\n git: {}\npure: {}",
        git.err(),
        pure.err()
    );
}

/// All ways to print changes, except the empty one.
const FORMATS: &[&[&str]] = &[
    &["-p"],
    &["--stat"],
    &["--numstat"],
    &["--shortstat"],
    &["--summary"],
    &["--raw"],
    &["--name-only"],
    &["--name-status"],
    &["--stat", "--summary"],
    &["--stat", "-p"],
    &["--raw", "-p"],
    &["--summary", "-p"],
    &["--patch-with-stat"],
    &["-s"],
    &["--stat", "-s"],
    &["-s", "--stat"],
    &["-U1"],
    &["--unified=0", "--no-prefix"],
    &["--no-renames", "--stat"],
    &["-M", "--name-status"],
    &["-M95%", "--name-status"],
    &["--find-renames=30", "--name-status"],
    &["-C", "--name-status"],
    &["-C", "-C", "--name-status"],
    &["--find-copies-harder"],
    &["--minimal", "--no-indent-heuristic"],
    &["--stat=40"],
    &["--stat=60,20,2"],
];

/// A repository whose last commit has every sort of rename; the one before
/// is a merge.
fn renames(ctx: &Ctx) -> PathBuf {
    let dir = repo(ctx, "renames");
    put(&dir, "exact", lines(0..20));
    put(&dir, "src/old/deep/file.c", lines(100..150));
    put(&dir, "sp ace", lines(200..220));
    put(&dir, "caf\u{e9}", lines(300..320));
    put(&dir, "script", lines(400..440));
    put(&dir, "kept", lines(500..530));
    put(&dir, "unchanged", lines(600..630));
    put(&dir, "both", lines(700..720));
    put(&dir, "binary", b"\0\x01\x02".repeat(100));
    put(&dir, "empty", "");
    commit(ctx, &dir, "base", 1);
    ctx.git_ok(&dir, &["checkout", "-q", "-b", "side"]);
    put(&dir, "both", lines(700..721));
    commit(ctx, &dir, "side", 2);
    ctx.git_ok(&dir, &["checkout", "-q", "main"]);
    put(&dir, "both", format!("first\n{}", lines(700..720)));
    commit(ctx, &dir, "main", 3);
    ctx.git_ok(&dir, &["merge", "-q", "--no-commit", "side"]);
    put(&dir, "both", format!("first\n{}last\n", lines(701..721)));
    commit(ctx, &dir, "merge", 4);

    let mv = |from: &str, to: &str| {
        std::fs::create_dir_all(dir.join(to).parent().unwrap()).unwrap();
        std::fs::rename(dir.join(from), dir.join(to)).unwrap();
    };
    mv("exact", "moved/exact");
    mv("src/old/deep/file.c", "src/new/deep/file.c");
    put(&dir, "src/new/deep/file.c", lines(100..152));
    mv("sp ace", "sp ace 2");
    put(&dir, "sp ace 2", lines(201..220));
    mv("caf\u{e9}", "plain");
    put(&dir, "plain", lines(300..322));
    mv("script", "tool");
    mv("empty", "still empty");
    put(&dir, "binary", b"\0\x01\x03".repeat(101));
    // Copies, of a file that changed and of one that did not.
    put(&dir, "copy", lines(500..529));
    put(&dir, "kept", lines(500..531));
    put(&dir, "another", lines(600..629));
    ctx.git_ok(&dir, &["add", "-A"]);
    ctx.git_ok(&dir, &["update-index", "--chmod=+x", "tool"]);
    commit(ctx, &dir, "renames", 5);
    dir
}

#[test]
fn renames_in_every_format() {
    let ctx = ctx!("diff-renames");
    let dir = renames(&ctx);
    let shown = ctx.pure_ok(&dir, &["show"]);
    assert!(shown.contains("similarity index 100%\nrename from exact\nrename to moved/exact\n"));
    let shown = ctx.pure_ok(&dir, &["show", "--stat"]);
    assert!(shown.contains(" src/{old => new}/deep/file.c "), "{shown}");
    for form in FORMATS {
        for what in [
            &["diff", "HEAD~1", "HEAD"][..],
            &["diff", "HEAD", "HEAD~1"],
            &["diff", "--cached", "HEAD~1"],
            &["diff", "HEAD~1", "--", "src", "plain", ":(exclude)src/old"],
            // Plumbing: no renames unless asked for.
            &["diff-tree", "HEAD~1", "HEAD"],
            &["diff-tree", "-r", "HEAD~1", "HEAD"],
            &["diff-tree", "HEAD~1", "HEAD", "--", "src/new/deep"],
            &["show"],
            &["show", "HEAD~1"],
            &["show", "--oneline", "HEAD~1", "HEAD"],
            &["show", "HEAD", "--", "src"],
            &["log"],
            &["log", "--cc"],
            &["log", "-c", "--oneline"],
            &["log", "--format=%h %s"],
            &["log", "--pretty=format:%h"],
            &["log", "--format="],
        ] {
            let at = what.iter().position(|a| *a == "--").unwrap_or(what.len());
            same(&ctx, &dir, &[&what[..at], form, &what[at..]].concat());
        }
    }
    same(&ctx, &dir, &["log", "--oneline", "-c"]);
}

#[test]
fn settings_and_mistakes() {
    let ctx = ctx!("diff-settings");
    let dir = renames(&ctx);
    for (key, value) in [
        ("diff.renames", "false"),
        ("diff.renames", "copies"),
        ("diff.renameLimit", "1"),
        ("diff.context", "1"),
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
        ("diff.indentHeuristic", "false"),
        ("diff.algorithm", "minimal"),
        ("core.quotePath", "false"),
    ] {
        // In the user's file, which counts as well.
        ctx.git_ok(&dir, &["config", "--global", key, value]);
        for args in [
            &["diff", "HEAD~1"][..],
            &["diff", "--cached", "HEAD~1"],
            &["diff", "HEAD~1", "HEAD", "--name-status"],
            &["show", "--stat"],
            &["show", "-C", "--raw"],
            &["log", "-p", "-1"],
            &["diff-tree", "-r", "HEAD~1", "HEAD"],
            &["diff-tree", "-p", "-M", "HEAD~1", "HEAD"],
        ] {
            same(&ctx, &dir, args);
        }
        ctx.git_ok(&dir, &["config", "--global", "--unset", key]);
    }
    for args in [
        &["diff", "--name-only", "--name-status"][..],
        &["diff", "-w"],
        &["show", "--word-diff"],
        &["diff", "-Mx"],
        &["diff", "-Ux"],
        &["log", "--bogus"],
        &["log", "--author=x"],
        &["log", "--graph"],
        &["log", "--max-count=x"],
        &["log", "--name-only", "--name-status"],
        &["show", "--bogus"],
        &["log", "nope"],
        &["log", "HEAD", "nope"],
        &["log", "kept", "HEAD"],
        &["log", "-n", "-1", "--oneline"],
        &["log", "-0"],
    ] {
        same(&ctx, &dir, args);
    }
    // What is not supported is refused, never ignored.
    for args in [
        &["diff", "--diff-algorithm=unknown"][..],
        &["show", "--word-diff=unknown"],
    ] {
        let o = ctx.pure(&dir, args);
        assert!(!o.ok() && o.stdout.is_empty(), "{args:?}: {}", o.out());
    }
}

/// The work tree, the index and conflicts in the other formats.
#[test]
fn work_tree_formats() {
    let ctx = ctx!("diff-worktree-formats");
    let dir = renames(&ctx);
    std::fs::rename(dir.join("kept"), dir.join("moved/kept")).unwrap();
    ctx.git_ok(&dir, &["add", "-A"]);
    put(&dir, "moved/kept", lines(500..532));
    put(&dir, "plain", lines(300..323));
    put(&dir, "binary", b"\0");
    std::fs::remove_file(dir.join("another")).unwrap();
    for form in FORMATS {
        for what in [
            &["diff"][..],
            &["diff", "HEAD"],
            &["diff", "--cached"],
            &["diff", "--exit-code"],
        ] {
            // Then git forgets that there are differences.
            if what.contains(&"--exit-code") && *form == ["--summary"] {
                continue;
            }
            same(&ctx, &dir, &[what, form].concat());
        }
    }
    ctx.git_ok(&dir, &["reset", "-q", "--hard"]);
    ctx.git_ok(&dir, &["checkout", "-q", "-b", "left"]);
    put(&dir, "unchanged", "left\n");
    commit(&ctx, &dir, "left", 6);
    ctx.git_ok(&dir, &["checkout", "-q", "main"]);
    put(&dir, "unchanged", "right\n");
    commit(&ctx, &dir, "right", 7);
    assert_eq!(ctx.git(&dir, &["merge", "-q", "left"]).code, 1);
    put(&dir, "copy", "edited\n");
    for form in FORMATS {
        for what in [&["diff"][..], &["diff", "--cached"], &["diff", "HEAD"]] {
            // Asked for both, git leaves out the patch of the conflicted path.
            if *form == ["--raw", "-p"] && what.len() == 1 {
                continue;
            }
            same(&ctx, &dir, &[what, form].concat());
        }
    }
}

/// History simplification: a commit that does not change the paths is left
/// out, and so is a branch whose changes the merge did not take.
#[test]
fn log_of_a_path() {
    let ctx = ctx!("log-path");
    let dir = repo(&ctx, "simplify");
    let mut n = 0;
    let mut step = |message: &str, files: &[(&str, &str)]| {
        for (name, text) in files {
            put(&dir, name, text);
        }
        n += 1;
        commit(&ctx, &dir, message, n);
    };
    step("base", &[("a", "1\n"), ("d/x.c", "1\n"), ("d/y.h", "1\n")]);
    step("a two", &[("a", "2\n")]);
    ctx.git_ok(&dir, &["checkout", "-q", "-b", "discarded"]);
    step("discarded a", &[("a", "discarded\n")]);
    ctx.git_ok(&dir, &["checkout", "-q", "main"]);
    step("only d", &[("d/x.c", "2\n")]);
    ctx.git_ok(
        &dir,
        &["merge", "-q", "--no-commit", "-s", "ours", "discarded"],
    );
    step("merge that kept ours", &[]);
    ctx.git_ok(&dir, &["checkout", "-q", "-b", "taken"]);
    step("taken y", &[("d/y.h", "2\n")]);
    step("taken a", &[("a", "3\n")]);
    ctx.git_ok(&dir, &["checkout", "-q", "main"]);
    step("main x", &[("d/x.c", "3\n")]);
    ctx.git_ok(&dir, &["merge", "-q", "--no-commit", "taken"]);
    step("merge of both", &[]);
    ctx.git_ok(&dir, &["checkout", "-q", "-b", "same"]);
    step("same change, there", &[("a", "4\n")]);
    ctx.git_ok(&dir, &["checkout", "-q", "main"]);
    step("same change, here", &[("a", "4\n")]);
    ctx.git_ok(&dir, &["merge", "-q", "--no-commit", "same"]);
    step("merge with more", &[("a", "5\n")]);
    std::fs::remove_file(dir.join("d/y.h")).unwrap();
    step("remove y", &[]);
    ctx.git_ok(&dir, &["mv", "a", "b"]);
    step("rename a", &[]);

    let expected = "rename a\nmerge with more\nsame change, here\nsame change, there\n\
                    taken a\na two\nbase\n";
    let got = ctx.pure_ok(&dir, &["log", "--format=%s", "--", "a"]);
    assert_eq!(got, expected);
    for paths in [
        &["--", "a"][..],
        &["--", "d"],
        &["--", "d/"],
        &["--", "d/x.c", "b"],
        &["--", "*.h"],
        &["--", ":(glob)*.h"],
        &["--", ":(exclude)d"],
        &["--", ":!a", "d"],
        &["--", "no-such"],
        &["--", "."],
        &["--"],
        &["d"],
        &["*.c"],
        &["main", "d/x.c"],
        &["discarded", "main", "--", "a"],
        &["HEAD~3", "--", "a", "d/y.h"],
    ] {
        for form in [
            &["--format=%h %p %s"][..],
            &["--oneline", "-2"],
            &["-p"],
            &["--cc", "--stat"],
            &["--name-status"],
        ] {
            same(&ctx, &dir, &[&["log"], form, paths].concat());
        }
    }
    for (sub, args) in [
        ("d", &["log", "--oneline", "x.c"][..]),
        ("d", &["log", "--oneline", "--", "../b", ":/a"]),
        ("d", &["log", "--oneline", "-p", "."]),
        ("d", &["show", "HEAD~2", "--", "../a"]),
        ("d", &["diff", "--stat", "HEAD~5", "--", "x.c"]),
    ] {
        same(&ctx, &dir.join(sub), args);
    }
}

#[test]
fn content_that_is_not_utf8() {
    let ctx = ctx!("diff-bytes");
    let dir = repo(&ctx, "bytes");
    let latin: &[u8] = b"int caf\xe9() {\n\n\n\n\n  return '\xe9';\n}\n";
    let invalid: Vec<u8> = (1..=255).collect();
    put(&dir, "latin", latin);
    put(&dir, "bytes", &invalid);
    put(&dir, "crlf", "a\r\nb\r\nc\r\n");
    put(
        &dir,
        "late nul",
        [&b"x\n".repeat(4000)[..], b"\0\n"].concat(),
    );
    put(
        &dir,
        "early nul",
        [&b"x\n".repeat(3999)[..], b"x\0\n"].concat(),
    );
    commit(&ctx, &dir, "one", 1);
    let from = latin.strip_suffix(b"\n").unwrap().to_vec();
    put(&dir, "latin", [&from[..], b" // \xe8\xff"].concat());
    put(&dir, "bytes", [&invalid[..], b"\n\xfe"].concat());
    put(&dir, "crlf", "a\r\nB\r\nc\r\n");
    put(
        &dir,
        "late nul",
        [&b"x\n".repeat(4000)[..], b"\0y\n"].concat(),
    );
    put(&dir, "early nul", "x\n");
    commit(&ctx, &dir, "two", 2);
    // A message in Latin-1, with and without saying so.
    std::fs::write(dir.join("../message"), b"sub\xe9ject\n\nb\xf6dy  \n").unwrap();
    let empty = ["commit", "-q", "--allow-empty", "-F", "../message"];
    ctx.git_ok(
        &dir,
        &[&["-c", "i18n.commitEncoding=latin1"], &empty[..]].concat(),
    );

    for args in [
        &["diff", "HEAD~2", "HEAD"][..],
        &["diff", "-a", "HEAD~2", "HEAD"],
        &["diff", "--stat", "HEAD~2", "HEAD"],
        &["log", "-p"],
        &["log", "--format=%s|%b|%B|%an"],
        &["show", "HEAD:latin"],
        &["show", "HEAD:bytes", "HEAD:latin"],
        &["show", "HEAD:latin", "HEAD~1", "HEAD^{tree}", "HEAD:latin"],
        &["cat-file", "-p", "HEAD:bytes"],
        &["cat-file", "blob", "HEAD:latin"],
        &["cat-file", "-p", "HEAD"],
    ] {
        same(&ctx, &dir, args);
    }
    assert_eq!(ctx.pure(&dir, &["show", "HEAD:latin"]).stdout[7], 0xe9);
}

/// The `diff` attribute decides what is binary, ahead of the content.
#[test]
fn binary_by_attribute() {
    let ctx = ctx!("diff-attributes");
    let dir = repo(&ctx, "attributes");
    put(
        &dir,
        ".gitattributes",
        "*.no -diff\n*.bin binary\n*.yes diff\n*.drv diff=foo\nold diff=foo\n",
    );
    let names = [
        "a.no",
        "b.bin",
        "c.yes",
        "d.drv",
        "sub/e.bin",
        "old",
        "plain",
    ];
    for name in names {
        put(&dir, name, lines(0..20));
    }
    put(&dir, "zero.yes", "a\0\nb\n");
    commit(&ctx, &dir, "one", 1);
    for name in names {
        put(&dir, name, lines(0..21));
    }
    put(&dir, "zero.yes", "a\0\nc\n");
    std::fs::rename(dir.join("old"), dir.join("new")).unwrap();
    commit(&ctx, &dir, "two", 2);
    put(&dir, "a.no", "edited\n");
    put(&dir, "c.yes", "\0\n");
    for value in ["", "true", "false"] {
        if !value.is_empty() {
            ctx.git_ok(&dir, &["config", "diff.foo.binary", value]);
        }
        for args in [
            &["show"][..],
            &["show", "-a"],
            &["show", "--stat"],
            &["show", "--numstat"],
            &["diff"],
            &["diff", "--stat"],
            &["log", "-p", "--", "sub"],
        ] {
            same(&ctx, &dir, args);
        }
    }
}

/// `git apply` accepts the patches and arrives at the same trees.
#[test]
fn git_applies_the_patches() {
    let ctx = ctx!("diff-apply");
    let dir = renames(&ctx);
    put(&dir, "latin", b"\xe9\n\xe8\n\xff");
    put(&dir, "binary", "text now\n");
    commit(&ctx, &dir, "bytes", 6);
    std::fs::remove_file(dir.join("binary")).unwrap();
    put(&dir, "latin", b"\xe9\n\xe7\n\xff\n");
    put(&dir, "new file", "x");
    put(&dir, "plain", "");
    commit(&ctx, &dir, "more", 7);
    for (from, to) in [("HEAD~1", "HEAD"), ("HEAD", "HEAD~1")] {
        for form in [&["-M"][..], &["--no-renames"], &["-C", "-C", "-U1"]] {
            let patch = ctx.pure(&dir, &[&["diff"], form, &[from, to]].concat());
            assert!(patch.ok());
            ctx.git_ok(&dir, &["read-tree", from]);
            let args = ["apply", "--cached", "-"];
            let o = ctx.run_full(Tool::Git, &dir, &args, Some(&patch.stdout), &[]);
            assert!(o.ok(), "{form:?} {from}: {}\n{}", o.err(), patch.out());
            let tree = ctx.git_ok(&dir, &["write-tree"]);
            let wanted = ctx.git_ok(&dir, &["rev-parse", &format!("{to}^{{tree}}")]);
            assert_eq!(tree, wanted, "{form:?} {from}");
        }
    }
}

/// Which lines are shown as changed, where there is a choice.
#[test]
fn hunks_are_the_ones_git_shows() {
    let ctx = ctx!("diff-hunks");
    let dir = repo(&ctx, "hunks");
    let mut state = 7u32;
    let mut random = |n: usize| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (state >> 16) as usize % n
    };
    let mut olds = Vec::new();
    // Repetitive text, looking like code, with and without rare lines.
    for n in 0..150 {
        let kinds = 2 + random(12);
        let mut text: Vec<String> = Vec::new();
        for _ in 0..10 + random(if n % 10 == 0 { 2500 } else { 120 }) {
            text.push(match random(6) {
                0 => "\n".into(),
                1 if n % 2 == 0 => format!("rare {}\n", random(100_000)),
                _ => format!("{}{{ {}\n", "\t".repeat(random(3)), random(kinds)),
            });
        }
        put(&dir, &format!("f{n}"), text.concat());
        olds.push(text);
    }
    commit(&ctx, &dir, "old", 1);
    for (n, mut text) in olds.into_iter().enumerate() {
        for _ in 0..1 + random(1 + text.len() / 4) {
            let at = random(text.len());
            let len = random(9).min(text.len() - at);
            match random(3) {
                0 => drop(text.drain(at..at + len)),
                1 => {
                    let copy = text[at..at + len].to_vec();
                    text.splice(at..at, copy);
                }
                _ => text[at] = format!("  new {}\n", random(1000)),
            }
            if text.is_empty() {
                break;
            }
        }
        put(&dir, &format!("f{n}"), text.concat());
    }
    commit(&ctx, &dir, "new", 2);
    for form in [
        &["--no-renames"][..],
        &["--no-renames", "--minimal"],
        &["--no-renames", "--no-indent-heuristic"],
        &["--no-renames", "-U10"],
        &["--numstat"],
    ] {
        same(&ctx, &dir, &[&["diff", "HEAD~1", "HEAD"], form].concat());
        same(&ctx, &dir, &[&["diff", "HEAD", "HEAD~1"], form].concat());
    }
}

/// The settings for the user do not change what a merge of two versions of a
/// renamed file is compared with.
#[test]
fn merge_of_a_renamed_file() {
    let ctx = ctx!("diff-merge-rename");
    let dir = repo(&ctx, "merge-rename");
    write(&dir, "old", &lines(0..30));
    commit(&ctx, &dir, "base", 1);
    ctx.git_ok(&dir, &["checkout", "-q", "-b", "side"]);
    write(&dir, "old", &lines(0..32));
    commit(&ctx, &dir, "edit", 2);
    ctx.git_ok(&dir, &["checkout", "-q", "main"]);
    ctx.git_ok(&dir, &["mv", "old", "new"]);
    commit(&ctx, &dir, "rename", 3);
    ctx.git_ok(&dir, &["merge", "-q", "--no-commit", "side"]);
    write(&dir, "new", &format!("top\n{}", lines(0..32)));
    commit(&ctx, &dir, "merge", 4);
    for form in FORMATS {
        // git's own count of lines overflows for an empty range without
        // context; there is nothing to compare with.
        if !form.contains(&"--unified=0") {
            same(&ctx, &dir, &[&["show"], *form].concat());
            same(&ctx, &dir, &[&["show", "-c"], *form].concat());
        }
    }
}

#[test]
fn diff_algorithms() {
    let ctx = ctx!("diff-algorithms");
    let dir = repo(&ctx, "algorithms");
    for (i, (old, _)) in ALGORITHM_CASES.iter().enumerate() {
        put(&dir, &format!("file{i}"), old);
    }
    commit(&ctx, &dir, "before", 1);
    for (i, (_, new)) in ALGORITHM_CASES.iter().enumerate() {
        put(&dir, &format!("file{i}"), new);
    }
    for option in [
        "--histogram",
        "--patience",
        "--diff-algorithm=patience",
        "--diff-algorithm=histogram",
        "--diff-algorithm=minimal",
    ] {
        same(&ctx, &dir, &["diff", option, "--patch", "--stat"]);
    }
    for name in ["patience", "histogram"] {
        ctx.git_ok(&dir, &["config", "diff.algorithm", name]);
        same(&ctx, &dir, &["diff"]);
        same(&ctx, &dir, &["diff", "--diff-algorithm=myers"]);
    }
}
const ALGORITHM_CASES: &[(&str, &str)] = &[
    ("a\nb\nx\nx\nx\nx\nc\nd\n", "c\nd\nx\nx\nx\nx\na\nb\n"),
    (
        "void a() {\n  x\n}\n\nvoid b() {\n  x\n}\n",
        "void b() {\n  x\n}\n\nvoid a() {\n  y\n}\n",
    ),
    ("aa\ncc\ncc\ncc\naa\n", "cc\naa\ncc\ncc\naa"),
    ("a\nb\nc\nd\ne\nf\n", "b\nd\ne\na\nb\nc\n"),
];

#[test]
fn index_and_worktree_plumbing() {
    let ctx = ctx!("diff-index-files");
    let d = repo(&ctx, "repo");
    for file in ["a", "d/file", "gone", "move"] {
        write(&d, file, file);
    }
    #[cfg(unix)]
    write(&d, "some\nname", "before\n");
    commit(&ctx, &d, "initial", 1);
    write(&d, "d/file", "staged\n");
    write(&d, "new", "new\n");
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["mv", "move", "renamed file"]);
    write(&d, "a", "changed\n");
    write(&d, "d/file", "unstaged\n");
    #[cfg(unix)]
    write(&d, "some\nname", "after\n");
    std::fs::remove_file(d.join("gone")).unwrap();
    for base in [
        &["diff-files"][..],
        &["diff-index", "HEAD"],
        &["diff-index", "--cached", "HEAD"],
    ] {
        for opts in [
            &[][..],
            &["-p"],
            &["--name-only", "-z"],
            &["--name-status", "-z", "-M"],
            &["--numstat", "-z", "-M"],
            &["--stat"],
            &["--quiet"],
            &["--exit-code"],
            &["--abbrev=10"],
            &["-p", "--full-index"],
            &["--", "d"],
        ] {
            ctx.same(&d, &d, &[base, opts].concat());
        }
    }
    for command in [
        &["diff", "-z", "--raw", "-p"][..],
        &["diff", "--cached", "-z", "--numstat"],
        &["diff-index"],
    ] {
        ctx.same(&d, &d, command);
    }
}

#[test]
fn diff_checks_same_size_edits_even_with_restored_mtime() {
    let ctx = ctx!("diff-restored-mtime");
    let d = repo(&ctx, "checkout");
    write(&d, "tracked", "old\n");
    commit(&ctx, &d, "add", 1);
    let p = d.join("tracked");
    let original = std::fs::metadata(&p).unwrap().modified().unwrap();
    write(&d, "tracked", "new\n");
    std::fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(original)
        .unwrap();
    let out = ctx.pure(&d, &["diff", "--quiet"]);
    assert_eq!(out.code, 1);
    let out = ctx.pure(&d, &["diff-files", "-p"]);
    assert!(out.out().contains("+new"));
}

#[test]
fn whitespace_and_hunk_context() {
    let ctx = ctx!("ignore-space");
    let d = repo(&ctx, "work");
    put(
        &d,
        "a",
        "one two\nthree four\n  indent\n\nchange me\nkeep\n",
    );
    put(&d, "b", "one\ntwo\nthree\n");
    put(&d, "c", lines(0..24));
    put(&d, "d", "a\0b\n");
    commit(&ctx, &d, "base", 0);
    put(
        &d,
        "a",
        "one  two\nthreefour\n\tindent\n\nchanged\nkeep   \n",
    );
    put(&d, "b", "one\r\ntwo\r\nthree\r\n");
    put(
        &d,
        "c",
        lines(0..24)
            .replace("line 1\n", "line 1\n\n")
            .replace("line 10\n", "ten\n")
            .replace("line 18\n", "eighteen\n"),
    );
    put(&d, "d", "a\0 b\n");
    for opt in [
        "-b",
        "-w",
        "--ignore-space-at-eol",
        "--ignore-cr-at-eol",
        "--ignore-blank-lines",
        "--inter-hunk-context=2",
    ] {
        for mode in ["--numstat", "--name-only", "--quiet", "-p"] {
            same(&ctx, &d, &["diff", opt, mode]);
            same(&ctx, &d, &["diff", opt, mode, "--", "b"]);
        }
    }
    commit(&ctx, &d, "edited", 1);
    same(&ctx, &d, &["show", "-w"]);
    same(&ctx, &d, &["diff", "-b", "HEAD^", "HEAD"]);
    same(
        &ctx,
        &d,
        &["diff", "--ignore-blank-lines", "-U10", "HEAD^", "HEAD"],
    );
}

#[test]
fn diff_driver_headings() {
    let ctx = ctx!("driver-headings");
    let d = repo(&ctx, "work");
    put(
        &d,
        ".gitattributes",
        "*.rs diff=rust\n*.py diff=python\n*.x diff=custom\n",
    );
    ctx.git_ok(
        &d,
        &[
            "config",
            "diff.custom.xfuncname",
            "!^section ignored\n^section (.*)$",
        ],
    );
    for (path, title) in [
        ("a.rs", "impl Example {\n    pub(crate) async fn run() {"),
        ("b.py", "class Thing:\n    def run(self):"),
        ("c.x", "section local\nsection ignored"),
    ] {
        put(&d, path, format!("{title}\n    before\n    old\n"));
    }
    commit(&ctx, &d, "base", 0);
    for path in ["a.rs", "b.py", "c.x"] {
        let old = std::fs::read_to_string(d.join(path)).unwrap();
        put(&d, path, old.replace("old", "new"));
    }
    same(&ctx, &d, &["diff", "-U0"]);
    same(&ctx, &d, &["diff", "-U1"]);
}

#[test]
fn word_patches() {
    let ctx = ctx!("word-patches");
    let d = repo(&ctx, "work");
    let examples = [
        ("one two three", "one three"),
        ("one two three", "two three"),
        ("one two three", "one two"),
        ("one two", "three four"),
        ("a\nb\nc", "a b c"),
        ("  a\n  b\n  c\n", " a\n  c\n"),
        ("a\n  b\n  c\n", "a\n"),
        ("  a\nb\nc\n", "  a\nx\ny\n"),
        ("a\n", "a\n\nb\n"),
        ("a\n\nb\n", "a\nb\n"),
        ("  abc   def  \n", "   def \n"),
        ("one\ntwo\nthree\n", "one\nthreeF\n"),
        ("one\ntwo\nthree\n", "one\nTWO three\n"),
        ("apple pie\n", "apples pie!\n"),
        (
            "Title\nbody\ncontents\nmore\nline here\ndone\n",
            "Title\nbody\ncontents\nmore\nline there\ndone\n",
        ),
    ];
    for (i, (old, _)) in examples.iter().enumerate() {
        put(&d, &format!("f{i:02}"), old);
    }
    commit(&ctx, &d, "base", 0);
    for (i, (_, new)) in examples.iter().enumerate() {
        put(&d, &format!("f{i:02}"), new);
    }
    for mode in [
        "--word-diff",
        "--word-diff=porcelain",
        "--word-diff=plain",
        "--word-diff=none",
        "--word-diff=color",
        "--color-words",
        "--color-words=.",
        "--word-diff-regex=[a-z]+",
        "--color=always",
        "--no-color",
    ] {
        same(&ctx, &d, &["diff", mode]);
    }
    same(&ctx, &d, &["diff", "--color=always", "--stat"]);
    commit(&ctx, &d, "second", 1);
    same(&ctx, &d, &["show", "--word-diff=porcelain"]);
    same(&ctx, &d, &["log", "-p", "-1", "--word-diff-regex=."]);
}
