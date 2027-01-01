//! puregit in linked worktrees, submodules and other places where `.git` is not
//! simply a directory next to the files, compared with real git.
//!
//! What must never happen is that a command acts on another checkout than the
//! one it was started in, so most tests also look at the main one. The two tools
//! get a directory each, laid out in the same way; as linked worktrees refer to
//! each other by absolute paths, they cannot be copied.

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use support::*;

macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(ctx) => ctx,
            None => return,
        }
    };
}

/// A directory for each tool, with the same content.
struct Pair<'c> {
    ctx: &'c Ctx,
    git: PathBuf,
    pure: PathBuf,
}

impl<'c> Pair<'c> {
    /// Two directories holding a repository `main`, with branches `main` (two
    /// commits), `topic` and `other` (one behind).
    fn new(ctx: &'c Ctx) -> Pair<'c> {
        let pair = Pair::empty(ctx);
        for root in pair.roots() {
            let main = root.join("main");
            std::fs::create_dir_all(&main).unwrap();
            ctx.git_init(&main, &[]);
            write(&main, "a", "one\n");
            write(&main, "d/b", "b\n");
            write(&main, ".gitignore", "*.log\n");
            ctx.git_ok(&main, &["add", "."]);
            ctx.git_ok(&main, &["commit", "-q", "-m", "one"]);
            ctx.git_ok(&main, &["branch", "other"]);
            write(&main, "a", "two\n");
            ctx.git_ok(&main, &["commit", "-q", "-am", "two"]);
            ctx.git_ok(&main, &["branch", "topic"]);
        }
        pair
    }

    fn empty(ctx: &'c Ctx) -> Pair<'c> {
        Pair {
            ctx,
            git: ctx.dir("g"),
            pure: ctx.dir("p"),
        }
    }

    fn roots(&self) -> [&Path; 2] {
        [&self.git, &self.pure]
    }

    /// Runs real git in `sub` of both.
    fn setup(&self, sub: &str, args: &[&str]) -> &Self {
        for root in self.roots() {
            self.ctx.git_ok(&root.join(sub), args);
        }
        self
    }

    /// Writes a file in both.
    fn write(&self, name: &str, content: &str) -> &Self {
        for root in self.roots() {
            write(root, name, &content.replace("ROOT", &slashed(root)));
        }
        self
    }

    /// Runs git and puregit, each in its own `sub`, with `ROOT` in `args` and the
    /// environment standing for its directory. Returns the exit code, stdout and
    /// stderr of both, with the directory replaced by `ROOT` again.
    fn run(&self, sub: &str, args: &[&str], env: &[(&str, &str)]) -> [(i32, String, String); 2] {
        [(Tool::Git, &self.git), (Tool::Pure, &self.pure)].map(|(tool, root)| {
            let fill = |s: &str| s.replace("ROOT", &slashed(root));
            let args: Vec<String> = args.iter().map(|a| fill(a)).collect();
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let env: Vec<(&str, String)> = env.iter().map(|(k, v)| (*k, fill(v))).collect();
            let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let o = self.ctx.run_full(tool, &root.join(sub), &args, None, &env);
            (o.code, anonymous(root, &o.out()), anonymous(root, &o.err()))
        })
    }

    /// The exit code and stdout must be the same.
    fn same(&self, sub: &str, args: &[&str]) -> &Self {
        self.same_env(sub, args, &[])
    }

    fn same_env(&self, sub: &str, args: &[&str], env: &[(&str, &str)]) -> &Self {
        let [git, pure] = self.run(sub, args, env);
        assert_eq!(
            (git.0, &git.1),
            (pure.0, &pure.1),
            "in {sub:?}: {args:?} {env:?}\n--- git: {}\n--- puregit: {}",
            git.2,
            pure.2
        );
        self
    }

    /// Both must fail in the same way, puregit with `message` somewhere in what
    /// it says. (The exact words of git depend on its version.)
    fn refused(&self, sub: &str, args: &[&str], message: &str) -> &Self {
        self.refused_env(sub, args, &[], message)
    }

    fn refused_env(&self, sub: &str, args: &[&str], env: &[(&str, &str)], message: &str) -> &Self {
        self.same_env(sub, args, env);
        let [_, (code, _, err)] = self.run(sub, args, env);
        assert_ne!(code, 0, "in {sub:?}: {args:?}");
        assert!(err.contains(message), "in {sub:?}: {args:?}: {err}");
        self
    }

    /// The checkouts `subs` must be in the same state, as real git sees it.
    fn agree(&self, subs: &[&str]) -> &Self {
        for sub in subs {
            assert_eq!(
                self.state(&self.git, sub),
                self.state(&self.pure, sub),
                "state of {sub:?}"
            );
        }
        self
    }

    /// Runs a command that changes something with each tool; the checkouts
    /// `subs` must be in the same state afterwards.
    fn step(&self, sub: &str, args: &[&str], subs: &[&str]) -> &Self {
        self.same(sub, args).agree(subs)
    }

    fn state(&self, root: &Path, sub: &str) -> String {
        let dir = root.join(sub);
        let mut s = self.ctx.state(&dir);
        for args in [
            &["reflog", "--format=%h %gs"][..],
            &["worktree", "list", "--porcelain"],
        ] {
            s.push_str(&self.ctx.git_ok(&dir, args));
        }
        anonymous(root, &s)
    }
}

fn slashed(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// `text` with `ROOT` for the directory `root`, in whichever way that is spelled:
/// on Windows a temporary directory may have a short name and a long one.
fn anonymous(root: &Path, text: &str) -> String {
    let real = slashed(&std::fs::canonicalize(root).unwrap());
    let real = real.strip_prefix("//?/").unwrap_or(&real);
    let mut text = text.replace('\\', "/");
    for name in [real, &slashed(root)] {
        text = text.replace(name, "ROOT");
    }
    text
}

/// What a session of everyday work in the checkout `sub` does. Every other
/// checkout in `all` must come out of it as with git: unaffected, that is, but
/// for the branches they share.
fn everyday(pair: &Pair, sub: &str, all: &[&str]) {
    let step = |args: &[&str]| {
        pair.step(sub, args, all);
    };
    let file = |name: &str| format!("{sub}/{name}");
    pair.same(sub, &["status", "--porcelain"]);
    pair.write(&file("new"), "new\n");
    pair.write(&file("a"), "changed\n");
    pair.write(&file("x.log"), "");
    pair.same(sub, &["status", "--porcelain"]);
    pair.same(sub, &["diff"]);
    step(&["add", "new"]);
    step(&["commit", "-a", "-m", "work"]);
    pair.same(sub, &["log", "--oneline"]);
    step(&["checkout", "-b", "fresh"]);
    pair.write(&file("d/b"), "in fresh\n");
    // Paths are relative to where in the work tree this is.
    pair.same(&file("d"), &["add", "b"]).agree(all);
    pair.same(&file("d"), &["ls-files"]);
    step(&["commit", "-m", "on fresh"]);
    step(&["tag", "mark"]);
    step(&["checkout", "--detach", "HEAD~1"]);
    pair.same(sub, &["branch"]);
    step(&["merge", "--no-ff", "-m", "merged", "fresh"]);
    step(&["switch", "fresh"]);
    step(&["reset", "--hard", "HEAD~1"]);
    pair.write(&file("a"), "staged\n");
    step(&["add", "a"]);
    step(&["reset"]);
    step(&["checkout", "-f"]);
    step(&["mv", "a", "moved"]);
    step(&["rm", "--cached", "new"]);
    pair.same(sub, &["reset", "--hard"]);
    step(&["branch", "-D", "other"]);
    pair.same(sub, &["rev-parse", "HEAD", "fresh@{1}", "HEAD@{2}"]);
    pair.same(sub, &["config", "user.shared", "value"]);
    for sub in all {
        pair.ctx.fsck_clean(&pair.pure.join(sub));
    }
}

#[test]
fn everyday_work_in_a_linked_worktree() {
    let ctx = ctx!("wt-daily");
    // One next to the main checkout, and one inside of it, which is where the
    // `.git` of the main one is found if that of the worktree is overlooked.
    for path in ["wt", "main/inner/wt"] {
        let pair = Pair::new(&ctx);
        let branch = [
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &format!("ROOT/{path}"),
        ];
        for (tool, root) in [(Tool::Git, &pair.git), (Tool::Git, &pair.pure)] {
            let to = branch[5].replace("ROOT", &slashed(root));
            let mut args = branch;
            args[5] = &to;
            assert!(ctx.run(tool, &root.join("main"), &args).ok());
        }
        let main = |root: &Path| {
            let dir = root.join("main");
            let index = std::fs::read(dir.join(".git/index")).unwrap();
            let log = std::fs::read(dir.join(".git/logs/HEAD")).unwrap();
            let head = std::fs::read(dir.join(".git/HEAD")).unwrap();
            (head, index, log, std::fs::read(dir.join("a")).unwrap())
        };
        let before = main(&pair.pure);
        everyday(&pair, path, &[path, "main"]);
        assert!(before == main(&pair.pure), "the main checkout was touched");
        // Configuration is shared.
        assert_eq!(
            ctx.git_ok(&pair.pure.join("main"), &["config", "user.shared"]),
            "value\n"
        );
    }
}

#[test]
fn a_merge_belongs_to_its_worktree() {
    let ctx = ctx!("wt-merge");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt", "topic"]);
    let both = &["wt", "main"][..];
    pair.write("main/a", "theirs\n");
    pair.step("main", &["commit", "-a", "-m", "theirs"], both);
    pair.write("wt/a", "ours\n");
    pair.step("wt", &["commit", "-a", "-m", "ours"], both);
    pair.step("wt", &["merge", "main"], both);
    // Conflicts here, and nothing going on there.
    pair.same("wt", &["status", "--porcelain"]);
    pair.same("main", &["status"]);
    assert!(!pair.pure.join("main/.git/MERGE_HEAD").exists());
    assert!(pair.pure.join("main/.git/worktrees/wt/MERGE_HEAD").exists());
    pair.step("wt", &["merge", "--abort"], both);
    pair.step("wt", &["merge", "main"], both);
    pair.write("wt/a", "both\n");
    pair.step("wt", &["add", "a"], both);
    pair.step("wt", &["commit", "-m", "resolved"], both);
}

#[test]
fn submodules_and_separate_git_directories() {
    let ctx = ctx!("wt-sub");
    let pair = Pair::new(&ctx);
    for root in pair.roots() {
        let sup = root.join("sup");
        std::fs::create_dir(&sup).unwrap();
        ctx.git_init(&sup, &[]);
        let allow = "protocol.file.allow=always";
        ctx.git_ok(
            &sup,
            &["-c", allow, "submodule", "--quiet", "add", "../main", "sm"],
        );
        ctx.git_ok(&sup, &["commit", "-q", "-m", "sup"]);
        ctx.pin_config(&sup.join("sm"));
        ctx.git_ok(&sup.join("sm"), &["branch", "other", "HEAD~1"]);
        let to = format!("--separate-git-dir={}", slashed(&root.join("elsewhere")));
        ctx.git_ok(&root.join("main"), &["init", "-q", &to]);
    }
    assert!(pair.pure.join("sup/sm/.git").is_file());
    everyday(&pair, "sup/sm", &["sup/sm", "sup"]);
    pair.setup("main", &["branch", "-q", "again"]);
    everyday(&pair, "main", &["main"]);
}

/// The submodules of a linked worktree have their repositories in its own git
/// directory, and one can have linked worktrees itself.
#[test]
fn submodules_of_a_linked_worktree() {
    let ctx = ctx!("wt-sub-linked");
    let pair = Pair::new(&ctx);
    let allow = "protocol.file.allow=always";
    for root in pair.roots() {
        let sup = root.join("sup");
        std::fs::create_dir(&sup).unwrap();
        ctx.git_init(&sup, &[]);
        ctx.git_ok(
            &sup,
            &["-c", allow, "submodule", "--quiet", "add", "../main", "sm"],
        );
        ctx.git_ok(&sup, &["commit", "-q", "-m", "sup"]);
        ctx.git_ok(&sup, &["worktree", "add", "-q", "../wt"]);
        ctx.git_ok(
            &root.join("wt"),
            &["-c", allow, "submodule", "--quiet", "update", "--init"],
        );
        // In the place of a submodule, a linked worktree of its repository.
        ctx.git_ok(&sup.join("sm"), &["worktree", "add", "-q", "../other"]);
    }
    let status = |sub: &str| {
        pair.same(sub, &["status", "--porcelain"]);
        pair.same(sub, &["status"]);
    };
    status("wt");
    status("sup");
    pair.write("wt/sm/a", "changed\n").write("wt/sm/new", "");
    status("wt");
    status("sup");
    pair.step(
        "wt/sm",
        &["commit", "-a", "-m", "in the submodule"],
        &["wt", "sup/sm"],
    );
    status("wt");
    pair.step("wt", &["add", "sm"], &["wt", "sup"]);
    pair.step("sup", &["add", "other"], &["wt", "sup"]);
    pair.write("sup/other/a", "changed\n");
    status("sup");
    pair.refused("sup", &["worktree", "remove", "../wt"], "");
    pair.step("sup", &["worktree", "remove", "-f", "../wt"], &["sup"]);
}

const PLACES: &[&str] = &[
    "--git-dir",
    "--git-common-dir",
    "--absolute-git-dir",
    "--show-toplevel",
    "--is-inside-git-dir",
    "--is-inside-work-tree",
    "--is-bare-repository",
    "--show-cdup",
    "--show-prefix",
];

#[test]
fn rev_parse_says_where_everything_is() {
    let ctx = ctx!("wt-where");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt"]);
    pair.setup("", &["clone", "-q", "--bare", "main", "bare"]);
    for dir in [
        "main",
        "main/d",
        "main/.git",
        "main/.git/refs",
        "main/.git/worktrees/wt",
        "wt",
        "wt/d",
        "bare",
        "bare/refs",
    ] {
        for what in PLACES {
            pair.same(dir, &["rev-parse", what]);
        }
        for format in ["absolute", "relative"] {
            let format = format!("--path-format={format}");
            for what in ["--git-dir", "--git-common-dir"] {
                pair.same(dir, &["rev-parse", &format, what]);
            }
        }
        for file in [
            "HEAD",
            "index",
            "config",
            "config.worktree",
            "info/exclude",
            "info/sparse-checkout",
            "logs/HEAD",
            "logs/refs/heads/main",
            "objects",
            "objects/pack",
            "refs/heads/main",
            "refs/worktree/x",
            "refs/bisect/bad",
            "packed-refs",
            "shallow",
            "hooks",
            "MERGE_HEAD",
        ] {
            pair.same(dir, &["rev-parse", "--git-path", file]);
        }
    }
    pair.refused("main", &["rev-parse", "--git-path"], "requires an argument");
}

#[test]
fn the_environment_names_the_repository() {
    let ctx = ctx!("wt-env");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt"]);
    pair.write("main/a", "edited\n");
    pair.write("out/a", "other\n").write("objs/keep", "");
    let envs: &[&[(&str, &str)]] = &[
        &[("GIT_DIR", "../main/.git")],
        &[
            ("GIT_DIR", "ROOT/main/.git"),
            ("GIT_WORK_TREE", "ROOT/main"),
        ],
        &[("GIT_DIR", "../main/.git"), ("GIT_WORK_TREE", "../main")],
        &[("GIT_DIR", "../wt/.git")],
        &[("GIT_DIR", "../main/.git/worktrees/wt")],
        &[
            ("GIT_DIR", "../main/.git/worktrees/wt"),
            ("GIT_COMMON_DIR", "../main/.git"),
        ],
        &[("GIT_WORK_TREE", "ROOT/out")],
        &[("GIT_DIR", "../nonesuch")],
        &[("GIT_DIR", "../main")],
        &[("GIT_DISCOVERY_ACROSS_FILESYSTEM", "1")],
    ];
    for env in envs {
        for dir in ["out", "main"] {
            for what in PLACES {
                // How a directory given in a variable is spelled is up to git.
                let format = "--path-format=absolute";
                pair.same_env(dir, &["rev-parse", format, what], env);
            }
            pair.same_env(dir, &["status", "--porcelain"], env);
            pair.same_env(dir, &["log", "--oneline"], env);
            pair.same_env(dir, &["branch"], env);
        }
    }
    // Windows does not tell an empty variable from none.
    if cfg!(unix) {
        for name in ["GIT_DIR", "GIT_WORK_TREE"] {
            pair.refused_env("main", &["status"], &[(name, "")], "");
        }
    }
    // From outside of the work tree, paths start at its root.
    let there = &[("GIT_DIR", "../main/.git"), ("GIT_WORK_TREE", "../main")][..];
    for args in [
        &["add", "a"][..],
        &["commit", "-m", "from afar"],
        &["ls-files"],
        &["log", "--oneline", "--", "a"],
        &["reset", "--hard", "HEAD~1"],
    ] {
        pair.same_env("out", args, there);
    }
    pair.agree(&["main", "wt"]);

    // Another index, and other places for new objects.
    let index = &[("GIT_INDEX_FILE", "ROOT/index")][..];
    pair.write("main/n", "n\n");
    pair.same_env("main", &["read-tree", "HEAD"], index);
    pair.same_env("main", &["add", "n"], index);
    pair.same_env("main", &["ls-files"], index);
    pair.same_env("main/d", &["ls-files"], &[("GIT_INDEX_FILE", "../index")]);
    pair.same("main", &["ls-files"]).agree(&["main"]);
    let objects = &[("GIT_OBJECT_DIRECTORY", "ROOT/objs")][..];
    pair.write("main/unique", "unique\n");
    pair.same_env("main", &["hash-object", "-w", "unique"], objects);
    pair.same_env("main", &["rev-parse", "--git-path", "objects/x"], objects);
    let id = ctx.pure_ok(&pair.pure.join("main"), &["hash-object", "unique"]);
    assert!(pair.pure.join("objs").join(&id[..2]).is_dir());
    pair.refused("main", &["cat-file", "-p", id.trim()], "");
}

#[test]
fn the_search_ends_where_it_should() {
    let ctx = ctx!("wt-search");
    let pair = Pair::new(&ctx);
    pair.write("main/x/y/f", "");
    let find = ["rev-parse", "--show-toplevel"];
    for ceiling in [
        "ROOT",
        "ROOT/main",
        "ROOT/main/x",
        "ROOT/main/x/y",
        "ROOT/main/x/y/z",
        "main",
    ] {
        pair.same_env("main/x/y", &find, &[("GIT_CEILING_DIRECTORIES", ceiling)]);
    }
    pair.same_env("main", &find, &[("GIT_CEILING_DIRECTORIES", "ROOT/main")]);
    pair.refused("", &["status"], "not a git repository");

    // A file that leads nowhere is not passed over for the repository above.
    for bad in [
        "gitdir: nowhere\n",
        "junk\n",
        "",
        "gitdir: \n",
        "gitdir: ../d\n",
    ] {
        pair.write("main/x/.git", bad);
        for args in [&["status"][..], &["checkout", "-b", "oops"], &["branch"]] {
            pair.refused("main/x/y", args, "git");
        }
        pair.refused("main/x/y", &["add", "f"], "git");
    }
    pair.agree(&["main"]);
    // One that works, with a relative path, for another work tree.
    pair.write("main/x/.git", "gitdir: ../.git\n");
    pair.same("main/x/y", &find);
    pair.same("main/x/y", &["status", "--porcelain"]);
    // A directory without a repository in it is.
    for root in pair.roots() {
        std::fs::remove_file(root.join("main/x/.git")).unwrap();
        std::fs::create_dir(root.join("main/x/.git")).unwrap();
    }
    pair.same("main/x/y", &find);
    // Likewise a worktree whose repository has forgotten it.
    pair.setup("main", &["worktree", "add", "-q", "wt"]);
    for root in pair.roots() {
        std::fs::remove_dir_all(root.join("main/.git/worktrees")).unwrap();
    }
    pair.refused("main/wt", &["status"], "not a git repository");
    pair.refused(
        "main/wt",
        &["checkout", "-b", "oops"],
        "not a git repository",
    );
}

#[test]
fn the_git_directory_has_no_work_tree() {
    let ctx = ctx!("wt-inside");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt"]);
    pair.setup("", &["clone", "-q", "--bare", "main", "bare"]);
    for dir in ["main/.git", "main/.git/worktrees/wt", "bare"] {
        for args in [
            &["status"][..],
            &["add", "HEAD"],
            &["checkout", "topic"],
            &["reset", "--hard"],
            &["merge", "main"],
            &["commit", "-m", "x"],
        ] {
            pair.refused(dir, args, "work tree");
        }
        pair.same(dir, &["log", "--oneline"]);
        pair.same(dir, &["branch"]);
        pair.same(dir, &["worktree", "list"]);
    }
    pair.agree(&["main", "wt"]);
}

#[test]
fn the_configured_work_tree() {
    let ctx = ctx!("wt-config");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt"]);
    pair.write("out/a", "other\n");
    let look = |dirs: &[&str]| {
        for dir in dirs {
            for what in PLACES {
                pair.same(dir, &["rev-parse", what]);
            }
            pair.same(dir, &["status", "--porcelain"]);
        }
    };
    pair.setup("main", &["config", "core.worktree", "../../out"]);
    // Of the main worktree, that is.
    look(&["main", "main/.git", "wt"]);
    pair.setup("main", &["config", "--unset", "core.worktree"]);
    pair.setup("main", &["config", "core.bare", "true"]);
    look(&["main", "wt"]);
    pair.same("wt", &["worktree", "list"]);
    pair.setup("main", &["config", "core.bare", "false"]);

    // Each worktree with some configuration of its own.
    pair.setup("main", &["config", "extensions.worktreeConfig", "true"]);
    pair.setup("wt", &["config", "--worktree", "user.x", "linked"]);
    pair.setup("main", &["config", "--worktree", "user.x", "main"]);
    pair.setup("main", &["config", "user.x", "shared"]);
    for root in pair.roots() {
        let dir = root.join("wt");
        let out = slashed(&root.join("out"));
        ctx.git_ok(&dir, &["config", "--worktree", "core.worktree", &out]);
    }
    for dir in ["main", "wt"] {
        pair.same(dir, &["config", "user.x"]);
        pair.same(dir, &["config", "--local", "user.x"]);
    }
    look(&["wt"]);
    // A new worktree starts with that of the one it is made from, other than
    // the place.
    pair.same("wt", &["worktree", "add", "../third"]);
    pair.same("third", &["config", "user.x"]);
    pair.same("third", &["rev-parse", "--show-toplevel"]);
    pair.agree(&["main", "third"]);
}

#[test]
fn worktree_add() {
    let ctx = ctx!("wt-add");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["tag", "v1", "HEAD~1"]);
    let mut made = vec!["main"];
    for (path, args) in [
        ("wt", &["../wt"][..]),
        ("w-topic", &["../w-topic", "topic"]),
        ("w-tag", &["../w-tag", "v1"]),
        ("w-side", &["-b", "side", "../w-side", "HEAD~1"]),
        ("w-detached", &["--detach", "../w-detached"]),
        ("w-branch", &["--detach", "../w-branch", "topic"]),
        ("main/in/side", &["-b", "in", "in/side"]),
        ("deep/er/wt", &["-q", "-b", "deep", "ROOT/deep/er/wt"]),
        ("sp ace", &["../sp ace", "-b", "space"]),
        ("w-locked", &["--lock", "--reason", "why", "../w-locked"]),
        ("w-forced", &["-f", "../w-forced", "topic"]),
        ("w-reset", &["-B", "other", "../w-reset", "HEAD"]),
        ("w-empty", &["--no-checkout", "../w-empty"]),
    ] {
        made.push(path);
        pair.step("main", &[&["worktree", "add"], args].concat(), &made);
    }
    // From a linked one, relative to where that is.
    made.push("wt/d/more");
    pair.step("wt/d", &["worktree", "add", "more"], &made);
    // The same name twice: they get another in `worktrees/`.
    assert!(pair.pure.join("main/.git/worktrees/wt1").is_dir());
    for dir in ["main", "wt", "deep/er/wt", "main/.git"] {
        pair.same(dir, &["worktree", "list"]);
        pair.same(dir, &["worktree", "list", "-v"]);
        pair.same(dir, &["worktree", "list", "--porcelain"]);
        pair.same(dir, &["worktree", "list", "--porcelain", "-z"]);
        pair.same(dir, &["branch"]);
    }
    for dir in &made {
        ctx.fsck_clean(&pair.pure.join(dir));
        pair.same(dir, &["status", "--porcelain"]);
    }

    pair.write("full/file", "");
    let used = "is already used by worktree at 'ROOT/w";
    for (args, message) in [
        (&["../n", "topic"][..], used),
        (&["../topic"], used),
        (
            &["../n", "main"],
            "is already used by worktree at 'ROOT/main'",
        ),
        (&["-B", "topic", "../n"], used),
        (&["../n", "nosuch"], "invalid reference: nosuch"),
        (&["-b", "main", "../n"], "already exists"),
        (&["-b", "a b", "../n"], "not a valid branch name"),
        (&["../full"], "'../full' already exists"),
        (&["../wt"], "'../wt' already exists"),
        (&["-b", "x", "--detach", "../n"], "cannot be used together"),
        (&["--reason", "x", "../n"], "requires '--lock'"),
        (&[], "usage: git worktree add"),
        (&["../n", "HEAD", "x"], "usage: git worktree add"),
        (&["--frob", "../n"], "unknown option `frob'"),
    ] {
        pair.refused("main", &[&["worktree", "add"], args].concat(), message);
        assert!(!pair.pure.join("n").exists(), "{args:?}");
    }
    // (Git leaves the branch it made for `../full` behind; puregit does not.)
    pair.same("main", &["worktree", "list"]);
    pair.refused("main", &["worktree"], "need a subcommand");
    pair.refused("main", &["worktree", "frob"], "unknown subcommand");
}

#[test]
fn worktree_remove_lock_and_prune() {
    let ctx = ctx!("wt-remove");
    let pair = Pair::new(&ctx);
    for name in ["a1", "a2", "a3", "a4", "a5", "x/same", "y/same"] {
        let branch = name.replace('/', "-");
        let path = format!("../{name}");
        pair.setup("main", &["worktree", "add", "-q", "-b", &branch, &path]);
    }
    let step = |args: &[&str]| {
        pair.step("main", &[&["worktree"], args].concat(), &["main"]);
    };
    let refused = |args: &[&str], message: &str| {
        pair.refused("main", &[&["worktree"], args].concat(), message);
    };
    pair.write("a1/x.log", "ignored files do not count\n");
    step(&["remove", "../a1"]);
    assert!(!pair.pure.join("a1").exists());
    pair.write("a2/new", "");
    refused(
        &["remove", "../a2"],
        "'../a2' contains modified or untracked",
    );
    step(&["lock", "../a2"]);
    refused(&["lock", "../a2"], "'../a2' is already locked");
    refused(
        &["remove", "-f", "../a2"],
        "cannot remove a locked working tree",
    );
    step(&["unlock", "../a2"]);
    refused(&["unlock", "../a2"], "'../a2' is not locked");
    step(&["remove", "--force", "../a2"]);
    step(&["lock", "--reason", "it is away", "a3"]);
    refused(&["lock", "a3"], "reason: it is away");
    pair.same("main", &["worktree", "list", "-v"]);
    refused(&["remove", "../a3"], "lock reason: it is away");
    step(&["remove", "-f", "-f", "../a3"]);
    // By a part of the path, if that is clear enough.
    refused(&["remove", "same"], "'same' is not a working tree");
    step(&["remove", "x/same"]);
    step(&["remove", "same"]);
    for (args, message) in [
        (&["remove", "."][..], "'.' is a main working tree"),
        (
            &["remove", "-f", "-f", "ROOT/main"],
            "is a main working tree",
        ),
        (&["lock", "."], "main working tree cannot be locked"),
        (&["unlock", "."], "main working tree cannot be locked"),
        (&["remove", "../nosuch"], "is not a working tree"),
        (&["remove"], "usage: git worktree remove"),
        (&["lock"], "usage: git worktree lock"),
        (&["prune", "x"], "usage: git worktree prune"),
        (&["list", "x"], "usage: git worktree list"),
    ] {
        refused(args, message);
    }

    // Files deleted by hand.
    for root in pair.roots() {
        std::fs::remove_dir_all(root.join("a4")).unwrap();
        std::fs::remove_file(root.join("a5/.git")).unwrap();
    }
    refused(&["remove", "../a5"], "validation failed");
    pair.same("main", &["worktree", "list"]);
    pair.same("main", &["worktree", "list", "-v"]);
    refused(&["add", "../a4", "topic"], "missing but already registered");
    step(&["lock", "../a4"]);
    refused(&["add", "-f", "../a4", "topic"], "missing but locked");
    step(&["prune"]); // a5, not a4
    assert!(pair.pure.join("a5/a").exists());
    step(&["unlock", "../a4"]);
    step(&["prune", "--dry-run"]);
    step(&["add", "-f", "../a4", "topic"]);
    for root in pair.roots() {
        std::fs::remove_dir_all(root.join("a4")).unwrap();
    }
    step(&["prune", "-v"]);
    pair.same("main", &["worktree", "list"]);
    pair.same("main", &["branch"]);
}

#[test]
fn branches_of_other_worktrees_are_left_alone() {
    let ctx = ctx!("wt-branches");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt", "topic"]);
    let all = &["main", "wt"][..];
    let used = "used by worktree at 'ROOT/wt'";
    for args in [
        &["checkout", "topic"][..],
        &["checkout", "-f", "topic"],
        &["switch", "topic"],
        &["branch", "-d", "topic"],
        &["branch", "-D", "topic"],
        &["branch", "-f", "topic", "HEAD~1"],
    ] {
        pair.refused("main", args, used).agree(all);
    }
    let used = "used by worktree at 'ROOT/main'";
    pair.refused("wt", &["switch", "main"], used);
    pair.refused("wt", &["branch", "-f", "main", "HEAD~1"], used);
    pair.refused("main", &["branch", "-f", "main", "HEAD~1"], used);
    // The others go on after one that cannot be deleted.
    pair.setup("main", &["branch", "gone"]);
    pair.refused(
        "main",
        &["branch", "-d", "topic", "gone", "nosuch"],
        "nosuch",
    );
    pair.agree(all);
    // That leaves the rest.
    pair.step("main", &["branch", "-f", "other", "main"], all);
    pair.step("main", &["branch", "-f", "brandnew"], all);
    pair.step("main", &["checkout", "--detach", "topic"], all);
    pair.step("main", &["checkout", "main"], all);
    pair.step(
        "main",
        &["switch", "--ignore-other-worktrees", "topic"],
        all,
    );
    pair.step("main", &["switch", "topic"], all);
    pair.same("main", &["branch"]).same("wt", &["branch"]);
    pair.step("main", &["checkout", "main"], all);

    // A branch that is being rebased or bisected comes back.
    pair.setup("wt", &["bisect", "start"]);
    pair.setup("wt", &["checkout", "-q", "--detach"]);
    let used = "used by worktree at 'ROOT/wt'";
    pair.refused("main", &["checkout", "topic"], used);
    pair.refused("main", &["branch", "-D", "topic"], used);
    pair.same("main", &["branch"]);
    pair.setup("wt", &["bisect", "reset"]);

    // Refs that each worktree has for itself, seen from another.
    pair.setup("wt", &["update-ref", "refs/worktree/own", "HEAD~1"]);
    pair.setup("wt", &["checkout", "-q", "--detach", "HEAD~1"]);
    for dir in all {
        for rev in [
            "refs/worktree/own",
            "worktrees/wt/refs/worktree/own",
            "worktrees/wt/HEAD",
            "main-worktree/HEAD",
        ] {
            pair.same(dir, &["rev-parse", rev]);
        }
    }
}

#[test]
fn maintenance_keeps_what_any_worktree_needs() {
    let ctx = ctx!("wt-gc");
    let pair = Pair::new(&ctx);
    // These commits have fixed, historical timestamps. Keep the logs that
    // pin the detached commits across gc, just as in the untouched control.
    pair.setup("main", &["config", "gc.reflogExpire", "never"]);
    pair.setup("main", &["config", "gc.reflogExpireUnreachable", "never"]);
    pair.setup("main", &["worktree", "add", "-q", "--detach", "../wt"]);
    // On no branch: a commit, one only the reflog still has, and something
    // that is just staged.
    pair.write("wt/a", "detached\n");
    pair.setup("wt", &["commit", "-q", "-am", "undone"]);
    pair.setup("wt", &["reset", "-q", "--hard", "HEAD~1"]);
    pair.write("wt/a", "kept\n");
    pair.setup("wt", &["commit", "-q", "-am", "kept"]);
    pair.write("wt/staged", "staged\n");
    pair.setup("wt", &["add", "staged"]);
    // The same in the main one, with the maintenance done in the other.
    pair.write("main/staged", "staged in main\n");
    pair.setup("main", &["add", "staged"]);
    pair.write("main/stray", "stray\n");
    pair.setup("main", &["hash-object", "-w", "stray"]);

    let stray = ctx.git_ok(&pair.pure.join("main"), &["hash-object", "stray"]);
    for dir in ["main", "wt"] {
        let dir = &pair.pure.join(dir);
        ctx.pure_ok(dir, &["fsck"]);
        ctx.pure_ok(dir, &["prune"]);
        assert!(!ctx.git(dir, &["cat-file", "-e", stray.trim()]).ok());
        ctx.pure_ok(dir, &["gc"]);
        ctx.pure_ok(dir, &["commit-graph", "write"]);
        for dir in ["main", "wt"] {
            ctx.fsck_clean(&pair.pure.join(dir));
        }
        pair.agree(&["main", "wt"]);
        pair.same("wt", &["show", "HEAD@{2}"]);
        pair.same("wt", &["cat-file", "-p", ":staged"]);
    }
    assert!(!pair.pure.join("main/.git/worktrees/wt/objects").exists());
}

#[test]
fn init_where_a_repository_is_elsewhere() {
    let ctx = ctx!("wt-init");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt"]);
    pair.write("n/f", "").write("bad/.git", "gitdir: nowhere\n");
    let same = |sub: &str, args: &[&str], env: &[(&str, &str)]| {
        pair.same_env(sub, &[&["init"], args].concat(), env);
    };
    // Again, in what has one already.
    same("wt", &[], &[]);
    same("", &["wt"], &[]);
    pair.agree(&["main", "wt"]);
    pair.refused("", &["init", "bad"], "not a git repository");
    assert!(pair.pure.join("bad/.git").is_file());

    same("", &["--separate-git-dir=sep", "s"], &[]);
    same("s", &[], &[]);
    pair.same("s", &["rev-parse", "--git-dir"]);
    same("n", &[], &[("GIT_DIR", "../gd")]);
    pair.same("gd", &["rev-parse", "--is-bare-repository"]);
    same("n", &[], &[("GIT_DIR", "../gd2"), ("GIT_WORK_TREE", ".")]);
    pair.same("gd2", &["rev-parse", "--show-toplevel"]);
    pair.same("gd2", &["status", "--porcelain"]);
    let bad = [("GIT_WORK_TREE", ".")];
    pair.refused_env("n", &["init"], &bad, "GIT_WORK_TREE");

    // Clones of a linked worktree have its branch.
    pair.same("", &["clone", "-q", "wt", "copy"]);
    pair.same("copy", &["branch"])
        .same("copy", &["log", "--oneline"]);
}

/// Git pretends that every file belongs to somebody else, for its own tests.
#[cfg(unix)]
#[test]
fn repositories_of_somebody_else() {
    let ctx = ctx!("wt-owner");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt"]);
    pair.setup("", &["clone", "-q", "--bare", "main", "bare"]);
    let alien = &[("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")][..];
    for (dir, root) in [
        ("main", "main"),
        ("main/d", "main"),
        ("main/.git", "main/.git"),
        ("wt", "wt"),
        ("bare", "bare"),
    ] {
        let message = format!("dubious ownership in repository at 'ROOT/{root}'\n");
        pair.refused_env(dir, &["log"], alien, &message);
    }
    pair.refused_env("", &["clone", "-q", "main", "copy"], alien, "dubious");
    // The repository cannot vouch for itself, but being named is enough.
    pair.setup("main", &["config", "safe.directory", "*"]);
    pair.refused_env("main", &["log"], alien, "dubious");
    let named = [alien[0], ("GIT_DIR", ".git")];
    pair.same_env("main", &["log", "--oneline"], &named);

    let global = ctx.root().join("home/gitconfig");
    let root = ctx.root().display().to_string();
    for list in [
        &["*"][..],
        &["*", ""],
        &["", "ROOT/*/main"],
        &["ROOT/g/main", "ROOT/p/main"],
        &["ROOT/g/main/", "ROOT/p/main/"],
        &["ROOT/g/*", "ROOT/p/*"],
        &["ROOT/*"],
        &["ROOT/g", "ROOT/p"],
        &["."],
    ] {
        let mut text = String::from("[safe]\n");
        for dir in list {
            text += &format!("\tdirectory = \"{}\"\n", dir.replace("ROOT", &root));
        }
        std::fs::write(&global, text).unwrap();
        for dir in ["main", "wt"] {
            pair.same_env(dir, &["log", "--oneline"], alien);
        }
    }
}

#[test]
fn worktree_orphan_and_tracking() {
    let ctx = ctx!("wt-orphan");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["remote", "add", "origin", "../elsewhere"]);
    for name in ["guess", "explicit", "chosen", "noauto"] {
        pair.setup(
            "main",
            &[
                "update-ref",
                &format!("refs/remotes/origin/{name}"),
                "HEAD~1",
            ],
        );
    }
    for (dir, args) in [
        ("guess", &["--guess-remote", "../guess"][..]),
        ("newdir", &["../newdir", "explicit"]),
        ("mine", &["-b", "my-branch", "../mine", "origin/chosen"]),
        (
            "none",
            &[
                "--no-track",
                "-b",
                "independent",
                "../none",
                "origin/noauto",
            ],
        ),
        ("direct", &["--track", "-b", "direct", "../direct", "main"]),
    ] {
        pair.step(
            "main",
            &[&["worktree", "add"], args].concat(),
            &["main", dir],
        );
        pair.same(dir, &["config", "--get-regexp", "^branch\\."]);
    }
    for (dir, args) in [
        ("blank", &["--orphan", "../blank"][..]),
        ("new", &["--orphan", "-b", "unborn", "../new"]),
    ] {
        pair.step("main", &[&["worktree", "add"], args].concat(), &["main"]);
        pair.same(dir, &["status", "--porcelain=v2", "--branch"]);
        pair.same(dir, &["symbolic-ref", "HEAD"]);
        pair.same(dir, &["ls-files", "--stage"]);
        pair.write(&format!("{dir}/first"), "new\n");
        pair.same(dir, &["add", "first"]);
        pair.step(dir, &["commit", "-m", "first"], &["main", dir]);
    }
    for (args, msg) in [
        (&["--orphan", "../x", "main"][..], "commit-ish"),
        (&["--orphan", "--detach", "../x"], "cannot be used together"),
        (
            &["--orphan", "--no-checkout", "../x"],
            "cannot be used together",
        ),
        (&["--orphan", "-b", "main", "../x"], "is already used"),
    ] {
        pair.refused("main", &[&["worktree", "add"], args].concat(), msg);
    }
}

#[test]
fn move_and_reconnect_worktrees() {
    let ctx = ctx!("wt-move");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../original"]);
    pair.write("original/staged", "part one\n");
    pair.setup("original", &["add", "staged"]);
    pair.write("original/staged", "part two\n");
    pair.write("original/untracked", "untouched\n");
    pair.step(
        "main",
        &["worktree", "move", "original", "../renamed"],
        &["main", "renamed"],
    );
    pair.same("renamed", &["status", "--porcelain"]);
    pair.setup("main", &["worktree", "lock", "--reason", "test", "renamed"]);
    pair.refused(
        "main",
        &["worktree", "move", "-f", "renamed", "../dest"],
        "locked working tree",
    );
    pair.write("container/keep", "kept\n");
    pair.step(
        "main",
        &["worktree", "move", "-f", "-f", "renamed", "../container"],
        &["main", "container/renamed"],
    );
    pair.setup("main", &["worktree", "unlock", "renamed"]);
    pair.refused(
        "main",
        &["worktree", "move", ".", "../moved"],
        "main working tree",
    );
    for dir in [&pair.git, &pair.pure] {
        std::fs::rename(dir.join("container/renamed"), dir.join("manual")).unwrap();
    }
    pair.step(
        "main",
        &["worktree", "repair", "../manual"],
        &["main", "manual"],
    );
    for dir in [&pair.git, &pair.pure] {
        std::fs::rename(dir.join("main"), dir.join("changed")).unwrap();
    }
    pair.step("changed", &["worktree", "repair"], &["changed", "manual"]);
    pair.same("manual", &["status", "--porcelain"]);
    assert_eq!(
        std::fs::read(pair.pure.join("manual/untracked")).unwrap(),
        b"untouched\n"
    );
    assert_eq!(
        std::fs::read(pair.pure.join("manual/staged")).unwrap(),
        b"part two\n"
    );
}

#[test]
fn moving_refuses_lock_collision_and_foreign_gitfile() {
    let ctx = ctx!("wt-move-lock");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../source"]);
    let run = || {
        ctx.pure(
            &pair.pure.join("main"),
            &["worktree", "move", "source", "../dest"],
        )
    };
    let admin = pair.pure.join("main/.git/worktrees/source");
    let lock = admin.join("gitdir.lock");
    std::fs::write(&lock, b"ours").unwrap();
    assert!(!run().ok());
    assert_eq!(std::fs::read(&lock).unwrap(), b"ours");
    assert!(!pair.pure.join("dest").exists());
    std::fs::remove_file(lock).unwrap();
    let gitfile = pair.pure.join("source/.git");
    std::fs::write(&gitfile, b"gitdir: ../main/.git\n").unwrap();
    assert!(!run().ok());
    assert!(
        !ctx.pure(
            &pair.pure.join("main"),
            &["worktree", "repair", "../source"]
        )
        .ok()
    );
    assert_eq!(std::fs::read(&gitfile).unwrap(), b"gitdir: ../main/.git\n");
}

#[test]
fn relative_worktree_links_follow_a_move() {
    let ctx = ctx!("wt-relative");
    let pair = Pair::new(&ctx);
    let help = ctx.git(&pair.git.join("main"), &["worktree", "add", "-h"]);
    if !format!("{}{}", help.out(), help.err()).contains("relative-paths") {
        return;
    }
    pair.step(
        "main",
        &["worktree", "add", "--relative-paths", "../linked"],
        &["main", "linked"],
    );
    pair.write("other/deeper/keep", "kept\n");
    pair.step(
        "main",
        &[
            "worktree",
            "move",
            "--relative-paths",
            "linked",
            "../other/deeper/new",
        ],
        &["main", "other/deeper/new"],
    );
    for file in ["other/deeper/new/.git", "main/.git/worktrees/linked/gitdir"] {
        let read = |p: &Path| std::fs::read(p.join(file)).unwrap();
        assert_eq!(read(&pair.git), read(&pair.pure));
    }
    pair.step(
        "main",
        &["worktree", "repair", "--no-relative-paths"],
        &["main", "other/deeper/new"],
    );
    assert!(
        std::fs::read_to_string(pair.pure.join("other/deeper/new/.git"))
            .unwrap()
            .starts_with("gitdir: ")
    );
}

#[test]
fn separate_existing_git_directory() {
    let ctx = ctx!("wt-separate-existing");
    let pair = Pair::new(&ctx);
    let all = &["main", "wt"];
    pair.setup("main", &["worktree", "add", "-q", "../wt"])
        .write("main/a", "staged\n")
        .setup("main", &["add", "a"])
        .write("main/a", "unstaged\n")
        .write("main/other", "untracked\n")
        .write("wt/a", "modified\n")
        .write("busy/keep", "mine\n")
        .refused(
            "",
            &["init", "--separate-git-dir=busy", "main"],
            "unable to move",
        )
        .agree(all);
    for root in pair.roots() {
        std::fs::create_dir(root.join("store")).unwrap();
    }
    pair.step("", &["init", "--separate-git-dir", "store", "main"], all)
        .same("wt", &["rev-parse", "--git-dir"])
        .step("main", &["init", "--separate-git-dir=../store"], all)
        .step("main", &["init", "--separate-git-dir=../new"], all)
        .same("wt", &["rev-parse", "--git-dir"])
        .same("", &["init", "--separate-git-dir=new", "attached"])
        .same("attached", &["rev-parse", "--git-dir"]);
    for root in pair.roots() {
        assert!(!root.join("store").exists());
        assert!(root.join("new/HEAD").is_file());
        assert_eq!(std::fs::read(root.join("busy/keep")).unwrap(), b"mine\n");
    }
}

#[test]
fn separating_with_a_busy_link_preserves_every_checkout() {
    let ctx = ctx!("wt-separate-lock");
    let pair = Pair::new(&ctx);
    pair.setup("main", &["worktree", "add", "-q", "../wt"])
        .write("wt/.git.lock", "busy");
    let result = ctx.pure(&pair.pure, &["init", "--separate-git-dir=new", "main"]);
    assert_ne!(result.code, 0);
    assert!(!pair.pure.join("new").exists());
    assert!(!pair.pure.join("main/.git.lock").exists());
    assert_eq!(
        std::fs::read(pair.pure.join("wt/.git.lock")).unwrap(),
        b"busy"
    );
    pair.agree(&["main", "wt"]);
}

fn with_named_submodule(ctx: &Ctx) -> Pair<'_> {
    let pair = Pair::new(ctx);
    for root in pair.roots() {
        let sup = root.join("sup");
        std::fs::create_dir(&sup).unwrap();
        ctx.git_init(&sup, &[]);
        ctx.git_ok(
            &sup,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                "--name",
                "example.lib",
                "../main",
                "sm",
            ],
        );
        ctx.git_ok(&sup, &["commit", "-qm", "module"]);
        std::fs::create_dir(sup.join("dir")).unwrap();
    }
    pair.write("sup/sm/a", "dirty\n")
        .write("sup/sm/file", "untracked\n");
    pair
}

#[test]
fn moving_registered_submodules() {
    let ctx = ctx!("wt-mv-module");
    let pair = with_named_submodule(&ctx);
    pair.same("sup", &["mv", "-n", "sm", "dir"])
        .step("sup", &["mv", "-v", "sm", "dir"], &["sup", "sup/dir/sm"])
        .step(
            "sup",
            &["mv", "-v", "dir", "renamed"],
            &["sup", "sup/renamed/sm"],
        )
        .step(
            "sup",
            &["mv", "renamed/sm", "new name"],
            &["sup", "sup/new name"],
        )
        .same("sup", &["diff", "--cached"])
        .same("sup/new name", &["rev-parse", "--show-toplevel"]);
    pair.setup(
        "sup",
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.example.lib.branch",
            "main",
        ],
    )
    .refused("sup", &["mv", "new name", "moved"], "stage your changes")
    .agree(&["sup", "sup/new name"])
    .setup("sup", &["add", ".gitmodules"])
    .step("sup", &["mv", "new name", "moved"], &["sup", "sup/moved"]);
}

#[test]
fn relocating_a_superproject_and_refusing_busy_module_config() {
    let ctx = ctx!("wt-init-module");
    let pair = with_named_submodule(&ctx);
    let sup = pair.pure.join("sup");
    let lock = sup.join(".git/modules/example.lib/config.lock");
    std::fs::write(&lock, b"busy").unwrap();
    assert_ne!(ctx.pure(&sup, &["mv", "sm", "dir"]).code, 0);
    assert_eq!(std::fs::read(&lock).unwrap(), b"busy");
    std::fs::remove_file(lock).unwrap();
    pair.agree(&["sup", "sup/sm"]);
    let status = ctx.git_ok(&sup, &["status", "--porcelain"]);
    for dest in ["../separate", "../again"] {
        ctx.pure_ok(&sup, &["init", "--separate-git-dir", dest]);
        assert_eq!(ctx.git_ok(&sup, &["status", "--porcelain"]), status);
        assert_eq!(
            ctx.git_ok(&sup.join("sm"), &["status", "--porcelain"]),
            " M a\n?? file\n"
        );
        assert_eq!(
            ctx.git_ok(&sup.join("sm"), &["rev-parse", "--show-toplevel"])
                .trim()
                .replace('\\', "/"),
            slashed(&sup.join("sm"))
        );
    }
}

#[test]
fn command_line_directory_and_config_options() {
    let ctx = ctx!("wt-global-options");
    let pair = Pair::new(&ctx);
    pair.same("", &["-C", "main", "-C", "d", "rev-parse", "--show-prefix"])
        .same(
            "",
            &[
                "--git-dir=main/.git",
                "--work-tree",
                "main",
                "status",
                "--porcelain",
            ],
        )
        .same(
            "",
            &[
                "-C",
                "main",
                "-c",
                "demo.key=first",
                "-c",
                "demo.key=last",
                "config",
                "--get-all",
                "demo.key",
            ],
        )
        .same_env(
            "",
            &[
                "-C",
                "main",
                "--config-env=demo.key=MY_VALUE",
                "config",
                "--get",
                "demo.key",
            ],
            &[("MY_VALUE", "a=b")],
        )
        .same("main", &["config", "--get", "demo.key"]);
}

#[test]
fn submodule_lifecycle() {
    let ctx = ctx!("wt-submodule-commands");
    let pair = Pair::new(&ctx);
    for root in pair.roots() {
        let sup = root.join("sup");
        std::fs::create_dir(&sup).unwrap();
        ctx.git_init(&sup, &[]);
    }
    let allow = "protocol.file.allow=always";
    pair.same(
        "sup",
        &[
            "-c",
            allow,
            "submodule",
            "add",
            "--name",
            "lib",
            "../main",
            "deps/lib",
        ],
    )
    .same("sup", &["submodule", "status"])
    .same("sup", &["diff", "--cached"])
    .setup("sup", &["commit", "-qm", "added"])
    .setup("", &["clone", "-q", "sup", "copy"])
    .same("copy", &["submodule"])
    .same("copy", &["submodule", "init"])
    .same("copy", &["config", "--get", "submodule.lib.url"])
    .same("copy", &["submodule", "sync"])
    .same("copy", &["-c", allow, "submodule", "update"])
    .same("copy", &["submodule", "status", "--cached"])
    .same("copy", &["submodule", "status", "--recursive"])
    .same("copy/deps/lib", &["rev-parse", "--show-toplevel"])
    .same("copy/deps/lib", &["status", "--porcelain", "--branch"])
    .same("copy", &["submodule", "sync", "--recursive"]);
    #[cfg(unix)]
    pair.same(
        "copy",
        &[
            "submodule",
            "foreach",
            "echo \"$name:$sm_path:$displaypath:$sha1:$toplevel:$path:$PWD\"",
        ],
    )
    .same(
        "copy",
        &["submodule", "--quiet", "foreach", "echo", "one two"],
    );
    pair.setup("copy/deps/lib", &["checkout", "-q", "HEAD~1"])
        .same("copy", &["submodule", "status"])
        .same("copy", &["submodule", "status", "--cached"])
        .write("copy/deps/lib/a", "local\n");
    for root in pair.roots() {
        let tool = if root == pair.git {
            Tool::Git
        } else {
            Tool::Pure
        };
        let result = ctx.run(tool, &root.join("copy"), &["submodule", "update"]);
        assert_ne!(result.code, 0);
        assert_eq!(
            std::fs::read(root.join("copy/deps/lib/a")).unwrap(),
            b"local\n"
        );
    }
    pair.same("copy", &["submodule", "update", "--force"])
        .same("copy", &["submodule", "status"]);
}

#[test]
fn submodule_recursive_clone_and_transport_policy() {
    let ctx = ctx!("wt-submodule-clone");
    let pair = with_named_submodule(&ctx);
    let allow = "protocol.file.allow=always";
    pair.setup("", &["clone", "-q", "sup", "copy"])
        .same("copy", &["submodule", "init"]);
    let result = ctx.pure(&pair.pure.join("copy"), &["submodule", "update"]);
    assert_ne!(result.code, 0);
    assert!(
        result.err().contains("transport 'file' not allowed"),
        "{}",
        result.err()
    );
    assert!(!pair.pure.join("copy/sm/.git").exists());
    pair.same(
        "",
        &[
            "-c",
            allow,
            "clone",
            "-q",
            "--recurse-submodules",
            "sup",
            "full",
        ],
    )
    .same("full", &["submodule", "status", "--recursive"])
    .same("full/sm", &["rev-parse", "HEAD"])
    .same("full/sm", &["status", "--porcelain"]);
}

#[test]
fn recursive_modules_and_new_remote_commits() {
    let ctx = ctx!("wt-sub-deep");
    let pair = with_named_submodule(&ctx);
    let allow = "protocol.file.allow=always";
    for root in pair.roots() {
        let top = root.join("top");
        std::fs::create_dir(&top).unwrap();
        ctx.git_init(&top, &[]);
    }
    pair.setup(
        "top",
        &["-c", allow, "submodule", "add", "-q", "../sup", "component"],
    )
    .setup("top", &["commit", "-qm", "include"])
    .same(
        "",
        &["-c", allow, "clone", "-q", "--recursive", "top", "deep"],
    )
    .same("deep", &["submodule", "status", "--recursive"])
    .same("deep/component/sm", &["rev-parse", "HEAD"])
    .same("deep", &["config", "--get", "submodule.active"])
    .write("main/a", "new version\n")
    .setup("main", &["commit", "-qam", "new version"]);
    for root in pair.roots() {
        let id = ctx.git_ok(&root.join("main"), &["rev-parse", "HEAD"]);
        ctx.git_ok(
            &root.join("deep/component"),
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{},sm", id.trim()),
            ],
        );
    }
    pair.same(
        "deep/component",
        &["-c", allow, "submodule", "update", "sm"],
    )
    .same("deep/component/sm", &["rev-parse", "HEAD"])
    .same("deep", &["submodule", "status", "--recursive"]);
}

#[test]
fn submodule_input_validation_precedes_checkout() {
    let ctx = ctx!("wt-sub-invalid");
    let pair = with_named_submodule(&ctx);
    pair.setup("", &["clone", "-q", "sup", "copy"]);
    for text in [
        "[submodule \"../bad\"]\n path = sm\n url = ../main\n",
        "[submodule \"bad\"]\n path = sm\n url = -x\n",
        "[submodule \"bad\"]\n path = sm\n url = ../main\n update = !other\n",
        "[submodule \"bad\"]\n path = sm\n url = https://example.invalid/%0Adata\n",
    ] {
        write(&pair.pure, "copy/.gitmodules", text);
        let result = ctx.pure(
            &pair.pure.join("copy"),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
            ],
        );
        assert_ne!(result.code, 0);
        assert!(!pair.pure.join("copy/sm/.git").exists());
        assert!(!pair.pure.join("copy/.git/bad").exists());
    }
}
