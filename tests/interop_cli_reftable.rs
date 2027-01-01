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
        for line in before.lines() {
            let (id, name) = line.split_once(' ').unwrap();
            if !name.ends_with("^{}") {
                assert_eq!(repo.refs().resolve(name).unwrap().to_hex(), id);
            }
        }
        assert!(repo.refs().resolve("refs/heads/branch55").is_err());
        let logs = repo.refs().table_logs().unwrap();
        assert_eq!(logs["HEAD"].iter().filter(|&&b| b == b'\n').count(), 1);
        for name in [
            "HEAD",
            "refs/heads/branch0",
            "refs/heads/branch1499",
            "refs/heads/branch999",
            "refs/heads/branch55",
            "refs/heads/main",
            "refs/zzzz",
        ] {
            assert_eq!(
                repo.refs().table_log(name).unwrap().as_ref(),
                logs.get(name),
                "{name}"
            );
        }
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
        assert!(matches!(
            repo.refs().lookup("refs/heads/r55"),
            Err(puregit::Error::NotFound(_))
        ));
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

#[test]
fn seek_through_multiple_levels_of_unaligned_blocks() {
    let Some(c) = context("table-index") else {
        return;
    };
    let d = c.dir("large");
    c.git_ok(&d, &["init", "-q", "-b", "main", "--ref-format=reftable"]);
    c.git_ok(&d, &["commit", "-qm", "base", "--allow-empty"]);
    let repo = puregit::Repository::open(&d).unwrap();
    let id = repo.head_id().unwrap();
    let edits: Vec<_> = (0..2400)
        .map(|n| RefEdit {
            name: format!("refs/heads/b{n:05}-{}", "w".repeat(180)),
            expected: Expected::Missing,
            change: RefChange::Set(Reference::Direct(id)),
        })
        .collect();
    repo.refs().prepare(&edits).unwrap().commit().unwrap();
    let stack = d.join(".git/reftable");
    let list = std::fs::read_to_string(stack.join("tables.list")).unwrap();
    let table = std::fs::read(stack.join(list.lines().last().unwrap())).unwrap();
    let footer = &table[table.len() - 68..];
    let root = u64::from_be_bytes(footer[24..32].try_into().unwrap()) as usize;
    assert_eq!(table[root], b'i');
    // The first index is followed by at least one higher level.
    let mut pos = 0;
    while table[pos + if pos == 0 { 24 } else { 0 }] == b'r' {
        let at = if pos == 0 { 24 } else { pos };
        pos += u32::from_be_bytes([0, table[at + 1], table[at + 2], table[at + 3]]) as usize;
    }
    assert_eq!(table[pos], b'i');
    assert!(pos < root);
    for n in [0, 16, 19, 361, 1007, 2198, 2399] {
        let key = &edits[n].name;
        assert_eq!(repo.refs().resolve(key).unwrap(), id);
        assert_eq!(
            c.git_ok(&d, &["rev-parse", "--verify", key]),
            format!("{id}\n")
        );
        assert!(repo.refs().lookup(&format!("{key}z")).is_err());
    }
    c.git_ok(&d, &["fsck", "--strict"]);
    c.git_ok(&d, &["pack-refs", "--all"]);
    for n in (0..2400).step_by(37) {
        assert_eq!(repo.refs().resolve(&edits[n].name).unwrap(), id);
    }
}

#[test]
fn automatic_compaction_keeps_large_base_and_hides_deleted_records() {
    let Some(c) = context("table-auto") else {
        return;
    };
    let d = c.dir("auto");
    c.git_ok(&d, &["init", "-q", "-b", "main", "--ref-format=reftable"]);
    c.git_ok(&d, &["commit", "-qm", "base", "--allow-empty"]);
    let repo = puregit::Repository::open(&d).unwrap();
    let head = repo.head_id().unwrap();
    let refs = repo.refs();
    let edits: Vec<_> = (0..1000)
        .map(|n| RefEdit {
            name: format!("refs/heads/b{n:05}"),
            expected: Expected::Missing,
            change: RefChange::Set(Reference::Direct(head)),
        })
        .collect();
    refs.prepare(&edits).unwrap().commit().unwrap();
    c.pure_ok(&d, &["pack-refs", "--all"]);
    let dir = d.join(".git/reftable");
    let read_list = || std::fs::read_to_string(dir.join("tables.list")).unwrap();
    let base = read_list();
    assert_eq!(base.lines().count(), 1);
    refs.delete_if(&edits[4].name, &Expected::from(head))
        .unwrap();
    c.pure_ok(&d, &["reflog", "expire", "--expire=now", "--all"]);
    for _ in read_list().lines().count()..7 {
        refs.update("refs/heads/new", &Reference::Direct(head))
            .unwrap();
    }
    let before = read_list();
    assert_eq!(before.lines().count(), 7);
    let tx = refs
        .prepare(&[RefEdit {
            name: "refs/heads/abort".into(),
            expected: Expected::Missing,
            change: RefChange::Set(Reference::Direct(head)),
        }])
        .unwrap();
    assert_eq!(read_list(), before);
    drop(tx);
    assert_eq!(read_list(), before);
    assert!(refs.lookup("refs/heads/abort").is_err());
    for n in 0..72 {
        refs.update(&format!("refs/heads/s{n:03}"), &Reference::Direct(head))
            .unwrap();
    }
    let after = read_list();
    assert!(after.starts_with(&base));
    assert!(after.lines().count() < 12, "{after}");
    assert!(refs.lookup(&edits[4].name).is_err());
    assert!(!c.git(&d, &["rev-parse", "--verify", &edits[4].name]).ok());
    assert!(c.git_ok(&d, &["reflog"]).is_empty());
    assert_eq!(c.git_ok(&d, &["show-ref"]).lines().count(), 1073);
    c.same(&d, &d, &["show-ref"]);
    c.git_ok(&d, &["fsck", "--strict"]);
    c.pure_ok(&d, &["pack-refs", "--all"]);
    assert_eq!(read_list().lines().count(), 1);
    assert!(refs.lookup(&edits[4].name).is_err());
    assert!(c.git_ok(&d, &["reflog"]).is_empty());
    c.git_ok(&d, &["fsck", "--strict"]);
}

#[test]
fn linked_worktrees_use_private_stacks_and_stage_shared_edits_together() {
    let Some(c) = context("linked-table") else {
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
        c.git_ok(&d, &["commit", "--allow-empty", "-qm", "first"]);
        let ours = c.root().join(format!("ours-{format}"));
        let theirs = c.root().join(format!("git-{format}"));
        c.pure_ok(
            &d,
            &["worktree", "add", "-b", "topic", ours.to_str().unwrap()],
        );
        c.git_ok(
            &d,
            &["worktree", "add", "--detach", theirs.to_str().unwrap()],
        );
        c.pure_ok(&ours, &["commit", "-qm", "second", "--allow-empty"]);
        c.same(&ours, &ours, &["rev-parse", "HEAD"]);
        c.same(&ours, &ours, &["symbolic-ref", "HEAD"]);
        c.same(&theirs, &theirs, &["rev-parse", "HEAD"]);
        let main = puregit::Repository::open(&d).unwrap();
        let repo = puregit::Repository::open(&ours).unwrap();
        let first = main.head_id().unwrap();
        let second = repo.head_id().unwrap();
        assert_ne!(first, second);
        assert_eq!(repo.refs().resolve("main-worktree/HEAD").unwrap(), first);
        let other = format!("worktrees/git-{format}/HEAD");
        assert_eq!(repo.refs().resolve(&other).unwrap(), first);
        assert_eq!(
            main.refs()
                .resolve(&format!("worktrees/ours-{format}/HEAD"))
                .unwrap(),
            second
        );
        let set = |name: &str, expected| RefEdit {
            name: name.into(),
            expected,
            change: RefChange::Set(Reference::Direct(second)),
        };
        let private = "refs/worktree/local";
        let shared = "refs/heads/shared";
        let mut edits = [
            set(shared, Expected::Missing),
            set(private, Expected::Missing),
            set(&other, Expected::Missing),
        ];
        let list = |base: &std::path::Path| base.join("reftable/tables.list");
        let paths = [
            list(main.git_dir()),
            list(repo.git_dir()),
            list(puregit::Repository::open(&theirs).unwrap().git_dir()),
        ];
        let before = paths.each_ref().map(|p| std::fs::read(p).unwrap());
        let unchanged = || {
            for (path, old) in paths.iter().zip(&before) {
                assert_eq!(&std::fs::read(path).unwrap(), old);
                assert!(!path.with_extension("list.lock").exists());
            }
        };
        assert!(repo.refs().prepare(&edits).is_err());
        unchanged();
        edits[2].expected = first.into();
        let tx = repo.refs().prepare(&edits).unwrap();
        for path in &paths {
            assert!(path.with_extension("list.lock").is_file());
        }
        drop(tx);
        unchanged();
        let alias = format!("worktrees/ours-{format}/{private}");
        assert!(
            repo.refs()
                .prepare(&[set(private, Expected::Any), set(&alias, Expected::Any)])
                .is_err()
        );
        unchanged();
        repo.refs().prepare(&edits).unwrap().commit().unwrap();
        assert_eq!(main.refs().resolve(shared).unwrap(), second);
        assert_eq!(main.refs().resolve(&alias).unwrap(), second);
        let theirs_repo = puregit::Repository::open(&theirs).unwrap();
        let log = theirs_repo.refs().table_log("HEAD").unwrap();
        assert!(log.is_some());
        assert_eq!(main.refs().table_log(&other).unwrap(), log);
        c.pure_ok(
            &d,
            &[
                "update-ref",
                "--no-deref",
                "-m",
                "move linked",
                &other,
                &first.to_hex(),
                &second.to_hex(),
            ],
        );
        assert_eq!(
            c.git_ok(&theirs, &["rev-parse", "HEAD"]).trim(),
            first.to_hex()
        );
        assert!(c.git_ok(&theirs, &["reflog"]).contains("move linked"));
        c.git_ok(&theirs, &["update-ref", "HEAD", &second.to_hex()]);
        assert!(main.refs().lookup(private).is_err());
        c.pure_ok(&ours, &["pack-refs", "--all"]);
        for dir in [&ours, &theirs, &d] {
            c.same(dir, dir, &["rev-parse", "HEAD"]);
            c.same(dir, dir, &["show-ref"]);
        }
        assert_eq!(
            c.git_ok(&theirs, &["rev-parse", "HEAD"]).trim(),
            second.to_hex()
        );
        assert_eq!(
            c.git_ok(&ours, &["rev-parse", private]).trim(),
            second.to_hex()
        );
        c.git_ok(&d, &["fsck", "--strict"]);
    }
}

#[test]
fn migrate_refs_round_trip_preserves_names_and_logs() {
    let Some(c) = context("migrate") else { return };
    for format in ["sha1", "sha256"] {
        let d = c.dir(format);
        c.git_ok(
            &d,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--ref-format=files",
                &format!("--object-format={format}"),
            ],
        );
        c.git_ok(&d, &["commit", "--allow-empty", "-qm", "first"]);
        c.git_ok(&d, &["tag", "-am", "v1", "v1"]);
        c.git_ok(&d, &["pack-refs", "--all"]);
        c.git_ok(&d, &["commit", "--allow-empty", "-qm", "second"]);
        c.git_ok(
            &d,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/heads/main",
            ],
        );
        c.git_ok(&d, &["update-ref", "ORIG_HEAD", "HEAD^"]);
        c.git_ok(&d, &["checkout", "--detach", "-q"]);
        let gd = d.join(".git");
        let fetch = b"unrelated fetch data\n";
        std::fs::write(gd.join("FETCH_HEAD"), fetch).unwrap();
        let cfg = gd.join("config");
        let mut config = std::fs::read(&cfg).unwrap();
        config.extend_from_slice(b"\n# retain my comment\n[custom]\n\toption = value\n");
        std::fs::write(&cfg, &config).unwrap();
        let before = c.git_ok(&d, &["show-ref", "--head", "-d"]);
        let log = |key| c.git_ok(&d, &["reflog", "show", "--format=%H %gs", key]);
        let history = [log("HEAD"), log("main")];
        let old = c.git_ok(&d, &["rev-parse", "ORIG_HEAD"]);
        let dry = c.pure_ok(
            &d,
            &["refs", "migrate", "--dry-run", "--ref-format=reftable"],
        );
        let stage = dry.split('\'').nth(1).unwrap();
        assert!(
            d.join(stage).join("reftable/tables.list").is_file(),
            "{dry}"
        );
        assert_eq!(std::fs::read(&cfg).unwrap(), config);
        for target in ["reftable", "files"] {
            c.pure_ok(&d, &["refs", "migrate", "--ref-format", target]);
            assert_eq!(
                c.git_ok(&d, &["rev-parse", "--show-ref-format"]).trim(),
                target
            );
            assert_eq!(c.git_ok(&d, &["show-ref", "--head", "-d"]), before);
            assert_eq!([log("HEAD"), log("main")], history);
            assert_eq!(c.git_ok(&d, &["rev-parse", "ORIG_HEAD"]), old);
            assert_eq!(
                c.git_ok(&d, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
                "refs/heads/main\n"
            );
            assert_eq!(std::fs::read(gd.join("FETCH_HEAD")).unwrap(), fetch);
            assert!(
                std::fs::read_to_string(&cfg)
                    .unwrap()
                    .contains("# retain my comment")
            );
            c.git_ok(&d, &["fsck", "--strict"]);
            c.same(&d, &d, &["show-ref"]);
            assert!(!gd.join("config.lock").exists());
            assert!(!gd.join("HEAD.lock").exists());
        }
        c.pure_ok(
            &d,
            &["refs", "migrate", "--ref-format=reftable", "--no-reflog"],
        );
        assert_eq!(log("HEAD"), "");
        c.git_ok(&d, &["commit", "--allow-empty", "-qm", "after migration"]);
        c.same(&d, &d, &["reflog"]);
    }
}

#[test]
fn migration_rejects_busy_or_unexpected_storage() {
    let Some(c) = context("migrate-busy") else {
        return;
    };
    let d = c.dir("migrate");
    c.git_ok(&d, &["init", "-q", "-b", "main", "--ref-format=files"]);
    let gd = d.join(".git");
    let config = std::fs::read(gd.join("config")).unwrap();
    let migrate = ["refs", "migrate", "--ref-format=reftable"];
    for path in [
        "HEAD.lock",
        "packed-refs.lock",
        "refs/heads/in-progress.lock",
        "config.lock",
        "refs/foreign",
    ] {
        let file = gd.join(path);
        std::fs::write(&file, b"do not replace").unwrap();
        assert!(!c.pure(&d, &migrate).ok(), "{path}");
        assert_eq!(std::fs::read(&file).unwrap(), b"do not replace");
        assert_eq!(std::fs::read(gd.join("config")).unwrap(), config);
        assert!(!gd.join("reftable").exists());
        std::fs::remove_file(file).unwrap();
    }
    c.pure_ok(&d, &migrate);
    assert_eq!(c.git_ok(&d, &["symbolic-ref", "HEAD"]), "refs/heads/main\n");
    c.git_ok(&d, &["commit", "--allow-empty", "-qm", "unborn migration"]);
    let extra = gd.join("reftable/other");
    std::fs::write(&extra, b"private").unwrap();
    assert!(!c.pure(&d, &["refs", "migrate", "--ref-format=files"]).ok());
    assert_eq!(std::fs::read(&extra).unwrap(), b"private");
    std::fs::remove_file(extra).unwrap();
    let linked = c.root().join("linked");
    c.git_ok(
        &d,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    assert!(!c.pure(&d, &["refs", "migrate", "--ref-format=files"]).ok());
    c.same(&d, &d, &["rev-parse", "HEAD"]);
}

#[test]
fn migrate_git_written_tables_with_many_logs_and_an_older_branch_tip() {
    let Some(c) = context("table-migration") else {
        return;
    };
    let d = c.dir("table");
    c.git_ok(&d, &["init", "-q", "-b", "main", "--ref-format=reftable"]);
    c.git_ok(&d, &["commit", "-qm", "create", "--allow-empty"]);
    let commands: String = (0..250)
        .map(|n| format!("create refs/heads/b{n} HEAD\n"))
        .collect();
    let out = c.run_full(
        Tool::Git,
        &d,
        &["update-ref", "--stdin", "-m", "add branches"],
        Some(commands.as_bytes()),
        &[],
    );
    assert!(out.ok(), "{}", out.err());
    c.git_ok(&d, &["commit", "-qm", "advance", "--allow-empty"]);
    c.git_ok(&d, &["pack-refs", "--all"]);
    let before = c.git_ok(&d, &["show-ref", "--head"]);
    let logs = puregit::Repository::open(&d)
        .unwrap()
        .refs()
        .table_logs()
        .unwrap();
    assert!(logs.len() >= 250);
    for target in ["files", "reftable"] {
        c.pure_ok(&d, &["refs", "migrate", "--ref-format", target]);
        c.pure_ok(&d, &["refs", "exists", "HEAD"]);
        assert_eq!(
            c.pure(&d, &["refs", "exists", "refs/heads/missing"]).code,
            2
        );
        assert_eq!(c.git_ok(&d, &["show-ref", "--head"]), before);
        c.git_ok(&d, &["fsck", "--strict"]);
        c.same(&d, &d, &["reflog"]);
        if target == "files" {
            for (name, data) in &logs {
                assert_eq!(
                    &std::fs::read(d.join(".git/logs").join(name)).unwrap(),
                    data
                );
            }
        } else {
            assert_eq!(
                puregit::Repository::open(&d)
                    .unwrap()
                    .refs()
                    .table_logs()
                    .unwrap(),
                logs
            );
        }
    }
}

#[test]
fn reflog_index_spans_compressed_blocks_and_honors_tombstones() {
    let Some(c) = context("log-index") else {
        return;
    };
    let d = c.dir("log-index");
    c.git_ok(&d, &["init", "-q", "-b", "main", "--ref-format=files"]);
    c.git_ok(&d, &["commit", "-qm", "start", "--allow-empty"]);
    let log = d.join(".git/logs/refs/heads/main");
    let line = std::fs::read(&log).unwrap();
    let long = line.repeat(700);
    std::fs::write(&log, &long).unwrap();
    c.pure_ok(&d, &["refs", "migrate", "--ref-format=reftable"]);
    let repo = puregit::Repository::open(&d).unwrap();
    let key = "refs/heads/main";
    assert_eq!(repo.refs().table_log(key).unwrap().unwrap(), long);
    assert!(repo.refs().table_log("refs/heads/mai").unwrap().is_none());
    assert!(repo.refs().table_log("refs/heads/main2").unwrap().is_none());
    assert_eq!(repo.reflog_expire(key, i64::MAX).unwrap(), 700);
    assert!(repo.refs().table_log(key).unwrap().is_none());
    let id = repo.head_id().unwrap();
    repo.write_reflog_only(key, &id, &id, "new record");
    let only = repo.refs().table_log(key).unwrap().unwrap();
    assert!(only.ends_with(b"\tnew record\n"));
    assert_eq!(only, repo.refs().table_logs().unwrap()[key]);
    c.git_ok(&d, &["fsck", "--strict"]);
    assert_eq!(
        c.git_ok(&d, &["reflog", "show", "--format=%gs", "main"]),
        "new record\n"
    );
}
