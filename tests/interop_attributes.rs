//! Attribute matching interop: puregit's `Attributes`, as loaded by
//! `Repository`, must agree with `git check-attr filter` — over pattern syntax,
//! line syntax, macros, nesting and every source of attributes — and with which
//! files git runs through the `lfs` filter on a real checkout.
//!
//! Skipped when `git` is not on `PATH` (a failure if `PUREGIT_REQUIRE_GIT=1`).

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};

use puregit::Repository;
use puregit::lfs::Pointer;
use puregit::lfs::attributes::{AttributeValue, Attributes};
use support::{Ctx, Tool};

/// Where a set of rules goes: the `core.attributesFile`, a directory's
/// `.gitattributes`, or `info/attributes`.
#[derive(Clone, Copy, Debug)]
enum At {
    User,
    Dir(&'static str),
    Info,
}

/// A repository whose attribute sources are rewritten for each case.
struct Bench<'a> {
    ctx: &'a Ctx,
    dir: PathBuf,
}

const DIRS: [&str; 4] = ["", "sub", "sub/deep", "other"];

impl<'a> Bench<'a> {
    fn new(ctx: &'a Ctx, name: &str) -> Bench<'a> {
        let dir = ctx.dir(name);
        ctx.git_init(&dir, &[]);
        // `git init` turns this on by itself on macOS and Windows; puregit's
        // matching here is case-sensitive (`interop_lfs_case` covers the rest).
        ctx.git_ok(&dir, &["config", "core.ignorecase", "false"]);
        // Always configured, so the library (which runs in this process) does
        // not go looking in the real home directory.
        let user = dir.join(".git").join("user-attributes");
        let user = user.to_str().unwrap().replace('\\', "/");
        ctx.git_ok(&dir, &["config", "core.attributesFile", &user]);
        for d in DIRS {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        Bench { ctx, dir }
    }

    fn file(&self, at: At) -> PathBuf {
        match at {
            At::User => self.dir.join(".git").join("user-attributes"),
            At::Dir(d) => self.dir.join(d).join(".gitattributes"),
            At::Info => self.dir.join(".git").join("info").join("attributes"),
        }
    }

    /// Replaces all sources with `sources`.
    fn set(&self, sources: &[(At, Vec<u8>)]) {
        for at in [At::User, At::Info].into_iter().chain(DIRS.map(At::Dir)) {
            let _ = std::fs::remove_file(self.file(at));
        }
        for (at, text) in sources {
            let file = self.file(*at);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
    }

    /// Asserts that git and puregit see the same `filter` for every path.
    fn check(&self, paths: &[&[u8]], what: &dyn std::fmt::Debug) {
        // Git for Windows takes a backslash in a path for a separator.
        let paths: Vec<&[u8]> = paths
            .iter()
            .copied()
            .filter(|p| !(cfg!(windows) && p.contains(&b'\\')))
            .collect();
        let git = git_filter(self.ctx, &self.dir, &paths);
        let ours = Repository::open(&self.dir)
            .unwrap()
            .lfs_attributes()
            .unwrap();
        for (path, git) in paths.iter().zip(git) {
            assert_eq!(
                String::from_utf8_lossy(&ours_filter(&ours, path)),
                String::from_utf8_lossy(&git),
                "filter of {:?} with {what:?}",
                String::from_utf8_lossy(path),
            );
        }
    }
}

/// `git check-attr filter` for each path.
fn git_filter(ctx: &Ctx, dir: &Path, paths: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut stdin = Vec::new();
    for p in paths {
        stdin.extend_from_slice(p);
        stdin.push(0);
    }
    let args = ["check-attr", "-z", "--stdin", "filter"];
    let out = ctx.run_full(Tool::Git, dir, &args, Some(&stdin), &[]);
    assert!(out.ok(), "git check-attr: {}", out.err());
    // `<path> NUL <attribute> NUL <value> NUL`, repeated.
    let mut fields: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    fields.pop();
    assert_eq!(fields.len(), paths.len() * 3);
    fields.chunks(3).map(|f| f[2].to_vec()).collect()
}

/// puregit's answer, spelled as `git check-attr` does.
fn ours_filter(attrs: &Attributes, path: &[u8]) -> Vec<u8> {
    let value = match attrs.get(path, "filter") {
        AttributeValue::Unspecified => b"unspecified".to_vec(),
        AttributeValue::Set => b"set".to_vec(),
        AttributeValue::Unset => b"unset".to_vec(),
        AttributeValue::Value(v) => v,
    };
    assert_eq!(attrs.is_lfs(path), value == b"lfs");
    value
}

/// Paths chosen to tell the patterns below apart.
const PATHS: &[&[u8]] = &[
    b"a",
    b"b",
    b"a.x",
    b"b.x",
    b"a.y",
    b"foo",
    b"foo[",
    b"foo\\",
    b"foox",
    b"a b",
    b"a b.x",
    b" x",
    b"#c",
    b"!a",
    b"\"a",
    b"aqb",
    b"\\",
    b"[",
    b"[a",
    b"[x",
    b":x",
    b"-x",
    b"]x",
    b"^x",
    b"ax",
    b"bx",
    b"cx",
    b"dx",
    b"zx",
    b"Ax",
    b"1x",
    b"5x",
    b".x",
    b":]x",
    b"a]x",
    b"_a",
    b"*",
    b"a/b",
    b"a/b/c",
    b"a/x/b",
    b"a/x/y/b",
    b"a/xb",
    b"a/yb",
    b"a/bx",
    b"x/b",
    b"x/y/b",
    b"x/a/b",
    b"x/a",
    b"xa/b",
    b"y/a/b",
    b"ax/b",
    b"foo/x",
    b"x/foo",
    b"foo/bar/x",
    b"sub",
    b"sub/a",
    b"sub/a.x",
    b"sub/b.y",
    b"sub/foo",
    b"sub/a/b",
    b"sub/deep",
    b"sub/deep/a",
    b"sub/deep/a.x",
    b"sub/deep/b.y",
    b"sub/deep/a/b",
    b"sub/deep/er/a.x",
    b"other/a.x",
    b"other/a",
    b"subx/a.x",
    "\u{e9}".as_bytes(),
    "d/\u{e9} x".as_bytes(),
    b"b.\xff",
    b"tab\there",
    b"a\x0bb",
    b"a\x0cb",
];

#[test]
fn patterns_agree_with_check_attr() {
    let Some(ctx) = Ctx::new("attr-patterns") else {
        return;
    };
    let bench = Bench::new(&ctx, "r");
    let patterns: &[&[u8]] = &[
        b"a",
        b"*",
        b"*.x",
        b"*.[xy]",
        b"?",
        b"??",
        b"/a",
        b"/a.x",
        b"a/",
        b"foo/",
        b"/",
        b"a/b",
        b"/a/b",
        b"a/*",
        b"*/b",
        b"a/**",
        b"**",
        b"/**",
        b"**/",
        b"/**/",
        b"**/**",
        b"***",
        b"a/***",
        b"a/***/b",
        b"***/b",
        b"**/b",
        b"**/a/b",
        b"**/a/**",
        b"a/**/b",
        b"a/**/**/b",
        b"a/**b",
        b"a**/b",
        b"**a/b",
        b"a/**/",
        b"a/**//b",
        b"a//b",
        b"foo//",
        b"//foo",
        b"a/./b",
        b"foo*",
        b"**/*.x",
        b"sub/*.x",
        b"sub/**/*.x",
        b"*/*/*",
        b"foo[",
        b"foo\\",
        b"foo\\[",
        b"\\",
        b"\\a",
        b"\\*",
        b"\\#c",
        b"#c",
        b"\\!a",
        b"!a",
        b"[",
        b"[]",
        b"[a",
        b"\\[a",
        b"[\\",
        b"[a-c]x",
        b"[!a-c]x",
        b"[^a-c]x",
        b"[a-]x",
        b"[]a]x",
        b"[!]a]x",
        b"[!]x",
        b"[\\]]x",
        b"[a-\\]]x",
        b"[z-a]x",
        b"[]-a]x",
        b"[--0]x",
        b"[a-c-z]x",
        b"[a/b]x",
        b"a[/]b",
        b"a\\/b",
        b"a?b",
        b"a[!x]b",
        b"a/[!x]b",
        b"[[:space:]]x",
        b"a[[:space:]]b",
        b"[[:alpha:][:digit:]]x",
        b"[^[:upper:]]x",
        b"[[:UPPER:]]x",
        b"[[:foo:]]x",
        b"[[:alpha]x",
        b"[[:alpha:]-z]x",
        b"[[:alnum:]_]*",
        b"[[:]x",
        b"[[:]]x",
        b"[[::]]x",
        b"[a-[:digit:]]x",
        b"[[:upper:]",
        b"[[:punct:]]x",
        b"[[:cntrl:]]",
        b"a[[:cntrl:]]b",
        b"[[:graph:]]x",
        b"[[:print:]]x",
        b"[[:blank:]]x",
        b"[[:xdigit:]]x",
        b"[[:lower:]]x",
        b"[[.a.]]x",
        b"\"a b\"",
        b"\"a b.x\"",
        b"\"a",
        b"\"a\\qb\"",
        b"\"\\303\\251\"",
        b"\"d/\\303\\251 x\"",
        b"\"!a\"",
        b"\"#c\"",
        b"\"\"",
        b"\"tab\\there\"",
        b"\"a\\\\b\"",
        b"\"\\400\"",
        b"*.\xff",
        b"[attr]",
        b"[attr]x",
        "\u{e9}".as_bytes(),
        "**/\u{e9}*".as_bytes(),
    ];
    for pattern in patterns {
        let mut line = pattern.to_vec();
        line.extend_from_slice(b" filter=lfs\n");
        // The same pattern at the root, below it, and from outside the tree.
        for at in [At::Dir(""), At::Dir("sub"), At::User, At::Info] {
            bench.set(&[(at, line.clone())]);
            let shown = String::from_utf8_lossy(pattern);
            bench.check(PATHS, &(at, shown));
        }
    }
}

#[test]
fn line_syntax_and_macros_agree_with_check_attr() {
    let Some(ctx) = Ctx::new("attr-lines") else {
        return;
    };
    let bench = Bench::new(&ctx, "r");
    let long = |n: usize| format!("*.x filter=lfs {}\n*.y filter=lfs\n", "a".repeat(n));
    let texts: Vec<Vec<u8>> = [
        "*.x -filter=lfs\n",
        "*.x !filter=lfs\n",
        "*.x filter=lfs filter=a=b\n",
        "*.x filter=\n",
        "*.x filter\n",
        "*.x filterx=lfs\n",
        "* filter=lfs\n*.x -filter\n*.y !filter\na filter=other\nb filter\n",
        "*.x -filter\n* filter=lfs\n",
        "*.x filter=lfs b@d\n",
        "*.x filter=lfs builtin_foo\n",
        "*.x filter=lfs =y\n",
        "*.x filter=lfs -\n",
        "*.x filter=lfs --x\n",
        "*.x filter=lfs x-y.z_1\n",
        "*.x\n*.y",
        "  \t*.x\tfilter=lfs\r\n\r\n*.y filter=lfs",
        "\u{feff}*.x filter=lfs\n",
        " # c filter=lfs\n#c filter=lfs\n",
        "*.x\u{b}filter=lfs\n",
        "*.x filter=lfs\0 q\n*.y filter=lfs\n",
        "\"a b\"filter=lfs\n",
        "[attr]m filter=lfs\n*.x m\n*.y -m\na m=1\nb !m\n",
        "[attr] m filter=lfs\n*.x m\n",
        "\"[attr]m\" filter=lfs\n*.x m\n",
        "  [attr]m filter=lfs\n*.x m\n",
        "[attr]m filter=lfs\n*.x m\n*.x -m\n*.y m\n*.y !m\na m\na m=1\n",
        "[attr]m filter=lfs\n*.x m -filter\n*.y -filter m\n",
        "*.x m\n[attr]m filter=lfs\n[attr]m filter=foo\n",
        "[attr]m n\n[attr]n filter=lfs\n*.x m\n",
        "[attr]m n -n\n[attr]n filter=lfs\n*.x m\n",
        "[attr]m n filter=q\n[attr]n filter=lfs m\n*.x m\n",
        "[attr]m n\n[attr]n m filter=lfs\n*.x m\n",
        "[attr]m@ filter=lfs\n*.x m\n",
        "[attr]m filter=lfs\n[attr]m b@d\n*.x m\n",
        "[attr]filter foo\n*.x filter=lfs\n*.y filter\n",
        "[attr]binary filter=lfs\n*.x binary\n",
        "*.x filter=lfs\n*.x binary\n",
        "[attr]text filter=lfs\n*.x text\n*.x binary\n*.y text\n*.y binary !text\n",
        "[attr]m -filter\n* filter=lfs\n*.x m\n",
    ]
    .iter()
    .map(|t| t.as_bytes().to_vec())
    // The line length limit: "*.x filter=lfs " is 15 bytes.
    .chain([2032, 2033, 5000].map(|n| long(n).into_bytes()))
    .collect();
    for text in texts {
        for at in [At::Dir(""), At::Dir("sub"), At::User, At::Info] {
            bench.set(&[(at, text.clone())]);
            bench.check(PATHS, &(at, String::from_utf8_lossy(&text)));
        }
    }
}

/// Random rules spread over all the sources at once: precedence, scoping and
/// macros in combination. Deterministic (fixed seed).
#[test]
fn random_nesting_agrees_with_check_attr() {
    let Some(ctx) = Ctx::new("attr-random") else {
        return;
    };
    let bench = Bench::new(&ctx, "r");
    let patterns = [
        "*",
        "*.x",
        "*.y",
        "a",
        "a.x",
        "/a.x",
        "a*",
        "deep/*",
        "deep/**",
        "sub/**",
        "/sub/a.x",
        "**/a",
        "**/deep/*.x",
        "sub/",
        "sub",
        "other/*.x",
        "[ab].?",
        "!a.x",
        "*/a.x",
        "\"a.x\"",
    ];
    let states = [
        "filter=lfs",
        "filter=lfs",
        "-filter",
        "!filter",
        "filter=other",
        "filter",
        "m",
        "-m",
        "!m",
        "n",
        "m=v",
        "binary",
        "text",
    ];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut pick = |n: usize| {
        // xorshift64
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 33) as usize % n
    };
    for _ in 0..150 {
        let mut sources = Vec::new();
        for at in [At::User, At::Info].into_iter().chain(DIRS.map(At::Dir)) {
            if pick(3) == 0 {
                continue;
            }
            let mut text = String::new();
            for _ in 0..1 + pick(4) {
                text.push_str(match pick(6) {
                    0 => "[attr]m",
                    1 => "[attr]n",
                    _ => patterns[pick(patterns.len())],
                });
                for _ in 0..1 + pick(3) {
                    text.push(' ');
                    text.push_str(states[pick(states.len())]);
                }
                text.push('\n');
            }
            sources.push((at, text.into_bytes()));
        }
        bench.set(&sources);
        let shown: Vec<_> = sources
            .iter()
            .map(|(at, text)| (at, String::from_utf8_lossy(text)))
            .collect();
        bench.check(PATHS, &shown);
    }
}

/// The index stands in for a `.gitattributes` missing from the work tree — but
/// not for one that is there and empty, or is a directory.
#[test]
fn index_fallback_agrees_with_check_attr() {
    let Some(ctx) = Ctx::new("attr-index") else {
        return;
    };
    let bench = Bench::new(&ctx, "r");
    let paths: &[&[u8]] = &[b"a.x", b"sub/a.x", b"sub/deep/a.x"];
    let file = bench.file(At::Dir("sub"));
    bench.set(&[(At::Dir("sub"), b"*.x filter=lfs\n".to_vec())]);
    ctx.git_ok(&bench.dir, &["add", "sub/.gitattributes"]);

    std::fs::remove_file(&file).unwrap();
    bench.check(paths, &"in the index only");
    let repo = Repository::open(&bench.dir).unwrap();
    assert!(repo.lfs_attributes().unwrap().is_lfs(b"sub/a.x"));
    std::fs::write(&file, b"").unwrap();
    bench.check(paths, &"empty in the work tree");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    bench.check(paths, &"a directory in the work tree");
    std::fs::remove_dir(&file).unwrap();

    #[cfg(unix)]
    {
        std::fs::write(bench.dir.join("t"), b"*.x filter=other\n").unwrap();
        std::os::unix::fs::symlink("../t", &file).unwrap();
        bench.check(paths, &"a link in the work tree, a file in the index");
        assert!(repo.lfs_attributes().unwrap().is_lfs(b"sub/a.x"));
        ctx.git_ok(
            &bench.dir,
            &["rm", "-q", "-f", "--cached", "sub/.gitattributes"],
        );
        bench.check(paths, &"a link in the work tree only");
        assert!(!repo.lfs_attributes().unwrap().is_lfs(b"sub/a.x"));
    }

    // The whole directory is gone.
    ctx.git_ok(&bench.dir, &["reset", "-q"]);
    bench.set(&[(At::Dir("sub"), b"*.x filter=lfs\n".to_vec())]);
    ctx.git_ok(&bench.dir, &["add", "sub/.gitattributes"]);
    std::fs::remove_dir_all(bench.dir.join("sub")).unwrap();
    bench.check(paths, &"directory missing from the work tree");
}

/// `puregit add` turns exactly the files git calls `filter=lfs` into pointers,
/// with the per-user attributes file in each of its locations.
#[test]
fn add_cleans_the_files_git_would() {
    let Some(ctx) = Ctx::new("attr-add") else {
        return;
    };
    let home = ctx.root().join("home");
    let files = [
        "a.x",
        "a.u",
        "a b.z",
        "sub/a.x",
        "sub/b.y",
        "sub/deep/b.y",
        "sub/deep/a.u",
        "other/b.y",
    ];
    for user in ["xdg/git/attributes", ".config/git/attributes", "mine"] {
        let _ = std::fs::remove_dir_all(home.join("xdg"));
        let _ = std::fs::remove_dir_all(home.join(".config"));
        support::write(&home, user, "*.u filter=lfs\n");
        let dir = ctx.dir("r");
        ctx.git_init(&dir, &[]);
        // An empty XDG_CONFIG_HOME counts as unset.
        let env: &[(&str, &str)] = match user {
            ".config/git/attributes" => &[("XDG_CONFIG_HOME", "")],
            _ => &[],
        };
        if user == "mine" {
            ctx.git_ok(&dir, &["config", "core.attributesFile", "~/mine"]);
        }
        support::write(
            &dir,
            ".gitattributes",
            "*.x filter=lfs\n\"a b.z\" filter=lfs\n",
        );
        support::write(&dir, "sub/.gitattributes", "*.x -filter\n*.y filter=lfs\n");
        support::write(&dir, "sub/deep/.gitattributes", "*.y !filter\n");
        let mut lfs = 0;
        for f in files {
            support::write(&dir, f, "content\n");
            let out = ctx.run_full(Tool::Pure, &dir, &["add", f], None, env);
            assert!(out.ok(), "puregit add {f}: {}", out.err());
            let git = ctx.run_full(
                Tool::Git,
                &dir,
                &["check-attr", "filter", "--", f],
                None,
                env,
            );
            let tracked = git.out().trim_end().ends_with(": lfs");
            let blob = ctx.git_ok(&dir, &["cat-file", "blob", &format!(":{f}")]);
            assert_eq!(
                Pointer::is_pointer(blob.as_bytes()),
                tracked,
                "{f} (user file {user})"
            );
            lfs += usize::from(tracked);
        }
        assert_eq!(lfs, 5, "user file {user}");
    }
}

/// On checkout, the tree's own attribute files decide; the destination's are
/// used only where the tree has none. Observed through a real `lfs` filter that
/// upper-cases.
#[test]
fn checkout_attributes_agree_with_git_checkout() {
    let Some(ctx) = Ctx::new("attr-checkout") else {
        return;
    };
    let bench = Bench::new(&ctx, "r");
    let dir = &bench.dir;
    let files = [
        "a.x",
        "b.y",
        "sub/a.x",
        "sub/b.y",
        "sub/deep/b.y",
        "other/a.x",
        "other/b.y",
    ];
    bench.set(&[
        (At::Dir(""), b"*.x filter=lfs\n".to_vec()),
        (At::Dir("sub"), b"*.x -filter\n*.y filter=lfs\n".to_vec()),
    ]);
    for f in files {
        support::write(dir, f, "content\n");
    }
    ctx.git_ok(dir, &["add", "."]);
    ctx.git_ok(dir, &["commit", "-q", "-m", "one"]);
    let repo = Repository::open(dir).unwrap();
    let head = repo.head_id().unwrap();
    let tree = match repo.read_object(&head).unwrap() {
        puregit::object::Object::Commit(c) => c.tree,
        other => panic!("{other:?}"),
    };

    // The work tree now has other rules: misleading where the tree has its own
    // file, and the only ones in `other/`.
    bench.set(&[
        (At::Dir(""), b"* filter=other\n".to_vec()),
        (At::Dir("other"), b"*.y filter=lfs\n".to_vec()),
    ]);
    ctx.git_ok(dir, &["rm", "-q", "-r", "--cached", "."]);
    for f in files {
        std::fs::remove_file(dir.join(f)).unwrap();
    }
    let attrs = repo.lfs_attributes_for_checkout(&tree, dir).unwrap();
    ctx.git_ok(
        dir,
        &[
            "-c",
            "filter.lfs.smudge=tr a-z A-Z",
            "reset",
            "-q",
            "--hard",
            "HEAD",
        ],
    );
    let mut lfs = 0;
    for f in files {
        let smudged = std::fs::read(dir.join(f)).unwrap() == b"CONTENT\n";
        assert_eq!(attrs.is_lfs(f.as_bytes()), smudged, "{f}");
        lfs += usize::from(smudged);
    }
    assert_eq!(lfs, 5);

    // Into an empty directory, only the tree's rules exist.
    let empty = ctx.dir("empty");
    let attrs = repo.lfs_attributes_for_checkout(&tree, &empty).unwrap();
    assert!(attrs.is_lfs(b"a.x") && attrs.is_lfs(b"sub/deep/b.y"));
    assert!(!attrs.is_lfs(b"sub/a.x") && !attrs.is_lfs(b"other/b.y"));
}

/// `lfs track` writes what `git lfs track` writes, and git reads it as meant.
#[test]
fn track_escapes_like_git_lfs() {
    let Some(ctx) = Ctx::new("attr-track") else {
        return;
    };
    let ours = ctx.dir("ours");
    ctx.git_init(&ours, &[]);
    let patterns = [
        "*.psd", "a b.bin", "#x", "a#b", "a[12].x", "/x y/**", "./foo",
    ];
    for p in patterns {
        ctx.pure_ok(&ours, &["lfs", "track", p]);
        ctx.pure_ok(&ours, &["lfs", "track", p]); // idempotent
    }
    for f in ["d/i.psd", "a b.bin", "#x", "a#b", "a1.x", "x y/z/f", "foo"] {
        let out = ctx.git_ok(&ours, &["check-attr", "filter", "--", f]);
        assert!(out.trim_end().ends_with(": lfs"), "{out}");
    }
    let written = std::fs::read(ours.join(".gitattributes")).unwrap();
    assert_eq!(
        written.iter().filter(|&&b| b == b'\n').count(),
        patterns.len()
    );

    if !ctx.git(&ours, &["lfs", "version"]).ok() {
        eprintln!("not comparing with `git lfs track`: git-lfs is not installed");
        return;
    }
    let theirs = ctx.dir("theirs");
    ctx.git_init(&theirs, &[]);
    for p in patterns {
        ctx.git_ok(&theirs, &["lfs", "track", p]);
    }
    let expected = std::fs::read(theirs.join(".gitattributes")).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&written),
        // git-lfs ends lines with CRLF on Windows; git reads both.
        String::from_utf8_lossy(&expected).replace("\r\n", "\n")
    );
}
