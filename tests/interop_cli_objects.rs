//! Borrowed objects, alternate history and maintenance against git.
#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;
use support::{Ctx, Tool, assert_same, write};

#[test]
fn borrowed_history_survives_maintenance() {
    let Some(c) = Ctx::new("borrowed") else {
        return;
    };
    let src = c.fixture();
    c.git_ok(src, &["repack", "-ad"]);
    let main = c.dir("borrower");
    let mid = c.dir("mid");
    c.git_init(&main, &[]);
    c.git_init(&mid, &[]);
    let file = ".git/objects/info/alternates";
    write(&main, file, "../../../mid/.git/objects\n");
    write(
        &mid,
        file,
        "../../../borrower/.git/objects\n../../../fixture/.git/objects\n",
    );
    let head = c.git_ok(src, &["rev-parse", "HEAD"]);
    c.git_ok(&main, &["update-ref", "HEAD", head.trim()]);
    c.same(&main, &main, &["log", "--oneline"]);
    c.same(&main, &main, &["cat-file", "-p", &head[..8]]);
    c.pure_ok(&main, &["fsck"]);
    c.pure_ok(&main, &["prune"]);
    c.pure_ok(&main, &["gc"]);
    assert_eq!(
        std::fs::read_dir(main.join(".git/objects/pack"))
            .unwrap()
            .count(),
        0
    );
    c.same(&main, &main, &["cat-file", "-p", "HEAD:a.txt"]);
    c.fsck_clean(src);
}

#[test]
fn environment_alternates_are_relative_to_cwd_and_may_be_quoted() {
    let Some(c) = Ctx::new("env-alt") else { return };
    let dir = c.dir("main");
    c.git_init(&dir, &[]);
    let sep = if cfg!(windows) { ';' } else { ':' };
    let src = c.copy(&format!("some{sep}where"));
    let id = c.git_ok(&src, &["rev-parse", "HEAD"]);
    let path = format!("missing{sep}\"../some{sep}where/.git/objects\"");
    let args = ["cat-file", "-p", id.trim()];
    let run = |tool| {
        c.run_full(
            tool,
            &dir,
            &args,
            None,
            &[("GIT_ALTERNATE_OBJECT_DIRECTORIES", &path)],
        )
    };
    let git = run(Tool::Git);
    assert!(git.ok(), "{}", git.err());
    assert_same(&args, &git, &run(Tool::Pure));
    assert!(!c.pure(&dir, &args).ok());
}

#[test]
fn alternate_depth_limit() {
    let Some(c) = Ctx::new("depth") else { return };
    let main = c.dir("0");
    c.git_init(&main, &[]);
    for i in 1..=7 {
        let alt = c.dir(&i.to_string());
        std::fs::create_dir_all(alt.join("info")).unwrap();
        let prev = if i == 1 {
            main.join(".git/objects")
        } else {
            c.root().join((i - 1).to_string())
        };
        write(&prev, "info/alternates", &format!("{}\n", alt.display()));
        if i >= 6 {
            let id = c
                .run_full(
                    Tool::Git,
                    &main,
                    &["hash-object", "-w", "--stdin"],
                    Some(&[i]),
                    &[("GIT_OBJECT_DIRECTORY", alt.to_str().unwrap())],
                )
                .out();
            let args = ["cat-file", "-t", id.trim()];
            let (g, p) = c.both(&main, &main, &args);
            assert_eq!(g.ok(), i == 6);
            assert_eq!((g.code, g.stdout), (p.code, p.stdout));
        }
    }
}
