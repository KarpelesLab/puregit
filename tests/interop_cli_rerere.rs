//! Interchange cached conflict resolutions, pending state and resolve-undo.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::{Path, PathBuf};
use support::*;

const RESOLUTION: &str = "header\ncombined\nfooter\n";

fn fixture(ctx: &Ctx, name: &str, format: &[&str]) -> PathBuf {
    let d = ctx.dir(name);
    ctx.git_init(&d, format);
    let git = |args: &[&str]| ctx.git_ok(&d, args);
    write(&d, "sub/f", "header\nfoo\nfooter\n");
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "other"]);
    write(&d, "sub/f", "header\nbar\nfooter\n");
    git(&["commit", "-qam", "other"]);
    git(&["switch", "-q", "main"]);
    write(&d, "sub/f", "header\nqux\nfooter\n");
    git(&["commit", "-qam", "main"]);
    git(&["config", "rerere.enabled", "true"]);
    d
}

fn cache(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let root = dir.join(".git/rr-cache");
    let mut entries = std::collections::BTreeMap::new();
    for folder in std::fs::read_dir(&root).unwrap() {
        for item in std::fs::read_dir(folder.unwrap().path()).unwrap() {
            let file = item.unwrap().path();
            entries.insert(
                file.strip_prefix(&root).unwrap().to_owned(),
                std::fs::read(file).unwrap(),
            );
        }
    }
    entries
}

#[test]
fn record_replay_forget_and_clear() {
    let Some(ctx) = Ctx::new("rerere") else {
        return;
    };
    let (g, p) = (fixture(&ctx, "g", &[]), fixture(&ctx, "p", &[]));
    let same = |args: &[&str]| {
        let (git, pure) = ctx.same_err(&g, &p, args);
        assert_eq!(git.err(), pure.err(), "{args:?}");
        assert_eq!(cache(&g), cache(&p), "{args:?}");
        for file in [".git/MERGE_RR", "sub/f"] {
            assert_eq!(
                std::fs::read(g.join(file)).ok(),
                std::fs::read(p.join(file)).ok(),
                "{args:?}"
            );
        }
        for sub in ["status", "remaining", "diff"] {
            ctx.same(&g, &p, &["rerere", sub]);
        }
        ctx.same(&g, &p, &["ls-files", "--stage"]);
    };
    same(&["merge", "other"]);
    same(&["rerere"]);
    for d in [&g, &p] {
        write(d, "sub/f", RESOLUTION);
    }
    same(&["rerere", "diff"]);
    same(&["add", "sub/f"]);
    same(&["rerere"]);
    same(&["merge", "--abort"]);
    same(&["merge", "other"]);
    same(&["merge", "--abort"]);
    same(&["merge", "--rerere-autoupdate", "other"]);
    same(&["rerere", "forget", "sub/f"]);
    same(&["rerere", "clear"]);
    same(&["rerere", "gc"]);
    same(&["merge", "--abort"]);
}

#[test]
fn both_tools_reuse_each_others_resolution() {
    let Some(ctx) = Ctx::new("rerere-cross") else {
        return;
    };
    for (first, second) in [(Tool::Git, Tool::Pure), (Tool::Pure, Tool::Git)] {
        let d = fixture(&ctx, "cross", &[]);
        ctx.git_ok(&d, &["config", "merge.conflictStyle", "diff3"]);
        write(&d, ".gitattributes", "sub/f conflict-marker-size=10\n");
        let before = ctx.git_ok(&d, &["rev-parse", "HEAD"]);
        let merged = ctx.run(first, &d, &["merge", "other"]);
        assert_eq!(merged.code, 1, "{}", merged.err());
        ctx.same(&d, &d, &["rerere", "diff"]);
        write(&d, "sub/f", RESOLUTION);
        assert!(ctx.run(first, &d, &["add", "sub/f"]).ok());
        let commit = ctx.run(first, &d, &["commit", "-qm", "resolved"]);
        assert!(
            commit.ok() && commit.err().contains("Recorded resolution"),
            "{}",
            commit.err()
        );
        ctx.git_ok(&d, &["reset", "--hard", before.trim()]);
        ctx.git_ok(&d, &["config", "rerere.autoUpdate", "true"]);
        let merged = ctx.run(second, &d, &["merge", "other"]);
        assert_eq!(merged.code, 1);
        assert!(
            merged
                .err()
                .contains("Staged 'sub/f' using previous resolution"),
            "{}",
            merged.err()
        );
        assert_eq!(ctx.git_ok(&d, &["show", ":sub/f"]), RESOLUTION);
        assert!(ctx.git_ok(&d, &["ls-files", "-u"]).is_empty());
        ctx.git_ok(&d, &["merge", "--abort"]);
        let pick = ctx.run(
            second,
            &d,
            &["cherry-pick", "--no-rerere-autoupdate", "other"],
        );
        assert_eq!(pick.code, 1);
        assert_eq!(
            std::fs::read(d.join("sub/f")).unwrap(),
            RESOLUTION.as_bytes(),
            "{}",
            pick.err()
        );
        assert!(!ctx.git_ok(&d, &["ls-files", "-u"]).is_empty());
    }
}

#[test]
fn reversed_sides_and_sha256() {
    let Some(ctx) = Ctx::new("rerere-reverse") else {
        return;
    };
    let d = fixture(&ctx, "reverse", &["--object-format=sha256"]);
    let out = ctx.run(Tool::Pure, &d, &["merge", "other"]);
    assert_eq!(out.code, 1, "{}", out.err());
    write(&d, "sub/f", RESOLUTION);
    ctx.git_ok(&d, &["rerere"]);
    ctx.git_ok(&d, &["merge", "--abort"]);
    ctx.git_ok(&d, &["switch", "other"]);
    let out = ctx.run(Tool::Pure, &d, &["merge", "main"]);
    assert_eq!(out.code, 1, "{}", out.err());
    assert_eq!(
        std::fs::read(d.join("sub/f")).unwrap(),
        RESOLUTION.as_bytes(),
        "{}",
        out.err()
    );
}

#[test]
fn disabled_and_abort() {
    let Some(ctx) = Ctx::new("rerere-mixed") else {
        return;
    };
    let d = fixture(&ctx, "mixed", &[]);
    ctx.git_ok(&d, &["config", "rerere.enabled", "false"]);
    assert_eq!(ctx.run(Tool::Pure, &d, &["merge", "other"]).code, 1);
    assert!(!d.join(".git/rr-cache").exists());
    ctx.pure_ok(&d, &["rerere"]);
    assert!(!d.join(".git/rr-cache").exists());
    ctx.git_ok(&d, &["config", "rerere.enabled", "true"]);
    ctx.pure_ok(&d, &["rerere"]);
    assert_eq!(ctx.git_ok(&d, &["rerere", "status"]), "sub/f\n");
    ctx.pure_ok(&d, &["merge", "--abort"]);
    assert_eq!(cache(&d).len(), 1);
    assert!(!d.join(".git/MERGE_RR").exists());
}

#[test]
fn variants_and_untrackable_conflicts() {
    let Some(ctx) = Ctx::new("rerere-multi") else {
        return;
    };
    let (g, p) = (fixture(&ctx, "g", &[]), fixture(&ctx, "p", &[]));
    for d in [&g, &p] {
        let git = |args: &[&str]| ctx.git_ok(d, args);
        git(&["switch", "-qc", "ancestor", "main~1"]);
        write(d, "deleted", "old\n");
        write(d, "second", "different\nfoo\nend\n");
        git(&["add", "."]);
        git(&["commit", "-qm", "both paths"]);
        git(&["switch", "-qc", "one"]);
        write(d, "deleted", "changed\n");
        write(d, "sub/f", "header\nqux\nfooter\n");
        write(d, "second", "different\nqux\nend\n");
        git(&["commit", "-qam", "one"]);
        git(&["switch", "-qc", "two", "ancestor"]);
        git(&["rm", "deleted"]);
        write(d, "sub/f", "header\nbar\nfooter\n");
        write(d, "second", "different\nbar\nend\n");
        git(&["commit", "-qam", "two"]);
    }
    ctx.same(&g, &p, &["merge", "one"]);
    assert_eq!(cache(&g), cache(&p));
    assert_eq!(
        std::fs::read(g.join(".git/MERGE_RR")).unwrap(),
        std::fs::read(p.join(".git/MERGE_RR")).unwrap()
    );
    ctx.same(&g, &p, &["rerere", "status"]);
    ctx.same(&g, &p, &["rerere", "remaining"]);
    for d in [&g, &p] {
        write(d, "sub/f", RESOLUTION);
        write(d, "second", "different resolution\n");
    }
    ctx.same_err(&g, &p, &["rerere"]);
    assert_eq!(cache(&g), cache(&p));
    ctx.same(&g, &p, &["merge", "--abort"]);
    ctx.same(&g, &p, &["merge", "one"]);
    for path in ["second", "sub/f"] {
        assert_eq!(
            std::fs::read(g.join(path)).unwrap(),
            std::fs::read(p.join(path)).unwrap()
        );
    }
    ctx.same(&g, &p, &["rerere", "remaining"]);
}
