//! Borrowed objects, alternate history and maintenance against git.
#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;
use support::{Ctx, Tool, assert_same, write};

#[test]
fn borrowed_history_survives_maintenance() {
    let Some(c) = Ctx::new("borrowed") else {
        return;
    };
    let src = c.fixture();
    c.git_ok(src, &["repack", "-ad"]);
    let main = c.dir("borrower");
    let mid = c.dir("mid");
    c.git_init(&main, &[]);
    c.git_init(&mid, &[]);
    let file = ".git/objects/info/alternates";
    write(&main, file, "../../../mid/.git/objects\n");
    write(
        &mid,
        file,
        "../../../borrower/.git/objects\n../../../fixture/.git/objects\n",
    );
    let head = c.git_ok(src, &["rev-parse", "HEAD"]);
    c.git_ok(&main, &["update-ref", "HEAD", head.trim()]);
    c.same(&main, &main, &["log", "--oneline"]);
    c.same(&main, &main, &["cat-file", "-p", &head[..8]]);
    c.pure_ok(&main, &["fsck"]);
    c.pure_ok(&main, &["prune"]);
    c.pure_ok(&main, &["gc"]);
    assert_eq!(
        std::fs::read_dir(main.join(".git/objects/pack"))
            .unwrap()
            .count(),
        0
    );
    c.same(&main, &main, &["cat-file", "-p", "HEAD:a.txt"]);
    c.fsck_clean(src);
}

#[test]
fn environment_alternates_are_relative_to_cwd_and_may_be_quoted() {
    let Some(c) = Ctx::new("env-alt") else { return };
    let dir = c.dir("main");
    c.git_init(&dir, &[]);
    let sep = if cfg!(windows) { ';' } else { ':' };
    let src = c.copy(&format!("some{sep}where"));
    let id = c.git_ok(&src, &["rev-parse", "HEAD"]);
    let path = format!("missing{sep}\"../some{sep}where/.git/objects\"");
    let args = ["cat-file", "-p", id.trim()];
    let run = |tool| {
        c.run_full(
            tool,
            &dir,
            &args,
            None,
            &[("GIT_ALTERNATE_OBJECT_DIRECTORIES", &path)],
        )
    };
    let git = run(Tool::Git);
    assert!(git.ok(), "{}", git.err());
    assert_same(&args, &git, &run(Tool::Pure));
    assert!(!c.pure(&dir, &args).ok());
}

#[test]
fn alternate_depth_limit() {
    let Some(c) = Ctx::new("depth") else { return };
    let main = c.dir("0");
    c.git_init(&main, &[]);
    for i in 1..=7 {
        let alt = c.dir(&i.to_string());
        std::fs::create_dir_all(alt.join("info")).unwrap();
        let prev = if i == 1 {
            main.join(".git/objects")
        } else {
            c.root().join((i - 1).to_string())
        };
        write(&prev, "info/alternates", &format!("{}\n", alt.display()));
        if i >= 6 {
            let id = c
                .run_full(
                    Tool::Git,
                    &main,
                    &["hash-object", "-w", "--stdin"],
                    Some(&[i]),
                    &[("GIT_OBJECT_DIRECTORY", alt.to_str().unwrap())],
                )
                .out();
            let args = ["cat-file", "-t", id.trim()];
            let (g, p) = c.both(&main, &main, &args);
            assert_eq!(g.ok(), i == 6);
            assert_eq!((g.code, g.stdout), (p.code, p.stdout));
        }
    }
}

#[test]
fn replacements_and_grafts() {
    let Some(c) = Ctx::new("replace") else { return };
    let (g, p) = c.pair("replaced");
    for args in [
        &["replace", "HEAD", "v1"][..],
        &["replace", "-l"],
        &["replace", "--format=medium"],
        &["replace", "--format=long"],
        &["replace", "HEAD", "v1"],
        &["log", "--oneline"],
        &["cat-file", "-p", "HEAD"],
        &["merge-base", "--is-ancestor", "feature", "HEAD"],
        &["--no-replace-objects", "log", "--oneline"],
        &["replace", "-f", "HEAD", "feature"],
        &["log", "--oneline"],
    ] {
        c.same_err(&g, &p, args);
    }
    for dir in [&g, &p] {
        c.git_ok(dir, &["pack-refs", "--all"]);
    }
    c.same(&g, &p, &["log", "--oneline"]);
    for flag in ["0", "1"] {
        let run = |tool, path| {
            c.run_full(
                tool,
                path,
                &["log", "--oneline"],
                None,
                &[("GIT_NO_REPLACE_OBJECTS", flag)],
            )
        };
        assert_same(&["log"], &run(Tool::Git, &g), &run(Tool::Pure, &p));
    }
    for args in [
        &["config", "core.useReplaceRefs", "false"][..],
        &["log", "--oneline"],
        &["config", "core.useReplaceRefs", "true"],
        &["replace", "-d", "HEAD"],
        &["replace", "--graft", "HEAD", "v1"],
        &["log", "--oneline"],
        &["replace", "--format=medium"],
        &["merge-base", "--is-ancestor", "feature", "HEAD"],
        &["replace", "-d", "HEAD"],
    ] {
        c.same(&g, &p, args);
    }
    let head = c.git_ok(&g, &["rev-parse", "HEAD"]);
    for dir in [&g, &p] {
        write(dir, ".git/info/grafts", &head);
    }
    c.same(&g, &p, &["log", "--oneline"]);
    c.same(&g, &p, &["merge-base", "--is-ancestor", "v1", "HEAD"]);
    c.same(&g, &p, &["cat-file", "-p", "HEAD"]);
}

#[test]
fn replacement_does_not_change_pack_contents_or_mask_a_missing_object() {
    let Some(c) = Ctx::new("raw-objects") else {
        return;
    };
    let p = c.copy("objects");
    let id = c.git_ok(&p, &["rev-parse", "HEAD:a.txt"]);
    let id = id.trim();
    c.pure_ok(&p, &["replace", id, "HEAD:dir/b.txt"]);
    c.same(&p, &p, &["cat-file", "-p", id]);
    let path = p.join(".git/objects").join(&id[..2]).join(&id[2..]);
    let backup = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(!c.pure(&p, &["fsck"]).ok());
    assert!(!c.pure(&p, &["prune"]).ok());
    std::fs::write(&path, backup).unwrap();
    c.pure_ok(&p, &["gc"]);
    c.fsck_clean(&p);
    c.same(&p, &p, &["--no-replace-objects", "cat-file", "-p", id]);
}

#[test]
fn git_v1_pack_index() {
    let Some(c) = Ctx::new("idx-v1") else { return };
    let p = c.copy("packed");
    c.git_ok(&p, &["-c", "pack.indexVersion=1", "repack", "-ad"]);
    let path = std::fs::read_dir(p.join(".git/objects/pack"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|v| v == "idx"))
        .unwrap();
    assert_ne!(&std::fs::read(&path).unwrap()[..4], b"\xfftOc");
    c.same(&p, &p, &["log", "--oneline"]);
    c.same(&p, &p, &["cat-file", "-p", "HEAD:dir/sub/c.txt"]);
    c.same(&p, &p, &["verify-pack", path.to_str().unwrap()]);
    c.pure_ok(&p, &["fsck"]);
}

#[test]
fn fetch_pack_threshold_and_corruption() {
    use puregit::{Repository, odb::ObjectDatabase};
    let Some(c) = Ctx::new("retain") else { return };
    let src = c.fixture();
    let id = c.git_ok(src, &["rev-parse", "HEAD"]);
    let pack = c.git(
        src,
        &["pack-objects", "--all", "--stdout", "--delta-base-offset"],
    );
    assert!(pack.ok(), "{}", pack.err());
    let count = u32::from_be_bytes(pack.stdout[8..12].try_into().unwrap());
    for (limit, kept) in [(count, true), (count + 1, false)] {
        let p = c.dir(&limit.to_string());
        c.git_init(&p, &[]);
        c.git_ok(&p, &["config", "fetch.unpackLimit", &limit.to_string()]);
        let mut repo = Repository::open(&p).unwrap();
        let mut bad = pack.stdout.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(repo.ingest_fetch(&bad).is_err());
        assert_eq!(repo.objects().pack_count(), 0);
        assert!(repo.loose_object_ids().unwrap().is_empty());
        let ids = repo.ingest_fetch(&pack.stdout).unwrap();
        assert_eq!(ids.len(), count as usize);
        assert_eq!(repo.objects().pack_count(), usize::from(kept));
        assert_eq!(repo.loose_object_ids().unwrap().is_empty(), kept);
        assert!(ids.iter().all(|id| repo.objects().contains(id)));
        c.git_ok(&p, &["update-ref", "HEAD", id.trim()]);
        c.same(&p, &p, &["log", "--oneline"]);
        c.fsck_clean(&p);
        if kept {
            let path = std::fs::read_dir(p.join(".git/objects/pack"))
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|v| v == "pack"))
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), pack.stdout);
            c.git_ok(&p, &["verify-pack", path.to_str().unwrap()]);
        }
    }
}

#[test]
fn index_and_write_packs_interoperate() {
    let Some(c) = Ctx::new("index-pack") else {
        return;
    };
    let src = c.fixture();
    let (g, p) = (c.dir("g"), c.dir("p"));
    c.git_init(&g, &[]);
    c.git_init(&p, &[]);
    for tool in [Tool::Pure, Tool::Git] {
        let out = c.run_full(
            tool,
            src,
            &["pack-objects", "--stdout", "--revs"],
            Some(b"HEAD\n"),
            &[],
        );
        assert!(out.ok(), "{}", out.err());
        let (a, b) = c.both_stdin(&g, &p, &["index-pack", "--stdin"], &out.stdout);
        assert!(a.ok(), "{}", a.err());
        assert_same(&["index-pack"], &a, &b);
        let stem = format!(
            ".git/objects/pack/pack-{}",
            a.out().split_ascii_whitespace().last().unwrap()
        );
        let idx = format!("{stem}.idx");
        assert_eq!(
            std::fs::read(g.join(&idx)).unwrap(),
            std::fs::read(p.join(&idx)).unwrap()
        );
        c.git_ok(&p, &["verify-pack", &idx]);
        c.same(&g, &p, &["index-pack", &format!("{stem}.pack")]);
    }
}

#[test]
fn tree_replacement_cycles_are_detected_on_the_active_path() {
    let Some(c) = Ctx::new("cycle") else { return };
    let p = c.copy("tree");
    let root = c.git_ok(&p, &["rev-parse", "HEAD^{tree}"]);
    let subtree = c.git_ok(&p, &["rev-parse", "HEAD:dir"]);
    c.git_ok(&p, &["replace", subtree.trim(), root.trim()]);
    let result = c.pure(&p, &["ls-tree", "-r", "HEAD"]);
    assert!(!result.ok());
    assert!(result.err().contains("cyclic tree"), "{}", result.err());
    let args = ["--no-replace-objects", "ls-tree", "-r", "HEAD"];
    assert_same(&args, &c.git(&p, &args), &c.pure(&p, &args));
    let index = std::fs::read(p.join(".git/index")).unwrap();
    assert!(!c.pure(&p, &["read-tree", "HEAD"]).ok());
    assert_eq!(std::fs::read(p.join(".git/index")).unwrap(), index);
}

#[test]
fn sibling_paths_can_share_a_subtree() {
    let Some(c) = Ctx::new("siblings") else {
        return;
    };
    let p = c.copy("siblings");
    let subtree = c.git_ok(&p, &["rev-parse", "HEAD:dir"]);
    let tree = format!(
        "040000 tree {}\tone\n040000 tree {}\ttwo\n",
        subtree.trim(),
        subtree.trim()
    );
    let result = c.run_full(Tool::Git, &p, &["mktree"], Some(tree.as_bytes()), &[]);
    assert!(result.ok());
    let id = result.out();
    let args = ["ls-tree", "-r", id.trim()];
    assert_same(&args, &c.git(&p, &args), &c.pure(&p, &args));
}

#[test]
fn random_reads_from_a_large_git_pack() {
    use puregit::{Repository, object::ObjectType, odb::ObjectDatabase};
    let Some(c) = Ctx::new("diskpack") else {
        return;
    };
    let p = c.copy("packed");
    let mut seed = 1u32;
    let mut content: Vec<u8> = (0..600_000)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let mut versions = Vec::new();
    for i in 0..4 {
        content[100_000 * i] ^= 42;
        std::fs::write(p.join("data.bin"), &content).unwrap();
        c.git_ok(&p, &["add", "data.bin"]);
        c.git_ok(&p, &["commit", "-qm", "data"]);
        let id = c.git_ok(&p, &["rev-parse", "HEAD:data.bin"]);
        versions.push((id, content.clone()));
    }
    c.git_ok(&p, &["repack", "-adf"]);
    let repo = Repository::open(&p).unwrap();
    assert_eq!(repo.objects().pack_count(), 1);
    for i in [1, 3, 0, 2, 3] {
        let (id, want) = &versions[i];
        let id = puregit::ObjectId::from_hex(repo.algo(), id.trim()).unwrap();
        let (ty, bytes) = repo.objects().read(&id).unwrap();
        assert_eq!(ty, ObjectType::Blob);
        assert!(bytes == *want);
        let stream = repo.objects().open_stream(&id).unwrap();
        let mut copy = Vec::new();
        stream.copy_to(&mut copy).unwrap();
        assert!(copy == *want);
    }
    c.same(&p, &p, &["log", "--oneline"]);
    c.same(&p, &p, &["cat-file", "-s", "HEAD~2:data.bin"]);
}

#[test]
fn streaming_index_completes_thin_packs_and_cleans_up_errors() {
    use puregit::{Repository, object::ObjectType, odb::ObjectDatabase, pack::PackWriter};
    let Some(c) = Ctx::new("stream-thin") else {
        return;
    };
    for format in ["sha1", "sha256"] {
        let p = c.dir(format);
        c.git_init(&p, &[&format!("--object-format={format}")]);
        let repo = Repository::open(&p).unwrap();
        let mut w = PackWriter::new(repo.algo());
        let mut targets = Vec::new();
        for step in [3, 7] {
            let mut base: Vec<u8> = (0..6000u32)
                .map(|i| i.wrapping_mul(2246822519).rotate_left(step) as u8)
                .collect();
            repo.write_object(ObjectType::Blob, &base).unwrap();
            w.add_external_base(ObjectType::Blob, &base);
            base[200] ^= 0x7f;
            targets.push((w.add(ObjectType::Blob, &base), base));
        }
        let thin = w.finish().unwrap().pack;
        let packdir = repo.git_path("objects/pack");
        assert!(repo.index_pack_stream(&thin[..], false).is_err());
        assert!(
            repo.index_pack_stream(&thin[..thin.len() - 1], true)
                .is_err()
        );
        let mut trailing = thin.clone();
        trailing.push(1);
        assert!(repo.index_pack_stream(&trailing[..], true).is_err());
        let mut broken = thin.clone();
        *broken.last_mut().unwrap() ^= 0x80;
        assert!(repo.index_pack_stream(&broken[..], true).is_err());
        assert_eq!(std::fs::read_dir(&packdir).unwrap().count(), 0);
        let id = repo.index_pack_stream(&thin[..], true).unwrap();
        let path = packdir.join(format!("pack-{id}.idx"));
        c.git_ok(&p, &["verify-pack", path.to_str().unwrap()]);
        assert_eq!(std::fs::read_dir(&packdir).unwrap().count(), 2);
        for (id, data) in targets {
            assert_eq!(repo.objects().read(&id).unwrap().1, data);
            c.same(&p, &p, &["cat-file", "-s", &id.to_hex()]);
        }
    }
}

#[test]
fn cat_file_batch_formats_commands_and_physical_objects() {
    let Some(c) = Ctx::new("cat-batch") else {
        return;
    };
    let d = c.copy("query");
    let query = |args: &[&str], data: &[u8]| {
        let (git, pure) = c.both_stdin(&d, &d, args, data);
        // Git before 2.41 has no -Z and older versions recognize
        // --filter only as an abbreviation of --filters.
        if (git.code == 129 && git.err().contains("unknown") && args.contains(&"-Z"))
            || git.err_line() == "error: option `filters' takes no value"
            || git.err().contains("bad cat-file format: %(objectmode)")
            || git.err_line() == "fatal: unknown format element: objectmode"
        {
            return;
        }
        assert_same(args, &git, &pure);
        if git.err_line() == "fatal: unknown format element: unknown" {
            assert_eq!(pure.err_line(), "fatal: bad cat-file format: %(unknown)");
        } else if !git.ok() {
            assert_eq!(git.err_line(), pure.err_line());
        }
    };
    query(
        &[
            "cat-file",
            "--batch-check=%(objectname):%(rest) %% %(objecttype)",
        ],
        b"HEAD  a b\nHEAD:a.txt\t\tc\nnotthere extra\nHEAD\r\n",
    );
    query(
        &["cat-file", "--batch-check=%(objectmode) %(objectname)"],
        b"HEAD\nHEAD:a.txt\n:a.txt\nHEAD:\n",
    );
    query(
        &["cat-file", "--batch-command"],
        b"info HEAD\ncontents HEAD:a.txt\ninfo missing\n",
    );
    query(
        &[
            "cat-file",
            "--batch-command=%(objecttype) %(rest)",
            "--buffer",
        ],
        b"info HEAD x\ncontents HEAD:a.txt y\nflush\nflush\ninfo missing z\ninfo HEAD\n",
    );
    query(
        &["cat-file", "--batch", "-Z"],
        b"HEAD:a.txt\0no\nsuch\0HEAD\0",
    );
    query(&["cat-file", "--batch-check", "-z"], b"HEAD:a.txt\0HEAD\0");
    query(
        &["cat-file", "--batch-command", "--buffer", "-Z"],
        b"info HEAD\0contents HEAD:a.txt\0flush\0",
    );
    for filter in [
        "--filter=blob:none",
        "--filter=blob:limit=5",
        "--filter=object:type=blob",
    ] {
        query(
            &["cat-file", "--batch-check", filter],
            b"HEAD\nHEAD:a.txt\nno\n",
        );
    }
    for data in [
        "flush\n",
        "info\n",
        "xyz\n",
        "info HEAD\nflush x\n",
        "\n",
        " info HEAD\n",
    ] {
        query(&["cat-file", "--batch-command"], data.as_bytes());
    }
    query(&["cat-file", "--batch-check=%(unknown)"], b"");
    c.git_ok(&d, &["repack", "-ad"]);
    c.run_full(
        Tool::Git,
        &d,
        &["hash-object", "-w", "--stdin"],
        Some(b"extra"),
        &[],
    );
    c.git_ok(&d, &["replace", "HEAD", "HEAD^"]);
    for mode in ["--batch-check", "--batch", "--batch-check=%(objectname)"] {
        c.same(&d, &d, &["cat-file", mode, "--batch-all-objects"]);
    }
}

#[test]
fn cat_file_replies_before_eof() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;
    let Some(c) = Ctx::new("cat-interactive") else {
        return;
    };
    for (mode, request) in [
        (&["--batch-check=%(objecttype)"][..], "HEAD\n"),
        (
            &["--batch-command=%(objecttype)", "--buffer"],
            "info HEAD\nflush\n",
        ),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_puregit"))
            .current_dir(c.fixture())
            .env("HOME", c.root())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("cat-file")
            .args(mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (send, recv) = mpsc::channel();
        let mut pipe = BufReader::new(child.stdout.take().unwrap());
        let worker = std::thread::spawn(move || {
            let mut line = String::new();
            pipe.read_line(&mut line).unwrap();
            send.send(line).unwrap();
        });
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(request.as_bytes())
            .unwrap();
        let result = recv.recv_timeout(Duration::from_secs(10));
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        worker.join().unwrap();
        assert_eq!(result.unwrap(), "commit\n");
    }
}

#[test]
fn hash_multiple_unfiltered_blobs() {
    let Some(c) = Ctx::new("hash-stream") else {
        return;
    };
    let d = c.dir("large");
    c.git_init(&d, &[]);
    std::fs::write(d.join(".gitattributes"), "*.txt text\n").unwrap();
    std::fs::write(d.join("a.txt"), b"line\r\n".repeat(27000)).unwrap();
    std::fs::write(d.join("b"), [0; 17]).unwrap();
    for args in [
        &["hash-object", "--no-filters", "a.txt", "b", "a.txt"][..],
        &["hash-object", "a.txt", "b"],
        &["hash-object", "--no-filters", "-w", "a.txt", "b"],
    ] {
        c.same(&d, &d, args);
    }
}

#[test]
fn object_streams_check_loose_and_packed_content() {
    use puregit::{ObjectId, Repository, object::ObjectType, odb::ObjectDatabase};
    let Some(c) = Ctx::new("object-stream") else {
        return;
    };
    for format in ["sha1", "sha256"] {
        let p = c.dir(format);
        c.git_init(&p, &[&format!("--object-format={format}")]);
        let bytes = b"binary\0\xff\n".repeat(160_000);
        std::fs::write(p.join("blob"), &bytes).unwrap();
        c.git_ok(&p, &["add", "blob"]);
        c.git_ok(&p, &["commit", "-qm", "stream"]);
        let name = c.git_ok(&p, &["rev-parse", "HEAD:blob"]);
        for packed in [false, true] {
            if packed {
                c.git_ok(&p, &["repack", "-adf"]);
                c.git_ok(&p, &["prune-packed"]);
            }
            let repo = Repository::open(&p).unwrap();
            let id = ObjectId::from_hex(repo.algo(), name.trim()).unwrap();
            let open = || repo.objects().open_stream(&id).unwrap();
            let mut copied = Vec::new();
            let stream = open();
            assert_eq!(stream.id(), id);
            assert_eq!(stream.object_type(), ObjectType::Blob);
            assert_eq!(stream.size(), bytes.len());
            assert!(open().read_if_small(bytes.len() - 1).unwrap().is_none());
            stream.copy_to(&mut copied).unwrap();
            assert!(copied == bytes);
            for option in ["-s", "-t", "-p", "blob"] {
                c.same(&p, &p, &["cat-file", option, "HEAD:blob"]);
            }
            let args = &["cat-file", "--batch"];
            let (git, pure) = c.both_stdin(&p, &p, args, b"HEAD:blob\nHEAD\n");
            assert_same(args, &git, &pure);
        }
        // A valid zlib stream stored under the wrong name must fail
        // even if it declares the right type and size.
        let name = name.trim();
        let loose = format!(".git/objects/{}/{}", &name[..2], &name[2..]);
        let parent = p.join(&loose).parent().unwrap().to_owned();
        std::fs::create_dir_all(parent).unwrap();
        let repo = Repository::open(&p).unwrap();
        let id = ObjectId::from_hex(repo.algo(), name).unwrap();
        for raw in [
            &b"blob 3\0bad"[..],
            b"blob 2\0bad",
            b"blob 4\0bad",
            b"blob 0",
            b"blob 8\0",
        ] {
            std::fs::write(p.join(&loose), puregit::compress::deflate(raw).unwrap()).unwrap();
            assert!(
                repo.objects()
                    .open_stream(&id)
                    .and_then(|s| s.copy_to(std::io::sink()))
                    .is_err()
            );
        }
    }
}

#[test]
fn large_pack_entries_stream_in_both_directions() {
    use puregit::{ObjectId, Repository, pack::stream_pack};
    let Some(c) = Ctx::new("stream-pack-big") else {
        return;
    };
    for format in ["sha1", "sha256"] {
        let src = c.dir(&format!("{format}-src"));
        let g = c.dir(&format!("{format}-g"));
        let p = c.dir(&format!("{format}-p"));
        for path in [&src, &g, &p] {
            c.git_init(path, &[&format!("--object-format={format}")]);
        }
        // More than one MiB uncompressed and enough data to exercise
        // several compressed writes. A second version can use a delta.
        let mut seed = 1u32;
        let mut body: Vec<_> = (0..1_200_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        for i in [0, 100_000] {
            body[i] ^= 7;
            std::fs::write(src.join("data.bin"), &body).unwrap();
            c.git_ok(&src, &["add", "data.bin"]);
            c.git_ok(&src, &["commit", "-qm", "large"]);
        }
        let repo = Repository::open(&src).unwrap();
        let name = c.git_ok(&src, &["rev-parse", "HEAD:data.bin"]);
        let id = ObjectId::from_hex(repo.algo(), name.trim()).unwrap();
        let mut calls = 0;
        let err = stream_pack(repo.objects(), &[id].into(), [], |chunk| {
            if chunk.len() > 32 {
                calls += 1;
                return Err(puregit::Error::Io("cancel upload".into()));
            }
            Ok(())
        });
        assert!(matches!(err, Err(puregit::Error::Io(msg)) if msg == "cancel upload"));
        assert_eq!(calls, 1);
        for tool in [Tool::Git, Tool::Pure] {
            let out = c.run_full(
                tool,
                &src,
                &["pack-objects", "--stdout", "--revs"],
                Some(b"HEAD\n"),
                &[],
            );
            assert!(out.ok(), "{}", out.err());
            let args = &["index-pack", "--stdin"];
            let (git, pure) = c.both_stdin(&g, &p, args, &out.stdout);
            assert!(git.ok(), "{}", git.err());
            assert_same(args, &git, &pure);
            let idx = format!(
                ".git/objects/pack/pack-{}.idx",
                git.out().split_ascii_whitespace().last().unwrap()
            );
            assert_eq!(
                std::fs::read(g.join(&idx)).unwrap(),
                std::fs::read(p.join(&idx)).unwrap()
            );
            c.git_ok(&p, &["verify-pack", &idx]);
            let contents = c.pure(&p, &["cat-file", "blob", name.trim()]);
            assert!(contents.ok() && contents.stdout == body);
        }
    }
}

#[test]
fn streaming_writes_publish_only_complete_objects() {
    use puregit::{Repository, lfs::Pointer};
    let Some(c) = Ctx::new("staged-stream") else {
        return;
    };
    for format in ["sha1", "sha256"] {
        let dir = c.dir(format);
        c.git_init(&dir, &[&format!("--object-format={format}")]);
        let repo = Repository::open(&dir).unwrap();
        let large = b"binary\0data\r\n".repeat(28_000);
        for size in [large.len() - 1, large.len() + 1] {
            assert!(
                repo.write_blob_stream(size as u64, large.as_slice())
                    .is_err()
            );
            assert!(
                repo.write_lfs_stream(size as u64, large.as_slice())
                    .is_err()
            );
        }
        assert!(repo.loose_object_ids().unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(dir.join(".git/lfs/objects"))
                .unwrap()
                .count(),
            0
        );
        let pointer = Pointer::for_content(&large);
        std::fs::write(dir.join("plain"), &large).unwrap();
        std::fs::write(dir.join("file.bin"), &large).unwrap();
        write(&dir, ".gitattributes", "*.bin filter=lfs -text\n");
        let want = c.git_ok(&dir, &["hash-object", "--no-filters", "plain"]);
        c.pure_ok(&dir, &["add", "--intent-to-add", "plain", "file.bin"]);
        assert!(!repo.lfs_store().contains(&pointer.oid));
        c.pure_ok(&dir, &["add", "plain", "file.bin"]);
        assert_eq!(c.git_ok(&dir, &["rev-parse", ":plain"]), want);
        assert_eq!(
            c.git(&dir, &["cat-file", "blob", ":file.bin"]).stdout,
            pointer.serialize()
        );
        assert!(c.git(&dir, &["cat-file", "blob", ":plain"]).stdout == large);
        assert!(repo.lfs_store().read(&pointer.oid).unwrap() == large);
        assert_eq!(
            c.pure_ok(&dir, &["hash-object", "--no-filters", "-w", "plain"]),
            want
        );
        c.pure_ok(&dir, &["add", "--renormalize", "plain", "file.bin"]);
        c.git_ok(&dir, &["fsck", "--no-reflogs"]);
        for folder in ["objects", "lfs/objects"] {
            assert!(
                std::fs::read_dir(dir.join(".git").join(folder))
                    .unwrap()
                    .all(|e| !e.unwrap().file_name().to_string_lossy().starts_with("tmp_"))
            );
        }
    }
}
