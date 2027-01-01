//! Querying logical variables and local storage usage, compared with Git.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::*;

#[test]
fn variables_in_and_out_of_repositories() {
    let Some(ctx) = Ctx::new("var") else { return };
    let empty = ctx.dir("outside");
    let repo = ctx.dir("repo");
    ctx.git_init(&repo, &[]);
    for dir in [&repo, &empty] {
        for key in [
            "GIT_AUTHOR_IDENT",
            "GIT_COMMITTER_IDENT",
            "GIT_EDITOR",
            "GIT_SEQUENCE_EDITOR",
            "GIT_PAGER",
            "GIT_DEFAULT_BRANCH",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_ATTR_GLOBAL",
            "GIT_ATTR_SYSTEM",
            "GIT_SHELL_PATH",
            "NOT_DEFINED",
        ] {
            let args = &["var", key];
            let git = ctx.git(dir, args);
            if git.code == 129 && key != "NOT_DEFINED" {
                continue;
            }
            #[cfg(windows)]
            if matches!(
                key,
                "GIT_SHELL_PATH" | "GIT_ATTR_SYSTEM" | "GIT_CONFIG_GLOBAL" | "GIT_ATTR_GLOBAL"
            ) {
                continue;
            }
            ctx.same(dir, dir, args);
        }
        let out = ctx.pure_ok(dir, &["var", "-l"]);
        assert!(out.contains("GIT_AUTHOR_IDENT=A U Thor <author@example.com> 1700000000 +0000\n"));
        assert!(out.contains("GIT_PAGER=cat\n"));
    }
    ctx.same(
        &repo,
        &repo,
        &[
            "-c",
            "init.defaultBranch=release",
            "var",
            "GIT_DEFAULT_BRANCH",
        ],
    );
}

#[test]
fn counting_loose_packed_redundant_and_garbage() {
    let Some(ctx) = Ctx::new("count-objects") else {
        return;
    };
    let repo = ctx.dir("source");
    ctx.git_init(&repo, &[]);
    let count = |dir: &std::path::Path| {
        for cmd in [
            &["count-objects"][..],
            &["count-objects", "-H"],
            &["count-objects", "-v"],
            &["count-objects", "-vH"],
        ] {
            ctx.same(dir, dir, cmd);
        }
    };
    count(&repo);
    write(&repo, "a", "hello\n");
    ctx.git_ok(&repo, &["add", "a"]);
    ctx.git_ok(&repo, &["commit", "-qm", "test"]);
    count(&repo);
    ctx.git_ok(&repo, &["repack", "-a"]);
    count(&repo);
    ctx.git_ok(&repo, &["prune-packed"]);
    count(&repo);
    write(&repo, ".git/objects/pack/junk", "bad\n");
    write(&repo, ".git/objects/ff/junk", "bad\n");
    count(&repo);
    ctx.git_ok(ctx.root(), &["clone", "-qs", "source", "shared"]);
    count(&ctx.root().join("shared"));
}
