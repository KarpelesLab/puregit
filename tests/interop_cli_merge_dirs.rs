//! CLI parity: merges where one side renamed a directory
//! (`merge.directoryRenames`), and the settings of rename detection. Real `git`
//! and `puregit` merge the same branches in two copies of a repository; exit
//! code, output, work-tree files, index stages and the prepared message must
//! come out identical. A larger number of random merges is compared in one go
//! with `git merge-tree`, through the library.
//!
//! As in `interop_cli_merge`, results are held to whatever git is installed, but
//! the wording of messages only to the version it was taken from.
//!
//! Skips (with a notice) when `git` is not on `PATH`, unless
//! `PUREGIT_REQUIRE_GIT=1`.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use puregit::merge::{
    ConflictKind, DirectoryRenames, TreeMergeOptions, default_merge_renames, merge_trees_with,
};
use support::{Ctx, Tool, copy_dir, write};

macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(c) => c,
            None => return,
        }
    };
}

/// Whether the installed git is of the version whose messages puregit was
/// compared with.
fn verified_git(ctx: &Ctx) -> bool {
    ctx.git_ok(ctx.root(), &["--version"])
        .starts_with("git version 2.55.")
}

/// Compares what the tools printed: exactly for a verified git, otherwise only
/// whether there was anything.
fn same_text(ctx: &Ctx, what: &str, git: &str, pure: &str) {
    if git == pure {
        return;
    }
    if verified_git(ctx) || git.is_empty() != pure.is_empty() {
        panic!("{what} differs\n git: {git:?}\npure: {pure:?}");
    }
    eprintln!("note: {what} is worded differently\n git: {git:?}\npure: {pure:?}");
}

/// What a file described as `path` or `path=content` has in it. The content is a
/// name for ten lines (by default the file name), with more lines after `+`.
fn parse(file: &str) -> (&str, String) {
    let name = file.rsplit('/').next().unwrap();
    let (path, content) = file.split_once('=').unwrap_or((file, name));
    let mut parts = content.split('+');
    let name = parts.next().unwrap();
    let mut text: String = (0..10).map(|n| format!("{name} line {n}\n")).collect();
    for more in parts {
        text.push_str(&format!("{more}\n"));
    }
    (path, text)
}

/// Replaces everything in the work tree by `files` (see [`parse`]) and commits.
fn commit(ctx: &Ctx, d: &Path, files: &str, message: &str) {
    ctx.git_ok(d, &["rm", "-rfq", "--ignore-unmatch", "."]);
    // `git rm` takes empty directories along, up to the current one.
    std::fs::create_dir_all(d).unwrap();
    for (path, content) in files.split_whitespace().map(parse) {
        write(d, path, &content);
    }
    ctx.git_ok(d, &["add", "-A"]);
    ctx.git_ok(d, &["commit", "-q", "--allow-empty", "-m", message]);
}

/// A repository with `main` (checked out) and `side`, branching off a common
/// commit, with these files each.
fn repo(ctx: &Ctx, [base, ours, theirs]: [&str; 3]) -> PathBuf {
    let d = ctx.dir("base");
    ctx.git_init(&d, &[]);
    commit(ctx, &d, base, "base");
    ctx.git_ok(&d, &["branch", "side"]);
    commit(ctx, &d, ours, "ours");
    ctx.git_ok(&d, &["checkout", "-q", "side"]);
    commit(ctx, &d, theirs, "theirs");
    ctx.git_ok(&d, &["checkout", "-q", "main"]);
    d
}

/// Every file in the work tree with its content.
fn files(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_string_lossy();
            let rel = rel.replace('\\', "/");
            if rel == ".git" {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let content = std::fs::read(&path).unwrap();
                out.insert(rel, String::from_utf8_lossy(&content).into_owned());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Runs `commands` in two copies of `base` with the given settings, comparing
/// everything after each. Returns the exit code of the first and what git
/// printed for it.
fn compare(
    ctx: &Ctx,
    base: &Path,
    name: &str,
    settings: &[(&str, &str)],
    commands: &[&[&str]],
) -> (i32, String) {
    let [g, p] = ["git", "pure"].map(|tool| {
        let d = ctx.dir(&format!("case-{tool}"));
        copy_dir(base, &d);
        for (key, value) in settings {
            ctx.git_ok(&d, &["config", key, value]);
        }
        d
    });
    let name = format!("{name} {settings:?}");
    let mut first = None;
    for args in commands {
        let env = [("GIT_EDITOR", "true")];
        let a = ctx.run_full(Tool::Git, &g, args, None, &env);
        let b = ctx.run_full(Tool::Pure, &p, args, None, &env);
        assert_eq!(
            a.code,
            b.code,
            "{name}: exit code of {args:?}\n git: {}{}\npure: {}{}",
            a.out(),
            a.err(),
            b.out(),
            b.err()
        );
        let what = |stream| format!("{name}: {stream} of {args:?}");
        same_text(ctx, &what("stdout"), &a.out(), &b.out());
        same_text(ctx, &what("stderr"), &a.err(), &b.err());
        assert_eq!(files(&g), files(&p), "{name}: files after {args:?}");
        assert_eq!(ctx.state(&g), ctx.state(&p), "{name}: after {args:?}");
        let message = |d: &Path| {
            let merging = d.join(".git/MERGE_HEAD").exists();
            merging.then(|| std::fs::read_to_string(d.join(".git/MERGE_MSG")).unwrap())
        };
        assert_eq!(message(&g), message(&p), "{name}: MERGE_MSG");
        first.get_or_insert((a.code, a.out()));
    }
    first.unwrap()
}

const MERGE: &[&str] = &["merge", "side"];

/// `x` was renamed to `z`, in different circumstances: what it is about, and the
/// files of the common commit, ours and theirs.
const CASES: &[(&str, [&str; 3])] = &[
    ("added", ["x/a x/b", "z/a z/b", "x/a x/b x/new"]),
    (
        "added, and files renamed as well",
        ["x/a x/b", "z/1=a z/2=b", "x/a x/b x/new x/s/new"],
    ),
    (
        "renamed into",
        ["x/a x/b o", "z/a z/b o=o+1", "x/a x/b x/o"],
    ),
    (
        "renamed into, changed by both",
        ["x/a x/b o", "z/a z/b o=o+1", "x/a x/b x/o=o+2"],
    ),
    (
        "renamed into, deleted",
        ["x/a x/b o", "z/a z/b", "x/a x/b x/o"],
    ),
    (
        "renamed into, and elsewhere",
        ["x/a x/b o", "z/a z/b p=o", "x/a x/b x/o"],
    ),
    (
        "renamed into, to the same place",
        ["x/a x/b o", "z/a z/b z/o=o+1", "x/a x/b x/o=o+2"],
    ),
    ("renamed within", ["x/a x/b", "z/a z/b", "x/a2=a x/b x/new"]),
    (
        "moved back",
        ["x/a x/b y/a2=a", "x/a x/b", "z/a z/b y/a2=a"],
    ),
    (
        "moved back in the end",
        ["x/a y/k y/l", "y/a y/k y/l", "x/k x/l w/a"],
    ),
    (
        "moved back, deleted by the other side",
        ["z/s/d z/x", "z/d", "z/s/x"],
    ),
    (
        "split with a majority",
        ["x/a x/b x/c", "z/a z/b w/c", "x/a x/b x/c x/new"],
    ),
    ("split evenly", ["x/a x/b", "z/a w/b", "x/a x/b x/new"]),
    (
        "still there",
        ["x/a x/b x/c", "z/a z/b x/c", "x/a x/b x/c x/new"],
    ),
    ("replaced", ["x/a x/b", "z/a z/b x/q", "x/a x/b x/new"]),
    (
        "several files to one path",
        ["x/a x/b y/c", "z/a z/b z/c", "x/a x/b y/c x/new y/new=n"],
    ),
    (
        "a file in the way",
        ["x/a x/b", "z/a z/b", "x/a x/b x/new z/new=n"],
    ),
    (
        "a directory in the way",
        ["x/a x/b", "z/a z/b", "x/a x/b x/new z/new/n"],
    ),
    (
        "the other side has the file",
        ["x/a x/b", "z/a z/b z/new=n", "x/a x/b x/new"],
    ),
    (
        "the other side has a directory",
        ["x/a x/b", "z/a z/b z/new/n", "x/a x/b x/new"],
    ),
    (
        "no transitive renames",
        [
            "x/a x/b z/m z/n",
            "z/a z/b z/m z/n",
            "x/a x/b y/m y/n x/new",
        ],
    ),
    ("renamed by both", ["x/a x/b", "z/a z/b", "w/a w/b w/new"]),
    (
        "renamed by both, added to the old one",
        ["x/a x/b", "z/a z/b", "z/a z/b x/new"],
    ),
    (
        "nested, both renamed",
        [
            "x/a x/b x/s/c x/s/d",
            "z/a z/b w/c w/d",
            "x/a x/b x/s/c x/s/d x/new x/s/new x/s/t/new x/u/new",
        ],
    ),
    (
        "nested, moved along",
        ["x/s/a x/s/b", "z/s/a z/s/b", "x/s/a x/s/b x/new x/s/t/new"],
    ),
    (
        "nested, inner one still there",
        ["x/a x/b x/s/c", "z/a z/b x/s/c", "x/a x/b x/s/c x/new"],
    ),
    ("into the root", ["x/a x/b", "a b", "x/a x/b x/new x/s/new"]),
    (
        "out of the root",
        ["a b q/c", "z/a z/b z/q/c", "a b q/c new q/new"],
    ),
    (
        "into a subdirectory of its own",
        ["x/a x/b", "x/s/a x/s/b", "x/a x/b x/new"],
    ),
    (
        "out of a subdirectory",
        ["x/s/a x/s/b", "x/a x/b", "x/s/a x/s/b x/s/new"],
    ),
];

#[test]
fn directory_renames() {
    let ctx = ctx!("merge-dirs");
    for (name, [base, ours, theirs]) in CASES {
        // Either side can be the one that renames.
        for sides in [[*base, *ours, *theirs], [*base, *theirs, *ours]] {
            let b = repo(&ctx, sides);
            let abort: &[&[&str]] = &[MERGE, &["merge", "--abort"]];
            let (code, _) = compare(&ctx, &b, name, &[], &[MERGE, &["status"]]);
            if code != 0 {
                compare(&ctx, &b, name, &[], abort);
            }
            let apply = [("merge.directoryRenames", "true")];
            compare(&ctx, &b, name, &apply, &[MERGE]);
        }
        ctx.fsck_clean(&ctx.root().join("case-pure"));
    }
}

/// A question about a directory stops the merge even if no file has a conflict.
/// There is nothing to resolve then; committing concludes it.
#[test]
fn unclear_without_unmerged_files() {
    let ctx = ctx!("merge-dirs-unclear");
    for name in [
        "split evenly",
        "several files to one path",
        "a file in the way",
    ] {
        let (_, sides) = CASES.iter().find(|c| c.0 == name).unwrap();
        // The side that deletes nothing keeps the renames from conflicting.
        let b = repo(&ctx, *sides);
        for conclude in [&["commit"][..], &["merge", "--continue"]] {
            let (code, _) = compare(&ctx, &b, name, &[], &[MERGE, conclude]);
            assert_eq!(code, 1, "{name}");
        }
        let unmerged = ctx.git_ok(&ctx.root().join("case-pure"), &["ls-files", "-u"]);
        assert_eq!(unmerged, "", "{name}");
    }
}

/// `merge.directoryRenames`, `merge.renames`, `merge.renameLimit` and what they
/// default to.
#[test]
fn settings() {
    let ctx = ctx!("merge-dirs-settings");
    let b = repo(&ctx, ["x/a x/b", "z/a z/b", "x/a x/b x/new"]);
    for (value, code) in [
        ("conflict", 1),
        ("true", 0),
        ("yes", 0),
        ("1", 0),
        ("false", 0),
        ("no", 0),
        ("0", 0),
        ("whatever", 1),
    ] {
        let settings = [("merge.directoryRenames", value)];
        let done = compare(&ctx, &b, "setting", &settings, &[MERGE]);
        assert_eq!(done.0, code, "{value}");
    }
    // Without renames there are no renamed directories.
    let off = [("merge.renames", "false")];
    assert_eq!(compare(&ctx, &b, "setting", &off, &[MERGE]).0, 0);
    // The user's own configuration counts.
    ctx.git_ok(
        &b,
        &["config", "--global", "merge.directoryRenames", "true"],
    );
    assert_eq!(compare(&ctx, &b, "global setting", &[], &[MERGE]).0, 0);

    let b = repo(&ctx, ["p q r", "p1=p+1 q1=q+1 r1=r+1", "p=p+2 q=q+2 r=r+2"]);
    for settings in [
        &[][..],
        &[("merge.renames", "false")],
        &[("merge.renames", "true"), ("diff.renames", "false")],
        &[("diff.renames", "false")],
        &[("diff.renames", "copies")],
        &[("merge.renames", "copy")],
        &[("merge.renames", "2")],
        &[("merge.renameLimit", "2")],
        &[("merge.renameLimit", "3")],
        &[("merge.renameLimit", "0")],
        &[("merge.renameLimit", "-1")],
        &[("merge.renameLimit", "1k")],
        &[("diff.renameLimit", "2")],
        &[("merge.renameLimit", "3"), ("diff.renameLimit", "2")],
    ] {
        assert_eq!(compare(&ctx, &b, "rename setting", settings, &[MERGE]).0, 1);
    }
    // Refused by both, before anything is changed.
    for (key, value) in [("merge.renames", "maybe"), ("merge.renameLimit", "x")] {
        let d = ctx.dir("bad");
        copy_dir(&b, &d);
        ctx.git_ok(&d, &["config", key, value]);
        let before = (files(&d), ctx.git_ok(&d, &["ls-files", "-s"]));
        for tool in [Tool::Git, Tool::Pure] {
            let o = ctx.run(tool, &d, MERGE);
            assert_eq!(o.code, 128, "{key}: {tool:?} {}", o.err());
            assert!(o.err().contains(&key.to_lowercase()), "{}", o.err());
            let after = (files(&d), ctx.git_ok(&d, &["ls-files", "-s"]));
            assert_eq!(before, after);
        }
    }
}

/// With several merge bases, those are merged without regard to renamed
/// directories first.
#[test]
fn criss_cross() {
    let ctx = ctx!("merge-dirs-criss-cross");
    let b = repo(&ctx, ["x/a x/b o", "z/a z/b o", "x/a x/b x/new o"]);
    let merge = |branch: &str, other: &str, files: &str| {
        ctx.git_ok(&b, &["checkout", "-q", branch]);
        ctx.git(&b, &["merge", "-q", "--no-commit", other]);
        commit(&ctx, &b, files, "cross");
    };
    ctx.git_ok(&b, &["tag", "ours-first", "main"]);
    merge("main", "side", "z/a z/b z/new o");
    merge("side", "ours-first", "z/a z/b x/new z/more o");
    ctx.git_ok(&b, &["checkout", "-q", "main"]);
    let bases = ctx.git_ok(&b, &["merge-base", "--all", "main", "side"]);
    assert_eq!(bases.lines().count(), 2);
    for value in ["conflict", "true", "false"] {
        let settings = [("merge.directoryRenames", value)];
        compare(&ctx, &b, "criss-cross", &settings, &[MERGE]);
    }
}

/// A place where git loses a change: ours renamed `x/c`, theirs changed it and
/// also has a copy at the new path. git considers the copies identical and is
/// done. puregit has the user look at it.
#[test]
fn stricter_than_git_about_copies() {
    let ctx = ctx!("merge-dirs-strict");
    let b = repo(&ctx, ["x/c", "x/c=c+1 w/a=c", "w/a=c"]);
    let o = ctx.pure(&b, MERGE);
    assert_eq!(o.code, 1, "{}{}", o.out(), o.err());
    let merged = std::fs::read_to_string(b.join("w/a")).unwrap();
    assert!(merged.contains("\n1\n"), "{merged}");
}

// ---- random merges -----------------------------------------------------

/// A small deterministic generator (xorshift), so that failures reproduce.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick(&mut self, from: &[&'static str]) -> &'static str {
        from[self.below(from.len())]
    }
}

/// Path → lines.
type Files = BTreeMap<String, Vec<u32>>;

// No file name is a directory name: git trips over some merges where a directory
// moves to where a file is or was.
const DIRS: &[&str] = &["", "x/", "y/", "z/", "x/s/", "y/s/", "z/s/", "x/s/t/", "w/"];
const NAMES: &[&str] = &["a", "b", "c", "d", "e"];

/// Ten lines not used before.
fn fresh(next: &mut u32) -> Vec<u32> {
    *next += 1;
    (0..10).map(|n| *next * 100 + n).collect()
}

fn edited(rng: &mut Rng, next: &mut u32, mut lines: Vec<u32>) -> Vec<u32> {
    for _ in 0..1 + rng.below(4) {
        *next += 1;
        let at = rng.below(lines.len());
        match rng.chance(50) {
            true => lines[at] = *next * 100,
            false => lines.insert(at, *next * 100),
        }
    }
    lines
}

/// Renames, splits, edits, deletes from and adds to directories.
fn random_side(rng: &mut Rng, next: &mut u32, base: &Files) -> Files {
    let mut files = base.clone();
    for _ in 0..1 + rng.below(4) {
        let paths: Vec<String> = files.keys().cloned().collect();
        if paths.is_empty() {
            break;
        }
        let path = &paths[rng.below(paths.len())];
        let dir = &path[..path.rfind('/').map_or(0, |at| at + 1)];
        match rng.below(8) {
            0 => {
                files.remove(path);
            }
            1 => {
                let lines = edited(rng, next, files[path].clone());
                files.insert(path.clone(), lines);
            }
            2 | 3 => {
                let to = [rng.pick(DIRS), rng.pick(NAMES)].concat();
                if !files.contains_key(&to) {
                    let lines = files.remove(path).unwrap();
                    files.insert(to, lines);
                }
            }
            4 => {
                files
                    .entry([dir, rng.pick(NAMES)].concat())
                    .or_insert_with(|| fresh(next));
            }
            _ if dir.is_empty() => {}
            _ => {
                let to = rng.pick(DIRS);
                let split = rng.chance(25);
                for path in paths.iter().filter(|p| p.starts_with(dir)) {
                    let to = if split && rng.chance(40) {
                        rng.pick(DIRS)
                    } else {
                        to
                    };
                    let to = [to, &path[dir.len()..]].concat();
                    if files.contains_key(&to) {
                        continue;
                    }
                    let mut lines = files.remove(path).unwrap();
                    if rng.chance(20) {
                        lines = edited(rng, next, lines);
                    }
                    files.insert(to, lines);
                }
            }
        }
    }
    files
}

/// What a merge results in: whether it is clean, the tree, the index entries of
/// conflicts, and the messages.
type Outcome = (bool, String, Vec<String>, Vec<String>);

/// Reads what `git merge-tree --stdin -z` says about one merge.
fn read_outcome<'a>(fields: &mut impl Iterator<Item = &'a str>) -> Outcome {
    let mut next = || fields.next().expect("unexpected end of output");
    let (clean, tree) = (next() == "1", next().to_string());
    let mut entries = Vec::new();
    loop {
        match next() {
            "" => break,
            entry => entries.push(entry.to_string()),
        }
    }
    let mut messages = Vec::new();
    loop {
        let paths = match next() {
            "" => break,
            n => n.parse::<usize>().unwrap(),
        };
        // The paths, and what kind of message it is.
        let names: Vec<_> = (0..paths).map(|_| next()).collect();
        let kind = next();
        let line = next().trim_end();
        messages.push(format!("{kind}|{names:?}|{line}"));
    }
    (clean, tree, entries, messages)
}

/// Random merges with all sorts of directory renames. `PUREGIT_FUZZ_SEED` and
/// `PUREGIT_FUZZ_CASES` try others, and more.
#[test]
fn random_directory_renames_match() {
    let ctx = ctx!("merge-dirs-random");
    let var = |name, default| {
        let v = std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
        v.unwrap_or(default)
    };
    let count = var("PUREGIT_FUZZ_CASES", 400);
    let mut rng = Rng(var("PUREGIT_FUZZ_SEED", 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let d = ctx.dir("random");
    ctx.git_init(&d, &[]);

    let mut import = String::new();
    let mut described = Vec::new();
    for case in 0..count {
        let mut next = 0;
        let mut base = Files::new();
        for _ in 0..1 + rng.below(4) {
            let dir = rng.pick(DIRS);
            for _ in 0..1 + rng.below(4) {
                base.insert([dir, rng.pick(NAMES)].concat(), fresh(&mut next));
            }
        }
        // Enough other files make git merge in two rounds.
        if rng.chance(40) {
            let dir = rng.pick(DIRS);
            for n in 0..12 {
                base.insert(format!("{dir}k{n}"), fresh(&mut next));
            }
        }
        let ours = random_side(&mut rng, &mut next, &base);
        let theirs = random_side(&mut rng, &mut next, &base);
        for (name, files) in [("base", &base), ("ours", &ours), ("theirs", &theirs)] {
            import.push_str(&format!(
                "commit refs/heads/{name}{case}\ncommitter a <a> 1 +0000\ndata 0\n"
            ));
            for (path, lines) in files {
                let text: String = lines.iter().map(|l| format!("line {l}\n")).collect();
                let size = text.len();
                import.push_str(&format!("M 100644 inline {path}\ndata {size}\n{text}\n"));
            }
        }
        described.push(format!("base {base:?}\nours {ours:?}\ntheirs {theirs:?}"));
    }
    let args = ["fast-import", "--quiet", "--date-format=raw"];
    let o = ctx.run_full(Tool::Git, &d, &args, Some(import.as_bytes()), &[]);
    assert!(o.ok(), "{}", o.err());

    let repo = puregit::Repository::open(&d).unwrap();
    let renames = default_merge_renames();
    let exact_text = verified_git(&ctx);
    for (setting, directory_renames) in [
        ("conflict", DirectoryRenames::Conflict),
        ("true", DirectoryRenames::Apply),
        ("false", DirectoryRenames::Ignore),
    ] {
        ctx.git_ok(&d, &["config", "merge.directoryRenames", setting]);
        let merges: String = (0..count)
            .map(|n| format!("base{n} -- ours{n} theirs{n}\n"))
            .collect();
        let args = ["merge-tree", "--stdin", "-z", "--messages"];
        let o = ctx.run_full(Tool::Git, &d, &args, Some(merges.as_bytes()), &[]);
        if !o.ok() {
            eprintln!("skipping: git merge-tree failed: {}", o.err());
            return;
        }
        let out = o.out();
        let mut fields = out.split('\0');
        let mut stopped = 0;
        for (n, described) in described.iter().enumerate() {
            let git = read_outcome(&mut fields);
            let tree = |name: &str| {
                let id = repo
                    .refs()
                    .resolve(&format!("refs/heads/{name}{n}"))
                    .unwrap();
                match repo.read_object(&id).unwrap() {
                    puregit::Object::Commit(c) => c.tree,
                    _ => panic!("not a commit"),
                }
            };
            let (ours, theirs) = (format!("ours{n}"), format!("theirs{n}"));
            let options = TreeMergeOptions::new()
                .with_labels(b"base", ours.as_bytes(), theirs.as_bytes())
                .with_renames(Some(&renames))
                .with_directory_renames(directory_renames);
            let merged = merge_trees_with(
                repo.objects(),
                Some(&tree("base")),
                &tree("ours"),
                &tree("theirs"),
                &options,
            )
            .unwrap();
            let mut entries = Vec::new();
            for c in &merged.conflicts {
                let path = String::from_utf8_lossy(&c.path);
                for (stage, version) in (1..).zip(&c.stages) {
                    if let Some((_, id)) = version {
                        entries.push(format!("100644 {id} {stage}\t{path}"));
                    }
                }
                stopped += usize::from(matches!(
                    c.kind,
                    ConflictKind::FileLocation | ConflictKind::DirectoryRename
                ));
            }
            let messages = merged
                .messages
                .iter()
                .zip(&merged.message_paths)
                .zip(&merged.message_details)
                .map(|((m, path), detail)| {
                    let names: Vec<_> = std::iter::once(path)
                        .chain(&detail.related)
                        .map(|p| String::from_utf8_lossy(p))
                        .collect();
                    format!("{}|{names:?}|{}", detail.kind, String::from_utf8_lossy(m))
                });
            let mut pure: Outcome = (
                merged.conflicts.is_empty(),
                merged.tree.to_string(),
                entries,
                messages.collect(),
            );
            if !exact_text {
                pure.3.clone_from(&git.3);
            }
            assert_eq!(git, pure, "case {n}, {setting} (left: git)\n{described}");
        }
        // The cases are about something.
        let expected = if setting == "conflict" { count / 20 } else { 0 };
        assert!(stopped as u64 >= expected, "{setting}: {stopped}");
    }
}

#[test]
fn merge_tree_zero_reports_all_related_paths() {
    let ctx = ctx!("merge-dirs-zero");
    let extra = [
        ["a", "b=a", "c=a"],
        ["a", "b=a", ""],
        ["", "name", "name/sub"],
        ["a", "b=a+foo", "a=a+bar b"],
    ];
    for sides in CASES.iter().map(|(_, s)| *s).chain(extra) {
        let d = repo(&ctx, sides);
        if ctx
            .git(&d, &["merge-tree", "--write-tree", "main", "side"])
            .code
            == 129
        {
            return;
        }
        for setting in ["conflict", "true"] {
            ctx.git_ok(&d, &["config", "merge.directoryRenames", setting]);
            for (a, b) in [("main", "side"), ("side", "main")] {
                let args = ["merge-tree", "--messages", "-z", a, b];
                if verified_git(&ctx) {
                    ctx.same(&d, &d, &args);
                } else {
                    assert_eq!(ctx.git(&d, &args).code, ctx.pure(&d, &args).code);
                }
            }
        }
    }
}
