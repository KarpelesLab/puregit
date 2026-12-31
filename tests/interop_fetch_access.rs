//! What a fetch may get: **puregit's upload-pack ↔ git's own**.
//!
//! Both are given the same hand-made requests for the same repository, in
//! protocol v0 and v2, in one conversation and stateless as over HTTP, with the
//! settings about hidden refs and about objects asked for by their id. They must
//! advertise the same refs, and give out and refuse the same objects, but for the
//! differences that the docs of `puregit::server` name.
//!
//! The other half is about several processes updating refs at the same time, git
//! being one of them.
//!
//! Skips (with a message) when `git` is not on `PATH`, unless
//! `PUREGIT_REQUIRE_GIT=1`.

#![cfg(feature = "server")]

#[macro_use]
#[path = "interop_git_protocol/support.rs"]
mod support;

use std::io::{Cursor, Read, Write};
use std::path::PathBuf;

use puregit::protocol::pktline::{self, Packet};
use puregit::refs::{Expected, Reference};
use puregit::server::{serve_upload_pack_stream, serve_v2_upload_pack, upload_pack};
use puregit::{ObjectId, Repository};

use support::*;

/// A repository with refs of all kinds, some of them in `refs/hidden/`.
struct World {
    env: GitEnv,
    dir: PathBuf,
}

/// How to talk to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    V0,
    Stateless,
    V2,
}

fn world(tag: &str) -> World {
    let env = GitEnv::new(tag);
    let dir = env.path("repo");
    std::fs::create_dir(&dir).unwrap();
    env.git(&dir, &["init", "-q"]);
    let commit = |name: &str, n| {
        env.write_and_add(&dir, name, &format!("{name}\n"));
        env.commit_at(&dir, name, n)
    };
    commit("a", 1);
    commit("b", 2);
    env.git(&dir, &["tag", "-a", "-m", "x", "v1"]);
    commit("c", 3);
    env.git(&dir, &["checkout", "-q", "-b", "h", "main~2"]);
    commit("h1", 4);
    commit("h2", 5);
    env.git(&dir, &["tag", "-a", "-m", "x", "h"]);
    env.git(&dir, &["update-ref", "refs/hidden/commit", "h~0"]);
    env.git(&dir, &["update-ref", "refs/hidden/tag", "refs/tags/h"]);
    env.git(&dir, &["checkout", "-q", "main"]);
    env.git(&dir, &["branch", "-qD", "h"]);
    env.git(&dir, &["tag", "-d", "h"]);
    World { env, dir }
}

/// Something a server reads its request from and writes the answer to.
struct Pipe(Cursor<Vec<u8>>, Vec<u8>);

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.1.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The lines of an answer up to the pack, for which there is a last line `PACK`.
fn lines(mut answer: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    while !answer.is_empty() {
        if answer.starts_with(b"PACK") {
            out.push("PACK".into());
            break;
        }
        let (packet, n) = pktline::decode(answer).unwrap().unwrap();
        answer = &answer[n..];
        match packet {
            Packet::Data(line) if line.starts_with(b"\x01PACK") => {
                out.push("PACK".into());
                break;
            }
            // Progress.
            Packet::Data(line) if line.starts_with(b"\x02") => {}
            Packet::Data(line) => {
                out.push(String::from_utf8(line).unwrap().trim_end().to_string());
            }
            Packet::Flush => out.push("--".into()),
            _ => {}
        }
    }
    out
}

fn packets(parts: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        match *part {
            "--" => out.extend(b"0000"),
            "##" => out.extend(b"0001"),
            line => out.extend(pktline::encode_data(line.as_bytes()).unwrap()),
        }
    }
    out
}

impl World {
    fn configure(&self, config: &[(&str, &str)]) {
        for section in ["transfer", "uploadpack"] {
            let _ = (self.env).try_git(&self.dir, &["config", "--remove-section", section]);
        }
        for (key, value) in config {
            self.env.git(&self.dir, &["config", "--add", key, value]);
        }
    }

    fn id(&self, rev: &str) -> String {
        self.env.rev_parse(&self.dir, rev)
    }

    /// The answers of git and of puregit.
    fn ask(&self, how: How, request: &[u8]) -> [Vec<String>; 2] {
        let mut cmd = self.env.cmd(&self.dir);
        // Without the settings that the environment otherwise has.
        cmd.env("GIT_CONFIG_COUNT", "0").arg("upload-pack");
        if how != How::V0 {
            cmd.arg("--stateless-rpc");
        }
        if how == How::V2 {
            cmd.env("GIT_PROTOCOL", "version=2");
        }
        cmd.arg(".");
        let git = run_with_input(cmd, request, CMD_TIMEOUT, "git upload-pack").stdout;
        let repo = Repository::open(&self.dir).unwrap();
        let pure = match how {
            How::V0 => {
                let mut pipe = Pipe(Cursor::new(request.to_vec()), Vec::new());
                let _ = serve_upload_pack_stream(&repo, &mut pipe, 0);
                pipe.1
            }
            How::Stateless => upload_pack(&repo, request).unwrap(),
            How::V2 => serve_v2_upload_pack(&repo, request).unwrap(),
        };
        [lines(&git), lines(&pure)]
    }

    /// Whether git and puregit give out the object `id`.
    fn want(&self, how: How, id: &str) -> [bool; 2] {
        let want = format!("want {id}\n");
        let request = match how {
            How::V2 => packets(&["command=fetch\n", "##", &want, "done\n", "--"]),
            _ => packets(&[&want, "--", "done\n"]),
        };
        self.ask(how, &request).map(|answer| {
            let sent = answer.last().unwrap() == "PACK";
            let refused = (answer.iter()).any(|l| l.starts_with("ERR upload-pack: not our ref "));
            assert!(sent != refused, "{how:?} {id}: {answer:?}");
            sent
        })
    }
}

const HIDE: (&str, &str) = ("transfer.hideRefs", "refs/hidden");

#[test]
fn hidden_refs_are_not_advertised() {
    require_git!();
    let w = world("fa-hide");
    let ls_refs = ["command=ls-refs\n", "##", "symrefs\n", "peel\n", "--"];
    let settings: [&[(&str, &str)]; 8] = [
        &[],
        &[HIDE],
        &[("uploadpack.hideRefs", "refs/heads")],
        &[("uploadpack.hideRefs", "refs/tags/v1")],
        &[HIDE, ("uploadpack.hideRefs", "!refs/hidden/tag")],
        &[("uploadpack.hideRefs", "!refs/hidden/tag"), HIDE],
        &[("receive.hideRefs", "refs")],
        &[
            ("uploadpack.hideRefs", "refs"),
            ("uploadpack.hideRefs", "HEAD"),
        ],
    ];
    for config in settings {
        w.configure(config);
        let [git, pure] = w.ask(How::V2, &packets(&ls_refs));
        assert_eq!(git, pure, "v2 {config:?}");
        // The capabilities are not all the same.
        let [git, pure] = w.ask(How::V0, b"0000").map(|mut answer| {
            let first = answer[0].split('\0').next().unwrap().to_string();
            let caps = answer[0].split('\0').nth(1).unwrap().to_string();
            let hides_head = config.contains(&("uploadpack.hideRefs", "HEAD"));
            let symref = (caps.split(' ').find(|c| c.starts_with("symref=")))
                .filter(|_| !hides_head)
                .unwrap_or_default()
                .to_string();
            answer[0] = first;
            answer.push(symref);
            answer
        });
        assert_eq!(git, pure, "v0 {config:?}");
    }

    // Asking for a ref by its name does not help.
    w.configure(&[HIDE, ("uploadpack.allowRefInWant", "true")]);
    for (name, there) in [
        ("refs/heads/main", true),
        ("HEAD", true),
        ("refs/hidden/commit", false),
        ("refs/heads/none", false),
        ("main", false),
    ] {
        let want = format!("want-ref {name}\n");
        let request = packets(&["command=fetch\n", "##", &want, "done\n", "--"]);
        let answers = w.ask(How::V2, &request);
        assert_eq!(answers[0], answers[1], "{name}");
        assert_eq!(answers[1].last().unwrap() == "PACK", there, "{name}");
    }
}

#[test]
fn objects_asked_for_by_id() {
    require_git!();
    let w = world("fa-want");
    // Not in any ref any more.
    w.env.git(&w.dir, &["checkout", "-q", "--detach", "main"]);
    w.env.write_and_add(&w.dir, "lost", "lost\n");
    let lost = w.env.commit_at(&w.dir, "lost", 6);
    w.env.git(&w.dir, &["checkout", "-q", "main"]);
    let at = |rev: &str| w.id(rev);
    let (tip, tag) = (at("main"), at("refs/tags/v1"));
    let (old, old_tree, old_blob) = (at("main~2"), at("main~2^{tree}"), at("main~2:a"));
    let hidden = at("refs/hidden/commit");
    let (hidden_tag, hidden_old) = (at("refs/hidden/tag"), at("refs/hidden/commit~1"));
    let (hidden_blob, lost_blob) = (at("refs/hidden/commit:h1"), at(&format!("{lost}:lost")));
    let missing = "1".repeat(40);

    const TIP: (&str, &str) = ("uploadpack.allowTipSHA1InWant", "true");
    const REACHABLE: (&str, &str) = ("uploadpack.allowReachableSHA1InWant", "true");
    const ANY: (&str, &str) = ("uploadpack.allowAnySHA1InWant", "true");
    const OFF: (&str, &str) = ("uploadpack.allowReachableSHA1InWant", "false");
    let check = |how, expected: &[(&str, [bool; 2])], ctx: &str| {
        for (id, expected) in expected {
            let object = w.env.try_git(&w.dir, &["log", "-1", "--format=%s", id]);
            let subject = String::from_utf8_lossy(&object.stdout).into_owned();
            assert_eq!(w.want(how, id), *expected, "{ctx}, {how:?}: {id} {subject}");
        }
    };
    const YES: [bool; 2] = [true; 2];
    const NO: [bool; 2] = [false; 2];
    // Where puregit differs from git.
    const ONLY_PURE: [bool; 2] = [false, true];
    const ONLY_GIT: [bool; 2] = [true, false];
    let always = [(&*tip, YES), (&*tag, YES), (&*missing, NO)];

    for (config, how) in [
        (vec![HIDE], How::V0),
        (vec![HIDE, OFF], How::V0),
        (vec![HIDE, TIP], How::V0),
        (vec![HIDE], How::Stateless),
        (vec![HIDE, TIP], How::Stateless),
        (vec![HIDE, REACHABLE], How::V0),
        (vec![HIDE, REACHABLE], How::Stateless),
        (vec![HIDE, ANY], How::V0),
        (vec![HIDE, ANY], How::Stateless),
        (vec![HIDE], How::V2),
    ] {
        w.configure(&config);
        let ctx = format!("{config:?}");
        let all = how == How::V2 || config.contains(&ANY);
        let reachable = all || config.contains(&REACHABLE);
        let hidden_too = reachable || config.contains(&TIP);
        let deep = reachable || how == How::Stateless;
        let yes = |b: bool| if b { YES } else { NO };
        check(how, &always, &ctx);
        check(
            how,
            &[(&hidden, yes(hidden_too)), (&hidden_tag, yes(hidden_too))],
            &ctx,
        );
        check(how, &[(&old, yes(deep)), (&lost, yes(all))], &ctx);
        check(how, &[(&hidden_old, yes(deep && hidden_too))], &ctx);
        // For a partial clone.
        let content = match deep {
            true => YES,
            false if config.contains(&OFF) => NO,
            false => ONLY_PURE,
        };
        check(how, &[(&old_tree, content), (&old_blob, content)], &ctx);
        // Git does not look where a blob comes from.
        let blob = |there: bool| match (there, deep) {
            (true, false) => ONLY_PURE,
            (false, true) => ONLY_GIT,
            (there, _) => yes(there),
        };
        check(
            how,
            &[(&hidden_blob, blob(hidden_too)), (&lost_blob, blob(all))],
            &ctx,
        );
    }

    // What the client is told it may ask for.
    for (config, tip, reachable) in [
        (vec![], false, true),
        (vec![OFF], false, false),
        (vec![TIP, OFF], true, false),
        (vec![ANY], true, true),
    ] {
        w.configure(&config);
        let [_, pure] = w.ask(How::V0, b"0000");
        assert_eq!(
            pure[0].contains("allow-tip-sha1-in-want"),
            tip,
            "{config:?}"
        );
        let offered = pure[0].contains("allow-reachable-sha1-in-want");
        assert_eq!(offered, reachable, "{config:?}");
    }
    w.configure(&[("uploadpack.allowAnySHA1InWant", "maybe")]);
    assert!(upload_pack(&Repository::open(&w.dir).unwrap(), b"0000").is_err());
}

/// git processes and puregit adding commits to one branch, each on top of what
/// it finds there. No commit that either reports as added may be missing.
#[test]
fn git_and_puregit_update_a_ref_at_the_same_time() {
    require_git!();
    let w = world("fa-race");
    let branch = "refs/heads/race/x";
    w.env.git(&w.dir, &["update-ref", branch, "main"]);
    let tree = w.id("main^{tree}");
    let with_git = |n: usize| {
        let mut made = Vec::new();
        for i in 0..8 {
            let old = w.id(branch);
            let message = format!("git {n}.{i}");
            let args = ["commit-tree", "-p", &old, "-m", &message, &tree];
            let new = w.env.git(&w.dir, &args);
            let update = w.env.try_git(&w.dir, &["update-ref", branch, &new, &old]);
            made.extend(update.status.success().then_some(new));
            if i % 3 == 0 {
                // Moves it to `packed-refs`, unless somebody is in the way.
                w.env.try_git(&w.dir, &["pack-refs", "--all"]);
            }
        }
        made
    };
    let with_puregit = |n: usize| {
        let repo = Repository::open(&w.dir).unwrap();
        let hex = |id: &str| ObjectId::from_hex(repo.algo(), id).unwrap();
        let mut made = Vec::new();
        for i in 0..40 {
            let old = repo.refs().resolve(branch).unwrap();
            let sig = repo.signature_now();
            let commit = puregit::object::Commit {
                tree: hex(&tree),
                parents: vec![old],
                author: sig.clone(),
                committer: sig,
                extra_headers: Vec::new(),
                message: format!("puregit {n}.{i}\n").into_bytes(),
            };
            let new = repo
                .write_object(puregit::ObjectType::Commit, &commit.serialize())
                .unwrap();
            let value = Reference::Direct(new);
            let done = repo.refs().update_if(branch, &value, &old.into()).is_ok();
            made.extend(done.then(|| new.to_hex()));
            // Deleting another ref rewrites `packed-refs`.
            let other = format!("refs/heads/race/{n}");
            let _ = repo.refs().update_if(&other, &value, &Expected::Missing);
            let _ = repo.refs().delete(&other);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        made
    };
    let made: Vec<String> = std::thread::scope(|scope| {
        let threads = [
            scope.spawn(|| with_git(0)),
            scope.spawn(|| with_git(1)),
            scope.spawn(|| with_puregit(2)),
            scope.spawn(|| with_puregit(3)),
        ];
        (threads.into_iter())
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    let history = w.env.git(&w.dir, &["rev-list", branch, "^main"]);
    let history: Vec<&str> = history.lines().collect();
    assert_eq!(history.len(), made.len());
    assert!(made.iter().all(|id| history.contains(&id.as_str())));
    w.env.fsck(&w.dir, "the race");
}
