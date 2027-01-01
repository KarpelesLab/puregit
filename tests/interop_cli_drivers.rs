#![cfg(all(unix, feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::{Ctx, set_exec, write};

#[test]
fn textconv_search_history_and_stats() {
    let Some(c) = Ctx::new("textconv") else {
        return;
    };
    let d = c.copy("r");
    write(&d, ".gitattributes", "*.bin diff=bin\n");
    write(&d, "example.bin", "abc\0def\n");
    c.git_ok(&d, &["config", "diff.bin.textconv", "od -An -tx1"]);
    c.git_ok(&d, &["config", "diff.bin.binary", "true"]);
    c.git_ok(&d, &["add", "."]);
    c.git_ok(&d, &["commit", "-qm", "binary"]);
    write(&d, "example.bin", "fgh\0xyz\n");
    for args in [
        &["diff"][..],
        &["diff", "--no-textconv"],
        &["diff", "--stat", "-p"],
        &["diff", "--numstat"],
        &["diff-files", "-p"],
        &["diff-files", "-p", "--textconv"],
        &["log", "-p", "-1"],
        &["log", "-p", "-1", "--no-textconv"],
        &["show", "HEAD:example.bin"],
        &["show", "--textconv", "HEAD:example.bin"],
        &["cat-file", "--textconv", "HEAD:example.bin"],
        &["grep", "--textconv", "66 67"],
        &["grep", "--textconv", "--cached", "61 62"],
        &["grep", "--textconv", "61 62", "HEAD"],
    ] {
        let (g, _) = c.same(&d, &d, args);
        assert!(g.ok(), "{args:?} {}", g.err());
    }
}

#[test]
fn external_diff_parameters_and_environment() {
    let Some(c) = Ctx::new("extdiff") else { return };
    let d = c.copy("r");
    let driver = c.root().join("diff-script");
    write(
        c.root(),
        "diff-script",
        r#"#!/bin/sh
echo "$1 $3 $4 $6 $7 $GIT_DIFF_PATH_COUNTER/$GIT_DIFF_PATH_TOTAL"
cat "$2" "$5"
"#,
    );
    set_exec(&driver);
    let command = driver.to_str().unwrap();
    write(&d, ".gitattributes", "*.txt diff=example\n");
    write(&d, "a.txt", "new\n");
    write(&d, "dir/d.txt", "second file\n");
    c.git_ok(&d, &["config", "diff.example.command", command]);
    for args in [
        &["diff"][..],
        &["diff", "--no-ext-diff"],
        &["diff", "--name-only"],
        &["diff", "--exit-code"],
        &["diff-files", "-p", "--ext-diff"],
    ] {
        c.same(&d, &d, args);
    }
    c.git_ok(&d, &["config", "--unset", "diff.example.command"]);
    c.git_ok(&d, &["config", "diff.external", command]);
    c.same(&d, &d, &["diff"]);
    c.git_ok(&d, &["add", "."]);
    c.same(&d, &d, &["diff", "--cached"]);
    assert!(!std::fs::read_dir(d.join(".git")).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("puregit-tmp-")
    }));
}

#[test]
fn difftool_with_explicit_and_configured_viewers() {
    let Some(c) = Ctx::new("difftool") else {
        return;
    };
    let d = c.copy("d");
    write(&d, "a.txt", "different\n");
    c.git_ok(
        &d,
        &["config", "difftool.demo.cmd", r#"cat "$LOCAL" "$REMOTE""#],
    );
    c.git_ok(&d, &["config", "diff.tool", "demo"]);
    for args in [
        &["difftool", "-y", "-x", "cat", "--", "a.txt"][..],
        &["difftool", "--no-prompt", "--tool=demo", "--", "a.txt"],
        &["difftool", "-y", "v1", "HEAD", "--", "a.txt"],
    ] {
        let (g, _) = c.same(&d, &d, args);
        assert!(g.ok() && !g.stdout.is_empty(), "{args:?} {}", g.err());
    }
    assert_eq!(std::fs::read(d.join("a.txt")).unwrap(), b"different\n");
}
