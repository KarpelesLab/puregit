//! Notes histories and display must interoperate in both directions.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::PathBuf;
use support::*;

fn fixture(ctx: &Ctx, name: &str) -> PathBuf {
    let d = ctx.dir(name);
    ctx.git_init(&d, &[]);
    for s in ["first", "second"] {
        write(&d, "file", s);
        ctx.git_ok(&d, &["add", "."]);
        ctx.git_ok(&d, &["commit", "-qm", s]);
    }
    write(&d, "file", "uncommitted");
    d
}

#[test]
fn notes_history_and_display() {
    let Some(ctx) = Ctx::new("notes") else { return };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    let index = std::fs::read(p.join(".git/index")).unwrap();
    for args in [
        &["notes", "list"][..],
        &["notes", "add", "-m", " first  ", "-m", "second"],
        &["notes", "append", "-m", "another"],
        &["notes", "copy", "HEAD", "HEAD^"],
        &["notes", "add", "-f", "-m", "replacement"],
        &["notes", "--ref=review", "add", "-m", "good"],
        &["notes", "--ref=notes/review", "get-ref"],
        &["notes", "show"],
        &["notes", "list", "HEAD^"],
        &["log"],
        &["log", "--pretty=medium"],
        &["log", "--notes", "--notes=review"],
        &["log", "--oneline", "--notes"],
        &["log", "--format=%s%n%N"],
        &["log", "--no-notes", "--format=%N"],
        &["log", "--notes=review", "--format=%N"],
        &["show", "--notes=review", "--notes"],
        &["show", "--no-notes"],
        &["show"],
        &["notes", "remove", "HEAD", "HEAD^"],
    ] {
        assert!(ctx.same(&g, &p, args).0.ok(), "{args:?}");
        assert_eq!(
            ctx.git_ok(&g, &["show-ref"]),
            ctx.git_ok(&p, &["show-ref"]),
            "{args:?}"
        );
        ctx.same(&g, &p, &["notes", "list"]);
    }
    ctx.same(&g, &p, &["notes", "show"]);
    assert_eq!(index, std::fs::read(p.join(".git/index")).unwrap());
    assert_eq!(std::fs::read(p.join("file")).unwrap(), b"uncommitted");
}

#[test]
fn concurrent_updates_and_editor_errors_preserve_data() {
    use puregit::{Repository, notes::Notes, object::Object};
    let Some(ctx) = Ctx::new("notes-conflict") else {
        return;
    };
    let d = fixture(&ctx, "repo");
    let repo = Repository::open(&d).unwrap();
    let id = repo.head_id().unwrap();
    let Object::Commit(commit) = repo.read_object(&id).unwrap() else {
        panic!()
    };
    let mut old = Notes::open(&repo, "refs/notes/commits").unwrap();
    old.set(id, b"stale").unwrap();
    ctx.git_ok(&d, &["notes", "add", "-m", "winner"]);
    assert!(
        old.commit(commit.author, commit.committer, b"stale".to_vec())
            .is_err()
    );
    assert!(!ctx.pure(&d, &["notes", "add", "-m", "lost"]).ok());
    assert!(!ctx.pure(&d, &["notes", "remove", "HEAD", "HEAD^"]).ok());
    write(&d, ".git/NOTES_EDITMSG", "existing");
    assert!(
        !ctx.run_full(
            Tool::Pure,
            &d,
            &["notes", "edit"],
            None,
            &[("GIT_EDITOR", "false")]
        )
        .ok()
    );
    assert_eq!(
        std::fs::read(d.join(".git/NOTES_EDITMSG")).unwrap(),
        b"existing"
    );
    assert_eq!(ctx.pure_ok(&d, &["notes", "show"]), "winner\n");
    ctx.git_ok(&d, &["fsck", "--no-dangling"]);
}
