//! Interoperate with Git's bisection state and compare midpoint selection.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::PathBuf;
use support::*;

fn fixture(ctx: &Ctx, name: &str) -> PathBuf {
    let d = ctx.dir(name);
    ctx.git_init(&d, &[]);
    for i in 0..10 {
        write(&d, "n", &format!("{i}\n"));
        if i % 2 == 0 {
            write(&d, "even", &format!("{i}\n"));
        }
        ctx.git_ok(&d, &["add", "."]);
        ctx.git_ok(&d, &["commit", "-qm", &format!("number {i}")]);
        ctx.git_ok(&d, &["tag", &format!("n{i}")]);
    }
    d
}

#[test]
fn bisection_and_replay() {
    let Some(ctx) = Ctx::new("bisect") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    for args in [
        &["bisect", "start", "n9", "n0"][..],
        &["bisect", "terms"],
        &["bisect", "good"],
        &["bisect", "bad"],
        &["bisect", "good"],
        &["bisect", "log"],
        &["bisect", "reset"],
        &[
            "bisect",
            "start",
            "--no-checkout",
            "--term-old=works",
            "--term-new=fails",
            "n9",
            "n0",
            "--",
            "n",
        ],
        &["bisect", "terms", "--term-new"],
        &["bisect", "works"],
        &["bisect", "fails"],
        &["bisect", "log"],
        &["bisect", "reset"],
        &["bisect", "start", "--no-checkout"],
        &["bisect", "good", "n0"],
        &["bisect", "bad", "n9"],
        &["bisect", "good"],
        &["bisect", "log"],
    ] {
        let (git, _) = ctx.same(&g, &p, args);
        assert!(git.ok(), "{args:?} {}", git.err());
        assert_eq!(
            ctx.git_ok(&g, &["rev-parse", "HEAD"]),
            ctx.git_ok(&p, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            ctx.git_ok(&g, &["for-each-ref", "refs/bisect"]),
            ctx.git_ok(&p, &["for-each-ref", "refs/bisect"])
        );
        assert_eq!(
            std::fs::read(g.join("n")).unwrap(),
            std::fs::read(p.join("n")).unwrap()
        );
    }
    for d in [&g, &p] {
        write(d, "saved", &ctx.git_ok(d, &["bisect", "log"]));
        ctx.git_ok(d, &["bisect", "reset"]);
    }
    ctx.same(&g, &p, &["bisect", "replay", "saved"]);
    ctx.same(&g, &p, &["bisect", "log"]);
    ctx.same(&g, &p, &["bisect", "reset"]);
}

#[test]
fn midpoint_and_skips() {
    let Some(ctx) = Ctx::new("bisect-rank") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    ctx.git_ok(&p, &["commit-graph", "write", "--reachable"]);
    for i in 1..10 {
        let range = format!("n0..n{i}");
        for opt in ["--bisect", "--bisect-vars", "--bisect-all"] {
            ctx.same(&g, &p, &["rev-list", opt, &range]);
        }
        ctx.same(
            &g,
            &p,
            &["bisect", "start", "--no-checkout", &format!("n{i}"), "n0"],
        );
        if i > 1 {
            ctx.same(&g, &p, &["bisect", "skip"]);
        }
        ctx.same(&g, &p, &["bisect", "reset"]);
    }
    ctx.same(
        &g,
        &p,
        &["bisect", "start", "--no-checkout", "n9", "n0", "--", "even"],
    );
    ctx.same(&g, &p, &["bisect", "visualize", "--oneline"]);
    ctx.same(&g, &p, &["bisect", "reset"]);
}

#[test]
fn search_crosses_tools_and_protects_dirty_checkout() {
    let Some(ctx) = Ctx::new("bisect-mixed") else {
        return;
    };
    let d = fixture(&ctx, "repo");
    ctx.pure_ok(&d, &["bisect", "start", "n9", "n0"]);
    ctx.git_ok(&d, &["bisect", "good"]);
    assert_eq!(
        ctx.git_ok(&d, &["rev-parse", "HEAD"]),
        ctx.git_ok(&d, &["rev-parse", "n6"])
    );
    ctx.pure_ok(&d, &["bisect", "bad"]);
    assert_eq!(
        ctx.git_ok(&d, &["rev-parse", "HEAD"]),
        ctx.git_ok(&d, &["rev-parse", "n5"])
    );
    write(&d, "n", "local edit\n");
    assert!(!ctx.pure(&d, &["bisect", "reset"]).ok());
    assert_eq!(std::fs::read(d.join("n")).unwrap(), b"local edit\n");
    assert!(d.join(".git/BISECT_START").exists());
    ctx.git_ok(&d, &["restore", "n"]);
    ctx.git_ok(&d, &["bisect", "reset"]);
    assert_eq!(ctx.git_ok(&d, &["branch", "--show-current"]), "main\n");
}

#[cfg(unix)]
#[test]
fn scripted_bisection() {
    let Some(ctx) = Ctx::new("bisect-run") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    ctx.same(&g, &p, &["bisect", "start", "n9", "n0"]);
    ctx.same(
        &g,
        &p,
        &["bisect", "run", "sh", "-c", "test \"$(cat n)\" -lt 6"],
    );
    ctx.same(&g, &p, &["bisect", "log"]);
    ctx.same(&g, &p, &["bisect", "reset"]);
}

#[test]
fn merge_and_first_parent_search() {
    let Some(ctx) = Ctx::new("bisect-merge") else {
        return;
    };
    let d = fixture(&ctx, "repo");
    ctx.git_ok(&d, &["checkout", "-qb", "topic", "n3"]);
    for i in 1..4 {
        write(&d, "topic", &format!("value {i}"));
        ctx.git_ok(&d, &["add", "."]);
        ctx.git_ok(&d, &["commit", "-qm", &format!("side {i}")]);
    }
    ctx.git_ok(&d, &["checkout", "-q", "main"]);
    ctx.git_ok(&d, &["merge", "-qm", "merge", "topic"]);
    for i in 0..9 {
        ctx.same(
            &d,
            &d,
            &["rev-list", "--bisect-vars", &format!("n{i}..HEAD")],
        );
    }
    for args in [
        &["rev-list", "--bisect-all", "n0..HEAD"][..],
        &["rev-list", "--bisect-vars", "n0..HEAD"],
        &["rev-list", "--bisect", "--first-parent", "n0..HEAD"],
        &["rev-list", "--bisect-vars", "n0..HEAD", "--", "even"],
    ] {
        ctx.same(&d, &d, args);
    }
}
