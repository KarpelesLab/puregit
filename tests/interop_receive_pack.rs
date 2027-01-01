//! What a push may do: **puregit's receive-pack ↔ git's own**.
//!
//! Every case is played twice, on two copies of one repository: the real `git`
//! client pushes to one through puregit's smart-HTTP handler, and to the other
//! through `git receive-pack`. Both must accept and refuse the same updates, and
//! end up with the same refs, reflogs, index and files; `git fsck` must find
//! nothing wrong with the result. Reasons for a refusal are not compared, as git
//! words them differently from version to version.
//!
//! What no well-behaved client sends, such as a pack with an object missing, is
//! given to both as a hand-made request instead.
//!
//! Skips (with a message) when `git` is not on `PATH`, unless
//! `PUREGIT_REQUIRE_GIT=1`.

#![cfg(feature = "server")]

#[macro_use]
#[path = "interop_git_protocol/support.rs"]
mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use puregit::Repository;
use puregit::protocol::{ReportStatus, pktline};
use puregit::server::http::handle_http;

use support::*;

/// Keeps the settings that [`GitEnv`] passes in the environment, which rank
/// above those of the repositories, away from the servers.
const PLAIN: &[(&str, &str)] = &[("GIT_CONFIG_COUNT", "0")];

const ZERO: &str = "0000000000000000000000000000000000000000";

/// Which refs were updated, and which were not.
type Outcome = BTreeMap<String, bool>;

fn outcome(of: &[(&str, bool)]) -> Outcome {
    of.iter().map(|(n, ok)| (n.to_string(), *ok)).collect()
}

struct World {
    env: GitEnv,
    server: HttpServer,
    /// What the targets are copies of: `main` with three commits, `side`, and a
    /// tag `v1`.
    seed: PathBuf,
    /// A clone to push from. It has `new` (two commits past `main`) and `other`
    /// (one commit past the first of `main`).
    client: PathBuf,
}

/// The two copies of the repository in one case.
struct Pair<'a> {
    world: &'a World,
    git: PathBuf,
    pure: PathBuf,
}

fn world(tag: &str) -> World {
    let env = GitEnv::new(tag);
    let seed = env.path("seed");
    std::fs::create_dir(&seed).unwrap();
    env.git(&seed, &["init", "-q"]);
    for i in 1..=3 {
        env.write_and_add(&seed, "f", &format!("{i}\n"));
        env.write_and_add(&seed, &format!("dir/{i}"), &format!("file {i}\n"));
        env.commit_at(&seed, &format!("c{i}"), i);
    }
    env.git(&seed, &["branch", "side", "main~1"]);
    env.git(&seed, &["tag", "v1", "main~1"]);

    let client = env.path("client");
    let args = ["clone", "-q", "--no-local", "seed", "client"];
    env.git(env.root(), &args);
    env.git(&client, &["checkout", "-q", "-b", "other", "main~2"]);
    env.write_and_add(&client, "o", "other\n");
    env.commit_at(&client, "o1", 9);
    env.git(&client, &["checkout", "-q", "-b", "new", "main"]);
    for i in 1..=2 {
        env.write_and_add(&client, "n", &format!("new {i}\n"));
        env.commit_at(&client, &format!("n{i}"), 10 + i);
    }

    let root = env.root().to_path_buf();
    let server = HttpServer::start(Arc::new(move |req: &HttpRequest| {
        let name = req.path.trim_start_matches('/').split('/').next().unwrap();
        let repo = Repository::open(root.join(name)).unwrap();
        let body = match req.header("Content-Encoding") {
            Some("gzip") => gunzip(&req.body),
            _ => req.body.clone(),
        };
        let r = handle_http(&repo, &req.method, &req.path, &req.query, &body);
        HttpReply {
            status: r.status,
            headers: vec![("Content-Type".into(), r.content_type)],
            body: r.body,
        }
    }));
    World {
        env,
        server,
        seed,
        client,
    }
}

impl World {
    fn id(&self, rev: &str) -> String {
        self.env.rev_parse(&self.client, rev)
    }

    /// Two copies of the seed, with these settings.
    fn pair(&self, name: &str, bare: bool, config: &[(&str, &str)]) -> Pair<'_> {
        let make = |which: &str| {
            let dir = self.env.path(&format!("{name}-{which}"));
            let mut args = vec!["clone", "-q", "--no-local"];
            args.extend(bare.then_some("--bare"));
            args.extend([self.seed.to_str().unwrap(), dir.to_str().unwrap()]);
            self.env.git(self.env.root(), &args);
            self.env.git(&dir, &["config", "receive.autogc", "false"]);
            for (key, value) in config {
                self.env.git(&dir, &["config", "--add", key, value]);
            }
            if !bare {
                self.env.git(&dir, &["branch", "-q", "side", "v1"]);
            }
            dir
        };
        Pair {
            world: self,
            git: make("git"),
            pure: make("pure"),
        }
    }
}

impl Pair<'_> {
    /// Does something to both.
    fn each(&self, f: impl Fn(&Path)) -> &Self {
        f(&self.git);
        f(&self.pure);
        self
    }

    /// Runs git in both.
    fn run(&self, args: &[&str]) -> &Self {
        self.each(|dir| {
            self.world.env.git_env(dir, args, PLAIN);
        })
    }

    /// Pushes to both from the client. The outcomes must be `expected`, and the
    /// repositories the same afterwards.
    fn push(&self, args: &[&str], expected: &[(&str, bool)]) -> &Self {
        self.push_from(&self.world.client, args, expected)
    }

    fn push_from(&self, client: &Path, args: &[&str], expected: &[(&str, bool)]) -> &Self {
        let to_git = self.push_one(client, self.git.to_str().unwrap(), args);
        let to_pure = self.push_one(client, &self.pure_url(), args);
        assert_eq!(to_git, outcome(expected), "git: {args:?}");
        assert_eq!(to_pure, outcome(expected), "puregit: {args:?}");
        self.compare(&format!("{args:?}"))
    }

    fn pure_url(&self) -> String {
        let name = self.pure.file_name().unwrap().to_str().unwrap();
        self.world.server.url(name)
    }

    fn push_one(&self, client: &Path, url: &str, args: &[&str]) -> Outcome {
        let mut all = vec!["push", "--porcelain", url];
        all.extend(args);
        let out = self.world.env.try_git_env(client, &all, PLAIN);
        // `<flag>\t<from>:<to>\t<summary>`
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let outcome: Outcome = (text.lines())
            .filter_map(|line| {
                let (flag, rest) = line.split_once('\t')?;
                let to = rest.split('\t').next()?.rsplit(':').next()?;
                Some((to.to_string(), flag != "!"))
            })
            .collect();
        assert_eq!(
            out.status.success(),
            outcome.values().all(|ok| *ok) && !outcome.is_empty(),
            "{url} {args:?}: {text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        outcome
    }

    /// Gives both a hand-made request. Returns what they said about the pack and
    /// the refs, which must be the same.
    fn raw(&self, commands: &[(&str, &str, &str)], caps: &str, pack: &[u8]) -> (bool, Outcome) {
        let request = request(commands, caps, pack);
        let mut cmd = self.world.env.cmd(&self.git);
        cmd.env("GIT_CONFIG_COUNT", "0")
            .args(["receive-pack", "--stateless-rpc", "."]);
        let out = run_with_input(cmd, &request, CMD_TIMEOUT, "git receive-pack");
        let git = summary(&out.stdout);
        let repo = Repository::open(&self.pure).unwrap();
        let pure = summary(&puregit::server::receive_pack(&repo, &request).unwrap());
        assert_eq!(git, pure, "{commands:?}");
        self.compare(&format!("{commands:?}"));
        pure
    }

    /// Asserts that both repositories are in the same state, and a sound one.
    fn compare(&self, ctx: &str) -> &Self {
        assert_eq!(self.state(&self.git), self.state(&self.pure), "after {ctx}");
        self.world.env.fsck(&self.pure, ctx);
        self
    }

    fn state(&self, dir: &Path) -> BTreeMap<String, String> {
        let env = &self.world.env;
        let mut out = BTreeMap::new();
        let format = "--format=%(refname) %(objectname) %(symref)";
        let refs = env.git_env(dir, &["for-each-ref", format], PLAIN);
        out.insert("refs".into(), refs);
        let git_dir = match dir.join(".git") {
            dot_git if dot_git.is_dir() => dot_git,
            _ => dir.to_path_buf(),
        };
        logs(&git_dir, &git_dir.join("logs"), &mut out);
        assert_no_locks(&git_dir.join("refs"));
        for tree in [dir.to_path_buf(), linked(dir)] {
            if tree == git_dir || !tree.exists() {
                continue;
            }
            let which = tree == dir;
            let status = env.git_env(&tree, &["status", "--porcelain"], PLAIN);
            out.insert(format!("status {which}"), status);
            for name in ["f", "n", "o", "dir/1", "dir/2", "dir/3"] {
                let content = std::fs::read_to_string(tree.join(name)).unwrap_or("-".into());
                out.insert(format!("file {which} {name}"), content);
            }
        }
        out
    }
}

/// Where the linked worktree of the repository at `dir` goes.
fn linked(dir: &Path) -> PathBuf {
    let name = dir.file_name().unwrap().to_str().unwrap();
    dir.with_file_name(format!("{name}-linked"))
}

/// Collects the reflogs below `dir`: ids and messages, but not who and when.
fn logs(git_dir: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            logs(git_dir, &path, out);
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<String> = (text.lines())
            .map(|l| {
                let (meta, message) = l.split_once('\t').unwrap_or((l, ""));
                let ids: Vec<&str> = meta.split(' ').take(2).collect();
                format!("{} {message}", ids.join(" "))
            })
            .collect();
        let name = path.strip_prefix(git_dir).unwrap().display().to_string();
        out.insert(name, lines.join("\n"));
    }
}

fn assert_no_locks(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        assert!(!path.to_string_lossy().ends_with(".lock"), "{path:?}");
        if path.is_dir() {
            assert_no_locks(&path);
        }
    }
}

fn request(commands: &[(&str, &str, &str)], caps: &str, pack: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, (old, new, name)) in commands.iter().enumerate() {
        let caps = match i {
            0 => format!("\0report-status {caps}"),
            _ => String::new(),
        };
        let line = format!("{old} {new} {name}{caps}");
        out.extend(pktline::encode_data(line.as_bytes()).unwrap());
    }
    out.extend(b"0000");
    out.extend(pack);
    out
}

fn summary(report: &[u8]) -> (bool, Outcome) {
    let report = ReportStatus::parse(&pktline::decode_all(report).unwrap()).unwrap();
    let refs = report.refs.into_iter();
    (
        report.unpack.is_ok(),
        refs.map(|r| (r.name, r.result.is_ok())).collect(),
    )
}

/// A pack of the given objects of the client.
fn pack(world: &World, ids: &[&str]) -> Vec<u8> {
    let mut cmd = world.env.cmd(&world.client);
    cmd.args(["pack-objects", "--stdout", "-q"]);
    let ids = ids.join("\n") + "\n";
    let out = run_with_input(cmd, ids.as_bytes(), CMD_TIMEOUT, "git pack-objects");
    assert!(out.status.success(), "{out:?}");
    out.stdout
}

/// Writes any bytes as an object of the client.
fn write_object(world: &World, ty: &str, payload: &[u8]) -> String {
    let mut cmd = world.env.cmd(&world.client);
    cmd.args(["hash-object", "-t", ty, "-w", "--literally", "--stdin"]);
    let out = run_with_input(cmd, payload, CMD_TIMEOUT, "git hash-object");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

const MAIN: &str = "refs/heads/main";
const SIDE: &str = "refs/heads/side";

#[test]
fn a_checked_out_branch() {
    require_git!();
    let w = world("rp-current");
    for (i, setting, ok) in [
        (0, None, false),
        (1, Some("refuse"), false),
        (2, Some("true"), false),
        (3, Some("warn"), true),
        (4, Some("ignore"), true),
        (5, Some("false"), true),
    ] {
        let config: Vec<_> = setting
            .map(|v| ("receive.denyCurrentBranch", v))
            .into_iter()
            .collect();
        w.pair(&format!("set{i}"), false, &config)
            .push(&["new:main"], &[(MAIN, ok)])
            .push(&["new:side"], &[(SIDE, true)]);
    }

    // In a linked worktree, of a repository that is bare otherwise or not.
    for (name, bare) in [("linkbare", true), ("link", false)] {
        let pair = w.pair(name, bare, &[]);
        pair.each(|dir| {
            let to = linked(dir);
            let args = ["worktree", "add", "-q", to.to_str().unwrap(), "side"];
            w.env.git(dir, &args);
        });
        pair.push(
            &["new:side", "new:x"],
            &[(SIDE, false), ("refs/heads/x", true)],
        )
        .push(&[":side"], &[(SIDE, false)])
        .push(&["new:main"], &[(MAIN, bare)]);
    }

    // Detached, no branch is in the way.
    w.pair("detached", false, &[])
        .run(&["checkout", "-q", "--detach"])
        .push(&["new:main"], &[(MAIN, true)]);

    // A branch without any commit yet is checked out as well.
    let pair = w.pair("unborn", false, &[]);
    pair.run(&["checkout", "-q", "--orphan", "fresh"])
        .run(&["rm", "-rfq", "."])
        .push(&["new:fresh"], &[("refs/heads/fresh", false)])
        .run(&["config", "receive.denyCurrentBranch", "updateInstead"])
        .push(&["new:fresh"], &[("refs/heads/fresh", true)]);
}

/// `warn` is of use only if the one who pushes sees it.
#[test]
fn warnings_reach_the_client() {
    require_git!();
    let w = world("rp-warn");
    let config = [
        ("receive.denyCurrentBranch", "warn"),
        ("receive.denyDeleteCurrent", "warn"),
    ];
    let pair = w.pair("w", false, &config);
    for (what, warning) in [
        ("new:main", Some("updating the current branch")),
        ("new:side", None),
        (":main", Some("deleting the current branch")),
    ] {
        for url in [pair.git.to_str().unwrap(), &pair.pure_url()] {
            let out = (w.env).try_git_env(&w.client, &["push", url, what], PLAIN);
            let text = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{text}");
            match warning {
                Some(warning) => assert!(
                    text.contains(&format!("remote: warning: {warning}")),
                    "{url}: {text}"
                ),
                None => assert!(!text.contains("warning:"), "{url}: {text}"),
            }
        }
    }
}

#[test]
fn update_instead() {
    require_git!();
    let w = world("rp-instead");
    let config = [
        ("receive.denyCurrentBranch", "updateInstead"),
        ("receive.denyNonFastForwards", "false"),
    ];
    let write = |name: &'static str, text: &'static str| {
        move |dir: &Path| std::fs::write(dir.join(name), text).unwrap()
    };
    let clean = w.pair("clean", false, &config);
    clean
        .push(&["new~1:main"], &[(MAIN, true)])
        .push(&["new:main"], &[(MAIN, true)])
        .push(&["-f", "other:main"], &[(MAIN, true)])
        .push(&[":main"], &[(MAIN, false)]);

    w.pair("untracked", false, &config)
        .each(write("zz", "mine\n"))
        .push(&["new:main"], &[(MAIN, true)]);
    w.pair("inway", false, &config)
        .each(write("n", "mine\n"))
        .push(&["new:main"], &[(MAIN, false)]);
    w.pair("unstaged", false, &config)
        .each(write("dir/1", "mine\n"))
        .push(&["new:main"], &[(MAIN, false)]);
    w.pair("staged", false, &config)
        .each(write("dir/1", "mine\n"))
        .run(&["add", "dir/1"])
        .push(
            &["new:main", "new:x"],
            &[(MAIN, false), ("refs/heads/x", true)],
        );
    w.pair("removed", false, &config)
        .each(|dir| std::fs::remove_file(dir.join("dir/1")).unwrap())
        .push(&["new:main"], &[(MAIN, false)]);

    let pair = w.pair("linked", true, &config);
    pair.each(|dir| {
        let to = linked(dir);
        let args = ["worktree", "add", "-q", to.to_str().unwrap(), "side"];
        w.env.git(dir, &args);
    });
    pair.push(&["new:side"], &[(SIDE, true)]);
}

/// Where git leaves the work tree ahead of the branch: it is not to be touched
/// if the push fails after all.
#[test]
fn a_refused_push_leaves_the_work_tree_alone() {
    require_git!();
    let w = world("rp-untouched");
    let pair = w.pair(
        "t",
        false,
        &[("receive.denyCurrentBranch", "updateInstead")],
    );
    let before = pair.state(&pair.pure);
    let (main, new, side) = (w.id("main"), w.id("new"), w.id("v1"));
    let objects = w
        .env
        .git(&w.client, &["rev-list", "--objects", "main..new"]);
    let ids: Vec<&str> = (objects.lines()).map(|l| &l[..40]).collect();
    let pack = pack(&w, &ids);
    let repo = Repository::open(&pair.pure).unwrap();
    for (commands, caps) in [
        // The other ref does not exist.
        (
            &[(&*main, &*new, MAIN), (&*side, &*new, "refs/heads/no")][..],
            "atomic",
        ),
        // The client is behind.
        (&[(&*side, &*new, MAIN)], ""),
    ] {
        let request = request(commands, caps, &pack);
        let report = puregit::server::receive_pack(&repo, &request).unwrap();
        assert!(summary(&report).1.values().all(|ok| !ok));
        assert_eq!(pair.state(&pair.pure), before);
        assert!(!repo.objects().contains(&repo_id(&new)));
    }
}

fn repo_id(hex: &str) -> puregit::ObjectId {
    puregit::ObjectId::from_hex(puregit::HashAlgo::Sha1, hex).unwrap()
}

use puregit::odb::ObjectDatabase;

#[test]
fn deletions_and_forced_pushes() {
    require_git!();
    let w = world("rp-deny");
    let allow = ("receive.denyNonFastForwards", "false");
    w.pair("delete", true, &[])
        .push(
            &[":main", ":side", ":v1"],
            &[(MAIN, false), (SIDE, true), ("refs/tags/v1", true)],
        )
        .run(&["config", "receive.denyDeleteCurrent", "ignore"])
        .push(&[":main"], &[(MAIN, true)]);
    w.pair("nodelete", true, &[("receive.denyDeletes", "true")])
        .push(&[":side", ":v1"], &[(SIDE, false), ("refs/tags/v1", true)]);
    w.pair(
        "deletecur",
        false,
        &[("receive.denyCurrentBranch", "ignore")],
    )
    .push(&[":main"], &[(MAIN, false)]);

    let force = ["-f", "other:main", "other:side", "other:v1"];
    let tag = "refs/tags/v1";
    w.pair("force", true, &[allow])
        .push(&force, &[(MAIN, true), (SIDE, true), (tag, true)]);
    w.pair("noforce", true, &[("receive.denyNonFastForwards", "true")])
        .push(&force, &[(MAIN, false), (SIDE, false), (tag, true)]);

    // Without the setting, puregit is the stricter one.
    let pair = w.pair("default", true, &[]);
    let refused = pair.push_one(&w.client, &pair.pure_url(), &force);
    assert_eq!(
        refused,
        outcome(&[(MAIN, false), (SIDE, false), (tag, true)])
    );

    // Packed refs are deleted for good, others kept as they are.
    w.pair("packed", true, &[])
        .run(&["tag", "-a", "-m", "x", "v2"])
        .run(&["pack-refs", "--all"])
        .push(
            &["new:main", "new:refs/heads/a/b/c"],
            &[(MAIN, true), ("refs/heads/a/b/c", true)],
        )
        .push(&[":side", ":v1"], &[(SIDE, true), (tag, true)])
        .push(&["new:side"], &[(SIDE, true)]);
}

#[test]
fn ref_names() {
    require_git!();
    let w = world("rp-names");
    let pair = w.pair("names", true, &[("core.logAllRefUpdates", "always")]);
    let c1 = w.id("main~2");
    let empty = pack(&w, &[&c1]);
    let create = |names: &[&str], caps: &str| {
        let commands: Vec<_> = names.iter().map(|n| (ZERO, &*c1, *n)).collect();
        let (unpacked, refs) = pair.raw(&commands, caps, &empty);
        assert!(unpacked);
        refs
    };
    for good in [
        "refs/heads/@",
        "refs/heads/a/b",
        "refs/foo/bar",
        "refs/notes/x",
    ] {
        assert!(create(&[good], "")[good], "{good}");
    }
    for bad in [
        "HEAD",
        "FETCH_HEAD",
        "config",
        "../x",
        "heads/x",
        "refs/x",
        "refs/heads",
        "refs/heads/",
        "refs/heads/x..y",
        "refs/heads/x.lock",
        "refs/heads/.x",
        "refs/heads/../../x",
        "refs/heads/x@{y",
        "main-worktree/HEAD",
        // Exists, or has the place of a directory.
        "refs/heads/side",
        "refs/heads/side/x",
        "refs/heads/a",
    ] {
        assert!(!create(&[bad], "")[bad], "{bad}");
    }
    pair.run(&["pack-refs", "--all"]);
    for bad in ["refs/heads/main/x", "refs/heads/a", "refs/heads/a/b"] {
        assert!(!create(&[bad], "")[bad], "{bad}");
    }

    // Git takes this one, though no other worktree would see it.
    let repo = Repository::open(&pair.pure).unwrap();
    let request = request(&[(ZERO, &c1, "refs/bisect/bad")], "", &empty);
    let report = puregit::server::receive_pack(&repo, &request).unwrap();
    assert!(!summary(&report).1["refs/bisect/bad"]);

    // The same ref twice spoils the push.
    let twice = ["refs/heads/t", "refs/heads/t", "refs/heads/u"];
    assert!(create(&twice, "").values().all(|ok| !ok));
    // One bad name spoils an atomic one.
    let one_bad = ["refs/heads/good", "refs/x"];
    assert!(create(&one_bad, "atomic").values().all(|ok| !ok));
    assert!(create(&one_bad, "")["refs/heads/good"]);

    // Deleting `a/b` makes room for `a`, in whatever order they come.
    let commands = [(ZERO, &*c1, "refs/heads/a"), (&*c1, ZERO, "refs/heads/a/b")];
    let (_, refs) = pair.raw(&commands, "", &empty);
    assert!(refs.values().all(|ok| *ok));
}

#[test]
fn values_and_symbolic_refs() {
    require_git!();
    let w = world("rp-values");
    let pair = w.pair("v", true, &[("receive.denyNonFastForwards", "false")]);
    let (c1, c2, c3) = (w.id("main~2"), w.id("main~1"), w.id("main"));
    let blob = w.id("main:f");
    let tree = w.id("main^{tree}");
    let empty = pack(&w, &[&c1]);
    let raw = |commands: &[(&str, &str, &str)]| pair.raw(commands, "", &empty).1;
    let all = |commands: &[(&str, &str, &str)], ok: bool| {
        assert!(raw(commands).values().all(|o| *o == ok), "{commands:?}");
    };
    all(&[(&c1, &c2, MAIN)], false); // not what it is
    all(&[(&c1, ZERO, SIDE)], false);
    all(&[(&c1, &c2, "refs/heads/no")], false);
    all(&[(&c1, ZERO, "refs/heads/no")], false);
    all(&[(ZERO, ZERO, "refs/heads/no")], true);
    all(&[(ZERO, &blob, "refs/heads/blob")], false);
    all(&[(ZERO, &tree, "refs/heads/tree")], false);
    all(
        &[
            (ZERO, &blob, "refs/tags/blob"),
            (ZERO, &tree, "refs/tags/tree"),
        ],
        true,
    );

    let sym = "refs/heads/sym";
    pair.run(&["symbolic-ref", sym, MAIN]);
    all(&[(&c3, &c2, sym)], true);
    all(&[(&c2, &c3, sym), (&c2, &c3, MAIN)], true);
    all(&[(&c3, &c2, sym), (&c3, &c1, MAIN)], false);
    pair.run(&["symbolic-ref", "refs/heads/dangling", "refs/heads/nowhere"]);
    all(&[(ZERO, &c1, "refs/heads/dangling")], true);
}

#[test]
fn incomplete_and_malformed_packs() {
    require_git!();
    let w = world("rp-pack");
    let pair = w.pair("p", true, &[]);
    let (c1, c3, tip) = (w.id("main~2"), w.id("main"), w.id("new"));
    let objects = w
        .env
        .git(&w.client, &["rev-list", "--objects", "main..new"]);
    let ids: Vec<&str> = objects.lines().map(|l| &l[..40]).collect();
    let has = |dir: &Path, id: &str| w.env.try_git(dir, &["cat-file", "-e", id]).status.success();
    let whole = pack(&w, &ids);
    let good = "refs/heads/good";
    for (n, missing) in ids.iter().enumerate() {
        // Git keeps what came with a push that is refused in part, so that the
        // next one might not lack anything.
        let pair = w.pair(&format!("missing{n}"), true, &[]);
        let rest: Vec<&str> = ids.iter().copied().filter(|id| id != missing).collect();
        let (unpacked, refs) = pair.raw(
            &[(&c3, &tip, MAIN), (ZERO, &c1, good)],
            "",
            &pack(&w, &rest),
        );
        assert!(unpacked, "{missing}");
        assert_eq!(refs, outcome(&[(MAIN, false), (good, true)]), "{missing}");
        for id in &ids {
            assert!(!has(&pair.pure, id), "{id} was left behind");
        }
    }

    let mut corrupt = whole.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    for bad in [&corrupt[..], &whole[..whole.len() / 2], &b"nonsense"[..]] {
        let (unpacked, refs) = pair.raw(&[(&c3, &tip, MAIN), (ZERO, &c1, good)], "", bad);
        assert!(!unpacked && refs.values().all(|ok| !ok));
    }
    pair.run(&["config", "receive.maxInputSize", "50"]);
    assert!(!pair.raw(&[(&c3, &tip, MAIN)], "", &whole).0);
    assert!(!has(&pair.pure, &tip));
    pair.run(&["config", "receive.maxInputSize", "1m"]);
    assert!(pair.raw(&[(&c3, &tip, MAIN)], "", &whole).1[MAIN]);
}

#[test]
fn fsck_objects() {
    require_git!();
    let w = world("rp-fsck");
    let blob = w.id("main:f");
    let tree = w.id("main^{tree}");
    let raw_id: Vec<u8> = (0..20)
        .map(|i| u8::from_str_radix(&blob[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    let entry = |head: &str| [head.as_bytes(), b"\0", &raw_id[..]].concat();
    let commit = |tree: &str, author: &str| {
        let who = "A <a@e> 1700000000 +0000";
        let text = format!("tree {tree}\nauthor {author}\ncommitter {who}\n\nm\n");
        write_object(&w, "commit", text.as_bytes())
    };
    let good = "A <a@e> 1700000000 +0000";
    // The commit, the other objects, and whether it is well-formed.
    let mut cases = vec![(commit(&tree, good), vec![], true)];
    for (payload, ok) in [
        (entry("100664 a"), true),
        (entry("0100644 a"), false),
        (entry("120000 .GIT"), false),
        (entry("120000 .gitmodules"), false),
        ([entry("100644 b"), entry("100644 a")].concat(), false),
        ([entry("100644 a"), entry("100644 a")].concat(), false),
    ] {
        let tree = write_object(&w, "tree", &payload);
        cases.push((commit(&tree, good), vec![tree], ok));
    }
    for (text, ok) in [
        (
            "[submodule \"a\"]\n\tpath = a\n\turl = https://example.com/a\n",
            true,
        ),
        (
            "[submodule \"../a\"]\n\tpath = a\n\turl = https://example.com/a\n",
            false,
        ),
        ("[submodule \"a\"]\n\tpath = a\n\turl = -u./x\n", false),
    ] {
        let modules = write_object(&w, "blob", text.as_bytes());
        let id: Vec<u8> = (0..20)
            .map(|i| u8::from_str_radix(&modules[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        let payload = [b"100644 .gitmodules\0", &id[..]].concat();
        let tree = write_object(&w, "tree", &payload);
        cases.push((commit(&tree, good), vec![tree, modules], ok));
    }
    for author in ["A 1700000000 +0000", "A <a@e> 017 +0000", "A <a@e> 17 +00"] {
        cases.push((commit(&tree, author), vec![], false));
    }

    let on = w.pair("on", true, &[("transfer.fsckObjects", "true")]);
    let off = w.pair("off", true, &[]);
    for (n, (tip, others, ok)) in cases.iter().enumerate() {
        let mut ids: Vec<&str> = others.iter().map(String::as_str).collect();
        ids.push(tip);
        let pack = pack(&w, &ids);
        let name = format!("refs/heads/n{n}");
        for (pair, expected) in [(&on, *ok), (&off, true)] {
            // `git fsck` rightly complains afterwards, so no `raw` here.
            let request = request(&[(ZERO, tip, &name)], "", &pack);
            let mut cmd = w.env.cmd(&pair.git);
            cmd.env("GIT_CONFIG_COUNT", "0");
            cmd.args(["receive-pack", "--stateless-rpc", "."]);
            let out = run_with_input(cmd, &request, CMD_TIMEOUT, "git receive-pack");
            let repo = Repository::open(&pair.pure).unwrap();
            let pure = puregit::server::receive_pack(&repo, &request).unwrap();
            let expected = (expected, outcome(&[(&name, expected)]));
            assert_eq!(summary(&out.stdout), expected, "git, case {n}");
            assert_eq!(summary(&pure), expected, "puregit, case {n}");
        }
    }
}

#[test]
fn hidden_refs_and_atomic_pushes() {
    require_git!();
    let w = world("rp-hidden");
    let config = [
        ("receive.hideRefs", "refs/hidden"),
        ("receive.hideRefs", "!refs/hidden/not"),
        ("transfer.hideRefs", "refs/heads/side"),
    ];
    let pair = w.pair("h", true, &config);
    pair.run(&["update-ref", "refs/hidden/x", "main"])
        .run(&["update-ref", "refs/hidden/not", "main"])
        .push(
            &[
                "new:refs/hidden/y",
                "new:refs/hidden/not",
                "new:refs/heads/z",
            ],
            &[
                ("refs/hidden/y", false),
                ("refs/hidden/not", true),
                ("refs/heads/z", true),
            ],
        );
    let c3 = w.id("main");
    let hidden = [(&*c3, ZERO, "refs/hidden/x"), (ZERO, &*c3, SIDE)];
    let (_, refs) = pair.raw(&hidden, "", &pack(&w, &[&c3]));
    assert!(refs.values().all(|ok| !ok));
    let repo = Repository::open(&pair.pure).unwrap();
    let advert = puregit::server::advertise_refs(
        &repo,
        puregit::transport::Service::ReceivePack,
        puregit::server::RECEIVE_PACK_CAPABILITIES,
    )
    .unwrap();
    let advert = String::from_utf8(advert).unwrap();
    assert!(advert.contains("refs/hidden/not") && advert.contains(" atomic "));
    assert!(!advert.contains("refs/hidden/x") && !advert.contains(SIDE));

    let atomic = ["--atomic", "new:x", "new:main"];
    w.pair("atomic", false, &[])
        .push(&atomic, &[("refs/heads/x", false), (MAIN, false)])
        .run(&["checkout", "-q", "--detach"])
        .push(&atomic, &[("refs/heads/x", true), (MAIN, true)]);
    // The client gives up if it is not offered.
    let pair = w.pair("noatomic", true, &[("receive.advertiseAtomic", "false")]);
    assert_eq!(
        pair.push_one(&w.client, &pair.pure_url(), &["new:x"]).len(),
        1
    );
    let mut args = vec!["push"];
    let url = pair.pure_url();
    args.push(&url);
    args.extend(atomic);
    let out = w.env.try_git_env(&w.client, &args, PLAIN);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("atomic"));
}

#[test]
fn reflogs() {
    require_git!();
    let w = world("rp-reflog");
    let refs = [
        "new:main",
        "new:refs/heads/a/b",
        "new:refs/remotes/o/x",
        "new:refs/notes/x",
        "new:refs/tags/x",
        "new:refs/foo/x",
    ];
    let ok: Vec<(&str, bool)> = refs
        .iter()
        .map(|r| match r.strip_prefix("new:").unwrap() {
            "main" => (MAIN, true),
            r => (r, true),
        })
        .collect();
    for bare in [true, false] {
        for value in [None, Some("true"), Some("false"), Some("always")] {
            let name = format!("log-{bare}-{}", value.unwrap_or("unset"));
            let pair = w.pair(&name, bare, &[("receive.denyCurrentBranch", "ignore")]);
            match value {
                Some(v) => pair.run(&["config", "core.logAllRefUpdates", v]),
                None if !bare => pair.run(&["config", "--unset", "core.logAllRefUpdates"]),
                None => &pair,
            };
            pair.push(&refs, &ok)
                // The log goes with the ref, and makes room for another.
                .push(&[":refs/heads/a/b"], &[("refs/heads/a/b", true)])
                .push(&["new:refs/heads/a"], &[("refs/heads/a", true)]);
        }
    }
}

#[test]
fn from_a_shallow_clone() {
    require_git!();
    let w = world("rp-shallow");
    let shallow = w.env.path("shallow");
    let url = format!("file://{}", w.seed.to_str().unwrap().replace('\\', "/"));
    let args = ["clone", "-q", "--depth", "1", &url, "shallow"];
    w.env.git(w.env.root(), &args);
    w.env.write_and_add(&shallow, "q", "q\n");
    w.env.commit_at(&shallow, "q", 20);
    let pair = w.pair("full", true, &[]);
    pair.push_from(&shallow, &["HEAD:main"], &[(MAIN, true)]);
    // Without the history that is cut off there.
    let pair = w.pair("without", true, &[]);
    pair.each(|dir| {
        std::fs::remove_dir_all(dir).unwrap();
        let dir = dir.to_str().unwrap();
        w.env.git(w.env.root(), &["init", "-q", "--bare", dir]);
    });
    pair.push_from(&shallow, &["HEAD:main"], &[(MAIN, false)]);
    pair.run(&["config", "receive.shallowUpdate", "true"]);
    pair.push_from(&shallow, &["HEAD:main"], &[(MAIN, true)]);
    assert_eq!(
        std::fs::read(pair.git.join("shallow")).unwrap(),
        std::fs::read(pair.pure.join("shallow")).unwrap()
    );
    assert!(!pair.pure.join("shallow.lock").exists());
    w.env.write_and_add(&shallow, "another", "follow-up\n");
    w.env.commit_at(&shallow, "again", 21);
    pair.push_from(&shallow, &["HEAD:main"], &[(MAIN, true)]);
}
