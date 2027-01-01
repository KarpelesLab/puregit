//! CLI parity: `git merge` and everything around a merge in progress. Real
//! `git` and `puregit` run the same commands on two copies of the same
//! repository; output, exit code, work-tree files, index stages, the state files
//! in `.git` and the resulting commits must come out identical.
//!
//! The line merge itself is compared with `git merge-file` on random inputs.
//!
//! Exit codes, files, the index, refs and commits are held to whatever git is
//! installed. The wording of messages changes between git versions, though, so it
//! is only required to match for the version it was taken from (see
//! [`verified_git`]); with any other, a difference is printed and passed over.
//!
//! Skips (with a notice) when `git` is not on `PATH`, unless
//! `PUREGIT_REQUIRE_GIT=1`.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use puregit::diff::{ConflictStyle, Merge3Options, merge3_with};

use support::{Ctx, Tool, copy_dir, write};

macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(c) => c,
            None => return,
        }
    };
}

/// One step of preparing a commit, or of the work done between two commands.
#[derive(Clone, Copy)]
enum Do {
    /// Write a file, creating its parents.
    W(&'static str, &'static str),
    /// Append to a file.
    A(&'static str, &'static str),
    /// Remove a file or directory.
    Rm(&'static str),
    /// Rename a file.
    Mv(&'static str, &'static str),
    /// Make a file executable.
    #[cfg(unix)]
    Exec(&'static str),
    /// Create a symbolic link: (path, target).
    #[cfg(unix)]
    Link(&'static str, &'static str),
    /// Run real git in both repositories.
    Git(&'static [&'static str]),
    /// Run the command with each tool in its own repository and compare
    /// everything.
    Run(&'static [&'static str]),
}
use Do::*;

impl Do {
    fn aborts(self) -> bool {
        matches!(self, Run(["merge", "--abort"]))
    }
}

fn apply(ctx: &Ctx, d: &Path, step: Do) {
    match step {
        W(p, c) => write(d, p, c),
        A(p, c) => {
            let old = std::fs::read_to_string(d.join(p)).unwrap();
            write(d, p, &(old + c));
        }
        Rm(p) => {
            let p = d.join(p);
            if p.is_dir() {
                std::fs::remove_dir_all(p).unwrap();
            } else {
                std::fs::remove_file(p).unwrap();
            }
        }
        Mv(from, to) => {
            std::fs::create_dir_all(d.join(to).parent().unwrap()).unwrap();
            std::fs::rename(d.join(from), d.join(to)).unwrap();
        }
        #[cfg(unix)]
        Exec(p) => support::set_exec(&d.join(p)),
        #[cfg(unix)]
        Link(p, target) => {
            let _ = std::fs::remove_file(d.join(p));
            std::os::unix::fs::symlink(target, d.join(p)).unwrap();
        }
        Git(args) => {
            ctx.git_ok(d, args);
        }
        Run(_) => unreachable!("only between commands"),
    }
}

/// `10` to `19`, one per line: long enough to be recognized when renamed.
const TEN: &str = "10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n";
const TEN_A: &str = "10\n11\nA\n13\n14\n15\n16\n17\n18\n19\n";
const TEN_B: &str = "10\n11\nB\n13\n14\n15\n16\n17\n18\n19\n";
const TWENTY: &str = "20\n21\n22\n23\n24\n25\n26\n27\n28\n29\n";

const TWENTY_FRONT: &str = "front\n20\n21\n22\n23\n24\n25\n26\n27\n28\n29\n";

/// A repository with `main` (checked out, tagged `start`) and `side` branching
/// off a common commit.
fn repo(ctx: &Ctx, base: &[Do], ours: &[Do], theirs: &[Do]) -> PathBuf {
    let d = ctx.dir("base");
    ctx.git_init(&d, &[]);
    let commit = |steps: &[Do], msg: &str| {
        for step in steps {
            apply(ctx, &d, *step);
        }
        ctx.git_ok(&d, &["add", "-A"]);
        ctx.git_ok(&d, &["commit", "-q", "--allow-empty", "-m", msg]);
    };
    commit(&[W("f1", TEN), W("f2", TWENTY), W("keep", "k\n")], "root");
    commit(base, "base");
    ctx.git_ok(&d, &["checkout", "-q", "-b", "side"]);
    commit(theirs, "side");
    ctx.git_ok(&d, &["checkout", "-q", "main"]);
    commit(ours, "ours");
    ctx.git_ok(&d, &["tag", "start"]);
    d
}

/// Every file in the work tree, with content and mode, and every directory.
fn files(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            let rel = path.strip_prefix(root).unwrap();
            let rel = rel.to_string_lossy().replace('\\', "/");
            if rel.ends_with(".git") {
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

/// The state of an operation in progress, and what the reflogs say happened.
fn git_dir_state(d: &Path) -> String {
    let mut s = String::new();
    // Without a merge in progress it is a leftover git may or may not clean up.
    let merging = d.join(".git/MERGE_HEAD").exists();
    for name in [
        "MERGE_HEAD",
        "MERGE_AUTOSTASH",
        "MERGE_MSG",
        "MERGE_MODE",
        "ORIG_HEAD",
        "AUTO_MERGE",
        "SQUASH_MSG",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "rebase-merge/head-name",
        "rebase-merge/orig-head",
        "rebase-merge/onto",
        "rebase-merge/git-rebase-todo",
        "rebase-merge/done",
        "rebase-merge/stopped-sha",
        "rebase-merge/message",
        "rebase-merge/author-script",
        "rebase-merge/autostash",
        "sequencer/head",
        "sequencer/todo",
        "sequencer/abort-safety",
        "sequencer/opts",
    ] {
        if name == "AUTO_MERGE" && !merging {
            continue;
        }
        if let Ok(data) = std::fs::read(d.join(".git").join(name)) {
            s.push_str(&format!("-- {name}\n{}\n", String::from_utf8_lossy(&data)));
        }
    }
    for name in ["HEAD", "refs/heads/main"] {
        let log = std::fs::read_to_string(d.join(".git/logs").join(name)).unwrap_or_default();
        for line in log.lines() {
            let (ids, what) = line.split_once('\t').unwrap_or((line, ""));
            let ids: Vec<&str> = ids.split(' ').take(2).collect();
            s.push_str(&format!("{name}: {} {what}\n", ids.join(" ")));
        }
    }
    s
}

/// Whether the installed git is of the version whose messages, and choices among
/// equally good diffs, puregit was compared with.
fn verified_git(ctx: &Ctx) -> bool {
    ctx.git_ok(ctx.root(), &["--version"])
        .starts_with("git version 2.55.")
}

/// Compares what the tools printed: exactly for a verified git, otherwise only
/// whether there was anything.
fn same_text(ctx: &Ctx, what: &str, git: &str, pure: &str) {
    if git == pure {
        return;
    }
    if verified_git(ctx) || git.is_empty() != pure.is_empty() {
        panic!("{what} differs\n git: {git:?}\npure: {pure:?}");
    }
    eprintln!("note: {what} is worded differently\n git: {git:?}\npure: {pure:?}");
}

/// Goes through `steps` in two copies of `base`, comparing the outcome of every
/// command. Returns the exit code of the last.
fn case(ctx: &Ctx, base: &Path, name: &str, steps: &[Do]) -> i32 {
    case_with(ctx, base, name, steps, "1")
}

fn case_with(ctx: &Ctx, base: &Path, name: &str, steps: &[Do], advice: &str) -> i32 {
    let [g, p] = ["git", "pure"].map(|tool| {
        let d = ctx.dir(&format!("case-{tool}"));
        copy_dir(base, &d);
        // Not copied: links.
        ctx.git_ok(&d, &["reset", "-q", "--hard"]);
        let _ = std::fs::remove_file(d.join(".git/ORIG_HEAD"));
        d
    });
    let mut code = 0;
    for step in steps {
        let Run(args) = step else {
            for d in [&g, &p] {
                apply(ctx, d, *step);
            }
            continue;
        };
        let env = [("GIT_ADVICE", advice), ("GIT_EDITOR", "true")];
        let a = ctx.run_full(Tool::Git, &g, args, None, &env);
        let b = ctx.run_full(Tool::Pure, &p, args, None, &env);
        // Git 2.56 began distinguishing missing entries from conflicts.
        // Check the legacy result as well, and still compare both messages
        // and every file, index and ref below.
        let expected = if matches!(*args, ["stash", "pop" | "apply" | "drop" | "show"])
            && a.err().trim() == "No stash entries found."
        {
            let version = ctx.git_ok(ctx.root(), &["--version"]);
            let legacy = version
                .strip_prefix("git version 2.")
                .and_then(|v| v.split('.').next()?.parse::<u32>().ok())
                .is_some_and(|minor| minor < 56);
            assert_eq!(a.code, if legacy { 1 } else { 128 });
            128
        } else {
            a.code
        };
        assert_eq!(
            expected,
            b.code,
            "{name}: exit code of {args:?}\n git: {}\npure: {}",
            a.err(),
            b.err()
        );
        same_text(
            ctx,
            &format!("{name}: stdout of {args:?}"),
            &a.out(),
            &b.out(),
        );
        // After a usage error comes the list of options.
        let (x, y) = match a.code {
            129 => (a.err_line(), b.err_line()),
            _ => (a.err(), b.err()),
        };
        same_text(ctx, &format!("{name}: stderr of {args:?}"), &x, &y);
        assert_eq!(files(&g), files(&p), "{name}: files after {args:?}");
        for (what, a, b) in [
            ("index, HEAD or refs", ctx.state(&g), ctx.state(&p)),
            (".git", git_dir_state(&g), git_dir_state(&p)),
        ] {
            if a != b {
                let only = |x: &str, y: &str| -> Vec<String> {
                    let other: Vec<&str> = y.lines().collect();
                    let lines = x.lines().filter(|l| !other.contains(l));
                    lines.map(String::from).collect()
                };
                panic!(
                    "{name}: {what} after {args:?}\n git: {:#?}\npure: {:#?}\n(git's:)\n{a}",
                    only(&a, &b),
                    only(&b, &a)
                );
            }
        }
        code = a.code;
    }
    code
}

const MERGE: Do = Run(&["merge", "side"]);

/// A name, and the changes of the common commit, ours and theirs.
type Sides = (&'static str, &'static [Do], &'static [Do], &'static [Do]);

/// Merges with conflicts of every kind, and what becomes of them.
#[test]
fn conflicts() {
    let ctx = ctx!("merge-conflicts");
    // What to do with the conflicts: give up, or stage everything and conclude.
    let finish: [&[Do]; 3] = [
        &[Run(&["merge", "--abort"])],
        &[Run(&["add", "-A"]), Run(&["commit"])],
        &[Run(&["reset", "--hard"])],
    ];
    const BIN_A: &str = "a\0";
    const BIN_B: &str = "b\0";
    #[allow(unused_mut)]
    let mut cases: Vec<Sides> = vec![
        ("content", &[], &[W("f1", TEN_A)], &[W("f1", TEN_B)]),
        (
            "content, and clean changes",
            &[W("gone", "g\n"), W("d/x", "x\n")],
            &[W("f1", TEN_A), W("mine", "m\n")],
            &[W("f1", TEN_B), W("new", "n\n"), Rm("gone"), A("d/x", "y\n")],
        ),
        ("add/add", &[], &[W("n", "a\n")], &[W("n", "b\n")]),
        ("deleted by them", &[], &[W("f1", TEN_A)], &[Rm("f1")]),
        ("deleted by us", &[], &[Rm("f1")], &[W("f1", TEN_A)]),
        (
            "binary",
            &[W("b", "0\0")],
            &[W("b", BIN_A), W("n", BIN_A)],
            &[W("b", BIN_B), W("n", BIN_B)],
        ),
        (
            "file against directory",
            &[],
            &[W("t", "file\n")],
            &[W("t/x", "x\n")],
        ),
        (
            "directory against file",
            &[],
            &[W("t/x", "x\n")],
            &[W("t", "file\n")],
        ),
        (
            "changed file against directory",
            &[],
            &[W("f1", TEN_A)],
            &[Rm("f1"), W("f1/x", "x\n")],
        ),
        (
            "directory against changed file",
            &[W("d/q", "q\n")],
            &[Rm("d"), W("d", "file\n"), Rm("f1"), W("f1/x", "x\n")],
            &[A("d/q", "more\n"), W("f1", TEN_A)],
        ),
        (
            "names taken",
            &[],
            &[W("t", "file\n"), W("t~HEAD", "1\n")],
            &[W("t/x", "x\n"), W("t~HEAD_0/x", "1\n")],
        ),
        (
            "renamed by us, changed by both",
            &[],
            &[Rm("f1"), W("g1", TEN_A)],
            &[W("f1", TEN_B)],
        ),
        (
            "renamed by them, changed by both",
            &[],
            &[W("f1", TEN_A)],
            &[Rm("f1"), W("dir/g1", TEN_B)],
        ),
        (
            "renamed the same way",
            &[],
            &[Rm("f1"), W("g", TEN_A)],
            &[Rm("f1"), W("g", TEN_B)],
        ),
        (
            "renamed differently",
            &[],
            &[Mv("f1", "g")],
            &[Mv("f1", "h")],
        ),
        (
            "renamed differently, and changed",
            &[],
            &[Rm("f1"), W("g", TEN_A)],
            &[Rm("f1"), W("h", TEN_B)],
        ),
        (
            "renamed to the same name",
            &[],
            &[Mv("f1", "g"), A("f2", "a\n")],
            &[Mv("f2", "g"), A("f1", "b\n")],
        ),
        (
            "renamed to an added name",
            &[],
            &[Mv("f1", "g")],
            &[A("f1", "b\n"), W("g", "hello\n")],
        ),
        ("renamed and deleted", &[], &[Mv("f1", "g")], &[Rm("f1")]),
        (
            "deleted and renamed, changed",
            &[],
            &[Rm("f1")],
            &[Rm("f1"), W("g", TEN_A)],
        ),
        (
            "renamed onto a directory",
            &[],
            &[Mv("f1", "g")],
            &[A("f1", "x\n"), W("g/x", "x\n")],
        ),
        (
            "attributes",
            &[W(
                ".gitattributes",
                "f1 conflict-marker-size=12\nf2 -merge\nkeep merge=union\n",
            )],
            &[W("f1", TEN_A), A("f2", "a\n"), A("keep", "a\n")],
            &[W("f1", TEN_B), A("f2", "b\n"), A("keep", "b\n")],
        ),
        (
            "names git quotes",
            &[],
            &[W("a b", "1\n"), W("\u{e9}", "1\n")],
            &[W("a b", "2\n"), W("\u{e9}", "2\n")],
        ),
        (
            "CR LF, and no final newline",
            &[W("cr", "1\r\n2\r\n"), W("n", "1\n2")],
            &[W("cr", "1\r\na\r\n"), W("n", "1\na")],
            &[W("cr", "1\r\nb\r\n"), W("n", "1\nb")],
        ),
    ];
    #[cfg(unix)]
    cases.extend([
        (
            "links",
            &[Link("l", "0")] as &[Do],
            &[Link("l", "1"), Link("n", "1")] as &[Do],
            &[Link("l", "2"), Link("n", "2")] as &[Do],
        ),
        (
            "link against changed file",
            &[],
            &[Link("f1", "x")],
            &[W("f1", TEN_A)],
        ),
        (
            "added file against link",
            &[],
            &[W("n", "n\n")],
            &[Link("n", "x")],
        ),
        (
            "executable against not",
            &[],
            &[W("n", "n\n"), Exec("n")],
            &[W("n", "n\n")],
        ),
        ("link against nothing", &[], &[Link("f1", "x")], &[Rm("f1")]),
    ]);
    for (name, base, ours, theirs) in cases {
        let b = repo(&ctx, base, ours, theirs);
        for rest in finish {
            if name == "directory against changed file" && rest.len() == 1 && rest[0].aborts() {
                // git cannot: it stumbles over the file that stands where the
                // directory is to come back.
                case(&ctx, &b, name, &[MERGE]);
                let d = ctx.root().join("case-pure");
                ctx.pure_ok(&d, &["merge", "--abort"]);
                assert_eq!(files(&d), files(&b), "{name}");
                assert_eq!(ctx.state(&d), ctx.state(&b), "{name}");
                continue;
            }
            let code = case(&ctx, &b, name, &[&[MERGE], rest].concat());
            assert_eq!(code, 0, "{name}");
        }
        let d = ctx.root().join("case-pure");
        ctx.fsck_clean(&d);
    }
}

#[test]
fn conflict_styles() {
    let ctx = ctx!("merge-style");
    let b = repo(
        &ctx,
        &[W("r", TEN)],
        &[W("f1", TEN_A), Rm("r"), W("s", TEN_A), W("n", "x\na\n")],
        &[W("f1", TEN_B), W("r", TEN_B), W("n", "x\nb\n")],
    );
    for style in [
        Git(&["config", "merge.conflictStyle", "merge"]),
        Git(&["config", "merge.conflictStyle", "diff3"]),
        Git(&["config", "merge.conflictStyle", "zdiff3"]),
    ] {
        assert_eq!(case(&ctx, &b, "style", &[style, MERGE]), 1);
    }
    let off = Git(&["config", "merge.renames", "false"]);
    assert_eq!(case(&ctx, &b, "without renames", &[off, MERGE]), 1);
}

/// Merges that succeed: the commit, its message, and the output.
#[test]
fn clean_merges() {
    let ctx = ctx!("merge-clean");
    let b = repo(
        &ctx,
        &[W("d/gone", "g\n"), W("bin", "\0\0"), W("mode", "m\n")],
        &[W("mine", "m\n"), A("f2", "end\n")],
        &[
            W("f1", TEN_A),
            W("f2", TWENTY_FRONT),
            Rm("d/gone"),
            W("bin", "\0\0\0"),
            #[cfg(unix)]
            Exec("mode"),
            Mv("keep", "x/kept"),
        ],
    );
    ctx.git_ok(&b, &["tag", "light", "side"]);
    ctx.git_ok(&b, &["tag", "-a", "-m", "tag msg\n\nmore", "ann", "side"]);
    ctx.git_ok(&b, &["update-ref", "refs/remotes/origin/side", "side"]);
    ctx.git_ok(&b, &["branch", "with/slash", "side"]);
    for args in [
        &["merge", "side"][..],
        &["merge", "-q", "side"],
        &["merge", "-n", "side"],
        &["merge", "--no-stat", "--stat", "side"],
        &["merge", "--no-ff", "side"],
        &["merge", "--ff", "--no-edit", "side"],
        &["merge", "--ff-only", "side"],
        &["merge", "--no-ff", "--ff-only", "side"],
        &["merge", "-m", "one", "-m", "two  \n\n\n# three", "side"],
        &["merge", "-mshort", "side"],
        &["merge", "--message=long", "side"],
        &["merge", "-m", "", "side"],
        &["merge", "-F", "f1", "side"],
        &["merge", "-F", "nope", "side"],
        &["merge", "--no-commit", "side"],
        &["merge", "-q", "--no-commit", "side"],
        &["merge", "--no-commit", "--no-ff", "side"],
        &["merge", "--into-name", "zork", "side"],
        &["merge", "--log", "side"],
        &["merge", "light"],
        &["merge", "ann"],
        &["merge", "origin/side"],
        &["merge", "refs/heads/side"],
        &["merge", "with/slash"],
        &["merge", "side~0"],
        &["merge", "side^0"],
        &["merge", "--no-ff", "side~1"],
        &["merge", "--no-ff", "HEAD"],
        &["merge", "nope"],
        &["merge", "side:f1"],
        &["merge", "--bogus", "side"],
        &["merge", "-Z", "side"],
        &["merge", "side", "-m"],
        &["merge"],
        &["merge", "--abort"],
        &["merge", "--continue"],
        &["merge", "--abort", "side"],
        &["merge", "--continue", "--no-ff"],
        &["merge", "--quit"],
    ] {
        case(&ctx, &b, "clean", &[Run(args)]);
        if args.contains(&"") {
            // Fast-forwarding with an empty message, git updates the files but
            // not the branch.
            continue;
        }
        // The same where the branch can just be moved forward.
        let back = Git(&["reset", "-q", "--hard", "side~1"]);
        case(&ctx, &b, "forward", &[back, Run(args)]);
        if args.contains(&"--ff-only") {
            case_with(&ctx, &b, "clean, no advice", &[Run(args)], "0");
        }
    }
    let topic = Git(&["checkout", "-q", "-b", "topic"]);
    let master = Git(&["checkout", "-q", "-b", "master"]);
    let detached = Git(&["checkout", "-q", "--detach"]);
    let suppress = Git(&["config", "merge.suppressDest", "to*"]);
    let cfg = |v: &'static [&'static str]| Git(v);
    for steps in [
        &[topic, MERGE][..],
        &[master, MERGE],
        &[detached, MERGE],
        &[topic, suppress, MERGE],
        &[master, suppress, MERGE],
        &[cfg(&["config", "merge.ff", "only"]), MERGE],
        &[cfg(&["config", "merge.ff", "false"]), MERGE],
        &[cfg(&["config", "merge.stat", "false"]), MERGE],
        &[cfg(&["config", "merge.log", "true"]), MERGE],
        // The user's own settings count as well.
        &[cfg(&["config", "--global", "merge.stat", "false"]), MERGE],
        &[cfg(&["config", "--global", "merge.stat", "true"]), MERGE],
        &[
            cfg(&["config", "branch.main.remote", "."]),
            cfg(&["config", "branch.main.merge", "refs/heads/side"]),
            Run(&["merge"]),
        ],
    ] {
        case(&ctx, &b, "settings", steps);
    }
}

/// Everything that can be done while a merge is in progress.
#[test]
fn in_progress() {
    let ctx = ctx!("merge-progress");
    let b = repo(
        &ctx,
        &[W("gone", "g\n"), W("other", "o\n")],
        &[W("f1", TEN_A)],
        &[
            W("f1", TEN_B),
            A("other", "t\n"),
            W("new", "n\n"),
            Rm("gone"),
        ],
    );
    ctx.git_ok(&b, &["checkout", "-q", "-b", "clean", "side~1"]);
    write(&b, "zz", "z\n");
    ctx.git_ok(&b, &["add", "zz"]);
    ctx.git_ok(&b, &["commit", "-q", "-m", "clean"]);
    ctx.git_ok(&b, &["checkout", "-q", "main"]);

    let resolved: &[Do] = &[MERGE, W("f1", "resolved\n"), Run(&["add", "f1"])];
    let uncommitted: &[Do] = &[Run(&["merge", "--no-commit", "clean"])];
    for start in [&[MERGE][..], resolved, uncommitted] {
        for args in [
            &["merge", "side"][..],
            &["merge", "nope"],
            &["merge", "--abort"],
            &["merge", "--quit"],
            &["merge", "--continue"],
            &["commit"],
            &["commit", "-q"],
            &["commit", "--no-edit"],
            &["commit", "-m", "mine"],
            &["commit", "-m", ""],
            &["commit", "-a", "-m", "all"],
            &["checkout"],
            &["checkout", "HEAD"],
            &["checkout", "main"],
            &["checkout", "side"],
            &["checkout", "clean"],
            &["checkout", "-b", "nb"],
            &["checkout", "-b", "nb", "HEAD"],
            &["checkout", "--detach"],
            &["checkout", "-f"],
            &["checkout", "-f", "main"],
            &["checkout", "-f", "side"],
            &["checkout", "-f", "-b", "nb"],
            &["switch", "main"],
            &["switch", "clean"],
            &["switch", "-c", "nb"],
            &["switch", "--detach"],
            &["switch", "--discard-changes", "main"],
            &["reset"],
            &["reset", "-q", "clean"],
            &["reset", "--hard"],
            &["reset", "--hard", "clean"],
            &["reset", "--soft"],
            &["reset", "--soft", "clean"],
            &["status"],
        ] {
            let steps = [start, &[Run(args), Run(&["status"])]].concat();
            case(&ctx, &b, "in progress", &steps);
            if ["merge", "commit"].contains(&args[0]) {
                case_with(&ctx, &b, "in progress, no advice", &steps, "0");
            }
        }
    }
    // Aborting keeps what is unrelated and refuses to lose anything.
    let abort = Run(&["merge", "--abort"]);
    for (name, steps, code) in [
        (
            "unrelated changes",
            &[
                W("keep", "l\n"),
                W("u", "u\n"),
                MERGE,
                A("f1", "e\n"),
                abort,
            ][..],
            0,
        ),
        (
            "merged file changed",
            &[MERGE, W("other", "l\n"), abort],
            128,
        ),
        ("added file changed", &[MERGE, W("new", "l\n"), abort], 128),
        ("deleted file back", &[MERGE, W("gone", "l\n"), abort], 128),
        ("files missing", &[MERGE, Rm("f1"), Rm("other"), abort], 0),
        (
            "staged elsewhere",
            &[MERGE, W("keep", "s\n"), Run(&["add", "keep"]), abort],
            0,
        ),
        (
            "resolved, then changed",
            &[
                MERGE,
                W("f1", "r\n"),
                Run(&["add", "f1"]),
                W("f1", "s\n"),
                abort,
            ],
            128,
        ),
        (
            "resolved by removing",
            &[MERGE, Run(&["rm", "f1"]), Run(&["merge", "--continue"])],
            0,
        ),
        (
            "local work in the way",
            &[W("new", "l\n"), W("other", "l\n"), MERGE],
            2,
        ),
    ] {
        assert_eq!(case(&ctx, &b, name, steps), code, "{name}");
    }
}

#[test]
fn unborn_and_unrelated() {
    let ctx = ctx!("merge-unborn");
    let b = repo(
        &ctx,
        &[],
        &[W("f1", TEN_A)],
        &[W("f1", TEN_B), W("new", "n\n")],
    );
    let orphan = Git(&["checkout", "-q", "--orphan", "fresh"]);
    let empty = Git(&["rm", "-rfq", "."]);
    for (name, steps, code) in [
        ("empty", &[orphan, empty, MERGE][..], 0),
        ("staged", &[orphan, MERGE], 128),
        ("untracked", &[orphan, empty, W("new", "u\n"), MERGE], 128),
        (
            "kept",
            &[orphan, empty, W("zz", "z\n"), Git(&["add", "zz"]), MERGE],
            0,
        ),
        (
            "--no-ff",
            &[orphan, empty, Run(&["merge", "--no-ff", "side"])],
            128,
        ),
        ("bad name", &[orphan, empty, Run(&["merge", "nope"])], 1),
        ("abort", &[orphan, empty, Run(&["merge", "--abort"])], 128),
    ] {
        assert_eq!(case(&ctx, &b, name, steps), code, "{name}");
    }
    let unrelated = [
        orphan,
        empty,
        W("f1", "z\n"),
        Git(&["add", "."]),
        Git(&["commit", "-qm", "orphan"]),
    ];
    let steps = [&unrelated[..], &[MERGE]].concat();
    assert_eq!(case(&ctx, &b, "unrelated", &steps), 128);
    let allowed = Run(&["merge", "--allow-unrelated-histories", "side"]);
    let steps = [&unrelated[..], &[allowed, Run(&["merge", "--abort"])]].concat();
    assert_eq!(case(&ctx, &b, "unrelated, allowed", &steps), 0);
}

/// Files marked as unchanged that were changed: git goes by the mark until it
/// has to replace the file, then stops even when told to force it.
#[test]
fn assumed_unchanged() {
    let ctx = ctx!("merge-assume");
    let b = repo(&ctx, &[], &[], &[W("f1", TEN_B)]);
    let mark = |f| match f {
        "f1" => Git(&["update-index", "--assume-unchanged", "f1"]),
        _ => Git(&["update-index", "--assume-unchanged", "f2"]),
    };
    for args in [
        &["checkout", "-f"][..],
        &["checkout", "-f", "side"],
        &["switch", "-f", "side"],
        &["switch", "--discard-changes", "side"],
        &["reset", "--hard"],
    ] {
        for steps in [
            &[mark("f1"), W("f1", "l\n")][..],
            &[mark("f1")],
            &[mark("f1"), Rm("f1")],
            &[mark("f2"), W("f2", "l\n")],
            &[
                W("f2", "s\n"),
                Git(&["add", "f2"]),
                mark("f2"),
                W("f2", "l\n"),
            ],
        ] {
            case(&ctx, &b, "assumed", &[steps, &[Run(args)]].concat());
        }
    }
}

/// A submodule at another commit than recorded, or with changes in it, is
/// listed as carried over.
#[test]
fn submodules() {
    let ctx = ctx!("merge-submodule");
    let commit_in = Git(&["-C", "s", "commit", "-q", "--allow-empty", "-m", "2"]);
    let b = repo(&ctx, &[], &[], &[W("new", "n\n")]);
    let add = [
        Git(&["init", "-q", "s"]),
        W("s/c", "c\n"),
        Git(&["-C", "s", "add", "c"]),
        Git(&["-C", "s", "commit", "-q", "-m", "1"]),
        Git(&["add", "s"]),
        Git(&["commit", "-q", "-m", "submodule"]),
    ];
    for (name, more) in [
        ("clean", &[][..]),
        ("moved", &[commit_in]),
        ("moved and staged", &[commit_in, Git(&["add", "s"])]),
        ("changed", &[A("s/c", "more\n")]),
        ("untracked", &[W("s/u", "u\n")]),
        ("missing", &[Rm("s")]),
        ("not checked out", &[Rm("s/.git")]),
        ("a file", &[Rm("s"), W("s", "s\n")]),
    ] {
        case(
            &ctx,
            &b,
            name,
            &[&add[..], more, &[Run(&["checkout", "main"])]].concat(),
        );
    }
}

/// Binary-like treatment of LFS files: their pointers are never merged as text.
#[test]
fn lfs_conflicts_keep_whole_files() {
    let ctx = ctx!("merge-lfs");
    let d = ctx.dir("lfs");
    ctx.git_init(&d, &[]);
    write(
        &d,
        ".gitattributes",
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    );
    let commit = |content: &str| {
        write(&d, "a.bin", content);
        ctx.pure_ok(&d, &["add", "-A"]);
        ctx.pure_ok(&d, &["commit", "-q", "-m", content]);
    };
    commit("base\n");
    ctx.pure_ok(&d, &["checkout", "-q", "-b", "side"]);
    commit("theirs\n");
    ctx.pure_ok(&d, &["checkout", "-q", "main"]);
    commit("ours\n");
    let o = ctx.pure(&d, &["merge", "side"]);
    assert_eq!(o.code, 1, "{}", o.err());
    assert!(
        o.out()
            .contains("Cannot merge binary files: a.bin (HEAD vs. side)")
    );
    assert_eq!(std::fs::read(d.join("a.bin")).unwrap(), b"ours\n");
    let stages = ctx.pure_ok(&d, &["ls-files", "-s"]);
    assert_eq!(stages.lines().filter(|l| l.ends_with("a.bin")).count(), 3);
    write(&d, "a.bin", "both\n");
    ctx.pure_ok(&d, &["add", "a.bin"]);
    ctx.pure_ok(&d, &["merge", "--continue"]);
    let blob = ctx.pure_ok(&d, &["cat-file", "-p", "HEAD:a.bin"]);
    assert!(blob.starts_with("version https://git-lfs"), "{blob}");
    let parents = ctx.git_ok(&d, &["log", "-1", "--format=%P"]);
    assert_eq!(parents.split_whitespace().count(), 2);
}

/// git starts this merge, and aborting it would then lose the change.
#[test]
fn stricter_than_git_about_conflicted_files() {
    let ctx = ctx!("merge-strict");
    let b = repo(&ctx, &[W("b", "0\0")], &[W("b", "1\0")], &[W("b", "2\0")]);
    write(&b, "b", "local\0");
    let before = (files(&b), ctx.state(&b));
    let o = ctx.pure(&b, &["merge", "side"]);
    assert_eq!(o.code, 2);
    assert!(o.err().contains("\tb\n"), "{}", o.err());
    assert_eq!(before, (files(&b), ctx.state(&b)));
    assert!(!b.join(".git/MERGE_HEAD").exists());
}

/// A small deterministic generator (xorshift), so that failures reproduce, and a
/// clock for dating commits.
struct Rng(u64, u64);

impl Rng {
    /// `PUREGIT_FUZZ_SEED` picks another sequence.
    fn new(seed: u64) -> Rng {
        let extra = std::env::var("PUREGIT_FUZZ_SEED")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        Rng((seed ^ extra.wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1, 0)
    }
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// How many random cases to run: `PUREGIT_FUZZ_CASES`, or `default`.
fn cases(default: usize) -> usize {
    std::env::var("PUREGIT_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// So many different lines that they hardly ever repeat.
const UNIQUE: usize = 1_000_000_000;

/// A line: one of `letters` different ones, two of them common unless there are
/// very many.
fn random_line(rng: &mut Rng, letters: usize) -> String {
    let n = match letters < UNIQUE && rng.chance(30) {
        true => rng.below(2),
        false => rng.below(letters),
    };
    format!("line{n}\n")
}

fn random_text(rng: &mut Rng, letters: usize, max: usize) -> Vec<String> {
    let n = rng.below(max + 1);
    (0..n).map(|_| random_line(rng, letters)).collect()
}

/// A version of `base` with a few runs of lines replaced, added or removed.
fn random_edit(rng: &mut Rng, base: &[String], letters: usize) -> Vec<String> {
    let mut out = base.to_vec();
    for _ in 0..rng.below(5) {
        let at = rng.below(out.len() + 1);
        let end = (at + rng.below(4)).min(out.len());
        let new = random_text(rng, letters, 3);
        out.splice(at..end, new);
    }
    out
}

#[test]
fn random_content_merges_match_merge_file() {
    let ctx = ctx!("merge-file");
    let d = ctx.dir("w");
    std::fs::write(d.join("e"), "").unwrap();
    // Which lines count as changed depends on the diff algorithm; `git merge`
    // uses this one, `git merge-file` only when told to (since git 2.44).
    let probe = ctx.git(
        &d,
        &[
            "merge-file",
            "-p",
            "--diff-algorithm=histogram",
            "e",
            "e",
            "e",
        ],
    );
    if !probe.ok() {
        eprintln!("skipping: git merge-file has no --diff-algorithm");
        return;
    }
    // How a change among repeated lines is described has changed between git
    // versions; where lines are not repeated, there is no choice.
    let repeats = verified_git(&ctx);
    let mut rng = Rng::new(0x5eed);
    for case in 0..cases(150) {
        let letters = if repeats {
            [3, 8, 60][case % 3]
        } else {
            100_000
        };
        let max = [6, 15, 40][rng.below(3)];
        let base = random_text(&mut rng, letters, max);
        let mut versions = vec![
            random_edit(&mut rng, &base, letters),
            base.clone(),
            random_edit(&mut rng, &base, letters),
        ]
        .into_iter()
        .map(|v| v.concat())
        .collect::<Vec<_>>();
        for v in &mut versions {
            if rng.chance(15) {
                v.pop();
            }
            if rng.chance(10) {
                *v = v.replace('\n', "\r\n");
            }
        }
        for (name, content) in ["ours", "base", "theirs"].iter().zip(&versions) {
            std::fs::write(d.join(name), content).unwrap();
        }
        for (flag, style, union) in [
            ("-p", ConflictStyle::Merge, false),
            ("--diff3", ConflictStyle::Diff3, false),
            ("--zdiff3", ConflictStyle::ZDiff3, false),
            ("--union", ConflictStyle::Merge, true),
        ] {
            let args = [
                "merge-file",
                "-p",
                "--diff-algorithm=histogram",
                flag,
                "ours",
                "base",
                "theirs",
            ];
            let git = ctx.git(&d, &args);
            let options = Merge3Options::new()
                .with_style(style)
                .with_labels(b"ours", b"base", b"theirs")
                .with_union(union);
            let [ours, base, theirs] = [0, 1, 2].map(|i| versions[i].as_bytes());
            let pure = merge3_with(base, ours, theirs, &options);
            assert_eq!(
                git.out(),
                String::from_utf8_lossy(&pure.merged),
                "case {case} {flag} (left: git)\nbase: {:?}\nours: {:?}\ntheirs: {:?}",
                versions[1],
                versions[0],
                versions[2],
            );
            assert_eq!(git.code != 0, pure.conflicted, "case {case} {flag}");
        }
    }
}

/// Changes a random selection of files: edits, deletions, additions, renames,
/// and files turned into directories.
fn random_changes(ctx: &Ctx, d: &Path, rng: &mut Rng, letters: usize, msg: &str) {
    let tracked = ctx.git_ok(d, &["ls-files"]);
    let tracked: Vec<&str> = tracked.lines().collect();
    const NAMES: [&str; 8] = ["a", "b", "c", "d", "a/x", "b/x", "n/y", "n/z"];
    for _ in 0..1 + rng.below(4) {
        let path = d.join(tracked[rng.below(tracked.len())]);
        if !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
        let edited = random_edit(rng, &lines, letters).concat();
        match rng.below(10) {
            0..5 => std::fs::write(&path, edited).unwrap(),
            5 => std::fs::remove_file(&path).unwrap(),
            choice => {
                let to = d.join(NAMES[rng.below(NAMES.len())]);
                let parent = to.parent().unwrap();
                if to.exists() || (parent.exists() && !parent.is_dir()) {
                    continue;
                }
                std::fs::create_dir_all(parent).unwrap();
                match choice {
                    6 | 7 => std::fs::rename(&path, &to).unwrap(),
                    8 => {
                        std::fs::remove_file(&path).unwrap();
                        let _ = std::fs::create_dir_all(parent);
                        std::fs::write(&to, edited).unwrap();
                    }
                    _ => std::fs::write(&to, random_text(rng, letters, 8).concat()).unwrap(),
                }
            }
        }
    }
    ctx.git_ok(d, &["add", "-A"]);
    later(ctx, d, rng, &["commit", "-q", "--allow-empty", "-m", msg]);
}

/// Runs a command that creates a commit, dated later than all before: the order
/// of merge bases depends on their dates.
fn later(ctx: &Ctx, d: &Path, rng: &mut Rng, args: &[&str]) -> bool {
    rng.1 += 60;
    let date = format!("{} +0000", 1_700_000_000 + rng.1);
    let env = [
        ("GIT_AUTHOR_DATE", &date[..]),
        ("GIT_COMMITTER_DATE", &date),
    ];
    ctx.run_full(Tool::Git, d, args, None, &env).ok()
}

/// Random histories, some with several merge bases, merged by both tools.
#[test]
fn random_merges_match() {
    let ctx = ctx!("merge-random");
    let mut rng = Rng::new(0xcafe);
    let letters = if verified_git(&ctx) { 500 } else { UNIQUE };
    for case_no in 0..cases(25) {
        let d = ctx.dir("random");
        ctx.git_init(&d, &[]);
        // Not implemented: it only ever adds conflicts to look at.
        ctx.git_ok(&d, &["config", "merge.directoryRenames", "false"]);
        if rng.chance(30) {
            ctx.git_ok(&d, &["config", "merge.conflictStyle", "diff3"]);
        }
        for name in ["one", "two", "three", "dir/four", "dir/five"] {
            let text: String = (0..12).map(|_| random_line(&mut rng, letters)).collect();
            write(&d, name, &format!("{name}\n{text}"));
        }
        ctx.git_ok(&d, &["add", "-A"]);
        ctx.git_ok(&d, &["commit", "-q", "-m", "base"]);
        ctx.git_ok(&d, &["branch", "side"]);
        random_changes(&ctx, &d, &mut rng, letters, "ours");
        ctx.git_ok(&d, &["checkout", "-q", "side"]);
        random_changes(&ctx, &d, &mut rng, letters, "theirs");
        let criss_cross = rng.chance(40);
        if criss_cross {
            // Each side merges the other's first commit in its own way.
            ctx.git_ok(&d, &["tag", "their-first"]);
            let merge = |rng: &mut Rng, favour: &str, what: &str| {
                let args = ["merge", "-q", "--no-ff", "-m", "cross", "-X", favour, what];
                if !later(&ctx, &d, rng, &args) {
                    ctx.git_ok(&d, &["add", "-A"]);
                    assert!(later(&ctx, &d, rng, &["commit", "-qm", "cross"]));
                }
            };
            merge(&mut rng, "ours", "main");
            random_changes(&ctx, &d, &mut rng, letters, "theirs again");
            ctx.git_ok(&d, &["checkout", "-q", "main"]);
            merge(&mut rng, "ours", "their-first");
            random_changes(&ctx, &d, &mut rng, letters, "ours again");
        } else {
            ctx.git_ok(&d, &["checkout", "-q", "main"]);
        }
        let name = format!("random {case_no}, criss-cross {criss_cross}");
        // Without the diffstat: git's is not always the shortest possible, as
        // puregit's is, when lines are repeated.
        if case(&ctx, &d, &name, &[Run(&["merge", "-n", "side"])]) != 0 {
            // (git itself cannot always abort with files and directories in
            // each other's place.)
            let p = ctx.root().join("case-pure");
            ctx.pure_ok(&p, &["merge", "--abort"]);
            // The renames above can leave empty directories behind.
            let content = |d: &Path| {
                let mut all = files(d);
                all.retain(|_, what| what != "dir");
                all
            };
            assert_eq!(content(&p), content(&d), "{name}: aborted");
            assert_eq!(ctx.state(&p), ctx.state(&d), "{name}: aborted");
        }
    }
}

#[test]
fn strategy_selection_signoff_and_squashing() {
    let ctx = ctx!("merge-strategies");
    let b = repo(
        &ctx,
        &[],
        &[W("f1", TEN_A), W("only-main", "our work\n")],
        &[W("f1", TEN_B), W("only-side", "their work\n")],
    );
    for (name, steps) in [
        ("favor ours", &[Run(&["merge", "-Xours", "side"])][..]),
        (
            "favor theirs",
            &[Run(&["merge", "-X", "theirs", "--signoff", "side"])],
        ),
        ("keep our tree", &[Run(&["merge", "-s", "ours", "side"])]),
        (
            "ours stop",
            &[
                Run(&["merge", "-s", "ours", "--no-commit", "side"]),
                Run(&["merge", "--abort"]),
            ],
        ),
        ("squash conflict", &[Run(&["merge", "--squash", "side"])]),
        (
            "squash favor",
            &[
                Run(&["merge", "--squash", "-Xtheirs", "side"]),
                Run(&["commit", "-q", "-m", "result"]),
            ],
        ),
        (
            "squash ff",
            &[
                Git(&["reset", "--hard", "-q", "HEAD^"]),
                Run(&["merge", "--squash", "side"]),
            ],
        ),
        (
            "squash quiet",
            &[
                Git(&["reset", "--hard", "-q", "HEAD^"]),
                Run(&["merge", "-q", "--squash", "side"]),
            ],
        ),
        ("squash nothing", &[Run(&["merge", "--squash", "HEAD^"])]),
        (
            "squash no-ff",
            &[Run(&["merge", "--squash", "--no-ff", "side"])],
        ),
        (
            "squash commit",
            &[Run(&["merge", "--squash", "--commit", "side"])],
        ),
    ] {
        case(&ctx, &b, name, steps);
    }
}

#[test]
fn strategy_preserves_nonconflicting_hunks_and_binary_files() {
    let ctx = ctx!("merge-hunks");
    let b = repo(
        &ctx,
        &[W("bin", "base\0x\n")],
        &[
            W("bin", "ours\0x\n"),
            W("f1", "ours\n11\n12\n13\n14\n15\n16\n17\nours\n19\n"),
        ],
        &[
            W("bin", "theirs\0x\n"),
            W("f1", "10\n11\n12\ntheirs\n14\n15\n16\n17\ntheirs\n19\n"),
        ],
    );
    case(&ctx, &b, "hunks ours", &[Run(&["merge", "-Xours", "side"])]);
    case(
        &ctx,
        &b,
        "hunks theirs",
        &[Run(&["merge", "-Xtheirs", "side"])],
    );
}

#[test]
fn octopus() {
    let ctx = ctx!("merge-many");
    let d = repo(
        &ctx,
        &[],
        &[W("ours", "a\n"), W("f1", TEN_A)],
        &[W("their", "t\n")],
    );
    for (branch, path, contents) in [
        ("third", "extra", "3\n"),
        ("fourth", "more", "4\n"),
        ("trouble", "f1", TEN_B),
    ] {
        ctx.git_ok(&d, &["switch", "-qc", branch, "start^"]);
        write(&d, path, contents);
        ctx.git_ok(&d, &["add", path]);
        ctx.git_ok(&d, &["commit", "-qm", branch]);
    }
    ctx.git_ok(&d, &["switch", "-q", "main"]);
    for args in [
        &["merge", "side", "third"][..],
        &["merge", "--no-commit", "side", "third"],
        &["merge", "--squash", "side", "third"],
        &["merge", "-q", "side", "third", "fourth"],
        &["merge", "-s", "ours", "side", "third"],
        &["merge", "-s", "octopus", "side", "third"],
        &["merge", "side", "third", "side", "start~1"],
        &["merge", "side", "side", "start~1"],
    ] {
        assert_eq!(case(&ctx, &d, "several tips", &[Run(args)]), 0);
    }
    for args in [
        &["merge", "side", "third"][..],
        &["merge", "--no-ff", "side", "third"],
    ] {
        assert_eq!(
            case(
                &ctx,
                &d,
                "drop redundant first parent",
                &[Git(&["reset", "--hard", "start^"]), Run(args)]
            ),
            0
        );
    }
    assert_eq!(
        case(
            &ctx,
            &d,
            "early conflict",
            &[Run(&["merge", "trouble", "side"])]
        ),
        2
    );
    assert_eq!(
        case(
            &ctx,
            &d,
            "resume",
            &[
                Run(&["merge", "--no-commit", "side", "third"]),
                Run(&["merge", "--continue"])
            ]
        ),
        0
    );
}

#[test]
fn file_plumbing() {
    let ctx = ctx!("merge-file");
    let d = repo(&ctx, &[], &[W("f1", TEN_A)], &[W("f1", TEN_B)]);
    for (p, text) in [
        ("current", "1\nO\n3\n4\n5\n6\n7\nA\n9\n"),
        ("original", "1\n2\n3\n4\n5\n6\n7\n8\n9\n"),
        ("other", "1\nT\n3\n4\n5\n6\n7\nB\n9\n"),
        ("binary", "\0binary"),
    ] {
        write(&d, p, text);
    }
    let before = ctx.state(&d);
    for flags in [
        &[][..],
        &["--diff3", "-L", "one", "-L", "two", "-L", "three"],
        &["--ours"],
        &["--theirs"],
        &["--union"],
        &["--marker-size=5", "-L", "custom"],
        &["--zdiff3"],
    ] {
        let args = [
            &["merge-file", "-p"][..],
            flags,
            &["current", "original", "other"],
        ]
        .concat();
        if ctx.git(&d, &args).code != 129 {
            let (out, _) = ctx.same_err(&d, &d, &args);
            if flags.is_empty() {
                assert_eq!(out.code, 2);
            }
        }
    }
    for p in ["binary", "missing"] {
        ctx.same_err(&d, &d, &["merge-file", "-p", "current", "original", p]);
    }
    for flags in [&["-p"][..], &[]] {
        let args = [
            &["merge-file", "--object-id"][..],
            flags,
            &["main:f1", "main^:f1", "side:f1"],
        ]
        .concat();
        if ctx.git(&d, &args).code != 129 {
            ctx.same_err(&d, &d, &args);
        }
    }
    assert_eq!(before, ctx.state(&d));
    let original = std::fs::read(d.join("current")).unwrap();
    write(&d, "current.lock", "occupied");
    assert!(
        !ctx.pure(&d, &["merge-file", "current", "original", "other"])
            .ok()
    );
    assert_eq!(std::fs::read(d.join("current")).unwrap(), original);
    assert_eq!(std::fs::read(d.join("current.lock")).unwrap(), b"occupied");
    std::fs::remove_file(d.join("current.lock")).unwrap();
    assert_eq!(
        case(
            &ctx,
            &d,
            "in place",
            &[Run(&["merge-file", "current", "original", "other"])]
        ),
        2
    );
}

#[test]
fn tree_plumbing() {
    let ctx = ctx!("merge-tree");
    let d = repo(
        &ctx,
        &[W("gone", "base\n")],
        &[W("f1", TEN_A), W("new", "ours\n"), W("mine", "o\n")],
        &[
            W("f1", TEN_B),
            W("new", "theirs\n"),
            W("their", "t\n"),
            Rm("gone"),
            W("keep", "now\n"),
        ],
    );
    write(&d, "f1", "do not touch\n");
    let before = (ctx.state(&d), files(&d), git_dir_state(&d));
    ctx.same(&d, &d, &["merge-tree", "main^", "main", "side"]);
    if ctx
        .git(&d, &["merge-tree", "--write-tree", "main", "side"])
        .code
        == 129
    {
        return;
    }
    for args in [
        &["merge-tree", "main", "side"][..],
        &["merge-tree", "--write-tree", "--name-only", "main", "side"],
        &["merge-tree", "--no-messages", "main", "side"],
        &["merge-tree", "-z", "main", "side"],
        &["merge-tree", "--messages", "main^", "side"],
        &["merge-tree", "--quiet", "main", "side"],
        &["merge-tree", "--merge-base=main^", "main", "side"],
        &["merge-tree", "-Xtheirs", "main", "side"],
        &["merge-tree", "main^", "side"],
        &["merge-tree", "side", "main"],
    ] {
        if ctx.git(&d, args).code != 129 {
            ctx.same_err(&d, &d, args);
        }
    }
    let args = ["merge-tree", "--stdin"];
    let (git, pure) = ctx.both_stdin(&d, &d, &args, b"main^ side\nmain side\n");
    if git.code != 129 {
        support::assert_same(&args, &git, &pure);
    }
    assert_eq!(before, (ctx.state(&d), files(&d), git_dir_state(&d)));
}

fn replay_fixture(ctx: &Ctx) -> PathBuf {
    let d = repo(ctx, &[], &[W("f1", TEN_A)], &[W("side", "on side\n")]);
    ctx.git_ok(&d, &["switch", "-q", "side"]);
    ctx.git_ok(&d, &["tag", "first"]);
    write(&d, "f1", TEN_B);
    ctx.git_ok(
        &d,
        &[
            "commit",
            "-qam",
            "second",
            "--author=Second Person <second@foo.test>",
            "--date=1680000000 +0900",
        ],
    );
    ctx.git_ok(&d, &["tag", "second"]);
    write(&d, "third", "more\n");
    ctx.git_ok(&d, &["add", "third"]);
    ctx.git_ok(&d, &["commit", "-qm", "third"]);
    ctx.git_ok(&d, &["switch", "-q", "main"]);
    d
}

#[test]
fn replay_clean() {
    let ctx = ctx!("replay-clean");
    let d = replay_fixture(&ctx);
    for steps in [
        &[Run(&["cherry-pick", "first"])][..],
        &[Run(&["cherry-pick", "-s", "-x", "first", "side"])],
        &[Run(&["cherry-pick", "-n", "first", "side"])],
        &[Run(&["cherry-pick", "-Xtheirs", "first^..side"])],
        &[Run(&[
            "cherry-pick",
            "-Xours",
            "--keep-redundant-commits",
            "second",
        ])],
        &[
            Run(&["cherry-pick", "first"]),
            Run(&["revert", "--no-edit", "HEAD"]),
        ],
        &[Run(&["revert", "-n", "start"])],
        &[
            Run(&["revert", "--no-edit", "start"]),
            Run(&["revert", "--no-edit", "HEAD"]),
        ],
        &[
            Git(&["reset", "--hard", "start^"]),
            Run(&["cherry-pick", "--ff", "first"]),
        ],
        &[
            Git(&["reset", "--hard", "start^"]),
            Run(&["cherry-pick", "first^..side"]),
            Run(&["revert", "--no-edit", "first^..side"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "clean replay", steps), 0);
    }
}

#[test]
fn replay_conflicts() {
    let ctx = ctx!("replay-conflict");
    let d = replay_fixture(&ctx);
    for (cmd, revision) in [("cherry-pick", "second"), ("revert", "second")] {
        let begin = if cmd == "cherry-pick" {
            Run(&["cherry-pick", "second"])
        } else {
            Run(&["revert", "--no-edit", "second"])
        };
        let abort = if cmd == "cherry-pick" {
            Run(&["cherry-pick", "--abort"])
        } else {
            Run(&["revert", "--abort"])
        };
        let finish = if cmd == "cherry-pick" {
            Run(&["cherry-pick", "--continue"])
        } else {
            Run(&["revert", "--continue"])
        };
        assert_eq!(
            case(&ctx, &d, revision, &[W("keep", "local\n"), begin, abort]),
            0
        );
        assert_eq!(
            case(
                &ctx,
                &d,
                cmd,
                &[
                    Git(&["config", "merge.conflictStyle", "diff3"]),
                    begin,
                    W("f1", "resolved\n"),
                    Run(&["add", "f1"]),
                    finish
                ]
            ),
            0
        );
    }
    let begin = Run(&["cherry-pick", "-s", "-x", "first", "second", "side"]);
    for steps in [
        &[begin, Run(&["cherry-pick", "--skip"])][..],
        &[begin, Run(&["cherry-pick", "--abort"])],
        &[begin, Run(&["cherry-pick", "--quit"])],
        &[
            begin,
            W("f1", "done\n"),
            Run(&["add", "f1"]),
            Run(&["cherry-pick", "--continue"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "sequence", steps), 0);
    }
}

#[test]
fn replay_refusals() {
    let ctx = ctx!("replay-refuse");
    let d = replay_fixture(&ctx);
    for steps in [
        &[Run(&["cherry-pick", "--abort"])][..],
        &[Run(&["revert", "--continue"])],
        &[Run(&["cherry-pick", "unknown-name"])],
        &[Run(&["cherry-pick", "-m", "2", "first"])],
        &[W("f1", "local\n"), Run(&["cherry-pick", "second"])],
        &[
            W("keep", "local\n"),
            Git(&["add", "keep"]),
            Run(&["cherry-pick", "first"]),
        ],
        &[W("side", "my copy\n"), Run(&["cherry-pick", "first"])],
    ] {
        assert_ne!(case(&ctx, &d, "refused replay", steps), 0);
    }
}

#[test]
fn replay_cross_tool_and_staged_abort() {
    let ctx = ctx!("replay-cross");
    let base = replay_fixture(&ctx);
    let [a, b] = ["a", "b"].map(|name| {
        let d = ctx.dir(name);
        copy_dir(&base, &d);
        ctx.git_ok(&d, &["reset", "--hard", "HEAD"]);
        d
    });
    let args = ["cherry-pick", "-x", "-s", "first", "second", "side"];
    let (ga, gb) = ctx.same(&a, &b, &args);
    assert_eq!((ga.code, gb.code), (1, 1));
    for dir in [&a, &b] {
        write(dir, "f1", "resolved\n");
        ctx.git_ok(dir, &["add", "f1"]);
    }
    let args = ["cherry-pick", "--continue"];
    let env = [("GIT_EDITOR", ":")];
    let git = ctx.run_full(Tool::Git, &b, &args, None, &env);
    let pure = ctx.run_full(Tool::Pure, &a, &args, None, &env);
    support::assert_same(&args, &git, &pure);
    assert!(pure.ok(), "{}", pure.err());
    assert_eq!(ctx.state(&a), ctx.state(&b));
    assert_eq!(git_dir_state(&a), git_dir_state(&b));
    for d in [&a, &b] {
        assert!(!d.join(".git/sequencer").exists());
        ctx.git_ok(d, &["fsck", "--strict"]);
    }
    write(&base, "keep", "precious\n");
    ctx.git_ok(&base, &["add", "keep"]);
    let before = ctx.state(&base);
    assert_eq!(
        ctx.pure(&base, &["cherry-pick", "-n", "first", "second", "side"])
            .code,
        1
    );
    assert!(ctx.pure(&base, &["gc", "--prune=now"]).ok());
    assert!(ctx.pure(&base, &["cherry-pick", "--abort"]).ok());
    assert_eq!(ctx.state(&base), before);
    assert_eq!(std::fs::read(base.join("keep")).unwrap(), b"precious\n");
    assert!(!ctx.pure(&base, &args).ok());
}

#[test]
fn stash_roundtrip() {
    let ctx = ctx!("stash-roundtrip");
    let d = repo(&ctx, &[], &[W("f1", TEN_A)], &[W("f1", TEN_B)]);
    let dirty = [
        W("f1", "staged\n"),
        W("added", "new\n"),
        Git(&["add", "f1", "added"]),
        A("f1", "extra\n"),
        W("f2", "other\n"),
        W("loose/sub", "untracked\n"),
    ];
    for steps in [
        &[
            Run(&["stash", "push", "-u", "-m", "all"]),
            Run(&["stash", "list"]),
            Run(&["stash", "show"]),
            Run(&["stash", "show", "--name-only"]),
            Run(&["stash", "show", "-p"]),
            Run(&["stash", "pop", "--index"]),
        ][..],
        &[
            Run(&["stash"]),
            Run(&["stash", "apply"]),
            Run(&["stash", "drop"]),
        ],
        &[
            Run(&["stash", "push", "-q", "--keep-index"]),
            Run(&["stash", "show", "--stat"]),
        ],
        &[
            Run(&["stash", "push", "-u"]),
            Run(&["stash", "show", "--include-untracked"]),
            Run(&["stash", "pop"]),
        ],
        &[Run(&["stash", "create", "test"])],
        &[
            Run(&["stash", "push", "-m", "one"]),
            W("f2", "second\n"),
            Run(&["stash", "push", "-m", "two"]),
            Run(&["stash", "list"]),
            Run(&["stash", "drop", "1"]),
            Run(&["stash", "list"]),
            Run(&["stash", "clear"]),
        ],
    ] {
        assert_eq!(
            case(&ctx, &d, "stashing", &[dirty.as_slice(), steps].concat()),
            0
        );
    }
    for args in [
        &["stash", "list"][..],
        &["stash"],
        &["stash", "pop"],
        &["stash", "apply"],
        &["stash", "show"],
        &["stash", "drop"],
    ] {
        case(&ctx, &d, "empty stack", &[Run(args)]);
    }
}

#[test]
fn stash_conflicts() {
    let ctx = ctx!("stash-conflict");
    let d = repo(&ctx, &[], &[W("f1", TEN_A)], &[W("f1", TEN_B)]);
    assert_eq!(
        case(
            &ctx,
            &d,
            "stash conflict",
            &[
                W("f1", "saved\n"),
                Run(&["stash", "push"]),
                Git(&["switch", "-q", "side"]),
                Run(&["stash", "pop"]),
            ]
        ),
        1
    );
}

#[test]
fn stash_protects_untracked() {
    let ctx = ctx!("stash-protection");
    let d = repo(&ctx, &[], &[W("f1", TEN_A)], &[W("f1", TEN_B)]);
    write(&d, "loose", "saved\n");
    write(&d, "f1", "edited\n");
    let out = ctx.pure(&d, &["stash", "push", "-u"]);
    assert!(out.ok(), "{}", out.err());
    let id = ctx.git_ok(&d, &["rev-parse", "refs/stash"]);
    write(&d, "loose", "new work\n");
    let before = ctx.state(&d);
    assert!(!ctx.pure(&d, &["stash", "pop"]).ok());
    assert_eq!(ctx.state(&d), before);
    assert_eq!(std::fs::read(d.join("loose")).unwrap(), b"new work\n");
    assert_eq!(ctx.git_ok(&d, &["rev-parse", "refs/stash"]), id);
    std::fs::remove_file(d.join("loose")).unwrap();
    ctx.git_ok(&d, &["stash", "pop"]);
    assert_eq!(std::fs::read(d.join("loose")).unwrap(), b"saved\n");
    assert_eq!(std::fs::read(d.join("f1")).unwrap(), b"edited\n");
    ctx.git_ok(&d, &["stash", "push", "-u"]);
    assert!(ctx.pure(&d, &["stash", "pop", "--index"]).ok());
    assert_eq!(std::fs::read(d.join("loose")).unwrap(), b"saved\n");
    ctx.git_ok(&d, &["fsck", "--strict"]);
}

#[test]
fn merge_autostash() {
    let ctx = ctx!("merge-autostash");
    let d = repo(&ctx, &[], &[W("f1", TEN_A)], &[W("f1", TEN_B)]);
    let begin = Run(&["merge", "--autostash", "side"]);
    for steps in [
        &[W("keep", "mine\n"), begin, Run(&["merge", "--abort"])][..],
        &[
            Git(&["reset", "--hard", "start^"]),
            W("keep", "mine\n"),
            Run(&["merge", "--squash", "--autostash", "side"]),
        ],
        &[
            W("keep", "mine\n"),
            Run(&["merge", "--squash", "--autostash", "-Xtheirs", "side"]),
            Run(&["commit", "-m", "combined"]),
        ],
        &[
            Git(&["config", "merge.autoStash", "true"]),
            W("keep", "mine\n"),
            Run(&["merge", "--no-autostash", "-Xours", "side"]),
        ],
        &[
            W("keep", "mine\n"),
            begin,
            Run(&["merge", "--quit"]),
            Run(&["stash", "list"]),
        ],
        &[
            W("keep", "mine\n"),
            begin,
            W("f1", "resolved\n"),
            Run(&["add", "f1"]),
            Run(&["merge", "--continue"]),
        ],
        &[
            Git(&["reset", "--hard", "start^"]),
            W("keep", "mine\n"),
            begin,
        ],
        &[
            Git(&["reset", "--hard", "start^"]),
            W("f1", "mine\n"),
            begin,
            Run(&["stash", "list"]),
        ],
        &[
            W("keep", "mine\n"),
            Git(&["add", "keep"]),
            Run(&["merge", "--autostash", "-Xours", "side"]),
        ],
        &[
            Git(&["config", "merge.autoStash", "true"]),
            W("keep", "mine\n"),
            Run(&["merge", "--no-commit", "-Xours", "side"]),
            Run(&["commit"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "merge autostash", steps), 0);
    }
}

#[test]
fn gc_keeps_pending_autostash() {
    let ctx = ctx!("gc-autostash");
    let d = repo(&ctx, &[], &[W("f1", TEN_A)], &[W("f1", TEN_B)]);
    write(&d, "keep", "local work\n");
    assert_eq!(ctx.pure(&d, &["merge", "--autostash", "side"]).code, 1);
    assert_eq!(std::fs::read(d.join("keep")).unwrap(), b"k\n");
    for args in [["gc", "--prune=now"], ["merge", "--abort"]] {
        let out = ctx.pure(&d, &args);
        assert!(out.ok(), "{}", out.err());
    }
    assert_eq!(std::fs::read(d.join("keep")).unwrap(), b"local work\n");
    assert!(!d.join(".git/MERGE_AUTOSTASH").exists());
    ctx.git_ok(&d, &["fsck", "--strict"]);
}

#[test]
fn rebase_branches() {
    let ctx = ctx!("rebase");
    let d = replay_fixture(&ctx);
    for steps in [
        &[Run(&["rebase", "first"]), Run(&["rebase", "first"])][..],
        &[Run(&["rebase", "--onto", "first", "start^"])],
        &[Run(&["rebase", "--quiet", "first"])],
        &[Run(&["rebase", "--signoff", "first"])],
        &[Run(&["rebase", "-Xtheirs", "side"])],
        &[Run(&["rebase", "-Xours", "side"])],
        &[Run(&["rebase", "start^"])],
        &[Run(&["rebase", "-f", "start^"])],
        &[
            Git(&["checkout", "-q", "--detach"]),
            Run(&["rebase", "first"]),
        ],
        &[
            Git(&["reset", "--hard", "start^"]),
            Run(&["rebase", "side"]),
        ],
        &[
            W("keep", "local\n"),
            Run(&["rebase", "--autostash", "first"]),
        ],
        &[
            W("keep", "local\n"),
            Git(&["add", "keep"]),
            Git(&["config", "rebase.autoStash", "true"]),
            Run(&["rebase", "first"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "rebase", steps), 0);
    }
}

#[test]
fn rebase_conflicts() {
    let ctx = ctx!("rebase-conflict");
    let d = replay_fixture(&ctx);
    let begin = Run(&["rebase", "main", "side"]);
    for steps in [
        &[begin, Run(&["rebase", "--abort"])][..],
        &[begin, Run(&["rebase", "--skip"])],
        &[begin, Run(&["rebase", "--quit"])],
        &[
            begin,
            Run(&["rebase", "--continue"]),
            W("f1", "resolved\n"),
            Run(&["add", "f1"]),
            Run(&["rebase", "--continue"]),
        ],
        &[
            W("keep", "local\n"),
            Run(&["rebase", "--autostash", "side"]),
            Run(&["rebase", "--abort"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "rebase conflict", steps), 0);
    }
}

#[test]
fn rebase_refusals() {
    let ctx = ctx!("rebase-refuse");
    let d = replay_fixture(&ctx);
    for steps in [
        &[Run(&["rebase", "--abort"])][..],
        &[Run(&["rebase", "--continue"])],
        &[Run(&["rebase", "unknown"])],
        &[Run(&["rebase", "--onto", "unknown", "side"])],
        &[Run(&["rebase"])],
        &[W("keep", "local\n"), Run(&["rebase", "first"])],
        &[
            W("keep", "local\n"),
            Git(&["add", "keep"]),
            Run(&["rebase", "first"]),
        ],
        &[
            W("keep", "local\n"),
            Git(&["add", "keep"]),
            A("keep", "extra\n"),
            Run(&["rebase", "first"]),
        ],
        &[Run(&["rebase", "side"]), Run(&["rebase", "first"])],
    ] {
        assert_ne!(case(&ctx, &d, "rebase refusal", steps), 0);
    }
}

#[test]
fn rebase_status_and_cross_tool() {
    let ctx = ctx!("rebase-handoff");
    let base = replay_fixture(&ctx);
    let args = ["rebase", "main", "side"];
    for advice in ["1", "0"] {
        case_with(
            &ctx,
            &base,
            "status in rebase",
            &[
                Run(&["rebase", "main", "side"]),
                Run(&["status"]),
                Run(&["status", "-sb"]),
                W("f1", "resolved\n"),
                Run(&["add", "f1"]),
                Run(&["status"]),
            ],
            advice,
        );
    }
    let [a, b] = ["a", "b"].map(|name| {
        let d = ctx.dir(name);
        copy_dir(&base, &d);
        ctx.git_ok(&d, &["reset", "--hard"]);
        d
    });
    let (git, pure) = ctx.same(&a, &b, &args);
    assert_eq!((git.code, pure.code), (1, 1));
    for d in [&a, &b] {
        write(d, "f1", "fixed\n");
        ctx.git_ok(d, &["add", "f1"]);
    }
    let args = ["rebase", "--continue"];
    let env = [("GIT_EDITOR", ":")];
    let git = ctx.run_full(Tool::Git, &b, &args, None, &env);
    let pure = ctx.run_full(Tool::Pure, &a, &args, None, &env);
    support::assert_same(&args, &git, &pure);
    assert!(pure.ok(), "{}", pure.err());
    assert_eq!(ctx.state(&a), ctx.state(&b));
    assert_eq!(git_dir_state(&a), git_dir_state(&b));
    for d in [&a, &b] {
        assert!(!d.join(".git/rebase-merge").exists());
        ctx.git_ok(d, &["fsck", "--strict"]);
    }
}

#[test]
fn rebase_keeps_recovery_state_and_checks_branch_tip() {
    let ctx = ctx!("rebase-guard");
    let d = replay_fixture(&ctx);
    write(&d, "keep", "local work\n");
    assert_eq!(ctx.pure(&d, &["rebase", "--autostash", "side"]).code, 1);
    assert!(ctx.pure(&d, &["gc", "--prune=now"]).ok());
    assert!(ctx.pure(&d, &["rebase", "--abort"]).ok());
    assert_eq!(std::fs::read(d.join("keep")).unwrap(), b"local work\n");
    assert_eq!(ctx.pure(&d, &["rebase", "--autostash", "side"]).code, 1);
    ctx.git_ok(&d, &["update-ref", "refs/heads/main", "first"]);
    assert!(!ctx.pure(&d, &["rebase", "--skip"]).ok());
    assert_eq!(
        ctx.git_ok(&d, &["rev-parse", "main"]),
        ctx.git_ok(&d, &["rev-parse", "first"])
    );
    assert!(d.join(".git/rebase-merge/autostash").exists());
    ctx.git_ok(&d, &["update-ref", "refs/heads/main", "start"]);
    assert!(ctx.pure(&d, &["rebase", "--abort"]).ok());
    assert_eq!(std::fs::read(d.join("keep")).unwrap(), b"local work\n");
}

fn interactive_fixture(ctx: &Ctx) -> PathBuf {
    let d = repo(ctx, &[], &[W("ours", "first\n")], &[W("side", "side\n")]);
    for (file, message) in [("another", "second"), ("ours", "fixup! ours")] {
        write(&d, file, "update\n");
        ctx.git_ok(&d, &["add", file]);
        ctx.git_ok(&d, &["commit", "-qm", message]);
    }
    d
}

#[test]
fn rebase_autosquash() {
    let ctx = ctx!("rebase-autosquash");
    let d = interactive_fixture(&ctx);
    for steps in [
        &[Run(&["rebase", "-i", "side"])][..],
        &[Run(&["rebase", "-i", "--autosquash", "side"])],
        &[Run(&["rebase", "--autosquash", "side"])],
        &[Run(&["rebase", "-i", "--autosquash", "start^"])],
        &[Run(&["rebase", "-i", "start^"])],
        &[
            Git(&["config", "rebase.autoSquash", "true"]),
            Run(&["rebase", "-i", "side"]),
        ],
        &[
            Git(&["commit", "--amend", "-qm", "squash! ours"]),
            Run(&["rebase", "-i", "--autosquash", "side"]),
        ],
        &[
            Git(&[
                "commit",
                "--amend",
                "-qm",
                "amend! ours",
                "-m",
                "replacement",
            ]),
            Run(&["rebase", "-i", "--autosquash", "side"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "autosquash", steps), 0);
    }
}

#[test]
#[cfg(unix)]
fn rebase_interactive() {
    let ctx = ctx!("rebase-interactive");
    let d = interactive_fixture(&ctx);
    for editor in [
        "sed -i.bak '1s/pick/reword/'",
        "sed -i.bak '2s/pick/squash/'",
        "sed -i.bak '2s/pick/fixup/'",
        "sed -i.bak '2s/pick/fixup -C/'",
        "sed -i.bak '2s/pick/fixup/;3s/pick/fixup/'",
        "sed -i.bak '2s/pick/squash/;3s/pick/fixup/'",
        "sed -i.bak '2s/pick/drop/'",
        "sed -i.bak '2d'",
        "sed -i.bak '1h;1d;2G'",
    ] {
        ctx.git_ok(&d, &["config", "sequence.editor", editor]);
        assert_eq!(
            case(&ctx, &d, editor, &[Run(&["rebase", "-i", "side"]),]),
            0
        );
    }
}

#[test]
#[cfg(unix)]
fn rebase_interactive_stops() {
    let ctx = ctx!("rebase-stops");
    let d = interactive_fixture(&ctx);
    for steps in [
        &[
            Git(&["config", "sequence.editor", "sed -i.bak '1s/pick/edit/'"]),
            Run(&["rebase", "-i", "side"]),
            Run(&["status"]),
            Run(&["rebase", "--continue"]),
        ][..],
        &[
            Git(&["config", "sequence.editor", "sed -i.bak '2s/pick/edit/'"]),
            Run(&["rebase", "-i", "side"]),
            Run(&["status"]),
            Run(&["rebase", "--abort"]),
        ],
        &[
            Git(&["config", "sequence.editor", "sed -i.bak '1s/pick/edit/'"]),
            Run(&["rebase", "-i", "start^"]),
            Run(&["rebase", "--continue"]),
        ],
        &[
            Git(&["config", "sequence.editor", "sed -i.bak '1s/^/break\\n/'"]),
            Run(&["rebase", "-i", "side"]),
            Run(&["status"]),
            Run(&["rebase", "--continue"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "stops", steps), 0);
    }
    assert_ne!(
        case(
            &ctx,
            &d,
            "cancel",
            &[
                Git(&["config", "sequence.editor", "sed -i.bak '1,$d'"]),
                W("keep", "mine\n"),
                Run(&["rebase", "-i", "--autostash", "side"]),
            ]
        ),
        0
    );
}

#[test]
fn rebase_fixup_conflicts() {
    let ctx = ctx!("rebase-fixup-conflict");
    let d = repo(&ctx, &[], &[W("ours", "first\n")], &[W("side", "side\n")]);
    write(&d, "ours", "first\nmiddle\n");
    ctx.git_ok(&d, &["commit", "-qam", "middle"]);
    write(&d, "ours", "first\nmiddle\nend\n");
    ctx.git_ok(
        &d,
        &[
            "commit",
            "-qam",
            "fixup! ours",
            "--author=Someone Else <else@example.org>",
        ],
    );
    let begin = Run(&["rebase", "-i", "--autosquash", "side"]);
    for steps in [
        &[begin, Run(&["rebase", "--skip"])][..],
        &[begin, Run(&["rebase", "--abort"])],
        &[
            begin,
            W("ours", "new\n"),
            Run(&["add", "ours"]),
            Run(&["rebase", "--continue"]),
            Run(&["rebase", "--skip"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "fixup conflict", steps), 0);
    }
}

#[test]
#[cfg(unix)]
fn rebase_editor_recovery() {
    let ctx = ctx!("rebase-recovery");
    let d = interactive_fixture(&ctx);
    write(&d, "keep", "precious\n");
    let before = ctx.state(&d);
    let env = [("GIT_SEQUENCE_EDITOR", "sed -i.bak '2s/pick/unknown/'")];
    let args = ["rebase", "-i", "--autostash", "side"];
    assert!(!ctx.run_full(Tool::Pure, &d, &args, None, &env).ok());
    assert_eq!(ctx.state(&d), before);
    assert!(!d.join(".git/rebase-merge").exists());
    assert_eq!(std::fs::read(d.join("keep")).unwrap(), b"precious\n");
    let env = [
        ("GIT_SEQUENCE_EDITOR", "sed -i.bak '1s/pick/reword/'"),
        ("GIT_EDITOR", "false"),
    ];
    assert!(!ctx.run_full(Tool::Pure, &d, &args, None, &env).ok());
    assert!(d.join(".git/rebase-merge/autostash").exists());
    assert!(
        ctx.run_full(
            Tool::Pure,
            &d,
            &["rebase", "--continue"],
            None,
            &[("GIT_EDITOR", ":")]
        )
        .ok()
    );
    assert_eq!(std::fs::read(d.join("keep")).unwrap(), b"precious\n");
    assert_eq!(
        ctx.git_ok(&d, &["rev-list", "--count", "side..main"])
            .trim(),
        "3"
    );
}

#[test]
fn rebase_equivalent_changes() {
    let ctx = ctx!("rebase-skip-equivalent");
    let d = ctx.copy("divergent");
    for step in [
        Git(&["checkout", "-qb", "upstream"]),
        W("landed", "foo bar\n"),
        Git(&["add", "landed"]),
        Git(&["commit", "-m", "already applied"]),
        W("landed", "later\n"),
        Git(&["commit", "-am", "upstream follow-up"]),
        Git(&["checkout", "-q", "main"]),
        W("landed", "foobar\n"),
        Git(&["add", "landed"]),
        Git(&["commit", "-m", "same change"]),
        Git(&["commit", "--allow-empty", "-m", "empty"]),
        W("extra", "unrelated\n"),
        Git(&["add", "extra"]),
        Git(&["commit", "-m", "different"]),
    ] {
        apply(&ctx, &d, step);
    }
    for steps in [
        &[Run(&["rebase", "upstream"])][..],
        &[Run(&["rebase", "--quiet", "upstream"])],
        &[Run(&[
            "rebase",
            "--no-reapply-cherry-picks",
            "--no-keep-empty",
            "upstream",
        ])],
        &[
            Run(&["rebase", "--reapply-cherry-picks", "upstream"]),
            Run(&["rebase", "--abort"]),
        ],
    ] {
        assert_eq!(case(&ctx, &d, "skip cherry picks", steps), 0);
    }
}

#[test]
#[cfg(unix)]
fn rebase_execute_commands() {
    let ctx = ctx!("rebase-exec");
    let d = interactive_fixture(&ctx);
    for args in [
        &["rebase", "-x", "git log -1 --format=%s", "side"][..],
        &[
            "rebase",
            "--autosquash",
            "--exec=git log -1 --format=%s >>commands",
            "-x",
            "echo 'checked' >>commands",
            "side",
        ],
        &["rebase", "-x", "git log -1 --format=%s", "start^"],
    ] {
        assert_eq!(case(&ctx, &d, "exec", &[Run(args)]), 0);
    }
    for args in [
        &["rebase", "-x", " ", "side"][..],
        &["rebase", "-x", "echo one\necho two", "side"],
    ] {
        ctx.same_err(&d, &d, args);
    }
}

#[test]
#[cfg(unix)]
fn rebase_exec_recovery() {
    let ctx = ctx!("rebase-exec-recover");
    for (start, finish) in [(Tool::Pure, Tool::Git), (Tool::Git, Tool::Pure)] {
        for reschedule in [true, false] {
            let d = interactive_fixture(&ctx);
            let env = [("GIT_EDITOR", ":")];
            let opt = if reschedule {
                "--reschedule-failed-exec"
            } else {
                "--no-reschedule-failed-exec"
            };
            let command = "echo run >>runs && test -e allow";
            let result = ctx.run_full(
                start,
                &d,
                &["rebase", "-x", command, opt, "side"],
                None,
                &env,
            );
            assert_eq!(result.code, 1, "{}", result.err());
            let todo =
                std::fs::read_to_string(d.join(".git/rebase-merge/git-rebase-todo")).unwrap();
            assert_eq!(todo.starts_with("exec "), reschedule);
            write(&d, "allow", "");
            let result = ctx.run_full(finish, &d, &["rebase", "--continue"], None, &env);
            assert!(result.ok(), "{}", result.err());
            assert_eq!(
                std::fs::read_to_string(d.join("runs"))
                    .unwrap()
                    .lines()
                    .count(),
                3 + usize::from(reschedule)
            );
            assert!(!d.join(".git/rebase-merge").exists());
        }
    }
    let d = interactive_fixture(&ctx);
    let result = ctx.pure(&d, &["rebase", "-x", "echo local edit >>ours", "side"]);
    assert_eq!(result.code, 1, "{}", result.err());
    assert!(
        std::fs::read_to_string(d.join("ours"))
            .unwrap()
            .contains("local edit")
    );
    assert!(!ctx.pure(&d, &["rebase", "--continue"]).ok());
    ctx.pure_ok(&d, &["rebase", "--abort"]);
    assert_eq!(std::fs::read_to_string(d.join("ours")).unwrap(), "update\n");
}

#[test]
fn rebase_update_refs() {
    let ctx = ctx!("rebase-updates");
    let d = interactive_fixture(&ctx);
    ctx.git_ok(&d, &["branch", "first-branch", "HEAD~2"]);
    ctx.git_ok(&d, &["branch", "second-branch", "HEAD~1"]);
    for args in [
        &["rebase", "--update-refs", "side"][..],
        &["rebase", "--no-update-refs", "side"],
        &["rebase", "--update-refs", "--force-rebase", "start^"],
    ] {
        assert_eq!(case(&ctx, &d, "update refs", &[Run(args)]), 0);
    }
    ctx.git_ok(&d, &["config", "rebase.updateRefs", "true"]);
    assert_eq!(case(&ctx, &d, "configured", &[Run(&["rebase", "side"])]), 0);
    let worktree = ctx.dir("other");
    ctx.git_ok(
        &d,
        &[
            "worktree",
            "add",
            "-q",
            worktree.to_str().unwrap(),
            "first-branch",
        ],
    );
    let before = ctx.git_ok(&d, &["rev-parse", "first-branch"]);
    ctx.pure_ok(&d, &["rebase", "--update-refs", "side"]);
    assert_eq!(before, ctx.git_ok(&d, &["rev-parse", "first-branch"]));
    assert_eq!(
        ctx.git_ok(&d, &["rev-parse", "second-branch"]),
        ctx.git_ok(&d, &["rev-parse", "HEAD~1"])
    );
}

#[test]
#[cfg(unix)]
fn rebase_labels_and_updates_across_tools() {
    let ctx = ctx!("rebase-labels");
    let editor = "sed -i.bak '1s|^|label onto\\n|;2s|^|label middle\\nupdate-ref refs/heads/fork\\nreset onto\\nbreak\\nreset middle\\n|'";
    for (start, finish) in [
        (Tool::Pure, Tool::Git),
        (Tool::Git, Tool::Pure),
        (Tool::Pure, Tool::Pure),
    ] {
        let d = interactive_fixture(&ctx);
        ctx.git_ok(&d, &["branch", "fork", "start"]);
        let result = ctx.run_full(
            start,
            &d,
            &["rebase", "-i", "side"],
            None,
            &[("GIT_SEQUENCE_EDITOR", editor)],
        );
        assert!(result.ok(), "{}", result.err());
        assert_eq!(
            ctx.git_ok(&d, &["rev-parse", "HEAD"]),
            ctx.git_ok(&d, &["rev-parse", "side"])
        );
        let middle = ctx.git_ok(&d, &["rev-parse", "refs/rewritten/middle"]);
        assert_eq!(
            ctx.git_ok(&d, &["rev-parse", "fork"]),
            ctx.git_ok(&d, &["rev-parse", "start"])
        );
        let result = ctx.run_full(finish, &d, &["rebase", "--continue"], None, &[]);
        assert!(result.ok(), "{}", result.err());
        assert_eq!(ctx.git_ok(&d, &["rev-parse", "fork"]), middle);
        assert_eq!(ctx.git_ok(&d, &["rev-parse", "main~2"]), middle);
        assert!(
            ctx.git_ok(&d, &["for-each-ref", "refs/rewritten/"])
                .is_empty()
        );
    }
}

#[test]
#[cfg(unix)]
fn rebase_ref_guard() {
    let ctx = ctx!("rebase-ref-guard");
    let d = interactive_fixture(&ctx);
    ctx.git_ok(&d, &["branch", "fork", "start"]);
    let original = ctx.git_ok(&d, &["rev-parse", "main"]);
    let editor = "sed -i.bak '1s|^|label onto\\n|;2s|^|break\\n|'";
    let result = ctx.run_full(
        Tool::Pure,
        &d,
        &["rebase", "-i", "--update-refs", "side"],
        None,
        &[("GIT_SEQUENCE_EDITOR", editor)],
    );
    assert!(result.ok(), "{}", result.err());
    ctx.git_ok(&d, &["update-ref", "refs/heads/fork", "side"]);
    assert!(!ctx.pure(&d, &["rebase", "--continue"]).ok());
    assert_eq!(ctx.git_ok(&d, &["rev-parse", "main"]), original);
    assert_eq!(
        ctx.git_ok(&d, &["rev-parse", "fork"]),
        ctx.git_ok(&d, &["rev-parse", "side"])
    );
    ctx.pure_ok(&d, &["rebase", "--abort"]);
    assert!(
        ctx.git_ok(&d, &["for-each-ref", "refs/rewritten/"])
            .is_empty()
    );
}

fn merge_rebase_fixture(ctx: &Ctx, conflict: bool) -> PathBuf {
    let d = repo(
        ctx,
        &[],
        &[W("main", "main\n")],
        &[W("upstream", "upstream\n")],
    );
    ctx.git_ok(&d, &["checkout", "-qb", "topic", "start^"]);
    let path = if conflict { "main" } else { "work" };
    write(&d, path, "topic\n");
    ctx.git_ok(&d, &["add", path]);
    ctx.git_ok(&d, &["commit", "-qm", "topic"]);
    ctx.git_ok(&d, &["checkout", "-q", "main"]);
    let result = ctx.git(
        &d,
        &["merge", "--no-ff", "-qm", "Merge branch 'topic'", "topic"],
    );
    assert_eq!(result.ok(), !conflict);
    if conflict {
        write(&d, path, "resolved\n");
        ctx.git_ok(&d, &["commit", "-qam", "Merge branch 'topic'"]);
    }
    ctx.git_ok(&d, &["commit", "--allow-empty", "-qm", "last"]);
    d
}

#[test]
fn recreate_branch_merges() {
    let ctx = ctx!("rebase-merges");
    let d = merge_rebase_fixture(&ctx, false);
    for args in [
        &["rebase", "-r", "side"][..],
        &["rebase", "-ir", "--onto", "side", "start^"],
        &["rebase", "--rebase-merges", "--onto", "side", "start"],
        &[
            "rebase",
            "--rebase-merges=no-rebase-cousins",
            "--onto",
            "side",
            "topic",
        ],
        &[
            "rebase",
            "--rebase-merges=rebase-cousins",
            "--onto",
            "side",
            "start",
        ],
        &["rebase", "--rebase-merges", "--update-refs", "side"],
    ] {
        assert_eq!(case(&ctx, &d, "recreate merges", &[Run(args)]), 0);
    }
    ctx.git_ok(&d, &["config", "rebase.rebaseMerges", "true"]);
    assert_eq!(
        case(&ctx, &d, "configured merges", &[Run(&["rebase", "side"])]),
        0
    );
}

#[test]
fn rebase_merge_conflict_recovery() {
    let ctx = ctx!("rebase-merge-clash");
    let mut tips = std::collections::BTreeSet::new();
    for (start, finish) in [
        (Tool::Git, Tool::Git),
        (Tool::Pure, Tool::Git),
        (Tool::Git, Tool::Pure),
        (Tool::Pure, Tool::Pure),
    ] {
        let d = merge_rebase_fixture(&ctx, true);
        let before = ctx.git_ok(&d, &["rev-parse", "HEAD"]);
        let result = ctx.run_full(start, &d, &["rebase", "-r", "side"], None, &[]);
        assert_eq!(result.code, 1, "{}", result.err());
        assert_eq!(ctx.git_ok(&d, &["rev-parse", "ORIG_HEAD"]), before);
        assert_eq!(
            std::fs::read_to_string(d.join("main")).unwrap(),
            "<<<<<<< HEAD\nmain\n=======\ntopic\n>>>>>>> refs/rewritten/topic\n"
        );
        write(&d, "main", "reconciled\n");
        ctx.git_ok(&d, &["add", "main"]);
        let result = ctx.run_full(
            finish,
            &d,
            &["rebase", "--continue"],
            None,
            &[("GIT_EDITOR", ":")],
        );
        assert!(result.ok(), "{}", result.err());
        tips.insert(ctx.git_ok(&d, &["rev-parse", "HEAD"]));
        assert!(
            ctx.git_ok(&d, &["for-each-ref", "refs/rewritten/"])
                .is_empty()
        );
        assert!(ctx.git_ok(&d, &["status", "--porcelain"]).is_empty());
    }
    assert_eq!(tips.len(), 1, "{tips:?}");
}

#[test]
fn rebase_three_parent_merge() {
    let ctx = ctx!("rebase-three");
    let base = repo(
        &ctx,
        &[],
        &[W("file", "main\n")],
        &[W("upstream", "upstream\n")],
    );
    for name in ["a-branch", "b-branch"] {
        ctx.git_ok(&base, &["checkout", "-qb", name, "start^"]);
        write(&base, name, "content\n");
        ctx.git_ok(&base, &["add", name]);
        ctx.git_ok(&base, &["commit", "-qm", name]);
    }
    ctx.git_ok(&base, &["checkout", "-q", "main"]);
    ctx.git_ok(
        &base,
        &[
            "merge",
            "--no-ff",
            "-qm",
            "both topics",
            "a-branch",
            "b-branch",
        ],
    );
    let mut tips = Vec::new();
    for tool in [Tool::Git, Tool::Pure] {
        let d = ctx.dir(&format!("three-{tool:?}"));
        copy_dir(&base, &d);
        let result = ctx.run_full(
            tool,
            &d,
            &["rebase", "--rebase-merges", "side"],
            None,
            &[("GIT_EDITOR", ":")],
        );
        assert!(result.ok(), "{}", result.err());
        let parents = ctx.git_ok(&d, &["rev-list", "--parents", "-1", "HEAD"]);
        assert_eq!(parents.split_whitespace().count(), 4);
        tips.push(parents);
    }
    assert_eq!(tips[0], tips[1]);
}

#[test]
#[cfg(unix)]
fn rebase_edit_merge_instruction() {
    let ctx = ctx!("rebase-merge-edit");
    let base = merge_rebase_fixture(&ctx, false);
    for editor in [
        "sed -i.bak 's/^merge -C /merge -c /'",
        "sed -i.bak 's/^merge -C [^ ]* topic .*/merge topic # rebuilt/'",
    ] {
        let mut tips = Vec::new();
        for tool in [Tool::Git, Tool::Pure] {
            let d = ctx.dir(&format!("merge-{tool:?}"));
            copy_dir(&base, &d);
            let result = ctx.run_full(
                tool,
                &d,
                &["rebase", "-ir", "side"],
                None,
                &[
                    ("GIT_SEQUENCE_EDITOR", editor),
                    ("GIT_EDITOR", "sed -i.bak '1s/^/edited /'"),
                ],
            );
            assert!(result.ok(), "{}", result.err());
            tips.push(ctx.git_ok(&d, &["log", "-1", "--format=%H %s", "HEAD^"]));
        }
        assert_eq!(tips[0], tips[1]);
    }
}
