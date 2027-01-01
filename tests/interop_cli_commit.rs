//! Commit options are compared by their output, exact object ids and index.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::{Ctx, Tool, write};

#[test]
fn file_author_signoff_and_amend() {
    let Some(c) = Ctx::new("commit-options") else {
        return;
    };
    let (g, p) = c.pair("options");
    for dir in [&g, &p] {
        write(dir, "a.txt", "changed\n");
        write(dir, "msg", "\nsubject  \n\n\nbody\n# untouched\n");
    }
    for args in [
        &[
            "commit",
            "-as",
            "--author=Other Author <other@example.org>",
            "--date",
            "2022-09-08T13:12:11+09:00",
            "-F",
            "msg",
        ][..],
        &["commit", "--amend", "--no-edit", "--signoff"],
        &["commit", "--amend", "--reset-author", "-m", "amended"],
        &["commit", "-m", "msg", "-F", "msg"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(c.state(&g), c.state(&p), "{args:?}");
    }
    let args = ["commit", "--allow-empty", "-F", "-"];
    for (t, d) in [(Tool::Git, &g), (Tool::Pure, &p)] {
        assert!(
            c.run_full(t, d, &args, Some(b"from stdin\n\nbody\n"), &[])
                .ok()
        );
    }
    assert_eq!(c.state(&g), c.state(&p));
}

#[test]
fn path_commit_and_include() {
    let Some(c) = Ctx::new("path-commit") else {
        return;
    };
    let (g, p) = c.pair("selected");
    for dir in [&g, &p] {
        write(dir, "a.txt", "staged\n");
        write(dir, "dir/d.txt", "to be staged\n");
        write(dir, "new", "new file\n");
        c.git_ok(dir, &["add", "a.txt", "new"]);
        write(dir, "a.txt", "work tree\n");
        std::fs::remove_file(dir.join("dir/sub/c.txt")).unwrap();
    }
    for args in [
        &["commit", "-m", "paths", "--", "dir"][..],
        &["commit", "-m", "missing", "--", "unknown"],
        &["commit", "--amend", "--only", "-m", "changed message"],
        &["commit", "-i", "-m", "include", "a.txt"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(c.state(&g), c.state(&p), "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn editor_success_and_failed_commit_preserve_index() {
    use std::os::unix::fs::PermissionsExt;
    let Some(c) = Ctx::new("editor") else { return };
    let (g, p) = c.pair("editor");
    let editor = c.root().join("edit-message");
    std::fs::write(
        &editor,
        "#!/bin/sh\nprintf 'from editor\\n# hidden\\n' > \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (tool, dir) in [(Tool::Git, &g), (Tool::Pure, &p)] {
        write(dir, "a.txt", "change\n");
        let before = c.state(dir);
        let result = c.run_full(
            tool,
            dir,
            &["commit", "-a"],
            None,
            &[("GIT_EDITOR", "false")],
        );
        assert_eq!(result.code, 1);
        assert_eq!(before, c.state(dir));
        assert!(!dir.join(".git/index.lock").exists());
        let result = c.run_full(
            tool,
            dir,
            &["commit", "-a"],
            None,
            &[("GIT_EDITOR", editor.to_str().unwrap())],
        );
        assert!(result.ok(), "{}", result.err());
    }
    assert_eq!(c.state(&g), c.state(&p));
}

#[test]
fn amend_a_merge_preserves_all_parents() {
    let Some(c) = Ctx::new("amend-merge") else {
        return;
    };
    let (g, p) = c.pair("merge");
    for dir in [&g, &p] {
        c.git_ok(dir, &["checkout", "-qb", "topic-amend"]);
        write(dir, "new-file", "hi\n");
        c.git_ok(dir, &["add", "new-file"]);
        c.git_ok(dir, &["commit", "-qm", "side"]);
        c.git_ok(dir, &["checkout", "-q", "main"]);
        c.git_ok(dir, &["merge", "--no-ff", "-m", "merge", "topic-amend"]);
    }
    c.same(&g, &p, &["commit", "--amend", "-m", "new merge"]);
    assert_eq!(c.state(&g), c.state(&p));
}
