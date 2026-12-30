//! Interoperability tests for how the `puregit` CLI reads paths and shows
//! changes: paths relative to the current directory, diffs of the work tree
//! against the index or a commit, and combined diffs of merges. Each scenario
//! runs the same command with real `git` and compares.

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

/// A fixture pair in which git, too, shows no renames (puregit detects none).
fn pair(ctx: &Ctx, name: &str) -> (PathBuf, PathBuf) {
    let (g, p) = ctx.pair(name);
    for d in [&g, &p] {
        ctx.git_ok(d, &["config", "diff.renames", "false"]);
    }
    (g, p)
}

/// Runs `args` in the subdirectory `sub` of both repositories and requires the
/// same exit code, stdout, and first stderr line, apart from the repository's
/// own path, for which an argument may also use the placeholder `ROOT`.
///
/// On Windows git may spell that path differently (a temporary directory has a
/// short and a long name), so there messages are compared without it.
fn same_in(ctx: &Ctx, (g, p): (&Path, &Path), sub: &str, args: &[&str]) {
    let run = |tool: Tool, root: &Path| {
        let name = root.to_str().unwrap().replace('\\', "/");
        let args: Vec<String> = args.iter().map(|a| a.replace("ROOT", &name)).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let o = ctx.run(tool, &root.join(sub), &args);
        let plain = |s: String| s.replace(&name, "ROOT");
        let mut err = plain(o.err_line());
        if cfg!(windows)
            && let Some(at) = err.find(" outside repository at ")
        {
            err.truncate(at);
        }
        (o.code, plain(o.out()), err)
    };
    assert_eq!(
        run(Tool::Git, g),
        run(Tool::Pure, p),
        "in {sub:?}: {args:?}"
    );
}

#[test]
fn listing_is_relative_to_the_current_directory() {
    let ctx = ctx!("rel-list");
    let (g, p) = pair(&ctx, "rel");
    for sub in ["", "dir", "dir/sub"] {
        for args in [
            &["rev-parse", "--show-prefix"][..],
            &["rev-parse", "--show-cdup"],
            &["ls-files"],
            &["ls-files", "-s"],
            &["ls-files", "-z"],
            &["ls-files", "--full-name"],
            &["ls-files", "."],
            &["ls-files", "sub/", "b.txt"],
            &["ls-files", "b.txt/"],
            &["ls-files", "sub/../b.txt"],
            &["ls-files", ".."],
            &["ls-files", "ROOT"],
            &["ls-files", "ROOT/dir/sub", "ROOT/a.txt"],
            &["ls-files", "--", "no-such"],
            &["ls-files", "../../../x"],
            &["ls-files", "ROOT/../else"],
            &["ls-files", ""],
            &["ls-tree", "HEAD"],
            &["ls-tree", "-r", "HEAD"],
            &["ls-tree", "-t", "-r", "HEAD"],
            &["ls-tree", "-d", "HEAD"],
            &["ls-tree", "-d", "-r", "HEAD"],
            &["ls-tree", "--full-name", "HEAD"],
            &["ls-tree", "--full-tree", "HEAD"],
            &["ls-tree", "--name-only", "HEAD", "."],
            &["ls-tree", "HEAD", ".."],
            &["ls-tree", "HEAD", "sub"],
            &["ls-tree", "HEAD", "sub/"],
            &["ls-tree", "-t", "HEAD", "sub/c.txt"],
            &["ls-tree", "HEAD", "sub", "sub/c.txt"],
            &["ls-tree", "-r", "HEAD", "ROOT/dir"],
            &["ls-tree", "HEAD:dir"],
            &["ls-tree", "HEAD", "../../../x"],
        ] {
            same_in(&ctx, (&g, &p), sub, args);
        }
        if !cfg!(windows) {
            same_in(&ctx, (&g, &p), sub, &["rev-parse", "--show-toplevel"]);
        }
    }
}

#[test]
fn check_ignore_from_a_subdirectory() {
    let ctx = ctx!("rel-ignore");
    let (g, p) = pair(&ctx, "ign");
    for d in [&g, &p] {
        write(d, "dir/.gitignore", "here\n");
        write(d, "dir/here", "");
        write(d, "here", "");
        write(d, "build/x", "");
    }
    for args in [
        &["check-ignore", "here", "../here", "x.log", "./y.log"][..],
        &["check-ignore", "../build", "../build/x"],
        &["check-ignore", "ROOT/dir/here", "ROOT/here"],
        &["check-ignore", "b.txt"],
        &["check-ignore", "."],
        &["check-ignore", "x.log", "../../x"],
        &["check-ignore", ""],
    ] {
        same_in(&ctx, (&g, &p), "dir", args);
    }
}

#[test]
fn add_rm_and_mv_act_on_the_current_directory() {
    let ctx = ctx!("rel-mutate");
    let (g, p) = pair(&ctx, "mut");
    let both = (&*g, &*p);
    let step = |sub: &str, args: &[&str]| {
        same_in(&ctx, both, sub, args);
        assert_eq!(ctx.state(&g), ctx.state(&p), "state after {args:?}");
    };
    // The same name at the root and in `dir`, all untracked or modified.
    for d in [&g, &p] {
        for f in ["n.txt", "dir/n.txt", "dir/sub/n.txt", "dir/a.txt"] {
            write(d, f, "new\n");
        }
        write(d, "a.txt", "changed\n");
        write(d, "dir/b.txt", "changed\n");
    }
    step("dir", &["add", "a.txt"]);
    step("dir", &["add", "../n.txt", "sub/../n.txt"]);
    step("dir", &["add", "b.txt", "nope"]);
    step("dir", &["add", "b.txt", "../../nope"]);
    step("dir/sub", &["add", "."]);
    step("dir", &["add", "ROOT/dir/b.txt"]);
    step("dir", &["add", ""]);
    step("dir", &["add", "-A"]);
    for d in [&g, &p] {
        ctx.git_ok(d, &["commit", "-q", "-m", "more"]);
    }
    step("dir", &["rm", "n.txt"]);
    step("dir", &["rm", "a.txt", "f.txt"]);
    step("dir", &["rm", "../../x"]);
    step("dir", &["rm", "sub"]);
    step("dir", &["rm", "--cached", "../n.txt"]);
    step("dir", &["mv", "a.txt", "../a.txt"]);
    step("dir", &["mv", "a.txt", "moved.txt"]);
    step("dir", &["mv", "moved.txt", ".."]);
    step("dir", &["mv", "b.txt", "sub/"]);
    step("dir", &["mv", "../moved.txt", "ROOT/dir/sub/m2.txt"]);
    step("dir", &["mv", "nope", "x"]);
    step("dir", &["mv", "d.txt", "d.txt"]);
    step("dir", &["mv", "d.txt", "none/"]);
    step("dir", &["mv", "d.txt", "../../x"]);
    step("dir", &["mv", "../../x", "y"]);
    // Emptying the current directory leaves it in place.
    step("dir/sub", &["rm", "-r", "."]);
    step("dir/sub", &["rm", "-rf", "."]);
    assert!(g.join("dir/sub").is_dir());
    assert!(p.join("dir/sub").is_dir());
    assert!(p.join("a.txt").exists());
}

#[test]
fn rm_refuses_to_lose_changes() {
    let ctx = ctx!("rm-safety");
    let (g, p) = pair(&ctx, "rms");
    for d in [&g, &p] {
        write(d, "a.txt", "staged\n");
        write(d, "f.txt", "staged\n");
        write(d, "dir/d.txt", "new\n");
        ctx.git_ok(d, &["add", "."]);
        write(d, "a.txt", "and edited\n");
        write(d, "dir/b.txt", "edited\n");
        write(d, "dir/sub/c.txt", "edited\n");
        std::fs::remove_file(d.join("sp ace.txt")).unwrap();
    }
    for args in [
        &["rm", "a.txt"][..],
        &["rm", "f.txt", "dir/d.txt"],
        &["rm", "-r", "."],
        &["rm", "dir/b.txt"],
        &["rm", "--cached", "a.txt"],
        &["rm", "--cached", "f.txt"],
        &["rm", "--cached", "dir/b.txt"],
        &["rm", "sp ace.txt"],
        &["rm", "-f", "a.txt"],
        &["rm", "-r", "-f", "dir"],
    ] {
        let (a, b) = ctx.same(&g, &p, args);
        // The harness turns off git's advice, which the `(use ...)` hints are.
        let hint = |l: &&str| !l.starts_with("(use ");
        let (a, b) = (a.err(), b.err());
        assert!(a.lines().eq(b.lines().filter(hint)), "{a}\n{b}");
        assert_eq!(ctx.state(&g), ctx.state(&p), "state after {args:?}");
    }
}

#[test]
fn inside_the_git_directory_there_is_no_work_tree() {
    let ctx = ctx!("in-git-dir");
    let (g, p) = pair(&ctx, "ingit");
    for args in [
        &["rev-parse", "--show-prefix"][..],
        &["rev-parse", "--show-cdup"],
        &["rev-parse", "--is-inside-work-tree"],
        &["ls-files"],
        &["ls-tree", "HEAD"],
        &["add", "HEAD"],
        &["rm", "a.txt"],
        &["mv", "a.txt", "b"],
        &["check-ignore", "x"],
        &["diff"],
        &["diff", "--cached"],
    ] {
        same_in(&ctx, (&g, &p), ".git", args);
    }
}

#[cfg(unix)]
#[test]
fn symbolic_links_on_the_way() {
    let ctx = ctx!("rel-links");
    let (g, p) = pair(&ctx, "links");
    let both = (&*g, &*p);
    for d in [&g, &p] {
        std::os::unix::fs::symlink("dir", d.join("inner")).unwrap();
        // Another name for the root itself, outside of it.
        let alias = format!("{}-alias", d.display());
        std::os::unix::fs::symlink(d, alias).unwrap();
        write(d, "dir/b.txt", "changed\n");
        write(d, "dir/x.log", "");
    }
    // Entered through a link, the current directory is where it really is.
    same_in(&ctx, both, "inner", &["rev-parse", "--show-prefix"]);
    same_in(&ctx, both, "inner", &["ls-files"]);
    same_in(&ctx, both, "inner", &["add", "b.txt"]);
    assert_eq!(ctx.state(&g), ctx.state(&p));
    // A path is not followed through one, but the root may be spelled so.
    same_in(&ctx, both, "", &["add", "inner/d.txt"]);
    same_in(&ctx, both, "", &["rm", "inner/d.txt"]);
    same_in(&ctx, both, "", &["check-ignore", "inner/x.log"]);
    same_in(&ctx, both, "dir", &["ls-files", "ROOT-alias/dir/b.txt"]);
    same_in(&ctx, both, "dir", &["rm", "-q", "ROOT-alias/a.txt"]);
    assert_eq!(ctx.state(&g), ctx.state(&p));
}

#[cfg(unix)]
#[test]
fn a_backslash_is_a_filename_character() {
    let ctx = ctx!("backslash");
    let (g, p) = pair(&ctx, "bs");
    for d in [&g, &p] {
        write(d, ".gitignore", "dir/x\na\\\\b\n");
    }
    for args in [
        &["check-ignore", "a\\b"][..],
        &["check-ignore", "dir\\x"],
        &["check-ignore", "dir/x"],
        &["ls-files", "dir\\b.txt"],
        &["rm", "dir\\b.txt"],
    ] {
        same_in(&ctx, (&g, &p), "", args);
    }
}

/// Every form `diff` can print for a set of changes.
fn same_diffs(ctx: &Ctx, both: (&Path, &Path), what: &[&str]) {
    for form in [&[][..], &["--name-status"], &["--name-only"], &["--quiet"]] {
        let args = [&["diff"], form, what].concat();
        same_in(ctx, both, "", &args);
    }
}

#[test]
fn diff_work_tree_against_a_commit() {
    let ctx = ctx!("diff-commit");
    let (g, p) = pair(&ctx, "dc");
    for d in [&g, &p] {
        // Staged, unstaged, and staged then undone in the work tree.
        write(d, "a.txt", "staged\n");
        write(d, "script.sh", "staged\n");
        write(d, "added.txt", "added\n");
        write(d, "gone.txt", "gone\n");
        ctx.git_ok(d, &["add", "."]);
        write(d, "a.txt", "staged, then edited\n");
        write(d, "script.sh", "#!/bin/sh\necho hi\n");
        write(d, "dir/b.txt", "unstaged\n");
        std::fs::remove_file(d.join("gone.txt")).unwrap();
        // Deleted in the index, in the work tree, and in both.
        ctx.git_ok(d, &["rm", "-q", "--cached", "dir/d.txt"]);
        ctx.git_ok(d, &["rm", "-q", "f.txt"]);
        std::fs::remove_file(d.join("sp ace.txt")).unwrap();
        write(d, "intent.txt", "intent\n");
        ctx.git_ok(d, &["add", "-N", "intent.txt"]);
        support::set_exec(&d.join("script.sh"));
    }
    let both = (&*g, &*p);
    for what in [&[][..], &["HEAD"], &["HEAD~3"], &["v2"], &["--cached"]] {
        same_diffs(&ctx, both, what);
    }
    for args in [
        &["diff", "b.txt"][..],
        &["diff", "HEAD", "."],
        &["diff", "HEAD", "--", "sub", "../a.txt"],
        &["diff", "--name-only", "HEAD~3", "HEAD", ".."],
        &["diff", "--cached", "--name-only", "--", "../script.sh"],
        &["diff", "--", "d.txt", "no-such"],
        &["diff", "d.txt", "no-such"],
        &["diff", "d.txt", "HEAD"],
        &["diff", "no-such"],
        &["diff", "--", "../../x"],
        &["diff", "HEAD", "--", ""],
    ] {
        same_in(&ctx, both, "dir", args);
    }
    // A name that is both a revision and a file must be told apart.
    for d in [&g, &p] {
        ctx.git_ok(d, &["tag", "a.txt"]);
    }
    same_in(&ctx, both, "", &["diff", "a.txt"]);
    same_in(&ctx, both, "", &["diff", "--name-only", "--", "a.txt"]);
}

#[cfg(unix)]
#[test]
fn diff_modes_and_symbolic_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let ctx = ctx!("diff-modes");
    let (g, p) = pair(&ctx, "dm");
    for d in [&g, &p] {
        symlink("a.txt", d.join("link")).unwrap();
        symlink("a.txt", d.join("relink")).unwrap();
        ctx.git_ok(d, &["add", "."]);
        ctx.git_ok(d, &["commit", "-q", "-m", "links"]);
        support::set_exec(&d.join("a.txt")); // mode only
        support::set_exec(&d.join("f.txt")); // mode and content
        write(d, "f.txt", "changed\n");
        let plain = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(d.join("script.sh"), plain).unwrap();
        // A link to a file with the same text, a file to a link, a new target.
        std::fs::remove_file(d.join("link")).unwrap();
        write(d, "link", "a.txt");
        std::fs::remove_file(d.join("dir/b.txt")).unwrap();
        symlink("d.txt", d.join("dir/b.txt")).unwrap();
        std::fs::remove_file(d.join("relink")).unwrap();
        symlink("f.txt", d.join("relink")).unwrap();
        // A file whose directory is now a link is gone.
        std::fs::rename(d.join("dir/sub"), d.join("dir/real")).unwrap();
        symlink("real", d.join("dir/sub")).unwrap();
    }
    let both = (&*g, &*p);
    for what in [&[][..], &["HEAD"], &["HEAD~1"]] {
        same_diffs(&ctx, both, what);
    }
    for d in [&g, &p] {
        ctx.git_ok(d, &["config", "core.filemode", "false"]);
    }
    same_diffs(&ctx, both, &[]);
    same_diffs(&ctx, both, &["HEAD"]);
    for d in [&g, &p] {
        ctx.git_ok(d, &["config", "core.filemode", "true"]);
        ctx.git_ok(d, &["add", "-A"]);
    }
    same_diffs(&ctx, both, &["--cached"]);
    for d in [&g, &p] {
        ctx.git_ok(d, &["commit", "-q", "-m", "types"]);
    }
    ctx.same(&g, &p, &["show"]);
    ctx.same(&g, &p, &["diff-tree", "-r", "HEAD~1", "HEAD"]);
}

#[test]
fn diff_shows_a_submodule_commit() {
    let ctx = ctx!("diff-gitlink");
    let (g, p) = pair(&ctx, "sm");
    for d in [&g, &p] {
        for n in ["1", "2"] {
            let info = format!("160000,{},mod", n.repeat(40));
            ctx.git_ok(d, &["update-index", "--add", "--cacheinfo", &info]);
            ctx.git_ok(d, &["commit", "-q", "-m", n]);
        }
        std::fs::create_dir(d.join("mod")).unwrap();
    }
    ctx.same(&g, &p, &["show"]);
    ctx.same(&g, &p, &["diff", "HEAD~2", "HEAD"]);
    ctx.same(&g, &p, &["diff"]);
    ctx.same(&g, &p, &["diff", "HEAD~1", "--", "a.txt"]);
}

/// Real git needs `git-lfs` for this, so it is checked against the expected
/// pointers alone.
#[test]
fn diff_compares_lfs_files_as_pointers() {
    let ctx = ctx!("diff-lfs");
    let p = ctx.copy("lfs");
    write(
        &p,
        ".gitattributes",
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    );
    write(&p, "big.bin", "expanded content\n");
    ctx.pure_ok(&p, &["add", ".gitattributes", "big.bin"]);
    ctx.pure_ok(&p, &["commit", "-m", "lfs"]);
    assert!(
        ctx.git_ok(&p, &["cat-file", "-p", "HEAD:big.bin"])
            .contains("oid sha256:")
    );
    assert_eq!(ctx.pure_ok(&p, &["diff"]), "");
    assert_eq!(ctx.pure_ok(&p, &["diff", "HEAD"]), "");
    write(&p, "big.bin", "other\n");
    for args in [&["diff"][..], &["diff", "HEAD"]] {
        let out = ctx.pure_ok(&p, args);
        assert!(out.contains("\n-size 17\n"), "{out}");
        assert!(out.contains("\n+size 6\n"), "{out}");
        assert!(!out.contains("other"), "{out}");
    }
}

/// Files for the parents of a merge and its result: `(name, versions)` with
/// one version per parent and the result last; `None` is an absent file.
type Versions<'a> = &'a [(&'a str, &'a [Option<&'a str>])];

/// Commits a merge with exactly these contents on `main`, on top of the
/// fixture. The parents are all children of its `HEAD`.
fn commit_merge(ctx: &Ctx, dir: &Path, files: Versions<'_>) {
    let parents = files[0].1.len() - 1;
    let base = ctx.git_ok(dir, &["rev-parse", "HEAD"]).trim().to_string();
    let mut ids: Vec<String> = Vec::new();
    for v in 0..=parents {
        ctx.git_ok(dir, &["read-tree", &base]);
        for (name, versions) in files {
            match versions[v] {
                Some(text) => {
                    write(dir, name, text);
                    ctx.git_ok(dir, &["add", name]);
                }
                None => {
                    ctx.git_ok(dir, &["rm", "-q", "--cached", "--ignore-unmatch", name]);
                }
            }
        }
        // A mode change in the result only, set in the index so that it works
        // on every platform.
        if v == parents {
            ctx.git_ok(dir, &["update-index", "--chmod=+x", "mode"]);
        }
        let tree = ctx.git_ok(dir, &["write-tree"]).trim().to_string();
        let mut args = vec![
            "commit-tree",
            &tree,
            "-m",
            if v == parents { "merge" } else { "side" },
        ];
        if v == parents {
            ids.iter().for_each(|p| args.extend(["-p", p]));
        } else {
            args.extend(["-p", &base]);
        }
        // Distinct times, so that `log` has one possible order.
        let date = format!("{} +0000", 1_700_001_000 + v);
        let env = [("GIT_COMMITTER_DATE", &*date), ("GIT_AUTHOR_DATE", &*date)];
        ids.push(ctx.git_ok_env(dir, &args, &env).trim().to_string());
    }
    ctx.git_ok(dir, &["reset", "-q", "--hard", &ids[parents]]);
}

/// Numbered lines `1..=20`, with some replaced (an empty replacement removes
/// the line).
fn lines(edits: &[(usize, &str)]) -> String {
    let mut out = String::from("section one\n");
    for n in 1..=20 {
        match edits.iter().find(|e| e.0 == n) {
            Some((_, "")) => {}
            Some((_, text)) => out.push_str(&format!("{text}\n")),
            None => out.push_str(&format!(" {n}\n")),
        }
    }
    out
}

/// Compares everything that shows the merge at `HEAD`.
fn same_merge(ctx: &Ctx, g: &Path, p: &Path) {
    for args in [
        &["show"][..],
        &["show", "--cc"],
        &["show", "-c"],
        &["show", "-s"],
        &["log", "-p"],
        &["log", "--cc", "-3"],
        &["log", "-c", "-3"],
        &["log", "--cc", "--oneline"],
        &["log", "-p", "--oneline"],
        &["log", "--cc", "--format=%h"],
        &["log", "-p", "--pretty=format:%h"],
        &["log", "--cc", "--pretty=format:%h"],
        &["log", "--cc", "--format=", "-2"],
        &["diff", "HEAD", "HEAD^1", "HEAD^2"],
        &["diff", "--name-status", "HEAD", "HEAD^1", "HEAD^2"],
    ] {
        ctx.same(g, p, args);
    }
}

#[test]
fn combined_diff_of_two_parents() {
    let ctx = ctx!("combined");
    let (g, p) = pair(&ctx, "cc");
    let (one, two) = (lines(&[(3, "three-a"), (15, "")]), lines(&[(3, "three-b")]));
    let both = lines(&[(3, "three-ab"), (4, "extra\nmore"), (15, "")]);
    // Line 3 from one side, line 18 from the other: nothing in it is new.
    let left = lines(&[(3, "left")]);
    let right = lines(&[(18, "right")]);
    let clean = lines(&[(3, "left"), (18, "right")]);
    let files: Versions<'_> = &[
        ("edited", &[Some(&one), Some(&two), Some(&both)]),
        ("clean", &[Some(&left), Some(&right), Some(&clean)]),
        ("mode", &[Some("same\n"), Some("same\n"), Some("same\n")]),
        ("added", &[None, None, Some("one\ntwo\n")]),
        ("added empty", &[None, None, Some("")]),
        ("deleted", &[Some("a\nb\n"), Some("b\nc\n"), None]),
        ("one side", &[Some("x\ny\n"), None, Some("x\nz\n")]),
        ("binary", &[Some("\0a"), Some("\0b"), Some("\0c")]),
        ("no newline", &[Some("a\nb"), Some("a\nb\n"), Some("a\nc")]),
        ("caf\u{e9}", &[Some("1\n"), Some("2\n"), Some("3\n")]),
    ];
    for d in [&g, &p] {
        commit_merge(&ctx, d, files);
    }
    let shown = ctx.pure_ok(&p, &["show"]);
    assert!(shown.contains("\n@@@ ") && !shown.contains("--cc clean"));
    same_merge(&ctx, &g, &p);
}

#[test]
fn combined_diff_of_three_parents() {
    let ctx = ctx!("octopus");
    let (g, p) = pair(&ctx, "oct");
    let (a, b, c) = (
        lines(&[(2, "a")]),
        lines(&[(9, "b")]),
        lines(&[(9, ""), (19, "c")]),
    );
    let merged = lines(&[(2, "a"), (9, "bc"), (19, "c")]);
    let files: Versions<'_> = &[
        ("f", &[Some(&a), Some(&b), Some(&c), Some(&merged)]),
        // Two versions, one of them taken: shown by `-c` only.
        ("two", &[Some("1\n"), Some("2\n"), Some("2\n"), Some("1\n")]),
        (
            "three",
            &[Some("1\n"), Some("2\n"), Some("3\n"), Some("0\n")],
        ),
        (
            "mode",
            &[Some("m\n"), Some("m\n"), Some("m\n"), Some("m\n")],
        ),
        ("gone", &[Some("1\n"), Some("2\n"), Some("1\n"), None]),
    ];
    for d in [&g, &p] {
        commit_merge(&ctx, d, files);
    }
    assert!(ctx.pure_ok(&p, &["show"]).contains("\n@@@@ "));
    same_merge(&ctx, &g, &p);
}

#[test]
fn diff_of_conflicted_paths() {
    let ctx = ctx!("diff-conflict");
    let (g, p) = pair(&ctx, "conf");
    for d in [&g, &p] {
        let commit = |msg: &str, files: &[(&str, &str)]| {
            for (name, text) in files {
                write(d, name, text);
            }
            ctx.git_ok(d, &["add", "-A"]);
            ctx.git_ok(d, &["commit", "-q", "-m", msg]);
        };
        let names = [
            "both",
            "deleted here",
            "deleted there",
            "ours",
            "resolved",
            "removed",
        ];
        commit("base", &names.map(|n| (n, "base\n")));
        ctx.git_ok(d, &["checkout", "-q", "-b", "side"]);
        ctx.git_ok(d, &["rm", "-q", "deleted there"]);
        commit(
            "theirs",
            &["both", "deleted here", "ours", "resolved", "removed"].map(|n| (n, "theirs\n")),
        );
        ctx.git_ok(d, &["checkout", "-q", "main"]);
        ctx.git_ok(d, &["rm", "-q", "deleted here"]);
        commit(
            "ours",
            &["both", "deleted there", "ours", "resolved", "removed"].map(|n| (n, "ours\n")),
        );
        assert_eq!(ctx.git(d, &["merge", "-q", "side"]).code, 1);
        write(d, "ours", "ours\n");
        write(d, "resolved", "new\n");
        std::fs::remove_file(d.join("removed")).unwrap();
        write(d, "a.txt", "also edited\n");
    }
    for what in [&[][..], &["HEAD"], &["--cached"], &["--", "both", "a.txt"]] {
        same_diffs(&ctx, (&g, &p), what);
    }
}
