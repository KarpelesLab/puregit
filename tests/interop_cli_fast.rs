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
    let second=b"feature done\ncommit refs/heads/main\nmark :5\ncommitter Test <a@b.c> 1700000003 +0000\ndata 4\nmore\nfrom :3\nmerge :2\nD folder\nM 644 inline binary\ndata 6\na\0b\nc\0\nM 100644 :1 \"dir/quoted\\040name\"\n\ncheckpoint\nget-mark :5\ndone\n";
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
fn imported_paths_follow_platform_rules() {
    let Some(ctx) = Ctx::new("fast-paths") else {
        return;
    };
    for (i, edit) in [
        r#"M 644 :1 "dir/quoted\tname""#,
        "M 644 :1 dir/AuX.txt",
        "C source dir/name?",
        "R source dir/trailing.",
    ]
    .iter()
    .enumerate()
    {
        let g = init(&ctx, &format!("g{i}"));
        let p = init(&ctx, &format!("p{i}"));
        let stream = format!(
            "blob\nmark :1\ndata 1\na\ncommit refs/heads/main\ncommitter Test <a@b.c> 1700000003 +0000\ndata 4\nmore\nM 644 :1 source\n{edit}\n\ndone\n"
        );
        let args = ["fast-import", "--quiet"];
        let (a, b) = ctx.both_stdin(&g, &p, &args, stream.as_bytes());
        assert_same(&args, &a, &b);
        if cfg!(windows) {
            assert_eq!(a.code, 128);
            assert_eq!(a.err_line(), b.err_line());
            assert!(!ctx.git(&p, &["rev-parse", "--verify", "HEAD"]).ok());
            let opts = ["-c", "core.protectNTFS=false", "fast-import", "--quiet"];
            let (a, b) = ctx.both_stdin(&g, &p, &opts, stream.as_bytes());
            assert_same(&opts, &a, &b);
            assert!(a.ok(), "{}", a.err());
            assert_eq!(ctx.git_ok(&g, &["show-ref"]), ctx.git_ok(&p, &["show-ref"]));
        } else {
            assert!(a.ok());
            verify(&ctx, &g, &p);
        }
    }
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

#[test]
fn compare_export_streams_and_round_trip() {
    let Some(ctx) = Ctx::new("fast-export") else {
        return;
    };
    let g = ctx.fixture();
    for args in [
        &["main"][..],
        &["HEAD", "--show-original-ids", "--use-done-feature"],
        &["--all"],
        &["--branches", "--tags", "--progress=2", "--full-tree"],
        &["--tags", "--no-data"],
        &["--first-parent", "main"],
        &["v1..main"],
        &["feature..main", "--reference-excluded-parents"],
        &["--refspec=refs/heads/*:refs/heads/copy/*", "--branches"],
        &["main", "--", "a.txt"],
        &["main", "--", "dir"],
        &["--all", "--tag-of-filtered-object=rewrite", "--", "dir"],
    ] {
        let args = [&["fast-export"][..], args].concat();
        let (_, p) = ctx.same(g, g, &args);
        assert!(p.ok(), "{}", p.err());
    }
    let stream = ctx.run(
        Tool::Pure,
        g,
        &["fast-export", "--all", "--use-done-feature"],
    );
    let d = init(&ctx, "round-trip");
    let imported = ctx.run_full(
        Tool::Git,
        &d,
        &["fast-import", "--quiet"],
        Some(&stream.stdout),
        &[],
    );
    assert!(imported.ok(), "{}", imported.err());
    verify(&ctx, g, &d);
}

#[test]
fn incremental_export_marks() {
    let Some(ctx) = Ctx::new("fast-marks") else {
        return;
    };
    let g = ctx.fixture();
    let git = ctx.run(
        Tool::Git,
        g,
        &["fast-export", "--export-marks=git-marks", "feature"],
    );
    let p = ctx.run(
        Tool::Pure,
        g,
        &["fast-export", "--export-marks=pure-marks", "feature"],
    );
    assert_same(&["fast-export"], &git, &p);
    let marks = |file: &str| {
        let bytes = std::fs::read_to_string(g.join(file)).unwrap();
        let mut lines = bytes.lines().map(String::from).collect::<Vec<_>>();
        lines.sort();
        lines
    };
    assert_eq!(marks("git-marks"), marks("pure-marks"));
    ctx.same(
        g,
        g,
        &["fast-export", "--import-marks=git-marks", "--branches"],
    );
}

#[test]
fn file_directory_replacements_keep_every_child() {
    let Some(ctx) = Ctx::new("fast-replace") else {
        return;
    };
    let src = init(&ctx, "src");
    for n in 0..3 {
        if n > 0 {
            ctx.git_ok(&src, &["rm", "-qr", "a"]);
        }
        write(
            &src,
            if n == 1 { "a" } else { "a/child" },
            &format!("new {n}\n"),
        );
        write(&src, "a-", &format!("other {n}\n"));
        ctx.git_ok(&src, &["add", "."]);
        ctx.git_ok(&src, &["commit", "-qm", "replace"]);
    }
    let stream = ctx.run(Tool::Pure, &src, &["fast-export", "main"]);
    for tool in [Tool::Pure, Tool::Git] {
        let d = init(&ctx, "dest");
        let imported = ctx.run_full(
            tool,
            &d,
            &["fast-import", "--quiet"],
            Some(&stream.stdout),
            &[],
        );
        assert!(imported.ok(), "{}", imported.err());
        verify(&ctx, &src, &d);
        assert_eq!(ctx.git_ok(&d, &["show", "main:a/child"]), "new 2\n");
    }
}

#[test]
fn preserve_signature_headers_when_requested() {
    let Some(ctx) = Ctx::new("fast-signatures") else {
        return;
    };
    let g = init(&ctx, "signed");
    let p = init(&ctx, "import");
    // Opaque fixture text exercises folding and transport, not verification.
    let stream=b"commit refs/heads/main\nmark :1\ncommitter Test <test@example.com> 1700000000 +0000\ngpgsig sha1 ssh\ndata <<END\n-----BEGIN SSH SIGNATURE-----\nexample\n-----END SSH SIGNATURE-----\nEND\ndata 3\nhi\n\n";
    let args = ["fast-import", "--quiet"];
    let git = ctx.run_full(Tool::Git, &g, &args, Some(stream), &[]);
    if !git.ok() {
        return;
    }
    let out = ctx.run_full(Tool::Pure, &p, &args, Some(stream), &[]);
    assert!(out.ok(), "{}", out.err());
    assert_eq!(
        ctx.git_ok(&g, &["rev-parse", "HEAD"]),
        ctx.git_ok(&p, &["rev-parse", "HEAD"])
    );
    for opt in [
        "--signed-commits=verbatim",
        "--signed-commits=warn-strip",
        "--signed-commits=abort",
    ] {
        ctx.same_err(&g, &p, &["fast-export", opt, "main"]);
    }
}
