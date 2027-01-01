//! Interchange Git's fast-import/export streams, including binary data,
//! marks and annotated tags. Let Git read and verify every imported object.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::path::{Path, PathBuf};
use support::*;

fn init(ctx: &Ctx, name: &str) -> PathBuf {
    let dir = ctx.dir(name);
    ctx.git_init(&dir, &[]);
    dir
}

fn verify(ctx: &Ctx, g: &Path, p: &Path) {
    let refs = ctx.git_ok(g, &["show-ref"]);
    assert_eq!(ctx.git_ok(p, &["show-ref"]), refs);
    assert_eq!(ctx.pure_ok(p, &["show-ref"]), refs);
    ctx.git_ok(p, &["fsck", "--strict"]);
}

fn import(ctx: &Ctx, g: &Path, p: &Path, bytes: &[u8], args: &[&str]) {
    let args = [&["fast-import", "--quiet"][..], args].concat();
    let (a, b) = ctx.both_stdin(g, p, &args, bytes);
    assert_same(&args, &a, &b);
    assert!(a.ok(), "{} {}", a.err(), b.err());
    verify(ctx, g, p);
}

const FIRST: &[u8] = br#"feature done
blob
mark :1
data 4
foo

get-mark :1
cat-blob :1
progress okay
commit refs/heads/main
mark :2
committer Test <a@b.c> 1700000000 +0000
data 5
root
M 100644 :1 name
M 100755 inline "a file"
data <<EOF
hi
EOF
ls "a file"
ls "name"

ls :2 name
ls :2 "not here"
ls :2 ""
reset refs/heads/other
from :2

commit refs/heads/main
mark :3
committer Test <a@b.c> 1700000001 +0000
data 5
next
R name "dir/file name"
C "a file" folder/new

tag example
mark :4
from :3
tagger Test <a@b.c> 1700000002 +0000
data 3
hi

done
"#;

#[test]
fn stream_queries_and_incremental_marks() {
    let Some(ctx) = Ctx::new("fast-import") else {
        return;
    };
    let (g, p) = (init(&ctx, "g"), init(&ctx, "p"));
    import(&ctx, &g, &p, FIRST, &["--export-marks=marks"]);
    assert_eq!(
        std::fs::read(g.join("marks")).unwrap(),
        std::fs::read(p.join("marks")).unwrap()
    );
    let second=b"feature done\ncommit refs/heads/main\nmark :5\ncommitter Test <a@b.c> 1700000003 +0000\ndata 4\nmore\nfrom :3\nmerge :2\nD folder\nM 644 inline binary\ndata 6\na\0b\nc\0\nM 100644 :1 \"dir/quoted\\tname\"\n\ncheckpoint\nget-mark :5\ndone\n";
    import(
        &ctx,
        &g,
        &p,
        second,
        &["--import-marks=marks", "--export-marks=marks"],
    );
    assert_eq!(
        std::fs::read(g.join("marks")).unwrap(),
        std::fs::read(p.join("marks")).unwrap()
    );
    ctx.same(&g, &p, &["ls-tree", "-rz", "main"]);
    assert!(ctx.git_ok(&p, &["ls-files"]).is_empty());
}

#[test]
fn aliases_notes_and_links() {
    let Some(ctx) = Ctx::new("fast-notes") else {
        return;
    };
    let (g, p) = (init(&ctx, "g"), init(&ctx, "p"));
    let stream = br#"feature done
blob
mark :1
data 3
hi

commit refs/heads/main
mark :3
author Author <author@example.org> 1700000000 +0000
committer Test <a@b.c> 1700000000 +0000
data 5
root
M 644 :1 name
M 120000 inline link
data 4
name

alias
mark :2
to :3

commit refs/notes/commits
mark :4
committer Test <a@b.c> 1700000001 +0000
data 5
note
N inline :2
data 4
abc

done
"#;
    import(&ctx, &g, &p, stream, &["--export-marks=marks"]);
    assert_eq!(ctx.git_ok(&p, &["notes", "show", "main"]), "abc\n");
}

#[test]
fn aborted_input_and_non_fast_forward() {
    let Some(ctx) = Ctx::new("fast-abort") else {
        return;
    };
    let (g, p) = (init(&ctx, "g"), init(&ctx, "p"));
    import(&ctx, &g, &p, FIRST, &[]);
    let args = ["fast-import", "--quiet"];
    let before = ctx.git_ok(&p, &["show-ref"]);
    let (a, b) = ctx.both_stdin(
        &g,
        &p,
        &args,
        b"reset refs/heads/main\nfrom refs/heads/other\n\n",
    );
    assert_same(&args, &a, &b);
    assert_eq!(a.code, 1);
    assert_eq!(a.err_line(), b.err_line());
    assert_eq!(ctx.git_ok(&p, &["show-ref"]), before);
    for data in [
        &b"feature done\nreset refs/heads/new\nfrom refs/heads/main\n\n"[..],
        b"blob\nmark :1\ndata 3\nx",
        b"get-mark :42\n",
        b"feature not-known\n",
    ] {
        let (a, b) = ctx.both_stdin(&g, &p, &args, data);
        assert_same(&args, &a, &b);
        assert_eq!(a.err_line(), b.err_line());
        assert_eq!(ctx.git_ok(&p, &["show-ref"]), before);
    }
}

#[test]
fn import_git_export() {
    let Some(ctx) = Ctx::new("fast-from-git") else {
        return;
    };
    let g = ctx.fixture();
    for (i, opts) in [
        &[][..],
        &["-M", "--show-original-ids", "--use-done-feature"],
        &["--full-tree"],
    ]
    .iter()
    .enumerate()
    {
        let args = [&["fast-export", "--branches", "--tags"][..], opts].concat();
        let stream = ctx.run(Tool::Git, g, &args);
        assert!(stream.ok(), "{}", stream.err());
        let dir = init(&ctx, &format!("p{i}"));
        let out = ctx.run_full(
            Tool::Pure,
            &dir,
            &["fast-import", "--quiet"],
            Some(&stream.stdout),
            &[],
        );
        assert!(out.ok(), "{}", out.err());
        assert_eq!(
            ctx.git_ok(g, &["show-ref", "--heads", "--tags"]),
            ctx.git_ok(&dir, &["show-ref"])
        );
        ctx.git_ok(&dir, &["fsck", "--strict"]);
    }
}
