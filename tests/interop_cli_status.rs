//! Differential tests of `puregit status` against the real `git`: the long
//! format, renames in the short ones, and the text `commit` prints when there
//! is nothing to commit.
//!
//! The harness sets `GIT_ADVICE=0`, which silences git's hints; most tests here
//! want them, so [`same`] compares a command with and without.

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::path::Path;
use support::{Ctx, Tool, assert_same, write};

macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(c) => c,
            None => return,
        }
    };
}

/// Runs `args` with both tools in `dir`, hints on and off, and asserts
/// identical stdout and exit code. `status` changes nothing, so one repository
/// serves both.
fn same(ctx: &Ctx, dir: &Path, args: &[&str]) {
    for advice in ["1", "0"] {
        let run = |tool| ctx.run_full(tool, dir, args, None, &[("GIT_ADVICE", advice)]);
        assert_same(args, &run(Tool::Git), &run(Tool::Pure));
    }
}

/// [`same`] for every format and untracked mode.
fn same_status(ctx: &Ctx, dir: &Path) {
    for args in [
        &["status"][..],
        &["status", "-uall"],
        &["status", "-uno"],
        &["status", "--no-renames"],
        &["status", "-s"],
        &["status", "--short", "-uall"],
        &["status", "--porcelain"],
        &["status", "--porcelain", "--no-renames"],
        &["status", "-sb"],
        &["status", "-z"],
        &["status", "-sbz"],
        &["status", "--porcelain=v2", "-b"],
        &["status", "--porcelain=2", "-z"],
    ] {
        same(ctx, dir, args);
    }
}

/// `n` distinct lines, numbered from `from`.
fn lines(from: usize, n: usize) -> String {
    (from..from + n).map(|i| format!("line {i}\n")).collect()
}

/// A repository with one commit of a few files.
fn repo(ctx: &Ctx, name: &str) -> std::path::PathBuf {
    let d = ctx.dir(name);
    ctx.git_init(&d, &[]);
    write(&d, "a.txt", &lines(0, 20));
    write(&d, "b.txt", &lines(100, 20));
    write(&d, "dir/c.txt", &lines(200, 20));
    write(&d, "sp ace.txt", &lines(300, 20));
    ctx.git_ok(&d, &["add", "-A"]);
    ctx.git_ok(&d, &["commit", "-q", "-m", "one"]);
    d
}

#[test]
fn unborn_branch() {
    let ctx = ctx!("st-unborn");
    let d = ctx.dir("r");
    ctx.git_init(&d, &[]);
    same_status(&ctx, &d);
    same(&ctx, &d, &["commit", "-m", "x"]);
    write(&d, "a", "a\n");
    same_status(&ctx, &d);
    same(&ctx, &d, &["commit", "-m", "x"]);
    ctx.git_ok(&d, &["add", "a"]);
    write(&d, "later", "l\n");
    ctx.git_ok(&d, &["add", "-N", "later"]);
    same_status(&ctx, &d);
}

#[test]
fn sections_and_summary() {
    let ctx = ctx!("st-sections");
    let d = repo(&ctx, "r");
    same_status(&ctx, &d);
    same(&ctx, &d, &["commit", "-m", "x"]);
    write(&d, "loose/x", "x\n");
    write(&d, "loose/y/z", "z\n");
    same_status(&ctx, &d);
    same(&ctx, &d, &["commit", "-m", "x"]);
    write(&d, "a.txt", "changed\n");
    same_status(&ctx, &d);
    same(&ctx, &d, &["commit", "-m", "x"]);
    std::fs::remove_file(d.join("dir/c.txt")).unwrap();
    same_status(&ctx, &d);
    write(&d, "new.txt", "n\n");
    ctx.git_ok(&d, &["add", "new.txt", "dir/c.txt"]);
    same_status(&ctx, &d);
}

#[test]
fn head_detached_at_and_from() {
    let ctx = ctx!("st-detached");
    let d = ctx.copy("r");
    for target in ["HEAD~1", "v1", "v2", "main", "HEAD"] {
        ctx.git_ok(&d, &["checkout", "-q", "--detach", target]);
        same(&ctx, &d, &["status"]);
        ctx.git_ok(&d, &["commit", "-q", "--allow-empty", "-m", "on top"]);
        same(&ctx, &d, &["status"]);
        ctx.git_ok(&d, &["checkout", "-q", "main"]);
    }
}

#[test]
fn renames_staged_and_then_changed() {
    let ctx = ctx!("st-renames");
    let d = repo(&ctx, "r");
    ctx.git_ok(&d, &["mv", "a.txt", "moved a.txt"]);
    ctx.git_ok(&d, &["mv", "b.txt", "uni-\u{e9}.txt"]);
    ctx.git_ok(&d, &["mv", "sp ace.txt", "dir/plain"]);
    same_status(&ctx, &d);
    // Edited and restaged: still a rename; edited again: `RM`; gone: `RD`.
    write(&d, "moved a.txt", &(lines(0, 17) + "end\n"));
    ctx.git_ok(&d, &["add", "-A"]);
    write(&d, "moved a.txt", "other\n");
    std::fs::remove_file(d.join("dir/plain")).unwrap();
    same_status(&ctx, &d);
    let short = ctx.pure_ok(&d, &["status", "-s"]);
    assert!(short.contains("RM a.txt -> \"moved a.txt\"\n"), "{short}");
    assert!(
        short.contains("RD \"sp ace.txt\" -> dir/plain\n"),
        "{short}"
    );
    same_status(&ctx, &d.join("dir"));
}

/// An intent-to-add file is an addition to the work tree, so a rename can show
/// up there too.
#[test]
fn renames_in_the_work_tree() {
    let ctx = ctx!("st-ita");
    let d = repo(&ctx, "r");
    std::fs::rename(d.join("a.txt"), d.join("z.txt")).unwrap();
    ctx.git_ok(&d, &["add", "-N", "z.txt"]);
    same_status(&ctx, &d);
    assert_eq!(
        ctx.pure_ok(&d, &["status", "-s"]),
        " R a.txt -> z.txt\n".to_string()
    );
    // On top of a staged one: a.txt -> m.txt -> z.txt.
    ctx.git_ok(&d, &["reset", "-q", "--hard"]);
    let _ = std::fs::remove_file(d.join("z.txt"));
    ctx.git_ok(&d, &["mv", "a.txt", "m.txt"]);
    std::fs::rename(d.join("m.txt"), d.join("z.txt")).unwrap();
    ctx.git_ok(&d, &["add", "-N", "z.txt"]);
    same_status(&ctx, &d);
    // Dropped from the index and put back as intent-to-add: `DA`.
    ctx.git_ok(&d, &["rm", "-q", "--cached", "b.txt"]);
    ctx.git_ok(&d, &["add", "-N", "b.txt"]);
    same_status(&ctx, &d);
}

#[test]
fn rename_settings() {
    let ctx = ctx!("st-settings");
    let d = repo(&ctx, "r");
    for f in ["a.txt", "b.txt"] {
        ctx.git_ok(&d, &["mv", f, &format!("{f}.new")]);
        write(&d, &format!("{f}.new"), &(lines(0, 18) + "x\n"));
    }
    write(&d, "b.txt.new", &(lines(100, 12) + "x\n"));
    ctx.git_ok(&d, &["add", "-A"]);
    for opt in [
        "-M",
        "-M5",
        "-M90%",
        "-M9",
        "-M0.7",
        "-M1.0",
        "-M100%",
        "-M100",
        "--find-renames=70%",
        "--find-renames",
        "--renames",
    ] {
        same(&ctx, &d, &["status", "-s", opt]);
    }
    for (key, value) in [
        ("diff.renames", "false"),
        ("status.renames", "true"),
        ("diff.renames", "true"),
        ("status.renames", "false"),
        ("status.renames", "copies"),
        ("diff.renameLimit", "1"),
        ("status.renameLimit", "2"),
        ("status.relativePaths", "false"),
        ("status.showUntrackedFiles", "no"),
        ("core.quotePath", "false"),
        ("status.short", "true"),
    ] {
        ctx.git_ok(&d, &["config", key, value]);
        for args in [
            &["status"][..],
            &["status", "--porcelain"],
            &["status", "-s"],
        ] {
            same(&ctx, &d, args);
            same(&ctx, &d.join("dir"), args);
        }
        same(&ctx, &d, &["status", "-s", "--renames"]);
    }
}

/// Many similar files with ties: the choice of pairs has to be git's.
#[test]
fn rename_choices() {
    let ctx = ctx!("st-choices");
    let mut seed = 7u32;
    let mut random = |n: u32| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) % n
    };
    for round in 0..12 {
        let d = ctx.dir("r");
        ctx.git_init(&d, &[]);
        let mut fill = |side: &str| {
            for i in 0..8 {
                let name = ["x", "y", "z"][random(3) as usize];
                let from = random(6) as usize;
                let n = 2 + random(14) as usize;
                write(&d, &format!("{side}{i}/{name}"), &lines(from, n));
            }
            ctx.git_ok(&d, &["add", "-A"]);
        };
        fill("old");
        ctx.git_ok(&d, &["commit", "-q", "-m", "old"]);
        ctx.git_ok(&d, &["rm", "-r", "-q", "."]);
        fill("new");
        for opt in ["--renames", "-M20%"] {
            let args = ["status", "-s", opt];
            let (g, p) = (ctx.git(&d, &args), ctx.pure(&d, &args));
            assert!(g.ok());
            assert_eq!(g.out(), p.out(), "round {round} {opt}");
        }
    }
}

#[test]
fn subdirectories_and_untracked_directories() {
    let ctx = ctx!("st-subdir");
    let d = repo(&ctx, "r");
    write(&d, "a.txt", "changed\n");
    write(&d, "dir/c.txt", "changed\n");
    write(&d, "dir/in/deep/x", "x\n");
    write(&d, "other/y", "y\n");
    // A directory in place of a tracked file, and a repository of its own.
    std::fs::remove_file(d.join("b.txt")).unwrap();
    write(&d, "b.txt/inside", "i\n");
    std::fs::create_dir_all(d.join("nested")).unwrap();
    ctx.git_ok(&d.join("nested"), &["init", "-q"]);
    write(&d, "nested/f", "f\n");
    for at in ["", "dir", "dir/in", "dir/in/deep", "other", "b.txt"] {
        same_status(&ctx, &d.join(at));
    }
}

#[test]
fn merge_states() {
    let ctx = ctx!("st-merge");
    let d = ctx.dir("r");
    ctx.git_init(&d, &[]);
    for f in ["both", "ours-del", "theirs-del", "moved"] {
        write(&d, f, &lines(f.len() * 100, 20));
    }
    let commit = |msg: &str| {
        ctx.git_ok(&d, &["add", "-A"]);
        ctx.git_ok(&d, &["commit", "-q", "-m", msg]);
    };
    commit("base");
    ctx.git_ok(&d, &["checkout", "-q", "-b", "side"]);
    for (f, other, by) in [
        ("theirs-del", "ours-del", "side"),
        ("ours-del", "theirs-del", "main"),
    ] {
        ctx.git_ok(&d, &["checkout", "-q", by]);
        ctx.git_ok(&d, &["rm", "-q", f]);
        ctx.git_ok(&d, &["mv", "moved", &format!("moved-{by}")]);
        write(&d, other, &(lines(other.len() * 100, 20) + by + "\n"));
        write(&d, "both", &(lines(400, 19) + by + "\n"));
        write(&d, "added", &format!("{by}\n"));
        commit(by);
    }
    assert!(!ctx.git(&d, &["merge", "side"]).ok());
    same_status(&ctx, &d);
    write(&d, "loose", "l\n");
    ctx.git_ok(&d, &["add", "both"]);
    same_status(&ctx, &d);
    ctx.git_ok(&d, &["add", "-A"]);
    same_status(&ctx, &d);

    ctx.git_ok(&d, &["reset", "-q", "--hard"]);
    ctx.git_ok(&d, &["merge", "-q", "-s", "ours", "--no-commit", "side"]);
    same_status(&ctx, &d);
    ctx.git_ok(&d, &["merge", "--abort"]);

    for cmd in ["cherry-pick", "revert"] {
        assert!(
            !ctx.git(&d, &[cmd, if cmd == "revert" { "HEAD~1" } else { "side" }])
                .ok()
        );
        same_status(&ctx, &d);
        ctx.git_ok(&d, &["add", "-A"]);
        same_status(&ctx, &d);
        ctx.git_ok(&d, &["reset", "-q", "--hard"]);
    }
}

#[test]
fn upstream_ahead_and_behind() {
    let ctx = ctx!("st-upstream");
    let origin = ctx.copy("origin");
    ctx.git_ok(ctx.root(), &["clone", "-q", "origin", "clone"]);
    let d = ctx.root().join("clone");
    let empty = |msg: &str| ctx.git_ok(&d, &["commit", "-q", "--allow-empty", "-m", msg]);
    branch_status(&ctx, &d);
    same(&ctx, &d, &["commit", "-m", "x"]);
    empty("1");
    branch_status(&ctx, &d);
    empty("2");
    branch_status(&ctx, &d);
    same(&ctx, &d, &["status", "--no-ahead-behind"]);
    ctx.git_ok(&d, &["reset", "-q", "--hard", "origin/main~1"]);
    branch_status(&ctx, &d);
    empty("3");
    branch_status(&ctx, &d);
    // Tracking a local branch, then one that is gone, then none.
    ctx.git_ok(&d, &["checkout", "-q", "-b", "topic", "--track", "main"]);
    empty("4");
    branch_status(&ctx, &d);
    ctx.git_ok(&d, &["branch", "-q", "-D", "main"]);
    branch_status(&ctx, &d);
    ctx.git_ok(&d, &["config", "branch.topic.remote", "nowhere"]);
    branch_status(&ctx, &d);
    drop(origin);
}

#[cfg(unix)]
#[test]
fn type_changes() {
    let ctx = ctx!("st-type");
    let d = repo(&ctx, "r");
    std::fs::remove_file(d.join("a.txt")).unwrap();
    std::os::unix::fs::symlink("b.txt", d.join("a.txt")).unwrap();
    same_status(&ctx, &d);
    ctx.git_ok(&d, &["add", "-A"]);
    support::set_exec(&d.join("b.txt"));
    same_status(&ctx, &d);
}

fn branch_status(ctx: &Ctx, dir: &Path) {
    for args in [
        &["status"][..],
        &["status", "-sb"],
        &["status", "--branch", "--porcelain=2"],
        &["status", "--branch", "--porcelain=2", "--no-ahead-behind"],
        &["status", "--porcelain", "-bz", "--no-ahead-behind"],
    ] {
        same(ctx, dir, args)
    }
}

#[test]
fn detached_and_raw_paths() {
    let ctx = ctx!("status-raw");
    let d = ctx.copy("raw");
    ctx.git_ok(&d, &["checkout", "--detach", "-q", "HEAD"]);
    write(&d, "space here", "new");
    #[cfg(unix)]
    write(&d, "has\ntwo lines", "other");
    branch_status(&ctx, &d);
    same(&ctx, &d, &["status", "--porcelain=v2", "-bz"]);
    same(&ctx, &d, &["status", "--long", "-z"]);
}

#[test]
fn status_detects_same_size_edits_even_with_restored_mtime() {
    let ctx = ctx!("status-stat");
    let d = repo(&ctx, "r");
    let file = d.join("a.txt");
    let before = std::fs::metadata(&file).unwrap();
    let new = vec![b'x'; before.len() as usize];
    std::fs::write(&file, new).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    let output = ctx.pure_ok(&d, &["status", "--porcelain"]);
    assert_eq!(output, " M a.txt\n");
    assert!(!ctx.pure_ok(&d, &["status", "--porcelain=v2"]).is_empty());
}

#[test]
#[cfg(unix)]
fn cached_untracked_names_follow_index_directories_and_ignore_files() {
    use std::fs;
    use std::os::unix::fs::symlink;
    let ctx = ctx!("st-untracked-cache");
    let d = repo(&ctx, "cache");
    let check = || {
        let plain = [
            "-c",
            "core.untrackedCache=false",
            "status",
            "--porcelain",
            "-uall",
        ];
        let cached = [
            "-c",
            "core.untrackedCache=true",
            "status",
            "--porcelain",
            "-uall",
        ];
        let oracle = ctx.git(&d, &plain);
        for _ in 0..2 {
            assert_same(&cached, &oracle, &ctx.pure(&d, &cached));
        }
    };
    let cache = d.join(".git/puregit-untracked");
    write(&d, "dir/nested/first", "one");
    write(&d, "dir/nested/second", "two");
    write(&d, "dir/nested/.gitignore", "first\n");
    let untracked = ["-c", "core.untrackedCache=true", "status", "-s"];
    ctx.run_full(
        Tool::Pure,
        &d,
        &untracked,
        None,
        &[("GIT_OPTIONAL_LOCKS", "0")],
    );
    assert!(!cache.exists());
    check();
    assert!(cache.exists());
    // Editing a file in place need not change its directory timestamps.
    write(&d, "dir/nested/.gitignore", "second\n");
    check();
    let sub = d.join("dir/nested");
    let time = fs::metadata(&sub).unwrap().modified().unwrap();
    fs::rename(sub.join("first"), sub.join("renamed")).unwrap();
    fs::File::open(&sub).unwrap().set_modified(time).unwrap();
    check();
    ctx.git_ok(&d, &["add", "dir/nested/renamed"]);
    check();
    ctx.git_ok(&d, &["rm", "-q", "--cached", "dir/nested/renamed"]);
    check();
    // Neither incomplete cache data nor another writer can block status.
    let lock = cache.with_extension("lock");
    fs::write(&cache, b"PGUC").unwrap();
    fs::write(&lock, b"mine").unwrap();
    check();
    assert_eq!(fs::read(&lock).unwrap(), b"mine");
    assert_eq!(fs::read(&cache).unwrap(), b"PGUC");
    fs::remove_file(lock).unwrap();
    check();
    fs::remove_dir_all(&sub).unwrap();
    symlink(ctx.root(), &sub).unwrap();
    check();
}

#[test]
#[cfg(all(unix, feature = "std"))]
fn fsmonitor_uses_git_tokens_and_rechecks_previously_dirty_paths() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let ctx = ctx!("st-monitor");
    let d = repo(&ctx, "monitor");
    let hook = d.join(".git/watch");
    fs::write(
        &hook,
        br#"#!/bin/sh
test "$1" = 2 || exit 1
printf '%s\n' "$2" >>.git/tokens
cat .git/events
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    ctx.git_ok(&d, &["config", "core.ignorecase", "false"]);
    ctx.git_ok(&d, &["config", "core.fsmonitor", ".git/watch"]);
    let args = ["status", "--porcelain", "-uall"];
    let events = d.join(".git/events");
    fs::write(&events, b"git-clock\0/\0").unwrap();
    ctx.git_ok(&d, &args);
    let index = d.join(".git/index");
    let bytes = fs::read(&index).unwrap();
    let state = puregit::Repository::open(&d)
        .unwrap()
        .index()
        .unwrap()
        .fsmonitor()
        .unwrap();
    assert_eq!(state.token, b"git-clock");
    fs::write(d.join(".git/tokens"), b"").unwrap();
    let check = |data: &[u8]| {
        fs::write(&events, data).unwrap();
        let git = ctx.run_full(
            Tool::Git,
            &d,
            &[
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain",
                "-uall",
            ],
            None,
            &[("GIT_OPTIONAL_LOCKS", "0")],
        );
        assert_same(&args, &git, &ctx.pure(&d, &args));
    };
    check(b"one\0");
    write(&d, "dir/c.txt", "modified");
    check(b"two\0dir/\0");
    check(b"three\0");
    assert_eq!(
        fs::read_to_string(d.join(".git/tokens")).unwrap(),
        "git-clock\none\ntwo\n"
    );
    fs::remove_file(d.join("a.txt")).unwrap();
    check(b"four\0a.txt\0");
    write(&d, "b.txt", "changed");
    check(b"truncated");
    check(b"five\0/\0");
    assert_eq!(fs::read(&index).unwrap(), bytes);
    // The hook is a reporting optimization, never an authority for edits.
    let tokens = fs::read(d.join(".git/tokens")).unwrap();
    ctx.pure_ok(&d, &["add", "b.txt"]);
    assert_eq!(tokens, fs::read(d.join(".git/tokens")).unwrap());
    let unsafe_path = d.join("checkout-hook");
    fs::copy(&hook, &unsafe_path).unwrap();
    ctx.pure_ok(
        &d,
        &[
            "-c",
            "core.fsmonitor=checkout-hook",
            "status",
            "--porcelain",
        ],
    );
    assert_eq!(tokens, fs::read(d.join(".git/tokens")).unwrap());
}

#[test]
fn clean_index_does_not_mask_a_replaced_subtree() {
    let ctx = ctx!("st-replaced-subtree");
    let d = repo(&ctx, "replace");
    let original = ctx.git_ok(&d, &["rev-parse", "HEAD:dir"]);
    write(&d, "dir/c.txt", "replacement");
    ctx.git_ok(&d, &["add", "dir/c.txt"]);
    let changed = ctx.git_ok(&d, &["write-tree", "--prefix=dir/"]);
    ctx.git_ok(&d, &["reset", "--hard", "-q", "HEAD"]);
    ctx.git_ok(&d, &["replace", original.trim(), changed.trim()]);
    assert_eq!(
        ctx.pure_ok(&d, &["status", "--porcelain"]),
        "M  dir/c.txt\n"
    );
    assert_eq!(
        ctx.pure_ok(&d, &["--no-replace-objects", "status", "--porcelain"]),
        ""
    );
}
