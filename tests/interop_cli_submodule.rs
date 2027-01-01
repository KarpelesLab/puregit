//! Compare submodule updates and reuse of separate module repositories.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::{Path, PathBuf};
use support::*;
const ALLOW: &str = "protocol.file.allow=always";

fn commit(ctx: &Ctx, d: &Path, path: &str) {
    write(d, path, &format!("{path}\n"));
    ctx.git_ok(d, &["add", path]);
    ctx.git_ok(d, &["commit", "-qm", path]);
}

fn fixture(ctx: &Ctx) -> (PathBuf, PathBuf, PathBuf) {
    let source = ctx.dir("source");
    ctx.git_init(&source, &[]);
    commit(ctx, &source, "base");
    let [git, pure] = ["git", "pure"].map(|name| {
        let d = ctx.dir(name);
        ctx.git_init(&d, &[]);
        ctx.git_ok(
            &d,
            &[
                "-c",
                ALLOW,
                "submodule",
                "add",
                "--name",
                "library",
                source.to_str().unwrap(),
                "deps/lib",
            ],
        );
        ctx.git_ok(&d, &["commit", "-qm", "register"]);
        d
    });
    (source, git, pure)
}

fn same_checkout(ctx: &Ctx, g: &Path, p: &Path) {
    let (g, p) = (g.join("deps/lib"), p.join("deps/lib"));
    assert_eq!(ctx.state(&g), ctx.state(&p));
    ctx.same(&g, &p, &["status", "--porcelain", "-b"]);
    ctx.same(&g, &p, &["rev-list", "--parents", "HEAD"]);
}

#[test]
fn submodule_remote_branches() {
    let Some(ctx) = Ctx::new("sub-remote") else {
        return;
    };
    let (source, g, p) = fixture(&ctx);
    commit(&ctx, &source, "on-main");
    ctx.git_ok(&source, &["checkout", "-qb", "next"]);
    commit(&ctx, &source, "on-next");
    for args in [
        &["--remote", "--no-fetch"][..],
        &["--remote", "--merge"],
        &["--checkout"],
        &["--remote", "--no-fetch"],
    ] {
        let args = [&["-c", ALLOW, "submodule", "update"][..], args].concat();
        assert!(ctx.same(&g, &p, &args).0.ok());
        same_checkout(&ctx, &g, &p);
    }
    for branch in ["next", ".", "main"] {
        for d in [&g, &p] {
            ctx.git_ok(d, &["config", "submodule.library.branch", branch]);
        }
        assert!(
            ctx.same(&g, &p, &["submodule", "update", "--remote", "--no-fetch"])
                .0
                .ok()
        );
        same_checkout(&ctx, &g, &p);
    }
}

#[test]
fn submodule_integrates_local_commits() {
    let Some(ctx) = Ctx::new("sub-diverge") else {
        return;
    };
    for strategy in ["merge", "rebase"] {
        let (source, g, p) = fixture(&ctx);
        commit(&ctx, &source, "upstream");
        for d in [&g, &p] {
            commit(&ctx, &d.join("deps/lib"), "local");
            ctx.git_ok(d, &["config", "submodule.library.update", strategy]);
        }
        assert!(
            ctx.same(&g, &p, &["-c", ALLOW, "submodule", "update", "--remote"])
                .0
                .ok()
        );
        same_checkout(&ctx, &g, &p);
        assert_eq!(
            std::fs::read_to_string(p.join("deps/lib/local")).unwrap(),
            "local\n"
        );
        assert!(
            ctx.same(&g, &p, &["submodule", "update", "--checkout"])
                .0
                .ok()
        );
        same_checkout(&ctx, &g, &p);
    }
}
