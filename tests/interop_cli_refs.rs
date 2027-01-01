//! Ref plumbing, reference formatting, branch and tag selection.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::Ctx;

#[test]
fn check_ref_format() {
    let Some(c) = Ctx::new("check-ref") else {
        return;
    };
    let dir = c.dir("empty");
    for args in [
        &["refs/heads/main"][..],
        &["HEAD"],
        &["--allow-onelevel", "HEAD"],
        &["--refspec-pattern", "refs/heads/pre*fix"],
        &["--normalize", "//refs///heads/main"],
        &["--normalize", "refs/a/"],
        &["--branch", "good/name"],
        &["--branch", "-bad"],
        &["--branch", "HEAD"],
        &["refs/heads/a..b"],
        &["refs/x.lock/blah"],
        &["refs/foo@{2}"],
    ] {
        let mut check = vec!["check-ref-format"];
        check.extend_from_slice(args);
        c.same(&dir, &dir, &check);
    }
}

#[test]
fn compare_reference_listings() {
    let Some(c) = Ctx::new("refs-list") else {
        return;
    };
    let (g, p) = c.pair("refs");
    for d in [&g, &p] {
        c.git_ok(d, &["pack-refs", "--all"]);
    }
    for args in [
        &["show-ref"][..],
        &["show-ref", "--head", "-d"],
        &["show-ref", "--tags", "--abbrev=10"],
        &["show-ref", "-s", "main"],
        &["show-ref", "--verify", "-q", "refs/heads/absent"],
        &["show-ref", "--verify", "refs/heads/main"],
        &["show-ref", "does-not-exist"],
        &["for-each-ref"],
        &[
            "for-each-ref",
            "--format=%(HEAD) %(refname:short) %(objectname:short) %(subject)",
        ],
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(committerdate:unix) %(refname) %(authoremail)",
            "refs/heads",
        ],
        &[
            "for-each-ref",
            "--count=1",
            "--sort=-refname",
            "--format=%(refname)%00%(objectname)%09%(*objectname)",
            "refs/tags",
        ],
        &["for-each-ref", "--contains", "feature"],
        &["for-each-ref", "--merged", "feature"],
        &["branch", "-v"],
        &["branch", "--sort=-refname"],
        &["branch", "--contains", "main"],
        &["branch", "--no-merged", "feature"],
        &["branch", "-l", "f*"],
        &["tag", "--list", "v?"],
        &["tag", "--sort=-creatordate"],
        &["tag", "--contains", "feature"],
        &["tag", "--merged", "main"],
        &["tag", "--format=%(refname:short) %(subject)"],
    ] {
        c.same(&g, &p, args);
    }
}

#[test]
fn update_symrefs_and_compare_and_swap() {
    let Some(c) = Ctx::new("update-refs") else {
        return;
    };
    let (g, p) = c.pair("updates");
    let zero = "0".repeat(40);
    for args in [
        &["symbolic-ref", "HEAD"][..],
        &["symbolic-ref", "--short", "HEAD"],
        &[
            "update-ref",
            "-m",
            "create",
            "refs/heads/new",
            "main",
            &zero,
        ],
        &["update-ref", "refs/heads/new", "feature", &zero],
        &["update-ref", "refs/heads/new", "feature", "main"],
        &["symbolic-ref", "refs/alias", "refs/heads/new"],
        &["symbolic-ref", "refs/alias"],
        &["symbolic-ref", "-q", "refs/heads/new"],
        &["update-ref", "refs/alias", "main", "feature"],
        &["symbolic-ref", "-d", "refs/alias"],
        &["update-ref", "-d", "refs/heads/new", "feature"],
        &["update-ref", "-d", "refs/heads/new", "main"],
        &["update-ref", "refs/heads/new", "HEAD:a.txt"],
        &["symbolic-ref", "HEAD", "refs/heads/feature"],
        &["update-ref", "--no-deref", "HEAD", "main"],
        &["symbolic-ref", "-q", "HEAD"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(c.state(&g), c.state(&p), "{args:?}");
    }
}

#[test]
fn renaming_branches_preserves_tracking_and_history() {
    let Some(c) = Ctx::new("rename-branches") else {
        return;
    };
    let (g, p) = c.pair("renames");
    for d in [&g, &p] {
        c.git_ok(d, &["branch", "-u", "feature", "main"]);
        c.git_ok(d, &["pack-refs", "--all"]);
    }
    for args in [
        &["branch", "-m", "new/main"][..],
        &["config", "branch.new/main.merge"],
        &["branch", "--show-current"],
        &["branch", "-m", "feature", "second"],
        &["branch", "-m", "second", "new/main"],
        &["branch", "-m", "new/main", "main"],
        &["branch", "-m", "second", "feature"],
        &["rev-parse", "main@{1}"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(c.state(&g), c.state(&p), "{args:?}");
    }
}

#[test]
fn update_transactions_check_all_refs_before_publication() {
    let Some(c) = Ctx::new("ref-batches") else {
        return;
    };
    let (g, p) = c.pair("transactions");
    for d in [&g, &p] {
        c.git_ok(d, &["pack-refs", "--all"]);
    }
    for input in [
        "start\ncreate refs/heads/foo HEAD\nverify refs/heads/feature HEAD\nprepare\ncommit\n",
        "create refs/heads/foo main\ncreate refs/heads/foo feature\n",
        "start\ncreate refs/heads/foo main\nprepare\nabort\n",
        "start\ncreate refs/heads/foo main\nprepare\n",
        "create refs/heads/foo main\ncreate refs/heads/main/sub feature\n",
        "start\ncreate refs/heads/foo main\nverify refs/heads/feature feature\nprepare\ncommit\n",
        "update refs/heads/foo feature main\ndelete refs/heads/feature feature\n",
        "update refs/heads/foo\0main\0\0create refs/heads/second\0HEAD\0",
        "delete refs/heads/second\0\0verify refs/heads/foo\0main\0",
    ] {
        let mut args = vec!["update-ref", "--stdin"];
        if input.contains('\0') {
            args.push("-z");
        }
        let (a, b) = c.both_stdin(&g, &p, &args, input.as_bytes());
        support::assert_same(&args, &a, &b);
        assert_eq!(c.state(&g), c.state(&p), "{input:?}");
        assert!(!p.join(".git/refs/heads/foo.lock").exists());
        assert!(!p.join(".git/packed-refs.lock").exists());
    }
    c.fsck_clean(&p);
}

#[test]
fn remote_branch_deletion_preserves_local_branch_with_the_same_name() {
    let Some(c) = Ctx::new("branch-remote-delete") else {
        return;
    };
    let (g, p) = c.pair("deletions");
    for d in [&g, &p] {
        c.git_ok(d, &["branch", "origin/topic", "main"]);
        c.git_ok(d, &["update-ref", "refs/remotes/origin/topic", "feature"]);
    }
    c.same(&g, &p, &["branch", "-r", "-d", "origin/topic"]);
    assert_eq!(c.state(&g), c.state(&p));
}
