//! Interop tests: line endings, `$Id$` keywords, encodings and required filters,
//! compared with real git over settings, attributes and contents.
//!
//! The settings are in each repository's configuration, where puregit looks for
//! them, and repeated on git's command line, where the harness would otherwise
//! turn `core.autocrlf` off.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use puregit::Repository;
use puregit::convert::{ConversionNotice, EolChange};
use support::{Ctx, Out, Tool, check_all};

/// What to run in both repositories, with settings.
struct Pair<'c> {
    ctx: &'c Ctx,
    settings: Vec<(&'static str, &'static str)>,
    git: PathBuf,
    pure: PathBuf,
}

impl<'c> Pair<'c> {
    fn new(ctx: &'c Ctx, name: &str, settings: &[(&'static str, &'static str)]) -> Pair<'c> {
        let mut pair = Pair {
            ctx,
            settings: Vec::new(),
            git: ctx.dir(&format!("{name}-git")),
            pure: ctx.dir(&format!("{name}-pure")),
        };
        for dir in [&pair.git, &pair.pure] {
            ctx.git_init(dir, &[]);
        }
        for (key, value) in settings {
            pair.set(key, value);
        }
        pair
    }

    fn set(&mut self, key: &'static str, value: &'static str) {
        for dir in [&self.git, &self.pure] {
            self.ctx.git_ok(dir, &["config", key, value]);
        }
        self.settings.retain(|(k, _)| *k != key);
        self.settings.push((key, value));
    }

    /// Runs real git in one of the repositories.
    fn real(&self, dir: &Path, args: &[&str]) -> Out {
        self.real_with(dir, args, None)
    }

    fn real_with(&self, dir: &Path, args: &[&str], stdin: Option<&[u8]>) -> Out {
        let settings: Vec<String> = (self.settings.iter())
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        let mut all = Vec::new();
        for s in &settings {
            all.extend(["-c", s]);
        }
        all.extend(args);
        self.ctx.run_full(Tool::Git, dir, &all, stdin, &[])
    }

    /// Runs the same command with either tool. Exit code, output and messages
    /// must be the same.
    fn same(&self, args: &[&str]) -> Out {
        self.same_with(args, None)
    }

    fn same_with(&self, args: &[&str], stdin: Option<&[u8]>) -> Out {
        let git = self.real_with(&self.git, args, stdin);
        let pure = self.ctx.run_full(Tool::Pure, &self.pure, args, stdin, &[]);
        support::assert_same(args, &git, &pure);
        assert_eq!(git.err(), pure.err(), "{args:?} {:?}", self.settings);
        git
    }

    /// Runs a command whose messages are not of interest.
    fn run(&self, args: &[&str]) {
        let git = self.real(&self.git, args);
        let pure = self.ctx.pure(&self.pure, args);
        assert_eq!(git.code, pure.code, "{args:?}: {}{}", git.err(), pure.err());
    }

    /// Writes a file in both, last modified an hour ago: git can then tell from
    /// the index that nobody has touched it since.
    fn write(&self, path: &str, content: &[u8]) {
        for dir in [&self.git, &self.pure] {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, content).unwrap();
        }
        self.age(path, 3600);
    }

    fn age(&self, path: &str, seconds: u64) {
        let time = SystemTime::now() - Duration::from_secs(seconds);
        for dir in [&self.git, &self.pure] {
            let file = std::fs::File::options()
                .write(true)
                .open(dir.join(path))
                .unwrap();
            file.set_modified(time).unwrap();
        }
    }

    fn remove(&self, path: &str) {
        for dir in [&self.git, &self.pure] {
            std::fs::remove_file(dir.join(path)).unwrap();
        }
    }

    /// Has real git complete the indexes with the size and times of unmodified
    /// files. puregit records them itself, but not on every platform.
    fn refresh(&self) {
        for dir in [&self.git, &self.pure] {
            self.real(dir, &["update-index", "-q", "--refresh"]);
        }
    }

    /// The content of a file, which must be the same in both work trees.
    fn content(&self, path: &str) -> Vec<u8> {
        let [git, pure] = [&self.git, &self.pure].map(|d| std::fs::read(d.join(path)).unwrap());
        assert!(
            git == pure,
            "{path} {:?}\n git: {:?}\npure: {:?}",
            self.settings,
            String::from_utf8_lossy(&git),
            String::from_utf8_lossy(&pure)
        );
        git
    }

    /// The indexes must be the same, and what either tool has to say about its
    /// work tree. `git status` takes a file whose size has changed for modified
    /// even if its converted content has not; it is made to look here by
    /// dropping the sizes from the index.
    fn check(&self) {
        self.same(&["ls-files", "-s"]);
        for dir in [&self.git, &self.pure] {
            let index = self.real(dir, &["ls-files", "-s"]);
            if index.out().lines().all(|l| l.contains(" 0\t")) {
                let tree = self.real(dir, &["write-tree"]);
                assert!(self.real(dir, &["read-tree", tree.out().trim()]).ok());
            }
        }
        self.same(&["status", "--porcelain"]);
        // git says more here about files that turn out not to be different.
        let args = &["diff"][..];
        let git = self.real(&self.git, args);
        let pure = self.ctx.pure(&self.pure, args);
        support::assert_same(args, &git, &pure);
    }
}

const SETTINGS: &[&[(&str, &str)]] = &[
    &[],
    &[("core.autocrlf", "true")],
    &[("core.autocrlf", "input")],
    &[("core.eol", "crlf")],
    &[("core.eol", "lf")],
    &[("core.autocrlf", "true"), ("core.eol", "lf")],
    &[("core.autocrlf", "input"), ("core.eol", "crlf")],
];

const ATTRIBUTES: &[(&str, &str)] = &[
    ("none", "other"),
    ("text", "text"),
    ("bin", "-text"),
    ("macro", "binary"),
    ("auto", "text=auto"),
    ("autolf", "text=auto eol=lf"),
    ("autocr", "text=auto eol=crlf"),
    ("lf", "eol=lf"),
    ("crlf", "text eol=crlf"),
    ("eolcr", "eol=crlf"),
    ("old", "crlf"),
    ("noold", "-crlf"),
    ("oldin", "crlf=input"),
    ("odd", "text=yes eol=cr"),
    ("id", "ident text"),
];

const CONTENTS: &[(&str, &[u8])] = &[
    ("lf", b"one\ntwo\n"),
    ("crlf", b"one\r\ntwo\r\n"),
    ("mix", b"one\r\ntwo\nthree"),
    ("lone", b"one\rtwo\r\n"),
    ("lonelf", b"one\rtwo\n"),
    ("zero", b"one\0\r\ntwo\n"),
    ("ctl", b"\x01\x02\r\nshort\n"),
    ("eof", b"one\r\n\x1a"),
    ("double", b"one\r\r\ntwo\n"),
    ("high", b"\xe9\xff\r\n\xe8\n"),
    ("empty", b""),
    ("nonl", b"one"),
    ("id", b"$Id$\r\n$Id: x $\n$Id: a b $\n"),
];

fn attributes_file() -> String {
    (ATTRIBUTES.iter())
        .map(|(name, attributes)| format!("*.{name} {attributes}\n"))
        .collect()
}

/// Stages, compares, checks out and edits every combination.
#[test]
fn settings_attributes_and_contents() {
    let Some(ctx) = Ctx::new("eol-matrix") else {
        return;
    };
    let names: Vec<String> = (CONTENTS.iter())
        .flat_map(|(c, _)| ATTRIBUTES.iter().map(move |(a, _)| format!("{c}.{a}")))
        .collect();
    let mut seed = 20_240_229u32;
    let mut random = move |below: usize| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) as usize % below
    };
    check_all(SETTINGS.iter().enumerate(), |(n, settings)| {
        let pair = Pair::new(&ctx, &format!("s{n}"), settings);
        pair.write(".gitattributes", attributes_file().as_bytes());
        for (c, content) in CONTENTS {
            for (a, _) in ATTRIBUTES {
                pair.write(&format!("{c}.{a}"), content);
            }
        }
        // The warnings are part of what is compared here.
        pair.same(&["add", "."]);
        pair.check();
        pair.run(&["commit", "-q", "-m", "one"]);

        // Checked out again, files need not be what they were.
        for name in &names {
            pair.remove(name);
        }
        pair.run(&["reset", "-q", "--hard"]);
        for name in &names {
            pair.content(name);
        }
        pair.check();

        // Some of them edited.
        for _ in 0..60 {
            let name = &names[random(names.len())];
            let (_, content) = CONTENTS[random(CONTENTS.len())];
            pair.write(
                name,
                &[content, b"tail\n"].concat()[random(2) * content.len()..],
            );
        }
        pair.check();
        pair.run(&["commit", "-q", "-a", "-m", "two"]);
        pair.check();
        pair.same(&["cat-file", "-p", "HEAD^{tree}"]);

        // And back, where only what differs is written.
        pair.run(&["checkout", "-q", "HEAD~1"]);
        for name in &names {
            pair.content(name);
        }
        pair.check();
    });
}

/// `core.safecrlf=true` refuses, and then nothing is staged.
#[test]
fn safecrlf() {
    let Some(ctx) = Ctx::new("eol-safe") else {
        return;
    };
    for autocrlf in ["true", "input"] {
        for safecrlf in ["true", "warn", "false"] {
            let pair = Pair::new(
                &ctx,
                &format!("{autocrlf}-{safecrlf}"),
                &[("core.autocrlf", autocrlf), ("core.safecrlf", safecrlf)],
            );
            for (name, content) in &CONTENTS[..5] {
                pair.write(name, content);
                pair.same(&["add", name]);
            }
            pair.write("new/lf", b"a\n");
            pair.write("new/crlf", b"b\r\n");
            pair.same(&["add", "new"]);
            pair.same(&["add", "-N", "new"]);
            pair.same(&["ls-files", "-s"]);
            // With `diff` it is never more than a warning.
            pair.run(&["commit", "-q", "-m", "one"]);
            pair.write("mix", b"four\r\nfive\n");
            pair.same(&["diff"]);
            pair.same(&["status", "--porcelain"]);
            pair.same(&["commit", "-q", "-a", "-m", "two"]);
            pair.same(&["ls-files", "-s"]);
            pair.same(&["rm", "--cached", "mix"]);
        }
    }
    let mut pair = Pair::new(&ctx, "bad", &[]);
    pair.write("f", b"a\n");
    pair.set("core.eol", "bogus");
    pair.same(&["add", "f"]);
    for key in ["core.autocrlf", "core.safecrlf"] {
        pair.set(key, "bogus");
        let git = pair.real(&pair.git, &["status"]);
        let pure = ctx.pure(&pair.pure, &["status"]);
        assert_eq!((git.code, pure.code), (128, 128));
        assert!(pure.err().contains(&format!("'{key}'")), "{}", pure.err());
        pair.set(key, "false");
    }
}

/// Changed attributes and settings do not make files modified until they are
/// touched, or `add --renormalize` is told to look at them.
#[test]
fn files_from_before_a_change_of_rules() {
    let Some(ctx) = Ctx::new("eol-rules") else {
        return;
    };
    let mut pair = Pair::new(&ctx, "rules", &[]);
    pair.write("crlf", b"a\r\nb\r\n");
    pair.write("lf", b"a\nb\n");
    pair.write("sub/crlf", b"c\r\n");
    pair.write("edited", b"d\r\n");
    pair.same(&["add", "."]);
    pair.run(&["commit", "-q", "-m", "one"]);
    pair.refresh();
    pair.write(".gitattributes", b"* text\n");
    pair.same(&["status", "--porcelain"]);
    pair.same(&["add", "crlf", "lf"]);
    pair.same(&["ls-files", "-s"]);
    pair.same(&["diff"]);
    pair.age("crlf", 1800);
    pair.same(&["status", "--porcelain"]);
    pair.same(&["diff"]);
    pair.write("edited", b"longer\r\n");
    pair.same(&["diff"]);
    pair.same(&["add", "--renormalize", "-n", "."]);
    pair.same(&["add", "--renormalize", "."]);
    pair.same(&["ls-files", "-s"]);
    pair.same(&["status", "--porcelain"]);

    // With `text=auto`, CRLF files stay as they are, also when edited.
    pair.write(".gitattributes", b"* text=auto\n");
    pair.run(&["reset", "-q", "--hard"]);
    pair.write(".gitattributes", b"* text=auto\n");
    pair.write("crlf", b"a\r\nB\r\n");
    pair.same(&["diff"]);
    pair.same(&["commit", "-q", "-a", "-m", "two"]);
    pair.same(&["ls-files", "-s"]);
    pair.run(&["add", "--renormalize", "."]);
    pair.same(&["ls-files", "-s"]);

    // Nor does `reset --hard` rewrite files that are not modified.
    pair.run(&["commit", "-q", "-m", "three"]);
    pair.set("core.autocrlf", "true");
    pair.write("lf", b"longer\ny\n");
    pair.same(&["add", "lf"]);
    pair.run(&["commit", "-q", "-m", "four"]);
    pair.refresh();
    std::thread::sleep(Duration::from_millis(1100));
    pair.same(&["add", "lf"]);
    pair.run(&["reset", "-q", "--hard"]);
    assert_eq!(pair.content("lf"), b"longer\ny\n");
    pair.age("lf", 1800);
    pair.run(&["reset", "-q", "--hard"]);
    assert_eq!(pair.content("lf"), b"longer\r\ny\r\n");
}

/// The attributes that count for a checkout are those of the version checked out.
#[test]
fn switching_between_branches_with_other_attributes() {
    let Some(ctx) = Ctx::new("eol-switch") else {
        return;
    };
    for (n, settings) in SETTINGS.iter().enumerate() {
        let pair = Pair::new(&ctx, &format!("s{n}"), settings);
        // The files differ in size as well, or git could miss that they do.
        for (n, branch, attributes) in [
            (2, "one", "* text=auto eol=crlf\n*.bin -text\n"),
            (3, "two", "* text=auto eol=lf\nd/* text eol=crlf\n"),
        ] {
            pair.run(&["checkout", "-q", "-b", branch]);
            pair.write(".gitattributes", attributes.as_bytes());
            pair.write("same", b"same\n");
            pair.write("f", format!("{branch}\n").repeat(n).as_bytes());
            pair.write("d/f", format!("{branch}\n").repeat(n).as_bytes());
            pair.write("x.bin", format!("{branch}\r\n").repeat(n).as_bytes());
            pair.same(&["add", "."]);
            pair.run(&["commit", "-q", "-m", branch]);
        }
        for branch in ["one", "two", "one"] {
            pair.run(&["checkout", "-q", branch]);
            for file in ["f", "d/f", "x.bin", "same"] {
                pair.content(file);
            }
            pair.check();
        }
        pair.run(&["worktree", "add", "-q", "wt", "two"]);
        for file in ["f", "d/f", "x.bin", "same"] {
            pair.content(&format!("wt/{file}"));
        }
    }
}

/// Merges work on what is in the repository, and conflicts are shown with the
/// work tree's line endings.
#[test]
fn merges() {
    let Some(ctx) = Ctx::new("eol-merge") else {
        return;
    };
    for (n, settings) in SETTINGS.iter().enumerate() {
        let pair = Pair::new(&ctx, &format!("s{n}"), settings);
        let commit = |ours: &str, clean: &str| {
            for (file, line) in [("conflict", ours), ("clean", clean), ("t.txt", ours)] {
                let text = format!("1\r\n{line}\r\n3\r\n4\r\n5\r\n{clean}\r\n");
                pair.write(file, text.as_bytes());
            }
            pair.run(&["add", "."]);
            pair.run(&["commit", "-q", "-m", ours]);
        };
        pair.write(".gitattributes", b"*.txt text=auto\n");
        commit("base", "base");
        pair.run(&["checkout", "-q", "-b", "other"]);
        commit("theirs", "base");
        pair.run(&["checkout", "-q", "main"]);
        commit("ours", "changed");
        pair.same(&["merge", "other"]);
        for file in ["conflict", "clean", "t.txt"] {
            pair.content(file);
        }
        pair.check();
        pair.run(&["merge", "--abort"]);
        pair.check();
        for file in ["conflict", "clean", "t.txt"] {
            pair.content(file);
        }
    }
}

/// `merge.renormalize`: one side has normalised the files, the other one has
/// edited or deleted them.
#[test]
fn merge_renormalize() {
    let Some(ctx) = Ctx::new("eol-renormalize") else {
        return;
    };
    for renormalize in ["false", "true"] {
        let pair = Pair::new(&ctx, renormalize, &[("merge.renormalize", renormalize)]);
        let lines = |edit: &str| format!("1\r\n2{edit}\r\n3\r\n4\r\n5\r\n").into_bytes();
        for file in ["edited", "deleted", "both", "id"] {
            pair.write(file, &lines(""));
        }
        pair.write(".gitattributes", b"");
        pair.run(&["add", "."]);
        pair.run(&["commit", "-q", "-m", "base"]);
        pair.run(&["checkout", "-q", "-b", "other"]);
        pair.write("edited", &lines(" edited"));
        pair.write("both", &lines(" theirs"));
        pair.write("id", b"1\r\n2\r\n3\r\n4\r\n5\r\n$Id: 1 $\r\n");
        pair.remove("deleted");
        pair.run(&["commit", "-q", "-a", "-m", "theirs"]);
        pair.run(&["checkout", "-q", "main"]);
        pair.write(".gitattributes", b"* text=auto\nid text ident\n");
        pair.write("both", &lines(" ours"));
        pair.run(&["add", "--renormalize", "."]);
        pair.run(&["add", "."]);
        pair.run(&["commit", "-q", "-m", "ours"]);
        pair.same(&["merge", "other"]);
        pair.same(&["ls-files", "-s"]);
        for file in ["edited", "both", "id"] {
            pair.content(file);
        }
        assert_eq!(
            pair.git.join("deleted").exists(),
            pair.pure.join("deleted").exists()
        );
    }
}

#[test]
fn hash_object_takes_the_path_into_account() {
    let Some(ctx) = Ctx::new("eol-hash") else {
        return;
    };
    let pair = Pair::new(&ctx, "hash", &[("core.autocrlf", "true")]);
    pair.write(".gitattributes", b"*.bin -text\nsub/* -text\n");
    for file in ["a", "a.bin", "sub/a"] {
        pair.write(file, b"a\r\nb\r\n");
    }
    pair.write("lf", b"a\n");
    for args in [
        &["hash-object", "a", "a.bin", "sub/a", "lf"][..],
        &["hash-object", "-w", "a", "lf"],
        &["hash-object", "--no-filters", "a"],
        &["hash-object", "--path=x.bin", "a"],
        &["hash-object", "--path", "sub/../y", "a.bin"],
        &["hash-object", "-w", "--path=x", "--", "lf"],
    ] {
        pair.same(args);
    }
    for args in [
        &["hash-object", "--stdin"][..],
        &["hash-object", "--stdin", "--path=x"],
        &["hash-object", "--stdin", "--path=x.bin"],
        &["hash-object", "--stdin", "--no-filters"],
    ] {
        pair.same_with(args, Some(b"a\r\n"));
    }
    let wrong = ["hash-object", "--path=x", "--no-filters", "a"];
    let (git, pure) = (pair.real(&pair.git, &wrong), ctx.pure(&pair.pure, &wrong));
    assert_eq!((git.code, git.err_line()), (pure.code, pure.err_line()));
    // What is in the index does not matter here.
    pair.run(&["add", "a.bin"]);
    pair.write(".gitattributes", b"");
    pair.same(&["hash-object", "a.bin", "a"]);
}

#[test]
fn working_tree_encoding() {
    let Some(ctx) = Ctx::new("eol-encoding") else {
        return;
    };
    let utf16 = |text: &str, little: bool| -> Vec<u8> {
        text.encode_utf16()
            .flat_map(|u| {
                if little {
                    u.to_le_bytes()
                } else {
                    u.to_be_bytes()
                }
            })
            .collect()
    };
    let text = "h\u{e9}\u{1f600}\r\nx\r\n";
    let (le, be) = (utf16(text, true), utf16(text, false));
    let (mark_le, mark_be) = (
        [b"\xff\xfe", &le[..]].concat(),
        [b"\xfe\xff", &be[..]].concat(),
    );
    let pair = Pair::new(&ctx, "enc", &[]);
    pair.write(
        ".gitattributes",
        b"* text eol=crlf\n\
          *.u16 working-tree-encoding=UTF-16\n\
          *.le working-tree-encoding=UTF-16LE\n\
          *.be working-tree-encoding=utf-16be\n\
          *.lebom working-tree-encoding=UTF-16LE-BOM\n\
          *.u8 working-tree-encoding=utf8\n\
          *.bad working-tree-encoding=NOPE\n\
          *.none -working-tree-encoding\n\
          *.set working-tree-encoding\n",
    );
    pair.same(&["add", ".gitattributes"]);
    let mut stored = vec![];
    for (name, content) in [
        ("a.u16", &mark_le),
        ("b.u16", &mark_be),
        ("c.u16", &le),
        ("a.le", &le),
        ("b.le", &mark_le),
        ("a.be", &be),
        ("b.be", &mark_be),
        ("a.lebom", &mark_le),
        ("a.u8", &text.as_bytes().to_vec()),
        ("a.none", &text.as_bytes().to_vec()),
        ("a.bad", &text.as_bytes().to_vec()),
        ("e.bad", &vec![]),
        ("e.u16", &vec![]),
    ] {
        pair.write(name, content);
        if pair.same(&["add", name]).ok() {
            stored.push(name);
        }
        pair.same(&["ls-files", "-s"]);
    }
    assert_eq!(stored.len(), 9, "{stored:?}");
    pair.run(&["commit", "-q", "-m", "one"]);
    // The byte order of UTF-16 depends on the `iconv` that git was built with.
    stored.retain(|name| cfg!(target_os = "linux") || !name.ends_with(".u16"));
    for name in &stored {
        pair.remove(name);
    }
    pair.run(&["reset", "-q", "--hard"]);
    for name in &stored {
        pair.content(name);
    }
    pair.same(&["status", "--porcelain", "--untracked-files=no"]);
    pair.write("a.le", &utf16("new\r\n", true));
    pair.same(&["diff"]);

    // What cannot be encoded is checked out as it is, with an error.
    let pair = Pair::new(&ctx, "out", &[]);
    pair.write("f", b"\xff\n");
    pair.run(&["add", "f"]);
    pair.run(&["commit", "-q", "-m", "one"]);
    pair.write(".gitattributes", b"f working-tree-encoding=UTF-16LE\n");
    pair.run(&["add", ".gitattributes"]);
    pair.run(&["commit", "-q", "-m", "two"]);
    pair.remove("f");
    let args = ["reset", "-q", "--hard"];
    let (git, pure) = (pair.real(&pair.git, &args), ctx.pure(&pair.pure, &args));
    assert_eq!((git.code, pure.code), (0, 0));
    let message = "error: failed to encode 'f' from UTF-8 to UTF-16LE";
    assert!(git.err().contains(message), "{}", git.err());
    assert_eq!(pure.err().trim(), message);
    pair.content("f");

    // Without a name, nothing works.
    pair.write("x.set", b"a\n");
    pair.write(".gitattributes", b"*.set working-tree-encoding\n");
    pair.same(&["add", "x.set"]);
}

/// Drivers other than Git LFS are not run. That matters only if one is needed.
#[test]
fn external_filters() {
    let Some(ctx) = Ctx::new("eol-filter") else {
        return;
    };
    let mut pair = Pair::new(&ctx, "filter", &[]);
    pair.write("a", b"a\n");
    pair.write(".gitattributes", b"a filter=foo\nb filter=foo eol=crlf\n");
    pair.write("b", b"b\r\n");
    pair.same(&["add", "."]);
    pair.run(&["commit", "-q", "-m", "one"]);
    pair.refresh();

    pair.set("filter.foo.required", "true");
    pair.same(&["status", "--porcelain"]);
    pair.write("a", b"other\n");
    for args in [
        &["add", "a"][..],
        &["commit", "-q", "-a", "-m", "x"],
        &["hash-object", "a"],
        &["diff"],
        &["status", "--porcelain"],
    ] {
        pair.same(args);
    }
    pair.same(&["hash-object", "--no-filters", "a"]);
    pair.set("filter.foo.smudge", "false");
    let args = ["reset", "-q", "--hard"];
    let (git, pure) = (pair.real(&pair.git, &args), ctx.pure(&pair.pure, &args));
    assert_eq!((git.code, pure.code), (128, 128));
    let last = |o: &Out| o.err().lines().last().unwrap_or_default().to_string();
    assert_eq!(last(&git), last(&pure));
}

/// The library reports to whoever asks, and prints nothing.
#[test]
fn notices_from_the_library() {
    let Some(ctx) = Ctx::new("eol-library") else {
        return;
    };
    let pair = Pair::new(&ctx, "lib", &[("core.autocrlf", "true")]);
    pair.write("f", b"a\n");
    let mut repo = Repository::open(&pair.pure).unwrap();
    repo.add_path("f").unwrap();
    pair.write("f", b"b\nc\n");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    repo.set_notice_handler(Some(Arc::new(move |notice: &ConversionNotice| {
        sink.lock().unwrap().push(notice.clone());
    })));
    repo.add_path("f").unwrap();
    let expected = ConversionNotice::LineEndings {
        path: b"f".to_vec(),
        change: EolChange::LfToCrlf,
    };
    assert_eq!(*seen.lock().unwrap(), [expected]);
    let out = repo.convert_to_repository(b"g", b"a\r\n", false).unwrap();
    assert_eq!(out, b"a\n");
}

#[test]
fn legacy_charsets_and_wide_characters() {
    let Some(ctx) = Ctx::new("legacy-encodings") else {
        return;
    };
    let pair = Pair::new(&ctx, "charsets", &[]);
    let cases: &[(&str, &[u8])] = &[
        ("ISO-8859-1", b"caf\xe9\r\n"),
        ("WINDOWS-1252", b"\x80\x93\x94\r\n"),
        ("KOI8-R", b"\xf0\xd2\xc9\xd7\xc5\xd4\r\n"),
        ("SHIFT-JIS", b"\x93\xfa\x96\x7b\r\n"),
        ("EUC-JP", b"\xc6\xfc\xcb\xdc\r\n"),
        ("GB18030", b"\xd6\xd0\xce\xc4\r\n"),
        ("BIG5", b"\xa4\xa4\xa4\xe5\r\n"),
        ("UTF-32LE", b"A\0\0\0\x00\xf6\x01\0"),
        ("UTF-32BE", b"\0\0\0A\0\x01\xf6\x00"),
    ];
    let attrs: String = cases
        .iter()
        .enumerate()
        .map(|(i, (enc, _))| format!("f{i} text eol=crlf working-tree-encoding={enc}\n"))
        .collect();
    pair.write(".gitattributes", attrs.as_bytes());
    for (i, (_, bytes)) in cases.iter().enumerate() {
        pair.write(&format!("f{i}"), bytes);
    }
    assert!(pair.same(&["add", "."]).ok());
    pair.same(&["ls-files", "-s"]);
    pair.run(&["commit", "-qm", "encoded"]);
    for i in 0..cases.len() {
        pair.remove(&format!("f{i}"));
    }
    pair.run(&["reset", "--hard", "-q"]);
    for i in 0..cases.len() {
        pair.content(&format!("f{i}"));
    }
    pair.write("f3", b"\x93");
    assert!(!pair.same(&["add", "f3"]).ok());
    pair.same(&["ls-files", "-s"]);
}

#[cfg(target_os = "linux")]
#[test]
fn byte_order_and_roundtrip_checks() {
    let Some(ctx) = Ctx::new("roundtrip") else {
        return;
    };
    let mut pair = Pair::new(&ctx, "check", &[]);
    for (enc, bytes, success) in [
        ("SHIFT-JIS", &b"\\~\n"[..], true),
        ("utf-32", b"A\0\0\0", false),
        ("utf-32", b"\0\0\xfe\xff\0\0\0A", true),
        ("utf-32LE", b"\xff\xfe\0\0B\0\0\0C\0\0\0", false),
        ("ISO-8859-1", b"\xff\xfe\x80", true),
        ("WINDOWS-1252", b"\x81", false),
        ("CP932", b"\x87\x90", true),
    ] {
        pair.write(
            ".gitattributes",
            format!("f working-tree-encoding={enc}\n").as_bytes(),
        );
        pair.write("f", bytes);
        assert_eq!(pair.same(&["add", "f"]).ok(), success, "{enc}");
        pair.same(&["ls-files", "-s"]);
    }
    pair.set("core.checkRoundtripEncoding", "shift-jis, cp932");
    pair.write("f", b"\x87\x90 more");
    assert!(!pair.same(&["add", "f"]).ok());
    assert!(pair.same(&["add", "--renormalize", "f"]).ok());
    pair.same(&["ls-files", "-s"]);
    pair.set("core.checkRoundtripEncoding", "");
    pair.write("f", b"\x87\x90");
    assert!(pair.same(&["add", "f"]).ok());
}

#[test]
fn log_decodes_declared_commit_charset() {
    let Some(ctx) = Ctx::new("encoded-log") else {
        return;
    };
    let pair = Pair::new(&ctx, "log", &[]);
    for dir in [&pair.git, &pair.pure] {
        let out = ctx.run_full(
            Tool::Git,
            dir,
            &[
                "-c",
                "i18n.commitEncoding=SHIFT-JIS",
                "commit",
                "--allow-empty",
                "-q",
                "-F",
                "-",
            ],
            Some(b"\x93\xfa\x96\x7b\n"),
            &[],
        );
        assert!(out.ok(), "{}", out.err());
    }
    assert_eq!(pair.same(&["log", "--format=%s"]).out(), "日本\n");
}
