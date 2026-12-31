//! Interoperability tests for how the `puregit` CLI selects paths: pathspecs
//! with wildcards and magic, the options of `add`, `mv` of directories and
//! several files, names with unusual characters, and `<rev>:./<path>`. Each
//! scenario runs the same command with real `git` and compares.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use support::{Ctx, Tool, check_all, write};

/// Creates the context or skips the test when git is missing.
macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(c) => c,
            None => return,
        }
    };
}

/// A pair of equal repositories, one for each tool.
struct Pair<'a> {
    ctx: &'a Ctx,
    git: PathBuf,
    pure: PathBuf,
}

impl<'a> Pair<'a> {
    /// Two repositories with these files, those in `tracked` committed.
    fn new(ctx: &'a Ctx, name: &str, tracked: &[&str], untracked: &[&str]) -> Pair<'a> {
        let pair = Pair {
            ctx,
            git: ctx.dir(&format!("{name}-git")),
            pure: ctx.dir(&format!("{name}-pure")),
        };
        for d in [&pair.git, &pair.pure] {
            ctx.git_init(d, &[]);
            for f in tracked {
                // Every file has its own content, so that none is a rename of
                // another by accident.
                write(d, f, &format!("this is {f}\n"));
            }
            ctx.git_ok(d, &["add", "-A"]);
            ctx.git_ok(d, &["commit", "-q", "--allow-empty", "-m", "start"]);
            for f in untracked {
                write(d, f, &format!("this is {f}\n"));
            }
        }
        pair
    }

    /// Does the same to both.
    fn each(&self, f: impl Fn(&Path)) -> &Self {
        f(&self.git);
        f(&self.pure);
        self
    }

    /// Runs `args` in the subdirectory `sub` of both and requires the same exit
    /// code, output, and (but for usage errors) messages. The placeholder
    /// `ROOT` stands for the path of the repository, in arguments and results.
    fn same(&self, sub: &str, args: &[&str]) -> &Self {
        self.same_env(sub, args, &[])
    }

    fn same_env(&self, sub: &str, args: &[&str], env: &[(&str, &str)]) -> &Self {
        let run = |tool: Tool, root: &Path| {
            let name = root.to_str().unwrap().replace('\\', "/");
            let args: Vec<String> = args.iter().map(|a| a.replace("ROOT", &name)).collect();
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let o = self.ctx.run_full(tool, &root.join(sub), &args, None, env);
            let plain = |s: String| s.replace(&name, "ROOT");
            let mut err = if o.code == 129 {
                String::new()
            } else {
                plain(o.err())
            };
            // git mentions the directories it looks for in vain.
            err = (err.split_inclusive('\n'))
                .filter(|l| !l.starts_with("warning: could not open directory"))
                .collect();
            // Messages git 2.56 reworded: accept either version's.
            for (old, new) in REWORDED {
                err = err.replace(old, new);
            }
            // On Windows git may spell the path of a temporary directory in
            // another way.
            if cfg!(windows)
                && let Some(at) = err.find(" outside repository at ")
            {
                err.truncate(at);
            }
            (o.code, plain(o.out()), err)
        };
        assert_eq!(
            run(Tool::Git, &self.git),
            run(Tool::Pure, &self.pure),
            "in {sub:?}: {args:?}"
        );
        self
    }

    /// [`Pair::same`], and the repositories must end up the same.
    fn step(&self, sub: &str, args: &[&str]) -> &Self {
        self.same(sub, args);
        assert_eq!(
            self.state(&self.git),
            self.state(&self.pure),
            "after {args:?} in {sub:?}"
        );
        self
    }

    fn state(&self, dir: &Path) -> String {
        let mut files = Vec::new();
        list(dir, "", &mut files);
        format!("{}{}", self.ctx.state(dir), files.join("\n"))
    }
}

/// Every file and directory beneath `dir`, but for `.git`.
fn list(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let path = format!("{prefix}{name}");
        if e.file_type().unwrap().is_dir() {
            out.push(format!("{path}/"));
            list(&e.path(), &format!("{path}/"), out);
        } else {
            let content = std::fs::read(e.path()).unwrap_or_default();
            out.push(format!("{path}: {}", String::from_utf8_lossy(&content)));
        }
    }
}

/// Whether a case names a *file* with a slash at the end. Git for Windows takes
/// the slash for nothing there, git elsewhere and puregit for a directory.
fn file_with_slash(args: &[&str]) -> bool {
    cfg!(windows) && args.iter().any(|a| ["n/", "b/"].contains(a))
}

/// Messages that git 2.56 words differently from earlier versions, as (earlier,
/// 2.56). puregit has the new wording; the installed git may have either.
const REWORDED: &[(&str, &str)] = &[
    (
        "options '-A' and '-u' cannot be used together",
        "options '-u/--update' and '-A/--all' cannot be used together",
    ),
    (
        "renaming 'a' failed: No such file or directory",
        "destination directory does not exist, source=a, destination=nope/x",
    ),
    (
        "renaming 'a' failed: Not a directory",
        "destination is not a directory, source=a, destination=c/x",
    ),
];

const PLAIN: &[&str] = &[
    "a.c",
    "b.c",
    "D.C",
    "d/a.c",
    "d/s/a.txt",
    "d/s/b.c",
    "e/f",
    "[z]",
    "z",
    "[q",
    "d[s]/k",
    "wx",
];

/// Pathspecs to try everywhere.
const SPECS: &[&[&str]] = &[
    &["*.c"],
    &["*"],
    &["[z]"],
    &["[q"],
    &["d/[s]"],
    &["d/*"],
    &["d?*"],
    &["d?s?b.c"],
    &["d[/]a.c"],
    &["d[s]"],
    &["d[s]/"],
    &["e*"],
    &["e?"],
    &["e*/"],
    &["s/../*.txt"],
    &["../*.c"],
    &[":(glob)*.c"],
    &[":(glob)**/*.c"],
    &[":(glob)d/**"],
    &[":(glob)d"],
    &[":(glob)*"],
    &[":(glob)**"],
    &[":(glob)d/**/b.c"],
    &[":(glob)d/**b.c"],
    &[":(glob)**b.c"],
    &[":(glob)d/***"],
    &[":(icase)A.c"],
    &[":(icase)D"],
    &[":(icase)D/A.C"],
    &[":(icase)[D]*"],
    &[":(icase)[!D]*"],
    &[":(icase)[A-D]*"],
    &[":(icase)[[:upper:]]"],
    &[":(icase,glob)*.C"],
    &[":(icase)../D"],
    &[":(literal)*.c"],
    &[":(literal)[z]"],
    &[":(top)*.c"],
    &[":/"],
    &[":/a.c"],
    &[":/:a.c"],
    &[":/../a"],
    &[":(top)d//a.c"],
    &[":(top)./a.c"],
    &[":"],
    &[":", "*.txt"],
    &[":!d"],
    &[":!s"],
    &["d", ":^d"],
    &[":!*.c", "*"],
    &[":!"],
    &[":/!d/s"],
    &[":!/d/s"],
    &[":(top,exclude)a.c"],
    &[":(exclude,icase)D"],
    &["::a.c"],
    &[":a.c"],
    &[":()a.c"],
    &[":(top,,icase)A.C"],
    &[":!a.c", ":/a.c"],
    &["ROOT/*.c"],
    &[":(top)ROOT/e"],
    &["nope*"],
    &[":(foo)x"],
    &[":(top"],
    &[":("],
    &[":(TOP)a"],
    &[":( top)a"],
    &[":(glob,literal)x"],
    &[":@x"],
    &[":-x"],
    &[""],
    &[":(icase)../../x"],
];

#[test]
fn pathspecs_select_what_git_selects() {
    let ctx = ctx!("ps-select");
    let mut files = PLAIN.to_vec();
    if cfg!(unix) {
        files.extend(["x*y", "xzy", "w*/k", ":c", "back\\slash"]);
    }
    let r = Pair::new(&ctx, "sel", &files, &[]);
    for sub in ["", "d", "d/s"] {
        for spec in SPECS {
            r.same(sub, &[&["ls-files", "--"], *spec].concat());
        }
        for spec in SPECS {
            // `rm` in earnest would leave nothing to select.
            let index = |d: &Path| d.join(".git/index");
            r.each(|d| drop(std::fs::copy(index(d), index(d).with_extension("old"))));
            r.same(sub, &[&["rm", "--cached", "--"], *spec].concat());
            r.each(|d| drop(std::fs::copy(index(d).with_extension("old"), index(d))));
            r.same(sub, &[&["rm", "-r", "--cached", "--"], *spec].concat());
            r.each(|d| drop(std::fs::copy(index(d).with_extension("old"), index(d))));
        }
    }
    if cfg!(unix) {
        for spec in ["x*y", "x\\*y", "\\:c", "./:c", ":(literal)w*", "w*", "w*/"] {
            r.same("", &["ls-files", spec]);
        }
    }
    r.step("", &["rm", "d/s", "d/*"]);
    r.step("", &["rm", "*.txt", "D.C"]);
    r.step("d", &["rm", ":!nope", "../b.c", "*.c"]);
}

#[test]
fn status_takes_pathspecs() {
    let ctx = ctx!("ps-status");
    let untracked = [
        "nn",
        "d/nn",
        "un/g",
        "un/s/f",
        "d/un/g",
        "d/un/s/f",
        "d/un/s/t.c",
        "u",
    ];
    let r = Pair::new(&ctx, "st", PLAIN, &untracked);
    r.each(|d| {
        write(d, "a.c", "changed\n");
        write(d, "d/a.c", "changed\n");
        std::fs::remove_file(d.join("b.c")).unwrap();
        ctx.git_ok(d, &["mv", "d/s/b.c", "d/s/c.c"]);
        ctx.git_ok(d, &["mv", "z", "zz"]);
    });
    let more: &[&[&str]] = &[
        &["."],
        &["un"],
        &["un/"],
        &["un/g"],
        &["un/s"],
        &["un/s/f"],
        &["un/*"],
        &["un/?"],
        &["u*"],
        &["*g"],
        &["*/f"],
        &[":(glob)u*"],
        &[":(glob)un/*"],
        &[":(glob)*/un"],
        &[":(icase)UN"],
        &[":!un"],
        &[":!un/g"],
        &[":!un/g", ":!un/s"],
        &["un", "a.c"],
        &["u"],
        &["nope"],
        &["../.."],
        // Both ends of a rename, or one of them.
        &["s"],
        &["s/b.c"],
        &["s/c.c"],
        &["zz"],
        &["z"],
    ];
    // git gives up on a path that is not in its plain form ("oops in
    // prep_exclude"), so there is nothing to compare with.
    let odd = [":/../a", ":(top)d//a.c", ":(top)./a.c", ":(top)ROOT/e"];
    for sub in ["", "d"] {
        for spec in SPECS.iter().chain(more) {
            // With an additional pattern that could match in there, it lists the
            // files of a directory another pathspec selects as a whole.
            let mixed = *spec == [":", "*.txt"];
            if mixed || spec.iter().any(|s| odd.contains(s)) {
                continue;
            }
            for opts in [
                &["status", "-s", "--"][..],
                &["status", "--porcelain", "-uall", "--"],
                &["status", "-uno", "--"],
                &["status", "--"],
            ] {
                r.same(sub, &[opts, *spec].concat());
            }
        }
    }
    r.same("", &["status", "un", "a.c"]);
}

#[test]
fn check_ignore_takes_names() {
    let ctx = ctx!("ps-ignore");
    let r = Pair::new(&ctx, "ign", &["d/k"], &[]);
    r.each(|d| write(d, ".gitignore", "*.c\n"));
    for args in [
        &["a.c", ":(top)a.c", ":/a.c", ":a.c", "zz.c"][..],
        &["*.c"],
        &[":(icase)A.C"],
        &[":(literal)a.c"],
        &[":(glob)a.c"],
        &[":!a.c"],
        &[":(foo)a.c"],
        &["."],
        &[":/"],
    ] {
        r.same("d", &[&["check-ignore", "--"], args].concat());
    }
}

/// The files `add` is tried on: all sorts of ignored, new and changed ones.
fn add_pair<'a>(ctx: &'a Ctx, name: &str) -> Pair<'a> {
    let tracked = ["a", "b", "d/a", "d/s/x"];
    let new = [
        "x.log", "d/y.log", "keep.log", "bld/f", "bld/x/g", "d/bld/f", "d/s/new", "n",
    ];
    let r = Pair::new(ctx, name, &tracked, &new);
    r.each(|d| {
        write(d, ".gitignore", "*.log\nbld/\n!keep.log\n");
        write(d, "b", "changed\n");
        write(d, "d/a", "changed\n");
        std::fs::remove_file(d.join("a")).unwrap();
        std::fs::create_dir(d.join("empty")).unwrap();
    });
    r
}

#[test]
fn add_options_and_refusals() {
    let ctx = ctx!("ps-add");
    let cases = [
        ("", &["add"][..]),
        ("", &["add", "-n"]),
        ("", &["add", "."]),
        ("", &["add", "-v", "."]),
        ("", &["add", "-n", "."]),
        ("d", &["add", "-nv", "."]),
        ("d", &["add", "-A", "-v"]),
        ("d", &["add", "-v", "-A", "."]),
        ("d", &["add", "-u", "-v"]),
        ("d", &["add", "-uv", "."]),
        ("d", &["add", "-un", ".."]),
        ("", &["add", "-A", "-u"]),
        ("", &["add", "-uA"]),
        ("", &["add", "--update", "n"]),
        ("", &["add", "-u", "x.log"]),
        ("", &["add", "-u", "bld"]),
        ("", &["add", "-u", "nope.log"]),
        ("", &["add", "-u", "*"]),
        // What matches nothing.
        ("", &["add", "nope", "n"]),
        ("", &["add", "n", "nope*"]),
        ("", &["add", "-A", "nope"]),
        ("", &["add", "x.log", "nope"]),
        ("", &["add", "?.log"]),
        ("", &["add", "bld/*"]),
        ("", &["add", "bld/nope"]),
        ("", &["add", "n/"]),
        ("", &["add", "empty*"]),
        ("", &["add", "empty", "empty/"]),
        ("", &["add", "--", "-x"]),
        ("", &["add", ".git", ".git/config"]),
        // What is ignored.
        ("", &["add", "x.log", "n"]),
        ("", &["add", "-n", "b", "x.log"]),
        ("", &["add", "bld/f", "d/y.log", "x.log"]),
        ("", &["add", "bld/x"]),
        ("", &["add", "bld/", "d/bld/f"]),
        ("d", &["add", "y.log", "../x.log", "s"]),
        ("", &["add", "-A", "x.log"]),
        ("", &["add", "*.log"]),
        ("", &["add", ":/x.log"]),
        ("", &["add", ":(literal)x.log"]),
        ("", &["add", ":(icase)X.LOG"]),
        ("", &["add", "-f", "x.log", "bld"]),
        ("", &["add", "-fv", "bld/x", "?.log"]),
        ("", &["add", "-fn", "."]),
        // Magic.
        ("", &["add", "-v", "*", ":!d"]),
        ("d", &["add", "-v", ":!s"]),
        ("d", &["add", "-v", ":"]),
        ("d", &["add", "-v", ":/"]),
        ("d", &["add", "-v", ":(glob)*"]),
        ("d", &["add", "-v", ":(icase)S/NEW"]),
        ("", &["add", "d", ":!d"]),
        ("", &["add", ":!nope", "nope"]),
        ("", &["add", ":(foo)x"]),
        ("", &["add", ""]),
        // Intent to add.
        ("", &["add", "-N", "n", "d"]),
        ("", &["add", "-N", "."]),
        ("", &["add", "-N", "x.log"]),
        ("", &["add", "-N", "-f", "x.log"]),
    ];
    check_all(cases.into_iter().enumerate(), |(n, (sub, args))| {
        if file_with_slash(args) {
            return;
        }
        let r = add_pair(&ctx, &format!("add{n}"));
        r.step(sub, args);
        // Whatever is staged, adding the rest must come out the same.
        r.step("", &["add", "-A"]);
    });
}

#[test]
fn add_of_tracked_but_ignored_files() {
    let ctx = ctx!("ps-forced");
    let r = add_pair(&ctx, "forced");
    r.step("", &["add", "-f", "x.log", "bld/f"]);
    r.each(|d| {
        write(d, "x.log", "changed\n");
        write(d, "bld/f", "changed\n");
    });
    r.step("", &["add", "x.log"]);
    r.step("", &["add", "bld/f"]);
    r.step("", &["add", "bld/x/g"]);
}

#[test]
fn add_hints() {
    let ctx = ctx!("ps-hints");
    let r = add_pair(&ctx, "hints");
    let on = [("GIT_ADVICE", "1")];
    // The wording of the line on how to turn a hint off depends on the version
    // of git, so only the hint itself is compared.
    for (args, hint) in [
        (&["add", "x.log"][..], "Use -f if you really want to add"),
        (&["add"], "Maybe you wanted to say 'git add .'?"),
    ] {
        for (tool, dir) in [(Tool::Git, &r.git), (Tool::Pure, &r.pure)] {
            let o = ctx.run_full(tool, dir, args, None, &on);
            assert!(o.err().contains(hint), "{tool:?} {args:?}: {}", o.err());
        }
    }
    r.each(|d| {
        ctx.git_ok(d, &["config", "advice.addIgnoredFile", "false"]);
        ctx.git_ok(d, &["config", "advice.addEmptyPathspec", "false"]);
    });
    r.same_env("", &["add", "x.log"], &on);
    r.same_env("", &["add"], &on);
}

#[test]
fn add_when_files_and_directories_trade_places() {
    let ctx = ctx!("ps-df");
    for (n, args) in [
        &["add", "-v", "a/x"][..],
        &["add", "-v", "a"],
        &["add", "."],
    ]
    .into_iter()
    .enumerate()
    {
        let r = Pair::new(&ctx, &format!("fd{n}"), &["a", "a.b", "c"], &[]);
        r.each(|d| {
            std::fs::remove_file(d.join("a")).unwrap();
            write(d, "a/x", "x\n");
        });
        r.step("", args);
    }
    let r = Pair::new(&ctx, "df", &["d/a", "d/s/x", "d.x"], &[]);
    r.each(|d| {
        std::fs::remove_dir_all(d.join("d")).unwrap();
        write(d, "d", "now a file\n");
    });
    r.step("", &["add", "-v", "d"]);
}

#[test]
fn add_embedded_repositories() {
    let ctx = ctx!("ps-sub");
    let r = Pair::new(&ctx, "sub", &["a"], &["b"]);
    let commit = |d: &Path| {
        write(d, "sub/f", "f\n");
        ctx.git_ok(&d.join("sub"), &["add", "f"]);
        ctx.git_ok(&d.join("sub"), &["commit", "-q", "-m", "x"]);
    };
    r.each(|d| {
        std::fs::create_dir(d.join("sub")).unwrap();
        ctx.git_init(&d.join("sub"), &[]);
    });
    r.step("", &["add", "sub"]);
    r.each(commit);
    r.step("", &["add", "sub"]);
    r.step("", &["add", "sub/f"]);
    r.each(|d| {
        write(d, "sub/g", "g\n");
        ctx.git_ok(&d.join("sub"), &["add", "g"]);
        ctx.git_ok(&d.join("sub"), &["commit", "-q", "-m", "y"]);
    });
    r.step("", &["add", "-v", "."]);
    r.step("", &["mv", "sub", "elsewhere"]);
}

#[test]
fn add_resolves_conflicts() {
    let ctx = ctx!("ps-conflict");
    let r = Pair::new(&ctx, "conflict", &["a", "b"], &[]);
    r.each(|d| {
        let id = ctx.git_ok(d, &["rev-parse", "HEAD:a"]);
        let id = id.trim();
        let mut lines = String::new();
        for name in ["a", "gone"] {
            lines += &format!("0 {} 0\t{name}\n", "0".repeat(id.len()));
            for stage in 1..=3 {
                lines += &format!("100644 {id} {stage}\t{name}\n");
            }
        }
        let args = ["update-index", "--index-info"];
        assert!(
            ctx.run_full(Tool::Git, d, &args, Some(lines.as_bytes()), &[])
                .ok()
        );
    });
    r.step("", &["mv", "a", "z"]);
    r.step("", &["mv", "-k", "a", "z"]);
    r.step("", &["add", "."]);
}

fn mv_pair<'a>(ctx: &'a Ctx, name: &str) -> Pair<'a> {
    let tracked = ["a", "b", "c", "d/a", "d/s/x", "e/f"];
    let r = Pair::new(ctx, name, &tracked, &["u", "un/f", "d/un"]);
    r.each(|d| {
        write(d, "a", "changed, not staged\n");
        std::fs::create_dir(d.join("empty")).unwrap();
    });
    r
}

#[test]
fn mv_moves_as_git_does() {
    let ctx = ctx!("ps-mv");
    let cases = [
        ("", &["mv", "a", "z"][..]),
        ("", &["mv", "-v", "a", "b", "e"]),
        ("", &["mv", "d", "e"]),
        ("", &["mv", "-v", "d", "new"]),
        ("", &["mv", "d/", "new/"]),
        ("", &["mv", "d", "un"]),
        ("", &["mv", "d//s", "e//"]),
        ("", &["mv", "d/a", "d/s", "e"]),
        ("d", &["mv", "s", ".."]),
        ("d", &["mv", "../a", "../b", "s"]),
        ("d", &["mv", "../b", "x"]),
        ("", &["mv", "a", "ROOT/zz"]),
        // Options.
        ("", &["mv", "-f", "a", "b"]),
        ("", &["mv", "-f", "-v", "a", "b"]),
        ("", &["mv", "-f", "a", "u"]),
        ("", &["mv", "--force", "--dry-run", "a", "b"]),
        ("", &["mv", "-n", "d", "c", "empty"]),
        ("", &["mv", "-nv", "d", "zz"]),
        ("", &["mv", "-k", "u", "nope", "c", "e"]),
        ("", &["mv", "-kv", "a", "u", "b", "e"]),
        ("", &["mv", "-kn", "u", "nope", "c", "e"]),
        ("", &["mv", "-kn", "a", "c", "c", "empty"]),
        ("", &["mv", "-k", "a", "nope/x"]),
        ("", &["mv", "-k", "-v", "d", "d"]),
        ("", &["mv", "-x", "a", "b"]),
        ("", &["mv", "--no-such", "a", "b"]),
        // Refusals.
        ("", &["mv", "a"]),
        ("", &["mv"]),
        ("", &["mv", "a", "b"]),
        ("", &["mv", "a", "u"]),
        ("", &["mv", "a", "d/a"]),
        ("", &["mv", "a", "b", "nodir"]),
        ("", &["mv", "a", "b", "nodir/"]),
        ("", &["mv", "a", "b", "c"]),
        ("", &["mv", "-k", "a", "b", "c"]),
        ("", &["mv", "u", "z"]),
        ("", &["mv", "u", "nope/"]),
        ("", &["mv", "un", "z"]),
        ("", &["mv", "un", "u"]),
        ("", &["mv", "empty", "z"]),
        ("", &["mv", "nope", "z"]),
        ("", &["mv", "-n", "nope", "z"]),
        ("", &["mv", "d", "d"]),
        ("", &["mv", "d", "d/s"]),
        ("", &["mv", "d", "d/new"]),
        ("", &["mv", "a", "a"]),
        ("", &["mv", "a", "a/x"]),
        ("", &["mv", "a", "nope/"]),
        ("", &["mv", "a", "b/"]),
        ("", &["mv", "a", "nope/x"]),
        ("", &["mv", "a", "c/x"]),
        ("", &["mv", "d", "e/f"]),
        ("", &["mv", "-f", "d", "e/f"]),
        ("", &["mv", "c", "c", "e"]),
        ("", &["mv", "d/a", "a", "e"]),
        ("", &["mv", "-f", "d/a", "a", "e"]),
        ("", &["mv", "d/a", "d", "e"]),
        ("", &["mv", "-n", "d", "d/a", "empty"]),
        ("", &["mv", "-k", "d/s/x", "d", "empty"]),
        ("", &["mv", ".", "e"]),
        ("", &["mv", "", "z"]),
        ("", &["mv", "a", "."]),
        ("", &["mv", "d/.", "z"]),
        ("d", &["mv", ".", "../q"]),
        ("", &["mv", "a", "../b"]),
        ("", &["mv", "../a", "b"]),
        ("", &["mv", ".git", "z"]),
    ];
    check_all(cases.into_iter().enumerate(), |(n, (sub, args))| {
        if file_with_slash(args) {
            return;
        }
        mv_pair(&ctx, &format!("mv{n}")).step(sub, args);
    });

    // In and out of a directory in the way.
    let r = mv_pair(&ctx, "in-the-way");
    r.each(|d| std::fs::create_dir_all(d.join("e/d")).unwrap());
    r.step("", &["mv", "d", "e"]);
    r.step("", &["mv", "-f", "d", "e"]);
    // Onto something tracked that is not there any more.
    let r = mv_pair(&ctx, "missing");
    r.each(|d| std::fs::remove_file(d.join("b")).unwrap());
    r.step("", &["mv", "b", "z"]);
    r.step("", &["mv", "-v", "a", "b"]);
    // A file only announced stays that.
    let r = mv_pair(&ctx, "intent");
    r.step("", &["add", "-N", "u"]);
    r.step("", &["mv", "u", "v"]);
}

#[test]
fn mv_never_writes_into_the_git_directory() {
    let ctx = ctx!("ps-mv-git");
    let r = mv_pair(&ctx, "p");
    for to in [".git", ".git/x", ".GIT/x", "d/.git", "git~1"] {
        let o = ctx.pure(&r.pure, &["mv", "a", to]);
        assert_eq!(o.code, 128, "{to}: {}", o.err());
        assert!(r.pure.join("a").exists(), "{to}");
    }
}

#[cfg(unix)]
#[test]
fn mv_and_symbolic_links() {
    let ctx = ctx!("ps-mv-link");
    let r = mv_pair(&ctx, "p");
    let outside = ctx.dir("outside");
    r.each(|d| {
        std::os::unix::fs::symlink("e", d.join("l")).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("out")).unwrap();
        ctx.git_ok(d, &["add", "l"]);
    });
    r.step("", &["mv", "a", "l"]);
    r.step("", &["mv", "a", "b", "l"]);
    r.step("", &["mv", "l", "e"]);
    r.step("", &["mv", "-f", "a", "e/l"]);
    r.step("", &["add", "out/x"]);
    // git goes through a link on the way to the destination; this does not.
    let o = ctx.pure(&r.pure, &["mv", "b", "out/b"]);
    assert_eq!(o.code, 128, "{}", o.err());
    assert!(r.pure.join("b").exists() && !outside.join("b").exists());
}

#[cfg(unix)]
#[test]
fn backslashes_and_colons_in_names() {
    let ctx = ctx!("ps-names");
    let odd = ["a\\b", "q:r", "C:", "\\", "d\\e/f:g", "..\\up", "x\\ .git"];
    let r = Pair::new(&ctx, "names", &["k"], &odd);
    r.step("", &["add", "a\\b", "q:r"]);
    r.step("", &["add", "."]);
    r.same("", &["ls-files", "-s"]);
    r.step("", &["mv", "a\\b", "c\\d"]);
    r.step("", &["commit", "-q", "-m", "odd names"]);
    r.step("", &["rm", "-q", "q:r"]);
    r.step("", &["reset", "-q", "--hard", "HEAD"]);

    // A clone writes them out as they are.
    let to = ctx.root().join("clone");
    ctx.pure_ok(
        ctx.root(),
        &["clone", "-q", r.git.to_str().unwrap(), to.to_str().unwrap()],
    );
    assert_eq!(ctx.git_ok(&to, &["status", "--porcelain"]), "");
    let content = std::fs::read(to.join("d\\e/f:g")).unwrap();
    assert_eq!(content, b"this is d\\e/f:g\n");
}

/// Which names git lets into its index, asked with its default settings on
/// Linux, against what a checkout here accepts.
#[cfg(target_os = "linux")]
#[test]
fn unsafe_names_are_those_of_git() {
    let ctx = ctx!("ps-unsafe");
    let dir = ctx.dir("repo");
    ctx.git_init(&dir, &[]);
    write(&dir, "f", "x\n");
    let id = ctx.git_ok(&dir, &["hash-object", "-w", "f"]);
    let id = id.trim();
    let mut names: Vec<String> = Vec::new();
    for git in [".git", ".GiT", "git~1", "GIT~1", ".gitx", "git~2", ".gi"] {
        for before in ["", "a\\", "\\", "\\\\", "a:", "a\\ ", "..\\"] {
            let after = [
                "",
                ".",
                " ",
                ". .",
                ":",
                ":x",
                "::$INDEX_ALLOCATION",
                " :x",
                ".:x",
                "\\",
                "\\x",
                " \\x",
                "x",
                ".x",
                " x",
                "\\.git",
            ];
            names.extend(after.iter().map(|after| format!("{before}{git}{after}")));
        }
    }
    names.extend(["a\\b", "a:b", "C:", "\\", ":", "...", "a\\..\\b"].map(String::from));
    // Each in a directory, so that `C:` and the like are nothing special.
    for name in &names {
        let line = format!("100644 {id}\tdir/{name}\0");
        let _ = std::fs::remove_file(dir.join(".git/index"));
        let args = ["update-index", "-z", "--index-info"];
        ctx.run_full(Tool::Git, &dir, &args, Some(line.as_bytes()), &[]);
        let taken = !ctx.git_ok(&dir, &["ls-files"]).is_empty();
        let safe = puregit::object::tree::is_safe_path_component(name.as_bytes());
        assert_eq!(safe, taken, "{name:?}: git takes it: {taken}");
    }
}

/// No setting of a repository makes a hostile tree acceptable.
#[test]
fn hostile_trees_are_refused_whatever_the_configuration() {
    let ctx = ctx!("ps-hostile");
    for (n, name) in [
        ".git",
        ".GIT",
        ".git.",
        ".git ",
        "git~1",
        ".git::$INDEX_ALLOCATION",
        "a\\.git\\hooks",
        ".g\u{200c}it",
    ]
    .iter()
    .enumerate()
    {
        let dir = ctx.dir(&format!("r{n}"));
        ctx.git_init(&dir, &[]);
        ctx.git_ok(&dir, &["config", "core.protectNTFS", "false"]);
        ctx.git_ok(&dir, &["config", "core.protectHFS", "false"]);
        write(&dir, "f", "x\n");
        let id = ctx.git_ok(&dir, &["hash-object", "-w", "f"]);
        let line = format!("100644 blob {}\t{name}\0", id.trim());
        let tree = ctx.run_full(
            Tool::Git,
            &dir,
            &["mktree", "-z"],
            Some(line.as_bytes()),
            &[],
        );
        let tree = tree.out();
        let commit = ctx.git_ok(&dir, &["commit-tree", "-m", "x", tree.trim()]);
        let o = ctx.pure(&dir, &["checkout", "-f", commit.trim()]);
        assert!(!o.ok(), "{name:?} was checked out");
        assert!(dir.join(".git/config").is_file(), "{name:?}");
    }
}

#[test]
fn revisions_with_relative_paths() {
    let ctx = ctx!("ps-rev");
    let r = Pair::new(&ctx, "rev", &["a", "d/a", "d/s/x"], &[]);
    for sub in ["", "d", "d/s"] {
        for spec in [
            "HEAD:./a",
            "HEAD:a",
            "HEAD:../a",
            "HEAD:./s/../a",
            "HEAD:./",
            "HEAD:../",
            "HEAD:../../a",
            "HEAD:../../../a",
            "HEAD:./nope",
            "HEAD:./s",
            "HEAD:./s/",
            ":./a",
            ":0:./a",
            ":../a",
            ":./nope",
            ":../../../a",
        ] {
            r.same(sub, &["show", spec]);
            r.same(sub, &["cat-file", "-p", spec]);
            r.same(sub, &["cat-file", "-t", spec]);
            r.same(sub, &["cat-file", "-e", spec]);
            r.same(sub, &["rev-parse", "--verify", spec]);
            r.same(sub, &["rev-parse", spec]);
        }
        let names = b"HEAD:./a\nHEAD:./nope\nHEAD:a\n:./a\nHEAD:../../../a\nHEAD\n";
        let (g, p) = ctx.both_stdin(
            &r.git.join(sub),
            &r.pure.join(sub),
            &["cat-file", "--batch-check"],
            names,
        );
        assert_eq!((g.code, g.out()), (p.code, p.out()), "in {sub:?}");
    }
    // Inside `.git` there is no current directory to speak of.
    for args in [
        &["rev-parse", "HEAD:./a"][..],
        &["cat-file", "-p", "HEAD:./a"],
    ] {
        r.same(".git", args);
    }
}
