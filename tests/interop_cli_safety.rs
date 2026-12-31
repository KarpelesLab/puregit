//! CLI parity: `checkout`, `switch`, `merge` and `reset --hard` in a work tree
//! with local work in it. Real `git` and `puregit` run the same command on two
//! copies of the same repository; exit code, stderr, every work-tree file, the
//! index, `HEAD` and all refs must come out identical — whether the command
//! carries the changes over or refuses.
//!
//! The few cases where git itself destroys work are at the end: there puregit
//! refuses, and must leave everything untouched.
//!
//! Skips (with a notice) when `git` is not on `PATH`, unless
//! `PUREGIT_REQUIRE_GIT=1`.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use support::{Ctx, Out, Tool, copy_dir, write};

macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(c) => c,
            None => return,
        }
    };
}

/// One step of preparing the local state of a case.
#[derive(Clone, Copy)]
enum Do {
    /// Write a file, creating its parents.
    W(&'static str, &'static str),
    /// Remove a file or directory.
    Rm(&'static str),
    /// Create an empty directory.
    Dir(&'static str),
    /// Run real git.
    Git(&'static [&'static str]),
    /// Leave unresolved conflict entries for a path in the index.
    Unmerged(&'static str),
    /// Mark a file executable.
    #[cfg(unix)]
    Exec(&'static str),
    /// Replace a path by a symbolic link: (path, target).
    #[cfg(unix)]
    Link(&'static str, &'static str),
}
use Do::*;

/// Builds the repository all cases start from. `main` (checked out) and `other`
/// share `keep`, `dd/z` and `.gitignore`; between them, `f` is modified,
/// `gone` deleted, `new` and `nd/q` added, `mode` made executable, the directory
/// `d2f` becomes a file, the file `f2d` a directory, and `t.ign`, which the
/// ignore rules match, is added. `mine` is `main` plus an unrelated commit, and
/// `clash` is `main` with a conflicting change to `f`.
fn base(ctx: &Ctx) -> PathBuf {
    let d = ctx.dir("base");
    ctx.git_init(&d, &[]);
    let commit = |msg: &str| {
        ctx.git_ok(&d, &["add", "-A"]);
        ctx.git_ok(&d, &["commit", "-q", "-m", msg]);
    };
    for (p, c) in [
        ("f", "f1\n"),
        ("keep", "keep\n"),
        ("gone", "gone\n"),
        ("mode", "mode\n"),
        ("d2f/x", "x\n"),
        ("d2f/y", "y\n"),
        ("f2d", "file\n"),
        ("dd/z", "z\n"),
        (".gitignore", "*.ign\n"),
    ] {
        write(&d, p, c);
    }
    commit("base");
    ctx.git_ok(&d, &["branch", "mine"]);
    ctx.git_ok(&d, &["branch", "clash"]);

    ctx.git_ok(&d, &["checkout", "-q", "-b", "other"]);
    std::fs::remove_file(d.join("gone")).unwrap();
    std::fs::remove_file(d.join("f2d")).unwrap();
    std::fs::remove_dir_all(d.join("d2f")).unwrap();
    for (p, c) in [
        ("f", "f2\n"),
        ("d2f", "file now\n"),
        ("f2d/i", "i\n"),
        ("new", "new\n"),
        ("nd/q", "q\n"),
        ("t.ign", "tracked though ignored\n"),
    ] {
        write(&d, p, c);
    }
    support::set_exec(&d.join("mode"));
    ctx.git_ok(&d, &["add", "-A"]);
    ctx.git_ok(&d, &["add", "-f", "t.ign"]);
    ctx.git_ok(&d, &["update-index", "--chmod=+x", "mode"]);
    ctx.git_ok(&d, &["commit", "-q", "-m", "other"]);

    ctx.git_ok(&d, &["checkout", "-q", "mine"]);
    write(&d, "mine", "mine\n");
    commit("mine");
    ctx.git_ok(&d, &["checkout", "-q", "clash"]);
    write(&d, "f", "f3\n");
    commit("clash");
    ctx.git_ok(&d, &["checkout", "-q", "main"]);
    d
}

fn prepare(ctx: &Ctx, d: &Path, steps: &[Do]) {
    for step in steps {
        match *step {
            W(p, c) => write(d, p, c),
            Rm(p) => {
                let p = d.join(p);
                if p.is_dir() {
                    std::fs::remove_dir_all(p).unwrap();
                } else {
                    std::fs::remove_file(p).unwrap();
                }
            }
            Dir(p) => std::fs::create_dir_all(d.join(p)).unwrap(),
            Git(args) => {
                ctx.git_ok(d, args);
            }
            Unmerged(p) => {
                let id = ctx.git_ok(d, &["rev-parse", &format!(":{p}")]);
                let id = id.trim();
                ctx.git_ok(d, &["rm", "-q", "--cached", p]);
                let lines: String = (1..=3)
                    .map(|stage| format!("100644 {id} {stage}\t{p}\n"))
                    .collect();
                let args = ["update-index", "--index-info"];
                let o = ctx.run_full(Tool::Git, d, &args, Some(lines.as_bytes()), &[]);
                assert!(o.ok(), "{}", o.err());
            }
            #[cfg(unix)]
            Exec(p) => support::set_exec(&d.join(p)),
            #[cfg(unix)]
            Link(p, target) => {
                let _ = std::fs::remove_file(d.join(p));
                std::os::unix::fs::symlink(target, d.join(p)).unwrap();
            }
        }
    }
}

/// Everything in the work tree: files with their content (and executable bit),
/// links with their target, and directories.
fn files(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            let rel = path.strip_prefix(root).unwrap();
            let rel = rel.to_string_lossy().replace('\\', "/");
            if rel == ".git" {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let what = if meta.is_dir() {
                walk(root, &path, out);
                "dir".to_string()
            } else if meta.is_symlink() {
                format!("link {}", std::fs::read_link(&path).unwrap().display())
            } else {
                #[cfg(unix)]
                let exec = {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode() & 0o100 != 0
                };
                #[cfg(not(unix))]
                let exec = false;
                let content = std::fs::read(&path).unwrap();
                format!("exec={exec} {}", String::from_utf8_lossy(&content))
            };
            out.insert(rel, what);
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Runs with git's advice enabled, so the full message is compared.
fn run(ctx: &Ctx, tool: Tool, d: &Path, args: &[&str]) -> Out {
    ctx.run_full(tool, d, args, None, &[("GIT_ADVICE", "1")])
}

/// Prepares two copies of `base`, runs `args` in each with its tool, and compares
/// everything. Returns git's result, for the caller to check that the case
/// exercises what it means to.
fn case(ctx: &Ctx, base: &Path, name: &str, steps: &[Do], args: &[&str]) -> Out {
    let [g, p] = ["git", "pure"].map(|tool| {
        let d = ctx.dir(&format!("case-{tool}"));
        copy_dir(base, &d);
        prepare(ctx, &d, steps);
        d
    });
    let (a, b) = (
        run(ctx, Tool::Git, &g, args),
        run(ctx, Tool::Pure, &p, args),
    );
    assert_eq!(
        (a.code, a.err()),
        (b.code, b.err()),
        "{name}: exit code or stderr of {args:?} differs (left: git)"
    );
    // What a merge prints is compared in `interop_cli_merge`.
    if args[0] != "merge" {
        assert_eq!(a.out(), b.out(), "{name}: stdout of {args:?} differs");
    }
    assert_eq!(files(&g), files(&p), "{name}: files differ after {args:?}");
    assert_eq!(
        ctx.state(&g),
        ctx.state(&p),
        "{name}: index, HEAD or refs differ after {args:?}"
    );
    a
}

const OTHER: &[&str] = &["checkout", "other"];

#[test]
fn checkout_carries_local_changes_over() {
    let ctx = ctx!("safety-carry");
    let b = base(&ctx);
    for (name, steps) in [
        ("clean", &[][..]),
        (
            "unrelated changes",
            &[
                W("keep", "local\n"),
                W("dd/z", "staged\n"),
                Git(&["add", "dd/z"]),
                W("added", "a\n"),
                Git(&["add", "added"]),
                W("untracked", "u\n"),
            ],
        ),
        ("unstaged deletion", &[Rm("keep")]),
        ("staged deletion", &[Git(&["rm", "-q", "keep"])]),
        (
            "removed from the index only",
            &[Git(&["rm", "-q", "--cached", "keep"])],
        ),
        (
            "staged, then reverted",
            &[
                W("keep", "staged\n"),
                Git(&["add", "keep"]),
                W("keep", "keep\n"),
            ],
        ),
        (
            "staged add, then deleted",
            &[W("added", "a\n"), Git(&["add", "added"]), Rm("added")],
        ),
        (
            "intent to add",
            &[W("added", "a\n"), Git(&["add", "-N", "added"])],
        ),
        (
            "staged as in the target",
            &[W("f", "f2\n"), Git(&["add", "f"])],
        ),
        (
            "staged as in the target, then modified",
            &[W("f", "f2\n"), Git(&["add", "f"]), W("f", "more\n")],
        ),
        (
            "added as in the target",
            &[W("new", "new\n"), Git(&["add", "new"])],
        ),
        ("missing files", &[Rm("f"), Rm("gone"), Rm("d2f")]),
        ("deletion already staged", &[Git(&["rm", "-q", "gone"])]),
        ("ignored file in the way", &[W("t.ign", "mine\n")]),
        (
            "ignored file in a replaced directory",
            &[W("d2f/u.ign", "u\n")],
        ),
        (
            "ignored directory in the way",
            &[W(".git/info/exclude", "/new/\n"), W("new/z", "z\n")],
        ),
        (
            "ignored file where a directory goes",
            &[W(".git/info/exclude", "nd\n"), W("nd", "u\n")],
        ),
        ("empty directory in the way", &[Dir("new"), Dir("d2f/s")]),
        (
            "nothing checked out yet",
            &[
                Rm(".git/index"),
                Rm("f"),
                Rm("keep"),
                Rm("gone"),
                Rm("mode"),
                Rm("d2f"),
                Rm("f2d"),
                Rm("dd"),
                Rm(".gitignore"),
            ],
        ),
    ] {
        let o = case(&ctx, &b, name, steps, OTHER);
        assert_eq!(o.code, 0, "{name}: {}", o.err());
    }
}

#[test]
fn checkout_refuses_to_lose_work() {
    let ctx = ctx!("safety-refuse");
    let b = base(&ctx);
    let cases = [
        ("modified", &[W("f", "local\n")][..]),
        ("untracked", &[W("new", "u\n")]),
        ("untracked, same content", &[W("new", "new\n")]),
        (
            "modified and untracked",
            &[W("f", "local\n"), W("new", "u\n"), W("gone", "local\n")],
        ),
        (
            "every kind at once",
            &[
                W("f", "local\n"),
                W("new", "u\n"),
                W("d2f/u", "u\n"),
                Git(&["rm", "-q", "--cached", "gone"]),
            ],
        ),
        (
            "every kind at once, without advice",
            &[
                Git(&["config", "advice.commitBeforeMerge", "false"]),
                W("f", "local\n"),
                W("new", "u\n"),
                W("d2f/u", "u\n"),
                Git(&["rm", "-q", "--cached", "gone"]),
            ],
        ),
        ("staged", &[W("f", "local\n"), Git(&["add", "f"])]),
        ("same as the target, unstaged", &[W("f", "f2\n")]),
        ("staged deletion", &[Git(&["rm", "-q", "f"])]),
        (
            "dropped from the index",
            &[Git(&["rm", "-q", "--cached", "f"])],
        ),
        ("staged add", &[W("new", "u\n"), Git(&["add", "new"])]),
        (
            "intent to add",
            &[W("new", "new\n"), Git(&["add", "-N", "new"])],
        ),
        ("untracked in a replaced directory", &[W("d2f/s/u", "u\n")]),
        ("modified in a replaced directory", &[W("d2f/x", "u\n")]),
        ("modified, becoming a directory", &[W("f2d", "u\n")]),
        ("untracked file, becoming a directory", &[W("nd", "u\n")]),
        (
            "staged file, becoming a directory",
            &[W("nd", "u\n"), Git(&["add", "nd"])],
        ),
        ("untracked directory in the way", &[W("new/z", "u\n")]),
        (
            "nested repository in the way",
            &[Git(&["init", "-q", "new"])],
        ),
        (
            "tracked file replaced by a directory",
            &[Rm("f"), W("f/u", "u\n"), Rm("gone"), W("gone/u", "u\n")],
        ),
        (
            "tracked file replaced by an empty directory",
            &[Rm("f"), Dir("f"), Rm("gone"), Dir("gone")],
        ),
        ("modified, mode change", &[W("mode", "local\n")]),
        ("unmerged", &[Unmerged("keep"), W("f", "local\n")]),
        (
            "unborn, untracked",
            &[
                Git(&["checkout", "-q", "--orphan", "fresh"]),
                Git(&["rm", "-rfq", "."]),
                W("f", "u\n"),
                W("new", "u\n"),
            ],
        ),
        (
            "unborn, staged",
            &[
                Git(&["checkout", "-q", "--orphan", "fresh"]),
                Git(&["rm", "-rfq", "."]),
                W("f", "u\n"),
                Git(&["add", "f"]),
            ],
        ),
        ("no index", &[Rm(".git/index")]),
        ("empty index", &[Git(&["rm", "-rq", "--cached", "."])]),
        (
            "assumed unchanged",
            &[
                Git(&["update-index", "--assume-unchanged", "f"]),
                W("f", "local\n"),
            ],
        ),
    ];
    support::check_all(cases, |(name, steps)| {
        // Git goes ahead here and destroys the file where file names are not
        // case-sensitive.
        if cfg!(any(windows, target_os = "macos")) && name == "staged file, becoming a directory" {
            return;
        }
        let o = case(&ctx, &b, name, steps, OTHER);
        assert_eq!(o.code, 1, "{name}: {}", o.err());
        // The same rules, whichever way the switch is spelled.
        case(&ctx, &b, name, steps, &["switch", "--detach", "other"]);
    });
}

#[cfg(unix)]
#[test]
fn checkout_with_links_and_modes() {
    let ctx = ctx!("safety-links");
    let b = base(&ctx);
    // `ln` points elsewhere on `links`, and `mode` differs already.
    let links: &[Do] = &[
        Link("ln", "keep"),
        Git(&["add", "ln"]),
        Git(&["commit", "-q", "-m", "link"]),
        Git(&["checkout", "-q", "-b", "links"]),
        Link("ln", "f"),
        Link("f", "keep"),
        Git(&["commit", "-qam", "links"]),
        Git(&["checkout", "-q", "main"]),
    ];
    for (name, more, code) in [
        ("clean", &[][..], 0),
        ("link retargeted", &[Link("ln", "zz")], 1),
        ("link became a file", &[Rm("ln"), W("ln", "keep")], 1),
        ("file became a link", &[Link("f", "keep")], 1),
        ("mode changed", &[Exec("f")], 1),
        (
            "mode changed, not tracked",
            &[Git(&["config", "core.filemode", "false"]), Exec("f")],
            0,
        ),
        ("carried mode change", &[Exec("keep")], 0),
        ("carried type change", &[Link("keep", "f")], 0),
    ] {
        let steps = [links, more].concat();
        let o = case(&ctx, &b, name, &steps, &["checkout", "links"]);
        assert_eq!(o.code, code, "{name}: {}", o.err());
    }
    let o = case(&ctx, &b, "mode same", &[Exec("mode")], OTHER);
    assert_eq!(o.code, 1);
    // A directory swapped for a link: its files count as gone, and the link as
    // untracked. Nothing behind it is touched.
    let outside = ctx.dir("outside");
    write(&outside, "x", "x\n");
    write(&outside, "y", "y\n");
    let steps = [Rm("d2f"), Link("d2f", "../outside")];
    let o = case(&ctx, &b, "directory became a link", &steps, OTHER);
    assert_eq!(o.code, 1);
    assert_eq!(files(&outside).len(), 2);
}

#[test]
fn new_branches() {
    let ctx = ctx!("safety-new-branch");
    let b = base(&ctx);
    let local: &[Do] = &[W("f", "local\n"), W("keep", "s\n"), Git(&["add", "keep"])];
    let unborn: &[Do] = &[Git(&["checkout", "-q", "--orphan", "fresh"])];
    for (name, steps, args, code) in [
        ("keeps changes", local, &["checkout", "-b", "nb"][..], 0),
        ("keeps changes", local, &["switch", "-c", "nb"], 0),
        ("from HEAD", local, &["checkout", "-b", "nb", "HEAD"], 0),
        // Refused: the state comparison covers that `nb` does not exist.
        ("refused", local, &["checkout", "-b", "nb", "other"], 1),
        ("refused", local, &["switch", "-c", "nb", "other"], 1),
        ("forced", local, &["checkout", "-f", "-b", "nb"], 0),
        ("forced", local, &["checkout", "-f", "-b", "nb", "other"], 0),
        ("forced", local, &["switch", "-f", "-c", "nb"], 0),
        ("forced", local, &["switch", "-f", "-c", "nb", "other"], 0),
        ("unmerged", &[Unmerged("f")], &["checkout", "-b", "nb"], 0),
        ("unborn", unborn, &["checkout", "-b", "nb"], 0),
    ] {
        let o = case(&ctx, &b, name, steps, args);
        assert_eq!(o.code, code, "{name} {args:?}: {}", o.err());
    }
}

#[test]
fn staying_on_the_same_commit() {
    let ctx = ctx!("safety-same");
    let b = base(&ctx);
    let local: &[Do] = &[Rm("f"), W("keep", "local\n"), W("new", "u\n")];
    for args in [
        &["checkout"][..],
        &["checkout", "main"],
        &["checkout", "HEAD"],
        &["checkout", "--detach"],
        &["checkout", "-q", "main"],
        &["checkout", "-f"],
        &["checkout", "-f", "main"],
        &["switch", "main"],
        &["switch", "--discard-changes", "main"],
    ] {
        case(&ctx, &b, "local changes", local, args);
        case(&ctx, &b, "unmerged", &[Unmerged("f")], args);
    }
}

#[test]
fn forcing() {
    let ctx = ctx!("safety-force");
    let b = base(&ctx);
    let mixed: &[Do] = &[
        W("f", "local\n"),
        W("keep", "local\n"),
        W("added", "a\n"),
        Git(&["add", "added"]),
        W("d2f/u", "u\n"),
        W("new/z", "u\n"),
        W("nd", "u\n"),
        W("untouched", "u\n"),
    ];
    let tracked: &[Do] = &[W("f", "local\n"), W("added", "a\n"), Git(&["add", "added"])];
    let untracked: &[Do] = &[W("f", "local\n"), W("new", "u\n"), W("nd", "u\n")];
    for (name, steps, args, code) in [
        ("mixed", mixed, &["checkout", "-f", "other"][..], 0),
        ("mixed", mixed, &["checkout", "--force", "other"], 0),
        ("mixed", mixed, &["switch", "-f", "other"], 0),
        ("mixed", mixed, &["reset", "--hard", "other"], 0),
        ("mixed", mixed, &["reset", "--hard"], 0),
        (
            "mixed",
            mixed,
            &["switch", "--discard-changes", "other"],
            128,
        ),
        (
            "tracked",
            tracked,
            &["switch", "--discard-changes", "other"],
            0,
        ),
        // --discard-changes only gives up changes to tracked files.
        (
            "untracked",
            untracked,
            &["switch", "--discard-changes", "other"],
            128,
        ),
        (
            "unmerged",
            &[Unmerged("f")],
            &["checkout", "-f", "other"],
            0,
        ),
        (
            "file replaced by a directory",
            &[Rm("f"), W("f/u", "u\n")],
            &["reset", "--hard"],
            0,
        ),
        (
            "left out of the work tree",
            &[
                Git(&["update-index", "--skip-worktree", "keep"]),
                Rm("keep"),
            ],
            &["checkout", "-f", "other"],
            0,
        ),
    ] {
        let o = case(&ctx, &b, name, steps, args);
        assert_eq!(o.code, code, "{name} {args:?}: {}", o.err());
    }
}

#[test]
fn merges() {
    let ctx = ctx!("safety-merge");
    let b = base(&ctx);
    let on_mine = Git(&["checkout", "-q", "mine"]);
    // (name, local work, exit code fast-forwarding, exit code merging)
    for (name, steps, forward, merged) in [
        ("carried", &[W("keep", "local\n"), W("u", "u\n")][..], 0, 0),
        ("missing", &[Rm("f"), Rm("keep")], 0, 0),
        ("ignored", &[W("t.ign", "u\n")], 0, 0),
        ("modified", &[W("f", "local\n")], 1, 2),
        ("untracked", &[W("new", "u\n"), W("nd", "u\n")], 1, 2),
        (
            "both",
            &[W("f", "local\n"), W("new", "u\n"), W("d2f/u", "u\n")],
            1,
            2,
        ),
        ("staged", &[W("f", "local\n"), Git(&["add", "f"])], 1, 2),
        // A true merge does not tolerate anything staged.
        (
            "staged elsewhere",
            &[
                W("keep", "s\n"),
                W("added", "a\n"),
                Git(&["add", "keep", "added"]),
            ],
            0,
            2,
        ),
        (
            "intent to add",
            &[W("added", "a\n"), Git(&["add", "-N", "added"])],
            0,
            128,
        ),
        ("unmerged", &[Unmerged("keep")], 128, 128),
    ] {
        let o = case(&ctx, &b, name, steps, &["merge", "other"]);
        assert_eq!(o.code, forward, "{name}, fast-forward: {}", o.err());
        // Both tools create the merge commit, so equal refs mean equal commits.
        let steps = [&[on_mine], steps].concat();
        let o = case(&ctx, &b, name, &steps, &["merge", "other"]);
        assert_eq!(o.code, merged, "{name}, merge: {}", o.err());
        case(&ctx, &b, name, &steps, &["merge", "main"]);
    }
    // Local work in the way takes precedence over conflicts.
    let steps = [Git(&["checkout", "-q", "clash"]), W("f", "local\n")];
    let o = case(&ctx, &b, "conflict", &steps, &["merge", "other"]);
    assert_eq!(o.code, 2);
}

/// Where git loses work without a word, puregit refuses.
#[test]
fn stricter_than_git() {
    let ctx = ctx!("safety-stricter");
    let b = base(&ctx);
    let refused = |name: &str, steps: &[Do], args: &[&str], code: i32, path: &str| {
        let d = ctx.dir("stricter");
        copy_dir(&b, &d);
        prepare(&ctx, &d, steps);
        let before = (files(&d), ctx.state(&d));
        let o = run(&ctx, Tool::Pure, &d, args);
        assert_eq!(o.code, code, "{name}: {}", o.err());
        assert!(o.err().contains(path), "{name}: {}", o.err());
        assert_eq!(before, (files(&d), ctx.state(&d)), "{name}: changed");
    };
    refused(
        "staged file in a directory that becomes a file",
        &[W("d2f/u", "u\n"), Git(&["add", "d2f/u"])],
        OTHER,
        1,
        "d2f/u",
    );
    refused(
        "untracked files where a tracked one was",
        &[Rm("f"), W("f/u", "u\n")],
        &["switch", "--discard-changes", "other"],
        128,
        "'f'",
    );
    #[cfg(unix)]
    refused(
        "untracked link where a tracked directory was",
        &[
            Git(&["checkout", "-q", "other"]),
            W("dd/z", "changed\n"),
            Git(&["commit", "-qam", "dd"]),
            Git(&["checkout", "-q", "main"]),
            Rm("dd"),
            Link("dd", "elsewhere"),
        ],
        OTHER,
        1,
        "dd/z",
    );
    refused(
        "submodule that becomes a file",
        &[
            Git(&["init", "-q", "new"]),
            Git(&["-C", "new", "commit", "-q", "--allow-empty", "-m", "sub"]),
            Git(&["add", "new"]),
            Git(&["commit", "-q", "-m", "add submodule"]),
            Git(&["checkout", "-q", "-b", "filed"]),
            Git(&["rm", "-q", "--cached", "new"]),
            Git(&["commit", "-q", "-m", "drop submodule"]),
            Git(&["read-tree", "other"]),
            Git(&["commit", "-q", "-m", "as other"]),
            Git(&["symbolic-ref", "HEAD", "refs/heads/main"]),
            Git(&["reset", "-q"]),
        ],
        &["checkout", "filed"],
        1,
        "new",
    );
}

/// Git tells an unmodified file by its times, in whole seconds, and its size. An
/// edit within the second in which the index was written is therefore in doubt,
/// and writing the index again must not settle that in favour of "unmodified".
#[test]
fn an_edit_in_the_second_of_the_index_stays_visible() {
    use std::time::{Duration, UNIX_EPOCH};
    let ctx = ctx!("safety-racy");
    let b = base(&ctx);
    let set = |file: &Path, ms: u64| {
        let time = UNIX_EPOCH + Duration::from_millis(1_700_000_000_000 + ms);
        let file = std::fs::File::options().write(true).open(file).unwrap();
        file.set_modified(time).unwrap();
    };
    for args in [
        &["merge", "other"][..],
        &["checkout", "-q", "other"],
        &["checkout", "-q", "-b", "fresh"],
        &["add", "extra"],
        &["mv", "mode", "moved"],
        &["rm", "-q", "mode"],
        &["reset", "-q"],
        &["commit", "-q", "--allow-empty", "-m", "c"],
    ] {
        let d = ctx.dir("racy");
        copy_dir(&b, &d);
        // The time of the inode cannot be set, so git is told not to use it.
        ctx.git_ok(&d, &["config", "core.trustctime", "false"]);
        std::fs::write(d.join("extra"), "e\n").unwrap();
        let keep = d.join("keep");
        let was = std::fs::read(&keep).unwrap();
        set(&keep, 0);
        ctx.git_ok(&d, &["update-index", "-q", "--really-refresh"]);
        std::fs::write(&keep, vec![b'x'; was.len()]).unwrap();
        set(&keep, 7);
        set(&d.join(".git/index"), 2);
        ctx.pure_ok(&d, args);
        let changed = ctx.git_ok(&d, &["diff", "--name-only", "--", "keep"]);
        assert_eq!(changed.trim_end(), "keep", "after {args:?}");
    }
}
