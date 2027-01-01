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
