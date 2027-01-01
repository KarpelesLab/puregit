//! Compare tar and uncompressed ZIP records with Git byte for byte.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::{Path, PathBuf};
use support::*;

fn fixture(ctx: &Ctx) -> PathBuf {
    let d = ctx.dir("repo");
    ctx.git_init(&d, &[]);
    write(&d, "a", "hello\n");
    write(&d, "empty", "");
    write(&d, "sub/b", "world\n");
    write(&d, "export", "$Format:%H$ $Format:%s$\n");
    write(
        &d,
        ".gitattributes",
        "ignored export-ignore\nprivate export-ignore\nexport export-subst\n",
    );
    write(&d, "ignored", "ignored\n");
    write(&d, "private/f", "secret\n");
    write(&d, &"x".repeat(105), "long\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("sub/b", d.join("link")).unwrap();
    ctx.git_ok(&d, &["add", "."]);
    ctx.git_ok(&d, &["update-index", "--chmod=+x", "sub/b"]);
    ctx.git_ok(&d, &["commit", "-qm", "example"]);
    d
}
fn same(ctx: &Ctx, dir: &Path, args: &[&str]) -> Vec<u8> {
    let a = ctx.git(dir, args);
    let b = ctx.pure(dir, args);
    assert!(
        a.ok() && b.ok(),
        "{args:?} Git {} puregit {}",
        a.err(),
        b.err()
    );
    if let Some(pos) = a.stdout.iter().zip(&b.stdout).position(|(a, b)| a != b) {
        let sample = |s: &[u8]| format!("{:?}", &s[pos.saturating_sub(10)..s.len().min(pos + 20)]);
        panic!(
            "{args:?} at {pos}, git {}, puregit {}",
            sample(&a.stdout),
            sample(&b.stdout)
        );
    }
    assert_eq!(a.stdout.len(), b.stdout.len(), "{args:?}");
    a.stdout
}

#[test]
fn tar_paths_headers_and_attributes() {
    let Some(ctx) = Ctx::new("archive-tar") else {
        return;
    };
    let d = fixture(&ctx);
    let bytes = same(&ctx, &d, &["archive", "HEAD"]);
    write(&d, "extra", "not in history\n");
    let extra = &[
        "archive",
        "--prefix=app/",
        "--add-file=extra",
        "--add-virtual-file=test:123",
        "HEAD",
    ];
    if ctx.git(&d, extra).ok() {
        same(&ctx, &d, extra);
    }
    for args in [
        &["archive", "--prefix=project/", "HEAD"][..],
        &["archive", "HEAD", "sub/b"],
        &["archive", "--prefix=project/", "HEAD", "a", "sub"],
    ] {
        same(&ctx, &d, args);
    }
    let git = ctx.run_full(
        Tool::Git,
        &d,
        &["get-tar-commit-id"],
        Some(&bytes[..1024]),
        &[],
    );
    let pure = ctx.run_full(
        Tool::Pure,
        &d,
        &["get-tar-commit-id"],
        Some(&bytes[..1024]),
        &[],
    );
    assert_same(&["get-tar-commit-id"], &git, &pure);
    same(&ctx, &d.join("sub"), &["archive", "HEAD"]);
    write(&d, ".gitattributes", "a export-ignore\n");
    same(&ctx, &d, &["archive", "HEAD"]);
    same(&ctx, &d, &["archive", "--worktree-attributes", "HEAD"]);
    if ctx
        .git(&d, &["archive", "--mtime=@1700000000", "HEAD"])
        .ok()
    {
        same(&ctx, &d, &["archive", "--mtime=@1700000000", "HEAD"]);
    }
}

#[test]
fn zip_and_gzip() {
    let Some(ctx) = Ctx::new("archive-zip") else {
        return;
    };
    let d = fixture(&ctx);
    let tar = ctx.git(&d, &["archive", "HEAD"]).stdout;
    ctx.pure_ok(&d, &["archive", "--output=out.tar.gz", "HEAD"]);
    let compressed = std::fs::read(d.join("out.tar.gz")).unwrap();
    let plain = compcol::vec::decompress_to_vec::<compcol::gzip::Gzip>(&compressed).unwrap();
    assert_eq!(plain.len(), tar.len());
    assert!(plain == tar);
    same(
        &ctx,
        &d,
        &["archive", "--format=zip", "-0", "--prefix=project/", "HEAD"],
    );
    write(&d, "keep.tar", "preserved");
    assert_ne!(
        ctx.pure(&d, &["archive", "-o", "keep.tar", "HEAD", "missing"])
            .code,
        0
    );
    assert_eq!(std::fs::read(d.join("keep.tar")).unwrap(), b"preserved");
}
