//! Exercise patch series in both directions with real Git.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::PathBuf;
use support::*;

fn history(ctx: &Ctx) -> PathBuf {
    let d = ctx.dir("source");
    ctx.git_init(&d, &[]);
    write(&d, "file", "alpha\n");
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "first one"]);
    write(&d, "file", "alpha\nsecond\n");
    ctx.git_ok(
        &d,
        &[
            "commit",
            "-qam",
            "fix: feature #2, good!",
            "-m",
            "this is my body",
        ],
    );
    write(&d, "file", "alpha\nsecond\nx\n");
    ctx.git_ok_env(
        &d,
        &[
            "commit",
            "-qam",
            "café 日本語",
            "-m",
            "body wörld",
            "--author=Tést, Joe <test@example.org>",
        ],
        &[("GIT_AUTHOR_DATE", "1710123840 +0930")],
    );
    std::fs::write(d.join("binary"), b"hi\0bytes\n").unwrap();
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["commit", "-qm", "new binary"]);
    d
}

// DEFLATE implementations can choose different valid representations.
fn decoded(bytes: &[u8]) -> Vec<u8> {
    let mark = b"GIT binary patch\n";
    let Some(pos) = bytes.windows(mark.len()).position(|s| s == mark) else {
        return bytes.to_vec();
    };
    let (a, rest) = puregit::patch::Binary::parse(&bytes[pos + mark.len()..], 1024).unwrap();
    let (b, rest) = puregit::patch::Binary::parse(rest, 1024).unwrap();
    [&bytes[..pos], format!("{a:?}{b:?}").as_bytes(), rest].concat()
}

#[test]
fn series_output() {
    let Some(ctx) = Ctx::new("series") else {
        return;
    };
    let d = history(&ctx);
    for extra in [
        &["--root"][..],
        &["--root", "--", "file"],
        &["-1", "HEAD~", "--no-stat"],
        &["-1", "--zero-commit", "-n"],
        &["HEAD~2", "--full-index", "--no-numbered"],
        &[
            "HEAD~3..HEAD~",
            "-v2",
            "--start-number=3",
            "--subject-prefix=RFC",
            "-s",
        ],
        &[
            "-3",
            "--cc=a",
            "--to=x",
            "--to=y",
            "--add-header=X-Test: check",
            "--from=Us <us@test.org>",
        ],
        &["--root", "--no-binary", "-k", "--signature=test"],
    ] {
        let args = [&["format-patch", "--stdout", "--no-signature"][..], extra].concat();
        let (mut g, mut p) = ctx.both(&d, &d, &args);
        g.stdout = decoded(&g.stdout);
        p.stdout = decoded(&p.stdout);
        assert_same(&args, &g, &p);
    }
    let args = ["format-patch", "--root", "--no-signature", "--stdout"];
    let series = ctx.pure(&d, &args);
    let to = ctx.dir("dest");
    ctx.git_init(&to, &[]);
    let result = ctx.run_full(Tool::Git, &to, &["am"], Some(&series.stdout), &[]);
    assert!(result.ok(), "{} {}", result.out(), result.err());
    assert_eq!(
        ctx.git_ok(&d, &["rev-parse", "HEAD"]),
        ctx.git_ok(&to, &["rev-parse", "HEAD"])
    );
}

#[test]
fn series_files() {
    let Some(ctx) = Ctx::new("series-files") else {
        return;
    };
    let d = history(&ctx);
    for (i, opts) in [
        &["--start-number=3", "-v2", "--suffix=.diff"][..],
        &["--numbered-files"],
    ]
    .iter()
    .enumerate()
    {
        let args = [
            &["format-patch", "--root", "--no-signature", "-o", "out"][..],
            opts,
        ]
        .concat();
        let paths = ctx.git_ok(&d, &args);
        let saved = format!("saved-{i}");
        std::fs::rename(d.join("out"), d.join(&saved)).unwrap();
        assert_eq!(paths, ctx.pure_ok(&d, &args));
        for path in paths.lines() {
            assert_eq!(
                decoded(&std::fs::read(d.join(path)).unwrap()),
                decoded(
                    &std::fs::read(d.join(&saved).join(path.strip_prefix("out/").unwrap()))
                        .unwrap()
                )
            );
        }
        let first = paths.lines().next().unwrap();
        write(&d, first, "save this");
        assert!(!ctx.pure(&d, &args).ok());
        assert_eq!(std::fs::read(d.join(first)).unwrap(), b"save this");
        std::fs::remove_dir_all(d.join("out")).unwrap();
    }
}

#[test]
fn split_and_extract() {
    let Some(ctx) = Ctx::new("mail-info") else {
        return;
    };
    let d = history(&ctx);
    let g = ctx.dir("git");
    let p = ctx.dir("pure");
    let series = ctx
        .git(
            &d,
            &[
                "format-patch",
                "--stdout",
                "--root",
                "--from=Us <us@example.com>",
                "--add-header=Message-ID: <1234@example.com>",
            ],
        )
        .stdout;
    let args = ["mailsplit", "-d5", "-f2", "-o."];
    let (a, b) = ctx.both_stdin(&g, &p, &args, &series);
    assert_same(&args, &a, &b);
    let check = |input: &[u8], opt: &str| {
        let args = ["mailinfo", opt, "msg", "patch"];
        let (a, b) = ctx.both_stdin(&g, &p, &args, input);
        assert_same(&args, &a, &b);
        for name in ["msg", "patch"] {
            assert_eq!(
                std::fs::read_to_string(g.join(name)).unwrap(),
                std::fs::read_to_string(p.join(name)).unwrap(),
                "{name} {opt}"
            );
        }
    };
    for i in 3..=6 {
        let name = format!("{i:05}");
        let bytes = std::fs::read(g.join(&name)).unwrap();
        assert_eq!(bytes, std::fs::read(p.join(&name)).unwrap());
        for opt in ["-u", "-k", "-b", "-m"] {
            check(&bytes, opt);
        }
    }
    for option in ["--attach", "--inline", "--no-stat"] {
        check(
            &ctx.git(&d, &["format-patch", "--stdout", "-1", "HEAD~2", option])
                .stdout,
            "-u",
        );
    }
    check(b"From: Example <a@b>\nSubject: Re: [list] [PATCH] =?UTF-8?B?Y2Fmw6k=?=\nContent-Transfer-Encoding: quoted-printable\n\nmy =C3=A9\n---\nhello\n","-b");
    check(b"From: Example <a@b>\nSubject: test\nContent-Transfer-Encoding: base64\n\naGVsbG8KLS0tCmJ5ZQo=\n","-u");
}

#[test]
fn apply_series() {
    let Some(ctx) = Ctx::new("am") else { return };
    let d = history(&ctx);
    for (extra, flag) in [
        ("--no-signature", "--utf8"),
        ("--attach", "-s"),
        ("--inline", "--committer-date-is-author-date"),
        ("--no-stat", "-k"),
        ("--from=Us <us@ex.org>", "--ignore-date"),
    ] {
        let series = ctx.git(&d, &["format-patch", "--stdout", "--root", extra]);
        let g = ctx.dir("git");
        let p = ctx.dir("pure");
        ctx.git_init(&g, &[]);
        ctx.git_init(&p, &[]);
        let args = ["am", flag];
        let (a, b) = ctx.both_stdin(&g, &p, &args, &series.stdout);
        assert_same(&args, &a, &b);
        assert!(b.ok(), "{} {}", b.out(), b.err());
        // --ignore-date uses the wall clock even under GIT_AUTHOR_DATE.
        let history = if flag == "--ignore-date" {
            for dst in [&g, &p] {
                let times = ctx.git_ok(dst, &["log", "--format=%at"]);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                assert!(
                    times
                        .lines()
                        .all(|s| s.parse::<u64>().unwrap().abs_diff(now) < 60)
                );
            }
            &["log", "--format=%T %an %ae %ct %B"][..]
        } else {
            &["rev-parse", "HEAD"]
        };
        for args in [history, &["status", "--porcelain"], &["ls-files", "-s"]] {
            assert_eq!(ctx.git_ok(&g, args), ctx.git_ok(&p, args), "{extra} {flag}");
        }
        assert!(!p.join(".git/rebase-apply").exists());
    }
}

#[test]
fn am_recovery() {
    let Some(ctx) = Ctx::new("am-recovery") else {
        return;
    };
    let d = history(&ctx);
    let series = ctx.git(&d, &["format-patch", "--stdout", "--root"]);
    for action in ["--continue", "--abort", "--quit", "--skip", "--retry"] {
        let g = ctx.dir("git");
        let p = ctx.dir("pure");
        for dst in [&g, &p] {
            ctx.git_init(dst, &[]);
            write(dst, "extra", "base\n");
            ctx.git_ok(dst, &["add", "."]);
            ctx.git_ok(dst, &["commit", "-qm", "base"]);
            write(dst, "extra", "local change\n");
            write(dst, "binary", "keep me\n");
        }
        let (a, b) = ctx.both_stdin(&g, &p, &["am"], &series.stdout);
        assert_same(&["am"], &a, &b);
        assert_eq!(b.code, 128);
        ctx.same(&g, &p, &["am", "--show-current-patch"]);
        ctx.same(&g, &p, &["am", "--show-current-patch=diff"]);
        for dst in [&g, &p] {
            if action == "--continue" {
                ctx.git_ok(dst, &["add", "binary"]);
            }
            if action == "--retry" {
                std::fs::remove_file(dst.join("binary")).unwrap();
            }
        }
        let (a, b) = ctx.same(&g, &p, &["am", action]);
        assert!(a.ok() && b.ok(), "{} {}", a.err(), b.err());
        for args in [
            &["rev-parse", "HEAD"][..],
            &["status", "--porcelain"],
            &["ls-files", "-s"],
        ] {
            assert_eq!(ctx.git_ok(&g, args), ctx.git_ok(&p, args), "{action}");
        }
        assert_eq!(std::fs::read(p.join("extra")).unwrap(), b"local change\n");
        assert!(!p.join(".git/rebase-apply").exists());
    }
}

#[test]
fn am_shared_state_and_dirty_index() {
    let Some(ctx) = Ctx::new("am-shared") else {
        return;
    };
    let d = history(&ctx);
    let series = ctx.git(&d, &["format-patch", "--stdout", "-1"]);
    for (start, end) in [(Tool::Pure, Tool::Git), (Tool::Git, Tool::Pure)] {
        let dest = ctx.dir("dest");
        ctx.git_init(&dest, &[]);
        write(&dest, "binary", "my version\n");
        ctx.git_ok(&dest, &["add", "binary"]);
        ctx.git_ok(&dest, &["commit", "-qm", "base"]);
        let out = ctx.run_full(start, &dest, &["am"], Some(&series.stdout), &[]);
        assert_eq!(out.code, 128);
        write(&dest, "binary", "combined\n");
        ctx.git_ok(&dest, &["add", "binary"]);
        let out = ctx.run_full(end, &dest, &["am", "--continue"], None, &[]);
        assert!(out.ok(), "{} {}", out.out(), out.err());
        assert_eq!(
            ctx.git_ok(&dest, &["log", "-1", "--format=%s"]),
            "new binary\n"
        );
        assert!(!dest.join(".git/rebase-apply").exists());
    }
    let dest = ctx.dir("dirty");
    ctx.git_init(&dest, &[]);
    write(&dest, "local", "staged\n");
    ctx.git_ok(&dest, &["add", "local"]);
    let before = ctx.git_ok(&dest, &["ls-files", "-s"]);
    let out = ctx.run_full(Tool::Pure, &dest, &["am"], Some(&series.stdout), &[]);
    assert_eq!(out.code, 128);
    assert_eq!(ctx.git_ok(&dest, &["ls-files", "-s"]), before);
    assert!(!dest.join("binary").exists());
    assert!(!ctx.git(&dest, &["rev-parse", "--verify", "HEAD"]).ok());
}

#[test]
fn am_abort_unborn_or_moved_head() {
    let Some(ctx) = Ctx::new("am-abort") else {
        return;
    };
    let d = history(&ctx);
    let series = ctx.git(&d, &["format-patch", "--stdout", "--root"]);
    let dest = ctx.dir("dest");
    ctx.git_init(&dest, &[]);
    write(&dest, "binary", "keep\n");
    for moved in [false, true] {
        let out = ctx.run_full(Tool::Pure, &dest, &["am"], Some(&series.stdout), &[]);
        assert_eq!(out.code, 128);
        if moved {
            ctx.git_ok(&dest, &["checkout", "-qb", "elsewhere"]);
            let before = ctx.git_ok(&dest, &["rev-parse", "HEAD"]);
            assert_eq!(ctx.pure(&dest, &["am", "--abort"]).code, 128);
            ctx.pure_ok(&dest, &["am", "--quit"]);
            assert_eq!(ctx.git_ok(&dest, &["rev-parse", "HEAD"]), before);
        } else {
            ctx.pure_ok(&dest, &["am", "--abort"]);
            assert!(!ctx.git(&dest, &["rev-parse", "--verify", "HEAD"]).ok());
            assert!(!dest.join("file").exists());
            assert_eq!(ctx.git_ok(&dest, &["ls-files"]), "");
        }
        assert_eq!(std::fs::read(dest.join("binary")).unwrap(), b"keep\n");
    }
}
