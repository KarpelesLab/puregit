//! Observe hook inputs and resulting repository state in both tools.
#![cfg(all(unix, feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};
use support::{Ctx, Tool, write};

fn hook(dir: &Path, name: &str, run: &str) {
    let path = dir.join(".git/hooks").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("#!/bin/sh\nset -e\n{run}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn compare_trace(g: &Path, p: &Path) {
    assert_eq!(
        fs::read_to_string(g.join(".git/trace")).unwrap(),
        fs::read_to_string(p.join(".git/trace")).unwrap()
    );
}

#[test]
fn commit_snapshots_and_message_edits() {
    let Some(c) = Ctx::new("commit-hooks") else {
        return;
    };
    let (g, p) = c.pair("edit");
    for dir in [&g, &p] {
        hook(
            dir,
            "pre-commit",
            r#"echo "pre $GIT_AUTHOR_NAME $GIT_AUTHOR_DATE $GIT_EDITOR" >>.git/trace
git diff --cached --name-only >>.git/trace
echo "hook output""#,
        );
        hook(
            dir,
            "prepare-commit-msg",
            r#"echo "prepare $*" >>.git/trace
echo prepared >>"$1""#,
        );
        hook(
            dir,
            "commit-msg",
            r#"echo "verify $*" >>.git/trace
echo verified >>"$1""#,
        );
        hook(
            dir,
            "post-commit",
            r#"echo "post $(git rev-parse HEAD)" >>.git/trace
exit 2"#,
        );
        hook(
            dir,
            "post-rewrite",
            r#"echo "rewrite $*" >>.git/trace
cat >>.git/trace"#,
        );
        write(dir, "dir/d.txt", "first\n");
        write(dir, "a.txt", "second\n");
        c.git_ok(dir, &["add", "dir/d.txt"]);
    }
    for args in [
        &["commit", "-m", "partial", "--", "a.txt"][..],
        &["commit", "-nm", "skip checks"],
        &["commit", "--amend", "--no-edit"],
    ] {
        let (a, b) = c.same(&g, &p, args);
        assert_eq!(a.err(), b.err());
        assert!(b.ok(), "{}", b.err());
        compare_trace(&g, &p);
        assert_eq!(c.state(&g), c.state(&p));
    }
}

#[test]
fn pre_commit_can_stage_and_reject_proposed_index() {
    let Some(c) = Ctx::new("commit-veto") else {
        return;
    };
    let (g, p) = c.pair("veto");
    for dir in [&g, &p] {
        hook(dir, "pre-commit", "git add generated");
        hook(dir, "commit-msg", "exit 42");
        write(dir, "a.txt", "edit\n");
        write(dir, "generated", "new\n");
    }
    let before = c.state(&p);
    let args = ["commit", "-am", "test"];
    assert_eq!(c.same(&g, &p, &args).1.code, 1);
    assert_eq!(before, c.state(&p));
    assert!(!p.join(".git/index.lock").exists());
    for dir in [&g, &p] {
        fs::remove_file(dir.join(".git/hooks/commit-msg")).unwrap();
    }
    assert!(c.same(&g, &p, &args).1.ok());
    assert_eq!(c.state(&g), c.state(&p));
    assert_eq!(c.git_ok(&p, &["show", "HEAD:generated"]), "new\n");
}

#[test]
fn hook_command_custom_directory_and_trust() {
    let Some(c) = Ctx::new("hook-dir") else {
        return;
    };
    let (g, p) = c.pair("dir");
    let shared = c.dir("hooks");
    for dir in [&g, &p] {
        hook(dir, "post-update", r#"echo "$GIT_PREFIX $*" >>.git/trace"#);
        fs::copy(
            dir.join(".git/hooks/post-update"),
            shared.join("post-update"),
        )
        .unwrap();
        c.git_ok(dir, &["config", "core.hooksPath", shared.to_str().unwrap()]);
    }
    let args = ["hook", "run", "post-update", "--", "a b", "$HOME"];
    assert!(c.same(&g.join("dir"), &p.join("dir"), &args).1.ok());
    compare_trace(&g, &p);
    assert!(
        c.same(&g, &p, &["hook", "run", "--ignore-missing", "pre-commit"])
            .1
            .ok()
    );
    fs::remove_file(p.join(".git/trace")).unwrap();
    assert!(
        !c.run_full(
            Tool::Pure,
            &p,
            &args,
            None,
            &[("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")]
        )
        .ok()
    );
    c.git_ok(&p, &["config", "--unset", "core.hooksPath"]);
    fs::rename(p.join(".git/hooks/post-update"), p.join("program")).unwrap();
    symlink("../../program", p.join(".git/hooks/post-update")).unwrap();
    assert!(!c.pure(&p, &args).ok());
    assert!(!p.join(".git/trace").exists());
}

#[test]
fn checkout_and_pre_rebase() {
    let Some(c) = Ctx::new("switch-hooks") else {
        return;
    };
    let (g, p) = c.pair("switch");
    for d in [&g, &p] {
        hook(d, "post-checkout", "echo \"checkout $*\" >>.git/trace");
        hook(d, "pre-rebase", "echo \"rebase $*\" >>.git/trace; exit 4");
    }
    for args in [
        &["switch", "-c", "side", "HEAD^"][..],
        &["checkout", "--", "a.txt"],
        &["restore", "--staged", "a.txt"],
        &["checkout", "main"],
    ] {
        assert!(c.same(&g, &p, args).1.ok());
        compare_trace(&g, &p);
    }
    let args = ["rebase", "main", "side"];
    assert_eq!(c.same_err(&g, &p, &args).1.code, 1);
    compare_trace(&g, &p);
    assert!(!p.join(".git/rebase-merge").exists());
    assert!(c.pure(&p, &["rebase", "--no-verify", "main", "side"]).ok());
}

#[test]
fn merge_veto_leaves_resumable_state() {
    let Some(c) = Ctx::new("merge-hooks") else {
        return;
    };
    let (g, p) = c.pair("merge");
    for d in [&g, &p] {
        c.git_ok(d, &["switch", "-c", "side"]);
        write(d, "side", "1");
        c.git_ok(d, &["add", "side"]);
        c.git_ok(d, &["commit", "-m", "side"]);
        c.git_ok(d, &["switch", "main"]);
        hook(d, "pre-merge-commit", "echo pre >>.git/trace; exit 1");
        hook(
            d,
            "prepare-commit-msg",
            r#"echo "prepare $*" >>.git/trace; echo edited >>"$1""#,
        );
        hook(d, "commit-msg", "echo commit-msg >>.git/trace");
        hook(d, "post-merge", r#"echo "post $*" >>.git/trace; exit 3"#);
    }
    let args = ["merge", "--no-ff", "--no-edit", "side"];
    assert_eq!(c.same_err(&g, &p, &args).1.code, 1);
    compare_trace(&g, &p);
    assert_eq!(c.state(&g), c.state(&p));
    assert!(p.join(".git/MERGE_HEAD").exists());
    assert!(c.same(&g, &p, &["merge", "--abort"]).1.ok());
    assert!(
        c.same(
            &g,
            &p,
            &["merge", "--no-ff", "--no-edit", "--no-verify", "side"]
        )
        .1
        .ok()
    );
    compare_trace(&g, &p);
    assert_eq!(c.state(&g), c.state(&p));
    for d in [&g, &p] {
        c.git_ok(d, &["reset", "--hard", "HEAD^"]);
        hook(d, "pre-merge-commit", "echo pre >>.git/trace");
    }
    assert!(c.same(&g, &p, &args).1.ok());
    compare_trace(&g, &p);
    assert_eq!(c.state(&g), c.state(&p));
}

#[cfg(feature = "server")]
#[test]
fn push_input_and_veto() {
    let Some(c) = Ctx::new("push-hooks") else {
        return;
    };
    let (g, p) = c.pair("push");
    for d in [&g, &p] {
        c.git_ok(d, &["init", "--bare", "dest.git"]);
        c.git_ok(d, &["remote", "add", "dest", "./dest.git"]);
        hook(
            d,
            "pre-push",
            r#"echo "$*" >>.git/trace; cat >>.git/trace; exit 10"#,
        );
    }
    for source in ["main", "HEAD:refs/heads/other"] {
        assert_eq!(c.same_err(&g, &p, &["push", "dest", source]).1.code, 1);
        compare_trace(&g, &p);
        assert_eq!(c.git_ok(&p.join("dest.git"), &["for-each-ref"]), "");
    }
    assert!(
        c.same(&g, &p, &["push", "--no-verify", "dest", "main"])
            .1
            .ok()
    );
    assert_eq!(
        c.same_err(&g, &p, &["push", "-d", "dest", "main"]).1.code,
        1
    );
    compare_trace(&g, &p);
}

fn receive_hook(repo: &Path, name: &str, script: &str) {
    let path = repo.join("hooks").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("#!/bin/sh\nset -e\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn receive_hooks_see_quarantined_objects_and_selected_options() {
    let Some(c) = Ctx::new("receive-hooks") else {
        return;
    };
    let (g, p) = c.pair("hooks");
    let modern = c
        .git_ok(&g, &["--version"])
        .starts_with("git version 2.55.");
    for d in [&g, &p] {
        let dest = d.join("remote.git");
        c.git_ok(d, &["init", "--bare", "-b", "main", "remote.git"]);
        c.git_ok(&dest, &["config", "receive.advertisePushOptions", "true"]);
        c.git_ok(d, &["config", "push.pushOption", "configured"]);
        for name in ["pre-receive", "post-receive"] {
            receive_hook(
                &dest,
                name,
                r#"echo "${0##*/} $GIT_PUSH_OPTION_COUNT $GIT_PUSH_OPTION_0 $GIT_PUSH_OPTION_1" >>trace
while read old new name; do
    echo "$old $new $name" >>trace
    git cat-file -t "$new" >>trace
done"#,
            );
        }
        receive_hook(
            &dest,
            "update",
            r#"echo "update $* $GIT_PUSH_OPTION_COUNT" >>trace
git cat-file -t "$3" >>trace
test "$1" != refs/heads/deny"#,
        );
        receive_hook(
            &dest,
            "post-update",
            r#"echo "post-update $*" >>trace; exit 21"#,
        );
        if modern {
            receive_hook(
                &dest,
                "reference-transaction",
                r#"echo "transaction $*" >>trace; cat >>trace"#,
            );
        }
    }
    for args in [
        &[
            "push",
            "-o",
            "test value",
            "--push-option=second=one",
            "./remote.git",
            "main",
        ][..],
        &["push", "./remote.git", "feature", "main:deny"],
    ] {
        let (git, pure) = c.same(&g, &p, args);
        assert_eq!(
            git.code,
            i32::from(args.contains(&"main:deny")),
            "{args:?}: {}",
            pure.err()
        );
        assert_eq!(
            fs::read_to_string(g.join("remote.git/trace")).unwrap(),
            fs::read_to_string(p.join("remote.git/trace")).unwrap(),
            "{args:?}"
        );
        assert_eq!(
            c.git_ok(&g.join("remote.git"), &["show-ref"]),
            c.git_ok(&p.join("remote.git"), &["show-ref"])
        );
    }
}

#[test]
fn pre_receive_and_transaction_rejections_keep_refs_unchanged() {
    let Some(c) = Ctx::new("receive-decline") else {
        return;
    };
    let local = c.copy("work");
    let dest = local.join("dest.git");
    c.git_ok(&local, &["init", "--bare", "dest.git"]);
    let tip = c.git_ok(&local, &["rev-parse", "main"]);
    let args = &["push", "./dest.git", "main"];
    let unsupported = c.pure(&local, &["push", "-ox", "./dest.git", "main"]);
    assert!(unsupported.err().contains("does not support push options"));
    receive_hook(
        &dest,
        "pre-receive",
        r#"test -n "$GIT_QUARANTINE_PATH"
read old new ref
git cat-file -t "$new" >seen
exit 1"#,
    );
    let decline = c.pure(&local, args);
    assert_eq!(decline.code, 1, "{}", decline.err());
    assert!(decline.err().contains("pre-receive hook declined"));
    assert_eq!(fs::read_to_string(dest.join("seen")).unwrap(), "commit\n");
    assert!(!c.git(&dest, &["cat-file", "-e", tip.trim()]).ok());
    assert!(fs::read_dir(dest.join("objects")).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("incoming-")
    }));
    fs::remove_file(dest.join("hooks/pre-receive")).unwrap();
    receive_hook(
        &dest,
        "reference-transaction",
        r#"echo "$1" >>events; test "$1" != prepared"#,
    );
    assert_eq!(c.pure(&local, args).code, 1);
    assert_eq!(c.git_ok(&dest, &["for-each-ref"]), "");
    assert_eq!(
        fs::read_to_string(dest.join("events")).unwrap(),
        "preparing\nprepared\naborted\n"
    );
    assert!(!dest.join("refs/heads/main.lock").exists());
    assert!(!c.git(&dest, &["cat-file", "-e", tip.trim()]).ok());
}

#[cfg(feature = "server")]
#[test]
fn git_sends_options_through_puregit_receive_pack() {
    let Some(c) = Ctx::new("receive-options") else {
        return;
    };
    let d = c.copy("work");
    c.git_ok(&d, &["init", "--bare", "remote.git"]);
    let dest = d.join("remote.git");
    c.git_ok(&dest, &["config", "receive.advertisePushOptions", "true"]);
    receive_hook(
        &dest,
        "pre-receive",
        r#"echo "$GIT_PUSH_OPTION_COUNT $GIT_PUSH_OPTION_0" >>trace; cat >/dev/null"#,
    );
    let service = format!(
        "--receive-pack='{}' receive-pack",
        env!("CARGO_BIN_EXE_puregit").replace('\'', "'\"'\"'")
    );
    for (source, opt) in [("feature", "new branch"), (":feature", "remove")] {
        c.git_ok(&d, &["push", &service, "-o", opt, "./remote.git", source]);
    }
    assert_eq!(
        fs::read_to_string(dest.join("trace")).unwrap(),
        "1 new branch\n1 remove\n"
    );
}
