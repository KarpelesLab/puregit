//! Compare history selection, presentation and script output with Git.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::Ctx;

#[test]
fn log_selection() {
    let Some(c) = Ctx::new("log-select") else {
        return;
    };
    let p = c.fixture();
    for flags in [
        &["--reverse"][..],
        &["-n2", "--reverse", "--skip=1"],
        &["--first-parent"],
        &["--merges"],
        &["--parents"],
        &["--abbrev=11"],
        &["--first-parent", "-p"],
        &["--no-merges"],
        &["--max-parents=0"],
        &["--min-parents=2"],
        &["--all", "--author=A U"],
        &["--author=Nobody"],
        &["--committer=Thor"],
        &["--grep=^third"],
        &["-E", "--grep=^second|work$"],
        &["--grep=^merge", "--invert-grep"],
        &["--grep=SECOND", "-i"],
        &["-F", "--grep=."],
        &["--grep=second", "--grep=body", "--all-match"],
        &["--since=1700000300 +0000"],
        &["--until=@1700000300"],
        &["--before=2023-11-14T22:17:00Z"],
        &["feature..main"],
        &["main..feature"],
        &["v2...feature"],
        &["v1.."],
        &["main", "^feature"],
        &["main", "--not", "feature"],
        &["--branches"],
        &["--tags"],
        &["--all", "--", "dir"],
        &["--first-parent", "--", "f.txt"],
    ] {
        let mut args = vec!["log", "--oneline"];
        args.extend_from_slice(flags);
        c.same(p, p, &args);
    }
}

#[test]
fn log_formats() {
    let Some(c) = Ctx::new("log-formats") else {
        return;
    };
    let p = c.fixture();
    for args in [
        &["log", "--pretty=short"][..],
        &["log", "--format=full"],
        &["log", "--pretty=fuller"],
        &["log", "--decorate", "--oneline"],
        &["log", "--decorate=full"],
        &["log", "--decorate=short", "--pretty=oneline"],
        &["log", "--no-decorate", "--format=%d %D %s"],
        &["log", "--format=%H%x00%as %cs %al %cl %s"],
        &["show", "--pretty=fuller", "v2"],
    ] {
        c.same(p, p, args);
    }
}

#[test]
fn revision_lists() {
    let Some(c) = Ctx::new("rev-lists") else {
        return;
    };
    let p = c.fixture();
    for flags in [
        &["HEAD"][..],
        &["--all"],
        &["--parents", "main"],
        &["--timestamp", "--parents", "HEAD"],
        &["--count", "--all"],
        &["--first-parent", "--count", "main"],
        &["--oneline", "HEAD"],
        &["--reverse", "--max-count=3", "HEAD"],
        &["--left-right", "--count", "v2...feature"],
        &["--left-right", "v2...feature"],
        &["--left-only", "feature...v2"],
        &["--right-only", "feature...v2"],
        &["--format=%s", "HEAD"],
        &["--no-commit-header", "--format=%s", "HEAD"],
        &["--all", "--", "a.txt"],
        &["--branches", "--not", "--tags"],
        &["--objects", "main"],
        &["--objects", "main", "^feature"],
        &["--objects", "--no-object-names", "main"],
        &["--objects", "--all"],
        &["--objects", "v2"],
        &["--objects", "HEAD", "--", "dir/sub"],
        &["--objects", "--count", "main"],
    ] {
        let mut args = vec!["rev-list"];
        args.extend_from_slice(flags);
        c.same(p, p, &args);
    }
}

#[test]
fn shallow_history_with_local_parent_objects() {
    let Some(c) = Ctx::new("shallow-history") else {
        return;
    };
    let p = c.copy("shallow");
    let tip = c.git_ok(&p, &["rev-parse", "HEAD^"]);
    std::fs::write(p.join(".git/shallow"), tip).unwrap();
    for args in [
        &["log", "--first-parent", "--oneline"][..],
        &["rev-list", "--parents", "HEAD"],
        &["log", "--format=%s %P"],
    ] {
        c.same(&p, &p, args);
    }
}

#[test]
fn strict_iso_dates_keep_the_offset() {
    let Some(c) = Ctx::new("log-iso") else { return };
    let p = c.copy("iso");
    c.git_ok_env(
        &p,
        &["commit", "--allow-empty", "-m", "offset"],
        &[
            ("GIT_COMMITTER_DATE", "1700000000 +0900"),
            ("GIT_AUTHOR_DATE", "1700000000 -0530"),
        ],
    );
    c.same(&p, &p, &["log", "-1", "--format=%aI %cI"]);
}

#[test]
fn changes_to_matching_lines_and_rename_history() {
    let Some(c) = Ctx::new("log-changes") else {
        return;
    };
    let p = c.copy("changes");
    c.git_ok(&p, &["mv", "a.txt", "moved"]);
    c.git_ok(&p, &["commit", "-m", "move"]);
    support::write(&p, "moved", "world\nhello\nagain\n");
    support::write(&p, "unrelated", "new file\n");
    c.git_ok(&p, &["add", "."]);
    c.git_ok(&p, &["commit", "-m", "edit"]);
    for args in [
        &["--oneline", "--follow", "--", "moved"][..],
        &["--name-status", "--follow", "--", "moved"],
        &["--follow", "-p", "--", "moved"],
        &["--reverse", "--follow", "--", "moved"],
        &["--oneline", "-Sworld"],
        &["--oneline", "-S", "hello", "--follow", "--", "moved"],
        &["--oneline", "-G^world$"],
        &["--oneline", "-G", "c[0-9]+ changed"],
        &["--oneline", "--pickaxe-regex", "-Sc[0-9]+ changed"],
        &["--name-only", "-Sagain"],
        &["--name-status", "-Sagain", "--pickaxe-all"],
        &["--oneline", "-i", "-SAGAIN"],
        &["-p", "-Gagain"],
        &["--oneline", "--follow"],
        &["--oneline", "--follow", "--", "moved", "dir"],
    ] {
        let mut flags = vec!["log"];
        flags.extend_from_slice(args);
        c.same(&p, &p, &flags);
    }
}

#[test]
fn graph_and_order() {
    let Some(c) = Ctx::new("log-graph") else {
        return;
    };
    let p = c.fixture();
    for args in [
        &["log", "--graph", "--oneline"][..],
        &["log", "--graph"],
        &["log", "--graph", "--pretty=fuller"],
        &["log", "--graph", "--format=%s"],
        &["log", "--graph", "--first-parent", "--oneline"],
        &["log", "--graph", "--oneline", "-2", "--all", "--decorate"],
        &["log", "--graph", "--oneline", "feature..main"],
        &["log", "--graph", "--oneline", "--no-merges"],
        &["log", "--graph", "--merges", "--oneline"],
        &["log", "--graph", "--oneline", "--grep=feature"],
        &["log", "--date-order", "--oneline"],
        &["log", "--author-date-order", "--oneline"],
        &["log", "--topo-order", "--oneline"],
        &["log", "--graph", "--reverse"],
        &["rev-list", "--graph", "--all"],
        &["rev-list", "--children", "HEAD"],
        &["rev-list", "--topo-order", "--parents", "HEAD"],
    ] {
        c.same(p, p, args);
    }
}

#[test]
fn graph_with_three_parents() {
    let Some(c) = Ctx::new("log-octopus") else {
        return;
    };
    let p = c.copy("octopus");
    c.git_ok(&p, &["branch", "side1"]);
    c.git_ok(&p, &["branch", "side2"]);
    for branch in ["main", "side1", "side2"] {
        c.git_ok(&p, &["checkout", "-q", branch]);
        support::write(&p, &format!("{branch}.new"), "added");
        c.git_ok(&p, &["add", "."]);
        c.git_ok(&p, &["commit", "-m", branch]);
    }
    c.git_ok(&p, &["checkout", "-q", "main"]);
    c.git_ok(&p, &["merge", "-m", "octopus", "side1", "side2"]);
    c.same(&p, &p, &["log", "--oneline", "--graph", "--decorate"]);
}
