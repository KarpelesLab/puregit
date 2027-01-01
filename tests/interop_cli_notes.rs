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

#[test]
fn rewrite_modes_and_amend() {
    let Some(ctx) = Ctx::new("notes-rewrite") else {
        return;
    };
    for mode in ["concatenate", "cat_sort_uniq", "ignore", "overwrite"] {
        let g = fixture(&ctx, "git");
        let p = fixture(&ctx, "pure");
        for d in [&g, &p] {
            ctx.git_ok(d, &["notes", "add", "-m", "z\ncommon\na", "HEAD^"]);
            ctx.git_ok(d, &["notes", "add", "-m", "first\ncommon", "HEAD"]);
            ctx.git_ok(
                d,
                &["notes", "--ref=review", "add", "-m", "review", "HEAD^"],
            );
            ctx.git_ok(d, &["config", "notes.rewriteRef", "refs/notes/*"]);
            ctx.git_ok(d, &["config", "notes.rewriteMode", mode]);
        }
        let rev = |name| ctx.git_ok(&g, &["rev-parse", name]).trim().to_owned();
        let input = format!("{} {} extra field\n", rev("HEAD^"), rev("HEAD"));
        let args = ["notes", "copy", "--for-rewrite=rebase"];
        let (a, b) = ctx.both_stdin(&g, &p, &args, input.as_bytes());
        assert_same(&args, &a, &b);
        assert!(b.ok(), "{}", b.err());
        ctx.same(&g, &p, &["show-ref"]);
        ctx.same(&g, &p, &["notes", "show"]);
        ctx.same(&g, &p, &["notes", "--ref=review", "show"]);
        ctx.same(&g, &p, &["commit", "--amend", "-qm", "amended"]);
        ctx.same(&g, &p, &["notes", "show"]);
        ctx.same(&g, &p, &["show-ref"]);
        ctx.same(
            &g,
            &p,
            &["commit", "--amend", "--no-post-rewrite", "-qm", "without"],
        );
        ctx.same(&g, &p, &["show-ref"]);
    }
}

#[test]
fn notes_follow_rebase() {
    let Some(ctx) = Ctx::new("notes-rebase") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    for d in [&g, &p] {
        ctx.git_ok(d, &["reset", "--hard", "-q"]);
        ctx.git_ok(d, &["switch", "-qc", "topic", "HEAD^"]);
        ctx.git_ok(d, &["config", "notes.rewriteRef", "refs/notes/commits"]);
        for n in ["a", "b"] {
            write(d, n, "change");
            ctx.git_ok(d, &["add", n]);
            ctx.git_ok(d, &["commit", "-qm", n]);
            ctx.git_ok(d, &["notes", "add", "-m", n]);
        }
    }
    let (_, b) = ctx.same(&g, &p, &["rebase", "-q", "main"]);
    assert!(b.ok(), "{}", b.err());
    for rev in ["HEAD", "HEAD^"] {
        ctx.same(&g, &p, &["notes", "show", rev]);
    }
    ctx.same(&g, &p, &["show-ref"]);
}

#[test]
fn notes_rewrite_waits_for_resolution() {
    let Some(ctx) = Ctx::new("notes-stop") else {
        return;
    };
    for action in ["--continue", "--abort"] {
        let g = fixture(&ctx, "git");
        let p = fixture(&ctx, "pure");
        for d in [&g, &p] {
            ctx.git_ok(d, &["reset", "--hard", "-q"]);
            ctx.git_ok(d, &["switch", "-qc", "topic", "HEAD^"]);
            ctx.git_ok(d, &["config", "notes.rewriteRef", "refs/notes/commits"]);
            write(d, "file", "topic change");
            ctx.git_ok(d, &["commit", "-qam", "topic"]);
            ctx.git_ok(d, &["notes", "add", "-m", "a review"]);
        }
        let (a, b) = ctx.both(&g, &p, &["rebase", "main"]);
        assert!(!a.ok() && !b.ok());
        ctx.same(&g, &p, &["notes", "list"]);
        if action == "--continue" {
            for d in [&g, &p] {
                write(d, "file", "resolution\n");
                ctx.git_ok(d, &["add", "file"]);
            }
        }
        for (tool, d) in [(Tool::Git, &g), (Tool::Pure, &p)] {
            let o = ctx.run_full(
                tool,
                d,
                &["rebase", action],
                None,
                &[("GIT_EDITOR", "true")],
            );
            assert!(o.ok(), "{}", o.err());
        }
        ctx.same(&g, &p, &["notes", "show"]);
        ctx.same(&g, &p, &["show-ref"]);
    }
}

#[test]
fn notes_on_fixups_follow_final_commit() {
    let Some(ctx) = Ctx::new("notes-meld") else {
        return;
    };
    let g = fixture(&ctx, "git");
    let p = fixture(&ctx, "pure");
    for d in [&g, &p] {
        ctx.git_ok(d, &["reset", "--hard", "-q"]);
        ctx.git_ok(d, &["switch", "-qc", "topic", "HEAD^"]);
        ctx.git_ok(d, &["config", "notes.rewriteRef", "refs/notes/commits"]);
        for (n, subject) in [("a", "feature"), ("b", "fixup! feature")] {
            write(d, n, "change");
            ctx.git_ok(d, &["add", n]);
            ctx.git_ok(d, &["commit", "-qm", subject]);
            ctx.git_ok(d, &["notes", "add", "-m", n]);
        }
    }
    for (tool, d) in [(Tool::Git, &g), (Tool::Pure, &p)] {
        let o = ctx.run_full(
            tool,
            d,
            &["rebase", "-i", "--autosquash", "main"],
            None,
            &[("GIT_SEQUENCE_EDITOR", "true")],
        );
        assert!(o.ok(), "{}", o.err());
    }
    ctx.same(&g, &p, &["notes", "show"]);
    ctx.same(&g, &p, &["show-ref"]);
}
