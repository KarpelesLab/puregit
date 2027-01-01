//! Wire-protocol interop: **real `git` server ↔ puregit client**.
//!
//! Repositories are served by `git http-backend` (behind a minimal in-test
//! HTTP→CGI shim), by `git daemon`, and by spawned `git upload-pack` /
//! `git receive-pack` processes (the file/"local" pack transport), all on
//! loopback. puregit's client porcelain (`clone`, `fetch_update`,
//! `fetch_negotiated`, `push`, shallow and filtered fetches with promisor
//! backfill) drives them for protocol v0, v1 and (over HTTP) v2, for SHA-1 and
//! SHA-256 repositories, and every result is verified with `git fsck --strict`
//! and exact ref/object-id comparisons against the serving repository.
//!
//! The native git transport drives the daemon cases. The file tests use
//! a small adapter to run Git's own pack programs on local directories.
//!
//! SSH is not exercised: puregit's SSH client needs an SSH server, and neither
//! a hermetic one (puressh's server is not a dependency) nor a local `sshd`
//! is available portably.
//!
//! Skips (with a message) when `git` is not on `PATH`, unless
//! `PUREGIT_REQUIRE_GIT=1`.

#![cfg(all(feature = "client", feature = "std"))]

#[macro_use]
#[path = "interop_git_protocol/support.rs"]
mod support;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use puregit::oid::HashAlgo;
use puregit::protocol::{RefAdvertisement, pktline};
use puregit::transport::{Service, Transport};
use puregit::{ObjectId, Repository, client};

use support::*;

// ---------------------------------------------------------------------------
// Spawned-process transport for the file protocol
// ---------------------------------------------------------------------------

struct Conn {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
}
impl Conn {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.stdin
            .as_mut()
            .ok_or_else(|| std::io::Error::other("stdin closed"))?
            .write_all(bytes)
    }
}
impl Drop for Conn {
    fn drop(&mut self) {
        self.stdin.take();
        if wait_with_deadline(&mut self.child, Duration::from_secs(10)).is_none() {
            eprintln!("note: killed a lingering git pack process");
        }
    }
}

struct StreamTransport<'a> {
    env: &'a GitEnv,
    dir: PathBuf,
    /// Wire protocol version requested (0 or 1).
    version: u8,
    algo: HashAlgo,
    conn: Option<Conn>,
    /// Whether the open connection still owes the server a request.
    pending: bool,
}

impl<'a> StreamTransport<'a> {
    fn new(env: &'a GitEnv, dir: PathBuf, version: u8) -> Self {
        StreamTransport {
            env,
            dir,
            version,
            algo: HashAlgo::Sha1,
            conn: None,
            pending: false,
        }
    }

    fn close(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            if self.pending {
                // Tell an upload-pack we want nothing (a lone flush).
                let _ = conn.write_all(b"0000");
            }
            conn.stdin.take();
            let _ = std::io::copy(&mut conn.stdout, &mut std::io::sink());
        }
        self.pending = false;
    }

    fn connect(&self, service: Service) -> puregit::Result<Conn> {
        let io = |e: std::io::Error| puregit::Error::Io(e.to_string());
        let mut cmd = Command::new("git");
        self.env.apply(&mut cmd);
        cmd.arg(service.name().trim_start_matches("git-"))
            .arg(&self.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if self.version > 0 {
            cmd.env("GIT_PROTOCOL", format!("version={}", self.version));
        }
        let mut child = cmd.spawn().map_err(io)?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        Ok(Conn {
            child,
            stdin,
            stdout,
        })
    }
}

impl Drop for StreamTransport<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

impl Transport for StreamTransport<'_> {
    fn discover(&mut self, service: Service) -> puregit::Result<RefAdvertisement> {
        self.close();
        let mut conn = self.connect(service)?;
        let raw =
            read_until_flush(&mut conn.stdout).map_err(|e| puregit::Error::Io(e.to_string()))?;
        let packets = pktline::decode_all(&raw)?;
        let advert = RefAdvertisement::parse(self.algo, &packets)?;
        self.algo = advert.object_format;
        self.conn = Some(conn);
        self.pending = true;
        Ok(advert)
    }

    fn exchange(&mut self, _service: Service, request: &[u8]) -> puregit::Result<Vec<u8>> {
        let io = |e: std::io::Error| puregit::Error::Io(e.to_string());
        let mut conn = self
            .conn
            .take()
            .ok_or_else(|| puregit::Error::Protocol("exchange before discover".into()))?;
        self.pending = false;
        conn.write_all(request).map_err(io)?;
        conn.stdin.take();
        let mut response = Vec::new();
        conn.stdout.read_to_end(&mut response).map_err(io)?;
        Ok(response)
    }
}

// ---------------------------------------------------------------------------
// servers under test
// ---------------------------------------------------------------------------

/// Which real git server a test drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Http,
    Daemon,
    File,
}

/// A running git server (or none, for the spawned file transport).
// Without the `http` feature the HTTP variant is constructed but never used.
#[cfg_attr(not(feature = "http"), allow(dead_code))]
enum Server {
    Http(GitHttpBackend),
    Daemon(GitDaemon),
    File,
}

impl Server {
    /// Starts the server for `kind`/`version`, or `None` (with a SKIP message)
    /// if this platform's git cannot provide it.
    fn start(env: &GitEnv, kind: Kind, version: u8) -> Option<Server> {
        match kind {
            Kind::Http => {
                if !GitHttpBackend::available(env) {
                    return None;
                }
                // puregit's HTTP client always offers v2; the shim pins the
                // version git sees.
                let proto = match version {
                    0 => ProtocolOverride::Force(String::new()),
                    1 => ProtocolOverride::Force("version=1".into()),
                    _ => ProtocolOverride::PassThrough,
                };
                Some(Server::Http(GitHttpBackend::start(env, env.root(), proto)))
            }
            // Git for Windows' `git daemon` resets these raw connections
            // (WSAECONNRESET, os error 10054) mid-conversation in CI, while
            // the same exchange passes against git daemon on Linux/macOS and
            // against `git upload-pack` / `git http-backend` on Windows, so
            // the puregit side stays covered there.
            Kind::Daemon if cfg!(windows) => {
                eprintln!(
                    "SKIP: real `git daemon` client cases on Windows (Git for Windows' \
                     daemon resets the connection, os error 10054)"
                );
                None
            }
            Kind::Daemon => GitDaemon::start(env, env.root()).map(Server::Daemon),
            Kind::File => Some(Server::File),
        }
    }

    /// A fresh puregit transport to repository `name` (under the env root).
    fn transport<'a>(&self, env: &'a GitEnv, name: &str, version: u8) -> Box<dyn Transport + 'a> {
        match self {
            #[cfg(feature = "http")]
            Server::Http(b) => Box::new(puregit::transport::http::HttpTransport::new(
                b.url(name),
                HashAlgo::Sha1,
            )),
            #[cfg(not(feature = "http"))]
            Server::Http(_) => unreachable!("http tests need the `http` feature"),
            Server::Daemon(d) => Box::new(
                puregit::transport::git::GitTransport::from_url(&d.url(name), HashAlgo::Sha1)
                    .unwrap()
                    .with_version_1(version == 1),
            ),
            Server::File => Box::new(StreamTransport::new(env, env.path(name), version)),
        }
    }
}

/// The protocol versions exercised per transport (puregit's stream client
/// speaks v0/v1; its HTTP client also v2).
fn versions(kind: Kind) -> &'static [u8] {
    match kind {
        Kind::Http => &[0, 1, 2],
        Kind::Daemon | Kind::File => &[0, 1],
    }
}

// ---------------------------------------------------------------------------
// verification helpers
// ---------------------------------------------------------------------------

fn remote_branches(env: &GitEnv, clone: &Path) -> BTreeMap<String, String> {
    env.refs(clone, Some("refs/remotes/origin/"))
        .into_iter()
        .filter(|(k, _)| k != "refs/remotes/origin/HEAD")
        .map(|(k, v)| (k.replacen("refs/remotes/origin/", "refs/heads/", 1), v))
        .collect()
}

fn hex(id: &ObjectId) -> String {
    id.to_hex()
}

/// Asserts a puregit clone mirrors `bare` exactly and is fsck-clean.
fn assert_clone_matches(env: &GitEnv, bare: &Path, clone: &Path, algo: &str, ctx: &str) {
    assert_eq!(
        env.git(clone, &["rev-parse", "--show-object-format"]),
        algo,
        "{ctx}: object format"
    );
    assert_eq!(
        remote_branches(env, clone),
        env.refs(bare, Some("refs/heads/")),
        "{ctx}: remote-tracking branches"
    );
    assert_eq!(
        env.refs(clone, Some("refs/tags/")),
        env.refs(bare, Some("refs/tags/")),
        "{ctx}: tags"
    );
    assert_eq!(
        env.git(clone, &["symbolic-ref", "HEAD"]),
        "refs/heads/main",
        "{ctx}: HEAD branch"
    );
    assert_eq!(
        env.rev_parse(clone, "HEAD"),
        env.rev_parse(bare, "HEAD"),
        "{ctx}: HEAD commit"
    );
    assert_eq!(
        env.git(clone, &["status", "--porcelain"]),
        "",
        "{ctx}: work tree / index not clean after clone"
    );
    env.fsck(clone, ctx);
}

/// The `(algo, version)` matrix for `kind`.
fn matrix(env: &GitEnv, kind: Kind) -> Vec<(&'static str, u8)> {
    let mut out = Vec::new();
    for algo in algos(env) {
        for &v in versions(kind) {
            out.push((algo, v));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// scenarios
// ---------------------------------------------------------------------------

/// clone, fetch (incremental, with prune), and — over stateless HTTP — the
/// multi-round negotiated fetch.
fn scenario_clone_fetch(kind: Kind) {
    require_git!();
    let env = GitEnv::new(&format!("cli-clone-{kind:?}"));
    for (algo, v) in matrix(&env, kind) {
        let Some(server) = Server::start(&env, kind, v) else {
            return;
        };
        let ctx = format!("{kind:?} {algo} v{v}");
        let name = format!("c-{algo}-v{v}.git");
        let mut fx = make_fixture(&env, &name, algo, 20);

        let dest = env.path(&format!("c-{algo}-v{v}-clone"));
        let mut t = server.transport(&env, &name, v);
        let repo = client::clone(&dest, &mut *t)
            .unwrap_or_else(|e| panic!("{ctx}: puregit clone failed: {e}"));
        assert_eq!(repo.algo().name(), algo, "{ctx}: clone hash algorithm");
        drop(repo);
        assert_clone_matches(&env, &fx.bare, &dest, algo, &format!("{ctx} clone"));

        // Incremental fetch, plus a branch deleted on the server (pruned).
        let tip = advance_main(&env, &mut fx, 3);
        env.git(&fx.bare, &["branch", "-D", "feature"]);
        let mut repo = Repository::open(&dest).unwrap();
        let mut t = server.transport(&env, &name, v);
        let got = client::fetch_update(&mut repo, &mut *t, "origin", true)
            .unwrap_or_else(|e| panic!("{ctx}: puregit fetch failed: {e}"));
        assert!(got > 0, "{ctx}: fetch received nothing");
        drop(repo);
        assert_eq!(
            env.rev_parse(&dest, "refs/remotes/origin/main"),
            tip,
            "{ctx}: fetched tip"
        );
        assert_eq!(
            remote_branches(&env, &dest),
            env.refs(&fx.bare, Some("refs/heads/")),
            "{ctx}: refs after fetch --prune"
        );
        env.fsck(&dest, &format!("{ctx} fetch"));

        // A no-op fetch transfers nothing and changes nothing.
        let mut repo = Repository::open(&dest).unwrap();
        let mut t = server.transport(&env, &name, v);
        let got = client::fetch_update(&mut repo, &mut *t, "origin", false).unwrap();
        assert_eq!(got, 0, "{ctx}: up-to-date fetch received objects");
        drop(repo);

        // Multi-round negotiation (stateless request/response shape — HTTP).
        if kind == Kind::Http {
            local_commits(
                &env,
                &dest,
                "refs/heads/local",
                "refs/heads/main^0",
                40,
                900,
            );
            let tip = advance_main(&env, &mut fx, 2);
            let mut repo = Repository::open(&dest).unwrap();
            let mut t = server.transport(&env, &name, v);
            let out = client::fetch_negotiated(&mut repo, &mut *t)
                .unwrap_or_else(|e| panic!("{ctx}: negotiated fetch failed: {e}"));
            assert!(
                out.received_objects > 0,
                "{ctx}: negotiated fetch got nothing"
            );
            let main = out
                .refs
                .iter()
                .find(|r| r.name == "refs/heads/main")
                .expect("main advertised");
            assert_eq!(hex(&main.id), tip, "{ctx}: negotiated advertisement");
            assert!(repo.objects_contains(&main.id), "{ctx}: tip not fetched");
            repo.refs()
                .update(
                    "refs/remotes/origin/main",
                    &puregit::refs::Reference::Direct(main.id),
                )
                .unwrap();
            drop(repo);
            env.fsck(&dest, &format!("{ctx} negotiated fetch"));
        }
        env.fsck(&fx.bare, &format!("{ctx} server"));
    }
}

trait ContainsExt {
    fn objects_contains(&self, id: &ObjectId) -> bool;
}

impl ContainsExt for Repository {
    fn objects_contains(&self, id: &ObjectId) -> bool {
        use puregit::odb::ObjectDatabase;
        self.objects().contains(id)
    }
}

/// push: fast-forward, create a branch, and non-fast-forward rejection.
fn scenario_push(kind: Kind) {
    require_git!();
    let env = GitEnv::new(&format!("cli-push-{kind:?}"));
    for (algo, v) in matrix(&env, kind) {
        let Some(server) = Server::start(&env, kind, v) else {
            return;
        };
        let ctx = format!("{kind:?} {algo} v{v}");
        let name = format!("p-{algo}-v{v}.git");
        let fx = make_fixture(&env, &name, algo, 5);
        let dest = env.path(&format!("p-{algo}-v{v}-clone"));
        // Start from a git-made clone so the push is puregit's alone.
        env.git(
            env.root(),
            &["clone", "-q", &file_url(&fx.bare), dest.to_str().unwrap()],
        );

        // Fast-forward main with new objects, including a modified big blob.
        for i in 0..3 {
            env.write_and_add(
                &dest,
                "docs/big.txt",
                &format!("{}\nedit {i}\n", "z".repeat(4000)),
            );
            env.write_and_add(&dest, &format!("new/{i}.txt"), &format!("new {i}\n"));
            env.commit_at(&dest, &format!("local {i}"), 300 + i);
        }
        let push = |local: &str, remote: &str| {
            let repo = Repository::open(&dest).unwrap();
            let mut t = server.transport(&env, &name, v);
            client::push(&repo, &mut *t, local, remote)
                .unwrap_or_else(|e| panic!("{ctx}: puregit push {local}:{remote} failed: {e}"))
        };
        let report = push("refs/heads/main", "refs/heads/main");
        assert!(report.is_ok(), "{ctx}: ff push rejected: {report:?}");
        assert_eq!(
            env.rev_parse(&fx.bare, "refs/heads/main"),
            env.rev_parse(&dest, "HEAD"),
            "{ctx}: server main after push"
        );
        env.fsck(&fx.bare, &format!("{ctx} after ff push"));

        // Create a new branch with a separate list of push-option packets.
        env.git(
            &fx.bare,
            &["config", "receive.advertisePushOptions", "true"],
        );
        let report = {
            let repo = Repository::open(&dest).unwrap();
            let mut t = server.transport(&env, &name, v);
            let ad = t.discover(Service::ReceivePack).unwrap();
            client::push_with_options(
                &repo,
                &mut *t,
                &ad,
                vec![puregit::protocol::RefUpdateCommand {
                    name: "refs/heads/pg-branch".into(),
                    old: ObjectId::zero(repo.algo()),
                    new: repo.head_id().unwrap(),
                }],
                false,
                &["ci.skip".into(), "message=a b".into()],
            )
            .unwrap()
        };
        assert!(report.is_ok(), "{ctx}: create push rejected: {report:?}");
        assert_eq!(
            env.rev_parse(&fx.bare, "refs/heads/pg-branch"),
            env.rev_parse(&dest, "HEAD"),
            "{ctx}: created branch"
        );

        // Pushing what the server already has is a no-op success.
        let report = push("refs/heads/main", "refs/heads/main");
        assert!(report.is_ok(), "{ctx}: up-to-date push: {report:?}");

        // Non-fast-forward: git's receive-pack refuses it; nothing moves.
        let before = env.rev_parse(&fx.bare, "refs/heads/main");
        env.git(&dest, &["checkout", "-q", "-b", "diverged", "HEAD~2"]);
        env.write_and_add(&dest, "diverged.txt", "diverged\n");
        env.commit_at(&dest, "diverged", 400);
        env.git(&fx.bare, &["config", "receive.denyNonFastForwards", "true"]);
        let report = push("refs/heads/diverged", "refs/heads/main");
        assert!(!report.is_ok(), "{ctx}: non-ff push accepted: {report:?}");
        assert!(report.unpack.is_ok(), "{ctx}: unpack failed: {report:?}");
        assert_eq!(report.refs.len(), 1, "{ctx}: {report:?}");
        assert!(report.refs[0].result.is_err(), "{ctx}: {report:?}");
        assert_eq!(
            env.rev_parse(&fx.bare, "refs/heads/main"),
            before,
            "{ctx}: ref moved"
        );
        env.fsck(&fx.bare, &format!("{ctx} after pushes"));
    }
}

/// Shallow clone and deepen, compared against git fetching the same refs at
/// the same depth over `file://`.
fn scenario_shallow(kind: Kind) {
    require_git!();
    let env = GitEnv::new(&format!("cli-shallow-{kind:?}"));
    for (algo, v) in matrix(&env, kind) {
        let Some(server) = Server::start(&env, kind, v) else {
            return;
        };
        let ctx = format!("{kind:?} {algo} v{v}");
        let name = format!("s-{algo}-v{v}.git");
        let fx = make_fixture(&env, &name, algo, 10);

        let ours = env.path(&format!("s-{algo}-v{v}-pg"));
        let mut t = server.transport(&env, &name, v);
        let repo = client::clone_with_depth(&ours, &mut *t, Some(1))
            .unwrap_or_else(|e| panic!("{ctx}: shallow clone failed: {e}"));
        drop(repo);

        // git, asked for the very same refs at the same depth.
        let theirs = env.path(&format!("s-{algo}-v{v}-git"));
        let fmt = format!("--object-format={algo}");
        env.git(env.root(), &["init", "-q", &fmt, theirs.to_str().unwrap()]);
        let fetch_oracle = |depth: &str| {
            env.git(
                &theirs,
                &[
                    "fetch",
                    "-q",
                    "--no-tags",
                    depth,
                    &file_url(&fx.bare),
                    "+refs/heads/*:refs/remotes/origin/*",
                    "+refs/tags/*:refs/tags/*",
                ],
            );
        };
        fetch_oracle("--depth=1");
        let compare = |step: &str| {
            let sf = |r: &Path| {
                let mut v: Vec<String> = std::fs::read_to_string(r.join(".git/shallow"))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect();
                v.sort();
                v
            };
            assert_eq!(sf(&ours), sf(&theirs), "{ctx} {step}: shallow boundary");
            assert!(!sf(&ours).is_empty(), "{ctx} {step}: not shallow");
            let commits = |r: &Path| {
                let mut v: Vec<String> = env
                    .git(r, &["rev-list", "--all"])
                    .lines()
                    .map(str::to_string)
                    .collect();
                v.sort();
                v
            };
            assert_eq!(commits(&ours), commits(&theirs), "{ctx} {step}: commits");
            assert_eq!(
                env.refs(&ours, Some("refs/remotes/")),
                env.refs(&theirs, Some("refs/remotes/")),
                "{ctx} {step}: refs"
            );
            env.fsck(&ours, &format!("{ctx} {step}"));
        };
        compare("depth 1");

        let mut repo = Repository::open(&ours).unwrap();
        let mut t = server.transport(&env, &name, v);
        client::fetch_with_depth(&mut repo, &mut *t, Some(3))
            .unwrap_or_else(|e| panic!("{ctx}: deepen failed: {e}"));
        drop(repo);
        fetch_oracle("--depth=3");
        compare("deepen to 3");
    }
}

/// Partial clone (`blob:none`, `tree:0`) and the promisor backfill that
/// materializes a work tree.
fn scenario_partial(kind: Kind) {
    require_git!();
    let env = GitEnv::new(&format!("cli-partial-{kind:?}"));
    for (algo, v) in matrix(&env, kind) {
        let Some(server) = Server::start(&env, kind, v) else {
            return;
        };
        let name = format!("f-{algo}-v{v}.git");
        let fx = make_fixture(&env, &name, algo, 6);
        let hash = if algo == "sha256" {
            HashAlgo::Sha256
        } else {
            HashAlgo::Sha1
        };
        for filter in ["blob:none", "tree:0"] {
            let ctx = format!("{kind:?} {algo} v{v} {filter}");
            let dest = env.path(&format!("f-{algo}-v{v}-{}", filter.replace(':', "-")));
            let mut repo = Repository::init_with(&dest, hash).unwrap();
            let mut t = server.transport(&env, &name, v);
            client::fetch_with_filter(&mut repo, &mut *t, Some(filter.to_string()))
                .unwrap_or_else(|e| panic!("{ctx}: filtered fetch failed: {e}"));
            let main_hex = env.rev_parse(&fx.bare, "refs/heads/main");
            let main = ObjectId::from_hex(hash, &main_hex).unwrap();
            assert!(repo.objects_contains(&main), "{ctx}: commit missing");
            let tree_hex = env.rev_parse(&fx.bare, "refs/heads/main^{tree}");
            let tree = ObjectId::from_hex(hash, &tree_hex).unwrap();
            let blob_hex = env.rev_parse(&fx.bare, "refs/heads/main:README.md");
            let blob = ObjectId::from_hex(hash, &blob_hex).unwrap();
            assert!(
                !repo.objects_contains(&blob),
                "{ctx}: filter ignored (blob sent)"
            );
            if filter == "tree:0" {
                assert!(
                    !repo.objects_contains(&tree),
                    "{ctx}: filter ignored (tree sent)"
                );
            }

            // Backfill + checkout into a separate directory.
            let work = env.path(&format!("f-{algo}-v{v}-{}-wt", filter.replace(':', "-")));
            let mut t = server.transport(&env, &name, v);
            client::checkout_tree(&mut repo, &mut *t, &tree, &work)
                .unwrap_or_else(|e| panic!("{ctx}: promisor checkout failed: {e}"));
            for line in env.git(&fx.bare, &["ls-tree", "-r", "main"]).lines() {
                let (meta, path) = line.split_once('\t').unwrap();
                let oid = meta.split_whitespace().nth(2).unwrap();
                let id = ObjectId::from_hex(hash, oid).unwrap();
                assert!(repo.objects_contains(&id), "{ctx}: {path} not backfilled");
                let on_disk = std::fs::read(work.join(path)).unwrap();
                let want = env.git(&fx.bare, &["cat-file", "blob", oid]);
                assert_eq!(
                    String::from_utf8_lossy(&on_disk).trim_end(),
                    want,
                    "{ctx}: {path} content"
                );
            }
            // Every object the main tree reaches is now present and valid.
            repo.refs()
                .update("refs/heads/main", &puregit::refs::Reference::Direct(main))
                .unwrap();
            drop(repo);
            let listing = env.git(&dest, &["ls-tree", "-r", "-t", "main"]);
            assert_eq!(
                listing,
                env.git(&fx.bare, &["ls-tree", "-r", "-t", "main"]),
                "{ctx}: backfilled tree listing"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(feature = "http")]
#[test]
fn http_clone_fetch() {
    scenario_clone_fetch(Kind::Http);
}

#[cfg(feature = "http")]
#[test]
fn http_push() {
    scenario_push(Kind::Http);
}

#[cfg(feature = "http")]
#[test]
fn http_shallow() {
    scenario_shallow(Kind::Http);
}

#[cfg(feature = "http")]
#[test]
fn http_partial_clone() {
    scenario_partial(Kind::Http);
}

#[test]
fn daemon_clone_fetch() {
    scenario_clone_fetch(Kind::Daemon);
}

#[test]
fn daemon_push() {
    scenario_push(Kind::Daemon);
}

#[test]
fn daemon_shallow() {
    scenario_shallow(Kind::Daemon);
}

#[test]
fn daemon_partial_clone() {
    scenario_partial(Kind::Daemon);
}

#[test]
fn file_clone_fetch() {
    scenario_clone_fetch(Kind::File);
}

#[test]
fn file_push() {
    scenario_push(Kind::File);
}

#[test]
fn file_shallow() {
    scenario_shallow(Kind::File);
}

#[test]
fn file_partial_clone() {
    scenario_partial(Kind::File);
}

#[cfg(feature = "http")]
#[test]
fn cli_follows_tags_in_selected_history() {
    require_git!();
    let env = GitEnv::new("cli-http-tags");
    for (algo, version) in matrix(&env, Kind::Http) {
        let Some(Server::Http(server)) = Server::start(&env, Kind::Http, version) else {
            return;
        };
        let name = format!("t-{algo}-v{version}.git");
        let mut fx = make_fixture(&env, &name, algo, 10);
        env.git(
            &fx.bare,
            &["tag", "-a", "unrelated", "-m", "other", "feature"],
        );
        let url = server.url(&name);
        let dest = env.path(&format!("checkout-{algo}-{version}"));
        let run = |d: &Path, args: &[&str]| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_puregit"));
            env.apply(&mut cmd);
            cmd.current_dir(d).args(args);
            let out = run_with_timeout(cmd, Duration::from_secs(30), "puregit HTTP");
            assert!(
                out.status.success(),
                "{algo} v{version} {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        let args = ["ls-remote", "--symref", &url];
        let reference = env.git(env.root(), &args);
        assert_eq!(run(env.root(), &args).trim(), reference.trim());
        run(
            env.root(),
            &[
                "clone",
                "-q",
                "--single-branch",
                &url,
                dest.to_str().unwrap(),
            ],
        );
        assert_eq!(env.git(&dest, &["tag", "--list"]).trim(), "v-light\nv1.0");
        advance_main(&env, &mut fx, 4);
        env.git(&fx.bare, &["tag", "-a", "release", "-m", "new", "main~2"]);
        env.git(
            &fx.bare,
            &["tag", "-a", "retroactive", "-m", "old", "main~7"],
        );
        run(&dest, &["fetch", "-q"]);
        assert_eq!(
            env.git(&dest, &["tag", "--list"]).trim(),
            "release\nretroactive\nv-light\nv1.0"
        );
        for tag in ["release", "retroactive", "v-light", "v1.0"] {
            assert_eq!(env.rev_parse(&dest, tag), env.rev_parse(&fx.bare, tag));
        }
        env.fsck(&dest, "CLI auto-followed tags");
    }
}

#[cfg(feature = "http")]
#[test]
fn http_stream_starts_before_last_chunk() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/repo", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut head).unwrap(), 0);
        }
        assert!(head.starts_with("POST /repo/git-upload-pack HTTP/1.1"));
        let mut request = [0; 4];
        reader.read_exact(&mut request).unwrap();
        assert_eq!(&request, b"0000");
        socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nPACK\r\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        socket.write_all(b"4\r\ntail\r\n0\r\n\r\n").unwrap();
    });
    let mut transport = puregit::transport::http::HttpTransport::new(url, HashAlgo::Sha1);
    let mut stream = transport.upload_pack_stream(b"0000").unwrap().unwrap();
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix).unwrap();
    assert_eq!(&prefix, b"PACK");
    tx.send(()).unwrap();
    let mut tail = Vec::new();
    stream.read_to_end(&mut tail).unwrap();
    assert_eq!(tail, b"tail");
    server.join().unwrap();
}

#[cfg(feature = "http")]
#[test]
fn replay_large_http_push_after_challenge() {
    use puregit::transport::http::HttpTransport;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/repo", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut head).unwrap(), 0);
            }
            assert!(head.starts_with("POST /repo/git-receive-pack HTTP/1.1"));
            let lower = head.to_ascii_lowercase();
            assert!(lower.contains("content-length: 2097156\r\n"));
            assert_eq!(lower.contains("authorization: basic "), attempt == 1);
            let mut buf = [0; 8192];
            reader.read_exact(&mut buf[..4]).unwrap();
            assert_eq!(&buf[..4], b"0000");
            for n in 0..=255u8 {
                reader.read_exact(&mut buf).unwrap();
                assert!(buf.iter().all(|&b| b == n));
            }
            if attempt == 0 {
                socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"push\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            } else {
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n0000",
                    )
                    .unwrap();
            }
        }
    });
    let mut config = puregit::config::Config::default();
    config.set("http", None, "postBuffer", "64k");
    let mut transport = HttpTransport::new(url, HashAlgo::Sha1)
        .with_config(&config, None)
        .unwrap()
        .with_credential_callback(|_| Some(("test".into(), "example".into())));
    let mut builds = 0;
    let response = transport
        .push_pack(b"0000".to_vec(), &mut |out| {
            builds += 1;
            for n in 0..=255u8 {
                out.write_all(&[n; 8192])?;
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(response, b"0000");
    assert_eq!(builds, 1);
    server.join().unwrap();
}

#[test]
fn stage_all_offloaded_packs_before_installing_any() {
    use puregit::{
        ObjectType,
        odb::ObjectDatabase,
        pack::PackWriter,
        protocol::{AdvertisedRef, v2},
    };
    struct Offloads {
        wire: Vec<u8>,
        downloads: BTreeMap<String, Vec<u8>>,
    }
    impl Transport for Offloads {
        fn discover(&mut self, _: Service) -> puregit::Result<RefAdvertisement> {
            unreachable!()
        }
        fn exchange(&mut self, _: Service, _: &[u8]) -> puregit::Result<Vec<u8>> {
            panic!("unexpected buffered fetch")
        }
        fn upload_pack_stream(&mut self, _: &[u8]) -> puregit::Result<Option<Box<dyn Read>>> {
            Ok(Some(Box::new(std::io::Cursor::new(std::mem::take(
                &mut self.wire,
            )))))
        }
        fn packfile_uri_stream(&mut self, uri: &str) -> puregit::Result<Box<dyn Read>> {
            Ok(Box::new(std::io::Cursor::new(
                self.downloads.remove(uri).unwrap(),
            )))
        }
    }
    for algo in [HashAlgo::Sha1, HashAlgo::Sha256] {
        let tmp = TempDir::new("offload");
        let mut repo = Repository::init_with(tmp.path(), algo).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set("fetch", None, "unpackLimit", "0");
        repo.write_config(&cfg).unwrap();
        let blob = |data: &[u8]| {
            let mut w = PackWriter::new(algo);
            let id = w.add(ObjectType::Blob, data);
            (id, w.finish().unwrap())
        };
        let (a, first) = blob(b"base");
        let (b, second) = blob(b"other");
        let (c, inline) = blob(b"inline");
        let digest =
            ObjectId::from_bytes(algo, &puregit::hash::hash_bytes(algo, &second.pack)).unwrap();
        for valid in [false, true] {
            let expected = if valid { digest } else { first.hash };
            let uris = vec![
                (first.hash.to_hex(), "https://cdn.example/first".to_owned()),
                (expected.to_hex(), "https://cdn.example/second".to_owned()),
            ];
            let mut transport = Offloads {
                wire: v2::encode_fetch_sections(None, &[], &[], &[], &uris, &inline.pack).unwrap(),
                downloads: BTreeMap::from([
                    (uris[0].1.clone(), first.pack.clone()),
                    (uris[1].1.clone(), second.pack.clone()),
                ]),
            };
            let ad = RefAdvertisement {
                refs: vec![AdvertisedRef {
                    name: "refs/tags/data".into(),
                    id: c,
                }],
                object_format: algo,
                capabilities: Default::default(),
                peeled: Default::default(),
            };
            let result = client::fetch_advertised(&mut repo, &mut transport, ad, None, None);
            if valid {
                assert_eq!(result.unwrap().received_objects, 3);
            } else {
                assert!(result.unwrap_err().to_string().contains("hash mismatch"));
                assert_eq!(
                    std::fs::read_dir(repo.git_path("objects/pack"))
                        .unwrap()
                        .count(),
                    0
                );
            }
            for id in [a, b, c] {
                assert_eq!(repo.objects().contains(&id), valid);
            }
        }
    }
}

#[test]
fn push_from_a_shallow_sender_to_git() {
    require_git!();
    let env = GitEnv::new("cli-shallow-send");
    for algo in algos(&env) {
        let source = make_fixture(&env, &format!("upstream-{algo}.git"), algo, 7);
        let local = env.path(&format!("client-{algo}"));
        env.git(
            env.root(),
            &[
                "clone",
                "-q",
                "--depth=2",
                &file_url(&source.bare),
                local.to_str().unwrap(),
            ],
        );
        let dest = env.path(&format!("remote-{algo}.git"));
        env.git(
            env.root(),
            &[
                "init",
                "--bare",
                "-q",
                &format!("--object-format={algo}"),
                dest.to_str().unwrap(),
            ],
        );
        let repo = Repository::open(&local).unwrap();
        let send = || {
            client::push(
                &repo,
                &mut StreamTransport::new(&env, dest.clone(), 0),
                "refs/heads/main",
                "refs/heads/main",
            )
            .unwrap()
        };
        assert!(!send().is_ok());
        assert!(!dest.join("shallow").exists());
        env.git(&dest, &["config", "receive.shallowUpdate", "true"]);
        assert!(send().is_ok());
        assert_eq!(
            repo.shallow().unwrap(),
            Repository::open(&dest).unwrap().shallow().unwrap()
        );
        env.fsck(&dest, "shallow target");
    }
}

#[test]
#[cfg(feature = "http")]
fn v2_clone_discovers_same_origin_bundles_only_when_enabled() {
    require_git!();
    let env = GitEnv::new("v2-bundle-uri");
    if !GitHttpBackend::available(&env) {
        return;
    }
    let fx = make_fixture(&env, "source.git", "sha1", 9);
    env.git(&fx.bare, &["bundle", "create", "../seed.bundle", "main"]);
    for (key, value) in [
        ("uploadpack.advertiseBundleURIs", "true"),
        ("bundle.version", "1"),
        ("bundle.mode", "all"),
        ("bundle.offsite.uri", "file:///unavailable"),
        ("bundle.seed.uri", "/seed.bundle"),
    ] {
        env.git(&fx.bare, &["config", key, value]);
    }
    let caps = env.git_env(
        &fx.bare,
        &["upload-pack", "--stateless-rpc", "--advertise-refs", "."],
        &[("GIT_PROTOCOL", "version=2")],
    );
    if !caps.contains("bundle-uri") {
        return;
    }
    let server = GitHttpBackend::start(&env, env.root(), ProtocolOverride::PassThrough);
    for (dest, option, enabled) in [
        ("normal", "transfer.bundleURI=false", false),
        ("seeded", "transfer.bundleURI=true", true),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_puregit"));
        env.apply(&mut cmd);
        cmd.current_dir(env.root()).args([
            "-c",
            option,
            "clone",
            "-q",
            &server.url("source.git"),
            dest,
        ]);
        let out = run_with_timeout(cmd, Duration::from_secs(30), "v2 bundle clone");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let dir = env.path(dest);
        let refs = env.refs(&dir, Some("refs/bundles"));
        assert_eq!(
            refs.contains_key("refs/bundles/heads/main"),
            enabled,
            "{refs:?}, {:?}",
            server.log()
        );
        assert_eq!(
            env.git(&dir, &["rev-parse", "HEAD"]),
            env.git(&fx.bare, &["rev-parse", "HEAD"])
        );
        env.git(&dir, &["fsck", "--strict"]);
    }
    assert_eq!(
        server
            .log()
            .iter()
            .filter(|line| line.contains("/seed.bundle"))
            .count(),
        1
    );
}
