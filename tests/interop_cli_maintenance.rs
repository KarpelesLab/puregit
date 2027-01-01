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
    // Packs are immutable. Replace the fixture with a damaged copy.
    fs::remove_file(&pack).unwrap();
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

#[test]
fn cruft_timestamps_survive_git_and_puregit_repacking() {
    use puregit::pack::{PackIndex, mtimes};
    use std::time::{Duration, UNIX_EPOCH};
    let Some(c) = Ctx::new("cruft") else { return };
    for algo in ["sha1", "sha256"] {
        let p = c.dir(algo);
        c.git_init(&p, &[&format!("--object-format={algo}")]);
        write(&p, "a", "reachable");
        c.git_ok(&p, &["add", "a"]);
        c.git_ok(&p, &["commit", "-qm", "reachable"]);
        let mut expected = std::collections::BTreeMap::new();
        for (data, seconds) in [("older", 946_684_800u32), ("newer", 1_609_459_200)] {
            let o = c.run_full(
                Tool::Git,
                &p,
                &["hash-object", "-w", "--stdin"],
                Some(data.as_bytes()),
                &[],
            );
            let id = o.out().trim().to_owned();
            let path = p.join(".git/objects").join(&id[..2]).join(&id[2..]);
            // Git may have created the loose object read-only.
            let bytes = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            fs::write(&path, bytes).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(seconds.into()))
                .unwrap();
            expected.insert(id, seconds);
        }
        let check = || {
            let pack = packs(&p)
                .into_iter()
                .find(|path| path.with_extension("mtimes").exists())
                .unwrap();
            let algo = puregit::Repository::open(&p).unwrap().algo();
            let hash = puregit::ObjectId::from_hex(
                algo,
                &pack.file_stem().unwrap().to_str().unwrap()[5..],
            )
            .unwrap();
            let idx =
                PackIndex::parse(algo, &fs::read(pack.with_extension("idx")).unwrap()).unwrap();
            let times = mtimes::parse(
                &fs::read(pack.with_extension("mtimes")).unwrap(),
                hash,
                idx.len(),
            )
            .unwrap();
            let actual = times
                .into_iter()
                .enumerate()
                .map(|(row, t)| (idx.id_at(row).unwrap().to_hex(), t))
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(actual, expected);
            c.git_ok(&p, &["verify-pack", pack.to_str().unwrap()]);
        };
        c.pure_ok(&p, &["repack", "--cruft", "-d"]);
        check();
        c.git_ok(&p, &["repack", "--cruft", "-d"]);
        check();
        c.pure_ok(&p, &["gc", "--cruft", "--no-prune"]);
        check();
        c.pure_ok(
            &p,
            &["repack", "--cruft", "-d", "--cruft-expiration=@1262304000"],
        );
        for (id, t) in &expected {
            assert_eq!(c.git(&p, &["cat-file", "-e", id]).ok(), *t > 1_262_304_000);
        }
        c.git_ok(&p, &["gc", "--prune=now"]);
        c.fsck_clean(&p);
    }
}

#[test]
fn corrupted_cruft_metadata_stops_expiration() {
    let Some(c) = Ctx::new("bad-mtimes") else {
        return;
    };
    let p = c.copy("p");
    let id = c
        .run_full(
            Tool::Git,
            &p,
            &["hash-object", "-w", "--stdin"],
            Some(b"saved"),
            &[],
        )
        .out();
    c.pure_ok(&p, &["gc", "--cruft", "--no-prune"]);
    let path = packs(&p)
        .into_iter()
        .map(|p| p.with_extension("mtimes"))
        .find(|p| p.exists())
        .unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[12] ^= 1;
    fs::write(&path, &bytes).unwrap();
    assert!(!c.pure(&p, &["gc", "--prune=now"]).ok());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    c.git_ok(&p, &["cat-file", "-e", id.trim()]);
}

#[test]
fn incremental_multi_pack_index_and_gc() {
    let Some(c) = Ctx::new("incremental-midx") else {
        return;
    };
    let p = c.copy("p");
    let dest = ".git/objects/pack/pack";
    let chain = p.join(".git/objects/pack/multi-pack-index.d/multi-pack-index-chain");
    let pack = || {
        c.git_ok(&p, &["pack-objects", "--all", dest]);
    };
    pack();
    c.pure_ok(&p, &["multi-pack-index", "write"]);
    c.git_ok(&p, &["multi-pack-index", "verify"]);
    // Older Git versions have no incremental reader.
    let help = c.git(&p, &["multi-pack-index", "write", "-h"]);
    let supports_split =
        help.out().contains("--incremental") || help.err().contains("--incremental");
    let mut previous = String::new();
    for i in 1..=3 {
        if i > 1 {
            write(&p, "a.txt", &format!("{i}"));
            c.git_ok(&p, &["commit", "-qam", "next"]);
            pack();
        }
        if i == 3 && supports_split {
            c.git_ok(&p, &["multi-pack-index", "write", "--incremental"]);
        } else {
            c.pure_ok(&p, &["multi-pack-index", "write", "--incremental"]);
        }
        c.pure_ok(&p, &["multi-pack-index", "verify"]);
        let manifest = fs::read_to_string(&chain).unwrap();
        assert!(manifest.starts_with(&previous));
        assert_eq!(manifest.lines().count(), i);
        previous = manifest;
        if supports_split {
            c.git_ok(&p, &["multi-pack-index", "verify", "--no-progress"]);
        }
    }
    let layers = puregit::Repository::open(&p)
        .unwrap()
        .multi_pack_indexes()
        .unwrap();
    let ids = c.git_ok(&p, &["rev-list", "--objects", "--no-object-names", "--all"]);
    assert_eq!(
        ids.lines().count(),
        layers.iter().map(|m| m.len()).sum::<usize>()
    );
    let lock = p.join(".git/objects/pack/multi-pack-index.lock");
    fs::write(&lock, b"other writer").unwrap();
    let before = packs(&p);
    assert!(!c.pure(&p, &["gc"]).ok());
    assert!(before.iter().all(|p| p.exists()));
    assert_eq!(fs::read_to_string(&chain).unwrap(), previous);
    assert_eq!(fs::read(&lock).unwrap(), b"other writer");
    fs::remove_file(&lock).unwrap();
    c.pure_ok(&p, &["gc"]);
    assert_eq!(fs::read_to_string(&chain).unwrap().lines().count(), 1);
    c.pure_ok(&p, &["multi-pack-index", "verify"]);
    if supports_split {
        c.git_ok(&p, &["multi-pack-index", "verify"]);
    }
    fs::write(&chain, b"bogus\n").unwrap();
    assert!(!c.pure(&p, &["multi-pack-index", "verify"]).ok());
    assert!(
        !c.pure(&p, &["multi-pack-index", "write", "--incremental"])
            .ok()
    );
    c.pure_ok(&p, &["multi-pack-index", "write"]);
    assert!(!chain.exists());
    c.git_ok(&p, &["multi-pack-index", "verify"]);
    c.fsck_clean(&p);
}

#[test]
fn split_commit_graph_interchange() {
    let Some(c) = Ctx::new("split-commit-graph") else {
        return;
    };
    for algo in ["sha1", "sha256"] {
        let p = &c.dir(algo);
        c.git_ok(p, &["init", "-q", &format!("--object-format={algo}")]);
        let commit = |msg: &str, date: &str| {
            write(p, "f", msg);
            c.git_ok(p, &["add", "f"]);
            c.git_ok_env(p, &["commit", "-m", msg], &[("GIT_COMMITTER_DATE", date)]);
        };
        commit("first", "@4000000000 +0000");
        commit("clock skew", "@1200000000 +0000");
        c.pure_ok(p, &["commit-graph", "write", "--reachable"]);
        c.same(p, p, &["commit-graph", "verify", "--no-progress"]);
        c.git_ok(p, &["commit-graph", "verify", "--no-progress"]);
        let graph = || {
            puregit::repository::Repository::open(p)
                .unwrap()
                .commit_graph()
                .unwrap()
                .unwrap()
        };
        let first = graph();
        assert_eq!(first.len(), 2);
        let pos = first
            .position_of(
                &puregit::repository::Repository::open(p)
                    .unwrap()
                    .head_id()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(first.corrected_date_at(pos), Some(4_000_000_001));
        let split = &[
            "commit-graph",
            "write",
            "--split=no-merge",
            "--reachable",
            "--no-progress",
        ];
        commit("third", "@1700000000 +0000");
        c.pure_ok(p, split);
        assert_eq!(graph().checksums().len(), 2);
        c.git_ok(p, &["commit-graph", "verify", "--no-progress"]);
        commit("fourth", "@1700000001 +0000");
        c.git_ok(p, split);
        c.pure_ok(p, &["commit-graph", "verify"]);
        assert_eq!(graph().checksums().len(), 3);
        commit("fifth", "@1700000002 +0000");
        c.pure_ok(p, split);
        assert_eq!(graph().checksums().len(), 4);
        c.git_ok(p, &["commit-graph", "verify", "--no-progress"]);
        c.same(p, p, &["log", "--oneline", "HEAD~2..HEAD"]);
        c.pure_ok(
            p,
            &["commit-graph", "write", "--split=replace", "--reachable"],
        );
        assert_eq!(graph().checksums().len(), 1);
        c.git_ok(p, &["commit-graph", "verify", "--no-progress"]);
        c.pure_ok(p, &["commit-graph", "write", "--append", "--reachable"]);
        assert!(
            !p.join(".git/objects/info/commit-graphs/commit-graph-chain")
                .exists()
        );
        c.git_ok(p, &["commit-graph", "verify", "--no-progress"]);
    }
}

#[test]
fn graph_append_and_invalid_cache() {
    let Some(c) = Ctx::new("commit-graph-input") else {
        return;
    };
    let p = &c.copy("data");
    let id = c.git_ok(p, &["rev-parse", "HEAD~2"]);
    let args = &["commit-graph", "write", "--stdin-commits"];
    assert!(
        c.run_full(Tool::Pure, p, args, Some(id.as_bytes()), &[])
            .ok()
    );
    c.git_ok(p, &["commit-graph", "verify", "--no-progress"]);
    let path = p.join(".git/objects/info/commit-graph");
    let bytes = fs::read(&path).unwrap();
    let graph =
        puregit::commit_graph::CommitGraph::parse(puregit::oid::HashAlgo::Sha1, &bytes).unwrap();
    assert_eq!(graph.len(), 2);
    c.pure_ok(p, &["commit-graph", "write", "--append"]);
    let mut bytes = fs::read(&path).unwrap();
    bytes[10] ^= 1;
    fs::write(path, bytes).unwrap();
    assert!(!c.pure(p, &["commit-graph", "verify"]).ok());
    c.same(p, p, &["log", "--oneline", "HEAD~2..HEAD"]);
}

#[test]
fn revision_counts_from_graph_and_newer_tips() {
    let Some(c) = Ctx::new("graph-counts") else {
        return;
    };
    let p = &c.copy("counts");
    c.git_ok(p, &["commit-graph", "write", "--reachable", "--split"]);
    for _ in 0..2 {
        for args in [
            &["rev-list", "--count", "HEAD"][..],
            &["rev-list", "--count", "--merges", "--all"],
            &["rev-list", "--count", "--first-parent", "HEAD"],
            &["rev-list", "--count", "--left-right", "feature...v2"],
            &["rev-list", "--count", "--right-only", "feature...v2"],
            &["rev-list", "--count", "--since=@1700000300", "main"],
            &[
                "rev-list",
                "--count",
                "--since-as-filter=@1700000300",
                "main",
            ],
            &["rev-list", "--count", "feature..main"],
            &["log", "--oneline", "v1..HEAD"],
        ] {
            c.same(p, p, args);
        }
        c.git_ok(p, &["commit", "--allow-empty", "-m", "after graph"]);
    }
}

fn graph_chunk<'a>(graph: &'a [u8], key: &[u8]) -> &'a [u8] {
    let at = |pos: usize| u64::from_be_bytes(graph[pos..pos + 8].try_into().unwrap()) as usize;
    for i in 0..graph[6] as usize {
        let n = 8 + 12 * i;
        if &graph[n..n + 4] == key {
            return &graph[at(n + 4)..at(n + 16)];
        }
    }
    panic!("missing graph chunk {key:?}");
}

#[test]
fn changed_paths_bloom_filters() {
    let Some(c) = Ctx::new("bloom") else { return };
    let p = &c.copy("paths");
    for file in [
        "a",
        "b",
        "c",
        "dir/with space",
        "dir/ñ/日本",
        "αβγ",
        "foo/bar/baz",
    ] {
        write(p, file, "content\n");
        c.git_ok(p, &["add", file]);
        c.git_ok(p, &["commit", "-m", file]);
    }
    c.git_ok(p, &["commit", "--allow-empty", "-m", "unchanged"]);
    let file = p.join(".git/objects/info/commit-graph");
    let check = || {
        for path in [
            "a",
            "b",
            "dir",
            "dir/",
            "dir/with space",
            "dir/ñ/日本",
            "foo",
            "foo/bar",
            "foo/bar/baz",
            "αβγ",
            "f.txt",
            "*.txt",
            ":(icase)DIR",
            ":!dir",
        ] {
            c.same(p, p, &["log", "--oneline", "--", path]);
            c.same(p, p, &["rev-list", "--count", "HEAD", "--", path]);
        }
    };
    for version in ["1", "2"] {
        c.git_ok(p, &["config", "commitGraph.changedPathsVersion", version]);
        let args = &[
            "commit-graph",
            "write",
            "--reachable",
            "--changed-paths",
            "--no-progress",
        ];
        c.git_ok(p, args);
        check();
        let g = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        c.pure_ok(p, args);
        let data = fs::read(&file).unwrap();
        c.git_ok(p, &["commit-graph", "verify", "--no-progress"]);
        assert_eq!(graph_chunk(&g, b"BIDX"), graph_chunk(&data, b"BIDX"));
        if graph_chunk(&g, b"BDAT")[3] == version.as_bytes()[0] - b'0' {
            assert_eq!(graph_chunk(&g, b"BDAT"), graph_chunk(&data, b"BDAT"));
        }
        check();
        fs::remove_file(&file).unwrap();
    }
}
