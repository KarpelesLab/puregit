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

#[test]
fn describe_by_tag_and_distance() {
    let Some(c) = Ctx::new("describe") else {
        return;
    };
    let p = c.copy("p");
    for args in [
        &["describe"][..],
        &["describe", "--first-parent"],
        &["describe", "--tags", "--match", "v1"],
        &["describe", "--exclude=v2", "--always"],
        &["describe", "--abbrev=10", "--tags"],
        &["describe", "--abbrev=0"],
        &["describe", "--all"],
        &["describe", "--all", "HEAD^2"],
        &["describe", "--long", "v2", "v2^{}"],
        &["describe", "--exact-match", "v2"],
        &["describe", "--exact-match", "HEAD"],
        &["describe", "--tags", "HEAD~2"],
        &["describe", "--always", "--tags", "v1"],
        &["describe", "--contains", "HEAD~2", "v2", "v1"],
        &["describe", "--contains", "--all", "HEAD", "HEAD^2"],
        &["describe", "--contains", "--always", "HEAD"],
        &["describe", "--dirty"],
    ] {
        c.same_err(&p, &p, args);
    }
    support::write(&p, "untracked", "ignore this");
    c.same(&p, &p, &["describe", "--dirty"]);
    support::write(&p, "a.txt", "change");
    c.same(&p, &p, &["describe", "--dirty=+"]);
    c.git_ok(&p, &["add", "a.txt"]);
    c.same(&p, &p, &["describe", "--dirty"]);
}

#[test]
fn names_from_descendant_refs() {
    let Some(c) = Ctx::new("name-rev") else {
        return;
    };
    let p = c.fixture();
    for flags in [
        &[][..],
        &["--tags"],
        &["--tags", "--name-only"],
        &["--name-only"],
        &["--refs=refs/heads/*"],
        &["--exclude=refs/tags/*"],
        &["--refs=refs/heads/main"],
        &["--tags", "--no-undefined", "--always"],
    ] {
        let mut args = vec!["name-rev"];
        args.extend(flags);
        args.extend(["HEAD", "HEAD^", "HEAD^2", "HEAD~2", "v1", "v2", "v2^{}"]);
        c.same(p, p, &args);
    }
    let input = format!(
        "test {} here\n{}\n",
        c.git_ok(p, &["rev-parse", "HEAD"]).trim(),
        c.git_ok(p, &["rev-parse", "HEAD~2"]).trim()
    );
    let args = ["name-rev", "--annotate-stdin"];
    let (g, r) = c.both_stdin(p, p, &args, input.as_bytes());
    support::assert_same(&args, &g, &r);
}

#[test]
fn mapped_identities() {
    let Some(c) = Ctx::new("mailmap") else { return };
    let p = &c.copy("mapped");
    let map = b"# an alias\nCanon <mapped@example.org> <author@example.com>\nOther <other@e> Someone <author@example.com>\n<correct@e> <a@e>\nReal name <b@e>\n";
    std::fs::write(p.join(".mailmap"), map).unwrap();
    for args in [
        &[
            "check-mailmap",
            "A U Thor <author@example.com>",
            "someone <AUTHOR@EXAMPLE.COM>",
            "Other <b@e>",
            "Name <a@e>",
            "unknown",
        ][..],
        &["log", "-2"],
        &["log", "--author=Canon", "--oneline"],
        &["log", "--committer=A U", "--oneline"],
        &["log", "--no-use-mailmap", "--committer=A U", "--oneline"],
        &["log", "--pretty=fuller", "--no-mailmap", "-1"],
        &[
            "log",
            "--format=%an %aN %ae %aE %al %aL %cn %cN %ce %cE %cl %cL",
            "--no-mailmap",
        ],
        &["show", "--pretty=fuller", "HEAD"],
        &["rev-list", "--author=A U", "HEAD"],
    ] {
        c.same(p, p, args);
    }
    let args = &["check-mailmap", "--stdin"];
    let (a, b) = c.both_stdin(p, p, args, b"Someone <author@example.com>\n<a@e>\n<b@e>\n");
    support::assert_same(args, &a, &b);
    c.git_ok(p, &["add", ".mailmap"]);
    c.git_ok(p, &["commit", "-m", "aliases"]);
    std::fs::rename(p.join(".mailmap"), p.join("more")).unwrap();
    c.git_ok(p, &["config", "mailmap.blob", "HEAD:.mailmap"]);
    c.same(p, p, &["log", "--format=%aN <%aE>"]);
    std::fs::write(p.join("more"), b"Override <author@example.com>\n").unwrap();
    c.git_ok(p, &["config", "mailmap.file", "more"]);
    c.same(p, p, &["log", "--format=%aN <%aE>"]);
    c.git_ok(p, &["config", "log.mailmap", "false"]);
    c.same(p, p, &["log", "-1"]);
    c.same(p, p, &["log", "-1", "--use-mailmap"]);
}

#[test]
fn contributor_summaries() {
    let Some(c) = Ctx::new("shortlog") else {
        return;
    };
    let p = &c.copy("contributors");
    std::fs::write(
        p.join(".mailmap"),
        b"Canon <new@example.org> <author@example.com>\n",
    )
    .unwrap();
    c.git_ok(p,&["commit","--allow-empty","--author=Other <o@e>","-m","[PATCH 1/2] extra work here","-m","Reviewed-by: A U Thor <author@example.com>\nReviewed-by: A U Thor <author@example.com>\nReviewed-by: Other <o@e>\nTested-by: team"]);
    for args in [
        &["shortlog", "HEAD"][..],
        &["shortlog", "-sne", "--all"],
        &["shortlog", "-ce", "v1..main"],
        &["shortlog", "--no-merges", "HEAD"],
        &["shortlog", "-w14,2,4", "HEAD"],
        &["shortlog", "--format=%h %s", "HEAD"],
        &["shortlog", "--group=format:%as", "-s", "HEAD"],
        &[
            "shortlog",
            "--group=trailer:Reviewed-by",
            "--group=author",
            "-e",
            "HEAD",
        ],
        &["shortlog", "--group=trailer:tested-by", "-se", "HEAD"],
        &[
            "shortlog",
            "-s",
            "--group=author",
            "--group=committer",
            "HEAD",
        ],
        &["shortlog", "main", "--", "dir"],
    ] {
        c.same(p, p, args);
    }
    let input = c.git(p, &["log", "--pretty=short"]);
    for args in [&["shortlog"][..], &["shortlog", "-sne"]] {
        let (a, b) = c.both_stdin(p, p, args, &input.stdout);
        support::assert_same(args, &a, &b);
    }
}

#[test]
fn equivalent_patches() {
    let Some(c) = Ctx::new("cherry") else { return };
    let p = &c.copy("patches");
    c.git_ok(p, &["checkout", "-qb", "topic"]);
    let commit = |file: &str, data: &[u8], msg: &str| {
        std::fs::write(p.join(file), data).unwrap();
        c.git_ok(p, &["add", file]);
        c.git_ok(p, &["commit", "-m", msg]);
    };
    commit("x", b"spaced out\n", "topic same");
    commit("binary", b"x\0yes", "topic binary");
    commit("y", b"a\n", "topic only");
    c.git_ok(p, &["checkout", "-q", "main"]);
    commit("binary", b"x\0no", "different binary");
    commit("x", b"spacedout\n", "upstream same");
    commit("z", b"three\n", "upstream only");
    c.git_ok(p, &["branch", "--set-upstream-to=topic"]);
    for args in [
        &["cherry"][..],
        &["cherry", "-v", "main", "topic"],
        &["cherry", "--abbrev=9", "topic"],
        &["cherry", "--verbose", "main", "topic", "topic~2"],
        &["cherry", "main"],
        &["cherry", "missing"],
        &["cherry", "main", "absent"],
    ] {
        c.same_err(p, p, args);
    }
    for mode in ["--cherry-mark", "--cherry-pick", "--cherry"] {
        for args in [
            &["log", "--oneline", mode, "topic...main"][..],
            &["log", "--format=%m %s", mode, "main...topic"],
            &["log", "--left-right", mode, "main...topic"],
            &["rev-list", "--count", mode, "topic...main"],
            &["rev-list", "--count", "--left-right", mode, "topic...main"],
            &["rev-list", "--oneline", mode, "main...topic"],
            &["rev-list", "--left-right", mode, "main...topic"],
            &["rev-list", "--format=%s", mode, "main...topic"],
        ] {
            c.same(p, p, args);
        }
    }
}
