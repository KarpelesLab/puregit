//! Interoperability and preservation of work during maintenance.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::fs;
use std::path::{Path, PathBuf};
use support::{Ctx, Tool, write};

fn packs(p: &Path) -> Vec<PathBuf> {
    fs::read_dir(p.join(".git/objects/pack"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|s| s == "pack"))
        .collect()
}

#[test]
fn pack_refs_preserves_peeled_tags_symrefs_and_worktree_refs() {
    let Some(c) = Ctx::new("pack-refs") else {
        return;
    };
    let (g, p) = c.pair("refs");
    for dir in [&g, &p] {
        c.git_ok(
            dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/heads/main",
            ],
        );
        c.git_ok(dir, &["update-ref", "refs/worktree/test", "HEAD"]);
    }
    for args in [&["pack-refs", "--no-prune"][..], &["pack-refs", "--all"]] {
        c.same(&g, &p, args);
        assert_eq!(
            c.git_ok(&g, &["show-ref", "-d"]),
            c.git_ok(&p, &["show-ref", "-d"])
        );
        assert_eq!(
            g.join(".git/refs/heads/main").exists(),
            p.join(".git/refs/heads/main").exists()
        );
        assert!(p.join(".git/refs/remotes/origin/HEAD").exists());
        assert!(p.join(".git/refs/worktree/test").exists());
        c.fsck_clean(&p);
    }
    c.same(&g, &p, &["log", "--oneline"]);
    let packed = fs::read_to_string(p.join(".git/packed-refs")).unwrap();
    assert!(packed.contains("\n^"));
    assert!(!packed.contains("refs/worktree"));
}

#[test]
fn full_repack_protected_packs_and_auto() {
    let Some(c) = Ctx::new("gc") else { return };
    let p = c.copy("packed");
    c.git_ok(&p, &["repack", "-ad"]);
    let original = packs(&p).pop().unwrap();
    let old = fs::read(&original).unwrap();
    fs::write(original.with_extension("keep"), b"test").unwrap();
    for name in ["one", "two"] {
        write(&p, name, name);
        c.git_ok(&p, &["add", name]);
        c.git_ok(&p, &["commit", "-m", name]);
        c.git_ok(&p, &["repack", "-d"]);
    }
    assert_eq!(packs(&p).len(), 3);
    let head = c.git_ok(&p, &["rev-parse", "HEAD"]);
    c.pure_ok(&p, &["gc", "--auto"]);
    assert_eq!(packs(&p).len(), 3);
    c.git_ok(&p, &["config", "gc.auto", "1"]);
    c.git_ok(&p, &["config", "gc.autoPackLimit", "2"]);
    c.pure_ok(&p, &["gc", "--auto"]);
    assert_eq!(packs(&p).len(), 2);
    assert_eq!(fs::read(&original).unwrap(), old);
    c.fsck_clean(&p);
    fs::remove_file(original.with_extension("keep")).unwrap();
    c.pure_ok(&p, &["repack", "-ad"]);
    assert_eq!(packs(&p).len(), 1);
    c.git_ok(&p, &["verify-pack", packs(&p)[0].to_str().unwrap()]);
    assert_eq!(head, c.git_ok(&p, &["rev-parse", "HEAD"]));
    c.fsck_clean(&p);
}

#[test]
fn grace_and_packed_dangling() {
    let Some(c) = Ctx::new("grace") else { return };
    let p = c.copy("pruned");
    let id = c
        .run_full(
            Tool::Git,
            &p,
            &["hash-object", "-w", "--stdin"],
            Some(b"unattached"),
            &[],
        )
        .out();
    let id = id.trim();
    c.same(&p, &p, &["prune", "-n"]);
    c.git_ok(&p, &["cat-file", "-e", id]);
    c.pure_ok(&p, &["gc"]);
    c.same(&p, &p, &["fsck"]);
    assert!(c.pure_ok(&p, &["fsck"]).contains(id));
    c.pure_ok(&p, &["gc", "--prune=now"]);
    assert!(!c.git(&p, &["cat-file", "-e", id]).ok());
    c.fsck_clean(&p);
}

#[test]
fn gc_keeps_linked_work_and_stops_on_a_damaged_pack() {
    let Some(c) = Ctx::new("gc-wt") else { return };
    let p = c.copy("pruned");
    let wt = c.root().join("linked");
    c.git_ok(
        &p,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    write(&wt, "other", "work in progress");
    c.git_ok(&wt, &["add", "other"]);
    let staged = c.git_ok(&wt, &["rev-parse", ":other"]);
    c.pure_ok(&p, &["gc", "--prune=now"]);
    assert_eq!(
        c.git_ok(&wt, &["cat-file", "-p", staged.trim()]),
        "work in progress"
    );
    c.fsck_clean(&p);
    let pack = packs(&p).pop().unwrap();
    let mut data = fs::read(&pack).unwrap();
    data[16] ^= 1;
    fs::write(&pack, &data).unwrap();
    assert!(!c.pure(&p, &["gc", "--prune=now"]).ok());
    assert_eq!(fs::read(&pack).unwrap(), data);
    assert!(!p.join(".git/gc.pid").exists());
}

#[test]
fn gc_respects_reflog_retention_and_the_stash() {
    let Some(c) = Ctx::new("expire") else { return };
    let p = c.copy("logs");
    c.git_ok(&p, &["config", "gc.reflogExpire", "never"]);
    c.git_ok(&p, &["config", "gc.reflogExpireUnreachable", "never"]);
    let before = fs::read(p.join(".git/logs/HEAD")).unwrap();
    write(&p, "a.txt", "first change");
    c.git_ok(&p, &["stash", "push", "-m", "first"]);
    write(&p, "a.txt", "second change");
    c.git_ok(&p, &["stash", "push", "-m", "second"]);
    let stash = c.git_ok(&p, &["stash", "list"]);
    c.pure_ok(&p, &["gc", "--prune=now"]);
    assert!(
        fs::read(p.join(".git/logs/HEAD"))
            .unwrap()
            .starts_with(&before)
    );
    c.git_ok(&p, &["config", "gc.reflogExpire", "now"]);
    c.pure_ok(&p, &["gc", "--prune=now"]);
    assert_eq!(c.git_ok(&p, &["reflog", "show", "HEAD"]), "");
    assert_eq!(c.git_ok(&p, &["stash", "list"]), stash);
    c.fsck_clean(&p);
}

#[test]
fn gc_matches_reflog_expiration_patterns_and_defaults() {
    let Some(c) = Ctx::new("gc-ref-policy") else {
        return;
    };
    for (i, settings) in [
        vec![],
        vec![
            ("gc.reflogExpire", "never"),
            ("gc.reflogExpireUnreachable", "never"),
            ("gc.refs/heads/tmp/*.reflogExpire", "now"),
        ],
        vec![
            ("gc.reflogExpire", "now"),
            ("gc.refs/heads/tmp/*.reflogExpire", "never"),
            ("gc.refs/heads/tmp/*.reflogExpireUnreachable", "never"),
        ],
        vec![
            ("gc.reflogExpire", "never"),
            ("gc.reflogExpireUnreachable", "now"),
        ],
    ]
    .into_iter()
    .enumerate()
    {
        let (g, p) = c.pair(&format!("gc-policy-{i}"));
        for dir in [&g, &p] {
            c.git_ok(dir, &["branch", "tmp/deep/one", "main"]);
            c.git_ok(
                dir,
                &[
                    "update-ref",
                    "-m",
                    "reset",
                    "refs/heads/tmp/deep/one",
                    "feature",
                ],
            );
            for (key, value) in &settings {
                c.git_ok(dir, &["config", key, value]);
            }
        }
        c.git_ok(&g, &["gc", "-q"]);
        c.pure_ok(&p, &["gc", "-q"]);
        for name in [
            "HEAD",
            "refs/heads/main",
            "refs/heads/feature",
            "refs/heads/tmp/deep/one",
        ] {
            let args = ["reflog", "show", name];
            assert_eq!(
                c.git_ok(&g, &args),
                c.git_ok(&p, &args),
                "{name} with {settings:?}"
            );
        }
        c.fsck_clean(&p);
    }
}

#[test]
fn expire_selected_reflogs_and_dry_run() {
    let Some(c) = Ctx::new("reflog-expire") else {
        return;
    };
    let (g, p) = c.pair("selected");
    for d in [&g, &p] {
        c.git_ok(d, &["config", "gc.reflogExpire", "never"]);
        c.git_ok(d, &["config", "gc.reflogExpireUnreachable", "never"]);
        c.git_ok(d, &["config", "gc.refs/heads/*.reflogExpire", "now"]);
    }
    for args in [
        &["reflog", "expire", "--dry-run", "--expire=now", "--all"][..],
        &["reflog", "expire", "--expire-unreachable=now", "HEAD"],
        &["reflog", "expire", "--expire=now", "main"],
        &["reflog", "expire", "--all"],
    ] {
        c.same(&g, &p, args);
        for name in ["HEAD", "main", "feature"] {
            let args = ["reflog", "show", name];
            assert_eq!(c.git_ok(&g, &args), c.git_ok(&p, &args));
        }
    }
}
