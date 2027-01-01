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

#[test]
fn submodule_reconnect_without_network() {
    let Some(ctx) = Ctx::new("sub-reconnect") else {
        return;
    };
    let (source, g, p) = fixture(&ctx);
    for d in [&g, &p] {
        ctx.git_ok(&d.join("deps/lib"), &["branch", "saved"]);
        ctx.git_ok(d, &["submodule", "deinit", "--", "deps/lib"]);
    }
    std::fs::rename(&source, source.with_file_name("offline")).unwrap();
    let args = ["submodule", "update", "--init", "--no-fetch"];
    assert!(ctx.same(&g, &p, &args).0.ok());
    same_checkout(&ctx, &g, &p);
    assert_eq!(std::fs::read(p.join("deps/lib/base")).unwrap(), b"base\n");
    ctx.git_ok(&p, &["submodule", "deinit", "--", "deps/lib"]);
    write(&p, "deps/lib/precious", "mine");
    assert!(!ctx.pure(&p, &args).ok());
    assert_eq!(std::fs::read(p.join("deps/lib/precious")).unwrap(), b"mine");
    assert!(!p.join("deps/lib/.git").exists());
}

#[test]
fn parallel_submodules_update_and_recursive_clone() {
    let Some(ctx) = Ctx::new("sub-jobs") else {
        return;
    };
    let (source, superproject, _) = fixture(&ctx);
    for path in ["deps/a", "deps/b", "nested/c"] {
        ctx.git_ok(
            &superproject,
            &[
                "-c",
                ALLOW,
                "submodule",
                "add",
                source.to_str().unwrap(),
                path,
            ],
        );
    }
    ctx.git_ok(&superproject, &["commit", "-qm", "register more"]);
    commit(&ctx, &source, "remote");
    for (i, flags) in [&["-j2"][..], &["--jobs", "0"], &["--jobs=4"], &[]]
        .iter()
        .enumerate()
    {
        let [g, p] = ["ref", "test"].map(|name| {
            let d = ctx.dir(&format!("{name}{i}"));
            ctx.git_ok(
                ctx.root(),
                &[
                    "clone",
                    "-q",
                    superproject.to_str().unwrap(),
                    d.to_str().unwrap(),
                ],
            );
            ctx.git_ok(&d, &["config", "submodule.fetchJobs", "3"]);
            d
        });
        let args = [&["-c", ALLOW, "submodule", "update", "--init"][..], flags].concat();
        if flags.contains(&"0") {
            // Git 2.55 aborts with an internal error for explicit -j0.
            // Compare automatic parallelism with Git's configured count.
            let expected = ctx.git_ok(&g, &args[..5]);
            assert_eq!(ctx.pure_ok(&p, &args), expected);
        } else {
            assert!(ctx.same(&g, &p, &args).0.ok());
        }
        ctx.same(&g, &p, &["submodule", "status", "--recursive"]);
        for path in ["deps/a", "deps/b", "deps/lib", "nested/c"] {
            assert!(p.join(path).join("base").is_file());
            assert!(!p.join(path).join("remote").exists());
        }
    }
    let clone = ctx.dir("recursive");
    ctx.pure_ok(
        ctx.root(),
        &[
            "-c",
            ALLOW,
            "clone",
            "-q",
            "--recurse-submodules",
            "--remote-submodules",
            "-j3",
            superproject.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    for path in ["deps/a", "deps/b", "deps/lib", "nested/c"] {
        assert!(clone.join(path).join("remote").is_file());
    }
}
