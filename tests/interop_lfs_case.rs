//! Interop for what decides how a file is treated: Git LFS pointers (when is a
//! file one already, which ones does `lfs pull` expand), `core.ignoreCase` in
//! ignore and attribute matching, and the layers of configuration.
//!
//! Everything goes through the `puregit` binary, so that each case has its own
//! environment and no configuration file of the machine is ever read.
//!
//! Skipped when `git` is not on `PATH` (a failure if `PUREGIT_REQUIRE_GIT=1`);
//! comparisons with the real `git lfs` also need that installed.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};

use support::{Ctx, Tool};

const OID: &str = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
const VERSION: &str = "version https://git-lfs.github.com/spec/v1";

fn write(dir: &Path, name: &str, content: impl AsRef<[u8]>) {
    let file = dir.join(name);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content).unwrap();
}

/// A path as text usable in a configuration file.
fn text(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}

/// A repository with `*.bin` under Git LFS. Without `git lfs` real git has no
/// filter to run, and `false` is returned with it.
fn lfs_repo(ctx: &Ctx, name: &str) -> (PathBuf, bool) {
    let dir = ctx.dir(name);
    ctx.git_init(&dir, &[]);
    write(&dir, ".gitattributes", "*.bin filter=lfs -text\n");
    let have = ctx.git(&dir, &["lfs", "version"]).ok();
    if have {
        ctx.git_ok(&dir, &["lfs", "install", "--local", "--skip-repo"]);
    } else {
        eprintln!("`git lfs` not found: not comparing with it");
    }
    (dir, have)
}

/// `add` leaves alone exactly the files `git lfs clean` takes for pointers.
#[test]
fn add_passes_the_same_pointers_through() {
    let Some(ctx) = Ctx::new("lfs-pointers") else {
        return;
    };
    let (dir, have_lfs) = lfs_repo(&ctx, "r");
    let good = format!("{VERSION}\noid sha256:{OID}\nsize 12345\n");
    let ext = |lines: &str| format!("{VERSION}\n{lines}oid sha256:{OID}\nsize 12\n");
    let padded = |n: usize| format!("{good}{}", "\n".repeat(n - good.len()));
    let with_size = |size: &str| format!("{VERSION}\noid sha256:{OID}\nsize {size}\n");
    // Whether each is recorded as it is.
    let cases = [
        (true, good.clone()),
        (true, String::new()),
        (true, good.trim_end().to_string()),
        (true, good.replace('\n', "\r\n")),
        (true, good.replace('\n', "\n\n")),
        (true, format!("\n \t{good}\u{b}\u{c}\u{a0}")),
        (false, good.replace('\n', "\n \n")),
        (true, padded(1023)),
        (false, padded(1024)),
        (false, padded(1025)),
        (true, ext(&format!("ext-0-foo sha256:{OID}\n"))),
        (
            true,
            ext(&format!("ext-1-b-$ sha256:{OID}\next-0-a sha256:{OID}\n")),
        ),
        (
            false,
            ext(&format!("ext-0-b sha256:{OID}\next-0-a sha256:{OID}\n")),
        ),
        (false, ext(&format!("ext-10-a sha256:{OID}\n"))),
        (false, ext(&format!("ext-0- sha256:{OID}\n"))),
        (false, ext("ext-0-a sha256:12\n")),
        (false, ext("foo bar\n")),
        (true, format!("ext-0-a sha256:{OID}\n{good}")),
        (
            true,
            good.replace("size", &format!("ext-0-a sha256:{OID}\nsize")),
        ),
        (false, format!("{good}ext-0-a sha256:{OID}\n")),
        (false, format!("{good}foo bar\n")),
        (false, format!("{VERSION}\nsize 1\noid sha256:{OID}\n")),
        (false, format!("{VERSION}\noid sha256:{OID}\n")),
        (false, good.replace("sha256:", "")),
        (false, good.replace("sha256", "sha512")),
        (false, good.replace(OID, &OID.to_uppercase())),
        (
            true,
            good.replace(VERSION, "version http://git-media.io/v/2"),
        ),
        (
            true,
            good.replace(VERSION, "version https://hawser.github.com/spec/v1"),
        ),
        (false, good.replace("spec/v1", "spec/v2")),
        (false, good.replace("spec/v1", "spec/v1 ")),
        (false, good.replace("https:", "http:")),
        (true, with_size("0")),
        (true, with_size("+5")),
        (true, with_size("005")),
        (true, with_size("9223372036854775807")),
        (false, with_size("9223372036854775808")),
        (false, with_size("-1")),
        (false, with_size(" 1")),
        (false, "just some content\n".to_string()),
    ];
    let mut args = vec!["add".to_string()];
    for (i, (_, content)) in cases.iter().enumerate() {
        write(&dir, &format!("{i:02}.bin"), content);
        args.push(format!("{i:02}.bin"));
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    ctx.pure_ok(&dir, &args);
    let ours = ctx.git_ok(&dir, &["ls-files", "-s", "*.bin"]);
    for (line, (i, (as_is, content))) in ours.lines().zip(cases.iter().enumerate()) {
        let id = line.split(' ').nth(1).unwrap();
        let blob = ctx.git(&dir, &["cat-file", "blob", id]).stdout;
        assert_eq!(blob == content.as_bytes(), *as_is, "case {i}: {content:?}");
    }
    // Nothing that is a pointer went into the store either, so what does not
    // match the attributes or the index is not reported.
    let status = ctx.pure_ok(&dir, &["status", "--porcelain"]);
    assert!(
        status
            .lines()
            .all(|l| l.starts_with("A  ") || l.starts_with("??")),
        "{status}"
    );

    if have_lfs {
        std::fs::remove_file(dir.join(".git").join("index")).unwrap();
        ctx.git_ok(&dir, &args);
        assert_eq!(ctx.git_ok(&dir, &["ls-files", "-s", "*.bin"]), ours);
    }
}

/// Only tracked files that still are the committed pointer are expanded, with
/// their mode kept and the index refreshed.
#[test]
#[cfg(feature = "http")]
fn pull_expands_what_the_attributes_cover() {
    let Some(ctx) = Ctx::new("lfs-pull") else {
        return;
    };
    let (dir, have_lfs) = lfs_repo(&ctx, "r");
    ctx.git_ok(
        &dir,
        &["config", "remote.origin.url", "http://127.0.0.1:1/r"],
    );
    if !have_lfs {
        // Enough of a filter for git to compare `a.bin` and `x.bin` with.
        ctx.git_ok(&dir, &["config", "filter.lfs.clean", "cat .git/pointer"]);
    }
    // Puts the object into the local store: nothing needs downloading.
    write(&dir, "a.bin", "some large content\n");
    ctx.pure_ok(&dir, &["add", "a.bin", ".gitattributes"]);
    let pointer = ctx.git_ok(&dir, &["cat-file", "blob", ":a.bin"]);
    write(&dir, ".git/pointer", &pointer);
    for name in ["a.bin", "x.bin", "doc.txt", "changed.bin"] {
        write(&dir, name, &pointer);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dir.join("x.bin"), mode).unwrap();
    }
    ctx.pure_ok(&dir, &["add", "a.bin", "x.bin", "doc.txt", "changed.bin"]);
    assert_eq!(ctx.git_ok(&dir, &["cat-file", "blob", ":a.bin"]), pointer);
    let other = format!("{VERSION}\noid sha256:{OID}\nsize 5\n");
    write(&dir, "changed.bin", &other);

    ctx.pure_ok(&dir, &["lfs", "pull"]);
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    assert_eq!(read("a.bin"), "some large content\n");
    assert_eq!(read("x.bin"), "some large content\n");
    assert_eq!(read("doc.txt"), pointer);
    assert_eq!(read("changed.bin"), other);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |n: &str| std::fs::metadata(dir.join(n)).unwrap().permissions().mode();
        assert_eq!((mode("a.bin") & 0o111, mode("x.bin") & 0o111), (0, 0o111));
    }
    // To git a file whose size is not the recorded one is modified, whatever
    // the filter makes of it.
    for tool in [Tool::Git, Tool::Pure] {
        let out = ctx.run(tool, &dir, &["status", "--porcelain"]);
        assert_eq!(
            out.out(),
            "A  .gitattributes\nA  a.bin\nAM changed.bin\nA  doc.txt\nA  x.bin\n",
            "{tool:?}: {}",
            out.err()
        );
    }
}

/// A moved Git LFS file added with `add -N` is a rename.
#[test]
fn status_pairs_a_moved_lfs_file() {
    let Some(ctx) = Ctx::new("lfs-rename") else {
        return;
    };
    let (dir, have_lfs) = lfs_repo(&ctx, "r");
    write(&dir, "a.bin", "some large content\n".repeat(20));
    ctx.pure_ok(&dir, &["add", ".gitattributes", "a.bin"]);
    ctx.pure_ok(&dir, &["commit", "-q", "-m", "one"]);
    std::fs::rename(dir.join("a.bin"), dir.join("b.bin")).unwrap();
    ctx.git_ok(&dir, &["add", "-N", "b.bin"]);
    let ours = ctx.pure_ok(&dir, &["status", "--porcelain"]);
    assert_eq!(ours, " R a.bin -> b.bin\n");
    if have_lfs {
        assert_eq!(ctx.git_ok(&dir, &["status", "--porcelain"]), ours);
        // Changed as well: the two pointers are still alike.
        write(&dir, "b.bin", "other\n");
        let ours = ctx.pure_ok(&dir, &["status", "--porcelain"]);
        assert_eq!(ctx.git_ok(&dir, &["status", "--porcelain"]), ours);
    }
}

/// `check-ignore` under `core.ignoreCase`, over chosen and random patterns.
#[test]
fn ignore_case_agrees_with_check_ignore() {
    let Some(ctx) = Ctx::new("ignorecase") else {
        return;
    };
    let dir = ctx.dir("r");
    ctx.git_init(&dir, &[]);
    let paths = [
        "a", "A", "b", "B", "m", "Z", "z", "_", "1", "ab", "AB", "aB", "Ab", "a.x", "A.X", "a/b",
        "A/B", "a/B/z", "b/a.X", "Z/z", "Sub/f", "sub/f", "Sub/G", "\u{e9}", "\u{c9}",
    ];
    let mut args = vec!["check-ignore"];
    args.extend(paths);
    let check = |patterns: &str| {
        write(&dir, ".gitignore", patterns);
        let git = ctx.git(&dir, &args);
        let ours = ctx.pure(&dir, &args);
        assert_eq!(ours.out(), git.out(), "{patterns:?}: {}", ours.err());
        assert_eq!(ours.code, git.code, "{patterns:?}");
    };
    write(&dir, "Sub/.gitignore", "F\n/g\n");
    for setting in ["true", "false"] {
        ctx.git_ok(&dir, &["config", "core.ignorecase", setting]);
        for pattern in [
            "",
            "A",
            "*.X",
            "/A/b",
            "A/",
            "**/B",
            "A/**",
            "\\A",
            "\\a",
            "[A]",
            "[!A]",
            "[^a]",
            "[A-C]",
            "[!A-C]",
            "[Z-a]",
            "[_-b]",
            "[a-Z]",
            "[\\A]",
            "[[:upper:]]",
            "[[:lower:]]",
            "[^[:upper:]]",
            "[[:UPPER:]]",
            "\u{c9}",
            "*\n!A",
        ] {
            check(pattern);
        }
        let pieces = [
            "a",
            "A",
            "b",
            "B",
            "z",
            "Z",
            "x",
            ".",
            "*",
            "?",
            "/",
            "**",
            "\\",
            "[",
            "]",
            "[A",
            "[a",
            "-",
            "!",
            "^",
            "[[:upper:]]",
            "[A-Z]",
            "[!A-Y]",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..120 {
            let mut pattern = String::new();
            for _ in 0..3 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                pattern.push_str(pieces[(seed >> 33) as usize % pieces.len()]);
            }
            check(&pattern);
        }
    }
}

/// `core.ignoreCase` in attribute matching, seen by which files `add` turns
/// into pointers.
#[test]
fn ignore_case_agrees_with_check_attr() {
    let Some(ctx) = Ctx::new("attrcase") else {
        return;
    };
    let dir = ctx.dir("r");
    ctx.git_init(&dir, &[]);
    // No two differ by case alone: they could be the same file.
    let names = ["a.BIN", "b.bin", "Dir/C.x", "Dir/deep/d.Bin", "e", "F"];
    for name in names {
        write(&dir, name, "content\n");
    }
    for setting in ["true", "false"] {
        ctx.git_ok(&dir, &["config", "core.ignorecase", setting]);
        for (rules, nested) in [
            ("*.bin filter=lfs\n", ""),
            ("*.BIN filter=lfs\n", "*.bin -filter\n"),
            ("/dir/** filter=lfs\n", "c.X -filter\n"),
            ("[E-G] filter=lfs\n", "/DEEP/* filter=lfs\n"),
            ("* m\n[attr]m filter=lfs\n[attr]M -filter\n", ""),
            ("* filter=LFS\n", "* FILTER=lfs\n"),
        ] {
            write(&dir, ".gitattributes", rules);
            write(&dir, "Dir/.gitattributes", nested);
            let _ = std::fs::remove_file(dir.join(".git").join("index"));
            let mut args = vec!["add"];
            args.extend(names);
            ctx.pure_ok(&dir, &args);
            args.splice(0..1, ["check-attr", "filter", "--"]);
            let git = ctx.git_ok(&dir, &args);
            for (name, attr) in names.iter().zip(git.lines()) {
                let blob = ctx.git_ok(&dir, &["cat-file", "blob", &format!(":{name}")]);
                assert_eq!(
                    blob != "content\n",
                    attr.ends_with(": lfs"),
                    "{attr} with {rules:?}, {nested:?}, ignorecase={setting}"
                );
            }
        }
    }
}

/// `init` and `clone` record what the file system does, as git's do.
#[test]
fn init_and_clone_probe_the_file_system() {
    let Some(ctx) = Ctx::new("initcase") else {
        return;
    };
    let root = ctx.root().to_path_buf();
    ctx.git_ok(&root, &["init", "-q", "theirs"]);
    ctx.pure_ok(&root, &["init", "-q", "ours"]);
    ctx.pure_ok(&root, &["init", "-q", "--bare", "bare"]);
    ctx.pure_ok(&root, &["clone", "-q", "ours", "cloned"]);
    let setting = |dir: &str| {
        let args = ["config", "--local", "core.ignorecase"];
        ctx.git(&root.join(dir), &args).out()
    };
    let theirs = setting("theirs");
    for dir in ["ours", "bare", "cloned"] {
        assert_eq!(setting(dir), theirs, "{dir}");
    }
}

/// The files read, their order, and the environment variables choosing them.
#[test]
fn configuration_layers_agree() {
    let Some(ctx) = Ctx::new("layers") else {
        return;
    };
    let dir = ctx.dir("r");
    ctx.git_init(&dir, &["-b", "topic/one"]);
    let root = ctx.root().to_path_buf();
    let home = root.join("home");
    write(&root, "system", "[a]\n\tk = system\n");
    write(
        &root,
        "global",
        "[a]\n\tk = global\n[include]\n\tpath = inc\n",
    );
    write(&root, "inc", "[a]\n\tk = included\n");
    write(
        &home,
        ".gitconfig",
        "[a]\n\tk = home\n[include]\n\tpath = ~/more\n",
    );
    write(&home, "more", "[a]\n\tk = more\n");
    write(&home, "xdg/git/config", "[a]\n\tk = xdg\n");
    ctx.git_ok(&dir, &["config", "a.k", "repository"]);
    let (system, global) = (text(&root.join("system")), text(&root.join("global")));

    // The harness always names a global file; without one, both of the default
    // files are read, and `~/` in them expanded.
    let defaults = |program: &str| {
        let out = std::process::Command::new(program)
            .args(["config", "--get-all", "a.k"])
            .current_dir(&dir)
            .env_remove("GIT_CONFIG_GLOBAL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let ours = defaults(env!("CARGO_BIN_EXE_puregit"));
    assert_eq!(ours, "xdg\nhome\nmore\nrepository\n");
    assert_eq!(defaults("git"), ours);
    for env in [
        &[][..],
        &[("GIT_CONFIG_GLOBAL", &global[..])],
        &[("GIT_CONFIG_GLOBAL", "")],
        &[("GIT_CONFIG_SYSTEM", &system), ("GIT_CONFIG_NOSYSTEM", "0")],
        &[("GIT_CONFIG_SYSTEM", &system), ("GIT_CONFIG_NOSYSTEM", "")],
        &[("GIT_CONFIG_SYSTEM", &system), ("GIT_CONFIG_NOSYSTEM", "1")],
        &[("GIT_CONFIG_SYSTEM", &system), ("GIT_CONFIG_NOSYSTEM", "2")],
        &[
            ("GIT_CONFIG_SYSTEM", &system),
            ("GIT_CONFIG_NOSYSTEM", "false"),
            ("GIT_CONFIG_GLOBAL", &global),
        ],
    ] {
        // What an empty variable means to Windows programs varies.
        if cfg!(windows) && env.iter().any(|(_, v)| v.is_empty()) {
            continue;
        }
        for args in [
            &["config", "--get-all", "a.k"][..],
            &["config", "a.k"],
            &["config", "--local", "--get-all", "a.k"],
        ] {
            let git = ctx.run_full(Tool::Git, &dir, args, None, env);
            let ours = ctx.run_full(Tool::Pure, &dir, args, None, env);
            assert!(git.ok(), "{}", git.err());
            assert_eq!(ours.out(), git.out(), "{args:?} with {env:?}");
        }
    }

    let abs = text(&dir);
    for condition in [
        "gitdir:r/",
        "gitdir:R/",
        "gitdir/i:R/",
        "gitdir:r",
        "gitdir:r/.git",
        "gitdir:.git",
        "gitdir:.git/",
        "gitdir:",
        "gitdir:./r/",
        "gitdir:./x/",
        "gitdir:~/",
        "gitdir:*/.git",
        "gitdir:**/r/**",
        "GITDIR:r/",
        &format!("gitdir:{abs}/"),
        &format!("gitdir:{abs}"),
        &format!("gitdir:{abs}/.git"),
        &format!("gitdir:{}/", text(&root)),
        "onbranch:topic/one",
        "onbranch:one",
        "onbranch:topic/",
        "onbranch:topic",
        "onbranch:t*",
        "onbranch:*/o?e",
        "onbranch:TOPIC/",
        "onbranch:**",
        "nonsense:x",
    ] {
        // The temporary directory may go by a short name (`RUNNER~1`), which git
        // on Windows matches too; puregit only knows the full one.
        if cfg!(windows) && condition.contains("~1/") {
            continue;
        }
        let config = format!("[a]\n\tc = no\n[includeIf \"{condition}\"]\n\tpath = cond\n");
        write(&root, "global", config);
        write(&root, "cond", "[a]\n\tc = yes\n");
        let args = ["config", "a.c"];
        let env = [("GIT_CONFIG_GLOBAL", &global[..])];
        let git = ctx.run_full(Tool::Git, &dir, &args, None, &env);
        let ours = ctx.run_full(Tool::Pure, &dir, &args, None, &env);
        assert_eq!(ours.out(), git.out(), "{condition}");
    }

    // Circular: an error to both, not a hang.
    write(&root, "global", "[include]\n\tpath = global\n");
    let env = [("GIT_CONFIG_GLOBAL", &global[..])];
    for tool in [Tool::Git, Tool::Pure] {
        for args in [&["config", "a.k"][..], &["status"]] {
            let out = ctx.run_full(tool, &dir, args, None, &env);
            assert_eq!(out.code, 128, "{tool:?} {args:?}: {}", out.err());
            assert!(out.err().contains("maximum include depth"));
        }
    }
}

/// Settings from outside the repository take effect: the ignore and attributes
/// files they name, and `core.ignoreCase` itself.
#[test]
fn outer_layers_take_effect() {
    let Some(ctx) = Ctx::new("outer") else {
        return;
    };
    let dir = ctx.dir("r");
    ctx.git_init(&dir, &[]);
    let _ = ctx.git(&dir, &["config", "--unset", "core.ignorecase"]);
    let root = ctx.root().to_path_buf();
    write(&root, "ignore", "*.LOG\n");
    write(&root, "attributes", "*.Bin filter=lfs\n");
    write(
        &root,
        "system",
        format!("[core]\n\texcludesFile = {}\n", text(&root.join("ignore"))),
    );
    write(&root, "global", "[include]\n\tpath = inc\n");
    let attributes = text(&root.join("attributes"));
    write(
        &root,
        "inc",
        format!("[core]\n\tattributesFile = {attributes}\n\tignoreCase = true\n"),
    );
    let (system, global) = (text(&root.join("system")), text(&root.join("global")));
    let env = [
        ("GIT_CONFIG_SYSTEM", &system[..]),
        ("GIT_CONFIG_NOSYSTEM", "0"),
        ("GIT_CONFIG_GLOBAL", &global),
        ("GIT_ATTR_NOSYSTEM", "1"),
    ];
    write(&dir, "a.log", "x\n");
    write(&dir, "a.bin", "content\n");
    for tool in [Tool::Git, Tool::Pure] {
        let out = ctx.run_full(tool, &dir, &["status", "--porcelain"], None, &env);
        assert_eq!(out.out(), "?? a.bin\n", "{tool:?}: {}", out.err());
    }
    let out = ctx.run_full(Tool::Pure, &dir, &["add", "a.bin"], None, &env);
    assert!(out.ok(), "{}", out.err());
    let blob = ctx.git_ok(&dir, &["cat-file", "blob", ":a.bin"]);
    assert!(blob.starts_with(VERSION), "{blob}");
}

/// Commits are made as the user the *global* configuration names, not only
/// one set in the repository.
#[test]
fn commit_uses_the_global_identity() {
    let dir = std::env::temp_dir().join(format!("puregit-global-ident-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let global = dir.join("global");
    std::fs::write(&global, "[user]\n\tname = Glo Bal\n\temail = glo@bal\n").unwrap();
    let work = dir.join("w");
    std::fs::create_dir_all(&work).unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_puregit"))
            .args(args)
            .current_dir(&work)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &global)
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["init"]);
    std::fs::write(work.join("f"), "x\n").unwrap();
    run(&["add", "f"]);
    run(&["commit", "-q", "-m", "c"]);
    let commit = run(&["cat-file", "-p", "HEAD"]);
    assert!(commit.contains("author Glo Bal <glo@bal>"), "{commit}");
    assert!(commit.contains("committer Glo Bal <glo@bal>"), "{commit}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lfs_pointer_streams_content_and_distinguishes_noncanonical_encodings() {
    let Some(c) = Ctx::new("lfs-pointer-command") else {
        return;
    };
    let (dir, have) = lfs_repo(&c, "p");
    let payload = b"large file\n".repeat(65537);
    write(&dir, "payload", &payload);
    let cmd = ["lfs", "pointer", "--file=payload"];
    let pointer = c.pure_ok(&dir, &cmd);
    assert_eq!(
        pointer.as_bytes(),
        puregit::lfs::Pointer::for_content(&payload).serialize()
    );
    if have {
        c.same_err(&dir, &dir, &cmd);
    }
    for (input, expected) in [
        (pointer.as_bytes(), 0),
        (pointer.trim_end().as_bytes(), 2),
        (b"", 0),
        (b"invalid", 1),
    ] {
        let args = ["lfs", "pointer", "--check", "--strict", "--stdin"];
        let pure = c.run_full(Tool::Pure, &dir, &args, Some(input), &[]);
        assert_eq!(pure.code, expected, "{}", pure.err());
        if have {
            let git = c.run_full(Tool::Git, &dir, &args, Some(input), &[]);
            assert_eq!(git.code, pure.code, "{}", git.err());
        }
    }
}

#[test]
#[cfg(unix)]
fn lfs_extensions_round_trip_and_verify_intermediate_hashes() {
    let Some(c) = Ctx::new("lfs-extensions") else {
        return;
    };
    let (dir, have) = lfs_repo(&c, "ext");
    for (name, priority, clean, smudge) in [
        ("shift", "6", "tr A-Z N-ZA-M", "tr A-Z N-ZA-M"),
        ("noop", "4", "cat", "cat"),
        ("upper", "2", "tr a-z A-Z", "tr A-Z a-z"),
    ] {
        for (key, value) in [("priority", priority), ("clean", clean), ("smudge", smudge)] {
            c.git_ok(
                &dir,
                &["config", &format!("lfs.extension.{name}.{key}"), value],
            );
        }
    }
    let input = b"some text\n";
    write(&dir, "a.bin", input);
    write(&dir, "b.bin", input);
    c.pure_ok(&dir, &["add", "a.bin", "b.bin", ".gitattributes"]);
    let pointer = c.git_ok(&dir, &["cat-file", "blob", ":a.bin"]);
    assert!(pointer.contains("ext-0-upper sha256:"), "{pointer}");
    assert!(pointer.contains("ext-1-shift sha256:"));
    assert!(!pointer.contains("noop"));
    // Compare the two recorded steps. Git LFS 3.7.1 fails to launch
    // this pipeline with a third, pass-through command in the middle.
    c.git_ok(&dir, &["config", "--remove-section", "lfs.extension.noop"]);
    if have {
        let git = c.run_full(
            Tool::Git,
            &dir,
            &["lfs", "clean", "--", "a.bin"],
            Some(input),
            &[],
        );
        assert!(git.ok(), "{}", git.err());
        assert_eq!(git.out(), pointer);
        let git = c.run_full(
            Tool::Git,
            &dir,
            &["lfs", "smudge", "--", "a.bin"],
            Some(pointer.as_bytes()),
            &[],
        );
        assert!(git.ok(), "{}", git.err());
        assert_eq!(git.stdout, input);
    }
    write(&dir, "a.bin", &pointer);
    write(&dir, "b.bin", &pointer);
    c.pure_ok(&dir, &["lfs", "checkout", "a.bin"]);
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), input);
    assert_eq!(
        std::fs::read(dir.join("b.bin")).unwrap(),
        pointer.as_bytes()
    );
    c.git_ok(&dir, &["config", "lfs.extension.shift.smudge", "cat"]);
    let broken = c.pure(&dir, &["lfs", "checkout"]);
    assert!(!broken.ok(), "{}", broken.out());
    assert_eq!(
        std::fs::read(dir.join("b.bin")).unwrap(),
        pointer.as_bytes()
    );
    c.git_ok(
        &dir,
        &["config", "lfs.extension.shift.smudge", "tr A-Z N-ZA-M"],
    );
    write(&dir, "a.bin", "keep\n");
    c.pure_ok(&dir, &["lfs", "checkout"]);
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"keep\n");
    assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), input);
    std::fs::remove_file(dir.join("b.bin")).unwrap();
    c.pure_ok(&dir, &["checkout-index", "b.bin"]);
    assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), input);
    c.git_ok(&dir, &["config", "lfs.extension.upper.priority", "6"]);
    assert!(!c.pure(&dir, &["add", "a.bin"]).ok());
    assert_eq!(c.git_ok(&dir, &["cat-file", "blob", ":a.bin"]), pointer);
}

#[test]
fn large_lfs_checkout_verifies_the_store_and_rechecks_worktree_edits() {
    use puregit::{Repository, lfs::Pointer, pathspec::Pathspec};
    let Some(c) = Ctx::new("stream-lfs") else {
        return;
    };
    let (d, _) = lfs_repo(&c, "large");
    let bytes = b"payload\n".repeat(65536);
    let pointer = Pointer::for_content(&bytes);
    write(&d, "a.bin", pointer.serialize());
    write(&d, "b.bin", pointer.serialize());
    c.pure_ok(&d, &["add", ".gitattributes", "a.bin", "b.bin"]);
    let repo = Repository::open(&d).unwrap();
    let path = d
        .join(".git/lfs/objects")
        .join(pointer.storage_path().unwrap());
    let paths = Pathspec::default();
    let mut calls = 0;
    let written = repo
        .lfs_checkout_with_fetch(&paths, |requests| {
            assert_eq!(requests, std::slice::from_ref(&pointer));
            calls += 1;
            repo.lfs_store().write_verified(&pointer, &bytes)?;
            write(&d, "a.bin", b"edited while downloading");
            Ok(())
        })
        .unwrap();
    assert_eq!((calls, written), (1, 1));
    assert_eq!(
        std::fs::read(d.join("a.bin")).unwrap(),
        b"edited while downloading"
    );
    assert_eq!(std::fs::read(d.join("b.bin")).unwrap(), bytes);
    assert_eq!(
        repo.index().unwrap().get(b"b.bin").unwrap().size,
        bytes.len() as u32
    );
    write(&d, "b.bin", pointer.serialize());
    for incorrect in [vec![1; bytes.len()], vec![2; bytes.len() - 1]] {
        std::fs::write(&path, incorrect).unwrap();
        assert!(repo.lfs_checkout(&paths).is_err());
        assert_eq!(std::fs::read(d.join("b.bin")).unwrap(), pointer.serialize());
        assert!(!d.join("b.bin.lock").exists());
    }
}

#[test]
fn large_file_comparisons_preserve_same_size_edits() {
    use puregit::Repository;
    let Some(c) = Ctx::new("compare-large") else {
        return;
    };
    let (d, have_lfs) = lfs_repo(&c, "large");
    let mut bytes = b"payload\n".repeat(32769);
    // Keep the files older than the index, so a same-second index write
    // can't accidentally force Git to recheck their contents.
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let put = |name: &str, data: &[u8]| {
        write(&d, name, data);
        std::fs::File::options()
            .write(true)
            .open(d.join(name))
            .unwrap()
            .set_modified(modified)
            .unwrap();
    };
    put("small", b"original\n");
    put("raw", &bytes);
    put("asset.bin", &bytes);
    c.pure_ok(&d, &["add", ".gitattributes", "asset.bin", "raw", "small"]);
    c.pure_ok(&d, &["commit", "-qm", "large"]);
    let repo = Repository::open(&d).unwrap();
    let mut index = repo.index().unwrap();
    for entry in &mut index.entries {
        entry.size = 0;
    }
    repo.write_index(&index).unwrap();
    assert!(c.pure_ok(&d, &["status", "--porcelain"]).is_empty());
    assert!(c.pure_ok(&d, &["diff"]).is_empty());
    c.pure_ok(&d, &["update-index", "--refresh"]);
    for name in ["raw", "asset.bin"] {
        assert_eq!(
            repo.index().unwrap().get(name.as_bytes()).unwrap().size,
            bytes.len() as u32
        );
    }
    let n = bytes.len();
    bytes[n - 3] = b'X';
    put("small", b"modified\n");
    put("raw", &bytes);
    put("asset.bin", &bytes);
    let mut index = repo.index().unwrap();
    let dirty = repo.refresh_index(&mut index, false, false, false).unwrap();
    assert_eq!(
        dirty,
        [b"asset.bin".to_vec(), b"raw".to_vec(), b"small".to_vec()]
    );
    repo.write_index(&index).unwrap();
    let saved = repo.index().unwrap();
    for path in &dirty {
        assert_eq!(saved.get(path).unwrap().size, 0, "{path:?}");
    }
    assert_eq!(
        c.pure_ok(&d, &["status", "--porcelain"]),
        " M asset.bin\n M raw\n M small\n"
    );
    assert_eq!(
        c.pure_ok(&d, &["diff", "--name-only"]),
        "asset.bin\nraw\nsmall\n"
    );
    if have_lfs {
        c.same(&d, &d, &["status", "--porcelain"]);
        c.same(&d, &d, &["diff"]);
    } else {
        c.same(&d, &d, &["status", "--porcelain", "--", "raw", "small"]);
        c.same(&d, &d, &["diff", "--", "raw", "small"]);
    }
}

#[test]
fn track_updates_lockability_without_duplicate_rules() {
    let Some(c) = Ctx::new("lfs-track-lockable") else {
        return;
    };
    let (g, p) = c.pair("lockable");
    let have = c.git(&g, &["lfs", "version"]).ok();
    for args in [
        &["lfs", "track", "--lockable", "*.psd", "*.bin"][..],
        &["lfs", "track", "--lockable", "*.bin"],
        &["lfs", "track", "*.bin"],
        &["lfs", "track", "--not-lockable", "*.bin"],
        &["lfs", "track", "--lockable", "*.bin"],
    ] {
        let result = c.pure_ok(&p, args);
        if have {
            assert_eq!(result, c.git_ok(&g, args));
            // Git LFS writes these two disjoint patterns in either order.
            // Compare every rule, including duplicates. Keep checking
            // stdout and puregit's stable argument order separately.
            let rules = |dir: &Path| {
                let text = std::fs::read_to_string(dir.join(".gitattributes")).unwrap();
                let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
                lines.sort();
                lines
            };
            assert_eq!(rules(&p), rules(&g));
        }
    }
    let text = std::fs::read_to_string(p.join(".gitattributes")).unwrap();
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "*.psd filter=lfs diff=lfs merge=lfs -text lockable",
            "*.bin filter=lfs diff=lfs merge=lfs -text lockable",
        ]
    );
}

#[cfg(unix)]
#[test]
fn lockable_checkout_and_access_follow_the_local_lock() {
    use puregit::Repository;
    use std::{fs, os::unix::fs::PermissionsExt};
    let Some(c) = Ctx::new("lfs-lock-permissions") else {
        return;
    };
    let (d, have) = lfs_repo(&c, "permissions");
    write(&d, ".gitattributes", "*.bin filter=lfs -text lockable\n");
    let file = d.join("asset.bin");
    write(&d, "asset.bin", b"contents");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    c.pure_ok(&d, &["add", "."]);
    c.pure_ok(&d, &["commit", "-qm", "lockable"]);
    let checkout = ["checkout", "--", "asset.bin"];
    let mode = || fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    if have {
        fs::remove_file(&file).unwrap();
        c.git_ok(&d, &checkout);
        assert_eq!(mode() & 0o222, 0);
        // Git LFS can install a post-checkout hook during smudge. It
        // reapplies permissions from its own independent lock database.
        c.git_ok(&d, &["config", "core.hooksPath", ".git/empty-hooks"]);
    }
    fs::remove_file(&file).unwrap();
    c.pure_ok(&d, &checkout);
    assert_eq!(mode() & 0o222, 0);
    assert_ne!(mode() & 0o100, 0);
    let repo = Repository::open(&d).unwrap();
    repo.set_lfs_lock_held(b"asset.bin", true).unwrap();
    assert_ne!(mode() & 0o200, 0);
    fs::remove_file(&file).unwrap();
    c.pure_ok(&d, &checkout);
    assert_ne!(mode() & 0o200, 0);
    repo.set_lfs_lock_held(b"asset.bin", false).unwrap();
    assert_eq!(mode() & 0o222, 0);
    assert_ne!(mode() & 0o100, 0);
    let link = c.root().join("other");
    fs::hard_link(&file, &link).unwrap();
    assert!(repo.set_lfs_lock_held(b"asset.bin", true).is_err());
    assert_eq!(mode() & 0o222, 0);
    fs::remove_file(&file).unwrap();
    repo.set_lfs_lock_held(b"asset.bin", false).unwrap();
    c.pure_ok(
        &d,
        &[
            "-c",
            "lfs.setlockablereadonly=false",
            "restore",
            "asset.bin",
        ],
    );
    assert_ne!(mode() & 0o200, 0);
    assert_eq!(fs::read(&file).unwrap(), b"contents");
    assert_eq!(fs::metadata(&link).unwrap().permissions().mode() & 0o222, 0);
}
