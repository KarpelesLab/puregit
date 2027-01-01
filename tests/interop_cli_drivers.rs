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
    // Match across a converted NUL without depending on BSD vs GNU od spacing.
    let driver = c.root().join("textconv");
    write(
        c.root(),
        "textconv",
        r#"#!/bin/sh
tr '\000' ':' < "$1"
"#,
    );
    set_exec(&driver);
    c.git_ok(
        &d,
        &["config", "diff.bin.textconv", driver.to_str().unwrap()],
    );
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
        &["grep", "--textconv", "fgh:xyz"],
        &["grep", "--textconv", "--cached", "abc:def"],
        &["grep", "--textconv", "abc:def", "HEAD"],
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

fn divergent(c: &Ctx, d: &std::path::Path) {
    c.git_init(d, &[]);
    write(
        d,
        ".gitattributes",
        "*.txt merge=custom conflict-marker-size=11\n",
    );
    write(d, "data file.txt", "base\n");
    c.git_ok(d, &["add", "."]);
    c.git_ok(d, &["commit", "-qm", "base"]);
    c.git_ok(d, &["checkout", "-qb", "topic"]);
    write(d, "data file.txt", "theirs\n");
    c.git_ok(d, &["commit", "-qam", "incoming"]);
    c.git_ok(d, &["checkout", "-q", "main"]);
    write(d, "data file.txt", "ours\n");
    c.git_ok(d, &["commit", "-qam", "local"]);
}

#[test]
fn external_merge_clean_conflicted_and_failed() {
    let Some(c) = Ctx::new("mergedriver") else {
        return;
    };
    write(
        c.root(),
        "driver",
        r#"#!/bin/sh
printf '%s %s\n' "$4" "$5" >"$2"
cat "$1" "$3" >>"$2"
exit "$6"
"#,
    );
    let driver = c.root().join("driver");
    set_exec(&driver);
    for status in [0, 1, 129] {
        let (g, p) = (c.dir("g"), c.dir("p"));
        let command = format!("'{}' %O %A %B %L %P {status}", driver.display());
        for d in [&g, &p] {
            divergent(&c, d);
            c.git_ok(d, &["config", "merge.custom.driver", &command]);
        }
        let args = ["merge", "--no-commit", "topic"];
        if status == 129 {
            let before = c.state(&p);
            assert!(!c.pure(&p, &args).ok());
            assert_eq!(c.state(&p), before);
            assert_eq!(std::fs::read(p.join("data file.txt")).unwrap(), b"ours\n");
        } else {
            let (a, b) = c.both(&g, &p, &args);
            assert_eq!(a.code, status, "{}", a.err());
            assert_eq!(b.code, status, "{}", b.err());
            for d in [&g, &p] {
                assert_eq!(
                    std::fs::read(d.join("data file.txt")).unwrap(),
                    b"11 data file.txt\nbase\ntheirs\n"
                );
            }
            assert_eq!(
                c.git_ok(&g, &["ls-files", "-s"]),
                c.git_ok(&p, &["ls-files", "-s"])
            );
            assert_eq!(c.state(&g), c.state(&p));
        }
    }
}

#[test]
fn mergetool_preserves_conflicts_on_failure_and_records_resolution() {
    let Some(c) = Ctx::new("mergetool") else {
        return;
    };
    let (g, p) = (c.dir("g"), c.dir("p"));
    for d in [&g, &p] {
        divergent(&c, d);
        assert!(!c.git(d, &["merge", "topic"]).ok());
        c.git_ok(d, &["config", "merge.tool", "demo"]);
        c.git_ok(d, &["config", "mergetool.demo.trustExitCode", "true"]);
        c.git_ok(
            d,
            &["config", "mergetool.demo.cmd", r#"cp "$REMOTE" "$MERGED""#],
        );
    }
    let file = "data file.txt";
    let before = c.state(&p);
    let original = std::fs::read(p.join(file)).unwrap();
    assert!(
        !c.pure(&p, &["-c", "mergetool.demo.cmd=false", "mergetool", "-y"])
            .ok()
    );
    assert_eq!(c.state(&p), before);
    assert_eq!(std::fs::read(p.join(file)).unwrap(), original);
    let (a, b) = c.both(&g, &p, &["mergetool", "-y", "--", file]);
    assert!(a.ok() && b.ok(), "{} {}", a.err(), b.err());
    assert_eq!(c.state(&g), c.state(&p));
    assert_eq!(std::fs::read(p.join(file)).unwrap(), b"theirs\n");
    assert_eq!(
        std::fs::read(p.join("data file.txt.orig")).unwrap(),
        original
    );
    assert_eq!(
        c.git_ok(&g, &["ls-files", "--resolve-undo"]),
        c.git_ok(&p, &["ls-files", "--resolve-undo"])
    );
}

#[test]
fn difftool_directory_snapshots_include_only_selected_paths() {
    let Some(c) = Ctx::new("dir-diff") else {
        return;
    };
    let d = c.copy("directory");
    write(&d, "a.txt", "change\n");
    write(&d, "dir/d.txt", "new text\n");
    write(&d, "dir/with space", "also changed\n");
    std::os::unix::fs::symlink("../a.txt", d.join("dir/s")).unwrap();
    c.git_ok(&d, &["add", "."]);
    let script = c.root().join("viewer");
    write(
        c.root(),
        "viewer",
        r#"#!/bin/sh
set -eu
test "$#" = 2
for side; do
    (cd "$side"; find . -type f | LC_ALL=C sort | while read -r f; do
        echo "$f"
        cat "$f"
    done)
done
"#,
    );
    set_exec(&script);
    let command = script.to_str().unwrap();
    c.git_ok(
        &d,
        &[
            "config",
            "difftool.demo.cmd",
            &format!("'{command}' \"$LOCAL\" \"$REMOTE\""),
        ],
    );
    for args in [
        &["difftool", "-d", "--no-symlinks", "-x", command, "--cached"][..],
        &[
            "difftool",
            "--dir-diff",
            "--no-symlinks",
            "-t",
            "demo",
            "HEAD",
            "--",
            "dir",
        ],
        &["difftool", "-d", "-x", command, "HEAD", "v1"],
    ] {
        let (g, _) = c.same(&d, &d, args);
        assert!(g.ok(), "{args:?} {}", g.err());
    }
    // Git 2.47.3 aborts in the no-change case. Prove that puregit
    // skips tool startup by choosing a viewer that always fails.
    c.pure_ok(&d, &["difftool", "-d", "-x", "false", "HEAD", "HEAD"]);
    write(
        c.root(),
        "viewer",
        "#!/bin/sh\necho edit > \"$2/a.txt\"\nexit 3\n",
    );
    assert_eq!(
        c.pure(&d, &["difftool", "-d", "-x", command, "HEAD"]).code,
        3
    );
    assert_eq!(std::fs::read(d.join("a.txt")).unwrap(), b"change\n");
    assert!(!std::fs::read_dir(d.join(".git")).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("puregit-tmp-")
    }));
}

#[test]
fn textconv_cache_is_shared_with_git_and_invalidated_by_command() {
    let Some(c) = Ctx::new("text-cache") else {
        return;
    };
    let d = c.copy("text");
    let script = c.root().join("convert");
    write(
        c.root(),
        "convert",
        r#"#!/bin/sh
echo "$1" >>.git/calls
echo "$1"
cat "$2"
"#,
    );
    set_exec(&script);
    let command = |tag: &str| format!("'{}' {tag}", script.display());
    write(&d, ".gitattributes", "*.bin diff=fmt\n");
    write(&d, "data.bin", "first\n");
    c.git_ok(&d, &["add", "."]);
    c.git_ok(&d, &["commit", "-qm", "before"]);
    write(&d, "data.bin", "second\n");
    c.git_ok(&d, &["add", "."]);
    c.git_ok(&d, &["config", "diff.fmt.cachetextconv", "true"]);
    c.git_ok(&d, &["config", "diff.fmt.textconv", &command("one")]);
    let calls = || std::fs::read_to_string(d.join(".git/calls")).unwrap();
    let args = ["diff", "--cached"];
    let original = c.pure_ok(&d, &args);
    assert!(original.contains(" one\n"));
    assert_eq!(calls(), "one\none\n");
    let cache = "refs/notes/textconv/fmt";
    assert_eq!(c.git_ok(&d, &["ls-tree", "-r", cache]).lines().count(), 2);
    assert_eq!(c.git_ok(&d, &args), original);
    c.pure_ok(&d, &["grep", "--cached", "--textconv", "second"]);
    c.pure_ok(&d, &["cat-file", "--textconv", "HEAD:data.bin"]);
    assert_eq!(calls(), "one\none\n");
    c.git_ok(&d, &["config", "diff.fmt.textconv", &command("two")]);
    let other = c.git_ok(&d, &args);
    assert!(other.contains(" two\n"));
    assert_eq!(c.pure_ok(&d, &args), other);
    assert_eq!(calls(), "one\none\ntwo\ntwo\n");
    c.git_ok(&d, &["config", "diff.fmt.textconv", &command("three")]);
    let changed = c.pure_ok(&d, &args);
    assert!(changed.contains(" three\n"));
    assert_eq!(c.git_ok(&d, &args), changed);
    assert_eq!(calls(), "one\none\ntwo\ntwo\nthree\nthree\n");
    assert_eq!(c.git_ok(&d, &["rev-list", "--count", cache]).trim(), "1");
    write(&d, "data.bin", "edited\n");
    c.pure_ok(&d, &["diff"]);
    c.pure_ok(&d, &["diff"]);
    assert_eq!(calls().lines().count(), 8);
    assert_eq!(c.git_ok(&d, &["ls-tree", "-r", cache]).lines().count(), 2);
}

#[test]
fn textconv_in_combined_diffs() {
    let Some(c) = Ctx::new("text-combined") else {
        return;
    };
    let d = c.dir("combined");
    divergent(&c, &d);
    assert!(!c.git(&d, &["merge", "topic"]).ok());
    write(&d, ".gitattributes", "*.txt diff=fmt\n");
    c.git_ok(&d, &["config", "diff.fmt.textconv", "od -An -tx1"]);
    for args in [
        &["diff", "--cc"][..],
        &["diff", "-c"],
        &["diff", "--no-textconv"],
    ] {
        c.same(&d, &d, args);
    }
    write(&d, "data file.txt", "merged\n");
    c.git_ok(&d, &["add", "data file.txt"]);
    c.git_ok(&d, &["commit", "-qm", "resolved"]);
    for args in [
        &["show", "--cc"][..],
        &["show", "-c"],
        &["show", "--no-textconv"],
    ] {
        c.same(&d, &d, args);
    }
}

#[test]
fn mergetool_resolves_deletes_links_and_gitlinks_without_invoking_a_driver() {
    use std::{fs, os::unix::fs::symlink};
    let Some(c) = Ctx::new("mergetool-choice") else {
        return;
    };
    for (mode, answer) in [
        ("100644", "m"),
        ("100644", "d"),
        ("120000", "l"),
        ("120000", "r"),
        ("160000", "l"),
        ("160000", "r"),
    ] {
        let (g, p) = c.pair(&format!("choice-{mode}-{answer}"));
        for d in [&g, &p] {
            c.git_ok(d, &["config", "merge.tool", "demo"]);
            c.git_ok(d, &["config", "mergetool.demo.cmd", "false"]);
            let mut records = String::new();
            for (stage, value) in [(1, "base"), (2, "ours"), (3, "theirs")] {
                if mode == "100644" && stage == 3 {
                    continue;
                }
                let id = if mode == "160000" {
                    format!("{stage:040x}")
                } else {
                    let out = c.run_full(
                        support::Tool::Git,
                        d,
                        &["hash-object", "-w", "--stdin"],
                        Some(value.as_bytes()),
                        &[],
                    );
                    assert!(out.ok());
                    out.out().trim().to_string()
                };
                records.push_str(&format!("{mode} {id} {stage}\titem\n"));
            }
            let out = c.run_full(
                support::Tool::Git,
                d,
                &["update-index", "--index-info"],
                Some(records.as_bytes()),
                &[],
            );
            assert!(out.ok(), "{}", out.err());
            match mode {
                "120000" => symlink("ours", d.join("item")).unwrap(),
                "160000" => write(d, "item/local", "keep"),
                _ => write(d, "item", "ours"),
            }
        }
        let args = ["mergetool", "-y", "--", "item"];
        let before = c.git_ok(&p, &["ls-files", "-s"]);
        let abort = c.run_full(support::Tool::Pure, &p, &args, Some(b"a\n"), &[]);
        assert_eq!(abort.code, 1);
        assert_eq!(c.git_ok(&p, &["ls-files", "-s"]), before);
        let (a, b) = c.both_stdin(&g, &p, &args, format!("{answer}\n").as_bytes());
        assert!(
            a.ok() && b.ok(),
            "{mode} {answer}: {} {} {} {}",
            a.out(),
            a.err(),
            b.out(),
            b.err()
        );
        for args in [["ls-files", "-s"], ["ls-files", "--resolve-undo"]] {
            assert_eq!(c.git_ok(&g, &args), c.git_ok(&p, &args), "{mode} {answer}");
        }
        match mode {
            "120000" => assert_eq!(
                fs::read_link(g.join("item")).unwrap(),
                fs::read_link(p.join("item")).unwrap()
            ),
            "160000" => assert_eq!(fs::read(p.join("item/local")).unwrap(), b"keep"),
            _ => {
                for path in ["item", "item.orig"] {
                    assert_eq!(fs::read(g.join(path)).ok(), fs::read(p.join(path)).ok());
                }
            }
        }
    }
}

#[test]
fn configured_shell_tools_receive_paths_and_snapshots_as_data() {
    let Some(c) = Ctx::new("shell-diff") else {
        return;
    };
    let d = c.copy("repo with spaces");
    let file = "it's a $file.txt";
    write(&d, file, "before\n");
    write(&d, ".gitattributes", "*.txt diff=custom\n");
    c.git_ok(&d, &["add", "."]);
    c.git_ok(&d, &["commit", "-qm", "tracked"]);
    write(&d, file, "after\n");
    for (key, command, args) in [
        (
            "difftool.demo.cmd",
            r#"test -f "$REMOTE" && { cat "$LOCAL" "$REMOTE" | tr a-z A-Z; }"#,
            &["difftool", "-y", "-t", "demo", "--", file][..],
        ),
        (
            "diff.custom.textconv",
            r#"f () { tr a-z A-Z < "$1"; }; f"#,
            &["diff", "--", file],
        ),
        (
            "diff.custom.command",
            r#"f () { printf '%s\n' "$1"; cat "$2" "$5"; }; f"#,
            &["diff", "--", file],
        ),
    ] {
        c.git_ok(&d, &["config", key, command]);
        let (git, _) = c.same(&d, &d, args);
        assert!(git.ok() && !git.stdout.is_empty(), "{key}: {}", git.err());
        c.git_ok(&d, &["config", "--unset", key]);
    }
    assert_eq!(std::fs::read(d.join(file)).unwrap(), b"after\n");
}

#[test]
fn merge_command_pipelines_use_private_snapshots() {
    let Some(c) = Ctx::new("shell-merge") else {
        return;
    };
    for stage in ["driver", "tool"] {
        let (g, p) = (c.dir("g"), c.dir("p"));
        for d in [&g, &p] {
            divergent(&c, d);
            if stage == "driver" {
                c.git_ok(
                    d,
                    &[
                        "config",
                        "merge.custom.driver",
                        r#"printf '%s\n' %P >%A && cat %B | tr a-z A-Z >>%A"#,
                    ],
                );
            } else {
                assert!(!c.git(d, &["merge", "topic"]).ok());
                c.git_ok(
                    d,
                    &[
                        "config",
                        "mergetool.demo.cmd",
                        r#"test -s "$BASE" && cat "$LOCAL" "$REMOTE" | tr a-z A-Z > "$MERGED""#,
                    ],
                );
                c.git_ok(d, &["config", "mergetool.demo.trustExitCode", "true"]);
            }
        }
        let args = if stage == "driver" {
            &["merge", "--no-commit", "topic"][..]
        } else {
            &["mergetool", "-y", "-t", "demo"][..]
        };
        let (a, b) = c.both(&g, &p, args);
        assert!(a.ok() && b.ok(), "{} {}", a.err(), b.err());
        assert_eq!(c.state(&g), c.state(&p));
        let data = std::fs::read(p.join("data file.txt")).unwrap();
        assert_eq!(data, std::fs::read(g.join("data file.txt")).unwrap());
        assert!(data.ends_with(b"THEIRS\n"));
    }
}
