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
            if key == "GIT_ATTR_SYSTEM" {
                // Git's compiled-in prefix may differ (e.g. Homebrew).
                #[cfg(unix)]
                {
                    assert!(git.ok() && git.out().ends_with("/etc/gitattributes\n"));
                    assert_eq!(ctx.pure_ok(dir, args), "/etc/gitattributes\n");
                }
                let [git, pure] = [Tool::Git, Tool::Pure]
                    .map(|tool| ctx.run_full(tool, dir, args, None, &[("GIT_ATTR_NOSYSTEM", "1")]));
                assert_eq!(git.code, 1);
                assert_same(args, &git, &pure);
                continue;
            }
            #[cfg(windows)]
            if matches!(
                key,
                "GIT_SHELL_PATH" | "GIT_CONFIG_GLOBAL" | "GIT_ATTR_GLOBAL"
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

#[test]
fn parsing_and_editing_trailers() {
    let Some(ctx) = Ctx::new("trailers") else {
        return;
    };
    let dir = ctx.dir("outside");
    let run = |opts: &[&str], text: &[u8]| {
        let args = [&["interpret-trailers"][..], opts].concat();
        let outputs =
            [Tool::Git, Tool::Pure].map(|tool| ctx.run_full(tool, &dir, &args, Some(text), &[]));
        assert_same(&args, &outputs[0], &outputs[1]);
    };
    let text=b"Subject\n\nBody here\n\nAcked-by:  Alice  \n    more\nTest: one\nAcked-by: Bob\nEmpty:   \n\n# note\n---\nsummary\n";
    for opts in [
        &[][..],
        &["--parse"],
        &["--only-trailers"],
        &["--unfold", "--trim-empty"],
        &["--no-divider"],
        &["--only-input", "--trailer", "A:B"],
        &["--trailer", "Acked-by=Bob"],
        &["--where", "after", "--trailer", "Acked-by=Bob"],
        &["--if-exists", "replace", "--trailer", "Acked-by=Z"],
        &["--trailer", "K"],
        &["--if-exists=addIfDifferent", "--trailer=acked-by: bob"],
        &[
            "--where=before",
            "--trailer=acked-by: new",
            "--where=end",
            "--trailer",
            "B=tail",
        ],
        &["--if-missing=doNothing", "--trailer", "Tested-by: skipped"],
    ] {
        run(opts, text);
    }
    for msg in [
        b"".as_slice(),
        b"T",
        b"T\n",
        b"T\n\n",
        b"T\n\nabc\n",
        b"T\n\nA: B",
        b"T\n\nA: B\n\n",
        b"T\n---\ndiff",
        b"T\n\n# say\n",
        b"T\n\nA: B\n# hi\n",
        b"T\n\nBlah\nSigned-off-by: x\n",
    ] {
        run(&["--trailer", "Reviewed-by: E"], msg);
        run(&["--parse"], msg);
    }
}

#[test]
fn configured_trailers_and_commit_ids() {
    let Some(ctx) = Ctx::new("trailers-commit") else {
        return;
    };
    let g = ctx.dir("g");
    let p = ctx.dir("p");
    for dir in [&g, &p] {
        ctx.git_init(dir, &[]);
        ctx.git_ok(dir, &["config", "trailer.ack.key", "Acked-by: "]);
        ctx.git_ok(dir, &["config", "trailer.ack.where", "start"]);
        write(dir, "msg", "Subject\n\nTest: one\n");
    }
    ctx.same(
        &g,
        &p,
        &[
            "interpret-trailers",
            "--in-place",
            "--trailer",
            "ack=A",
            "msg",
        ],
    );
    assert_eq!(
        std::fs::read(g.join("msg")).unwrap(),
        std::fs::read(p.join("msg")).unwrap()
    );
    ctx.same(
        &g,
        &p,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "Title",
            "--trailer",
            "ack=Tester",
            "--trailer=Key: value",
        ],
    );
    assert_eq!(
        ctx.git_ok(&g, &["log", "-1", "--format=%H%n%B"]),
        ctx.git_ok(&p, &["log", "-1", "--format=%H%n%B"])
    );
}
