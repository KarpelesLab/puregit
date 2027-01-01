//! Exchange reftable repositories with Git versions that support this backend.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use puregit::refs::{Expected, RefChange, RefEdit, Reference};
use support::{Ctx, Tool, write};

fn context(label: &str) -> Option<Ctx> {
    let c = Ctx::new(label)?;
    let probe = c.dir("probe");
    if !c.git(&probe, &["init", "-q", "--ref-format=reftable"]).ok() {
        return None;
    }
    Some(c)
}

#[test]
fn read_compacted_git_tables_and_log_blocks() {
    let Some(c) = context("table-read") else {
        return;
    };
    for format in ["sha1", "sha256"] {
        let d = c.dir(format);
        c.git_ok(
            &d,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--ref-format=reftable",
                &format!("--object-format={format}"),
            ],
        );
        c.git_ok(&d, &["commit", "-qm", "initial", "--allow-empty"]);
        let cmds: String = (0..1500)
            .map(|i| format!("create refs/heads/branch{i} HEAD\n"))
            .collect();
        let out = c.run_full(
            Tool::Git,
            &d,
            &["update-ref", "--stdin"],
            Some(cmds.as_bytes()),
            &[],
        );
        assert!(out.ok(), "{}", out.err());
        c.git_ok(&d, &["tag", "-am", "release", "tagged"]);
        c.git_ok(
            &d,
            &["symbolic-ref", "refs/remotes/o/HEAD", "refs/heads/main"],
        );
        c.git_ok(&d, &["pack-refs", "--all"]);
        c.git_ok(&d, &["branch", "-D", "branch55"]);
        for args in [
            &["show-ref"][..],
            &["rev-parse", "HEAD"],
            &["symbolic-ref", "HEAD"],
            &["reflog"],
            &["status", "--porcelain"],
        ] {
            c.same(&d, &d, args);
        }
        let before = c.git_ok(&d, &["show-ref", "--dereference"]);
        let logs = c.git_ok(&d, &["reflog", "show", "--all", "--format=%gD %gs"]);
        c.pure_ok(&d, &["pack-refs", "--all"]);
        assert_eq!(
            std::fs::read_to_string(d.join(".git/reftable/tables.list"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(c.git_ok(&d, &["show-ref", "--dereference"]), before);
        assert_eq!(
            c.git_ok(&d, &["reflog", "show", "--all", "--format=%gD %gs"]),
            logs
        );
        c.git_ok(&d, &["fsck", "--strict"]);
        let repo = puregit::Repository::open(&d).unwrap();
        assert!(repo.refs().is_reftable());
        assert!(repo.refs().resolve("refs/heads/branch55").is_err());
        assert_eq!(
            repo.refs().table_logs().unwrap()["HEAD"]
                .iter()
                .filter(|&&b| b == b'\n')
                .count(),
            1
        );
    }
}

#[test]
fn git_reads_our_commits_and_checked_transactions() {
    let Some(c) = context("table-write") else {
        return;
    };
    for format in ["sha1", "sha256"] {
        let d = c.dir(format);
        c.pure_ok(
            &d,
            &[
                "init",
                "-q",
                "--ref-format=reftable",
                "-b",
                "topic",
                &format!("--object-format={format}"),
            ],
        );
        assert_eq!(
            c.git_ok(&d, &["symbolic-ref", "HEAD"]),
            "refs/heads/topic\n"
        );
        write(&d, "a", "hello\n");
        c.pure_ok(&d, &["add", "a"]);
        c.pure_ok(&d, &["commit", "-qm", "first"]);
        c.git_ok(&d, &["commit", "-qm", "second", "--allow-empty"]);
        c.same(&d, &d, &["reflog"]);
        c.git_ok(&d, &["pack-refs", "--all"]);
        let repo = puregit::Repository::open(&d).unwrap();
        let head = repo.head_id().unwrap();
        let mut edits: Vec<_> = (0..256)
            .map(|i| RefEdit {
                name: format!("refs/heads/r{i}"),
                expected: Expected::Missing,
                change: RefChange::Set(Reference::Direct(head)),
            })
            .collect();
        let list = d.join(".git/reftable/tables.list");
        let old = std::fs::read(&list).unwrap();
        let tx = repo.refs().prepare(&edits).unwrap();
        assert_eq!(std::fs::read(&list).unwrap(), old);
        drop(tx);
        assert!(!d.join(".git/reftable/tables.list.lock").exists());
        edits.push(RefEdit {
            name: "refs/heads/topic".into(),
            expected: Expected::Missing,
            change: RefChange::Delete,
        });
        assert!(repo.refs().prepare(&edits).is_err());
        assert_eq!(std::fs::read(&list).unwrap(), old);
        edits.pop();
        repo.refs().prepare(&edits).unwrap().commit().unwrap();
        repo.refs()
            .delete_if("refs/heads/r55", &Expected::from(head))
            .unwrap();
        assert!(!c.git(&d, &["show-ref", "--verify", "refs/heads/r55"]).ok());
        assert_eq!(c.git_ok(&d, &["show-ref"]).lines().count(), 256);
        c.same(&d, &d, &["show-ref"]);
        c.git_ok(&d, &["fsck", "--strict"]);
        c.git_ok(&d, &["pack-refs", "--all"]);
        c.same(&d, &d, &["show-ref"]);
        c.same(&d, &d, &["reflog"]);
    }
}

#[test]
fn clone_and_push_reftable() {
    let Some(c) = context("table-transfer") else {
        return;
    };
    let src = c.fixture();
    let d = c.dir("bare");
    c.pure_ok(
        &d,
        &[
            "clone",
            "-q",
            "--bare",
            "--ref-format=reftable",
            src.to_str().unwrap(),
            ".",
        ],
    );
    assert_eq!(
        c.pure_ok(&d, &["rev-parse", "--show-ref-format"]),
        "reftable\n"
    );
    c.pure_ok(
        src,
        &[
            "push",
            "--atomic",
            d.to_str().unwrap(),
            "main:new-one",
            "main:new-two",
        ],
    );
    c.git_ok(
        &d,
        &[
            "show-ref",
            "--verify",
            "refs/heads/new-one",
            "refs/heads/new-two",
        ],
    );
    c.pure_ok(src, &["push", d.to_str().unwrap(), ":new-one"]);
    assert!(
        !c.git(&d, &["show-ref", "--verify", "refs/heads/new-one"])
            .ok()
    );
    c.same(&d, &d, &["show-ref"]);
    c.git_ok(&d, &["fsck", "--strict"]);
}

#[test]
fn stash_relinks_and_expires_table_records() {
    let Some(c) = context("table-stash") else {
        return;
    };
    let d = c.dir("stash");
    c.git_ok(&d, &["init", "-q", "-b", "main", "--ref-format=reftable"]);
    write(&d, "a", "base\n");
    c.git_ok(&d, &["add", "a"]);
    c.git_ok(&d, &["commit", "-qm", "base"]);
    for text in ["one", "two", "three"] {
        write(&d, "a", text);
        c.pure_ok(&d, &["stash", "push", "-m", text]);
        c.same(&d, &d, &["stash", "list"]);
    }
    c.pure_ok(&d, &["stash", "drop", "stash@{1}"]);
    c.same(&d, &d, &["stash", "list"]);
    assert_eq!(c.git_ok(&d, &["show", "stash@{1}:a"]), "one");
    c.pure_ok(&d, &["pack-refs", "--all"]);
    c.git_ok(&d, &["stash", "pop", "-q"]);
    assert_eq!(std::fs::read(d.join("a")).unwrap(), b"three");
    c.same(&d, &d, &["stash", "list"]);
    c.pure_ok(&d, &["stash", "clear"]);
    assert!(c.git_ok(&d, &["stash", "list"]).is_empty());
    assert!(!c.git_ok(&d, &["reflog"]).is_empty());
    c.pure_ok(
        &d,
        &["reflog", "expire", "--dry-run", "--expire=now", "--all"],
    );
    assert!(!c.git_ok(&d, &["reflog"]).is_empty());
    c.pure_ok(&d, &["reflog", "expire", "--expire=now", "--all"]);
    assert!(c.git_ok(&d, &["reflog"]).is_empty());
    c.git_ok(&d, &["fsck", "--strict"]);
}
