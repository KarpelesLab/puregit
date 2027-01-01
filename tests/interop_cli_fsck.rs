//! Per-message policy, diagnostic compatibility and object recovery.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::{Path, PathBuf};
use support::*;

fn fixture(ctx: &Ctx, name: &str) -> PathBuf {
    let p = ctx.dir(name);
    ctx.git_init(&p, &[]);
    write(&p, "file", "sample\n");
    ctx.git_ok(&p, &["add", "."]);
    ctx.git_ok(&p, &["commit", "-qm", "first"]);
    p
}

fn put(ctx: &Ctx, dir: &Path, kind: &str, bytes: &[u8]) -> String {
    let o = ctx.run_full(
        Tool::Git,
        dir,
        &["hash-object", "--literally", "-w", "-t", kind, "--stdin"],
        Some(bytes),
        &[],
    );
    assert!(o.ok(), "{}", o.err());
    o.out().trim().to_owned()
}

fn compare(ctx: &Ctx, d: &Path, cfg: &[&str], args: &[&str]) {
    let mut cmd = Vec::new();
    for c in cfg {
        cmd.extend(["-c", *c]);
    }
    cmd.extend(["fsck", "--no-progress", "--no-dangling"]);
    cmd.extend_from_slice(args);
    let (a, b) = ctx.same(d, d, &cmd);
    assert_eq!(a.err(), b.err(), "{cmd:?}");
}

#[test]
fn commit_identity_and_tag_severity() {
    let Some(ctx) = Ctx::new("fsck-policy") else {
        return;
    };
    for (key, author) in [
        ("missingEmail", "T 100 +0000"),
        ("badTimezone", "T <t> 100 0000"),
        ("badDate", "T <t> nope +0100"),
        ("zeroPaddedDate", "T <t> 001 +0000"),
        ("missingSpaceBeforeDate", "T <t>100 +0200"),
    ] {
        let p = fixture(&ctx, key);
        let tree = ctx.git_ok(&p, &["rev-parse", "HEAD^{tree}"]);
        let raw = format!(
            "tree {}\nauthor {author}\ncommitter T <t> 100 +0000\n\nbody\n",
            tree.trim()
        );
        let id = put(&ctx, &p, "commit", raw.as_bytes());
        compare(&ctx, &p, &[], &[]);
        for level in ["ignore", "warn", "error"] {
            compare(&ctx, &p, &[&format!("fsck.{key}={level}")], &["--strict"]);
        }
        write(
            &p,
            "skip",
            &format!("# imported history\n  {id}   # a known object\n"),
        );
        compare(&ctx, &p, &["fsck.skipList=skip"], &[]);
        compare(&ctx, &p, &[], &["--connectivity-only"]);
    }
    let p = fixture(&ctx, "tag");
    let oid = ctx.git_ok(&p, &["rev-parse", "HEAD"]);
    let raw = format!(
        "object {}\ntype commit\ntag example\n\nmessage\n",
        oid.trim()
    );
    put(&ctx, &p, "tag", raw.as_bytes());
    compare(&ctx, &p, &[], &[]);
    compare(&ctx, &p, &["fsck.missingTaggerEntry=error"], &[]);
    compare(&ctx, &p, &["fsck.missingTaggerEntry=ignore"], &[]);
}

#[test]
fn tree_diagnostics_and_skip_list() {
    let Some(ctx) = Ctx::new("fsck-trees") else {
        return;
    };
    for (key, names, mode) in [
        ("duplicateEntries", &["a", "a"][..], "100644"),
        ("treeNotSorted", &["z", "b"], "100644"),
        ("zeroPaddedFilemode", &["p"], "0100644"),
        ("hasDot", &["."], "100644"),
        ("fullPathname", &["d/file"], "100644"),
        ("gitignoreSymlink", &[".gitignore"], "120000"),
    ] {
        let p = fixture(&ctx, key);
        let id = ctx.git_ok(&p, &["rev-parse", "HEAD:file"]);
        let id = puregit::oid::ObjectId::from_hex(puregit::oid::HashAlgo::Sha1, id.trim()).unwrap();
        let mut raw = Vec::new();
        for name in names {
            raw.extend(format!("{mode} {name}\0").as_bytes());
            raw.extend(id.as_bytes());
        }
        put(&ctx, &p, "tree", &raw);
        compare(&ctx, &p, &[], &[]);
        compare(&ctx, &p, &[], &["--strict"]);
        compare(&ctx, &p, &[&format!("fsck.{key}=warn")], &["--strict"]);
        compare(&ctx, &p, &[&format!("fsck.{key}=ignore")], &[]);
    }
    let p = fixture(&ctx, "config");
    for key in [
        "fsck.unknown=warn",
        "fsck.missingEmail=no",
        "fsck.nulInHeader=ignore",
        "fsck.skipList=missing",
    ] {
        compare(&ctx, &p, &[key], &[]);
    }
    write(&p, "skip", "bad\n");
    compare(&ctx, &p, &["fsck.skipList=skip"], &[]);
    if ctx
        .git(&p, &["-c", "fsck.largePathname=warn:3", "fsck"])
        .ok()
    {
        compare(&ctx, &p, &["fsck.largePathname=warn:3"], &[]);
    }
}

#[test]
fn report_and_recover() {
    let Some(ctx) = Ctx::new("fsck-recover") else {
        return;
    };
    let p = fixture(&ctx, "repo");
    ctx.git_ok(&p, &["tag", "-am", "tag", "label"]);
    compare(&ctx, &p, &[], &["--root", "--tags"]);
    let data = b"blob\0with binary content\n";
    let id = put(&ctx, &p, "blob", data);
    let file = p.join(format!(".git/lost-found/other/{id}"));
    ctx.same(&p, &p, &["fsck", "--unreachable"]);
    ctx.pure_ok(&p, &["fsck", "--lost-found"]);
    assert_eq!(std::fs::read(&file).unwrap(), data);
    std::fs::write(&file, b"recovered edit\n").unwrap();
    ctx.pure_ok(&p, &["fsck", "--lost-found"]);
    assert_eq!(std::fs::read(&file).unwrap(), b"recovered edit\n");
    let missing = "abcde00000000000000000000000000000000000";
    let raw =
        format!("tree {missing}\nauthor T <t> 100 +0000\ncommitter T <t> 101 +0000\n\nbody\0\n");
    let bad = put(&ctx, &p, "commit", raw.as_bytes());
    ctx.git_ok(&p, &["update-ref", "refs/heads/broken", &bad]);
    write(&p, "skip", &format!("{bad}\n"));
    let o = ctx.pure(&p, &["-c", "fsck.skipList=skip", "fsck"]);
    assert!(!o.ok());
    assert!(o.out().contains(missing), "{}", o.out());
}

#[test]
fn connectivity_needs_presence_but_not_blob_contents() {
    let Some(ctx) = Ctx::new("fsck-connectivity") else {
        return;
    };
    let p = fixture(&ctx, "repo");
    let id = ctx.git_ok(&p, &["rev-parse", "HEAD:file"]);
    let hex = id.trim();
    let path = p.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
    let moved = path.with_extension("backup");
    std::fs::rename(&path, &moved).unwrap();
    assert!(!ctx.pure(&p, &["fsck", "--connectivity-only"]).ok());
    std::fs::write(&path, b"damaged").unwrap();
    ctx.pure_ok(&p, &["fsck", "--connectivity-only"]);
    assert!(!ctx.pure(&p, &["fsck"]).ok());
}

#[test]
fn check_metadata_blobs_by_role() {
    let Some(ctx) = Ctx::new("fsck-metadata") else {
        return;
    };
    for (file, key, data) in [
        (
            ".gitattributes",
            "gitattributesLineLength",
            "x".repeat(2048),
        ),
        (
            ".gitmodules",
            "gitmodulesParse",
            "[not a section\n".to_string(),
        ),
    ] {
        let p = fixture(&ctx, key);
        let oid = put(&ctx, &p, "blob", data.as_bytes());
        let id = puregit::oid::ObjectId::from_hex(puregit::oid::HashAlgo::Sha1, &oid).unwrap();
        let mut raw = format!("100644 {file}\0").into_bytes();
        raw.extend(id.as_bytes());
        put(&ctx, &p, "tree", &raw);
        if ctx
            .git(&p, &["-c", &format!("fsck.{key}=ignore"), "fsck"])
            .ok()
        {
            compare(&ctx, &p, &[], &[]);
            compare(&ctx, &p, &[&format!("fsck.{key}=error")], &[]);
            compare(&ctx, &p, &[&format!("fsck.{key}=ignore")], &[]);
        }
    }
}

#[test]
fn check_loose_and_packed_references() {
    let Some(ctx) = Ctx::new("fsck-refs") else {
        return;
    };
    let p = fixture(&ctx, "repo");
    if !ctx.git(&p, &["fsck", "--references"]).ok() {
        return;
    }
    let head = ctx.git_ok(&p, &["rev-parse", "HEAD"]);
    let head = head.trim();
    write(&p, ".git/refs/heads/second", head);
    if !ctx.git(&p, &["fsck"]).err().contains("refMissingNewline") {
        return;
    }
    compare(&ctx, &p, &[], &[]);
    compare(&ctx, &p, &["fsck.refMissingNewline=error"], &[]);
    compare(&ctx, &p, &["fsck.refMissingNewline=ignore"], &[]);
    compare(&ctx, &p, &[], &["--no-references"]);
    write(&p, ".git/refs/heads/second", &format!("{head}  \n"));
    compare(&ctx, &p, &[], &[]);
    write(&p, ".git/refs/heads/second", &format!("{head}\n"));
    write(
        &p,
        ".git/packed-refs",
        &format!(
            "# pack-refs with: peeled fully-peeled sorted \n{head} refs/heads/z\n{head} refs/heads/a\n"
        ),
    );
    if ctx.git(&p, &["fsck"]).err().contains("packedRefUnsorted") {
        compare(&ctx, &p, &[], &[]);
        compare(&ctx, &p, &["fsck.packedRefUnsorted=warn"], &[]);
    }
}

#[test]
fn offline_partial_clone_accepts_only_promised_objects() {
    use puregit::{ObjectId, Repository, odb::ObjectDatabase};
    let Some(ctx) = Ctx::new("fsck-partial") else {
        return;
    };
    let src = fixture(&ctx, "source");
    write(&src, ".gitattributes", "* text=auto\n");
    write(&src, ".gitmodules", "# metadata\n");
    ctx.git_ok(&src, &["add", "."]);
    ctx.git_ok(&src, &["commit", "-qm", "metadata"]);
    ctx.git_ok(&src, &["config", "uploadpack.allowFilter", "true"]);
    for (filter, missing) in [("blob:none", "HEAD:file"), ("tree:0", "HEAD^{tree}")] {
        let dir = ctx.dir(&filter.replace(':', "-"));
        ctx.git_ok(
            &dir,
            &[
                "clone",
                "-q",
                "--no-local",
                "--no-checkout",
                &format!("--filter={filter}"),
                src.to_str().unwrap(),
                ".",
            ],
        );
        ctx.git_ok(&dir, &["config", "remote.origin.url", "../offline"]);
        let id = ctx.git_ok(&src, &["rev-parse", missing]);
        let absent = || {
            let repo = Repository::open(&dir).unwrap();
            assert!(
                !repo
                    .objects()
                    .contains(&ObjectId::from_hex(repo.algo(), id.trim()).unwrap())
            );
        };
        absent();
        // Git can stop its connectivity walk at a promisor commit and
        // label present parents as dangling. Compare connectivity without
        // those notices. Our maintenance walk follows every present edge.
        for args in [
            &["fsck", "--connectivity-only", "--no-dangling"][..],
            &["fsck", "--full"],
        ] {
            let (git, pure) = ctx.same(&dir, &dir, args);
            assert!(git.ok(), "{} {}", git.err(), pure.err());
        }
        ctx.pure_ok(&dir, &["prune", "-n"]);
        ctx.pure_ok(&dir, &["gc", "--prune=now"]);
        absent();
        ctx.git_ok(&dir, &["fsck"]);
        let marker = std::fs::read_dir(dir.join(".git/objects/pack"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|s| s == "promisor"))
            .unwrap();
        let saved = marker.with_extension("saved");
        std::fs::rename(&marker, &saved).unwrap();
        assert!(!ctx.pure(&dir, &["fsck"]).ok());
        std::fs::rename(&saved, &marker).unwrap();

        // A local commit can reference an unrelated missing tree. A
        // configured promisor must not turn this into a clean repository.
        let missing = "abcdef0000000000000000000000000000000000";
        let raw =
            format!("tree {missing}\nauthor T <t> 100 +0000\ncommitter T <t> 102 +0000\n\nlocal\n");
        let bad = put(&ctx, &dir, "commit", raw.as_bytes());
        ctx.git_ok(&dir, &["update-ref", "refs/heads/broken", &bad]);
        let keep = put(&ctx, &dir, "blob", b"keep me");
        let path = dir.join(".git/objects").join(&keep[..2]).join(&keep[2..]);
        for args in [
            &["fsck"][..],
            &["fsck", "--connectivity-only"],
            &["prune"],
            &["gc", "--prune=now"],
        ] {
            let result = ctx.pure(&dir, args);
            assert!(!result.ok(), "{args:?}");
            assert!(
                result.out().contains(missing) || result.err().contains(missing),
                "{args:?}: {result:?}"
            );
            assert!(path.is_file());
        }
    }
}
