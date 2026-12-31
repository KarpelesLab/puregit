//! Differential tests of `puregit` against the real `git` for who and when a
//! commit, tag or reflog entry is by, for file names that are not UTF-8, and
//! for submodules in `status`.
//!
//! The harness sets an identity, a date and a time zone for every command. The
//! first tests here are about not having those, so they run the tools in an
//! [`Env`] of their own, which keeps the user's real configuration out just the
//! same.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::path::Path;
use std::process::{Command, Stdio};
use support::{Ctx, Out, Tool, assert_same, write};

macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(c) => c,
            None => return,
        }
    };
}

/// An environment without any identity but the one `vars` give.
struct Env<'a> {
    ctx: &'a Ctx,
    vars: Vec<(&'a str, &'a str)>,
}

impl<'a> Env<'a> {
    fn new(ctx: &'a Ctx, vars: &[(&'a str, &'a str)]) -> Env<'a> {
        Env {
            ctx,
            vars: vars.to_vec(),
        }
    }

    fn run(&self, tool: Tool, dir: &Path, args: &[&str]) -> Out {
        let mut cmd = match tool {
            Tool::Git => Command::new("git"),
            Tool::Pure => Command::new(env!("CARGO_BIN_EXE_puregit")),
        };
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(|n| n.starts_with("GIT_")) {
                cmd.env_remove(name);
            }
        }
        let home = self.ctx.root().join("home");
        cmd.args(args)
            .current_dir(dir)
            .env_remove("EMAIL")
            .env_remove("TZDIR")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
            .env("GIT_CEILING_DIRECTORIES", self.ctx.root())
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .envs(self.vars.iter().copied())
            .stdin(Stdio::null());
        let o = cmd.output().unwrap();
        Out {
            code: o.status.code().unwrap_or(-1),
            stdout: o.stdout,
            stderr: o.stderr,
        }
    }

    /// Runs `args` with git in `g` and puregit in `p`; all they print and the
    /// commit they leave behind must be the same.
    fn same(&self, g: &Path, p: &Path, args: &[&str]) -> Out {
        let (a, b) = (self.run(Tool::Git, g, args), self.run(Tool::Pure, p, args));
        let what = format!("{args:?} with {:?}", self.vars);
        assert_same(args, &a, &b);
        assert_eq!(a.err(), b.err(), "{what}");
        let head = |d| self.ctx.git(d, &["cat-file", "commit", "HEAD"]).out();
        assert_eq!(head(g), head(p), "{what}");
        a
    }
}

const DATES: [(&str, &str); 2] = [
    ("GIT_AUTHOR_DATE", "1700000000 +0000"),
    ("GIT_COMMITTER_DATE", "1700000000 +0000"),
];

/// Two equal repositories with something staged and `config` added to their
/// configuration.
fn pair(ctx: &Ctx, name: &str, config: &[(&str, &str)]) -> [std::path::PathBuf; 2] {
    ["git", "pure"].map(|tool| {
        let d = ctx.dir(&format!("{name}-{tool}"));
        ctx.git_init(&d, &[]);
        write(&d, "a", "a\n");
        ctx.git_ok(&d, &["add", "a"]);
        for (key, value) in config {
            ctx.git_ok(&d, &["config", key, value]);
        }
        d
    })
}

#[test]
fn no_identity() {
    let ctx = ctx!("id-none");
    let [g, p] = pair(&ctx, "r", &[("user.useConfigOnly", "true")]);
    let none = Env::new(&ctx, &DATES);
    for args in [
        &["commit", "-m", "x"][..],
        &["commit", "-a", "-m", "x"],
        &["commit", "-q", "--allow-empty", "-m", "x"],
    ] {
        let o = none.same(&g, &p, args);
        assert_eq!(o.code, 128);
        assert!(o.err().contains("*** Please tell me who you are."));
        assert!(o.err().contains("Author identity unknown"));
    }
    // Nothing was written, not even by `commit -a`.
    write(&p, "a", "changed\n");
    assert_eq!(
        none.run(Tool::Pure, &p, &["commit", "-a", "-m", "x"]).code,
        128
    );
    assert_eq!(ctx.git_ok(&p, &["status", "-s"]), "AM a\n");
    let count = ctx.git_ok(&p, &["count-objects"]);
    assert!(count.starts_with("1 objects"), "{count}");
    write(&p, "a", "a\n");

    // An address alone is not enough, and neither is an author.
    let mut mail = DATES.to_vec();
    mail.push(("EMAIL", "e@example.com"));
    Env::new(&ctx, &mail).same(&g, &p, &["commit", "-m", "x"]);
    let mut author = DATES.to_vec();
    author.extend([("GIT_AUTHOR_NAME", "A"), ("GIT_AUTHOR_EMAIL", "a@a")]);
    let o = Env::new(&ctx, &author).same(&g, &p, &["commit", "-m", "x"]);
    assert!(o.err().contains("Committer identity unknown"));

    ctx.git_ok(&p, &["write-tree"]);
    let tree = ctx.git_ok(&g, &["write-tree"]);
    none.same(&g, &p, &["commit-tree", tree.trim(), "-m", "x"]);
    for d in [&g, &p] {
        ctx.git_ok(d, &["commit", "-q", "-m", "one"]);
    }
    none.same(&g, &p, &["commit", "-m", "nothing to commit"]);
    none.same(&g, &p, &["tag", "-a", "-m", "x", "v1"]);
    assert_eq!(ctx.git_ok(&p, &["tag"]), "");
    none.same(&g, &p, &["tag", "v2"]);
}

/// A merge needs an identity only if it makes a commit, and a reflog entry
/// none at all.
#[test]
fn merges_and_reflogs_without_identity() {
    let ctx = ctx!("id-merge");
    let [g, p] = pair(&ctx, "r", &[("user.useConfigOnly", "true")]);
    let mut vars = DATES.to_vec();
    vars.push(("EMAIL", "e@example.com"));
    let none = Env::new(&ctx, &vars);
    for d in [&g, &p] {
        ctx.git_ok(d, &["commit", "-q", "-m", "one"]);
    }
    let log = |d: &Path| std::fs::read(d.join(".git/logs/HEAD")).unwrap();
    // On Windows the name of the account's user is not known here.
    let same_log = || {
        if cfg!(unix) {
            assert_eq!(
                String::from_utf8_lossy(&log(&g)),
                String::from_utf8_lossy(&log(&p))
            );
        }
    };
    none.same(&g, &p, &["checkout", "-b", "side"]);
    same_log();
    for d in [&g, &p] {
        write(d, "s", "s\n");
        ctx.git_ok(d, &["add", "s"]);
        ctx.git_ok(d, &["commit", "-q", "-m", "two"]);
    }
    none.same(&g, &p, &["checkout", "main"]);
    let refused = none.same(&g, &p, &["merge", "--no-ff", "side"]);
    assert_eq!(refused.code, 128);
    assert!(ctx.git_ok(&p, &["status", "-s"]).is_empty());
    let o = none.run(Tool::Pure, &p, &["merge", "side"]);
    assert!(o.ok(), "{}", o.err());
    none.run(Tool::Git, &g, &["merge", "side"]);
    none.same(&g, &p, &["merge", "main"]);
    for d in [&g, &p] {
        ctx.git_ok(d, &["reset", "-q", "--hard", "HEAD~"]);
        write(d, "m", "m\n");
        ctx.git_ok(d, &["add", "m"]);
        ctx.git_ok(d, &["commit", "-q", "-m", "three"]);
    }
    none.same(&g, &p, &["merge", "side"]);
    assert!(!p.join(".git/MERGE_HEAD").exists());
}

#[test]
fn where_an_identity_comes_from() {
    let ctx = ctx!("id-from");
    let user = [("user.name", "U"), ("user.email", "u@u")];
    let author = [("author.name", "A"), ("author.email", "a@a")];
    let committer = [("committer.name", "C"), ("committer.email", "c@c")];
    let configs: Vec<Vec<(&str, &str)>> = vec![
        user.to_vec(),
        [user, author].concat(),
        [user, author, committer].concat(),
        [author, committer].concat(),
        author.to_vec(),
        vec![("author.email", "a@a"), ("user.name", "U")],
        vec![("author.name", "A"), ("user.email", "u@u")],
        vec![("author.name", ""), ("user.name", "U")],
        vec![("user.name", ""), ("user.email", "u@u")],
        vec![("user.name", "<>"), ("user.email", "u@u")],
        vec![("user.name", " \t"), ("user.email", "u@u")],
        vec![
            ("user.name", " , <A.> 'B' <c> D, "),
            ("user.email", "<u@u>;"),
        ],
        vec![("user.name", "U"), ("user.email", "")],
    ];
    let envs: [&[(&str, &str)]; 8] = [
        &[],
        &[("EMAIL", "e@e")],
        &[("GIT_AUTHOR_NAME", "EA"), ("GIT_COMMITTER_EMAIL", "ec@e")],
        &[("GIT_AUTHOR_NAME", "")],
        &[("GIT_AUTHOR_EMAIL", "")],
        &[("GIT_COMMITTER_NAME", "\"")],
        &[("GIT_AUTHOR_NAME", "x\ny <z>\u{e9}\r")],
        &[("GIT_AUTHOR_DATE", "foo")],
    ];
    for (i, config) in configs.iter().enumerate() {
        let [g, p] = pair(&ctx, &format!("r{i}"), config);
        for vars in envs {
            let vars = [&DATES[..], vars].concat();
            // Guessing depends on the machine: see below.
            let given = |what: &str| {
                config.iter().any(|(k, _)| k.ends_with(what))
                    || (what == "email" && vars.iter().any(|(k, _)| *k == "EMAIL"))
            };
            if !(given("name") && given("email")) {
                continue;
            }
            // Windows tells differently whether an identity was configured.
            let quiet = if cfg!(windows) { "-q" } else { "--allow-empty" };
            Env::new(&ctx, &vars).same(&g, &p, &["commit", "--allow-empty", quiet, "-m", "x"]);
        }
    }
}

/// The name of the user account serves where none is configured.
#[cfg(unix)]
#[test]
fn guessed_name() {
    let ctx = ctx!("id-guess");
    let [g, p] = pair(&ctx, "r", &[]);
    for vars in [
        &[("EMAIL", "e@example.com")][..],
        &[("EMAIL", "e@example.com"), ("GIT_COMMITTER_NAME", "C")],
        &[("GIT_AUTHOR_EMAIL", "a"), ("GIT_COMMITTER_EMAIL", "c")],
    ] {
        let vars = [&DATES[..], vars].concat();
        Env::new(&ctx, &vars).same(&g, &p, &["commit", "--allow-empty", "-m", "x"]);
    }
}

/// The `author` lines of commits made with `TZ=zone` and each of `dates`.
fn authors(ctx: &Ctx, dir: &Path, tool: Tool, zone: &str, dates: &[&str]) -> Vec<String> {
    let tree = ctx.git_ok(dir, &["write-tree"]);
    let commit = |date: &&str| {
        let vars = [("TZ", zone), ("GIT_AUTHOR_DATE", *date)];
        let args = ["commit-tree", tree.trim(), "-m", "x"];
        let o = ctx.run_full(tool, dir, &args, None, &vars);
        if !o.ok() {
            return format!("{date}: {}", o.err());
        }
        let commit = ctx.git_ok(dir, &["cat-file", "commit", o.out().trim()]);
        let author = commit.lines().find(|l| l.starts_with("author "));
        format!("{date}: {}", author.unwrap())
    };
    dates.iter().map(commit).collect()
}

#[test]
fn dates_with_an_offset() {
    let ctx = ctx!("id-dates");
    let [d, _] = pair(&ctx, "r", &[]);
    let dates = [
        "1700000000 +0900",
        "@1700000000 -0330",
        "@5 +0000",
        "5 +0000",
        "1700000000",
        "2005-04-07T22:13:13 +0200",
        "2023-12-01 12:00:00 -0330",
        "2023-12-01T12:00:00Z",
        "2023-12-01 12:00:00+02:00",
        "2023-12-01 12:00",
        "1969-01-01 12:00:00 +0000",
        "foo",
    ];
    let run = |tool| authors(&ctx, &d, tool, "UTC", &dates);
    assert_eq!(run(Tool::Git), run(Tool::Pure));
}

#[cfg(unix)]
#[test]
fn local_time_zone() {
    let ctx = ctx!("id-zones");
    let [d, _] = pair(&ctx, "r", &[]);
    let mut zones = vec![
        "",
        "UTC",
        "EST5EDT,M3.2.0,M11.1.0",
        "<+0330>-3:30",
        "XYZ3:30",
    ];
    if Path::new("/usr/share/zoneinfo/Europe/Dublin").exists() {
        zones.extend([
            "America/New_York",
            "Asia/Tokyo",
            "Asia/Kolkata",
            "Australia/Lord_Howe",
            "Europe/Dublin",
            "Africa/Casablanca",
            ":Europe/Paris",
            "/usr/share/zoneinfo/Asia/Kathmandu",
        ]);
    }
    // One in every other month for some years, and at the end of the century.
    let times: Vec<String> = (0..40)
        .map(|n| 1_500_000_000 + n * 5_300_000)
        .chain([100_000_000, 700_000_000, 4_080_000_000, 4_100_000_000i64])
        .map(|t| format!("@{t}"))
        .collect();
    let mut dates: Vec<&str> = times.iter().map(String::as_str).collect();
    dates.extend([
        "2023-01-15 12:00:00",
        "2023-07-15 12:00:00",
        "2030-07-15T23:59:59",
    ]);
    // Times that a change of the clocks skips or repeats: which moment they
    // stand for differs between C libraries.
    if cfg!(all(target_os = "linux", target_env = "gnu")) {
        dates.extend([
            "2023-03-12 02:30:00",
            "2023-11-05 01:30:00",
            "2023-03-26 01:30:00",
            "2023-10-29 01:30:00",
            "2023-04-02 01:45:00",
            "2023-10-01 02:15:00",
        ]);
    }
    for zone in zones {
        let run = |tool| authors(&ctx, &d, tool, zone, &dates);
        assert_eq!(run(Tool::Git), run(Tool::Pure), "TZ={zone}");
    }
}

/// The current time goes with the local offset, in commits and reflogs alike,
/// and `log` shows it in that zone.
#[test]
fn recorded_zone_is_shown() {
    let ctx = ctx!("id-now");
    let [_, p] = pair(&ctx, "r", &[("user.name", "U"), ("user.email", "u@u")]);
    let env = Env::new(&ctx, &[("TZ", "XYZ-5:45")]);
    let o = env.run(Tool::Pure, &p, &["commit", "-q", "-m", "x"]);
    assert!(o.ok(), "{}", o.err());
    let commit = ctx.git_ok(&p, &["cat-file", "commit", "HEAD"]);
    let zones: Vec<_> = commit.lines().filter(|l| l.ends_with(" +0545")).collect();
    assert_eq!(zones.len(), 2, "{commit}");
    let log = std::fs::read_to_string(p.join(".git/logs/HEAD")).unwrap();
    assert!(
        log.contains("U <u@u> ") && log.contains(" +0545\t"),
        "{log}"
    );
    for args in [&["log"][..], &["log", "--format=%ad|%cd|%ai|%at"]] {
        ctx.same(&p, &p, args);
    }
}

/// Runs `args`, which need not be UTF-8, with both tools in `sub` of their
/// repository; they must do and say the same.
#[cfg(target_os = "linux")]
fn same_bytes(ctx: &Ctx, dirs: &[std::path::PathBuf; 2], sub: &[u8], args: &[&[u8]]) {
    use std::os::unix::ffi::OsStrExt;
    let os = std::ffi::OsStr::from_bytes;
    let run = |bin: &str, d: &Path| {
        let o = Command::new(bin)
            .args(args.iter().map(|a| os(a)))
            .current_dir(d.join(os(sub)))
            .env("HOME", ctx.root().join("home"))
            .env("XDG_CONFIG_HOME", ctx.root().join("home/xdg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CEILING_DIRECTORIES", ctx.root())
            .envs(DATES)
            .envs([("LC_ALL", "C"), ("TZ", "UTC"), ("EMAIL", "e@e")])
            .envs([("GIT_AUTHOR_NAME", "N"), ("GIT_COMMITTER_NAME", "N")])
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).replace(d.to_str().unwrap(), "ROOT");
        (o.status.code(), o.stdout.clone(), text(&o.stderr))
    };
    let shown = String::from_utf8_lossy(&args.join(&b' ')).into_owned();
    assert_eq!(
        run("git", &dirs[0]),
        run(env!("CARGO_BIN_EXE_puregit"), &dirs[1]),
        "{shown}"
    );
    assert_eq!(ctx.state(&dirs[0]), ctx.state(&dirs[1]), "after {shown}");
}

/// Names that are not UTF-8. (macOS does not allow them.)
#[cfg(target_os = "linux")]
#[test]
fn names_that_are_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let ctx = ctx!("id-bytes");
    let os = std::ffi::OsStr::from_bytes;
    let dirs = pair(&ctx, "r", &[]);
    for d in &dirs {
        write(d, ".gitignore", "*.log\n");
        std::fs::create_dir(d.join(os(b"d\xe9"))).unwrap();
        for name in [&b"f\xe9.c"[..], b"g\xff", b"l\xe9.log", b"d\xe9/x\xfe"] {
            std::fs::write(d.join(os(name)), name).unwrap();
        }
    }
    let same = |sub: &[u8], args: &[&[u8]]| same_bytes(&ctx, &dirs, sub, args);
    same(b"", &[b"status", b"-s"]);
    same(b"", &[b"status", b"-s", b"f\xe9.c"]);
    same(b"", &[b"check-ignore", b"l\xe9.log", b"\xe9"]);
    same(b"", &[b"add", b"-v", b"f\xe9.c"]);
    same(b"", &[b"add", b"l\xe9.log"]);
    same(b"", &[b"add", b"nope\xe9"]);
    same(b"", &[b"add", b"../out\xe9"]);
    same(b"d\xe9", &[b"add", b"-nv", b"."]);
    same(b"d\xe9", &[b"add", b"-N", b"x\xfe"]);
    same(b"d\xe9", &[b"add", b"x\xfe", b":/g*"]);
    same(b"d\xe9", &[b"ls-files"]);
    same(b"", &[b"ls-files", b"-z", b"f\xe9*"]);
    same(b"", &[b"commit", b"-q", b"-m", b"one"]);
    for d in &dirs {
        std::fs::write(d.join(os(b"f\xe9.c")), "changed").unwrap();
        std::fs::remove_file(d.join(os(b"g\xff"))).unwrap();
    }
    same(b"", &[b"commit", b"-q", b"-a", b"-m", b"two"]);
    same(b"", &[b"mv", b"-v", b"f\xe9.c", b"d\xe9"]);
    same(b"d\xe9", &[b"mv", b"x\xfe", b"../x\xfd"]);
    same(b"", &[b"mv", b"zz\xe9", b"y"]);
    same(b"", &[b"rm", b"-f", b"x\xfd"]);
    same(b"", &[b"rm", b"--cached", b"d\xe9/f\xe9.c"]);
    same(b"", &[b"rm", b"zz\xe9"]);
    ctx.fsck_clean(&dirs[1]);
}

/// Runs `status` in all its formats with both tools on the same repository.
fn same_status(ctx: &Ctx, dir: &Path, what: &str) {
    for args in [
        &["status"][..],
        &["status", "-s"],
        &["status", "--porcelain"],
        &["status", "-uno"],
        &["status", "-s", "--ignore-submodules"],
        &["status", "-s", "--ignore-submodules=none"],
        &["status", "-s", "--ignore-submodules=untracked"],
        &["status", "--ignore-submodules=dirty"],
        &["status", "-s", "s b"],
    ] {
        for advice in ["1", "0"] {
            let run = |tool| ctx.run_full(tool, dir, args, None, &[("GIT_ADVICE", advice)]);
            let (g, p) = (run(Tool::Git), run(Tool::Pure));
            assert_eq!((g.code, g.out()), (p.code, p.out()), "{what}: {args:?}");
        }
    }
    let run = |tool| ctx.run(tool, dir, &["checkout"]);
    assert_eq!(run(Tool::Git).out(), run(Tool::Pure).out(), "{what}");
}

/// A repository with the submodules `s b` and `t`.
fn with_submodules(ctx: &Ctx, name: &str) -> std::path::PathBuf {
    let up = ctx.dir(&format!("{name}-up"));
    ctx.git_init(&up, &[]);
    write(&up, "f", "f\n");
    write(&up, ".gitignore", "*.o\n");
    ctx.git_ok(&up, &["add", "-A"]);
    ctx.git_ok(&up, &["commit", "-q", "-m", "up"]);
    let d = ctx.dir(name);
    ctx.git_init(&d, &[]);
    write(&d, "a", "a\n");
    for path in ["s b", "t"] {
        let url = format!("../{name}-up");
        let from = d.join(&url);
        let from = from.to_str().unwrap();
        let allow = "protocol.file.allow=always";
        ctx.git_ok(
            &d,
            &["-c", allow, "submodule", "--quiet", "add", from, path],
        );
    }
    ctx.git_ok(&d, &["add", "-A"]);
    ctx.git_ok(&d, &["commit", "-q", "-m", "one"]);
    d
}

#[test]
fn submodule_changes() {
    let ctx = ctx!("sub-changes");
    let d = with_submodules(&ctx, "r");
    let s = d.join("s b");
    // `git submodule add` leaves a `.git` file in there, not a directory.
    assert!(s.join(".git").is_file());
    let check = |what: &str| same_status(&ctx, &d, what);
    check("clean");
    write(&s, "x.o", "ignored\n");
    check("ignored content");
    write(&s, "u", "u\n");
    check("untracked content");
    ctx.git_ok(&s, &["config", "status.showUntrackedFiles", "no"]);
    check("untracked content hidden by the submodule's configuration");
    ctx.git_ok(&s, &["config", "--unset", "status.showUntrackedFiles"]);
    write(&s, "f", "changed\n");
    check("modified and untracked content");
    ctx.git_ok(&s, &["add", "f"]);
    std::fs::remove_file(s.join("u")).unwrap();
    check("staged content");
    ctx.git_ok(&s, &["commit", "-q", "-m", "two"]);
    check("new commits");
    write(&s, "u", "u\n");
    write(&s, "f", "changed again\n");
    check("everything");
    ctx.git_ok(&d, &["add", "s b"]);
    check("staged, and dirty");
    ctx.git_ok(&d, &["commit", "-q", "-m", "two"]);

    // A submodule in a submodule.
    let t = d.join("t");
    ctx.git_ok(&t, &["init", "-q", "in"]);
    ctx.git_ok(&t.join("in"), &["commit", "-q", "--allow-empty", "-m", "i"]);
    ctx.git_ok(&t, &["add", "in"]);
    ctx.git_ok(&t, &["commit", "-q", "-m", "in"]);
    ctx.git_ok(&d, &["add", "t"]);
    ctx.git_ok(&d, &["commit", "-q", "-m", "three"]);
    check("nested, clean");
    write(&t, "in/u", "u\n");
    check("nested, untracked content");
    ctx.git_ok(&t.join("in"), &["add", "u"]);
    check("nested, modified content");
    ctx.git_ok(&t.join("in"), &["commit", "-q", "-m", "u"]);
    check("nested, new commits");
    write(&t, "in/v", "v\n");
    check("nested, new commits and untracked content");

    // Gone, replaced, empty, and with a repository without commits.
    let set = |f: &dyn Fn()| {
        if s.is_dir() {
            std::fs::remove_dir_all(&s).unwrap();
        } else if s.exists() {
            std::fs::remove_file(&s).unwrap();
        }
        f();
    };
    set(&|| ());
    check("gone");
    set(&|| std::fs::write(&s, "file\n").unwrap());
    check("a file");
    set(&|| std::fs::create_dir(&s).unwrap());
    check("not checked out");
    write(&s, "stray", "x\n");
    check("not checked out, with files");
    set(&|| {
        ctx.git_ok(&d, &["init", "-q", "s b"]);
    });
    check("without commits");
    write(&s, "k", "k\n");
    check("without commits, untracked content");
    ctx.git_ok(&s, &["add", "k"]);
    check("without commits, staged content");
}

#[test]
fn submodule_settings() {
    let ctx = ctx!("sub-settings");
    let d = with_submodules(&ctx, "r");
    for sub in ["s b", "t"] {
        write(&d, &format!("{sub}/u"), "u\n");
        write(&d, &format!("{sub}/f"), "changed\n");
        ctx.git_ok(&d.join(sub), &["commit", "-qam", "two"]);
    }
    ctx.git_ok(&d, &["add", "t"]);
    write(&d, "s b/f", "again\n");
    write(&d, "t/f", "again\n");
    let modules = d.join(".gitmodules");
    let original = std::fs::read(&modules).unwrap();
    for value in ["none", "untracked", "dirty", "all"] {
        for (key, other) in [
            ("diff.ignoreSubmodules", None),
            ("submodule.s b.ignore", None),
            ("submodule.t.ignore", Some(("diff.ignoreSubmodules", "all"))),
            (
                "submodule.t.ignore",
                Some(("diff.ignoreSubmodules", "none")),
            ),
        ] {
            let all = [Some((key, value)), other];
            for (k, v) in all.into_iter().flatten() {
                ctx.git_ok(&d, &["config", k, v]);
            }
            same_status(&ctx, &d, &format!("{key}={value}, {other:?}"));
            for (k, _) in all.into_iter().flatten() {
                ctx.git_ok(&d, &["config", "--unset", k]);
            }
        }
        // The same in the shared file, where the configuration prevails.
        let set = |v: &str| {
            let key = "submodule.t.ignore";
            ctx.git_ok(&d, &["config", "-f", ".gitmodules", key, v]);
        };
        set(value);
        same_status(&ctx, &d, &format!(".gitmodules: {value}"));
        ctx.git_ok(&d, &["config", "submodule.t.ignore", "none"]);
        same_status(&ctx, &d, &format!(".gitmodules: {value}, but none"));
        ctx.git_ok(&d, &["config", "--unset", "submodule.t.ignore"]);
        set("nonsense");
        same_status(&ctx, &d, ".gitmodules: nonsense");
        std::fs::write(&modules, &original).unwrap();
    }
    ctx.same_err(&d, &d, &["status", "--ignore-submodules=foo"]);
    for key in ["diff.ignoreSubmodules", "submodule.t.ignore"] {
        ctx.git_ok(&d, &["config", key, "foo"]);
        ctx.same_err(&d, &d, &["status"]);
        ctx.git_ok(&d, &["config", "--unset", key]);
    }
}

/// Staging submodules records the commit they are at; uncommitted changes in
/// them do not matter, and never cost the index entry.
#[test]
fn staging_submodules() {
    let ctx = ctx!("sub-stage");
    let dirs = [with_submodules(&ctx, "g"), with_submodules(&ctx, "p")];
    let both = |args: &[&str]| {
        ctx.same(&dirs[0], &dirs[1], args);
        let staged = |d| ctx.git_ok(d, &["ls-files", "-s", "s b", "t"]);
        assert_eq!(staged(&dirs[0]), staged(&dirs[1]), "after {args:?}");
    };
    let each = |f: &dyn Fn(&Path)| dirs.iter().for_each(|d| f(d));
    each(&|d| write(d, "s b/f", "dirty\n"));
    both(&["add", "-v", "-A"]);
    both(&["add", "-v", "s b"]);
    both(&["add", "-v", "-u"]);
    each(&|d| {
        ctx.git_ok(&d.join("s b"), &["commit", "-qam", "two"]);
        write(d, "s b/f", "dirty again\n");
        write(d, "t/f", "dirty\n");
        write(d, "a", "changed\n");
        write(d, "z", "new\n");
    });
    both(&["add", "-n", "-A"]);
    both(&["add", "-v", "-u"]);
    each(&|d| {
        ctx.git_ok(&d.join("t"), &["commit", "-qam", "two"]);
    });
    both(&["commit", "-q", "-a", "-m", "all"]);
    each(&|d| std::fs::remove_dir_all(d.join("t")).unwrap());
    both(&["add", "-v", "-A"]);
}
