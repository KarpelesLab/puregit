//! `git` — a thin command-line front end over the puregit library.
//!
//! This wires the plumbing/porcelain commands to the crate's public API so the
//! engine can be exercised end to end. Output formats, exit codes and the
//! wording of common errors follow real git (`tests/interop_cli*.rs` compares
//! the two side by side); unimplemented options are rejected as usage errors
//! rather than silently ignored.

mod maintenance;
mod packs;
mod replace;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use puregit::Repository;
use puregit::checkout::{CheckoutMode, LocalChange, SwitchPlan};
use puregit::convert::ConversionNotice;
use puregit::discovery::{self, Environment, Location};
use puregit::error::Overwrites;
use puregit::object::{Commit, FileMode, Object, ObjectType, Signature, Tag, Tree};
use puregit::odb::ObjectDatabase;
use puregit::oid::{HashAlgo, ObjectId};
use puregit::pathspec::{self, MatchKind, Pathspec, PathspecItem};
use puregit::refs::{Expected, Reference};
use puregit::repository::identity::{IdentityError, Role};
use puregit::status::IgnoreSubmodules;
use puregit::worktree_fs::WorkDir;
use puregit::worktrees::{NewWorktree, Worktree, WorktreeHead};
use toctou::oscall::fs::FileType;

// ---------------------------------------------------------------------------
// Errors and exit codes
// ---------------------------------------------------------------------------

/// How a command failed, which decides the message prefix and the exit code
/// (git: 128 for a fatal error, 129 for a usage error).
#[derive(Debug)]
enum Fail {
    /// `fatal: <msg>`, exit 128.
    Fatal(String),
    /// A usage message printed verbatim, exit 129.
    Usage(String),
    /// A message printed verbatim (if non-empty) with an explicit exit code.
    Code(u8, String),
}

impl From<String> for Fail {
    fn from(s: String) -> Self {
        Fail::Fatal(s)
    }
}

impl From<&str> for Fail {
    fn from(s: &str) -> Self {
        Fail::Fatal(s.to_string())
    }
}

impl From<puregit::Error> for Fail {
    fn from(e: puregit::Error) -> Self {
        if let puregit::Error::Conversion(conversion) = &e
            && let Some(hint) = conversion.hint()
        {
            // Not subject to `GIT_ADVICE`, nor to a setting.
            return Fail::Code(128, format!("hint: {hint}\nfatal: {e}"));
        }
        Fail::Fatal(e.to_string())
    }
}

impl From<IdentityError> for Fail {
    fn from(e: IdentityError) -> Self {
        match e.advice() {
            Some(advice) => Fail::Code(128, format!("{advice}fatal: {e}")),
            None => Fail::Fatal(e.to_string()),
        }
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::Fatal(e.to_string())
    }
}

type CmdResult = Result<(), Fail>;

/// A usage error for `cmd` (git prints `usage: git <cmd> ...` and exits 129).
fn usage(cmd: &str, synopsis: &str) -> Fail {
    Fail::Usage(format!("usage: git {cmd} {synopsis}"))
}

/// An unknown option for `cmd`, in git's wording.
fn unknown_option(cmd: &str, opt: &str, synopsis: &str) -> Fail {
    let name = opt.trim_start_matches('-');
    let what = if opt.starts_with("--") {
        format!("error: unknown option `{name}'")
    } else {
        format!("error: unknown switch `{name}'")
    };
    Fail::Usage(format!("{what}\nusage: git {cmd} {synopsis}"))
}

/// Writes bytes to stdout (ignoring a closed pipe).
fn emit(bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

thread_local! {
    static NO_REPLACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn main() -> ExitCode {
    let mut raw: Vec<Vec<u8>> = std::env::args_os().skip(1).map(arg_bytes).collect();
    if raw.first().is_some_and(|v| v == b"--no-replace-objects") {
        NO_REPLACE.set(true);
        raw.remove(0);
    }
    let args: Vec<String> = raw
        .iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let Some(command) = args.first() else {
        println!("{USAGE}");
        // Bare `git` prints its usage and exits 1.
        return ExitCode::from(1);
    };

    // Meta commands short-circuit with their own exit codes.
    match command.as_str() {
        "--version" | "-v" | "version" => {
            println!("puregit version {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        "--help" | "-h" => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        "help" => return cmd_help(&args[1..]),
        _ => {}
    }

    let rest = &args[1..];
    // The commands that take the names of files as they are.
    let by_name: Option<PathCommand> = match command.as_str() {
        "add" => Some(cmd_add),
        "rm" => Some(cmd_rm),
        "mv" => Some(cmd_mv),
        "status" => Some(cmd_status),
        "check-ignore" => Some(cmd_check_ignore),
        "ls-files" => Some(cmd_ls_files),
        _ => None,
    };
    if let Some(run) = by_name {
        return finish(run(&raw[1..]));
    }
    // To the others an argument altered to be text could mean something else.
    if let Some((_, arg)) = raw.iter().zip(&args).find(|(r, a)| r[..] != *a.as_bytes()) {
        return finish(Err(Fail::Fatal(format!(
            "the argument '{arg}' is not valid UTF-8, which puregit {command} does not support"
        ))));
    }
    let result = match command.as_str() {
        "init" => cmd_init(rest),
        "hash-object" => cmd_hash_object(rest),
        "cat-file" => cmd_cat_file(rest),
        "replace" => replace::run(rest),
        "rev-parse" => cmd_rev_parse(rest),
        "write-tree" => cmd_write_tree(rest),
        "read-tree" => cmd_read_tree(rest),
        "mktree" => cmd_mktree(rest),
        "commit-tree" => cmd_commit_tree(rest),
        "commit" => cmd_commit(rest),
        "log" => cmd_log(rest),
        "reflog" => cmd_reflog(rest),
        "show" => cmd_show(rest),
        "branch" => cmd_branch(rest),
        "checkout" => cmd_checkout(rest),
        "switch" => cmd_switch(rest),
        "reset" => cmd_reset(rest),
        "config" => cmd_config(rest),
        "gc" => maintenance::gc(rest),
        "repack" => maintenance::repack(rest),
        "pack-refs" => maintenance::pack_refs(rest),
        "fsck" => cmd_fsck(rest),
        "prune" => maintenance::prune(rest),
        "commit-graph" => cmd_commit_graph(rest),
        "multi-pack-index" => cmd_multi_pack_index(rest),
        "worktree" => cmd_worktree(rest),
        "merge-base" => cmd_merge_base(rest),
        "merge" => cmd_merge(rest),
        "lfs" => cmd_lfs(rest),
        "tag" => cmd_tag(rest),
        "ls-tree" => cmd_ls_tree(rest),
        "diff-tree" => cmd_diff_tree(rest),
        "diff" => cmd_diff(rest),
        "pack-objects" => packs::pack_objects(rest),
        "index-pack" => packs::index_pack(rest),
        "unpack-objects" => cmd_unpack_objects(rest),
        "verify-pack" => cmd_verify_pack(rest),
        "clone" => cmd_clone(rest),
        "completion" => cmd_completion(rest),
        other if other.starts_with('-') => {
            eprintln!("unknown option: {other}");
            eprintln!("{USAGE}");
            return ExitCode::from(129);
        }
        other => {
            eprintln!("git: '{other}' is not a git command. See 'git --help'.");
            // git returns 1 for an unknown command (distinct from a usage error).
            return ExitCode::from(1);
        }
    };

    finish(result)
}

/// A command that takes its arguments as bytes, since they can name any file.
type PathCommand = fn(&[Vec<u8>]) -> CmdResult;

/// The bytes of a command-line argument, which on Unix need not be UTF-8.
fn arg_bytes(arg: std::ffi::OsString) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        arg.into_vec()
    }
    #[cfg(not(unix))]
    {
        arg.to_string_lossy().into_owned().into_bytes()
    }
}

/// Reports how a command went and turns it into the exit code.
fn finish(result: CmdResult) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Fail::Fatal(msg)) => {
            eprintln!("fatal: {msg}");
            ExitCode::from(128)
        }
        Err(Fail::Usage(msg)) => {
            eprintln!("{msg}");
            ExitCode::from(129)
        }
        Err(Fail::Code(code, msg)) => {
            if !msg.is_empty() {
                eprintln!("{msg}");
            }
            ExitCode::from(code)
        }
    }
}

const USAGE: &str = "\
usage: git <command> [<args>]

commands:
    init [--bare] [-b <branch>] [--object-format=<fmt>] [<dir>]
                                create an empty repository
    hash-object [-w] [-t <type>] [--path=<file>|--no-filters] [--stdin] <file>...
                                compute an object id (and optionally store it)
    cat-file -t|-p|-s|-e <object>  show an object's type, contents, or size
    cat-file --batch[-check]    print type/size[/contents] for names on stdin
    rev-parse <rev>...          resolve revisions to object ids
    add [-A|-u|--renormalize] [-f] [-n] [-N] <pathspec>...
                                stage working-tree files (or deletions)
    rm [--cached] [-r] [-f] <file>...
                                remove files from the index and work tree
    mv [-f] [-k] [-n] [-v] <source>... <dest>
                                move/rename tracked files and directories
    write-tree                  write the index out as a tree, print its id
    read-tree <tree-ish>        load a tree into the index (replacing it)
    mktree                      read `ls-tree` lines from stdin, write a tree
    commit-tree <tree> [-p <parent>]... [-m <msg>]
                                create a commit object, print its id
    commit -m <msg>             commit the staged index
    log [<rev>] [-n <n>] [--oneline] [--format=<fmt>] [-p|--cc|-c] [--] [<path>...]
                                show commit history
    replace [-f] <old> <new>    replace an object, or use -l, -d or --graft
    reflog [<ref>]              show the update log of a ref (default HEAD)
    show [--cc|-c] [<object>] [--] [<path>...]
                                show a commit (with patch), tag, tree, or blob
    status [--porcelain] [--] [<pathspec>...]
                                show working-tree status
    check-ignore <path>...      print the paths the ignore rules exclude
    branch [-d] [<name> [<start>]]  list, create, or delete branches
    checkout [-f] [-b <new>] <branch>|<commit>
                                switch branches or detach HEAD
    switch [-f] [-c <new>] <branch>
                                switch branches
    reset [--soft|--mixed|--hard] [<commit>]
                                move HEAD (and index/work tree) to a commit
    config <key> [<value>]      get or set a repository config value
    ls-files [-s] [--full-name] [<pathspec>...]
                                list the files in the index
    gc [--auto] [--prune=<date>]   collect loose objects and consolidate packs
    repack [-ad]                write a new pack
    pack-refs [--all]           consolidate loose refs
    fsck                        verify object connectivity and integrity
    prune                       delete unreachable loose objects
    commit-graph write|verify   write or verify the commit-graph cache
    multi-pack-index write|verify  write or verify the multi-pack-index
    worktree add [-b <new-branch>] <path> [<commit>]
                                check out a branch or commit in another directory
    worktree list|remove|prune|lock|unlock
                                manage linked worktrees
    merge-base <a> <b>          print the best common ancestor of two commits
    merge <branch>              merge a branch into the current branch
    lfs track <pattern>         track a path pattern with Git LFS
    lfs ls-files                list LFS-pointer files in the index
    lfs pull                    download LFS objects for the current checkout
    tag [-a] [-m <msg>] [-d] <name> [<commit>]
                                create, delete, or list tags
    ls-tree [-r] [-t] [-d] [--name-only] <tree-ish> [<path>...]
                                list the entries of a tree
    diff-tree [-r] [-M] [--name-only|--name-status|-p] <a> <b> [--] [<path>...]
                                compare two trees
    diff [--cached] [<commit> [<commit>]] [--] [<path>...]
                                unified diff of the work tree, index, or commits
    index-pack [--stdin] [<pack>]  verify and index a pack
    pack-objects [--revs] (--stdout | <base-name>)
    unpack-objects [<pack>]     explode a packfile (default: stdin) into objects
    verify-pack <pack>          check a packfile against its .idx
    clone <url> [<dir>]         clone a repository (local path, file://, http(s), ssh)
    completion [bash]           print a shell completion script
    version                     print the puregit version";

/// Handles `git help [--man] [<command>]`.
///
/// `--man` writes a roff-formatted `git.1` man page to stdout (pipe it to a file
/// under a `man1/` directory to install it); `git help <command>` prints that
/// command's usage line from [`USAGE`]; bare `git help` prints the full usage.
fn cmd_help(args: &[String]) -> ExitCode {
    match args.first().map(|s| s.as_str()) {
        Some("--man") => {
            print!("{}", manpage());
            ExitCode::SUCCESS
        }
        Some(topic) => {
            // Print the usage line(s) whose command column names this topic.
            let mut printed = false;
            for line in USAGE.lines() {
                // `split_whitespace` already skips the leading indentation.
                if line.split_whitespace().next().is_some_and(|w| w == topic) {
                    println!("{}", line.trim_start());
                    printed = true;
                }
            }
            if !printed {
                eprintln!("No manual entry for git{topic}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        None => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
    }
}

/// Renders the `git.1` man page as roff.
///
/// Pure-Rust and dependency-free: the command table is derived from [`USAGE`], so
/// the page stays in sync with the implemented subcommands, and the EXIT STATUS
/// section documents the git-compatible codes `main` returns.
fn manpage() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let mut out = String::new();
    // Header: title, manual section 1, and the source/version footer.
    out.push_str(&format!(
        ".TH PUREGIT 1 \"\" \"puregit {version}\" \"puregit Manual\"\n"
    ));
    out.push_str(".SH NAME\n");
    out.push_str("puregit \\- pure-Rust git command-line front end\n");
    out.push_str(".SH SYNOPSIS\n");
    out.push_str(".B puregit\n");
    out.push_str(".I command\n");
    out.push_str("[\\fIargs\\fR]\n");
    out.push_str(".SH DESCRIPTION\n");
    out.push_str(
        "A minimal git command-line interface over the pure-Rust puregit library. \
It maintains repositories and clones, fetches, and pushes over HTTP and SSH \
without any C toolchain.\n",
    );
    out.push_str(".SH COMMANDS\n");
    // Each usage line becomes a tagged paragraph: the command column is the tag,
    // the rest is the description.
    for line in USAGE.lines() {
        let trimmed = line.trim_start();
        // Skip the header, the "commands:" label, and blank lines.
        if trimmed.is_empty() || trimmed.starts_with("usage:") || trimmed == "commands:" {
            continue;
        }
        // A continuation line (a wrapped synopsis) has no command column.
        if !line.starts_with("    ") || line.starts_with("     ") {
            continue;
        }
        // Split the synopsis (the command column) from its description at the
        // first run of two or more spaces, so only the synopsis is bold.
        let (synopsis, description) = match trimmed.find("  ") {
            Some(i) => (trimmed[..i].trim_end(), trimmed[i..].trim_start()),
            None => (trimmed, ""),
        };
        out.push_str(".TP\n.B ");
        out.push_str(&roff_escape(synopsis));
        out.push('\n');
        if !description.is_empty() {
            out.push_str(&roff_escape(description));
            out.push('\n');
        }
    }
    out.push_str(".SH EXIT STATUS\n");
    out.push_str(".TP\n.B 0\nSuccess.\n");
    out.push_str(
        ".TP\n.B 1\nA controlled negative result \\(em \
\\fBdiff \\-\\-exit\\-code\\fR found changes, or \
\\fBmerge\\-base \\-\\-is\\-ancestor\\fR was false \\(em or an unknown command.\n",
    );
    out.push_str(".TP\n.B 128\nA fatal error (the operation could not be performed).\n");
    out.push_str(".TP\n.B 129\nA usage error (invalid arguments).\n");
    out.push_str(".SH SEE ALSO\n");
    out.push_str(".BR git (1)\n");
    out
}

/// Escapes a string for a roff line: backslashes (roff's escape introducer) are
/// doubled and a leading control character (`.`/`'`) is neutralised so the text
/// is never taken for a request.
fn roff_escape(s: &str) -> String {
    let mut out = s.replace('\\', "\\\\");
    if out.starts_with('.') || out.starts_with('\'') {
        out.insert_str(0, "\\&");
    }
    out
}

/// The subcommands offered for shell completion (kept in sync with `main`'s
/// dispatch and `USAGE`).
const SUBCOMMANDS: &[&str] = &[
    "init",
    "hash-object",
    "cat-file",
    "replace",
    "rev-parse",
    "add",
    "rm",
    "mv",
    "write-tree",
    "read-tree",
    "mktree",
    "commit-tree",
    "commit",
    "log",
    "reflog",
    "show",
    "status",
    "check-ignore",
    "branch",
    "checkout",
    "switch",
    "reset",
    "config",
    "ls-files",
    "gc",
    "pack-refs",
    "repack",
    "fsck",
    "prune",
    "worktree",
    "merge-base",
    "merge",
    "lfs",
    "tag",
    "ls-tree",
    "diff-tree",
    "diff",
    "index-pack",
    "pack-objects",
    "unpack-objects",
    "verify-pack",
    "clone",
    "completion",
    "version",
];

/// `completion [bash]` — print a shell completion script for this `git` binary.
/// Only bash is supported today; source the output (e.g. from `~/.bashrc`).
fn cmd_completion(args: &[String]) -> CmdResult {
    let shell = args.first().map(String::as_str).unwrap_or("bash");
    if shell != "bash" {
        return Err(format!("completion: unsupported shell '{shell}' (try 'bash')").into());
    }
    let words = SUBCOMMANDS.join(" ");
    // A minimal completion: complete the first argument against the subcommand
    // list; leave later words to the filesystem default.
    println!(
        "_puregit_git() {{\n  \
           local cur=\"${{COMP_WORDS[COMP_CWORD]}}\"\n  \
           if [ \"$COMP_CWORD\" -eq 1 ]; then\n    \
             COMPREPLY=( $(compgen -W \"{words}\" -- \"$cur\") )\n  \
           fi\n\
         }}\n\
         complete -o default -F _puregit_git git"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Repository discovery and small helpers
// ---------------------------------------------------------------------------

/// Opens the repository containing the current directory (searching upward), or
/// the one that `GIT_DIR` and the other variables of [`Environment`] name.
fn open_here() -> Result<Repository, Fail> {
    let cwd = std::env::current_dir()?;
    let mut env = Environment::from_process();
    env.no_replace_objects |= NO_REPLACE.get();
    let location = Location::from_environment(&cwd, &env)
        .map_err(plain)?
        .ok_or("not a git repository (or any of the parent directories): .git")?;
    // Naming a repository is as good as trusting it.
    if env.git_dir.is_none() {
        let root = if cwd.starts_with(location.git_dir()) {
            location.git_dir()
        } else {
            (location.gitfile().unwrap_or(location.git_dir()))
                .parent()
                .unwrap_or(location.git_dir())
        };
        check_owner(&location, root)?;
    }
    let mut repo = Repository::open_at(location).map_err(plain)?;
    print_notices(&mut repo, true);
    Ok(repo)
}

/// Has the conversion of file contents print what git says about it without
/// stopping: problems with the encoding and, if `line_endings`, warnings about
/// those.
fn print_notices(repo: &mut Repository, line_endings: bool) {
    let print = move |notice: &ConversionNotice| match notice {
        ConversionNotice::Encoding(problem) => {
            if let Some(hint) = problem.hint() {
                eprintln!("hint: {hint}");
            }
            eprintln!("error: {problem}");
        }
        ConversionNotice::LineEndings { .. } if !line_endings => {}
        _ => eprintln!("warning: {notice}"),
    };
    repo.set_notice_handler(Some(std::sync::Arc::new(print)));
}

/// An error whose text is git's message already, without the kind of error that
/// the library puts before it.
fn plain(e: puregit::Error) -> Fail {
    match e {
        puregit::Error::Io(m) | puregit::Error::Reference(m) => Fail::Fatal(m),
        e => e.into(),
    }
}

/// Refuses a repository that somebody else owns, unless the user's (or the
/// system's) `safe.directory` lists it: its configuration may be a trap.
///
/// `root` is what identifies the repository to the user, its work tree or, if
/// that is not how it was found, its git directory. On Windows, the owner of a
/// file is not available, and nothing is checked.
fn check_owner(location: &Location, root: &Path) -> CmdResult {
    let mut paths = [Some(root), location.gitfile(), Some(location.git_dir())]
        .into_iter()
        .flatten();
    if paths.all(is_own) || is_safe_directory(root) {
        return Ok(());
    }
    let shown = String::from_utf8_lossy(&path_bytes(root)).into_owned();
    Err(format!(
        "detected dubious ownership in repository at '{shown}'\n\
         To add an exception for this directory, call:\n\n\
         \tgit config --global --add safe.directory {shown}"
    )
    .into())
}

/// Whether the user running this owns `path`. For root, that includes the user
/// who became root with `sudo`.
fn is_own(path: &Path) -> bool {
    // As git has it for its own tests, for want of a second user.
    let pretend = std::env::var("GIT_TEST_ASSUME_DIFFERENT_OWNER");
    if pretend.is_ok_and(|v| !is_false(&v)) {
        return false;
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        use std::os::unix::fs::MetadataExt;
        let me = toctou::oscall::process::unix::accounts::effective_user_id();
        let sudo = || std::env::var("SUDO_UID").ok()?.parse::<u32>().ok();
        std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.uid() == me || (me == 0 && Some(m.uid()) == sudo()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    {
        let _ = path;
        true
    }
}

/// Whether `safe.directory` covers `path`. The configuration of the repository
/// itself has no say in this.
fn is_safe_directory(path: &Path) -> bool {
    let Ok(config) = puregit::config::Config::of_user() else {
        return false;
    };
    let real = |p: &Path| discovery::real_path(p).unwrap_or_else(|_| p.to_path_buf());
    let path = real(path);
    let mut safe = false;
    for value in config.get_all("safe", None, "directory") {
        let home = || std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        let named = match (value.strip_prefix("~/"), home()) {
            (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
            _ => PathBuf::from(value),
        };
        match value {
            // Forgets what files of lower precedence say.
            "" => safe = false,
            "*" => safe = true,
            _ if named.ends_with("*") => {
                let parent = real(named.parent().unwrap_or(&named));
                safe |= path != parent && path.starts_with(parent);
            }
            _ if named.is_absolute() || value == "." => safe |= path == real(&named),
            _ => {}
        }
    }
    safe
}

/// The work tree, or a fatal error in a bare repository.
fn work_tree(repo: &Repository, what: &str) -> Result<PathBuf, Fail> {
    repo.work_tree().map(Path::to_path_buf).ok_or_else(|| {
        Fail::Fatal(format!(
            "this operation must be run in a work tree ({what})"
        ))
    })
}

/// Reads an object's raw `(type, payload)`.
fn read_raw(repo: &Repository, id: &ObjectId) -> puregit::Result<(ObjectType, Vec<u8>)> {
    repo.history().read(id)
}

/// Reads and parses a commit.
fn read_commit(repo: &Repository, id: &ObjectId) -> Result<Commit, Fail> {
    match repo.read_object(id)? {
        Object::Commit(c) => Ok(c),
        other => Err(Fail::Fatal(format!(
            "object {id} is a {}, not a commit",
            other.object_type()
        ))),
    }
}

/// The current branch's full ref name, if `HEAD` is symbolic.
fn head_branch(repo: &Repository) -> Option<String> {
    match repo.refs().lookup("HEAD") {
        Ok(Reference::Symbolic(t)) => Some(t),
        _ => None,
    }
}

/// git's `core.quotePath` C-style quoting: a path containing control
/// characters, `"`, `\`, or non-ASCII bytes is wrapped in double quotes with
/// those bytes escaped (octal for non-ASCII). Anything else is printed as is.
fn quote_path(p: &[u8]) -> String {
    let needs = p
        .iter()
        .any(|&b| b < 0x20 || b == b'"' || b == b'\\' || b >= 0x7f);
    if !needs {
        return String::from_utf8_lossy(p).into_owned();
    }
    let mut s = String::from("\"");
    for &b in p {
        match b {
            0x07 => s.push_str("\\a"),
            0x08 => s.push_str("\\b"),
            b'\t' => s.push_str("\\t"),
            b'\n' => s.push_str("\\n"),
            0x0b => s.push_str("\\v"),
            0x0c => s.push_str("\\f"),
            b'\r' => s.push_str("\\r"),
            b'"' => s.push_str("\\\""),
            b'\\' => s.push_str("\\\\"),
            0x20..=0x7e => s.push(b as char),
            _ => s.push_str(&format!("\\{b:03o}")),
        }
    }
    s.push('"');
    s
}

/// [`quote_path`], but with `quote_high` off (`core.quotePath=false`) bytes
/// from 0x80 up stay as they are and only the rest is escaped as usual.
fn quote_path_bytes(path: &[u8], quote_high: bool) -> Vec<u8> {
    if quote_high || path.is_ascii() {
        return quote_path(path).into_bytes();
    }
    let mut out = Vec::new();
    let mut quoted = false;
    for run in path.chunk_by(|a, b| a.is_ascii() == b.is_ascii()) {
        let escaped = quote_path(run).into_bytes();
        if run.is_ascii() && escaped != run {
            quoted = true;
            out.extend_from_slice(&escaped[1..escaped.len() - 1]);
        } else {
            out.extend_from_slice(run);
        }
    }
    if quoted {
        out.insert(0, b'"');
        out.push(b'"');
    }
    out
}

/// A tree entry's numeric git mode.
fn mode_num(mode: FileMode) -> u32 {
    match mode {
        FileMode::Tree => 0o040000,
        FileMode::Regular => 0o100644,
        FileMode::Executable => 0o100755,
        FileMode::Symlink => 0o120000,
        FileMode::Gitlink => 0o160000,
    }
}

/// The `ls-tree` object type column for a mode.
fn mode_kind(mode: FileMode) -> &'static str {
    match mode {
        FileMode::Tree => "tree",
        FileMode::Gitlink => "commit",
        _ => "blob",
    }
}

// ---------------------------------------------------------------------------
// Object enumeration and abbreviation
// ---------------------------------------------------------------------------

fn all_object_ids(repo: &Repository) -> Vec<ObjectId> {
    repo.objects().object_ids().unwrap_or_default()
}

thread_local! {
    static ALL_HEX: std::cell::OnceCell<Vec<String>> = const { std::cell::OnceCell::new() };
}

/// The shortest unique abbreviation of `id`, at least `min` hex digits (git's
/// default is 7).
fn abbrev_len(repo: &Repository, id: &ObjectId, min: usize) -> String {
    let hex = id.to_hex();
    let min = min.clamp(4, hex.len());
    ALL_HEX.with(|cell| {
        let all = cell.get_or_init(|| all_object_ids(repo).iter().map(|i| i.to_hex()).collect());
        // Only the two neighbours of the insertion point can share the
        // longest prefix. Avoid a linear scan per line of log --oneline.
        let pos = all.partition_point(|h| h < &hex);
        let neighbours = &all[pos.saturating_sub(1)..all.len().min(pos + 2)];
        let mut len = min;
        while len < hex.len() {
            let prefix = &hex[..len];
            if !neighbours
                .iter()
                .any(|h| h != &hex && h.starts_with(prefix))
            {
                break;
            }
            len += 1;
        }
        hex[..len].to_string()
    })
}

fn abbrev(repo: &Repository, id: &ObjectId) -> String {
    abbrev_len(repo, id, 7)
}

// ---------------------------------------------------------------------------
// Revision parsing
// ---------------------------------------------------------------------------

/// Why a revision did not resolve.
#[derive(Debug)]
enum RevErr {
    /// Not a valid name for any object.
    Unknown,
    /// `<rev>:<path>` where the path is not in the tree.
    PathNotInTree { path: String, rev: String },
    /// `:<path>` where the path is not in the index.
    PathNotInIndex(String),
    /// `<rev>:./<path>` that cannot be told relative to what, or that leads out
    /// of the work tree: the whole message. This is fatal wherever it comes up.
    BadRelativePath(String),
    /// A short hex prefix matching several objects.
    Ambiguous(String),
}

impl RevErr {
    /// The fatal message git prints for `spec` failing in a context that wants
    /// a single object (cat-file, ls-tree, merge-base, ...).
    fn object_message(&self, spec: &str) -> String {
        match self {
            RevErr::PathNotInTree { path, rev } => {
                format!("path '{path}' does not exist in '{rev}'")
            }
            RevErr::PathNotInIndex(path) => {
                format!("path '{path}' does not exist (neither on disk nor in the index)")
            }
            RevErr::BadRelativePath(message) => message.clone(),
            RevErr::Ambiguous(p) => format!("short object ID {p} is ambiguous"),
            RevErr::Unknown => format!("Not a valid object name {spec}"),
        }
    }

    /// The fatal message for a revision argument (log, show, rev-parse, reset).
    fn rev_message(&self, spec: &str) -> String {
        // git has no more to say about a relative path missing in the index.
        let relative = spec.strip_prefix(':').is_some_and(is_relative);
        match self {
            RevErr::PathNotInIndex(_) if !relative => self.object_message(spec),
            RevErr::Unknown | RevErr::PathNotInIndex(_) => format!(
                "ambiguous argument '{spec}': unknown revision or path not in the working tree.\n\
                 Use '--' to separate paths from revisions, like this:\n\
                 'git <command> [<revision>...] -- [<file>...]'"
            ),
            other => other.object_message(spec),
        }
    }
}

/// Whether `s` is plausible as (part of) a ref name we may look up on disk.
fn safe_ref_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('/')
        && !s.contains("..")
        && !s.contains('\\')
        && !s.contains("//")
        && s.bytes().all(|b| b > 0x20 && b != 0x7f && b != b':')
}

/// git's ref DWIM: the full ref name and id that `name` refers to.
fn dwim_ref(repo: &Repository, name: &str) -> Option<(String, ObjectId)> {
    if !safe_ref_name(name) {
        return None;
    }
    let mut candidates = Vec::new();
    if name == "HEAD"
        || name.starts_with("refs/")
        || name.starts_with("main-worktree/")
        || name.starts_with("worktrees/")
        || name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
    {
        candidates.push(name.to_string());
    }
    for rule in ["refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
        candidates.push(format!("{rule}{name}"));
    }
    candidates.push(format!("refs/remotes/{name}/HEAD"));
    for c in candidates {
        if c != "HEAD" && !puregit::refs::is_valid_ref_name(&c) {
            continue;
        }
        if let Ok(id) = repo.refs().resolve(&c) {
            return Some((c, id));
        }
    }
    None
}

/// Like [`dwim_ref`] but returns the ref name even when it is an unborn symref
/// target (used for `--symbolic-full-name`).
fn dwim_ref_name(repo: &Repository, name: &str) -> Option<String> {
    dwim_ref(repo, name).map(|(n, _)| n)
}

/// Resolves the base of a revision (before any `~`/`^` suffix).
fn resolve_base(repo: &Repository, base: &str) -> Result<ObjectId, RevErr> {
    let algo = repo.algo();
    // `<ref>@{<n>}`: the n-th prior value from the ref's reflog.
    if let Some(at) = base.find("@{")
        && base.ends_with('}')
    {
        let name = &base[..at];
        let sel = &base[at + 2..base.len() - 1];
        let n: usize = sel.parse().map_err(|_| RevErr::Unknown)?;
        let refname = match name {
            "" => head_branch(repo).unwrap_or_else(|| "HEAD".into()),
            "HEAD" | "@" => "HEAD".into(),
            other => dwim_ref(repo, other).ok_or(RevErr::Unknown)?.0,
        };
        if !safe_ref_name(&refname) {
            return Err(RevErr::Unknown);
        }
        let log = read_log(repo, &refname).ok_or(RevErr::Unknown)?;
        let lines: Vec<&str> = log.lines().filter(|l| !l.is_empty()).collect();
        let line = lines
            .len()
            .checked_sub(n + 1)
            .and_then(|i| lines.get(i))
            .ok_or(RevErr::Unknown)?;
        let new = line.split(' ').nth(1).ok_or(RevErr::Unknown)?;
        return ObjectId::from_hex(algo, new).map_err(|_| RevErr::Unknown);
    }
    let base = if base == "@" { "HEAD" } else { base };
    let is_hex = !base.is_empty() && base.bytes().all(|b| b.is_ascii_hexdigit());
    if is_hex
        && base.len() == algo.hex_len()
        && let Ok(id) = ObjectId::from_hex(algo, &base.to_ascii_lowercase())
    {
        return Ok(id);
    }
    if let Some((_, id)) = dwim_ref(repo, base) {
        return Ok(id);
    }
    if is_hex && base.len() >= 4 && base.len() < algo.hex_len() {
        let prefix = base.to_ascii_lowercase();
        let matches: Vec<ObjectId> = all_object_ids(repo)
            .into_iter()
            .filter(|id| id.to_hex().starts_with(&prefix))
            .collect();
        return match matches.len() {
            1 => Ok(matches[0]),
            0 => Err(RevErr::Unknown),
            _ => Err(RevErr::Ambiguous(base.to_string())),
        };
    }
    Err(RevErr::Unknown)
}

/// Peels `id` until it is an object of type `want` (tags are dereferenced,
/// commits yield their tree), or fails.
fn peel_to(repo: &Repository, mut id: ObjectId, want: ObjectType) -> Result<ObjectId, RevErr> {
    loop {
        let obj = repo.read_object(&id).map_err(|_| RevErr::Unknown)?;
        if obj.object_type() == want {
            return Ok(id);
        }
        match obj {
            Object::Tag(t) => id = t.object,
            Object::Commit(c) if want == ObjectType::Tree => return Ok(c.tree),
            _ => return Err(RevErr::Unknown),
        }
    }
}

/// Dereferences tags until a non-tag object.
fn peel_tags(repo: &Repository, mut id: ObjectId) -> Result<ObjectId, RevErr> {
    loop {
        match repo.read_object(&id).map_err(|_| RevErr::Unknown)? {
            Object::Tag(t) => id = t.object,
            _ => return Ok(id),
        }
    }
}

/// Looks up `path` (slash-separated) inside the tree `tree`.
fn tree_lookup(repo: &Repository, tree: ObjectId, path: &str) -> Option<(FileMode, ObjectId)> {
    let mut cur = (FileMode::Tree, tree);
    for comp in path.split('/').filter(|c| !c.is_empty()) {
        if cur.0 != FileMode::Tree {
            return None;
        }
        let t = match repo.read_object(&cur.1).ok()? {
            Object::Tree(t) => t,
            _ => return None,
        };
        let e = t.get(comp.as_bytes())?;
        cur = (e.mode, e.id);
    }
    Some(cur)
}

/// Splits `:<path>` or `:<n>:<path>` into the stage and the path; `None` for a
/// revision that does not name an index entry.
fn split_stage(spec: &str) -> Option<(u8, &str)> {
    let rest = spec.strip_prefix(':')?;
    Some(match rest.split_once(':') {
        Some((n, p)) if n.len() == 1 && n.as_bytes()[0].is_ascii_digit() => {
            (n.as_bytes()[0] - b'0', p)
        }
        _ => (0, rest),
    })
}

/// Whether the path in `<rev>:<path>` is relative to the current directory. Any
/// other is relative to the root of the tree.
fn is_relative(path: &str) -> bool {
    path.starts_with("./") || path.starts_with("../")
}

/// The path in `<rev>:<path>` or `:<path>` from the root of the tree, resolving
/// one that [is relative](is_relative).
fn rev_path(repo: &Repository, path: &str) -> Result<String, RevErr> {
    if !is_relative(path) {
        return Ok(path.to_string());
    }
    let cwd = Cwd::of(repo).ok().filter(|cwd| cwd.inside).ok_or_else(|| {
        RevErr::BadRelativePath("relative path syntax can't be used outside working tree".into())
    })?;
    let found = cwd
        .locate(path)
        .ok_or_else(|| RevErr::BadRelativePath(cwd.outside(path.as_bytes())))?;
    String::from_utf8(found).map_err(|_| RevErr::Unknown)
}

/// Resolves a git revision expression to an object id: full or abbreviated
/// hex, ref names (with git's DWIM rules), `@`, `<ref>@{n}`, the `~<n>`,
/// `^<n>`, `^{<type>}` and `^{}` suffixes, `<rev>:<path>` and `:[<n>:]<path>`,
/// where a path starting with `./` or `../` is relative to the current
/// directory.
fn resolve(repo: &Repository, spec: &str) -> Result<ObjectId, RevErr> {
    if let Some((stage, path)) = split_stage(spec) {
        let path = rev_path(repo, path)?;
        let index = repo.index().map_err(|_| RevErr::Unknown)?;
        return index
            .entries
            .iter()
            .find(|e| e.stage == stage && e.path == path.as_bytes())
            .map(|e| e.id)
            .ok_or(RevErr::PathNotInIndex(path));
    }
    if let Some((rev, path)) = spec.split_once(':') {
        let id = resolve(repo, rev)?;
        let tree = peel_to(repo, id, ObjectType::Tree)?;
        let path = rev_path(repo, path)?;
        return tree_lookup(repo, tree, &path)
            .map(|(_, id)| id)
            .ok_or_else(|| RevErr::PathNotInTree {
                path,
                rev: rev.to_string(),
            });
    }
    // Split the base name from the navigation suffixes.
    let base_end = spec.find(['^', '~']).unwrap_or(spec.len());
    let mut id = resolve_base(repo, &spec[..base_end])?;
    let mut rest = &spec[base_end..];
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix("^{") {
            let close = r.find('}').ok_or(RevErr::Unknown)?;
            id = match &r[..close] {
                "" => peel_tags(repo, id)?,
                "object" => id,
                "commit" => peel_to(repo, id, ObjectType::Commit)?,
                "tree" => peel_to(repo, id, ObjectType::Tree)?,
                "blob" => peel_to(repo, id, ObjectType::Blob)?,
                "tag" => peel_to(repo, id, ObjectType::Tag)?,
                _ => return Err(RevErr::Unknown),
            };
            rest = &r[close + 1..];
        } else if let Some(r) = rest.strip_prefix('^') {
            let n_len = digits(r);
            let n: usize = if n_len == 0 {
                1
            } else {
                r[..n_len].parse().map_err(|_| RevErr::Unknown)?
            };
            let cid = peel_to(repo, id, ObjectType::Commit)?;
            id = if n == 0 {
                cid
            } else {
                let c = read_commit(repo, &cid).map_err(|_| RevErr::Unknown)?;
                *c.parents.get(n - 1).ok_or(RevErr::Unknown)?
            };
            rest = &r[n_len..];
        } else if let Some(r) = rest.strip_prefix('~') {
            let n_len = digits(r);
            let n: usize = if n_len == 0 {
                1
            } else {
                r[..n_len].parse().map_err(|_| RevErr::Unknown)?
            };
            id = peel_to(repo, id, ObjectType::Commit)?;
            for _ in 0..n {
                let c = read_commit(repo, &id).map_err(|_| RevErr::Unknown)?;
                id = *c.parents.first().ok_or(RevErr::Unknown)?;
            }
            rest = &r[n_len..];
        } else {
            return Err(RevErr::Unknown);
        }
    }
    Ok(id)
}

/// Resolves `spec` for a command that needs an existing object.
fn resolve_object(repo: &Repository, spec: &str) -> Result<ObjectId, Fail> {
    let id = resolve(repo, spec).map_err(|e| Fail::Fatal(e.object_message(spec)))?;
    if !repo.objects().contains(&id) && !repo.history().contains(&id) {
        return Err(Fail::Fatal(RevErr::Unknown.object_message(spec)));
    }
    Ok(id)
}

/// Resolves `spec` as a revision argument (git's "ambiguous argument" error).
fn resolve_rev(repo: &Repository, spec: &str) -> Result<ObjectId, Fail> {
    resolve(repo, spec).map_err(|e| Fail::Fatal(e.rev_message(spec)))
}

/// Resolves `spec` to a commit id (peeling tags).
fn resolve_commit(repo: &Repository, spec: &str) -> Result<ObjectId, Fail> {
    let id = resolve_rev(repo, spec)?;
    peel_to(repo, id, ObjectType::Commit).map_err(|_| Fail::Fatal(format!("{spec}: not a commit")))
}

/// Resolves `spec` to a tree id (peeling tags and commits).
fn resolve_tree(repo: &Repository, spec: &str) -> Result<ObjectId, Fail> {
    let id = resolve_object(repo, spec)?;
    peel_to(repo, id, ObjectType::Tree).map_err(|_| Fail::Fatal("not a tree object".into()))
}

// ---------------------------------------------------------------------------
// Identities and dates
// ---------------------------------------------------------------------------

/// The civil date for a day count since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Parses a `+hhmm`/`-hhmm` offset into seconds east of UTC.
fn tz_offset(tz: &[u8]) -> i64 {
    let s = std::str::from_utf8(tz).unwrap_or("+0000");
    let (sign, digits) = match s.as_bytes().first() {
        Some(b'-') => (-1, &s[1..]),
        Some(b'+') => (1, &s[1..]),
        _ => (1, s),
    };
    let n: i64 = digits.parse().unwrap_or(0);
    sign * ((n / 100) * 3600 + (n % 100) * 60)
}

/// Splits `time` (UTC seconds) shifted into `tz` into calendar fields:
/// (year, month, day, hour, minute, second, weekday with Sunday = 0).
fn local_fields(time: i64, tz: &[u8]) -> (i64, u32, u32, u32, u32, u32, u32) {
    let t = time + tz_offset(tz);
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let wd = (days + 4).rem_euclid(7) as u32;
    (
        y,
        m,
        d,
        (secs / 3600) as u32,
        ((secs % 3600) / 60) as u32,
        (secs % 60) as u32,
        wd,
    )
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// git's default date format: `Tue Nov 14 22:13:20 2023 +0000`.
fn fmt_date(sig: &Signature) -> String {
    let (y, mo, d, h, mi, s, wd) = local_fields(sig.time, &sig.tz);
    format!(
        "{} {} {d} {h:02}:{mi:02}:{s:02} {y} {}",
        WEEKDAYS[wd as usize],
        MONTHS[(mo - 1) as usize],
        String::from_utf8_lossy(&sig.tz)
    )
}

/// git's ISO-like date format: `2023-11-14 22:13:20 +0000`.
fn fmt_date_iso(sig: &Signature) -> String {
    let (y, mo, d, h, mi, s, _) = local_fields(sig.time, &sig.tz);
    format!(
        "{y}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} {}",
        String::from_utf8_lossy(&sig.tz)
    )
}

/// The author (`role = "AUTHOR"`) or committer (`"COMMITTER"`) to record, or
/// git's request to configure one (see [`Repository::identity`]).
fn ident(repo: &Repository, role: &str) -> Result<Signature, Fail> {
    let role = match role {
        "AUTHOR" => Role::Author,
        _ => Role::Committer,
    };
    Ok(repo.identity(role)?.signature)
}

/// git's commit-message cleanup for `-m`: paragraphs joined by a blank line,
/// trailing whitespace stripped, surrounding blank lines dropped, one final LF.
fn clean_message(paragraphs: &[String]) -> Vec<u8> {
    let joined = paragraphs.join("\n\n");
    let mut lines: Vec<&str> = joined.lines().map(str::trim_end).collect();
    // Collapse runs of blank lines and trim leading/trailing ones.
    let mut out: Vec<&str> = Vec::new();
    for l in lines.drain(..) {
        if l.is_empty() && out.last().is_none_or(|p: &&str| p.is_empty()) {
            continue;
        }
        out.push(l);
    }
    while out.last() == Some(&"") {
        out.pop();
    }
    let mut s = out.join("\n");
    if !s.is_empty() {
        s.push('\n');
    }
    s.into_bytes()
}

// ---------------------------------------------------------------------------
// init / clone
// ---------------------------------------------------------------------------

fn cmd_init(args: &[String]) -> CmdResult {
    const SYN: &str = "init [-q | --quiet] [--bare] [--separate-git-dir <git-dir>] [--object-format=<format>] [-b <branch-name> | --initial-branch=<branch-name>] [<directory>]";
    let mut quiet = false;
    let mut bare = false;
    let mut algo = HashAlgo::Sha1;
    let mut branch: Option<String> = None;
    let mut separate: Option<String> = None;
    let mut dir: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-q" | "--quiet" => quiet = true,
            "--bare" => bare = true,
            "-b" | "--initial-branch" => {
                i += 1;
                branch = Some(args.get(i).ok_or_else(|| usage("init", SYN))?.clone());
            }
            "--separate-git-dir" => {
                i += 1;
                separate = Some(args.get(i).ok_or_else(|| usage("init", SYN))?.clone());
            }
            _ if a.starts_with("--separate-git-dir=") => {
                separate = Some(a["--separate-git-dir=".len()..].to_string());
            }
            _ if a.starts_with("--initial-branch=") => {
                branch = Some(a["--initial-branch=".len()..].to_string());
            }
            _ if a.starts_with("--object-format=") => {
                algo = match &a["--object-format=".len()..] {
                    "sha1" => HashAlgo::Sha1,
                    "sha256" => HashAlgo::Sha256,
                    other => return Err(format!("unknown hash algorithm '{other}'").into()),
                };
            }
            _ if a.starts_with('-') => return Err(unknown_option("init", a, SYN)),
            _ => {
                if dir.is_some() {
                    return Err(usage("init", SYN));
                }
                dir = Some(a.to_string());
            }
        }
        i += 1;
    }
    let cwd = std::env::current_dir()?;
    let target = match &dir {
        Some(d) => cwd.join(d),
        None => cwd.clone(),
    };
    let env = Environment::from_process();
    if bare && separate.is_some() {
        return Err("options '--separate-git-dir' and '--bare' cannot be used together".into());
    }
    if env.work_tree.is_some() && (env.git_dir.is_none() || bare) {
        return Err(
            "GIT_WORK_TREE (or --work-tree=<directory>) not allowed without specifying \
             GIT_DIR (or --git-dir=<directory>)"
                .into(),
        );
    }
    // `GIT_DIR` is relative to the directory to initialize.
    let named = env.git_dir.as_ref().filter(|_| !bare || dir.is_none());
    let dot_git = target.join(".git");
    let git_dir = match (named, &separate) {
        (Some(named), _) => target.join(named),
        (None, _) if bare => target.clone(),
        // A `.git` file: this is the work tree of a repository elsewhere. One
        // that leads nowhere is an error, rather than something to replace.
        (None, _) if dot_git.is_file() => match Location::at(&target).map_err(plain)? {
            Some(location) => location.git_dir().to_path_buf(),
            None => dot_git.clone(),
        },
        (None, Some(path)) if !dot_git.exists() => cwd.join(path),
        (None, _) => dot_git.clone(),
    };
    let shown = |git_dir: &Path| {
        let dir = discovery::real_path(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
        format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR)
    };

    if git_dir.join("HEAD").is_file() {
        if separate.is_some() {
            return Err(
                "moving the git directory of an existing repository is not supported".into(),
            );
        }
        if !quiet {
            println!(
                "Reinitialized existing Git repository in {}",
                shown(&git_dir)
            );
        }
        return Ok(());
    }
    if let Some(b) = &branch
        && !puregit::refs::is_valid_ref_name(&format!("refs/heads/{b}"))
    {
        return Err(format!("invalid initial branch name: '{b}'").into());
    }
    // A git directory by another name than `.git` is taken for a bare
    // repository, unless it is said where the work tree is.
    let work = match (&env.work_tree, named) {
        _ if bare => None,
        (Some(work), _) => Some(cwd.join(work)),
        (None, Some(_)) if !git_dir.ends_with(".git") => None,
        _ => Some(target.clone()),
    };
    let repo = Repository::init_at(&git_dir, work, algo)?;
    if env.work_tree.is_some()
        && let Some(work) = repo.work_tree()
    {
        let work = discovery::real_path(work)?;
        let mut cfg = repo.config()?;
        cfg.set(
            "core",
            None,
            "worktree",
            &String::from_utf8_lossy(&path_bytes(&work)),
        );
        repo.write_config(&cfg)?;
    }
    let b = branch.unwrap_or_else(|| "main".into());
    std::fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{b}\n"))?;
    if separate.is_some() && named.is_none() {
        let mut line = b"gitdir: ".to_vec();
        line.extend_from_slice(&path_bytes(&discovery::real_path(&git_dir)?));
        line.push(b'\n');
        std::fs::create_dir_all(&target)?;
        std::fs::write(&dot_git, line)?;
    }
    if !quiet {
        println!("Initialized empty Git repository in {}", shown(&git_dir));
    }
    Ok(())
}

/// Creates a bare repository layout at `dir`.
fn init_bare(dir: &Path, algo: HashAlgo) -> CmdResult {
    Repository::init_at(dir, None, algo)?;
    Ok(())
}

fn cmd_clone(args: &[String]) -> CmdResult {
    const SYN: &str = "clone [<options>] [--] <repo> [<dir>]";
    let mut quiet = false;
    let mut bare = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "-q" | "--quiet" => quiet = true,
            "--bare" => bare = true,
            "--" => {}
            s if s.starts_with('-') => return Err(unknown_option("clone", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    let url = positional.first().ok_or_else(|| {
        Fail::Usage(format!(
            "fatal: You must specify a repository to clone.\n\nusage: git {SYN}"
        ))
    })?;
    let dir = match positional.get(1) {
        Some(d) => d.clone(),
        None => {
            let name = dir_from_url(url);
            if bare { format!("{name}.git") } else { name }
        }
    };

    if let Some(path) = local_clone_source(url) {
        return clone_local(url, &path, &dir, bare, quiet);
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return clone_http(url, &dir);
    }
    if url.starts_with("ssh://") || is_scp_like(url) {
        return clone_ssh(url, &dir);
    }
    Err(format!("repository '{url}' does not exist").into())
}

/// The local repository path a clone URL names (`file://` or a plain path to
/// an existing repository), if any.
fn local_clone_source(url: &str) -> Option<PathBuf> {
    let path = match url.strip_prefix("file://") {
        Some(rest) => {
            // `file:///C:/x` on Windows: drop the slash before the drive letter.
            let b = rest.as_bytes();
            if cfg!(windows) && b.len() > 2 && b[0] == b'/' && b[2] == b':' {
                PathBuf::from(&rest[1..])
            } else {
                PathBuf::from(rest)
            }
        }
        None => PathBuf::from(url),
    };
    matches!(Location::at(&path), Ok(Some(_))).then_some(path)
}

/// Copies every file under `src` into `dst` (creating directories).
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_tree(&e.path(), &to)?;
        } else if ty.is_file() {
            std::fs::copy(e.path(), &to)?;
        }
    }
    Ok(())
}

/// Clones a repository on the local filesystem: copies the object store,
/// maps the source's branches to `refs/remotes/origin/*` (or mirrors them for
/// `--bare`), copies tags, records the origin, and checks out the source's
/// current branch.
fn clone_local(url: &str, src: &Path, dir: &str, bare: bool, quiet: bool) -> CmdResult {
    let location = Location::at(src)
        .map_err(plain)?
        .ok_or_else(|| format!("repository '{url}' does not exist"))?;
    check_owner(&location, location.git_dir())?;
    let source = Repository::open_at(location)?;
    let dest = std::env::current_dir()?.join(dir);
    if dest.exists()
        && std::fs::read_dir(&dest)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true)
    {
        return Err(format!(
            "destination path '{dir}' already exists and is not an empty directory."
        )
        .into());
    }
    if !quiet {
        eprintln!(
            "Cloning into {}'{dir}'...",
            if bare { "bare repository " } else { "" }
        );
    }
    let git_dir = if bare {
        init_bare(&dest, source.algo())?;
        dest.clone()
    } else {
        Repository::init_with(&dest, source.algo())?;
        dest.join(".git")
    };
    copy_tree(&source.git_path("objects"), &git_dir.join("objects"))?;
    let mut repo = Repository::open(&dest)?;
    print_notices(&mut repo, true);

    let src_head = match source.refs().lookup("HEAD") {
        Ok(Reference::Symbolic(t)) => Some(t),
        _ => None,
    };
    let refs = source.refs().list()?;
    for (name, id) in &refs {
        let target = if let Some(b) = name.strip_prefix("refs/heads/") {
            if bare {
                name.clone()
            } else {
                format!("refs/remotes/origin/{b}")
            }
        } else if name.starts_with("refs/tags/") {
            name.clone()
        } else {
            continue;
        };
        repo.refs().update(&target, &Reference::Direct(*id))?;
    }

    // Like git, record a plain local path as an absolute path. Git for
    // Windows keeps the platform's `\` separators here.
    let stored_url = if url.starts_with("file://") {
        url.to_string()
    } else {
        std::env::current_dir()?.join(src).display().to_string()
    };
    let mut cfg = repo.config()?;
    cfg.set("remote", Some("origin"), "url", &stored_url);
    if !bare {
        cfg.set(
            "remote",
            Some("origin"),
            "fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        );
    }
    let branch = src_head
        .as_deref()
        .and_then(|h| h.strip_prefix("refs/heads/"))
        .filter(|b| refs.contains_key(&format!("refs/heads/{b}")))
        .map(String::from);
    if let Some(b) = &branch {
        std::fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{b}\n"))?;
        if !bare {
            cfg.set("branch", Some(b), "remote", "origin");
            cfg.set("branch", Some(b), "merge", &format!("refs/heads/{b}"));
            repo.refs().update(
                "refs/remotes/origin/HEAD",
                &Reference::Symbolic(format!("refs/remotes/origin/{b}")),
            )?;
        }
    }
    repo.write_config(&cfg)?;

    if let Some(b) = &branch
        && !bare
    {
        let id = refs[&format!("refs/heads/{b}")];
        repo.refs()
            .update(&format!("refs/heads/{b}"), &Reference::Direct(id))?;
        let commit = read_commit(&repo, &id)?;
        puregit::worktree::checkout_tree(&repo, &commit.tree, &dest)?;
        repo.read_tree(&commit.tree)?;
    }
    Ok(())
}

/// Whether `url` looks like an scp-style SSH target (`user@host:path`) rather
/// than a local path — i.e. it has a `:` before any `/`.
fn is_scp_like(url: &str) -> bool {
    match (url.find(':'), url.find('/')) {
        (Some(colon), Some(slash)) => colon < slash,
        (Some(_), None) => true,
        _ => false,
    }
}

#[cfg(feature = "ssh")]
fn clone_ssh(url: &str, dir: &str) -> CmdResult {
    use puregit::transport::ssh::SshTransport;
    let mut transport = SshTransport::from_url(url, HashAlgo::Sha1)?;
    if let Ok(pw) = std::env::var("GIT_SSH_PASSWORD") {
        transport = transport.with_password(pw);
    } else if let Ok(key) = std::env::var("GIT_SSH_KEY") {
        transport = transport.with_key(key, std::env::var("GIT_SSH_KEY_PASSPHRASE").ok());
    }
    let repo = puregit::client::clone(dir, &mut transport)?;
    println!(
        "Cloned into '{}' (HEAD {})",
        dir,
        repo.head_id()
            .map(|h| h.to_hex_short(8))
            .unwrap_or_else(|_| "unborn".into())
    );
    write_origin_config(&repo, url)?;
    Ok(())
}

/// Records `[remote "origin"]` (URL + default fetch refspec) in a freshly cloned
/// repository's config, so later fetches and `git lfs pull` know the origin.
#[cfg(any(feature = "http", feature = "ssh"))]
fn write_origin_config(repo: &Repository, url: &str) -> CmdResult {
    let mut cfg = repo.config()?;
    cfg.set("remote", Some("origin"), "url", url);
    cfg.set(
        "remote",
        Some("origin"),
        "fetch",
        &puregit::remote::Remote::default_fetch("origin").to_string_form(),
    );
    // Set the checked-out branch to track origin's matching branch.
    if let Ok(Reference::Symbolic(head_ref)) = repo.head()
        && let Some(branch) = head_ref.strip_prefix("refs/heads/")
    {
        cfg.set("branch", Some(branch), "remote", "origin");
        cfg.set("branch", Some(branch), "merge", &head_ref);
    }
    repo.write_config(&cfg)?;
    Ok(())
}

#[cfg(not(feature = "ssh"))]
fn clone_ssh(_url: &str, _dir: &str) -> CmdResult {
    Err("clone: this build lacks the `ssh` feature".into())
}

#[cfg(feature = "http")]
fn clone_http(url: &str, dir: &str) -> CmdResult {
    use puregit::transport::http::HttpTransport;
    let mut transport = HttpTransport::new(url.to_string(), HashAlgo::Sha1);
    let repo = puregit::client::clone(dir, &mut transport)?;
    println!(
        "Cloned into '{}' (HEAD {})",
        dir,
        repo.head_id()
            .map(|h| h.to_hex_short(8))
            .unwrap_or_else(|_| "unborn".into())
    );

    // Record the origin URL + default fetch refspec so `git lfs pull` and
    // future fetches know the origin.
    write_origin_config(&repo, url)?;

    // Best-effort: fetch any LFS objects the checkout left as pointers.
    match cmd_lfs_pull(&repo) {
        Ok(()) => {}
        Err(Fail::Fatal(e) | Fail::Usage(e) | Fail::Code(_, e)) => {
            eprintln!("warning: lfs pull skipped: {e}")
        }
    }
    Ok(())
}

#[cfg(not(feature = "http"))]
fn clone_http(_url: &str, _dir: &str) -> CmdResult {
    Err("clone: this build lacks the `http` feature".into())
}

/// Derives a directory name from a clone URL (last path segment, sans `.git`).
fn dir_from_url(url: &str) -> String {
    let trimmed = url.trim_end_matches(['/', '\\']);
    let trimmed = trimmed.strip_suffix("/.git").unwrap_or(trimmed);
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or("repo");
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

// ---------------------------------------------------------------------------
// hash-object / cat-file
// ---------------------------------------------------------------------------

fn cmd_hash_object(args: &[String]) -> CmdResult {
    const SYN: &str = "hash-object [-t <type>] [-w] [--path=<file> | --no-filters] [--stdin] \
                       [--] <file>...";
    let mut write = false;
    let mut stdin = false;
    let mut filters = true;
    let mut as_path: Option<String> = None;
    let mut only_files = false;
    let mut ty = ObjectType::Blob;
    let mut files = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            s if only_files => files.push(s.to_string()),
            "-w" => write = true,
            "--stdin" => stdin = true,
            "--no-filters" => filters = false,
            "--filters" => filters = true,
            "--path" => {
                i += 1;
                as_path = Some(
                    args.get(i)
                        .ok_or_else(|| usage("hash-object", SYN))?
                        .clone(),
                );
            }
            "--literally" => {}
            "--" => only_files = true,
            "-t" => {
                i += 1;
                let t = args.get(i).ok_or_else(|| usage("hash-object", SYN))?;
                ty = ObjectType::from_str(t)
                    .map_err(|_| Fail::Fatal(format!("invalid object type \"{t}\"")))?;
            }
            s if s.starts_with("--path=") => as_path = Some(s["--path=".len()..].to_string()),
            s if s.starts_with('-') => return Err(unknown_option("hash-object", s, SYN)),
            s => files.push(s.to_string()),
        }
        i += 1;
    }
    if as_path.is_some() && !filters {
        return Err(Fail::Usage(format!(
            "error: Can't use --path with --no-filters\nusage: git {SYN}"
        )));
    }
    let repo = open_here().ok();
    if write && repo.is_none() {
        return Err(open_here().err().unwrap());
    }
    // Content with a path is what a file there would be staged as. (Outside a
    // repository there are no rules to go by.)
    let cwd = match &repo {
        Some(repo) => Some(Cwd::of(repo)?),
        None => None,
    };
    let converted = |path: &str, content: Vec<u8>| -> Result<Vec<u8>, Fail> {
        match (&repo, &cwd) {
            (Some(repo), Some(cwd)) if filters && ty == ObjectType::Blob => {
                let at = cwd.locate(path).unwrap_or_else(|| path.as_bytes().to_vec());
                Ok(repo.convert_to_repository(&at, &content, write)?)
            }
            _ => Ok(content),
        }
    };
    let algo = repo.as_ref().map(|r| r.algo()).unwrap_or(HashAlgo::Sha1);
    let mut inputs = Vec::new();
    if stdin {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf)?;
        inputs.push(match &as_path {
            Some(path) => converted(path, buf)?,
            None => buf,
        });
    }
    for f in &files {
        let content = std::fs::read(f).map_err(|_| {
            Fail::Fatal(format!(
                "could not open '{f}' for reading: No such file or directory"
            ))
        })?;
        inputs.push(converted(as_path.as_ref().unwrap_or(f), content)?);
    }
    let mut out = String::new();
    for content in inputs {
        // A non-blob payload must parse as that type (git's validation).
        if ty != ObjectType::Blob {
            Object::parse(algo, ty, &content).map_err(|_| Fail::Fatal(format!("corrupt {ty}")))?;
        }
        let id = match (&repo, write) {
            (Some(r), true) => r.write_object(ty, &content)?,
            _ => puregit::hash::hash_object(algo, ty, &content),
        };
        out.push_str(&format!("{id}\n"));
    }
    emit(out.as_bytes());
    Ok(())
}

/// The `ls-tree`-style lines for a tree (used by `cat-file -p` and `ls-tree`).
fn tree_lines(tree: &Tree) -> String {
    let mut s = String::new();
    for e in &tree.entries {
        s.push_str(&format!(
            "{:06o} {} {}\t{}\n",
            mode_num(e.mode),
            mode_kind(e.mode),
            e.id,
            quote_path(&e.name)
        ));
    }
    s
}

fn cmd_cat_file(args: &[String]) -> CmdResult {
    const SYN: &str = "cat-file <type> <object>\n   or: git cat-file (-e | -p) <object>\n   or: git cat-file (-t | -s) <object>\n   or: git cat-file (--batch | --batch-check) [--batch-all-objects]";
    let mut flag: Option<&str> = None;
    let mut batch: Option<(bool, Option<String>)> = None;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "-t" | "-s" | "-p" | "-e" => flag = Some(a.as_str()),
            "--batch" => batch = Some((true, None)),
            "--batch-check" => batch = Some((false, None)),
            s if s.starts_with("--batch=") => batch = Some((true, Some(s[8..].to_string()))),
            s if s.starts_with("--batch-check=") => {
                batch = Some((false, Some(s["--batch-check=".len()..].to_string())))
            }
            s if s.starts_with('-') => return Err(unknown_option("cat-file", s, SYN)),
            s => positional.push(s),
        }
    }
    if let Some((contents, fmt)) = batch {
        if !positional.is_empty() || flag.is_some() {
            return Err(usage("cat-file", SYN));
        }
        return cat_file_batch(contents, fmt.as_deref());
    }
    let (flag, spec) = match (flag, positional.as_slice()) {
        (Some(f), [spec]) => (f, *spec),
        (None, [ty, spec]) => (*ty, *spec),
        _ => return Err(usage("cat-file", SYN)),
    };
    let repo = open_here()?;
    if flag == "-e" {
        return match resolve(&repo, spec) {
            Ok(id) if repo.objects().contains(&id) => Ok(()),
            Ok(_) => Err(Fail::Code(1, String::new())),
            Err(e) => Err(Fail::Fatal(e.object_message(spec))),
        };
    }
    let id = resolve_object(&repo, spec)?;
    let (ty, payload) = read_raw(&repo, &id)?;
    match flag {
        "-t" => println!("{ty}"),
        "-s" => println!("{}", payload.len()),
        "-p" => match ty {
            ObjectType::Tree => emit(tree_lines(&Tree::parse(repo.algo(), &payload)?).as_bytes()),
            _ => emit(&payload),
        },
        want => {
            let want_ty = ObjectType::from_str(want)
                .map_err(|_| Fail::Fatal(format!("invalid object type \"{want}\"")))?;
            let peeled = peel_to(&repo, id, want_ty)
                .map_err(|_| Fail::Fatal(format!("git cat-file {spec}: bad file")))?;
            let (_, payload) = read_raw(&repo, &peeled)?;
            emit(&payload);
        }
    }
    Ok(())
}

/// `cat-file --batch[=<fmt>]` / `--batch-check[=<fmt>]`: for each name on
/// stdin print `<oid> <type> <size>` (or the custom format), followed for
/// `--batch` by the contents and a LF. Unresolvable names print
/// `<name> missing`.
fn cat_file_batch(contents: bool, fmt: Option<&str>) -> CmdResult {
    use std::io::BufRead;
    let repo = open_here()?;
    let fmt = fmt.unwrap_or("%(objectname) %(objecttype) %(objectsize)");
    let mut out = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let name = line.trim_end_matches('\r');
        let found = resolve(&repo, name);
        if let Err(RevErr::BadRelativePath(message)) = found {
            emit(&out);
            return Err(Fail::Fatal(message));
        }
        let found = found
            .ok()
            .and_then(|id| read_raw(&repo, &id).ok().map(|(ty, p)| (id, ty, p)));
        match found {
            Some((id, ty, payload)) => {
                let header = fmt
                    .replace("%(objectname)", &id.to_hex())
                    .replace("%(objecttype)", ty.as_str())
                    .replace("%(objectsize)", &payload.len().to_string())
                    .replace("%(rest)", "");
                out.extend_from_slice(header.as_bytes());
                out.push(b'\n');
                if contents {
                    out.extend_from_slice(&payload);
                    out.push(b'\n');
                }
            }
            None => out.extend_from_slice(format!("{name} missing\n").as_bytes()),
        }
    }
    emit(&out);
    Ok(())
}

// ---------------------------------------------------------------------------
// rev-parse
// ---------------------------------------------------------------------------

fn cmd_rev_parse(args: &[String]) -> CmdResult {
    let mut verify = false;
    let mut quiet = false;
    let mut short: Option<usize> = None;
    let mut abbrev_ref = false;
    let mut full_name = false;
    let mut out = String::new();
    let mut revs = Vec::new();
    let repo = open_here();
    let mut format = PathFormat::Default;
    let mut args = args.iter();

    while let Some(a) = args.next() {
        match a.as_str() {
            "--verify" => verify = true,
            "-q" | "--quiet" => quiet = true,
            "--short" => short = Some(7),
            "--abbrev-ref" => abbrev_ref = true,
            "--symbolic-full-name" => full_name = true,
            "--path-format=absolute" => format = PathFormat::Absolute,
            "--path-format=relative" => format = PathFormat::Relative,
            "--git-dir" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", show_git_dir(r, format)?));
            }
            "--absolute-git-dir" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", show_git_dir(r, PathFormat::Absolute)?));
            }
            "--git-common-dir" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", show_git_path(r, "", format)?));
            }
            "--git-path" => {
                let name = args.next().ok_or("--git-path requires an argument")?;
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", show_git_path(r, name, format)?));
            }
            "--is-inside-git-dir" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                let real = |p: &Path| discovery::real_path(p);
                let inside = std::env::current_dir()?.starts_with(r.git_dir())
                    || real(Path::new("."))?.starts_with(real(r.git_dir())?);
                out.push_str(if inside { "true\n" } else { "false\n" });
            }
            "--is-inside-work-tree" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(if Cwd::of(r)?.inside {
                    "true\n"
                } else {
                    "false\n"
                });
            }
            "--show-prefix" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                let cwd = Cwd::of(r)?;
                out.push_str(&format!("{}\n", String::from_utf8_lossy(&cwd.prefix)));
            }
            "--show-cdup" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                let cwd = Cwd::of(r)?;
                if cwd.inside {
                    let up = cwd.prefix.iter().filter(|&&b| b == b'/').count();
                    out.push_str(&format!("{}\n", "../".repeat(up)));
                } else if r.work_tree().is_some() {
                    out.push_str(&format!("{}\n", cwd.root_name()));
                }
                // Without a work tree there is no way up to it: git prints
                // nothing at all, not even an empty line.
            }
            "--show-toplevel" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                Cwd::in_work_tree(r)?;
                let root = r.work_tree().unwrap_or(r.git_dir());
                let shown = match format {
                    PathFormat::Relative => relative_path(root)?,
                    _ => absolute_path(root),
                };
                out.push_str(&format!("{shown}\n"));
            }
            "--is-bare-repository" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(if r.is_bare() { "true\n" } else { "false\n" });
            }
            "--show-object-format" => {
                let r = repo.as_ref().map_err(|_| open_here().err().unwrap())?;
                out.push_str(&format!("{}\n", r.algo().name()));
            }
            s if s.starts_with("--short=") => {
                let n: usize = s[8..]
                    .parse()
                    .map_err(|_| Fail::Fatal(format!("bad --short value: {}", &s[8..])))?;
                short = Some(n);
            }
            s if s.starts_with("--") => {
                return Err(Fail::Fatal(format!("unknown option {s}")));
            }
            s => revs.push(s.to_string()),
        }
    }
    if short.is_some() && !verify && revs.len() <= 1 {
        // `--short` implies `--verify`.
        verify = true;
    }
    if revs.is_empty() {
        if verify {
            if quiet {
                return Err(Fail::Code(1, String::new()));
            }
            return Err("Needed a single revision".into());
        }
        emit(out.as_bytes());
        return Ok(());
    }
    let repo = repo?;
    if verify && revs.len() > 1 {
        return Err("Needed a single revision".into());
    }
    for spec in &revs {
        if abbrev_ref || full_name {
            let base = spec.as_str();
            let full = if base == "HEAD" || base == "@" {
                // An unborn HEAD does not resolve, so it has no name either.
                match (repo.refs().lookup("HEAD"), repo.head_id()) {
                    (_, Err(_)) => None,
                    (Ok(Reference::Symbolic(t)), _) => Some(t),
                    _ => Some("HEAD".to_string()),
                }
            } else {
                dwim_ref_name(&repo, base)
            };
            match full {
                Some(f) => {
                    let shown = if abbrev_ref {
                        shorten_ref(&f)
                    } else if f == "HEAD" {
                        // A detached HEAD has no symbolic full name.
                        continue;
                    } else {
                        f
                    };
                    out.push_str(&format!("{shown}\n"));
                }
                None => {
                    out.push_str(&format!("{spec}\n"));
                    emit(out.as_bytes());
                    return Err(RevErr::Unknown.rev_message(spec).into());
                }
            }
            continue;
        }
        match resolve(&repo, spec) {
            Ok(id) if !verify || repo.objects().contains(&id) => {
                let shown = match short {
                    Some(n) => abbrev_len(&repo, &id, n),
                    None => id.to_hex(),
                };
                out.push_str(&format!("{shown}\n"));
            }
            Err(RevErr::BadRelativePath(message)) => {
                emit(out.as_bytes());
                return Err(Fail::Fatal(message));
            }
            other => {
                emit(out.as_bytes());
                if verify {
                    if quiet {
                        return Err(Fail::Code(1, String::new()));
                    }
                    return Err("Needed a single revision".into());
                }
                // git echoes the unresolvable argument (taking it for a path).
                println!("{spec}");
                let msg = match other {
                    Err(e) => e.rev_message(spec),
                    Ok(_) => RevErr::Unknown.rev_message(spec),
                };
                return Err(msg.into());
            }
        }
    }
    emit(out.as_bytes());
    Ok(())
}

/// How `rev-parse` prints the path of a directory (`--path-format`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PathFormat {
    /// Whatever git has always printed for it.
    Default,
    Absolute,
    Relative,
}

/// The real path of `path`, with `/` separators.
fn absolute_path(path: &Path) -> String {
    let path = discovery::real_path(path).unwrap_or_else(|_| path.to_path_buf());
    String::from_utf8_lossy(&path_bytes(&path)).into_owned()
}

/// `path` as seen from the current directory.
fn relative_path(path: &Path) -> Result<String, Fail> {
    let here = absolute_path(Path::new(".")) + "/";
    // What does not exist cannot be resolved, but the directory it is in can.
    let there = match (path.exists(), path.parent(), path.file_name()) {
        (false, Some(dir), Some(name)) => {
            format!("{}/{}", absolute_path(dir), name.to_string_lossy())
        }
        _ => absolute_path(path),
    };
    let relative = Cwd::relative_to(there.trim_start_matches('/').as_bytes(), here.as_bytes());
    Ok(String::from_utf8_lossy(&relative).into_owned())
}

/// The git directory as `rev-parse --git-dir` prints it: relative if that is
/// `.git` or `.`, as it was given in `GIT_DIR`, and absolute otherwise.
fn show_git_dir(repo: &Repository, format: PathFormat) -> Result<String, Fail> {
    let dir = repo.git_dir();
    match format {
        PathFormat::Absolute => return Ok(absolute_path(dir)),
        PathFormat::Relative => return relative_path(dir),
        PathFormat::Default => {}
    }
    let location = repo.location();
    if let Some(named) = Environment::from_process().git_dir
        && location.gitfile().is_none()
        && Cwd::of(repo)?.prefix.is_empty()
    {
        return Ok(named.display().to_string());
    }
    let cwd = std::env::current_dir()?;
    Ok(match dir.strip_prefix(&cwd) {
        // A path that a file led to is never abbreviated.
        Ok(rel) if location.gitfile().is_none() => match rel.as_os_str().is_empty() {
            true => ".".into(),
            false => rel.display().to_string(),
        },
        _ => absolute_path(dir),
    })
}

/// Where the file `name` of the git directory is, as `rev-parse --git-path`
/// prints it; for an empty `name`, the common directory (`--git-common-dir`).
fn show_git_path(repo: &Repository, name: &str, format: PathFormat) -> Result<String, Fail> {
    let path = match name {
        "" => repo.common_dir().to_path_buf(),
        _ => repo.git_path(name),
    };
    match format {
        PathFormat::Absolute => return Ok(absolute_path(&path)),
        PathFormat::Relative => return relative_path(&path),
        PathFormat::Default => {}
    }
    // Relative to the git directory, as that is printed, except that in a
    // subdirectory of the work tree `.git` is given relative to there.
    let Ok(rel) = path.strip_prefix(repo.git_dir()) else {
        return Ok(String::from_utf8_lossy(&path_bytes(&path)).into_owned());
    };
    let cwd = Cwd::of(repo)?;
    let ordinary = cwd.inside
        && Environment::from_process().git_dir.is_none()
        && repo.git_dir() == cwd.root.join(".git");
    let base = match ordinary {
        true => {
            let up = cwd.prefix.iter().filter(|&&b| b == b'/').count();
            format!("{}.git", "../".repeat(up))
        }
        false => show_git_dir(repo, format)?,
    };
    let rel = String::from_utf8_lossy(&path_bytes(rel)).into_owned();
    Ok(match (base.as_str(), rel.as_str()) {
        (_, "") => base,
        (".", _) => rel,
        _ => format!("{base}/{rel}"),
    })
}

/// The shortest unambiguous display form of a full ref name.
fn shorten_ref(full: &str) -> String {
    for p in ["refs/heads/", "refs/tags/", "refs/remotes/"] {
        if let Some(s) = full.strip_prefix(p) {
            return s.to_string();
        }
    }
    full.strip_prefix("refs/").unwrap_or(full).to_string()
}

// ---------------------------------------------------------------------------
// Index manipulation: add / rm / mv / ls-files / write-tree / read-tree
// ---------------------------------------------------------------------------

/// Where the current directory lies in a repository, which is what every path
/// on the command line is relative to.
///
/// The CLI's paths come from the user relative to the *current directory*
/// (or absolute), while the index, trees and [`WorkDir`] all name paths
/// relative to the work-tree root. [`Cwd::spec`] turns the former into the
/// latter, and [`Cwd::relative`] turns a repository path back into the
/// form to print for the user.
struct Cwd {
    /// The work-tree root (the git directory of a bare repository).
    root: PathBuf,
    /// The current directory relative to `root`: `/`-separated with a
    /// trailing `/`, or empty at the root itself.
    prefix: Vec<u8>,
    /// Whether the current directory is in the work tree at all, rather than
    /// in a bare repository or inside `.git`.
    inside: bool,
}

/// The bytes of a path, `/`-separated, as repository paths are written. On
/// Unix this is the path verbatim (a backslash is an ordinary filename
/// character there); on Windows `\` is a separator and becomes `/`.
fn path_bytes(p: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        p.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        p.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

/// The reverse of [`path_bytes`]. (Where the system insists on it, a path that
/// is not Unicode is made so; there is no file of that name then.)
fn os_path(path: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(path))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(lossy(path).into_owned())
    }
}

/// A path or argument as text for a message.
fn lossy(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

impl Cwd {
    /// Locates the current directory in `repo`.
    ///
    /// The system reports the current directory by its real path, so one
    /// entered through a symbolic link resolves to where it really is, as in
    /// git.
    fn of(repo: &Repository) -> Result<Cwd, Fail> {
        let outside = |root: &Path| Cwd {
            root: root.to_path_buf(),
            prefix: Vec::new(),
            inside: false,
        };
        let Some(work) = repo.work_tree() else {
            return Ok(outside(repo.git_dir()));
        };
        let cwd = std::env::current_dir()?;
        if cwd.starts_with(repo.git_dir()) {
            return Ok(outside(work));
        }
        // `Repository::open` searched upward from the current directory, so
        // the root is normally a literal prefix of it.
        let rel = match cwd.strip_prefix(work) {
            Ok(rel) => path_bytes(rel),
            Err(_) => match (cwd.canonicalize(), work.canonicalize()) {
                (Ok(c), Ok(w)) => match c.strip_prefix(&w) {
                    Ok(rel) => path_bytes(rel),
                    Err(_) => return Ok(outside(work)),
                },
                _ => return Ok(outside(work)),
            },
        };
        let mut prefix = rel;
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        Ok(Cwd {
            root: work.to_path_buf(),
            prefix,
            inside: true,
        })
    }

    /// [`Cwd::of`] for a command that needs a work tree: a fatal error in a
    /// bare repository or inside `.git`.
    ///
    /// If the current directory is not in the work tree, which then is one that
    /// `GIT_WORK_TREE` or `core.worktree` names, paths start at its root.
    fn in_work_tree(repo: &Repository) -> Result<Cwd, Fail> {
        if !repo.work_tree().is_some_and(Path::is_dir) {
            return Err("this operation must be run in a work tree".into());
        }
        Cwd::of(repo)
    }

    /// The root as git prints it (with `/` separators on Windows too).
    fn root_name(&self) -> String {
        String::from_utf8_lossy(&path_bytes(&self.root)).into_owned()
    }

    /// Resolves a pathspec given on the command line to a repository path.
    ///
    /// The result has no `.`, `..` or empty components; a trailing `/` is
    /// kept (and added for `dir/.`), since it says the path must be a
    /// directory (see [`under`]). Empty means the work-tree root. An empty
    /// argument, or a path outside the work tree, is git's fatal error.
    fn spec(&self, arg: impl AsRef<[u8]>) -> Result<Vec<u8>, Fail> {
        let arg = arg.as_ref();
        if arg.is_empty() {
            return Err(
                "empty string is not a valid pathspec. please use . instead if you meant \
                 to match all paths"
                    .into(),
            );
        }
        self.locate(arg)
            .ok_or_else(|| format!("{}: {}", lossy(arg), self.outside(arg)).into())
    }

    /// git's complaint about a path that is not in the work tree.
    fn outside(&self, arg: &[u8]) -> String {
        let (arg, root) = (lossy(arg), self.root_name());
        format!("'{arg}' is outside repository at '{root}'")
    }

    /// The lookup behind [`Cwd::spec`]: `None` if `arg` is outside the work
    /// tree. `..` is resolved textually, as git does, so a path never depends
    /// on what a symbolic link along it points at.
    fn locate(&self, arg: impl AsRef<[u8]>) -> Option<Vec<u8>> {
        self.locate_from(arg.as_ref()).map(|(path, _)| path)
    }

    /// [`Cwd::locate`], also returning how much of the path is the current
    /// directory's (see [`puregit::pathspec::normalize`]).
    fn locate_from(&self, arg: &[u8]) -> Option<(Vec<u8>, usize)> {
        let mut arg = arg.to_vec();
        if cfg!(windows) {
            for b in arg.iter_mut().filter(|b| **b == b'\\') {
                *b = b'/';
            }
        }
        let as_path = os_path(&arg);
        if !arg.starts_with(b"/") && !as_path.is_absolute() {
            return pathspec::normalize(&self.prefix, &arg);
        }
        let mut path = self.strip_root(&as_path)?;
        // Taking the path apart has dropped the end that says "a directory".
        if matches!(arg.rsplit(|&b| b == b'/').next(), Some(b"" | b"." | b"..")) {
            path.push(b'/');
        }
        pathspec::normalize(b"", &path)
    }

    /// Parses pathspecs given on the command line, wildcards and magic
    /// included, for matching against repository paths. A malformed one, or one
    /// outside the work tree, is git's fatal error.
    ///
    /// Without any, the result selects everything. If all of them are of the
    /// `:(exclude)` sort it selects everything else, in the whole work tree; see
    /// [`Pathspec::or_beneath`] for the commands that keep to the current
    /// directory then.
    fn pathspec<S: AsRef<[u8]>>(&self, args: &[S]) -> Result<Pathspec, Fail> {
        let mut items = Vec::new();
        for arg in args {
            let arg = arg.as_ref();
            let (magic, rest) =
                pathspec::Magic::split(arg).map_err(|e| Fail::Fatal(e.to_string()))?;
            let (path, fixed) = if magic.top {
                (path_bytes(&os_path(rest)), 0)
            } else {
                self.locate_from(rest)
                    .ok_or_else(|| format!("{}: {}", lossy(arg), self.outside(rest)))?
            };
            items.push(PathspecItem::new(arg, magic, path, fixed));
        }
        Ok(Pathspec::from_items(items))
    }

    /// The part of an absolute path below the work-tree root, or `None` if it
    /// is not in the work tree.
    ///
    /// The root may be spelled through symbolic links (`/tmp` on macOS, a
    /// linked home directory), so when it is not a literal prefix, the
    /// shortest leading part of the path that *is* the root directory counts.
    fn strip_root(&self, arg: &Path) -> Option<Vec<u8>> {
        use std::path::Component;
        let mut path = PathBuf::new();
        for c in arg.components() {
            match c {
                Component::CurDir => {}
                Component::ParentDir => {
                    path.pop();
                }
                c => path.push(c),
            }
        }
        if let Ok(rest) = path.strip_prefix(&self.root) {
            return Some(path_bytes(rest));
        }
        let root = self.root.canonicalize().ok()?;
        let leading: Vec<&Path> = path.ancestors().collect();
        leading
            .into_iter()
            .rev()
            .find(|a| a.canonicalize().is_ok_and(|a| a == root))
            .and_then(|a| path.strip_prefix(a).ok())
            .map(path_bytes)
    }

    /// A repository path as seen from the current directory (`../a`, `b`);
    /// the current directory itself is `./`, and one above it ends in `/`.
    fn relative(&self, path: &[u8]) -> Vec<u8> {
        Cwd::relative_to(path, &self.prefix)
    }

    /// [`Cwd::relative`] for a current directory `prefix` (`""` or `a/b/`).
    fn relative_to(path: &[u8], prefix: &[u8]) -> Vec<u8> {
        let mut here = prefix
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty())
            .peekable();
        let mut there = path.split(|&b| b == b'/').peekable();
        while here.peek().is_some() && here.peek() == there.peek() {
            here.next();
            there.next();
        }
        let mut out = b"../".repeat(here.count());
        out.extend_from_slice(&there.collect::<Vec<_>>().join(&b'/'));
        if out.is_empty() {
            out.extend_from_slice(b"./");
        }
        out
    }
}

/// Opens the work tree `work` for race-free access
/// ([`puregit::worktree_fs::WorkDir`]): every repository path is then looked
/// up beneath this handle with symbolic links refused at each component, so
/// no command here can be led outside the work tree by a directory that is
/// (or is swapped for) a link.
fn open_work_dir(work: &Path) -> Result<WorkDir, Fail> {
    Ok(WorkDir::open(work)?)
}

/// What the work tree holds at the repository path `spec` (see
/// [`Cwd::spec`]), looked up through `wd` without following links — as
/// git's own `lstat` does. The empty spec is the work-tree root, a directory.
///
/// `None` when nothing is there, when a leading directory is a symbolic link
/// (git calls such a path "beyond a symbolic link": it is not in the work
/// tree), or when a spec ending in `/` names something other than a directory.
fn spec_kind(wd: &WorkDir, spec: impl AsRef<[u8]>) -> Option<FileType> {
    let spec = spec.as_ref();
    if spec.is_empty() {
        return Some(FileType::Directory);
    }
    let name = spec.strip_suffix(b"/").unwrap_or(spec);
    let kind = wd.kind(name).ok().flatten()?;
    (name.len() == spec.len() || kind == FileType::Directory).then_some(kind)
}

/// Whether `path` is `spec` itself or lies under the directory `spec`. A spec
/// ending in `/` names a directory, so it does not match a file of that name.
fn under(path: &[u8], spec: impl AsRef<[u8]>) -> bool {
    let spec = spec.as_ref();
    if spec.is_empty() || spec.ends_with(b"/") {
        return path.starts_with(spec);
    }
    path.strip_prefix(spec)
        .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
}

/// Whether `path` is selected by `specs`; no specs at all select everything.
fn selected(path: &[u8], specs: &[Vec<u8>]) -> bool {
    specs.is_empty() || specs.iter().any(|s| under(path, s))
}

/// Refuses a spec that reaches through a symbolic link: what lies behind the
/// link is not in the work tree under that name (git's fatal error).
fn check_beyond_symlink(wd: &WorkDir, arg: &str, spec: &[u8]) -> CmdResult {
    let name = spec.strip_suffix(b"/").unwrap_or(spec);
    for (i, _) in name.iter().enumerate().filter(|(_, b)| **b == b'/') {
        if spec_kind(wd, &name[..i]) == Some(FileType::Symlink) {
            return Err(format!("pathspec '{arg}' is beyond a symbolic link").into());
        }
    }
    Ok(())
}

/// `check-ignore <path>...` — prints each path that the repository's ignore
/// rules (`core.excludesFile`, `info/exclude`, and every `.gitignore`) exclude,
/// and exits 1 when none is. Paths are relative to the current directory and
/// are printed as given (quoted like any other path). They are names, not
/// patterns: of all pathspec magic only `:(top)` has a meaning here. A path
/// that is a directory on disk (or is written with a trailing `/`) is checked
/// as a directory; like git, a symbolic link to a directory is a link, not a
/// directory, and is never followed.
fn cmd_check_ignore(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "check-ignore [<options>] <pathname>...";
    let mut paths = Vec::new();
    for a in args {
        match &lossy(a)[..] {
            "--" => {}
            s if s.starts_with('-') => return Err(unknown_option("check-ignore", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    if paths.is_empty() {
        return Err(Fail::Fatal("no path specified".into()));
    }
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let wd = open_work_dir(&cwd.root)?;
    // Every path is checked before anything is printed, as in git.
    let mut specs = Vec::new();
    for (p, item) in paths.iter().zip(cwd.pathspec(&paths)?.items()) {
        let magic = item.magic();
        for (used, name) in [
            (magic.exclude, "'exclude' (mnemonic: '!')"),
            (magic.literal, "'literal'"),
            (magic.glob, "'glob'"),
            (magic.icase, "'icase'"),
        ] {
            if used {
                return Err(format!(
                    "{}: pathspec magic not supported by this command: {name}",
                    lossy(p)
                )
                .into());
            }
        }
        check_beyond_symlink(&wd, &lossy(p), item.path())?;
        specs.push((*p, item.path().to_vec()));
    }
    let ignore = repo.ignore()?;
    let mut any = false;
    for (p, spec) in &specs {
        let is_dir = spec.ends_with(b"/") || spec_kind(&wd, spec) == Some(FileType::Directory);
        if ignore.is_path_ignored(spec, is_dir) {
            println!("{}", quote_path(p));
            any = true;
        }
    }
    if any {
        Ok(())
    } else {
        Err(Fail::Code(1, String::new()))
    }
}

/// The directories leading to `path`, outermost first, without the `/`.
fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .map(|(i, _)| &path[..i])
}

/// Splits clustered single-letter options (`-nv`) into one argument each. Only
/// those made of `letters` alone are taken apart; anything else, and whatever
/// follows `--`, is left for the caller to judge.
fn split_flags(args: &[Vec<u8>], letters: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut only_paths = false;
    for a in args {
        only_paths |= a == b"--";
        match a.strip_prefix(b"-") {
            Some(flags) if !only_paths && flags.iter().all(|c| letters.as_bytes().contains(c)) => {
                if flags.is_empty() {
                    out.push(a.clone());
                }
                out.extend(flags.iter().map(|c| vec![b'-', *c]));
            }
            _ => out.push(a.clone()),
        }
    }
    out
}

/// Whether to print the hints that `advice.<name>` controls, which
/// `GIT_ADVICE=0` turns off all at once.
fn advice(repo: &Repository, name: &str) -> Result<bool, Fail> {
    let on = std::env::var("GIT_ADVICE").map_or(Some(true), |v| status_bool(&v));
    Ok(on != Some(false) && StatusConfig::load(repo).bool("advice", name)? != Some(false))
}

/// `add [-A | -u | --renormalize] [-f] [-n] [-N] [-v] <pathspec>...` — stages files, or their
/// deletion. Pathspecs are relative to the current directory; `-A` and `-u`
/// without any stage the whole work tree, wherever they are run from.
///
/// - `-u` touches tracked files only;
/// - `--renormalize` does so as well, and stages them all as if they were new,
///   for when the settings or attributes about line endings have changed;
/// - `-f` also adds ignored files;
/// - `-N` records only that new files will be added, not their content;
/// - `-n` stages nothing and, like `-v`, prints what is (or would be) done.
///
/// A pathspec that matches nothing is an error, and then nothing is staged.
/// Naming an ignored file is one as well (exit 1), but the other files are
/// staged all the same.
fn cmd_add(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "add [<options>] [--] <pathspec>...";
    let (mut all, mut update, mut force) = (false, false, false);
    let (mut dry_run, mut verbose, mut intent) = (false, false, false);
    let mut renormalize = false;
    let mut only_paths = false;
    let mut paths = Vec::new();
    let args = split_flags(args, "AufnvN");
    for a in &args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "-A" | "--all" => all = true,
            "-u" | "--update" => update = true,
            "--renormalize" => renormalize = true,
            "-f" | "--force" => force = true,
            "-n" | "--dry-run" => dry_run = true,
            "-v" | "--verbose" => verbose = true,
            "-N" | "--intent-to-add" => intent = true,
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("add", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    if all && update {
        return Err("options '-u/--update' and '-A/--all' cannot be used together".into());
    }
    let update = update || renormalize;
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let spec = cwd.pathspec(&paths)?;
    if paths.is_empty() && !all && !update {
        eprintln!("Nothing specified, nothing added.");
        if advice(&repo, "addEmptyPathspec")? {
            eprintln!(
                "hint: Maybe you wanted to say 'git add .'?\n\
                 hint: Disable this message with \
                 \"git config set advice.addEmptyPathspec false\""
            );
        }
        return Ok(());
    }
    let wd = open_work_dir(&cwd.root)?;
    let index = repo.index()?;
    let tracked: BTreeMap<&[u8], u32> = index
        .entries
        .iter()
        .map(|e| (&e.path[..], e.mode))
        .collect();
    let is_gitlink = |mode: u32| mode & 0o170000 == 0o160000;

    // Of a submodule only the commit it is at can be staged.
    let mut options = puregit::status::StatusOptions::new()
        .with_renames(None)
        .with_ignore_submodules(Some(IgnoreSubmodules::Dirty));
    options.untracked = if update {
        puregit::status::UntrackedFiles::No
    } else {
        puregit::status::UntrackedFiles::All
    };
    let status = puregit::status::status_with(&repo, &options)?;
    // What is there to add: files, and other repositories (ending in `/`).
    let mut untracked: BTreeSet<Vec<u8>> = status.untracked.into_iter().collect();
    if force && !update {
        list_untracked(&wd, b"", &spec, &tracked, &mut untracked)?;
    }

    // Everything is looked at before anything is staged.
    let ignore = repo.ignore()?;
    let mut ignored = BTreeSet::new();
    let mut unchanged = Vec::new();
    for item in spec.included() {
        let arg = String::from_utf8_lossy(item.original());
        let found = item.path().is_empty()
            || tracked.keys().any(|p| item.matches(p).is_some())
            || untracked.iter().any(|p| item.matches(p).is_some());
        let mut on_disk = None;
        if item.is_plain() {
            let path = item.path().strip_suffix(b"/").unwrap_or(item.path());
            check_beyond_symlink(&wd, &arg, path)?;
            if let Some(module) =
                parents(path).find(|d| tracked.get(d).is_some_and(|m| is_gitlink(*m)))
            {
                let module = String::from_utf8_lossy(module);
                return Err(format!("Pathspec '{arg}' is in submodule '{module}'").into());
            }
            // Looked up without following links, as git's `lstat`. Resolving
            // `..` in `:(top)` paths is not for us, so there is none to find.
            let plain = item.path().is_empty()
                || pathspec::normalize(b"", item.path()).is_some_and(|(p, _)| p == item.path());
            on_disk = if plain {
                spec_kind(&wd, item.path())
            } else {
                None
            };
        }
        if let Some(kind) = on_disk
            && !force
        {
            // The outermost ignored directory on the way counts, if any.
            let path = item.path().strip_suffix(b"/").unwrap_or(item.path());
            let hit = (parents(path).map(|d| (d, true)))
                .chain([(path, kind == FileType::Directory)])
                .find(|(p, is_dir)| ignore.is_path_ignored(p, *is_dir))
                .filter(|(p, _)| !tracked.contains_key(p));
            if let Some((hit, _)) = hit {
                ignored.insert(hit.to_vec());
            }
        }
        if !found && update && on_disk.is_some() {
            return Err(Fail::Code(
                128,
                format!("error: pathspec '{arg}' did not match any file(s) known to git"),
            ));
        }
        if !found && on_disk.is_none() {
            return Err(format!("pathspec '{arg}' did not match any files").into());
        }
        if matches!(on_disk, Some(FileType::File | FileType::Symlink))
            && tracked.contains_key(item.path())
        {
            unchanged.push(item.path().to_vec());
        }
    }

    // The tracked files first, then the new ones, as git goes about it.
    let mut changed = tracked_changes(&repo, &wd, status.unstaged, status.unmerged);
    if renormalize {
        for e in index.entries.iter().filter(|e| e.stage == 0) {
            let kind = spec_kind(&wd, &e.path);
            if matches!(kind, Some(FileType::File | FileType::Symlink)) {
                changed.entry(e.path.clone()).or_insert(Tracked::File);
            }
        }
    }
    changed.retain(|p, _| spec.matches(p));
    untracked.retain(|p| spec.matches(p) && !tracked.contains_key(&p[..]));

    let mut out = Vec::new();
    let mut say = |verb: &str, path: &[u8]| {
        if verbose || dry_run {
            out.extend_from_slice(format!("{verb} '").as_bytes());
            out.extend_from_slice(path);
            out.extend_from_slice(b"'\n");
        }
    };
    let mut stage = || -> CmdResult {
        for (path, now) in &changed {
            let gone = *now == Tracked::Gone;
            say(if gone { "remove" } else { "add" }, path);
            // With `-N`, the changes to a file already tracked are left alone.
            if !dry_run && (gone || !intent) {
                match now {
                    Tracked::Submodule => add_repository(&repo, path)?,
                    Tracked::File if renormalize => {
                        repo.renormalize_path(path)?;
                    }
                    _ => add_file(&repo, path)?,
                }
            }
        }
        for path in &unchanged {
            // Nothing to stage, but the file's times are recorded anew.
            if !dry_run && !intent && !changed.contains_key(path) && spec.matches(path) {
                add_file(&repo, path)?;
            }
        }
        for path in &untracked {
            say("add", path);
            if dry_run {
                continue;
            }
            // A file cannot be tracked along with files beneath it.
            let above = parents(path).filter(|d| tracked.contains_key(d));
            let mut dir = path.strip_suffix(b"/").unwrap_or(path).to_vec();
            dir.push(b'/');
            let beneath = tracked
                .range::<[u8], _>((Bound::Included(&dir[..]), Bound::Unbounded))
                .map(|(p, _)| *p)
                .take_while(|p| p.starts_with(&dir));
            for other in above.chain(beneath) {
                drop_entry(&repo, other)?;
            }
            match path.strip_suffix(b"/") {
                Some(module) => {
                    add_repository(&repo, module)?;
                    eprintln!(
                        "warning: adding embedded git repository: {}",
                        String::from_utf8_lossy(module)
                    );
                }
                None if intent => add_intent(&repo, path)?,
                None => add_file(&repo, path)?,
            }
        }
        Ok(())
    };
    let result = stage();
    if result.is_err() && !dry_run {
        // As if nothing had been staged before the file that cannot be.
        repo.write_index(&index)?;
    }
    emit(&out);
    result?;
    if ignored.is_empty() {
        return Ok(());
    }
    let mut msg = b"The following paths are ignored by one of your .gitignore files:\n".to_vec();
    for path in &ignored {
        msg.extend_from_slice(path);
        msg.push(b'\n');
    }
    if advice(&repo, "addIgnoredFile")? {
        msg.extend_from_slice(
            b"hint: Use -f if you really want to add them.\n\
              hint: Disable this message with \"git config set advice.addIgnoredFile false\"\n",
        );
    }
    emit_err(&msg);
    Err(Fail::Code(1, String::new()))
}

/// What there is now where a file or submodule was tracked, and changed.
#[derive(Clone, Copy, PartialEq)]
enum Tracked {
    File,
    Submodule,
    Gone,
}

/// What `add` and `commit -a` are to stage of the tracked files, given what
/// `status` has found: a conflict is resolved with whatever is there now.
fn tracked_changes(
    repo: &Repository,
    wd: &WorkDir,
    unstaged: Vec<puregit::status::FileChange>,
    unmerged: Vec<puregit::status::UnmergedPath>,
) -> BTreeMap<Vec<u8>, Tracked> {
    let mut changed = BTreeMap::new();
    for change in unstaged {
        let now = if change.kind == puregit::status::ChangeKind::Deleted {
            Tracked::Gone
        } else if change.submodule.is_some() {
            Tracked::Submodule
        } else {
            // An intent-to-add file counts as added in the work tree.
            Tracked::File
        };
        changed.insert(change.path, now);
    }
    for path in unmerged.into_iter().map(|u| u.path) {
        let now = match spec_kind(wd, &path) {
            Some(FileType::File | FileType::Symlink) => Tracked::File,
            Some(FileType::Directory) if submodule_head(repo, &path).is_some() => {
                Tracked::Submodule
            }
            _ => Tracked::Gone,
        };
        changed.insert(path, now);
    }
    changed
}

/// Collects the files beneath the directory `dir` that are not tracked, ignored
/// or not, as far as `spec` could select them. A directory with a repository of
/// its own is one entry, ending in `/`.
fn list_untracked(
    wd: &WorkDir,
    dir: &[u8],
    spec: &Pathspec,
    tracked: &BTreeMap<&[u8], u32>,
    out: &mut BTreeSet<Vec<u8>>,
) -> CmdResult {
    let entries = if dir.is_empty() {
        wd.list_root()?
    } else {
        wd.list_dir(dir)?
    };
    for (name, kind) in entries {
        if name.eq_ignore_ascii_case(b".git") {
            continue;
        }
        let mut path = dir.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(&name);
        match kind {
            FileType::Directory if tracked.contains_key(&path[..]) => {}
            FileType::Directory if wd.kind(&[&path[..], b"/.git"].concat())?.is_some() => {
                path.push(b'/');
                out.insert(path);
            }
            FileType::Directory if spec.may_match_beneath(&path) => {
                list_untracked(wd, &path, spec, tracked, out)?;
            }
            FileType::File | FileType::Symlink if !tracked.contains_key(&path[..]) => {
                out.insert(path);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Stages the file `path` as it is in the work tree, or its deletion.
fn add_file(repo: &Repository, path: &[u8]) -> CmdResult {
    check_trackable(path)?;
    repo.add_path_bytes(path)?;
    Ok(())
}

/// Fails, as `add` does, for a path that cannot be in the index.
fn check_trackable(path: &[u8]) -> CmdResult {
    if !is_trackable(path) {
        let name = lossy(path);
        return Err(Fail::Code(
            128,
            format!(
                "error: invalid path '{name}'\n\
                 error: unable to add '{name}' to index\n\
                 fatal: adding files failed"
            ),
        ));
    }
    Ok(())
}

/// Whether `path` may be in the index at all (see
/// [`puregit::object::tree::is_safe_path_component`]).
fn is_trackable(path: &[u8]) -> bool {
    path.split(|&b| b == b'/')
        .all(puregit::object::tree::is_safe_path_component)
}

/// Removes `path` from the index, whatever the work tree has there.
fn drop_entry(repo: &Repository, path: &[u8]) -> CmdResult {
    let mut index = repo.index()?;
    index.entries.retain(|e| e.path != path);
    repo.write_index(&index)?;
    Ok(())
}

/// Replaces the index entry for `path` by one with this mode, id and extended
/// flags that says nothing about the file in the work tree.
fn set_entry(repo: &Repository, path: &[u8], mode: u32, id: ObjectId, flags: u16) -> CmdResult {
    let mut index = repo.index()?;
    index.entries.retain(|e| e.path != path);
    index.entries.push(puregit::index::IndexEntry {
        ctime: (0, 0),
        mtime: (0, 0),
        dev: 0,
        ino: 0,
        mode,
        uid: 0,
        gid: 0,
        size: 0,
        id,
        stage: 0,
        assume_valid: false,
        extended_flags: flags,
        path: path.to_vec(),
    });
    repo.write_index(&index)?;
    Ok(())
}

/// Records that the new file `path` will be added later (`add -N`): an entry
/// with its mode and the id of the empty blob, flagged as intent-to-add.
fn add_intent(repo: &Repository, path: &[u8]) -> CmdResult {
    check_trackable(path)?;
    // Only the mode of the file matters, not whether its content can be stored.
    let Some(file) = open_work_dir(&work_tree(repo, "add")?)?.read(path)? else {
        return Ok(());
    };
    let empty = puregit::hash::hash_object(repo.algo(), ObjectType::Blob, b"");
    let flags = puregit::index::EXT_INTENT_TO_ADD;
    set_entry(repo, path, mode_num(file.mode), empty, flags)
}

/// The commit checked out in the repository at the work-tree directory `path`.
/// `None` if there is no repository right there, or it has no commit.
fn submodule_head(repo: &Repository, path: &[u8]) -> Option<ObjectId> {
    repo.submodule(path)?.head_id().ok()
}

/// Stages the repository at `path` as a submodule: the commit it is at, not its
/// files.
fn add_repository(repo: &Repository, path: &[u8]) -> CmdResult {
    let Some(head) = submodule_head(repo, path) else {
        let shown = String::from_utf8_lossy(path);
        return Err(Fail::Code(
            128,
            format!(
                "error: '{shown}/' does not have a commit checked out\n\
                 error: unable to index file '{shown}/'\n\
                 fatal: adding files failed"
            ),
        ));
    };
    set_entry(repo, path, 0o160000, head, 0)
}

/// `rm [--cached] [-r] <file>...` — removes files from the index and (without
/// `--cached`) the work tree. Pathspecs are relative to the current directory; the
/// `rm '<path>'` lines name them from the work-tree root, as git prints them.
/// Nothing is removed if that would lose changes, unless forced with `-f`.
fn cmd_rm(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "rm [<options>] [--] <file>...";
    let mut cached = false;
    let mut quiet = false;
    let mut recursive = false;
    let mut force = false;
    let mut only_paths = false;
    let mut paths = Vec::new();
    for a in args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "--cached" => cached = true,
            "-q" | "--quiet" => quiet = true,
            "-r" => recursive = true,
            "-f" | "--force" => force = true,
            "-rf" | "-fr" => (recursive, force) = (true, true),
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("rm", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    if paths.is_empty() {
        return Err(usage("rm", SYN));
    }
    let mut repo = open_here()?;
    // The files are only compared, and then gone.
    print_notices(&mut repo, false);
    let cwd = Cwd::in_work_tree(&repo)?;
    let spec = cwd.pathspec(&paths)?.or_beneath(&cwd.prefix);
    let mut index = repo.index()?;
    for item in spec.included() {
        let arg = String::from_utf8_lossy(item.original());
        match index
            .entries
            .iter()
            .filter_map(|e| item.matches(&e.path))
            .max()
        {
            None => return Err(format!("pathspec '{arg}' did not match any files").into()),
            // Naming a directory takes `-r`; matching files in one does not.
            Some(MatchKind::Beneath) if !recursive => {
                return Err(format!("not removing '{arg}' recursively without -r").into());
            }
            Some(_) => {}
        }
    }
    if spec.included().next().is_none() && !recursive {
        return Err("not removing '.' recursively without -r".into());
    }
    // A set, since a conflicted path has several index entries.
    let paths = index.entries.iter().map(|e| &e.path);
    let doomed: BTreeSet<Vec<u8>> = paths.filter(|p| spec.matches(p)).cloned().collect();
    if !force {
        refuse_lossy_rm(&repo, &index, &doomed, cached)?;
    }
    index.entries.retain(|e| !doomed.contains(&e.path));
    repo.write_index(&index)?;
    let mut out = Vec::new();
    if !quiet {
        for p in &doomed {
            out.extend_from_slice(b"rm '");
            out.extend_from_slice(p);
            out.extend_from_slice(b"'\n");
        }
    }
    // Delete the work-tree files (best effort, as before: the index is
    // already written), pruning directories left empty, but never the current
    // directory. Through the race-free `WorkDir`, a path behind a symlinked
    // directory is simply not there — the file the link leads to is never
    // deleted.
    if !cached && let Ok(wd) = open_work_dir(&cwd.root) {
        for p in &doomed {
            let _ = wd.remove_file(p);
            wd.remove_empty_parents_except(p, &cwd.prefix);
        }
    }
    emit(&out);
    Ok(())
}

/// Fails (exit 1, listing the files) if `rm` of `doomed` would lose content
/// that exists nowhere else, by the rules of git-rm(1): the file, the index and
/// `HEAD` must agree, or with `--cached`, which keeps the file, the index must
/// agree with one of the other two. Missing files and conflicted paths are free
/// to go.
fn refuse_lossy_rm(
    repo: &Repository,
    index: &puregit::index::Index,
    doomed: &BTreeSet<Vec<u8>>,
    cached: bool,
) -> CmdResult {
    let head = match repo.head_id() {
        Ok(h) => puregit::walk::flatten_tree(repo.history(), &read_commit(repo, &h)?.tree)?,
        Err(_) => BTreeMap::new(),
    };
    let edited = repo.work_tree_changes(|p| doomed.contains(p))?;
    let (mut lost, mut staged, mut local) = (Vec::new(), Vec::new(), Vec::new());
    for e in &index.entries {
        if e.stage != 0 || !doomed.contains(&e.path) || matches!(edited.get(&e.path), Some(None)) {
            continue;
        }
        let in_head = head.get(&e.path).copied().map(side_of) == Some((e.mode, e.id));
        match (!in_head, edited.contains_key(&e.path)) {
            (true, true) => lost.push(&e.path),
            (true, false) if !cached => staged.push(&e.path),
            (false, true) if !cached => local.push(&e.path),
            _ => {}
        }
    }
    let mut msg = String::new();
    for (paths, what, hint) in [
        (
            lost,
            "staged content different from both the\nfile and the HEAD",
            "use -f to force removal",
        ),
        (
            staged,
            "changes staged in the index",
            "use --cached to keep the file, or -f to force removal",
        ),
        (
            local,
            "local modifications",
            "use --cached to keep the file, or -f to force removal",
        ),
    ] {
        if paths.is_empty() {
            continue;
        }
        let subject = if paths.len() == 1 {
            "file has"
        } else {
            "files have"
        };
        msg.push_str(&format!("error: the following {subject} {what}:\n"));
        for p in paths {
            msg.push_str(&format!("    {}\n", String::from_utf8_lossy(p)));
        }
        msg.push_str(&format!("({hint})\n"));
    }
    if msg.is_empty() {
        return Ok(());
    }
    Err(Fail::Code(1, msg.trim_end().to_string()))
}

/// `mv [-f] [-k] [-n] [-v] <source>... <destination>` — renames a tracked file
/// or directory, or moves several into a directory, in the index and the work
/// tree. All are relative to the current directory; messages name them from the
/// work-tree root, as git's do.
///
/// The index keeps the entries as they are, so changes that were not staged are
/// not staged by this either. Every move is checked before any is made.
///
/// - `-f` overwrites an existing file;
/// - `-k` skips the moves that would fail;
/// - `-n` only prints what would be done, `-v` prints what is done.
fn cmd_mv(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "mv [-v] [-f] [-n] [-k] <source> <destination>\n   \
                       or: git mv [-v] [-f] [-n] [-k] <source>... <destination-directory>";
    let (mut force, mut skip, mut dry_run, mut verbose) = (false, false, false, false);
    let mut only_paths = false;
    let mut paths = Vec::new();
    let args = split_flags(args, "fknv");
    for a in &args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "-f" | "--force" => force = true,
            "-k" => skip = true,
            "-n" | "--dry-run" => dry_run = true,
            "-v" | "--verbose" => verbose = true,
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("mv", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    let Some((dst_arg, sources)) = paths.split_last().filter(|(_, s)| !s.is_empty()) else {
        return Err(usage("mv", SYN));
    };
    let repo = open_here()?;
    let cwd = Cwd::in_work_tree(&repo)?;
    let locate = |arg: &[u8]| -> Result<Vec<u8>, Fail> {
        Ok(cwd.locate(arg).ok_or_else(|| cwd.outside(arg))?)
    };
    let text = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
    // Existence checks look paths up without following links (as git's
    // `lstat`): `mv f link-to-dir` finds the link in the way rather than
    // moving `f` through it into the directory it points at.
    let wd = open_work_dir(&cwd.root)?;
    let index = repo.index()?;
    let dst = locate(dst_arg)?;
    let into_dir = spec_kind(&wd, &dst) == Some(FileType::Directory);
    if !into_dir && sources.len() > 1 {
        return Err(format!("destination '{}' is not a directory", lossy(dst_arg)).into());
    }

    // The sources as given, with their destinations, then the tracked files in
    // those that are directories: they move along with it, but are printed too.
    let mut moves: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for arg in sources {
        let mut src = locate(arg)?;
        let separator = |b: &u8| [b'/', std::path::MAIN_SEPARATOR as u8].contains(b);
        if arg.last().is_some_and(separator) && src.ends_with(b"/") {
            src.pop();
        }
        let to = if into_dir {
            let name = src.rsplit(|&b| b == b'/').next().unwrap_or(b"");
            let dir = dst.strip_suffix(b"/").unwrap_or(&dst);
            let slash = if dir.is_empty() { &b""[..] } else { b"/" };
            [dir, slash, name].concat()
        } else {
            dst.clone()
        };
        moves.push((src, to));
    }

    let mut out = Vec::new();
    let say_checking = |out: &mut Vec<u8>, src: &[u8], to: &[u8]| {
        out.extend_from_slice(&[b"Checking rename of '", src, b"' to '", to, b"'\n"].concat());
    };
    let mut listed: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut inside: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut warnings = Vec::new();
    let mut taken = BTreeSet::new();
    // Keeps the order in which git goes through them, for what `-n` prints.
    for (src, to) in moves {
        if dry_run {
            say_checking(&mut out, &src, &to);
        }
        let kind = spec_kind(&wd, &src).filter(|_| !src.is_empty());
        let is_dir = kind == Some(FileType::Directory);
        // What is there; a trailing `/` stands for a directory.
        let there = spec_kind(&wd, to.strip_suffix(b"/").filter(|_| is_dir).unwrap_or(&to));
        let entries = || index.entries.iter().filter(|e| e.path == src);
        let within = || {
            let dir = [&src[..], b"/"].concat();
            (index.entries.iter()).filter_map(move |e| e.path.strip_prefix(&dir[..]))
        };
        let gitlink = entries().find(|e| e.mode & 0o170000 == 0o160000);
        let mut overwrites = false;
        let why = if kind.is_none() {
            Some("bad source")
        } else if to == src || (to.starts_with(&src) && to[src.len()] == b'/') {
            Some("can not move directory into itself")
        } else if is_dir && gitlink.is_none() {
            if there.is_some() {
                Some("destination already exists")
            } else if within().next().is_none() {
                Some("source directory is empty")
            } else {
                None
            }
        } else if entries().next().is_none() {
            Some("not under version control")
        } else if entries().any(|e| e.stage != 0) {
            Some("conflicted")
        } else if let Some(there) = there {
            overwrites = force && there != FileType::Directory && gitlink.is_none();
            (!overwrites).then_some("destination exists")
        } else if !is_dir && to.ends_with(b"/") {
            Some("destination directory does not exist")
        } else {
            None
        };
        let to = match to.strip_suffix(b"/") {
            Some(t) if why.is_none() => t.to_vec(),
            _ => to,
        };
        let why = why.or_else(|| {
            (!taken.insert(to.clone())).then_some("multiple sources for the same target")
        });
        if let Some(why) = why {
            if skip {
                continue;
            }
            emit(&out);
            return Err(format!("{why}, source={}, destination={}", text(&src), text(&to)).into());
        }
        if !is_trackable(&to) {
            emit(&out);
            return Err(format!("invalid path '{}'", text(&to)).into());
        }
        if !can_move_repositories(&wd, &index, &src) {
            emit(&out);
            return Err(format!(
                "cannot move '{}': moving a submodule set up in .gitmodules is not supported",
                text(&src)
            )
            .into());
        }
        if overwrites && verbose {
            warnings.push(format!("warning: overwriting '{}'", text(&to)));
        }
        if is_dir && gitlink.is_none() {
            // Conflicted files have several entries.
            let names: BTreeSet<&[u8]> = within().collect();
            for name in names {
                inside.push((
                    [&src[..], b"/", name].concat(),
                    [&to[..], b"/", name].concat(),
                ));
            }
        }
        listed.push((src, to));
    }
    if dry_run {
        for (src, to) in &inside {
            say_checking(&mut out, src, to);
        }
    }
    for (src, _) in &listed {
        if let Some((dir, _)) =
            (listed.iter()).find(|(dir, _)| dir != src && parents(src).any(|p| p == dir))
        {
            emit(&out);
            return Err(format!(
                "cannot move both '{}' and its parent directory '{}'",
                text(src),
                text(dir)
            )
            .into());
        }
    }
    for w in warnings {
        eprintln!("{w}");
    }

    // Nothing makes the missing directories on the way to the destination, and
    // a symbolic link among them is not a way.
    const MISSING: &str = "destination directory does not exist";
    const NOT_DIR: &str = "destination is not a directory";
    let mut failed = None;
    let mut doable = Vec::new();
    for (src, to) in listed {
        let parent = parents(&to).last().unwrap_or(b"");
        let problem = match spec_kind(&wd, parent) {
            Some(FileType::Directory) => None,
            Some(_) => Some(NOT_DIR),
            None if check_beyond_symlink(&wd, "", &to).is_err() => {
                Some("the destination is beyond a symbolic link")
            }
            None if parents(&to)
                .any(|p| spec_kind(&wd, p).is_some_and(|k| k != FileType::Directory)) =>
            {
                Some(NOT_DIR)
            }
            None => Some(MISSING),
        };
        match problem {
            // Only the attempt itself fails in git, which `-n` does not make.
            Some(why) if !dry_run => {
                if !skip {
                    failed = Some(if why == MISSING || why == NOT_DIR {
                        format!("{why}, source={}, destination={}", text(&src), text(&to))
                    } else {
                        format!("renaming '{}' failed: {why}", text(&src))
                    });
                    break;
                }
                inside.retain(|(s, _)| !parents(s).any(|p| p == src));
            }
            _ => doable.push((src, to)),
        }
    }
    if let Some(why) = failed {
        emit(&out);
        return Err(why.into());
    }
    if verbose || dry_run {
        for (src, to) in doable.iter().chain(&inside) {
            out.extend_from_slice(&[b"Renaming ", &src[..], b" to ", to, b"\n"].concat());
        }
    }
    emit(&out);
    if !dry_run {
        // The source's directory stays, even when this empties it (as in git).
        // Whatever is at a destination was judged above; an index entry left there
        // by a file that is gone is no obstacle.
        repo.mv_all(&doable, true)?;
    }
    Ok(())
}

/// Whether the repositories tracked at or beneath `path` can simply be moved.
/// Not so if `.gitmodules` may record where they are, or if a `.git` file in
/// one points at its repository, which in turn points back.
fn can_move_repositories(wd: &WorkDir, index: &puregit::index::Index, path: &[u8]) -> bool {
    let mut modules = (index.entries.iter())
        .filter(|e| e.mode & 0o170000 == 0o160000 && under(&e.path, path))
        .peekable();
    if modules.peek().is_none() {
        return true;
    }
    spec_kind(wd, b".gitmodules").is_none()
        && modules.all(|e| spec_kind(wd, [&e.path[..], b"/.git"].concat()) != Some(FileType::File))
}

/// `ls-files [-s] [-z] [--full-name] [<path>...]` — lists the index entries
/// under the current directory (or those the pathspecs select), named relative to the
/// current directory, or to the work-tree root with `--full-name`.
fn cmd_ls_files(args: &[Vec<u8>]) -> CmdResult {
    const SYN: &str = "ls-files [<options>] [<file>...]";
    let mut stage = false;
    let mut nul = false;
    let mut full_name = false;
    let mut only_paths = false;
    let mut paths = Vec::new();
    for a in args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "-s" | "--stage" => stage = true,
            "-z" => nul = true,
            "-c" | "--cached" => {}
            "--full-name" => full_name = true,
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("ls-files", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    let repo = open_here()?;
    let cwd = Cwd::of(&repo)?;
    let spec = cwd.pathspec(&paths)?.or_beneath(&cwd.prefix);
    let mut index = repo.index()?;
    index
        .entries
        .sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
    let mut out = Vec::new();
    for e in index.entries.iter().filter(|e| spec.matches(&e.path)) {
        if stage {
            out.extend_from_slice(format!("{:06o} {} {}\t", e.mode, e.id, e.stage).as_bytes());
        }
        let name = if full_name {
            e.path.clone()
        } else {
            cwd.relative(&e.path)
        };
        if nul {
            out.extend_from_slice(&name);
            out.push(0);
        } else {
            out.extend_from_slice(quote_path(&name).as_bytes());
            out.push(b'\n');
        }
    }
    emit(&out);
    Ok(())
}

fn cmd_write_tree(args: &[String]) -> CmdResult {
    use puregit::tree_builder::write_tree_from_index;
    if let Some(a) = args.first() {
        return Err(unknown_option(
            "write-tree",
            a,
            "write-tree [--missing-ok] [--prefix=<prefix>/]",
        ));
    }
    let repo = open_here()?;
    let index = repo.index()?;
    let id = write_tree_from_index(repo.objects(), &index)?;
    println!("{id}");
    Ok(())
}

/// `read-tree <tree-ish>` — resolve a tree/commit and load its tree into the
/// index, replacing the current staged contents.
fn cmd_read_tree(args: &[String]) -> CmdResult {
    let rev = args
        .first()
        .ok_or_else(|| usage("read-tree", "<tree-ish>"))?;
    let repo = open_here()?;
    let tree = resolve_tree(&repo, rev)?;
    repo.read_tree(&tree)?;
    Ok(())
}

/// `mktree` — read `ls-tree`-style lines from stdin and write a single tree
/// object, printing its id. Each line is `<mode> SP <type> SP <sha> TAB <name>`
/// (the `<type>` column is accepted but ignored; the mode determines the entry
/// kind). Entries are canonically sorted by `Tree::serialize`, so the input
/// order does not matter.
fn cmd_mktree(_args: &[String]) -> CmdResult {
    use puregit::object::TreeEntry;
    use std::io::Read;

    let repo = open_here()?;
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| format!("mktree: reading stdin: {e}"))?;

    let mut entries = Vec::new();
    for line in input.lines() {
        if line.trim().is_empty() {
            continue;
        }
        // Split "<mode> <type> <sha>\t<name>": the name is after the TAB, the
        // three space-separated fields are before it.
        let (meta, name) = line
            .split_once('\t')
            .ok_or_else(|| format!("mktree: no TAB before name in: {line}"))?;
        let mut fields = meta.split_whitespace();
        let mode = fields
            .next()
            .ok_or_else(|| format!("mktree: missing mode in: {line}"))?;
        let _kind = fields.next(); // "blob"/"tree"/"commit" — informational.
        let sha = fields
            .next()
            .ok_or_else(|| format!("mktree: missing sha in: {line}"))?;

        entries.push(TreeEntry {
            mode: FileMode::from_octal(mode.as_bytes())?,
            name: name.as_bytes().to_vec(),
            id: ObjectId::from_hex(repo.algo(), sha)?,
        });
    }

    let id = repo.write_object(ObjectType::Tree, &Tree { entries }.serialize())?;
    println!("{id}");
    Ok(())
}

/// `commit-tree <tree> [-p <parent>]... [-m <msg>]` — create a commit object for
/// an existing tree and print its id, without touching `HEAD` or the index.
/// The message comes from `-m` (repeatable, joined by blank lines) or, if none
/// is given, from stdin.
fn cmd_commit_tree(args: &[String]) -> CmdResult {
    use std::io::Read;
    const SYN: &str = "commit-tree <tree> [(-p <parent>)...] [(-m <message>)...]";

    let mut tree_arg = None;
    let mut parents_spec = Vec::new();
    let mut messages = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                let p = args.get(i + 1).ok_or_else(|| usage("commit-tree", SYN))?;
                parents_spec.push(p.clone());
                i += 2;
            }
            "-m" => {
                let m = args.get(i + 1).ok_or_else(|| usage("commit-tree", SYN))?;
                messages.push(m.clone());
                i += 2;
            }
            other => {
                if tree_arg.is_some() {
                    return Err(usage("commit-tree", SYN));
                }
                tree_arg = Some(other.to_string());
                i += 1;
            }
        }
    }
    let tree_arg = tree_arg.ok_or_else(|| usage("commit-tree", SYN))?;

    let repo = open_here()?;
    let tree = resolve_tree(&repo, &tree_arg)?;
    let mut parents = Vec::new();
    for p in &parents_spec {
        parents.push(resolve_commit(&repo, p)?);
    }

    let mut message = if messages.is_empty() {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("commit-tree: reading stdin: {e}"))?;
        buf
    } else {
        messages.join("\n\n")
    };
    if !message.ends_with('\n') {
        message.push('\n');
    }

    let commit = Commit {
        tree,
        parents,
        author: ident(&repo, "AUTHOR")?,
        committer: ident(&repo, "COMMITTER")?,
        extra_headers: Vec::new(),
        message: message.into_bytes(),
    };
    let id = repo.write_object(ObjectType::Commit, &commit.serialize())?;
    println!("{id}");
    Ok(())
}

fn cmd_commit(args: &[String]) -> CmdResult {
    const SYN: &str = "commit [-q] [--allow-empty] [-a] [--no-edit] [-m <msg>...]";
    let mut messages = Vec::new();
    let mut quiet = false;
    let mut allow_empty = false;
    let mut all = false;
    let mut no_edit = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-m" | "--message" => {
                messages.push(args.get(i + 1).ok_or_else(|| usage("commit", SYN))?.clone());
                i += 1;
            }
            s if s.starts_with("--message=") => messages.push(s[10..].to_string()),
            s if s.starts_with("-m") && s.len() > 2 => messages.push(s[2..].to_string()),
            "-q" | "--quiet" => quiet = true,
            "--allow-empty" => allow_empty = true,
            "--no-edit" => no_edit = true,
            "-a" | "--all" => all = true,
            s => return Err(unknown_option("commit", s, SYN)),
        }
        i += 1;
    }
    let repo = open_here()?;
    work_tree(&repo, "commit")?;
    // A merge, cherry-pick or squash in progress has left a message to use.
    let prepared = match messages.is_empty() {
        true => ["MERGE_MSG", "SQUASH_MSG"]
            .iter()
            .find_map(|f| std::fs::read(repo.git_dir().join(f)).ok()),
        false => None,
    };
    if messages.is_empty() && prepared.is_none() {
        return Err(Fail::Usage(format!(
            "error: puregit commit requires -m <message>\nusage: git {SYN}"
        )));
    }
    let merging = repo.merge_state()?.is_some();
    // Before anything is staged or written, not even if in the end there is
    // nothing to commit: but unresolved conflicts come first.
    if !all {
        refuse_unmerged(&repo)?;
    }
    let author = ident(&repo, "AUTHOR")?;
    let committer = repo.identity(Role::Committer)?;
    if all {
        let options = puregit::status::StatusOptions::new()
            .with_renames(None)
            .with_untracked(puregit::status::UntrackedFiles::No)
            .with_ignore_submodules(Some(IgnoreSubmodules::Dirty));
        let status = puregit::status::status_with(&repo, &options)?;
        let wd = open_work_dir(&work_tree(&repo, "commit")?)?;
        let before = repo.index()?;
        for (path, now) in tracked_changes(&repo, &wd, status.unstaged, status.unmerged) {
            let staged = match now {
                Tracked::Submodule => add_repository(&repo, &path),
                _ => add_file(&repo, &path),
            };
            if staged.is_err() {
                // As if none had been staged.
                repo.write_index(&before)?;
            }
            staged?;
        }
    }
    let index = repo.index()?;
    let tree = puregit::tree_builder::write_tree_from_index(repo.objects(), &index)?;
    let parent = repo.head_id().ok();
    let parent_tree = match &parent {
        Some(p) => Some(read_commit(&repo, p)?.tree),
        None => None,
    };
    if !merging
        && !allow_empty
        && (parent_tree == Some(tree) || (parent.is_none() && index.entries.is_empty()))
    {
        // The long `status`, which says why.
        let config = StatusConfig::load(&repo);
        let options = config.options()?;
        let report = puregit::status::status_with(&repo, &options)?;
        let mut view = config.view(&repo)?;
        view.commit = true;
        emit(&view.long(&repo, &report, options.untracked)?);
        return Err(Fail::Code(1, String::new()));
    }

    let message = match prepared {
        // There is no editor to show the comments in, so unless told that the
        // message is final, they are dropped as if it had been closed again.
        Some(m) => clean_prepared(&m, !no_edit),
        None => clean_message(&messages),
    };
    if message.is_empty() {
        return Err(Fail::Code(
            1,
            "Aborting commit due to empty commit message.".into(),
        ));
    }
    let who = identity_notes(&repo, &author, &committer)?;
    let id = repo.commit(&message, author, committer.signature)?;
    if !quiet {
        let label = match head_branch(&repo) {
            Some(b) => b.strip_prefix("refs/heads/").unwrap_or(&b).to_string(),
            None => "detached HEAD".to_string(),
        };
        let root = if parent.is_none() {
            " (root-commit)"
        } else {
            ""
        };
        let subject = subject_of(&message);
        let mut out = format!("[{label}{root} {}] {subject}\n", abbrev(&repo, &id)).into_bytes();
        out.extend_from_slice(&who);
        if !merging {
            let formats = Formats {
                shortstat: true,
                summary: true,
                ..Formats::NONE
            };
            out.extend(tree_stat(&repo, parent_tree.as_ref(), &tree, formats)?);
        }
        emit(&out);
    }
    Ok(())
}

/// Fails, listing them, if there are unresolved conflicts to commit.
fn refuse_unmerged(repo: &Repository) -> CmdResult {
    let index = repo.index()?;
    let unmerged = index.entries.iter().filter(|e| e.stage != 0);
    let unmerged: BTreeSet<&[u8]> = unmerged.map(|e| &e.path[..]).collect();
    if unmerged.is_empty() {
        return Ok(());
    }
    let mut out = Vec::new();
    for path in unmerged {
        out.extend_from_slice(format!("U\t{}\n", quote_path(path)).as_bytes());
    }
    emit(&out);
    Err(unresolved(repo, "Committing")?)
}

/// What `commit` says about who made the commit: the author if that is not the
/// committer, and the committer if nobody has configured one, with the advice to
/// do so.
fn identity_notes(
    repo: &Repository,
    author: &Signature,
    committer: &puregit::repository::identity::Identity,
) -> Result<Vec<u8>, Fail> {
    let mut out = Vec::new();
    let mut note = |what: &str, who: &Signature| {
        out.extend_from_slice(what.as_bytes());
        out.extend_from_slice(&[&who.name[..], b" <", &who.email, b">\n"].concat());
    };
    let who = &committer.signature;
    if (&author.name, &author.email) != (&who.name, &who.email) {
        note(" Author: ", author);
    }
    if committer.explicit {
        return Ok(out);
    }
    note(" Committer: ", who);
    if !advice(repo, "implicitIdentity")? {
        return Ok(out);
    }
    // It depends on whether there is a file yet to add the settings to.
    let dir = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let home = dir("HOME")
        .or_else(|| dir("USERPROFILE"))
        .map(PathBuf::from);
    let xdg = (dir("XDG_CONFIG_HOME").map(PathBuf::from))
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let has_file = home.is_some_and(|h| h.join(".gitconfig").exists())
        || xdg.is_some_and(|x| x.join("git/config").exists());
    let how = if has_file {
        "You can suppress this message by setting them explicitly:\n\
         \n    \
             git config --global user.name \"Your Name\"\n    \
             git config --global user.email you@example.com\n"
    } else {
        "You can suppress this message by setting them explicitly. Run the\n\
         following command and follow the instructions in your editor to edit\n\
         your configuration file:\n\
         \n    \
             git config --global --edit\n"
    };
    out.extend_from_slice(
        format!(
            "Your name and email address were configured automatically based\n\
             on your username and hostname. Please check that they are accurate.\n\
             {how}\
             \n\
             After doing this, you may fix the identity used for this commit with:\n\
             \n    \
                 git commit --amend --reset-author\n\
             \n"
        )
        .as_bytes(),
    );
    Ok(out)
}

/// A prepared commit message with its lines tidied up as by [`clean_message`],
/// and without comment lines if `comments` are to go.
fn clean_prepared(message: &[u8], comments: bool) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut blank = false;
    for line in message.split(|&b| b == b'\n') {
        if comments && line.starts_with(b"#") {
            continue;
        }
        let line = line.trim_ascii_end();
        if line.is_empty() {
            blank = !out.is_empty();
            continue;
        }
        if std::mem::take(&mut blank) {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out
}

/// The refusal to go on (`doing` something) with unresolved conflicts.
fn unresolved(repo: &Repository, doing: &str) -> Result<Fail, Fail> {
    let hints = match advice(repo, "resolveConflict")? {
        true => {
            "hint: Fix them up in the work tree, and then use 'git add/rm <file>'\n\
             hint: as appropriate to mark resolution and make a commit.\n"
        }
        false => "",
    };
    Ok(Fail::Code(
        128,
        format!(
            "error: {doing} is not possible because you have unmerged files.\n{hints}\
             fatal: Exiting because of an unresolved conflict."
        ),
    ))
}

/// What `git commit` and `git merge` print about the changes between two trees
/// (`None` is the empty one): the given formats, with renames paired up unless
/// `diff.renames` is off.
fn tree_stat(
    repo: &Repository,
    old: Option<&ObjectId>,
    new: &ObjectId,
    formats: Formats,
) -> Result<Vec<u8>, Fail> {
    let differ = Differ::new(repo, DiffOpts::porcelain(repo)?);
    let changes = differ.trees(old.copied(), Some(*new), &Pathspec::default())?;
    let mut out = Vec::new();
    differ.lists(&changes, formats, &mut out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// log / show
// ---------------------------------------------------------------------------

/// The subject (`%s`): the first paragraph of a message, lines joined by a space.
fn subject_bytes(msg: &[u8]) -> Vec<u8> {
    let blank = |l: &&[u8]| l.trim_ascii().is_empty();
    msg.split(|&b| b == b'\n')
        .skip_while(blank)
        .take_while(|l| !blank(l))
        .map(<[u8]>::trim_ascii_end)
        .collect::<Vec<_>>()
        .join(&b' ')
}

/// [`subject_bytes`] as text.
fn subject_of(msg: &[u8]) -> String {
    String::from_utf8_lossy(&subject_bytes(msg)).into_owned()
}

/// The body (`%b`): everything after the subject paragraph.
fn body_of(msg: &[u8]) -> Vec<u8> {
    let blank = |l: &&[u8]| l.trim_ascii().is_empty();
    let mut lines = msg
        .strip_suffix(b"\n")
        .unwrap_or(msg)
        .split(|&b| b == b'\n')
        .skip_while(blank)
        .skip_while(|l| !blank(l))
        .skip_while(blank)
        .peekable();
    let mut s = Vec::new();
    while let Some(l) = lines.next() {
        s.extend(l);
        if lines.peek().is_some() || msg.ends_with(b"\n") || !l.is_empty() {
            s.push(b'\n');
        }
    }
    s
}

/// Ref decorations, keyed by the decorated object, in git's display order.
struct Decorations {
    by_id: BTreeMap<ObjectId, Vec<String>>,
}

impl Decorations {
    fn load(repo: &Repository) -> Decorations {
        let mut by_id: BTreeMap<ObjectId, Vec<String>> = BTreeMap::new();
        let head = repo.refs().lookup("HEAD").ok();
        let head_branch = match &head {
            Some(Reference::Symbolic(t)) => Some(t.clone()),
            _ => None,
        };
        let refs = repo.refs().list().unwrap_or_default();
        // git prepends each decoration, so later refs (in sorted order) show
        // first; HEAD is added last and therefore leads.
        for (name, id) in refs.iter().rev() {
            if Some(name) == head_branch.as_ref() {
                continue;
            }
            let (label, is_tag) = if let Some(t) = name.strip_prefix("refs/tags/") {
                (format!("tag: {t}"), true)
            } else if let Some(h) = name.strip_prefix("refs/heads/") {
                (h.to_string(), false)
            } else if let Some(r) = name.strip_prefix("refs/remotes/") {
                (r.to_string(), false)
            } else {
                (name.clone(), false)
            };
            by_id.entry(*id).or_default().push(label.clone());
            if is_tag {
                let mut cur = *id;
                while let Ok(Object::Tag(t)) = repo.read_object(&cur) {
                    cur = t.object;
                    by_id.entry(cur).or_default().push(label.clone());
                }
            }
        }
        if let Ok(head_id) = repo.head_id() {
            let label = match &head_branch {
                Some(b) => format!("HEAD -> {}", shorten_ref(b)),
                None => "HEAD".to_string(),
            };
            by_id.entry(head_id).or_default().insert(0, label);
        }
        Decorations { by_id }
    }

    fn get(&self, id: &ObjectId) -> Option<String> {
        self.by_id.get(id).map(|v| v.join(", "))
    }
}

/// A `log`/`show` output format.
enum Pretty {
    Medium,
    Oneline,
    /// `--pretty=oneline`: full hash and subject.
    FullOneline,
    /// A user format; `terminator` is true for `tformat:`/`--format=`.
    Format {
        template: String,
        terminator: bool,
    },
}

/// Expands a `--format` template for one commit.
fn expand_format(
    repo: &Repository,
    id: &ObjectId,
    c: &Commit,
    template: &str,
    decor: &Decorations,
) -> Vec<u8> {
    let mut out = Vec::new();
    let ids = |ids: &[ObjectId], show: &dyn Fn(&ObjectId) -> String| {
        ids.iter().map(show).collect::<Vec<_>>().join(" ")
    };
    let mut rest = template;
    while let Some(at) = rest.find('%') {
        out.extend(rest[..at].bytes());
        rest = &rest[at + 1..];
        let who = match rest.as_bytes().first() {
            Some(b'a') => Some(&c.author),
            Some(b'c') => Some(&c.committer),
            _ => None,
        };
        let letter = rest.as_bytes().get(usize::from(who.is_some()));
        let value: Option<Vec<u8>> = match (who, letter) {
            (Some(who), Some(b'n')) => Some(who.name.clone()),
            (Some(who), Some(b'e')) => Some(who.email.clone()),
            (Some(who), Some(b't')) => Some(who.time.to_string().into()),
            (Some(who), Some(b'd')) => Some(fmt_date(who).into()),
            (Some(who), Some(b'i')) => Some(fmt_date_iso(who).into()),
            (None, Some(b'%')) => Some(b"%".to_vec()),
            (None, Some(b'n')) => Some(b"\n".to_vec()),
            (None, Some(b'H')) => Some(id.to_hex().into()),
            (None, Some(b'h')) => Some(abbrev(repo, id).into()),
            (None, Some(b'T')) => Some(c.tree.to_hex().into()),
            (None, Some(b't')) => Some(abbrev(repo, &c.tree).into()),
            (None, Some(b'P')) => Some(ids(&c.parents, &|p| p.to_hex()).into()),
            (None, Some(b'p')) => Some(ids(&c.parents, &|p| abbrev(repo, p)).into()),
            (None, Some(b's')) => Some(subject_bytes(&c.message)),
            (None, Some(b'b')) => Some(body_of(&c.message)),
            (None, Some(b'B')) => Some(c.message.clone()),
            (None, Some(b'd')) => {
                let names = decor.get(id).map(|d| format!(" ({d})"));
                Some(names.unwrap_or_default().into())
            }
            (None, Some(b'D')) => Some(decor.get(id).unwrap_or_default().into()),
            _ => None,
        };
        match value {
            Some(value) => {
                out.extend(value);
                rest = &rest[1 + usize::from(who.is_some())..];
            }
            // An unknown placeholder stays as it is.
            None => out.push(b'%'),
        }
    }
    out.extend(rest.bytes());
    out
}

/// A commit with its texts in UTF-8. git records in an `encoding` header what
/// else they are written in; of those, only Latin-1 is known here. Any other
/// text is shown as the bytes it is.
fn commit_in_utf8(mut c: Commit) -> Commit {
    let encoding = (c.extra_headers.split(|&b| b == b'\n'))
        .find_map(|l| l.strip_prefix(b"encoding "))
        .map(|e| String::from_utf8_lossy(e).to_ascii_lowercase());
    if matches!(
        encoding.as_deref(),
        Some("iso-8859-1" | "iso8859-1" | "latin1" | "latin-1")
    ) {
        for text in [
            &mut c.message,
            &mut c.author.name,
            &mut c.author.email,
            &mut c.committer.name,
            &mut c.committer.email,
        ] {
            *text = text
                .iter()
                .map(|&b| char::from(b))
                .collect::<String>()
                .into();
        }
    }
    c
}

/// A commit message indented by four spaces (git's medium format), with
/// leading and trailing blank lines dropped.
fn indent_message(msg: &[u8]) -> Vec<u8> {
    let blank = |l: &&[u8]| l.trim_ascii().is_empty();
    let lines: Vec<&[u8]> = msg.split(|&b| b == b'\n').skip_while(blank).collect();
    let end = lines.iter().rposition(|l| !blank(l)).map_or(0, |i| i + 1);
    let mut s = Vec::new();
    for l in &lines[..end] {
        s.extend(b"    ");
        s.extend(*l);
        s.push(b'\n');
    }
    s
}

/// The commits reachable from some tips, newest first by committer date (git's
/// default order: a date-ordered queue with first-seen tie-breaking), limited
/// to the ones that matter for a set of paths.
///
/// With a pathspec this is git's default "history simplification" (see
/// git-log(1)): a commit that has the selected paths just as one of its parents
/// does explains nothing about them, so it is left out, and only that parent
/// is followed. A whole branch whose changes to the paths a merge did not take
/// is left out this way. Commits are read as they are needed.
struct LogWalk<'r> {
    repo: &'r Repository,
    spec: &'r Pathspec,
    queue: std::collections::BinaryHeap<(i64, std::cmp::Reverse<u64>, ObjectId)>,
    /// The commits in `queue`.
    pending: BTreeMap<ObjectId, Commit>,
    seen: BTreeSet<ObjectId>,
}

impl<'r> LogWalk<'r> {
    fn new(repo: &'r Repository, tips: &[ObjectId], spec: &'r Pathspec) -> Result<Self, Fail> {
        let mut walk = LogWalk {
            repo,
            spec,
            queue: Default::default(),
            pending: BTreeMap::new(),
            seen: BTreeSet::new(),
        };
        for tip in tips {
            walk.push(*tip, read_commit(repo, tip)?);
        }
        Ok(walk)
    }

    fn push(&mut self, id: ObjectId, c: Commit) {
        if self.seen.insert(id) {
            let order = std::cmp::Reverse(self.seen.len() as u64);
            self.queue.push((c.committer.time, order, id));
            self.pending.insert(id, c);
        }
    }

    /// The next commit to show, if any.
    fn next(&mut self) -> Result<Option<(ObjectId, Commit)>, Fail> {
        while let Some((_, _, id)) = self.queue.pop() {
            let Some(c) = self.pending.remove(&id) else {
                continue;
            };
            // A missing parent (at the boundary of a shallow clone) ends that
            // line of history.
            let mut parents = Vec::new();
            for p in &c.parents {
                match self.pending.get(p) {
                    Some(pc) => parents.push((*p, pc.clone())),
                    None => {
                        if let Ok(Object::Commit(pc)) = self.repo.read_object(p) {
                            parents.push((*p, pc));
                        }
                    }
                }
            }
            let mut show = true;
            if !self.spec.is_empty() {
                let same = |old: Option<ObjectId>| -> Result<bool, Fail> {
                    let new = Some(c.tree);
                    Ok(tree_changes(self.repo, old, new, self.spec, Depth::First)?.is_empty())
                };
                if parents.is_empty() {
                    show = !same(None)?;
                }
                for n in 0..parents.len() {
                    if same(Some(parents[n].1.tree))? {
                        show = false;
                        parents = vec![parents.swap_remove(n)];
                        break;
                    }
                }
            }
            for (p, pc) in parents {
                self.push(p, pc);
            }
            if show {
                return Ok(Some((id, c)));
            }
        }
        Ok(None)
    }
}

/// All commits reachable from `tips`, in the order of [`LogWalk`].
fn walk_by_date(repo: &Repository, tips: &[ObjectId]) -> Result<Vec<(ObjectId, Commit)>, Fail> {
    let everything = Pathspec::default();
    let mut walk = LogWalk::new(repo, tips, &everything)?;
    std::iter::from_fn(|| walk.next().transpose()).collect()
}

/// Parses a `--pretty=`/`--format=` value.
fn parse_pretty(v: &str, is_format_flag: bool) -> Result<Pretty, Fail> {
    if let Some(t) = v.strip_prefix("format:") {
        return Ok(Pretty::Format {
            template: t.to_string(),
            terminator: false,
        });
    }
    if let Some(t) = v.strip_prefix("tformat:") {
        return Ok(Pretty::Format {
            template: t.to_string(),
            terminator: true,
        });
    }
    match v {
        "medium" => Ok(Pretty::Medium),
        "oneline" => Ok(Pretty::FullOneline),
        _ if v.contains('%') || (is_format_flag && v.is_empty()) => Ok(Pretty::Format {
            template: v.to_string(),
            terminator: true,
        }),
        other => Err(Fail::Fatal(format!("invalid --pretty format: {other}"))),
    }
}

/// How to show the changes of a merge commit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MergeDiff {
    /// Not at all (`log -p`).
    Omit,
    /// git's dense combined diff (`--cc`, and `show`).
    Dense,
    /// The combined diff with every hunk (`-c`).
    Full,
}

/// Prints commits, for `log` and `show`.
struct CommitPrinter<'r> {
    differ: Differ<'r>,
    pretty: Pretty,
    merges: MergeDiff,
    /// What to print of each commit's changes.
    formats: Formats,
    /// The paths whose changes to print.
    spec: Pathspec,
    decor: Decorations,
    /// Whether something was printed that the next commit is set off from.
    shown: bool,
}

impl<'r> CommitPrinter<'r> {
    /// Takes the option `arg` of `log` or `show`, if it is one they share.
    fn take(
        arg: &str,
        opts: &mut DiffOpts,
        pretty: &mut Pretty,
        merges: &mut MergeDiff,
    ) -> Result<bool, Fail> {
        match arg {
            "--oneline" => *pretty = Pretty::Oneline,
            "--cc" => *merges = MergeDiff::Dense,
            "-c" => *merges = MergeDiff::Full,
            _ => {
                if let Some(v) = arg.strip_prefix("--pretty=") {
                    *pretty = parse_pretty(v, false)?;
                } else if let Some(v) = arg.strip_prefix("--format=") {
                    *pretty = parse_pretty(v, true)?;
                } else {
                    return opts.take(arg);
                }
            }
        }
        Ok(true)
    }

    fn new(
        repo: &'r Repository,
        opts: DiffOpts,
        pretty: Pretty,
        merges: MergeDiff,
        default: Formats,
        spec: Pathspec,
    ) -> Result<Self, Fail> {
        Ok(CommitPrinter {
            formats: opts.formats(default)?,
            differ: Differ::new(repo, opts),
            decor: match pretty {
                Pretty::Format { .. } => Decorations::load(repo),
                _ => Decorations {
                    by_id: BTreeMap::new(),
                },
            },
            pretty,
            merges,
            spec,
            shown: false,
        })
    }

    /// The commit without its changes, in the chosen format.
    fn header(&self, id: &ObjectId, c: &Commit) -> Vec<u8> {
        let repo = self.differ.repo;
        match &self.pretty {
            Pretty::Oneline => {
                let mut s = format!("{} ", abbrev(repo, id)).into_bytes();
                s.extend(subject_bytes(&c.message));
                s.push(b'\n');
                s
            }
            Pretty::FullOneline => {
                let mut s = format!("{id} ").into_bytes();
                s.extend(subject_bytes(&c.message));
                s.push(b'\n');
                s
            }
            Pretty::Format { template, .. } => expand_format(repo, id, c, template, &self.decor),
            Pretty::Medium => {
                let mut s = format!("commit {id}\n").into_bytes();
                if c.parents.len() > 1 {
                    let ps: Vec<String> = c.parents.iter().map(|p| abbrev(repo, p)).collect();
                    s.extend(format!("Merge: {}\n", ps.join(" ")).bytes());
                }
                s.extend(b"Author: ");
                s.extend(person(&c.author));
                s.extend(format!("\nDate:   {}\n\n", fmt_date(&c.author)).bytes());
                s.extend(indent_message(&c.message));
                s
            }
        }
    }

    /// The commit's changes: against its parent (or the empty tree for a
    /// root), or for a merge against all of its parents combined.
    ///
    /// Returns whether they are to be set off from the header: there are any,
    /// even if the format has nothing to say about them, or it is a combined
    /// diff.
    fn changes(&self, c: &Commit, out: &mut Vec<u8>) -> Result<bool, Fail> {
        let repo = self.differ.repo;
        let combined = c.parents.len() > 1;
        if self.formats == Formats::NONE || (combined && self.merges == MergeDiff::Omit) {
            return Ok(false);
        }
        let mut against = Vec::new();
        for p in &c.parents {
            // As in the walk: beyond the boundary of a shallow clone there is
            // nothing.
            let parent = match repo.read_object(p) {
                Ok(Object::Commit(p)) => Some(p.tree),
                Err(puregit::Error::NotFound(_)) if !combined => None,
                Ok(_) => return Err(format!("object {p} is not a commit").into()),
                Err(e) => return Err(e.into()),
            };
            against.push(self.differ.trees(parent, Some(c.tree), &self.spec)?);
        }
        if !combined {
            let changes = match against.pop() {
                Some(changes) => changes,
                None => self.differ.trees(None, Some(c.tree), &self.spec)?,
            };
            self.differ.print(&changes, self.formats, out)?;
            return Ok(!changes.is_empty());
        }
        let first = against[0].clone();
        self.differ.print_combined(
            &combined_changes(against),
            &first,
            self.formats,
            self.merges == MergeDiff::Dense,
            out,
        )?;
        Ok(true)
    }

    /// Prints a commit and what it changed.
    fn commit(&mut self, id: &ObjectId, c: Commit, out: &mut Vec<u8>) -> CmdResult {
        let c = commit_in_utf8(c);
        // An empty format prints nothing at all for the commit itself.
        let silent = matches!(&self.pretty, Pretty::Format { template, .. } if template.is_empty());
        let one_line = matches!(self.pretty, Pretty::Oneline | Pretty::FullOneline);
        let terminated = matches!(
            self.pretty,
            Pretty::Format {
                terminator: true,
                ..
            }
        );
        if self.shown && !one_line && !terminated {
            out.push(b'\n');
        }
        self.shown = true;
        out.extend(self.header(id, &c));
        if terminated && !silent {
            out.push(b'\n');
        }
        let mut changes = Vec::new();
        let set_off = self.changes(&c, &mut changes)?;
        let combined = c.parents.len() > 1;
        if set_off && !silent && (combined || !one_line) {
            if self.formats.stat && self.formats.patch && !one_line && !combined {
                out.extend(b"---");
            }
            out.push(b'\n');
        }
        out.extend(changes);
        Ok(())
    }

    /// Renders one object for `show`, going on from a tag to its target.
    fn object(&mut self, spec: &str, id: &ObjectId, out: &mut Vec<u8>) -> CmdResult {
        match self.differ.repo.read_object(id)? {
            Object::Commit(c) => self.commit(id, c, out),
            Object::Tag(t) => {
                if std::mem::replace(&mut self.shown, true) {
                    out.push(b'\n');
                }
                out.extend(b"tag ");
                out.extend(&t.name);
                out.push(b'\n');
                if let Some(tagger) = &t.tagger {
                    out.extend(b"Tagger: ");
                    out.extend(person(tagger));
                    out.extend(format!("\nDate:   {}\n", fmt_date(tagger)).bytes());
                }
                out.push(b'\n');
                out.extend(&t.message);
                self.object(spec, &t.object, out)
            }
            Object::Tree(t) => {
                if std::mem::replace(&mut self.shown, true) {
                    out.push(b'\n');
                }
                out.extend(format!("tree {spec}\n\n").bytes());
                for e in &t.entries {
                    out.extend(&e.name);
                    if e.mode == FileMode::Tree {
                        out.push(b'/');
                    }
                    out.push(b'\n');
                }
                Ok(())
            }
            Object::Blob(bytes) => {
                out.extend(bytes);
                Ok(())
            }
        }
    }
}

/// `Name <email>`.
fn person(who: &Signature) -> Vec<u8> {
    [&who.name[..], b" <", &who.email, b">"].concat()
}

/// `log [<options>] [<rev>...] [--] [<path>...]`. `-p` and the other diff
/// options add each commit's changes; a merge has none unless `--cc` or `-c`
/// asks for its combined diff, as in git. Paths limit both the changes and the
/// commits (see [`LogWalk`]).
fn cmd_log(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut opts = DiffOpts::porcelain(&repo)?;
    let mut pretty = Pretty::Medium;
    let mut merges = MergeDiff::Omit;
    let mut max: Option<usize> = None;
    let mut before = Vec::new();
    // A negative number is no limit.
    let count = |v: &str| -> Result<Option<usize>, Fail> {
        match v.parse::<i64>() {
            Ok(n) => Ok(usize::try_from(n).ok()),
            Err(_) => Err(Fail::Fatal(format!("'{v}': not an integer"))),
        }
    };
    let dashes = args.iter().position(|a| a == "--");
    let mut given = args[..dashes.unwrap_or(args.len())].iter();
    while let Some(a) = given.next() {
        let a = a.as_str();
        let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
        if a == "-n" || a == "--max-count" {
            let v = given
                .next()
                .ok_or_else(|| Fail::Code(128, format!("error: {a} requires an argument")))?;
            max = count(v)?;
        } else if let Some(v) = a.strip_prefix("--max-count=") {
            max = count(v)?;
        } else if let Some(v) = a.strip_prefix('-').filter(|v| digits(v)) {
            max = count(v)?;
        } else if let Some(v) = a.strip_prefix("-n") {
            max = count(v)?;
        } else if !a.starts_with('-') {
            before.push(a.to_string());
        } else if !CommitPrinter::take(a, &mut opts, &mut pretty, &mut merges)? {
            return Err(Fail::Fatal(format!("unrecognized argument: {a}")));
        }
    }
    let cwd = Cwd::of(&repo)?;
    let (revs, spec) =
        split_revs_and_paths(&repo, &cwd, &before, dashes.map(|at| &args[at + 1..]))?;
    let mut tips = Vec::new();
    if revs.is_empty() {
        match repo.head_id() {
            Ok(h) => tips.push(h),
            Err(_) => {
                let b = head_branch(&repo).unwrap_or_else(|| "HEAD".into());
                return Err(format!(
                    "your current branch '{}' does not have any commits yet",
                    shorten_ref(&b)
                )
                .into());
            }
        }
    }
    for r in &revs {
        tips.push(resolve_commit(&repo, r)?);
    }
    // `--cc` and `-c` ask for patches unless something else is asked for.
    let default = Formats {
        patch: merges != MergeDiff::Omit,
        ..Formats::NONE
    };
    let mut walk = LogWalk::new(&repo, &tips, &spec)?;
    let mut printer = CommitPrinter::new(&repo, opts, pretty, merges, default, spec.clone())?;
    let mut left = max.unwrap_or(usize::MAX);
    while left > 0
        && let Some((id, c)) = walk.next()?
    {
        left -= 1;
        let mut out = Vec::new();
        printer.commit(&id, c, &mut out)?;
        emit(&out);
    }
    Ok(())
}

/// `show [<options>] [<object>...] [--] [<path>...]` (default `HEAD`) — display
/// objects. A commit prints its header and message followed by its changes (for
/// a merge, the dense combined diff, or with `-c` the full one), which paths
/// limit; a tag prints its header and then the object it points at; a tree
/// lists its entry names; a blob prints its raw contents.
fn cmd_show(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut opts = DiffOpts::porcelain(&repo)?;
    let mut pretty = Pretty::Medium;
    let mut merges = MergeDiff::Dense;
    let mut before = Vec::new();
    let dashes = args.iter().position(|a| a == "--");
    for a in &args[..dashes.unwrap_or(args.len())] {
        if !a.starts_with('-') {
            before.push(a.clone());
        } else if !CommitPrinter::take(a, &mut opts, &mut pretty, &mut merges)? {
            return Err(Fail::Fatal(format!("unrecognized argument: {a}")));
        }
    }
    let cwd = Cwd::of(&repo)?;
    let (mut specs, paths) =
        split_revs_and_paths(&repo, &cwd, &before, dashes.map(|at| &args[at + 1..]))?;
    if specs.is_empty() {
        specs.push("HEAD".into());
    }
    let ids = specs
        .iter()
        .map(|spec| resolve_rev(&repo, spec))
        .collect::<Result<Vec<_>, _>>()?;
    let mut printer = CommitPrinter::new(&repo, opts, pretty, merges, Formats::PATCH, paths)?;
    for (spec, id) in specs.iter().zip(&ids) {
        let mut out = Vec::new();
        printer.object(spec, id, &mut out)?;
        emit(&out);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Diff machinery
// ---------------------------------------------------------------------------

/// One side of a file diff: its mode and blob id.
type Side = (u32, ObjectId);

/// A changed path.
#[derive(Clone)]
struct Change {
    path: Vec<u8>,
    old: Option<Side>,
    new: Option<Side>,
    /// The new side's content when it is in the work tree rather than in the
    /// object store.
    content: Option<Vec<u8>>,
    /// Whether the raw format shows the new side's id although it is in the
    /// work tree. git does not compute ids for the sake of printing them, but
    /// it does to find renames.
    hashed: bool,
    /// Not a change but the record that the path has unresolved conflicts. The
    /// sides then matter to the raw format only.
    unmerged: bool,
    /// Where the old side is from, if it had another path.
    from: Option<Origin>,
}

/// The old path of a renamed or copied file.
#[derive(Clone)]
struct Origin {
    path: Vec<u8>,
    similarity: puregit::rename::Similarity,
    /// Whether the old path is still there, or has another new path already.
    copy: bool,
}

impl Change {
    fn new(path: &[u8], old: Option<Side>, new: Option<Side>) -> Change {
        Change {
            path: path.to_vec(),
            old,
            new,
            content: None,
            hashed: false,
            unmerged: false,
            from: None,
        }
    }

    fn unmerged(path: &[u8], old: Option<Side>, new: Option<Side>) -> Change {
        Change {
            unmerged: true,
            ..Change::new(path, old, new)
        }
    }

    /// The path of the old side.
    fn old_path(&self) -> &[u8] {
        self.from.as_ref().map_or(&self.path, |f| &f.path)
    }

    /// The modes of both sides.
    fn modes(&self) -> (Option<u32>, Option<u32>) {
        (self.old.map(|s| s.0), self.new.map(|s| s.0))
    }

    /// The letter for the kind of change (`--name-status`, `--raw`).
    fn letter(&self) -> char {
        match (&self.from, self.modes()) {
            _ if self.unmerged => 'U',
            (Some(from), _) if from.copy => 'C',
            (Some(_), _) => 'R',
            (None, (None, Some(_))) => 'A',
            (None, (Some(_), None)) => 'D',
            (None, (old, new)) if type_changed(old, new) => 'T',
            _ => 'M',
        }
    }
}

/// The mode and id of a tree entry.
type Entry = (FileMode, ObjectId);

fn side_of(e: Entry) -> Side {
    (mode_num(e.0), e.1)
}

/// How far [`tree_changes`] goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Depth {
    /// Every changed file.
    Files,
    /// The entries of the trees themselves; a changed directory is one change.
    Entries,
    /// Until the first change, which tells whether there is any.
    First,
}

/// The changes between two trees (`None` is the empty tree) to the paths that
/// `spec` selects, in path order. Directories that are the same on both sides,
/// or cannot hold a selected path, are not even read.
fn tree_changes(
    repo: &Repository,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    spec: &Pathspec,
    depth: Depth,
) -> Result<Vec<Change>, Fail> {
    let read = |id: Option<ObjectId>| -> Result<Tree, Fail> {
        match id.map(|id| repo.read_object(&id)).transpose()? {
            None => Ok(Tree {
                entries: Vec::new(),
            }),
            Some(Object::Tree(t)) => Ok(t),
            Some(_) => Err("not a tree".into()),
        }
    };
    let mut out = Vec::new();
    // Directories left to compare, as `(path with trailing slash, old, new)`.
    let mut todo = vec![(Vec::new(), old, new)];
    while let Some((dir, old, new)) = todo.pop() {
        if old == new {
            continue;
        }
        let (old, new) = (read(old)?, read(new)?);
        let mut sides: BTreeMap<&[u8], [Option<Entry>; 2]> = BTreeMap::new();
        for (n, tree) in [&old, &new].into_iter().enumerate() {
            for e in &tree.entries {
                sides.entry(&e.name).or_default()[n] = Some((e.mode, e.id));
            }
        }
        for (name, sides) in sides {
            if sides[0] == sides[1] {
                continue;
            }
            let path = [&dir, name].concat();
            let is_dir = |e: &Entry| e.0 == FileMode::Tree;
            let dirs = sides.map(|s| s.filter(|e| is_dir(e)).map(|e| e.1));
            let has_dir = dirs != [None, None];
            if depth == Depth::Entries {
                if spec.matches(&path) || (has_dir && names_directory(spec, &path)) {
                    let [old, new] = sides.map(|s| s.map(side_of));
                    // A file in place of a directory is two changes.
                    if dirs[0].is_some() == dirs[1].is_some() || old.is_none() || new.is_none() {
                        out.push(Change::new(&path, old, new));
                    } else {
                        out.push(Change::new(&path, old, None));
                        out.push(Change::new(&path, None, new));
                    }
                }
                continue;
            }
            let [old, new] = sides.map(|s| s.filter(|e| !is_dir(e)).map(side_of));
            if (old.is_some() || new.is_some()) && old != new && spec.matches(&path) {
                out.push(Change::new(&path, old, new));
            }
            if has_dir && spec.may_match_beneath(&path) {
                todo.push(([&path[..], b"/"].concat(), dirs[0], dirs[1]));
            }
        }
        if depth == Depth::First && !out.is_empty() {
            break;
        }
    }
    // Directories sort as if they ended in a slash.
    out.sort_by_cached_key(|c| {
        let (old, new) = c.modes();
        let dir = new.or(old) == Some(mode_num(FileMode::Tree));
        [&c.path[..], if dir { b"/" } else { b"" }].concat()
    });
    Ok(out)
}

/// Whether git shows the directory `dir` for a pathspec when it does not look
/// into directories: if the pathspec matches it, or names something beneath it
/// in plain letters, before any wildcard. (`*/f` could be anywhere, and shows no
/// directory.) What is to be excluded makes no difference.
fn names_directory(spec: &Pathspec, dir: &[u8]) -> bool {
    let inside = [dir, b"/"].concat();
    spec.included().next().is_none()
        || spec.included().any(|item| {
            let magic = item.magic();
            let plain = item
                .path()
                .iter()
                .take_while(|b| magic.literal || !b"*?[\\".contains(b))
                .count();
            item.matches(dir).is_some()
                || item.path()[..plain]
                    .get(..inside.len())
                    .is_some_and(|start| {
                        start == inside || (magic.icase && start.eq_ignore_ascii_case(&inside))
                    })
        })
}

/// The text a diff compares for one side of a file: a blob's content, nothing
/// for an absent side, and git's one-line description for a submodule (whose
/// commit is not in this repository).
fn side_content(repo: &Repository, side: Option<Side>) -> Result<Vec<u8>, Fail> {
    match side {
        None => Ok(Vec::new()),
        Some((0o160000, id)) => Ok(format!("Subproject commit {id}\n").into_bytes()),
        Some((_, id)) => Ok(read_raw(repo, &id)?.1),
    }
}

/// Whether a file is shown as binary: by its content (see
/// [`puregit::diff::is_binary`]), or because it is too large to compare (git's
/// default `core.bigFileThreshold`, 512 MiB).
fn is_binary(b: &[u8]) -> bool {
    b.len() > 512 << 20 || puregit::diff::is_binary(b)
}

/// Whether both sides exist but are different kinds of entry (regular file,
/// symbolic link, submodule); the executable bit does not matter.
fn type_changed(old: Option<u32>, new: Option<u32>) -> bool {
    const KIND: u32 = 0o170000;
    matches!((old, new), (Some(o), Some(n)) if o & KIND != n & KIND)
}

/// The ways to print a set of changes, of which several can be asked for at
/// once. They appear in the order of the fields.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Formats {
    /// `--name-status`. Like `--name-only`, it is alone or not at all.
    name_status: bool,
    names: bool,
    raw: bool,
    numstat: bool,
    stat: bool,
    shortstat: bool,
    summary: bool,
    patch: bool,
}

impl Formats {
    const PATCH: Formats = Formats {
        patch: true,
        ..Formats::NONE
    };
    const RAW: Formats = Formats {
        raw: true,
        ..Formats::NONE
    };
    const NONE: Formats = Formats {
        name_status: false,
        names: false,
        raw: false,
        numstat: false,
        stat: false,
        shortstat: false,
        summary: false,
        patch: false,
    };
}

/// The options common to `diff`, `show`, `log` and `diff-tree`, preset from the
/// configuration.
struct DiffOpts {
    /// What was asked for; `None` is `-s`, nothing.
    formats: Option<Formats>,
    hunks: puregit::diff::HunkOptions,
    /// `-a`: whether to compare binary files as text.
    text: bool,
    /// Whether to look for renames.
    renames: bool,
    /// How to, if so.
    detect: puregit::rename::RenameOptions,
    /// `--find-copies-harder`: whether unchanged files count as sources of
    /// copies.
    harder: bool,
    /// What goes before the old and the new path in a patch.
    prefixes: [String; 2],
    /// Whether the prefixes are to say what is compared
    /// (`diff.mnemonicPrefix`).
    mnemonic: bool,
    /// `core.quotePath`.
    quote_high: bool,
    /// Whether `--raw` shows object ids in full (`diff-tree`).
    full_ids: bool,
    /// The `<width>`, `<name-width>` and `<count>` of `--stat`.
    stat: [Option<usize>; 3],
}

impl DiffOpts {
    /// The settings that count for every command (git calls them "basic").
    fn plumbing(repo: &Repository) -> Result<DiffOpts, Fail> {
        let config = StatusConfig(repo.effective_config()?);
        let on = |section, name| Ok::<_, Fail>(config.bool(section, name)? != Some(false));
        let mut hunks =
            puregit::diff::HunkOptions::new().with_indent_heuristic(on("diff", "indentHeuristic")?);
        hunks.minimal = config.get("diff", None, "algorithm") == Some("minimal");
        let mut detect = puregit::rename::RenameOptions::new();
        // Zero and negative values lift the limit.
        if let Some(limit) =
            (config.get("diff", None, "renameLimit")).and_then(|v| v.trim().parse::<i64>().ok())
        {
            detect.limit = usize::try_from(limit).unwrap_or(0);
        }
        Ok(DiffOpts {
            formats: Some(Formats::NONE),
            hunks,
            text: false,
            renames: false,
            detect,
            harder: false,
            prefixes: ["a/".into(), "b/".into()],
            mnemonic: false,
            quote_high: on("core", "quotePath")?,
            full_ids: true,
            stat: [None; 3],
        })
    }

    /// The settings for commands whose output is for people: these also detect
    /// renames unless `diff.renames` says otherwise.
    fn porcelain(repo: &Repository) -> Result<DiffOpts, Fail> {
        let config = StatusConfig(repo.effective_config()?);
        let mut opts = DiffOpts::plumbing(repo)?;
        opts.full_ids = false;
        if let Some(v) = config.get("diff", None, "context") {
            opts.hunks.context = v
                .trim()
                .parse()
                .map_err(|_| Fail::Fatal(format!("bad config variable 'diff.context': '{v}'")))?;
        }
        opts.detect.copies = matches!(config.get("diff", None, "renames"), Some("copies" | "copy"));
        opts.renames = opts.detect.copies || config.bool("diff", "renames")? != Some(false);
        if config.bool("diff", "noprefix")? == Some(true) {
            opts.prefixes = Default::default();
        } else {
            opts.mnemonic = config.bool("diff", "mnemonicPrefix")? == Some(true);
        }
        Ok(opts)
    }

    /// Takes the option `arg` if it is a diff option.
    fn take(&mut self, arg: &str) -> Result<bool, Fail> {
        let formats = |opts: &mut DiffOpts, set: &dyn Fn(&mut Formats)| {
            set(opts.formats.get_or_insert_default());
        };
        let number = |v: &str, message: &str| {
            v.parse::<usize>()
                .map_err(|_| Fail::Usage(format!("error: {message}")))
        };
        let find = |opts: &mut DiffOpts, v: &str, copies: bool| {
            if !v.bytes().all(|b| b.is_ascii_digit() || b".%".contains(&b)) {
                let what = if copies { "copies" } else { "renames" };
                return Err(Fail::Usage(format!(
                    "error: invalid argument to find-{what}"
                )));
            }
            opts.detect.min_similarity =
                rename_threshold(v).unwrap_or(puregit::rename::RenameOptions::new().min_similarity);
            opts.detect.copies = copies;
            opts.renames = true;
            Ok(())
        };
        match arg {
            "-p" | "-u" | "--patch" => formats(self, &|f| f.patch = true),
            "-s" | "--no-patch" => self.formats = None,
            "--raw" => formats(self, &|f| f.raw = true),
            "--numstat" => formats(self, &|f| f.numstat = true),
            "--stat" => formats(self, &|f| f.stat = true),
            "--shortstat" => formats(self, &|f| f.shortstat = true),
            "--summary" => formats(self, &|f| f.summary = true),
            "--name-only" => formats(self, &|f| f.names = true),
            "--name-status" => formats(self, &|f| f.name_status = true),
            "--patch-with-stat" => formats(self, &|f| (f.patch, f.stat) = (true, true)),
            "--patch-with-raw" => formats(self, &|f| (f.patch, f.raw) = (true, true)),
            "-a" | "--text" => self.text = true,
            "--no-renames" => self.renames = false,
            "--find-copies-harder" => {
                find(self, "", true)?;
                self.harder = true;
            }
            "--minimal" => self.hunks.minimal = true,
            "--no-minimal" => self.hunks.minimal = false,
            "--indent-heuristic" => self.hunks.indent_heuristic = true,
            "--no-indent-heuristic" => self.hunks.indent_heuristic = false,
            "--no-prefix" => (self.prefixes, self.mnemonic) = (Default::default(), false),
            "--default-prefix" => {
                (self.prefixes, self.mnemonic) = (["a/".into(), "b/".into()], false);
            }
            _ => {
                if let Some(v) = arg.strip_prefix("--stat=") {
                    self.stat = [None; 3];
                    for (n, v) in v.split(',').enumerate() {
                        let slot = self.stat.get_mut(n).ok_or_else(|| {
                            Fail::Usage(format!("error: invalid --stat value: {v}"))
                        })?;
                        *slot = Some(number(v, &format!("invalid --stat value: {v}"))?);
                    }
                    formats(self, &|f| f.stat = true);
                } else if let Some(v) =
                    (arg.strip_prefix("-U")).or_else(|| arg.strip_prefix("--unified="))
                {
                    if !v.is_empty() {
                        self.hunks.context = number(v, "--unified expects a numerical value")?;
                    }
                    formats(self, &|f| f.patch = true);
                } else if let Some(v) = arg.strip_prefix("--diff-algorithm=") {
                    self.hunks.minimal = match v {
                        "minimal" => true,
                        "myers" | "default" => false,
                        _ => {
                            return Err(Fail::Usage(format!(
                                "error: diff algorithm '{v}' is not supported"
                            )));
                        }
                    };
                } else if arg == "--find-renames" {
                    find(self, "", false)?;
                } else if arg == "--find-copies" {
                    find(self, "", true)?;
                } else if let Some(v) =
                    (arg.strip_prefix("-M")).or_else(|| arg.strip_prefix("--find-renames="))
                {
                    find(self, v, false)?;
                } else if let Some(v) =
                    (arg.strip_prefix("-C")).or_else(|| arg.strip_prefix("--find-copies="))
                {
                    // If copies are looked for already, be it by the configuration,
                    // this asks for the harder search.
                    self.harder |= self.renames && self.detect.copies;
                    find(self, v, true)?;
                } else if let Some(v) = arg.strip_prefix("-l") {
                    self.detect.limit = number(v, "-l expects a numerical value")?;
                } else {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// The formats to print, given what the command prints by default.
    fn formats(&self, default: Formats) -> Result<Formats, Fail> {
        match self.formats {
            None => Ok(Formats::NONE),
            Some(f) if f == Formats::NONE => Ok(default),
            Some(f) if f.names && f.name_status => Err("options '--name-only', '--name-status', \
                 '--check', and '-s' cannot be used together"
                .into()),
            Some(f) if f.names || f.name_status => Ok(Formats {
                names: f.names,
                name_status: f.name_status,
                ..Formats::NONE
            }),
            Some(f) => Ok(f),
        }
    }
}

/// What `--stat` and the like say about one file.
struct FileStat {
    /// The path, or for a rename both in short, quoted.
    name: Vec<u8>,
    counts: Counts,
}

enum Counts {
    /// Lines added and removed.
    Lines(usize, usize),
    /// Sizes before and after of a binary file.
    Binary(usize, usize),
    Unmerged,
}

/// The result side of a combined diff.
enum Merged {
    /// An entry of a tree, or `None` if the merge deleted the path.
    Tree(Option<Side>),
    /// The work tree's file (mode and content), or `None` if it is missing.
    /// This is how `diff` shows a path with unresolved conflicts.
    Work(Option<(u32, Vec<u8>)>),
}

/// A path that a merge result has unlike any of its parents: the change
/// against each of them.
type CombinedChange = Vec<Change>;

/// The paths a combined diff covers: those in every one of `lists`, which are
/// the changes against each parent.
fn combined_changes(lists: Vec<Vec<Change>>) -> Vec<CombinedChange> {
    let parents = lists.len();
    let mut by_path: BTreeMap<Vec<u8>, CombinedChange> = BTreeMap::new();
    for change in lists.into_iter().flatten() {
        by_path.entry(change.path.clone()).or_default().push(change);
    }
    by_path
        .into_values()
        .filter(|c| c.len() == parents)
        .collect()
}

/// Prints changes, by the given options.
struct Differ<'r> {
    repo: &'r Repository,
    opts: DiffOpts,
    /// What the attributes say about the paths seen so far: binary, text, or
    /// nothing.
    attributes: std::cell::RefCell<BTreeMap<Vec<u8>, Option<bool>>>,
}

impl<'r> Differ<'r> {
    fn new(repo: &'r Repository, opts: DiffOpts) -> Self {
        Differ {
            repo,
            opts,
            attributes: Default::default(),
        }
    }

    /// Looks up the `diff` attribute of paths (see gitattributes(5)): `-diff`,
    /// which `binary` implies, makes a file binary whatever it holds, `diff`
    /// makes it text, and `diff=<driver>` leaves it to the setting
    /// `diff.<driver>.binary`.
    fn load_attributes<'a>(&self, paths: impl Iterator<Item = &'a [u8]>) -> CmdResult {
        use puregit::lfs::attributes::AttributeValue;
        let mut known = self.attributes.borrow_mut();
        let new: Vec<&[u8]> = paths.filter(|p| !known.contains_key(*p)).collect();
        if new.is_empty() {
            return Ok(());
        }
        let attributes = self.repo.attributes_for(new.iter().copied())?;
        for path in new {
            let binary = match attributes.get(path, "diff") {
                AttributeValue::Unspecified => None,
                AttributeValue::Set => Some(false),
                AttributeValue::Unset => Some(true),
                AttributeValue::Value(driver) => {
                    let driver = String::from_utf8_lossy(&driver);
                    let config = self.repo.effective_config()?;
                    let setting = config.get("diff", Some(&driver), "binary");
                    setting.and_then(status_bool)
                }
            };
            known.insert(path.to_vec(), binary);
        }
        Ok(())
    }

    /// The changes between two trees, renames included.
    fn trees(
        &self,
        old: Option<ObjectId>,
        new: Option<ObjectId>,
        spec: &Pathspec,
    ) -> Result<Vec<Change>, Fail> {
        let changes = tree_changes(self.repo, old, new, spec, Depth::Files)?;
        self.find_renames(changes, || {
            let mut all = BTreeMap::new();
            if let Some(old) = &old {
                all = puregit::walk::flatten_tree(self.repo.history(), old)?;
            }
            Ok(all
                .into_iter()
                .filter(|(path, _)| spec.matches(path))
                .map(|(path, e)| (path, side_of(e)))
                .collect())
        })
    }

    /// Turns pairs of a deletion and an addition into renames, and additions
    /// into copies, as the options say. `all` lists the whole old side, which
    /// only `--find-copies-harder` needs.
    fn find_renames(
        &self,
        changes: Vec<Change>,
        all: impl FnOnce() -> Result<Vec<(Vec<u8>, Side)>, Fail>,
    ) -> Result<Vec<Change>, Fail> {
        use puregit::rename::{self, Candidate};
        let options = &self.opts.detect;
        if !self.opts.renames {
            return Ok(changes);
        }
        let gone = |c: &&Change| !c.unmerged && c.old.is_some() && c.new.is_none();
        let added = |c: &&Change| !c.unmerged && c.old.is_none() && c.new.is_some();
        // The files that new ones may come from. For copies that is everything
        // that changed, with its old content.
        let deleted: BTreeSet<Vec<u8>> = (changes.iter().filter(gone))
            .map(|c| c.path.clone())
            .collect();
        let mut sources: Vec<(Vec<u8>, Side)> = changes
            .iter()
            .filter(|c| gone(c) || (options.copies && !c.unmerged))
            .filter_map(|c| Some((c.path.clone(), c.old?)))
            .collect();
        let targets: Vec<&Change> = changes.iter().filter(added).collect();
        if targets.is_empty() {
            return Ok(changes);
        }
        if options.copies && self.opts.harder {
            sources = all()?;
        }
        if sources.is_empty() {
            return Ok(changes);
        }
        fn candidate(path: &[u8], side: Side) -> Result<Candidate<'_>, Fail> {
            let mode = FileMode::from_mode_bits(side.0)?;
            Ok(Candidate::new(path, mode, side.1))
        }
        let old = (sources.iter())
            .map(|(path, side)| {
                Ok::<_, Fail>(candidate(path, *side)?.with_kept(!deleted.contains(path)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let new = (targets.iter())
            .filter_map(|c| Some(candidate(&c.path, c.new?)))
            .collect::<Result<Vec<_>, _>>()?;
        let in_work: BTreeMap<&[u8], &Vec<u8>> = targets
            .iter()
            .filter_map(|c| Some((&c.path[..], c.content.as_ref()?)))
            .collect();
        let found = rename::detect(&old, &new, options, |side, c| {
            match in_work.get(c.path).filter(|_| side == rename::Side::Added) {
                Some(content) => Ok(content.to_vec()),
                None => Ok(read_raw(self.repo, &c.id)?.1),
            }
        })?;
        if let Some(needed) = found.limit_needed {
            emit_err(
                format!(
                    "warning: exhaustive rename detection was skipped due to too many files.\n\
                     warning: you may want to set your diff.renameLimit variable to at least \
                     {needed} and retry the command.\n"
                )
                .as_bytes(),
            );
        }

        let mut origins: BTreeMap<Vec<u8>, (Side, Origin)> = BTreeMap::new();
        let mut renamed: BTreeSet<Vec<u8>> = BTreeSet::new();
        for pair in &found.pairs {
            let (path, side) = &sources[pair.deleted];
            if !pair.copy {
                renamed.insert(path.clone());
            }
            let origin = Origin {
                path: path.clone(),
                similarity: pair.similarity,
                copy: pair.copy,
            };
            origins.insert(targets[pair.added].path.clone(), (*side, origin));
        }
        let mut out = Vec::new();
        for mut c in changes {
            if gone(&&c) && renamed.contains(&c.path) {
                continue;
            }
            if added(&&c) {
                c.hashed = true;
                if let Some((side, origin)) = origins.remove(&c.path) {
                    (c.old, c.from) = (Some(side), Some(origin));
                }
            }
            out.push(c);
        }
        Ok(out)
    }

    /// A path as printed.
    fn path(&self, path: &[u8]) -> Vec<u8> {
        quote_path_bytes(path, self.opts.quote_high)
    }

    /// The name of a file on the old (0) or new (1) side in a patch.
    fn label(&self, side: usize, path: &[u8]) -> Vec<u8> {
        self.path(&[self.opts.prefixes[side].as_bytes(), path].concat())
    }

    /// Whether the content of the file `path` is not to be shown as text.
    fn is_binary(&self, path: &[u8], content: &[u8]) -> bool {
        let attribute = self.attributes.borrow().get(path).copied().flatten();
        !self.opts.text && attribute.unwrap_or_else(|| is_binary(content))
    }

    /// Both contents of a changed file.
    fn contents(&self, c: &Change) -> Result<(Vec<u8>, Vec<u8>), Fail> {
        let new = match &c.content {
            Some(content) if c.new.is_some() => content.clone(),
            _ => side_content(self.repo, c.new)?,
        };
        Ok((side_content(self.repo, c.old)?, new))
    }

    /// Prints ordinary changes in every format but the patch.
    fn lists(&self, changes: &[Change], formats: Formats, out: &mut Vec<u8>) -> CmdResult {
        for c in changes {
            if formats.names {
                out.extend(self.path(&c.path));
            } else if formats.name_status {
                out.extend(self.status_and_path(c));
            } else if formats.raw {
                let zero = ObjectId::zero(self.repo.algo());
                let id = |side: Option<Side>| match (self.opts.full_ids, side) {
                    (true, side) => side.map_or(zero, |s| s.1).to_hex(),
                    (false, Some((_, id))) if id != zero => abbrev(self.repo, &id),
                    (false, _) => "0".repeat(7),
                };
                let (old, new) = c.modes();
                // What is in the work tree has no id that git would know.
                let in_work = c.content.is_some() && !c.hashed;
                out.extend(
                    format!(
                        ":{:06o} {:06o} {} {} ",
                        old.unwrap_or(0),
                        new.unwrap_or(0),
                        id(c.old),
                        id(c.new.filter(|_| !in_work)),
                    )
                    .bytes(),
                );
                out.extend(self.status_and_path(c));
            } else {
                break;
            }
            out.push(b'\n');
        }
        if !(formats.numstat || formats.stat || formats.shortstat || formats.summary) {
            return Ok(());
        }
        let stats = if formats.numstat || formats.stat || formats.shortstat {
            self.stats(changes)?
        } else {
            Vec::new()
        };
        if formats.numstat {
            for s in &stats {
                match s.counts {
                    Counts::Lines(ins, del) => out.extend(format!("{ins}\t{del}\t").bytes()),
                    Counts::Binary(..) => out.extend(b"-\t-\t"),
                    Counts::Unmerged => out.extend(b"0\t0\t"),
                }
                out.extend(&s.name);
                out.push(b'\n');
            }
        }
        if formats.stat {
            self.stat_graph(&stats, out);
        }
        if (formats.stat || formats.shortstat) && !stats.is_empty() {
            let mut totals = (0, 0, 0);
            for s in &stats {
                match s.counts {
                    Counts::Unmerged => continue,
                    Counts::Lines(ins, del) => totals = (totals.0, totals.1 + ins, totals.2 + del),
                    Counts::Binary(..) => {}
                }
                totals.0 += 1;
            }
            let line = change_totals(totals.0, totals.1, totals.2);
            if formats.stat {
                out.extend(line.bytes());
            }
            if formats.shortstat {
                out.extend(line.bytes());
            }
        }
        if formats.summary {
            for c in changes {
                self.summary(c, out);
            }
        }
        Ok(())
    }

    /// `R087<TAB>old<TAB>new`, or `M<TAB>path`.
    fn status_and_path(&self, c: &Change) -> Vec<u8> {
        let mut out = c.letter().to_string().into_bytes();
        if let Some(from) = &c.from {
            out.extend(format!("{:03}\t", from.similarity.percent()).bytes());
            out.extend(self.path(&from.path));
        }
        out.push(b'\t');
        out.extend(self.path(&c.path));
        out
    }

    /// The path of a change in one word: for a rename `old => new`, with the
    /// directories (and the end) they share outside of braces, as in
    /// `src/{old => new}/file`.
    fn short_name(&self, c: &Change) -> Vec<u8> {
        let (old, new) = (c.old_path(), &c.path[..]);
        if c.from.is_none() {
            return self.path(new);
        }
        let (old_quoted, new_quoted) = (self.path(old), self.path(new));
        if old_quoted != old || new_quoted != new {
            return [&old_quoted[..], b" => ", &new_quoted].concat();
        }
        let common = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        let start = old[..common]
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(0, |at| at + 1);
        // The end begins with a slash, which may be the one the start ends in.
        let floor = start.saturating_sub(1);
        let shared = (old[floor..].iter().rev())
            .zip(new[floor..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let end = old[old.len() - shared..]
            .iter()
            .position(|&b| b == b'/')
            .map_or(0, |at| shared - at);
        if start + end == 0 {
            return [old, b" => ", new].concat();
        }
        // What is left between them; nothing, if the slash is shared.
        let middle = |path: &[u8]| {
            let to = (path.len() - end).max(start);
            path[start..to].to_vec()
        };
        [
            &old[..start],
            b"{",
            &middle(old),
            b" => ",
            &middle(new),
            b"}",
            &old[old.len() - end..],
        ]
        .concat()
    }

    /// Counts the lines each change adds and removes.
    fn stats(&self, changes: &[Change]) -> Result<Vec<FileStat>, Fail> {
        let mut out = Vec::new();
        self.load_attributes(changes.iter().flat_map(|c| [c.old_path(), &c.path]))?;
        for c in changes {
            let counts = if c.unmerged {
                Counts::Unmerged
            } else {
                let same = c.old.map(|s| s.1) == c.new.map(|s| s.1);
                let (old, new) = self.contents(c)?;
                if self.is_binary(c.old_path(), &old) || self.is_binary(&c.path, &new) {
                    let changed = if same { (0, 0) } else { (old.len(), new.len()) };
                    Counts::Binary(changed.0, changed.1)
                } else {
                    let (ins, del) =
                        puregit::diff::count_changes_with(&old, &new, &self.opts.hunks);
                    Counts::Lines(ins, del)
                }
            };
            out.push(FileStat {
                name: self.short_name(c),
                counts,
            });
        }
        Ok(out)
    }

    /// The `--stat` lines: ` name | 5 +++--`.
    ///
    /// A line is at most as wide as the terminal (`COLUMNS`; 80 if unknown).
    /// If names and bars do not both fit, the bars get three eighths, or what
    /// the names leave over, and names are cut at the front.
    fn stat_graph(&self, stats: &[FileStat], out: &mut Vec<u8>) {
        let [width, name_limit, count] = self.opts.stat.map(|v| v.filter(|&v| v > 0));
        let width = width.unwrap_or_else(|| {
            let columns = std::env::var("COLUMNS").ok();
            (columns.and_then(|v| v.parse().ok()))
                .filter(|&v| v > 0)
                .unwrap_or(80)
        });
        // Names are as wide as they look; bytes that are no text count one.
        let columns = |name: &[u8]| String::from_utf8_lossy(name).chars().count();
        let shown = &stats[..stats.len().min(count.unwrap_or(usize::MAX))];
        let mut longest = shown.iter().map(|s| columns(&s.name)).max().unwrap_or(0);
        let mut most = 0;
        // A binary file has `Bin 1 -> 2 bytes` in place of number and bar.
        let mut binary = 0;
        for s in shown {
            match s.counts {
                Counts::Lines(ins, del) => most = most.max(ins + del),
                Counts::Binary(old, new) => {
                    binary = binary.max(format!("{old} -> {new} bytes").len());
                }
                Counts::Unmerged => binary = binary.max("Unmerged".len() - 4),
            }
        }
        let mut digits = most.to_string().len();
        if shown.iter().any(|s| matches!(s.counts, Counts::Binary(..))) {
            digits = digits.max(3);
        }
        let width = width.max(16 + 6 + digits);
        let mut bar = most.max(binary);
        if let Some(limit) = name_limit {
            longest = longest.min(limit);
        }
        if longest + digits + 6 + bar > width {
            let share = (width * 3 / 8).saturating_sub(digits + 6);
            if bar > share {
                bar = share.max(6);
            }
            if longest > width - digits - 6 - bar {
                longest = width - digits - 6 - bar;
            } else {
                bar = width - digits - 6 - longest;
            }
        }

        for s in shown {
            let mut name = &s.name[..];
            let mut cut = false;
            if columns(name) > longest {
                cut = true;
                let room = longest.saturating_sub(3);
                while columns(name) > room {
                    let step = String::from_utf8_lossy(name);
                    let first = step.chars().next().map_or(1, char::len_utf8);
                    name = &name[first.min(name.len())..];
                }
                if let Some(at) = name.iter().position(|&b| b == b'/') {
                    name = &name[at..];
                }
            }
            out.push(b' ');
            if cut {
                out.extend(b"...");
            }
            out.extend(name);
            let padding = longest.saturating_sub(columns(name) + if cut { 3 } else { 0 });
            out.extend(std::iter::repeat_n(b' ', padding));
            out.extend(b" | ");
            match s.counts {
                Counts::Unmerged => out.extend(b"Unmerged"),
                Counts::Binary(old, new) => {
                    out.extend(format!("{:>digits$}", "Bin").bytes());
                    if (old, new) != (0, 0) {
                        out.extend(format!(" {old} -> {new} bytes").bytes());
                    }
                }
                Counts::Lines(ins, del) => {
                    let total = ins + del;
                    out.extend(format!("{total:>digits$}").bytes());
                    let (mut plus, mut minus) = (ins, del);
                    if bar <= most && most > 0 {
                        // At least one sign for anything, and the larger part
                        // gets what the smaller leaves.
                        let scale = |n: usize| if n == 0 { 0 } else { 1 + n * (bar - 1) / most };
                        let mut signs = scale(total);
                        if signs < 2 && ins > 0 && del > 0 {
                            signs = 2;
                        }
                        if ins < del {
                            plus = scale(ins);
                            minus = signs - plus;
                        } else {
                            minus = scale(del);
                            plus = signs - minus;
                        }
                    }
                    if total > 0 {
                        out.push(b' ');
                    }
                    out.extend(std::iter::repeat_n(b'+', plus));
                    out.extend(std::iter::repeat_n(b'-', minus));
                }
            }
            out.push(b'\n');
        }
        if shown.len() < stats.len() {
            out.extend(b" ...\n");
        }
    }

    /// The `--summary` line of a change, if it has one.
    fn summary(&self, c: &Change, out: &mut Vec<u8>) {
        if c.unmerged {
            return;
        }
        let mode_change = match c.modes() {
            (Some(old), Some(new)) if old != new => {
                Some(format!(" mode change {old:06o} => {new:06o}"))
            }
            _ => None,
        };
        if let Some(from) = &c.from {
            out.extend(if from.copy { " copy " } else { " rename " }.bytes());
            out.extend(self.short_name(c));
            out.extend(format!(" ({}%)\n", from.similarity.percent()).bytes());
            if let Some(line) = mode_change {
                out.extend(line.bytes());
                out.push(b'\n');
            }
            return;
        }
        let line = match c.modes() {
            (None, Some(mode)) => format!(" create mode {mode:06o}"),
            (Some(mode), None) => format!(" delete mode {mode:06o}"),
            _ => match mode_change {
                Some(line) => line,
                None => return,
            },
        };
        out.extend(line.bytes());
        out.push(b' ');
        out.extend(self.path(&c.path));
        out.push(b'\n');
    }

    /// Prints ordinary changes.
    fn print(&self, changes: &[Change], formats: Formats, out: &mut Vec<u8>) -> CmdResult {
        let start = out.len();
        self.lists(changes, formats, out)?;
        if formats.patch {
            if out.len() > start {
                out.push(b'\n');
            }
            self.load_attributes(changes.iter().flat_map(|c| [c.old_path(), &c.path]))?;
            for c in changes {
                out.extend(self.patch(c)?);
            }
        }
        Ok(())
    }

    /// Prints the changes of a merge result against each of its parents at
    /// once; `dense` as in [`Differ::combined_patch`]. What there is no combined
    /// form of is printed for `first`, the changes against the first parent.
    fn print_combined(
        &self,
        changes: &[CombinedChange],
        first: &[Change],
        formats: Formats,
        dense: bool,
        out: &mut Vec<u8>,
    ) -> CmdResult {
        // Unlike elsewhere, these come before the raw format.
        let rest = Formats {
            raw: false,
            names: false,
            name_status: false,
            ..formats
        };
        self.lists(first, rest, out)?;
        for c in changes {
            let Some(one) = c.first() else { continue };
            if formats.raw {
                let id = |side: Option<Side>| match (self.opts.full_ids, side) {
                    (true, Some((_, id))) => id.to_hex(),
                    (true, None) => ObjectId::zero(self.repo.algo()).to_hex(),
                    (false, _) => self.short_id(side.map(|s| s.1)),
                };
                out.extend(std::iter::repeat_n(b':', c.len()));
                for old in c {
                    out.extend(format!("{:06o} ", old.modes().0.unwrap_or(0)).bytes());
                }
                out.extend(format!("{:06o} ", one.modes().1.unwrap_or(0)).bytes());
                for old in c {
                    out.extend(format!("{} ", id(old.old)).bytes());
                }
                out.extend(format!("{} ", id(one.new)).bytes());
            }
            if formats.raw || formats.name_status {
                out.extend(c.iter().map(|c| c.letter() as u8));
                out.push(b'\t');
            }
            if formats.raw || formats.name_status || formats.names {
                out.extend(self.path(&one.path));
                out.push(b'\n');
            }
        }
        if formats.patch {
            if formats != Formats::PATCH && !changes.is_empty() {
                out.push(b'\n');
            }
            for c in changes {
                let Some(one) = c.first() else { continue };
                let olds: Vec<Option<Side>> = c.iter().map(|c| c.old).collect();
                out.extend(self.combined_patch(&one.path, &olds, &Merged::Tree(one.new), dense)?);
            }
        }
        Ok(())
    }

    /// An object id as patches show it; zeros for an absent side.
    fn short_id(&self, id: Option<ObjectId>) -> String {
        id.map_or_else(|| "0".repeat(7), |id| abbrev(self.repo, &id))
    }

    /// The combined diff of one path against several older sides, as git prints
    /// it for a merge. `dense` selects `--cc` over `-c` (see
    /// [`puregit::diff::combined`]). Empty when a dense diff has nothing to
    /// show.
    fn combined_patch(
        &self,
        path: &[u8],
        olds: &[Option<Side>],
        merged: &Merged,
        dense: bool,
    ) -> Result<Vec<u8>, Fail> {
        let (new_mode, new_id, new_bytes, in_work) = match merged {
            Merged::Tree(side) => (
                side.map(|s| s.0),
                side.map(|s| s.1),
                side_content(self.repo, *side)?,
                false,
            ),
            Merged::Work(Some((mode, content))) => (Some(*mode), None, content.clone(), true),
            Merged::Work(None) => (None, None, Vec::new(), true),
        };
        let old_bytes = olds
            .iter()
            .map(|o| side_content(self.repo, *o))
            .collect::<Result<Vec<_>, Fail>>()?;
        self.load_attributes(std::iter::once(path))?;
        let mut contents = old_bytes.iter().chain([&new_bytes]);
        let binary = contents.any(|b| self.is_binary(path, b));
        let hunks = if binary || (in_work && new_mode.is_none()) {
            Vec::new()
        } else {
            let olds: Vec<&[u8]> = old_bytes.iter().map(|b| &b[..]).collect();
            puregit::diff::combined(&olds, &new_bytes, self.opts.hunks.context, dense)
        };
        let mode_differs = olds.iter().any(|o| o.map(|o| o.0) != new_mode);
        if !in_work && !binary && !mode_differs && hunks.is_empty() {
            return Ok(Vec::new());
        }

        let list = |f: &dyn Fn(&Option<Side>) -> String| -> String {
            olds.iter().map(f).collect::<Vec<_>>().join(",")
        };
        let mut s: Vec<u8> = if dense {
            b"diff --cc ".to_vec()
        } else {
            b"diff --combined ".to_vec()
        };
        s.extend(self.path(path));
        s.extend(
            format!(
                "\nindex {}..{}\n",
                list(&|o| self.short_id(o.map(|o| o.1))),
                self.short_id(new_id)
            )
            .bytes(),
        );
        let added = olds.iter().all(Option::is_none);
        let modes = list(&|o| format!("{:06o}", o.map_or(0, |o| o.0)));
        match new_mode {
            Some(m) if added => s.extend(format!("new file mode {m:06o}\n").bytes()),
            Some(m) if mode_differs => s.extend(format!("mode {modes}..{m:06o}\n").bytes()),
            Some(_) => {}
            None => s.extend(format!("deleted file mode {modes}\n").bytes()),
        }
        if binary {
            s.extend(b"Binary files differ\n");
            return Ok(s);
        }
        let label = |present: bool, side: usize| {
            if present {
                self.label(side, path)
            } else {
                b"/dev/null".to_vec()
            }
        };
        s.extend(b"--- ");
        s.extend(label(!added, 0));
        s.extend(b"\n+++ ");
        s.extend(label(new_mode.is_some(), 1));
        s.push(b'\n');
        s.extend(hunks);
        Ok(s)
    }

    /// A git-style patch for one change, byte for byte what the files hold. A
    /// path that changed type (a file became a symbolic link, ...) is shown as
    /// git does: deleted as the one, then created as the other.
    fn patch(&self, c: &Change) -> Result<Vec<u8>, Fail> {
        if c.unmerged {
            return Ok([b"* Unmerged path ", &self.path(&c.path)[..], b"\n"].concat());
        }
        let (old_mode, new_mode) = c.modes();
        if type_changed(old_mode, new_mode) {
            let created = Change {
                old: None,
                ..c.clone()
            };
            let mut s = self.patch(&Change::new(&c.path, c.old, None))?;
            s.extend(self.patch(&created)?);
            return Ok(s);
        }
        let (a, b) = (self.label(0, c.old_path()), self.label(1, &c.path));
        let mut s = [b"diff --git ", &a[..], b" ", &b, b"\n"].concat();
        let (old_id, new_id) = (c.old.map(|o| o.1), c.new.map(|n| n.1));
        match (old_mode, new_mode) {
            (None, Some(m)) => s.extend(format!("new file mode {m:o}\n").bytes()),
            (Some(m), None) => s.extend(format!("deleted file mode {m:o}\n").bytes()),
            (Some(old), Some(new)) if old != new => {
                s.extend(format!("old mode {old:o}\nnew mode {new:o}\n").bytes());
            }
            (Some(_), Some(_)) => {}
            (None, None) => return Ok(Vec::new()),
        }
        if let Some(from) = &c.from {
            let how = if from.copy { "copy" } else { "rename" };
            s.extend(format!("similarity index {}%\n", from.similarity.percent()).bytes());
            for (word, path) in [("from", &from.path), ("to", &c.path)] {
                s.extend(format!("{how} {word} ").bytes());
                s.extend(self.path(path));
                s.push(b'\n');
            }
        }
        if old_id == new_id {
            return Ok(s);
        }
        s.extend(format!("index {}..{}", self.short_id(old_id), self.short_id(new_id)).bytes());
        if let (Some(old), Some(new)) = (old_mode, new_mode)
            && old == new
        {
            s.extend(format!(" {old:o}").bytes());
        }
        s.push(b'\n');

        self.load_attributes([c.old_path(), &c.path[..]].into_iter())?;
        let (old, new) = self.contents(c)?;
        let label = |present: bool, label: &[u8]| {
            if present {
                label.to_vec()
            } else {
                b"/dev/null".to_vec()
            }
        };
        let (from, to) = (label(c.old.is_some(), &a), label(c.new.is_some(), &b));
        if self.is_binary(c.old_path(), &old) || self.is_binary(&c.path, &new) {
            s.extend([b"Binary files ", &from[..], b" and ", &to, b" differ\n"].concat());
            return Ok(s);
        }
        let hunks = puregit::diff::hunks(&old, &new, &self.opts.hunks);
        if hunks.is_empty() {
            return Ok(s);
        }
        for (mark, name) in [(b"--- ", &from), (b"+++ ", &to)] {
            s.extend(mark);
            s.extend(name);
            // git ends a name with a space in it with a TAB, so that `patch`
            // can tell where it stops.
            if name.contains(&b' ') {
                s.push(b'\t');
            }
            s.push(b'\n');
        }
        s.extend(hunks);
        Ok(s)
    }
}

/// The ` 2 files changed, 3 insertions(+), 1 deletion(-)` line.
fn change_totals(files: usize, ins: usize, del: usize) -> String {
    let s = |n: usize| if n == 1 { "" } else { "s" };
    let mut line = format!(" {files} file{} changed", s(files));
    if files > 0 && (ins > 0 || del == 0) {
        line.push_str(&format!(", {ins} insertion{}(+)", s(ins)));
    }
    if files > 0 && (del > 0 || ins == 0) {
        line.push_str(&format!(", {del} deletion{}(-)", s(del)));
    }
    line.push('\n');
    line
}

/// Whether an argument is a pathspec by its looks: it has magic or wildcards,
/// so there need not be a file of that name.
fn looks_like_pathspec(arg: &str) -> bool {
    let magic = |rest: &str| rest.starts_with(['(', '/', '!', '^']);
    arg.strip_prefix(':').is_some_and(magic) || arg.contains(['*', '?', '['])
}

/// Splits the arguments of `diff`, `log` and `show` into revisions and paths.
/// After `--` everything is a path. Without it, the leading arguments that
/// resolve are revisions, and from the first that does not on they must all be
/// existing files or patterns (git's rules and messages, so a mistyped name is
/// never quietly taken for a path).
fn split_revs_and_paths(
    repo: &Repository,
    cwd: &Cwd,
    before: &[String],
    after: Option<&[String]>,
) -> Result<(Vec<String>, Pathspec), Fail> {
    if let Some(after) = after {
        return Ok((before.to_vec(), cwd.pathspec(after)?));
    }
    let wd = repo.work_tree().map(open_work_dir).transpose()?;
    let exists = |arg: &str| match (&wd, cwd.locate(arg)) {
        _ if looks_like_pathspec(arg) => true,
        (Some(wd), Some(spec)) => spec_kind(wd, &spec).is_some(),
        (None, Some(_)) => false,
        // Outside the work tree; only the choice of message depends on it.
        (_, None) => Path::new(arg).symlink_metadata().is_ok(),
    };
    let mut revs = Vec::new();
    let mut paths: Vec<&String> = Vec::new();
    for arg in before {
        if arg.is_empty() {
            cwd.spec(arg)?;
        }
        if paths.is_empty() {
            match resolve(repo, arg) {
                Ok(_) if !looks_like_pathspec(arg) && exists(arg) => {
                    return Err(format!(
                        "ambiguous argument '{arg}': both revision and filename\n\
                         Use '--' to separate paths from revisions, like this:\n\
                         'git <command> [<revision>...] -- [<file>...]'"
                    )
                    .into());
                }
                Ok(_) => {
                    revs.push(arg.clone());
                    continue;
                }
                Err(e @ RevErr::BadRelativePath(_)) => return Err(e.rev_message(arg).into()),
                Err(e) if !exists(arg) => return Err(e.rev_message(arg).into()),
                Err(_) => {}
            }
        } else if !exists(arg) {
            return Err(format!(
                "{arg}: no such path in the working tree.\n\
                 Use 'git <command> -- <path>...' to specify paths that do not exist locally."
            )
            .into());
        }
        paths.push(arg);
    }
    Ok((revs, cwd.pathspec(&paths)?))
}

/// `diff [<options>] [<commit>...] [--] [<path>...]`:
///
/// - no commit: the work tree against the index (conflicted paths as a
///   combined diff against both sides);
/// - one commit: the work tree against it, whether or not changes are staged;
/// - `--cached [<commit>]`: the index against it (default `HEAD`);
/// - two commits: the second against the first;
/// - more: the first as a merge of the others (a combined diff).
///
/// Paths are relative to the current directory and limit the output, which
/// always covers the whole tree otherwise and names files from its root.
fn cmd_diff(args: &[String]) -> CmdResult {
    let mut quiet = false;
    let mut exit_code = false;
    let mut cached = false;
    let mut before = Vec::new();
    let repo = open_here()?;
    let mut opts = DiffOpts::porcelain(&repo)?;
    let mut merges = MergeDiff::Dense;
    let dashes = args.iter().position(|a| a == "--");
    for a in &args[..dashes.unwrap_or(args.len())] {
        match a.as_str() {
            "--quiet" => quiet = true,
            "--exit-code" => exit_code = true,
            "--cached" | "--staged" => cached = true,
            "--cc" => merges = MergeDiff::Dense,
            "-c" => merges = MergeDiff::Full,
            s if !s.starts_with('-') => before.push(s.to_string()),
            s => {
                if !opts.take(s)? {
                    return Err(Fail::Usage(format!("error: invalid option: {s}")));
                }
            }
        }
    }
    let formats = opts.formats(Formats::PATCH)?;
    let exit_code = exit_code || quiet;
    if quiet {
        // Nobody will see what is renamed.
        opts.renames = false;
    }
    let cwd = Cwd::of(&repo)?;
    let (revs, spec) =
        split_revs_and_paths(&repo, &cwd, &before, dashes.map(|at| &args[at + 1..]))?;
    if opts.mnemonic {
        let (old, new) = match (revs.len(), cached) {
            (0, false) => ("i/", "w/"),
            (_, true) => ("c/", "i/"),
            (1, false) => ("c/", "w/"),
            _ => ("a/", "b/"),
        };
        opts.prefixes = [old.into(), new.into()];
    }
    let differ = Differ::new(&repo, opts);

    let mut changes: Vec<Change> = Vec::new();
    // Combined diffs, which git prints ahead of the ordinary ones, by path.
    let mut combined: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    // The whole old side, for `--find-copies-harder`.
    let mut old_side: Vec<(Vec<u8>, Side)> = Vec::new();
    let tree_map = |id: &ObjectId| -> Result<BTreeMap<Vec<u8>, Entry>, Fail> {
        let mut map = puregit::walk::flatten_tree(repo.history(), id)?;
        map.retain(|p, _| spec.matches(p));
        Ok(map)
    };
    if revs.len() > 2 {
        let new = resolve_tree(&repo, &revs[0])?;
        let mut lists = Vec::new();
        for r in &revs[1..] {
            let old = resolve_tree(&repo, r)?;
            lists.push(differ.trees(Some(old), Some(new), &spec)?);
        }
        let first = lists[0].clone();
        let found = combined_changes(lists);
        if !quiet {
            let mut out = Vec::new();
            let dense = merges == MergeDiff::Dense;
            differ.print_combined(&found, &first, formats, dense, &mut out)?;
            emit(&out);
        }
        if exit_code && !found.is_empty() {
            return Err(Fail::Code(1, String::new()));
        }
        return Ok(());
    } else if revs.len() == 2 {
        let [old, new] = [&revs[0], &revs[1]].map(|r| resolve_tree(&repo, r));
        changes = differ.trees(Some(old?), Some(new?), &spec)?;
    } else {
        // Against the index or the work tree. `base` is the tree to compare
        // with, or `None` to compare the work tree with the index itself.
        let base = match (revs.first(), cached) {
            (Some(r), _) => Some(tree_map(&resolve_tree(&repo, r)?)?),
            (None, true) => Some(match repo.head_id() {
                Ok(h) => tree_map(&read_commit(&repo, &h)?.tree)?,
                Err(_) => BTreeMap::new(),
            }),
            (None, false) => None,
        };
        if !cached {
            Cwd::in_work_tree(&repo)?;
        }
        let index = repo.index()?;
        let mut entries: BTreeMap<&[u8], Vec<&puregit::index::IndexEntry>> = BTreeMap::new();
        for e in index.entries.iter().filter(|e| spec.matches(&e.path)) {
            entries.entry(&e.path).or_default().push(e);
        }
        // What the work tree has in place of the index entries; only files that
        // differ from their entry are in here, as staging them would record
        // them (so an LFS file is compared, and shown, as its pointer).
        let mut edited = if cached {
            BTreeMap::new()
        } else {
            repo.work_tree_changes(|path| spec.matches(path))?
        };
        let in_base = base.iter().flat_map(|b| b.keys().map(|p| &p[..]));
        let paths: BTreeSet<&[u8]> = entries.keys().copied().chain(in_base).collect();
        for path in paths {
            let staged = entries.get(path).map_or(&[][..], |v| &v[..]);
            let stage = |n: u8| staged.iter().copied().find(|e| e.stage == n);
            let conflicted = staged.iter().any(|e| e.stage != 0);
            // An intent-to-add entry is a placeholder for a file that is only
            // in the work tree: the index has no content for it.
            let in_index = |e: &puregit::index::IndexEntry| -> Option<Side> {
                let placeholder = e.extended_flags & puregit::index::EXT_INTENT_TO_ADD != 0;
                (!placeholder).then_some((e.mode, e.id))
            };
            if conflicted && cached {
                let old = base.as_ref().and_then(|b| b.get(path));
                changes.push(Change::unmerged(path, old.copied().map(side_of), None));
                continue;
            }
            // The entry whose work-tree file is compared; of a conflicted
            // path's, preferably our side.
            let entry = stage(0).or(stage(2));
            let (new, content) = match edited.remove(path) {
                Some(None) => (None, None),
                Some(Some(f)) => (Some((mode_num(f.mode), f.id)), Some(f.content)),
                None => (entry.or(staged.first().copied()).and_then(in_index), None),
            };
            if conflicted && base.is_none() {
                let mode = new.map(|(mode, _)| (mode, ObjectId::zero(repo.algo())));
                changes.push(Change::unmerged(path, None, mode));
            }
            if base.is_none()
                && let (Some(ours), Some(theirs)) = (stage(2), stage(3))
            {
                let bytes = match &content {
                    Some(c) => c.clone(),
                    None => side_content(&repo, new)?,
                };
                let work = Merged::Work(new.map(|n| (n.0, bytes)));
                let sides = [ours, theirs].map(|e| Some((e.mode, e.id)));
                let dense = merges == MergeDiff::Dense;
                let text = differ.combined_patch(path, &sides, &work, dense)?;
                combined.insert(path.to_vec(), text);
            }
            let old = match (&base, entry) {
                (Some(b), _) => b.get(path).copied().map(side_of),
                (None, Some(e)) => in_index(e),
                // Our side deleted it: there is nothing to compare with.
                (None, None) => continue,
            };
            if let Some(old) = old {
                old_side.push((path.to_vec(), old));
            }
            if old != new {
                changes.push(Change {
                    content,
                    ..Change::new(path, old, new)
                });
            }
        }
    }

    let differs = !changes.is_empty();
    if !quiet {
        if exit_code {
            // git then compares the files themselves, and has their ids.
            changes.iter_mut().for_each(|c| c.hashed = true);
        }
        if revs.len() < 2 {
            changes = differ.find_renames(changes, || Ok(old_side))?;
        }
        let mut out = Vec::new();
        if formats.patch {
            // Paths with a combined diff are not in the rest at all.
            out.extend(combined.values().flatten());
            changes.retain(|c| !combined.contains_key(&c.path));
        }
        differ.print(&changes, formats, &mut out)?;
        emit(&out);
    }
    if exit_code && differs {
        return Err(Fail::Code(1, String::new()));
    }
    Ok(())
}

/// `diff-tree [-r] [<options>] <tree-ish> <tree-ish> [--] [<path>...]` — the
/// changes between two trees, in the raw format unless another is asked for.
///
/// This is plumbing: of the configuration only the basic settings count, and
/// renames are detected only on request. Without `-r` a changed directory is
/// one entry, but the formats that look into files imply it.
fn cmd_diff_tree(args: &[String]) -> CmdResult {
    const SYN: &str = "diff-tree [-r] [<diff-options>] <tree-ish> <tree-ish> [<path>...]";
    let mut recursive = false;
    let mut before = Vec::new();
    let repo = open_here()?;
    let mut opts = DiffOpts::plumbing(&repo)?;
    let dashes = args.iter().position(|a| a == "--");
    for a in &args[..dashes.unwrap_or(args.len())] {
        match a.as_str() {
            "-r" => recursive = true,
            s if !s.starts_with('-') => before.push(s.to_string()),
            s => {
                if !opts.take(s)? {
                    return Err(unknown_option("diff-tree", s, SYN));
                }
            }
        }
    }
    let cwd = Cwd::of(&repo)?;
    let (revs, spec) =
        split_revs_and_paths(&repo, &cwd, &before, dashes.map(|at| &args[at + 1..]))?;
    if revs.len() != 2 {
        return Err(usage("diff-tree", SYN));
    }
    let formats = opts.formats(Formats::RAW)?;
    let lists = Formats {
        raw: formats.raw,
        names: formats.names,
        name_status: formats.name_status,
        ..Formats::NONE
    };
    let old = Some(resolve_tree(&repo, &revs[0])?);
    let new = Some(resolve_tree(&repo, &revs[1])?);
    let differ = Differ::new(&repo, opts);
    let changes = if recursive || formats != lists {
        differ.trees(old, new, &spec)?
    } else {
        let changes = tree_changes(&repo, old, new, &spec, Depth::Entries)?;
        differ.find_renames(changes, || {
            let Some(Object::Tree(t)) = old.map(|id| repo.read_object(&id)).transpose()? else {
                return Ok(Vec::new());
            };
            Ok(t.entries
                .into_iter()
                .map(|e| (e.name, (mode_num(e.mode), e.id)))
                .collect())
        })?
    };
    let mut out = Vec::new();
    differ.print(&changes, formats, &mut out)?;
    emit(&out);
    Ok(())
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

/// How `status` prints a report: what is not part of the comparison itself.
struct StatusView {
    /// The current directory within the work tree (`""` or `a/b/`), which
    /// paths are shown relative to; empty when they are not to be.
    prefix: Vec<u8>,
    /// `core.quotePath`: whether non-ASCII bytes are escaped.
    quote_high: bool,
    /// Whether to print the `(use "git ..." to ...)` lines.
    hints: bool,
    /// `status.aheadBehind`: whether to count the commits the branch and its
    /// upstream differ by.
    ahead_behind: bool,
    /// Whether this is what `commit` prints when there is nothing to commit,
    /// which words the unborn-branch line differently.
    commit: bool,
    /// Whether this is for scripts, for which nothing new was added to the
    /// format: whatever changed about a submodule is an `M`.
    porcelain: bool,
}

/// The configuration `status` reads: the system's, the user's and the
/// repository's, which wins.
struct StatusConfig(puregit::config::Config);

impl StatusConfig {
    fn load(repo: &Repository) -> StatusConfig {
        // What makes this fail makes the comparison itself fail, with a
        // message: there is no need to report it here.
        StatusConfig(repo.effective_config().unwrap_or_default())
    }

    fn get(&self, section: &str, sub: Option<&str>, name: &str) -> Option<&str> {
        self.0.get(section, sub, name)
    }

    /// A boolean setting; like git, a value that is not one is an error.
    fn bool(&self, section: &str, name: &str) -> Result<Option<bool>, Fail> {
        let Some(v) = self.get(section, None, name) else {
            return Ok(None);
        };
        match status_bool(v) {
            Some(b) => Ok(Some(b)),
            None => Err(Fail::Fatal(format!(
                "bad boolean config value '{v}' for '{section}.{}'",
                name.to_ascii_lowercase()
            ))),
        }
    }

    /// The comparison settings from the configuration.
    fn options(&self) -> Result<puregit::status::StatusOptions, Fail> {
        // `status.*` wins over `diff.*`, for either setting.
        let mut renames = true;
        for section in ["status", "diff"] {
            match self.get(section, None, "renames") {
                None => continue,
                // Copies are not detected; the renames among them are.
                Some("copies" | "copy") => {}
                Some(_) => renames = self.bool(section, "renames")? != Some(false),
            }
            break;
        }
        let mut detect = puregit::rename::RenameOptions::new();
        let limit = self
            .get("status", None, "renameLimit")
            .or_else(|| self.get("diff", None, "renameLimit"));
        // Zero and negative values lift the limit.
        if let Some(limit) = limit.and_then(|v| v.trim().parse::<i64>().ok()) {
            detect.limit = usize::try_from(limit).unwrap_or(0);
        }
        let mut options =
            puregit::status::StatusOptions::new().with_renames(renames.then_some(detect));
        if let Some(mode) = self.get("status", None, "showUntrackedFiles") {
            options.untracked = untracked_mode(mode)?;
        }
        if let Some(what) = self.get("diff", None, "ignoreSubmodules") {
            options.submodule_default = ignored_in_submodules(what)?;
        }
        Ok(options)
    }

    /// The presentation settings, for a command run in the current directory.
    fn view(&self, repo: &Repository) -> Result<StatusView, Fail> {
        // `GIT_ADVICE=0` turns every hint off.
        let advice = std::env::var("GIT_ADVICE")
            .ok()
            .and_then(|v| status_bool(&v));
        Ok(StatusView {
            prefix: if self.bool("status", "relativePaths")? == Some(false) {
                Vec::new()
            } else {
                Cwd::of(repo)?.prefix
            },
            quote_high: self.bool("core", "quotePath")? != Some(false),
            hints: advice != Some(false) && self.bool("advice", "statusHints")? != Some(false),
            ahead_behind: self.bool("status", "aheadBehind")? != Some(false),
            commit: false,
            porcelain: false,
        })
    }
}

/// git's reading of a boolean, `None` if `v` is not one.
fn status_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" | "" => Some(false),
        n => n.parse::<i64>().ok().map(|n| n != 0),
    }
}

/// The value of `--untracked-files=` or `status.showUntrackedFiles`.
fn untracked_mode(v: &str) -> Result<puregit::status::UntrackedFiles, Fail> {
    use puregit::status::UntrackedFiles;
    match v {
        "all" => Ok(UntrackedFiles::All),
        "normal" => Ok(UntrackedFiles::Normal),
        "no" => Ok(UntrackedFiles::No),
        v => match status_bool(v) {
            Some(true) => Ok(UntrackedFiles::Normal),
            Some(false) => Ok(UntrackedFiles::No),
            None => Err(format!("Invalid untracked files mode '{v}'").into()),
        },
    }
}

/// The value of `--ignore-submodules=` or `diff.ignoreSubmodules`.
fn ignored_in_submodules(v: &str) -> Result<IgnoreSubmodules, Fail> {
    IgnoreSubmodules::from_name(v)
        .ok_or_else(|| format!("bad --ignore-submodules argument: {v}").into())
}

/// Reads the number of `-M<n>` the way git does: `<n>%` is a percentage, a
/// number with a decimal point is taken as it is (`-M0.5`, `-M1.0`), and bare
/// digits are what follows the decimal point (`-M5` and `-M50` are both 50%).
/// Nothing usable, or zero, means the default.
fn rename_threshold(v: &str) -> Option<puregit::rename::Similarity> {
    use puregit::rename::Similarity;
    let (number, percent) = match v.strip_suffix('%') {
        Some(n) => (n, true),
        None => (v, false),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if !(whole.bytes().chain(fraction.bytes())).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits: String = format!("{whole}{fraction}").chars().take(15).collect();
    let whole_digits = if percent || number.contains('.') {
        whole.len()
    } else {
        0
    };
    let mut scale = 10u64.pow(digits.len().saturating_sub(whole_digits) as u32);
    if percent {
        scale *= 100;
    }
    let value = digits.parse::<u64>().ok()?;
    Some(Similarity::from_ratio(value, scale)).filter(|s| *s > Similarity::MIN)
}

impl StatusView {
    /// `path` relative to the current directory, quoted for the long format.
    fn path(&self, path: &[u8]) -> Vec<u8> {
        let path = Cwd::relative_to(path, &self.prefix);
        quote_path_bytes(&path, self.quote_high)
    }

    /// [`path`](Self::path) for the short format, which also quotes a path
    /// with a space in it.
    fn short_path(&self, path: &[u8]) -> Vec<u8> {
        let mut out = self.path(path);
        if out.contains(&b' ') && !out.starts_with(b"\"") {
            out.insert(0, b'"');
            out.push(b'"');
        }
        out
    }

    /// The short format: one `XY <path>` line per changed path (`X` for the
    /// index, `Y` for the work tree), then `?? <path>` for the untracked ones.
    /// A rename reads `R  <old> -> <new>`. For people, a submodule at the
    /// recorded commit is an `m` if its content is modified, and a `?` if it
    /// just has untracked files.
    fn short(&self, report: &puregit::status::StatusReport) -> Vec<u8> {
        use puregit::status::{ChangeKind, FileChange, UnmergedKind};
        let code = |kind: ChangeKind| match kind {
            ChangeKind::Added => b'A',
            ChangeKind::Deleted => b'D',
            ChangeKind::TypeChanged => b'T',
            ChangeKind::Renamed => b'R',
            _ => b'M',
        };
        #[derive(Default)]
        struct Row<'a> {
            index: Option<&'a FileChange>,
            work: Option<&'a FileChange>,
            unmerged: Option<UnmergedKind>,
        }
        let mut rows: BTreeMap<&[u8], Row<'_>> = BTreeMap::new();
        for change in &report.staged {
            rows.entry(&change.path).or_default().index = Some(change);
        }
        for change in &report.unstaged {
            rows.entry(&change.path).or_default().work = Some(change);
        }
        for u in &report.unmerged {
            rows.entry(&u.path).or_default().unmerged = Some(u.kind);
        }

        let mut out = Vec::new();
        for (path, row) in rows {
            let xy = match row.unmerged {
                Some(UnmergedKind::BothDeleted) => *b"DD",
                Some(UnmergedKind::AddedByUs) => *b"AU",
                Some(UnmergedKind::DeletedByThem) => *b"UD",
                Some(UnmergedKind::AddedByThem) => *b"UA",
                Some(UnmergedKind::DeletedByUs) => *b"DU",
                Some(UnmergedKind::BothAdded) => *b"AA",
                Some(UnmergedKind::BothModified) => *b"UU",
                None => [row.index, row.work].map(|c| match c {
                    None => b' ',
                    Some(c) => match c.submodule {
                        Some(sub) if !self.porcelain && !sub.new_commits => {
                            if sub.modified_content { b'm' } else { b'?' }
                        }
                        _ => code(c.kind),
                    },
                }),
            };
            out.extend_from_slice(&xy);
            out.push(b' ');
            let old = |c: Option<&'_ FileChange>| c.and_then(|c| c.old_path.clone());
            if let Some(old) = old(row.index).or_else(|| old(row.work)) {
                out.extend_from_slice(&self.short_path(&old));
                out.extend_from_slice(b" -> ");
            }
            out.extend_from_slice(&self.short_path(path));
            out.push(b'\n');
        }
        for path in &report.untracked {
            out.extend_from_slice(b"?? ");
            out.extend_from_slice(&self.short_path(path));
            out.push(b'\n');
        }
        out
    }

    /// The long format, which is also what `commit` prints when there is
    /// nothing to commit. `untracked` is the mode `report` was made with.
    fn long(
        &self,
        repo: &Repository,
        report: &puregit::status::StatusReport,
        untracked: puregit::status::UntrackedFiles,
    ) -> Result<Vec<u8>, Fail> {
        use puregit::status::{ChangeKind, FileChange, UnmergedKind, UntrackedFiles};
        let mut out: Vec<u8> = Vec::new();
        let head = repo.head_id().ok();

        // Where HEAD is.
        let mut say = |line: &str| {
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
        };
        match (head_branch(repo), &head) {
            (Some(branch), _) => {
                let name = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
                say(&format!("On branch {name}"));
            }
            (None, Some(id)) => {
                let label = detached_label(repo, id);
                say(label.as_deref().unwrap_or("Not currently on any branch."));
            }
            (None, None) => say("Not currently on any branch."),
        }
        for line in self.tracking(repo, head)? {
            say(&line);
        }
        for line in self.in_progress(repo, !report.unmerged.is_empty()) {
            say(&line);
        }
        if head.is_none() {
            say(if self.commit {
                "\nInitial commit\n"
            } else {
                "\nNo commits yet\n"
            });
        }

        // The sections. Each is a title, hints, tab-indented entries and an
        // empty line.
        let section = |out: &mut Vec<u8>, title: &str, hints: &[&str], entries: Vec<Vec<u8>>| {
            if entries.is_empty() {
                return;
            }
            out.extend_from_slice(format!("{title}:\n").as_bytes());
            for hint in hints.iter().filter(|_| self.hints) {
                out.extend_from_slice(format!("  ({hint})\n").as_bytes());
            }
            for entry in entries {
                out.push(b'\t');
                out.extend_from_slice(&entry);
                out.push(b'\n');
            }
            out.push(b'\n');
        };
        let changed = |changes: &[FileChange]| -> Vec<Vec<u8>> {
            changes
                .iter()
                .map(|c| {
                    let label = match c.kind {
                        ChangeKind::Added => "new file:   ",
                        ChangeKind::Deleted => "deleted:    ",
                        ChangeKind::TypeChanged => "typechange: ",
                        ChangeKind::Renamed => "renamed:    ",
                        _ => "modified:   ",
                    };
                    let mut entry = label.as_bytes().to_vec();
                    if let Some(old) = &c.old_path {
                        entry.extend_from_slice(&self.path(old));
                        entry.extend_from_slice(b" -> ");
                    }
                    entry.extend_from_slice(&self.path(&c.path));
                    if let Some(sub) = &c.submodule {
                        let what: Vec<&str> = [
                            (sub.new_commits, "new commits"),
                            (sub.modified_content, "modified content"),
                            (sub.untracked_content, "untracked content"),
                        ]
                        .into_iter()
                        .filter_map(|(is, what)| is.then_some(what))
                        .collect();
                        entry.extend_from_slice(format!(" ({})", what.join(", ")).as_bytes());
                    }
                    entry
                })
                .collect()
        };

        // While merging or cherry-picking git does not say how to unstage.
        let has = |name: &str| repo.git_dir().join(name).exists();
        let rebasing = has("rebase-merge") || has("rebase-apply");
        let merging = has("MERGE_HEAD") || (has("CHERRY_PICK_HEAD") && !rebasing);
        let unstage: &[&str] = match (merging, &head) {
            (true, _) => &[],
            (false, Some(_)) => &[r#"use "git restore --staged <file>..." to unstage"#],
            (false, None) => &[r#"use "git rm --cached <file>..." to unstage"#],
        };
        section(
            &mut out,
            "Changes to be committed",
            unstage,
            changed(&report.staged),
        );

        let mut hints = unstage.to_vec();
        let deleted = report.unmerged.iter().filter(|u| {
            matches!(
                u.kind,
                UnmergedKind::BothDeleted | UnmergedKind::DeletedByUs | UnmergedKind::DeletedByThem
            )
        });
        let only_both_deleted = report
            .unmerged
            .iter()
            .all(|u| u.kind == UnmergedKind::BothDeleted);
        hints.push(if deleted.count() == 0 {
            r#"use "git add <file>..." to mark resolution"#
        } else if only_both_deleted {
            r#"use "git rm <file>..." to mark resolution"#
        } else {
            r#"use "git add/rm <file>..." as appropriate to mark resolution"#
        });
        let unmerged = report.unmerged.iter().map(|u| {
            let label = match u.kind {
                UnmergedKind::BothDeleted => "both deleted:    ",
                UnmergedKind::AddedByUs => "added by us:     ",
                UnmergedKind::DeletedByThem => "deleted by them: ",
                UnmergedKind::AddedByThem => "added by them:   ",
                UnmergedKind::DeletedByUs => "deleted by us:   ",
                UnmergedKind::BothAdded => "both added:      ",
                UnmergedKind::BothModified => "both modified:   ",
            };
            [label.as_bytes(), &self.path(&u.path)].concat()
        });
        section(&mut out, "Unmerged paths", &hints, unmerged.collect());

        let update = if report
            .unstaged
            .iter()
            .any(|c| c.kind == ChangeKind::Deleted)
        {
            r#"use "git add/rm <file>..." to update what will be committed"#
        } else {
            r#"use "git add <file>..." to update what will be committed"#
        };
        let mut hints = vec![
            update,
            r#"use "git restore <file>..." to discard changes in working directory"#,
        ];
        let dirty = |s: puregit::status::SubmoduleChange| s.modified_content || s.untracked_content;
        if (report.unstaged.iter()).any(|c| c.submodule.is_some_and(dirty)) {
            hints.push("commit or discard the untracked or modified content in submodules");
        }
        section(
            &mut out,
            "Changes not staged for commit",
            &hints,
            changed(&report.unstaged),
        );
        section(
            &mut out,
            "Untracked files",
            &[r#"use "git add <file>..." to include in what will be committed"#],
            report.untracked.iter().map(|p| self.path(p)).collect(),
        );

        // The summary: why there is nothing to commit, if so.
        let hint = |text: &str, hint: &str| {
            if self.hints {
                format!("{text} ({hint})\n")
            } else {
                format!("{text}\n")
            }
        };
        // A resolved merge can be committed even if it changes nothing.
        let committable =
            !report.staged.is_empty() || (has("MERGE_HEAD") && report.unmerged.is_empty());
        let summary = if committable {
            if untracked == UntrackedFiles::No {
                hint(
                    "Untracked files not listed",
                    "use -u option to show untracked files",
                )
            } else {
                String::new()
            }
        } else if !report.unstaged.is_empty() || !report.unmerged.is_empty() {
            hint(
                "no changes added to commit",
                r#"use "git add" and/or "git commit -a""#,
            )
        } else if !report.untracked.is_empty() {
            hint(
                "nothing added to commit but untracked files present",
                r#"use "git add" to track"#,
            )
        } else if head.is_none() {
            hint(
                "nothing to commit",
                r#"create/copy files and use "git add" to track"#,
            )
        } else if untracked == UntrackedFiles::No {
            hint("nothing to commit", "use -u to show untracked files")
        } else {
            "nothing to commit, working tree clean\n".to_string()
        };
        out.extend_from_slice(summary.as_bytes());
        Ok(out)
    }

    /// How the current branch, at commit `head`, stands to its upstream: the
    /// lines to print, the last one empty. Nothing without an upstream, or on
    /// a branch without commits.
    fn tracking(&self, repo: &Repository, head: Option<ObjectId>) -> Result<Vec<String>, Fail> {
        let (Some(head), Some(branch)) = (head, head_branch(repo)) else {
            return Ok(Vec::new());
        };
        let Some(upstream) = upstream_ref(repo, &branch) else {
            return Ok(Vec::new());
        };
        let name = shorten_ref(&upstream);
        let commits = |n: usize| if n == 1 { "commit" } else { "commits" };
        let (mut lines, hint) = match repo.refs().resolve(&upstream) {
            Err(_) => (
                vec![format!(
                    "Your branch is based on '{name}', but the upstream is gone."
                )],
                r#"use "git branch --unset-upstream" to fixup"#,
            ),
            Ok(id) if id == head => (
                vec![format!("Your branch is up to date with '{name}'.")],
                "",
            ),
            Ok(_) if !self.ahead_behind => (
                vec![format!(
                    "Your branch and '{name}' refer to different commits."
                )],
                r#"use "git status --ahead-behind" for details"#,
            ),
            Ok(id) => match ahead_behind(repo, head, id)? {
                (ahead, 0) => (
                    vec![format!(
                        "Your branch is ahead of '{name}' by {ahead} {}.",
                        commits(ahead)
                    )],
                    r#"use "git push" to publish your local commits"#,
                ),
                (0, behind) => (
                    vec![format!(
                        "Your branch is behind '{name}' by {behind} {}, and can be fast-forwarded.",
                        commits(behind)
                    )],
                    r#"use "git pull" to update your local branch"#,
                ),
                (ahead, behind) => (
                    vec![
                        format!("Your branch and '{name}' have diverged,"),
                        format!(
                            "and have {ahead} and {behind} different commits each, respectively."
                        ),
                    ],
                    r#"use "git pull" if you want to integrate the remote branch with yours"#,
                ),
            },
        };
        if self.hints && !hint.is_empty() {
            lines.push(format!("  ({hint})"));
        }
        lines.push(String::new());
        Ok(lines)
    }

    /// The operation that is under way, if any, each followed by an empty
    /// line. `conflicts` says whether unmerged paths are left.
    ///
    /// A merge, cherry-pick, revert and bisection are recognized; `rebase` and
    /// `am`, which puregit does not have, are not described.
    fn in_progress(&self, repo: &Repository, conflicts: bool) -> Vec<String> {
        let read = |name: &str| std::fs::read_to_string(repo.git_dir().join(name)).ok();
        let has = |name: &str| repo.git_dir().join(name).exists();
        // An id read from one of the state files, abbreviated.
        let short = |text: &str| {
            ObjectId::from_hex(repo.algo(), text.trim())
                .map(|id| abbrev(repo, &id))
                .ok()
        };
        let mut lines = Vec::new();
        let mut state = |title: String, hints: &[&str]| {
            lines.push(title);
            for hint in hints.iter().filter(|_| self.hints) {
                lines.push(format!("  ({hint})"));
            }
            lines.push(String::new());
        };

        if has("MERGE_HEAD") {
            if conflicts {
                state(
                    "You have unmerged paths.".into(),
                    &[
                        r#"fix conflicts and run "git commit""#,
                        r#"use "git merge --abort" to abort the merge"#,
                    ],
                );
            } else {
                state(
                    "All conflicts fixed but you are still merging.".into(),
                    &[r#"use "git commit" to conclude merge"#],
                );
            }
        } else if !has("rebase-merge") && !has("rebase-apply") {
            for (file, doing, command) in [
                ("CHERRY_PICK_HEAD", "cherry-picking", "cherry-pick"),
                ("REVERT_HEAD", "reverting", "revert"),
            ] {
                let Some(id) = read(file).and_then(|t| short(&t)) else {
                    continue;
                };
                let next = if conflicts {
                    "fix conflicts and run"
                } else {
                    "all conflicts fixed: run"
                };
                state(
                    format!("You are currently {doing} commit {id}."),
                    &[
                        &format!(r#"{next} "git {command} --continue""#),
                        &format!(r#"use "git {command} --skip" to skip this patch"#),
                        &format!(
                            r#"use "git {command} --abort" to cancel the {command} operation"#
                        ),
                    ],
                );
                break;
            }
        }
        if has("BISECT_LOG") {
            // Holds the branch name, or the id of a detached HEAD.
            let title = match read("BISECT_START") {
                Some(start) => {
                    let start = start.trim();
                    let from = short(start).unwrap_or_else(|| shorten_ref(start));
                    format!("You are currently bisecting, started from branch '{from}'.")
                }
                None => "You are currently bisecting.".into(),
            };
            state(
                title,
                &[r#"use "git bisect reset" to get back to the original branch"#],
            );
        }
        lines
    }
}

/// The full name of the ref `branch` (a full name itself) tracks, following
/// `branch.<name>.remote` and `.merge` through the remote's fetch refspecs. The
/// ref need not exist. `None` without an upstream, or if the remote does not
/// fetch it.
fn upstream_ref(repo: &Repository, branch: &str) -> Option<String> {
    let config = repo.effective_config().ok()?;
    let name = branch.strip_prefix("refs/heads/")?;
    let remote = config.get("branch", Some(name), "remote")?;
    let merge = config.get("branch", Some(name), "merge")?;
    if remote == "." {
        return Some(merge.to_string());
    }
    for spec in config.get_all("remote", Some(remote), "fetch") {
        let spec = spec.strip_prefix('+').unwrap_or(spec);
        let Some((src, dst)) = spec.split_once(':') else {
            continue;
        };
        match (src.split_once('*'), dst.split_once('*')) {
            (Some((before, after)), Some((to_before, to_after))) => {
                if let Some(middle) = merge
                    .strip_prefix(before)
                    .and_then(|m| m.strip_suffix(after))
                {
                    return Some(format!("{to_before}{middle}{to_after}"));
                }
            }
            (None, None) if src == merge => return Some(dst.to_string()),
            _ => {}
        }
    }
    None
}

/// How many commits are reachable from `ours` but not from `theirs`, and the
/// other way round.
///
/// Both histories are walked together, newest commit first, marking each commit
/// with the sides that reach it. Once everything still queued is known to both
/// sides, only older, common history is left and the walk ends: the cost is
/// that of the part that differs, not of the whole history. The marks of a
/// commit can still grow after its visit when dates are out of order; it is
/// then visited again, and the walk goes on as long as something queued is not
/// older than every commit counted.
fn ahead_behind(
    repo: &Repository,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<(usize, usize), Fail> {
    const BOTH: u8 = 0b11;
    // At a shallow boundary the parents are recorded but not there.
    let shallow: BTreeSet<ObjectId> = repo.shallow()?.into_iter().collect();
    let mut commits: BTreeMap<ObjectId, (u8, i64, Vec<ObjectId>)> = BTreeMap::new();
    let mut queue: BTreeSet<(i64, ObjectId)> = BTreeSet::new();
    let mut pending = vec![(ours, 0b01), (theirs, 0b10)];
    loop {
        for (id, marks) in pending.drain(..) {
            let entry = match commits.entry(id) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let c = read_commit(repo, &id)?;
                    let parents = if shallow.contains(&id) {
                        Vec::new()
                    } else {
                        c.parents
                    };
                    e.insert((0, c.committer.time, parents))
                }
            };
            if entry.0 | marks != entry.0 {
                entry.0 |= marks;
                queue.insert((entry.1, id));
            }
        }
        let one_sided = |id: &ObjectId| commits[id].0 != BOTH;
        if !queue.iter().any(|(_, id)| one_sided(id)) {
            let oldest = commits.values().filter(|c| c.0 != BOTH).map(|c| c.1).min();
            if queue.last().map(|q| q.0) < oldest || oldest.is_none() {
                break;
            }
        }
        let Some((_, id)) = queue.pop_last() else {
            break;
        };
        let (marks, _, parents) = &commits[&id];
        pending.extend(parents.iter().map(|p| (*p, *marks)));
    }
    let count = |side: u8| commits.values().filter(|c| c.0 == side).count();
    Ok((count(0b01), count(0b10)))
}

/// The part of a status report that the pathspecs in `spec` select.
///
/// A rename counts as one only if both of its ends are selected; with one of
/// them out of sight, it is an addition or a deletion. Untracked directories
/// are looked into: one is a single entry only if the pathspecs select it as
/// such (`dir`, `dir/*`), while `dir/*.c` names files in it.
fn status_of(
    repo: &Repository,
    options: &puregit::status::StatusOptions,
    spec: &Pathspec,
) -> Result<puregit::status::StatusReport, Fail> {
    use puregit::status::{ChangeKind, UntrackedFiles, status_with};
    let mut options = options.clone();
    let collapse = options.untracked == UntrackedFiles::Normal;
    if collapse {
        options.untracked = UntrackedFiles::All;
    }
    let mut report = status_with(repo, &options)?;
    for list in [&mut report.staged, &mut report.unstaged] {
        list.retain_mut(|change| {
            if let Some(old) = change.old_path.take_if(|old| !spec.matches(old)) {
                // The old path is out of the picture: a new file.
                drop(old);
                change.kind = ChangeKind::Added;
                change.similarity = None;
            }
            if spec.matches(&change.path) {
                return true;
            }
            let Some(old) = change.old_path.take() else {
                return false;
            };
            // Only the old path is left: a deleted file.
            change.path = old;
            change.kind = ChangeKind::Deleted;
            change.similarity = None;
            true
        });
        list.sort_by(|a, b| a.path.cmp(&b.path));
    }
    report.unmerged.retain(|u| spec.matches(&u.path));
    report.untracked.retain(|p| spec.matches(p));
    if collapse && !report.untracked.is_empty() {
        let index = repo.index()?;
        let tracked: BTreeSet<&[u8]> = index.entries.iter().map(|e| &e.path[..]).collect();
        let tracked_dirs: BTreeSet<&[u8]> = tracked.iter().flat_map(|p| parents(p)).collect();
        let mut shown = BTreeSet::new();
        for path in &report.untracked {
            let dir = parents(path)
                .filter(|d| !tracked_dirs.contains(d))
                .find(|d| spec.matches(&[d, &b"/"[..]].concat()));
            match dir {
                // In the place of a tracked file, which is reported deleted.
                Some(dir) if tracked.contains(dir) => {}
                Some(dir) => {
                    shown.insert([dir, b"/"].concat());
                }
                None => {
                    shown.insert(path.clone());
                }
            }
        }
        report.untracked = shown.into_iter().collect();
    }
    Ok(report)
}

fn cmd_status(args: &[Vec<u8>]) -> CmdResult {
    use puregit::status::UntrackedFiles;
    const SYN: &str = "status [<options>] [--] [<pathspec>...]";
    #[derive(Clone, Copy, PartialEq)]
    enum Format {
        Long,
        Short,
        Porcelain,
    }
    let mut format = None;
    let mut untracked = None;
    let mut ahead_behind = None;
    let mut ignore_submodules = None;
    // `Some(None)` is `-M` without a number.
    let mut find_renames = None;
    let mut no_renames = false;
    let mut only_paths = false;
    let mut paths = Vec::new();
    for a in args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "--" => only_paths = true,
            "--porcelain" | "--porcelain=v1" | "--porcelain=1" => format = Some(Format::Porcelain),
            "-s" | "--short" => format = Some(Format::Short),
            "--long" | "--no-short" => format = Some(Format::Long),
            "-u" | "-uall" | "--untracked-files" => untracked = Some(UntrackedFiles::All),
            s if s.starts_with("-u") => untracked = Some(untracked_mode(&s[2..])?),
            s if s.starts_with("--untracked-files=") => {
                untracked = Some(untracked_mode(&s[18..])?);
            }
            "--ignore-submodules" => ignore_submodules = Some(IgnoreSubmodules::All),
            s if s.starts_with("--ignore-submodules=") => {
                ignore_submodules = Some(ignored_in_submodules(&s[20..])?);
            }
            "--ahead-behind" => ahead_behind = Some(true),
            "--no-ahead-behind" => ahead_behind = Some(false),
            "--renames" => no_renames = false,
            "--no-renames" => no_renames = true,
            "-M" | "--find-renames" => find_renames = Some(None),
            s if s.starts_with("-M") => find_renames = Some(rename_threshold(&s[2..])),
            s if s.starts_with("--find-renames=") => {
                find_renames = Some(rename_threshold(&s[15..]));
            }
            s if s.starts_with('-') => return Err(unknown_option("status", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    let repo = open_here()?;
    let spec = Cwd::in_work_tree(&repo)?.pathspec(&paths)?;
    let config = StatusConfig::load(&repo);
    let mut options = config.options()?;
    if let Some(mode) = untracked {
        options.untracked = mode;
    }
    options.ignore_submodules = ignore_submodules;
    // `-M` turns detection on, even against `--no-renames`.
    if let Some(threshold) = find_renames {
        let mut detect = options.renames.take().unwrap_or_default();
        if let Some(threshold) = threshold {
            detect.min_similarity = threshold;
        }
        options.renames = Some(detect);
    } else if no_renames {
        options.renames = None;
    } else if args.iter().any(|a| a == b"--renames") && options.renames.is_none() {
        options.renames = Some(Default::default());
    }
    let format = match format {
        Some(f) => f,
        None if config.bool("status", "short")? == Some(true) => Format::Short,
        None => Format::Long,
    };

    let report = if spec.is_empty() {
        // Without the prefix for errors in settings, which git does not have.
        puregit::status::status_with(&repo, &options).map_err(|e| match e {
            puregit::Error::Config(message) => Fail::Fatal(message),
            e => e.into(),
        })?
    } else {
        status_of(&repo, &options, &spec)?
    };
    let mut view = config.view(&repo)?;
    if let Some(on) = ahead_behind {
        view.ahead_behind = on;
    }
    let out = match format {
        Format::Long => view.long(&repo, &report, options.untracked)?,
        Format::Short => view.short(&report),
        // For scripts: paths are always relative to the root.
        Format::Porcelain => {
            view.prefix.clear();
            view.porcelain = true;
            view.short(&report)
        }
    };
    emit(&out);
    Ok(())
}

// ---------------------------------------------------------------------------
// branch / checkout / switch / reset / tag
// ---------------------------------------------------------------------------

/// Where a detached `HEAD` came from, read from the `HEAD` reflog the way
/// `git branch`/`git status` do: `(at|from, label)`.
fn detached_label(repo: &Repository, head: &ObjectId) -> Option<String> {
    let log = read_log(repo, "HEAD")?;
    for line in log.lines().rev() {
        let (meta, msg) = line.split_once('\t')?;
        let Some(rest) = msg.strip_prefix("checkout: moving from ") else {
            continue;
        };
        let (_, to) = rest.rsplit_once(" to ")?;
        let noid = ObjectId::from_hex(repo.algo(), meta.split(' ').nth(1)?).ok()?;
        let from = match dwim_ref(repo, to) {
            Some((name, id))
                if name != "HEAD"
                    && (id == noid || peel_to(repo, id, ObjectType::Commit).ok() == Some(noid)) =>
            {
                let n = name
                    .strip_prefix("refs/tags/")
                    .or_else(|| name.strip_prefix("refs/remotes/"))
                    .unwrap_or(&name);
                n.to_string()
            }
            _ => abbrev(repo, &noid),
        };
        let at = if *head == noid { "at" } else { "from" };
        return Some(format!("HEAD detached {at} {from}"));
    }
    None
}

fn cmd_branch(args: &[String]) -> CmdResult {
    const SYN: &str = "branch [<options>] [-l] [<pattern>...]\n   or: git branch [<options>] <branch-name> [<start-point>]\n   or: git branch [<options>] (-d | -D) <branch-name>...";
    let mut delete: Option<bool> = None; // Some(force)
    let mut force = false;
    let mut list = false;
    let mut show_current = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "-d" | "--delete" => delete = Some(false),
            "-D" => delete = Some(true),
            "-f" | "--force" => force = true,
            "-l" | "--list" => list = true,
            "--show-current" => show_current = true,
            s if s.starts_with('-') => return Err(unknown_option("branch", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    let repo = open_here()?;
    if show_current {
        if let Some(b) = head_branch(&repo) {
            println!("{}", b.strip_prefix("refs/heads/").unwrap_or(&b));
        }
        return Ok(());
    }
    if let Some(anyway) = delete {
        if positional.is_empty() {
            return Err("branch name required".into());
        }
        let head = repo.head_id().ok();
        let worktrees = repo.worktree_list()?;
        let mut out = String::new();
        let mut errors = Vec::new();
        for name in &positional {
            let full = format!("refs/heads/{name}");
            // What is checked below is what gets deleted, or nothing is.
            let (Ok(seen), Ok(id)) = (repo.refs().lookup(&full), repo.refs().resolve(&full)) else {
                errors.push(format!("error: branch '{name}' not found"));
                continue;
            };
            if let Some(user) = worktrees.iter().find(|w| w.uses(&full)) {
                errors.push(format!(
                    "error: cannot delete branch '{name}' used by worktree at '{}'",
                    worktree_name(user)
                ));
                continue;
            }
            if !(anyway || force)
                && let Some(h) = head
                && !puregit::walk::is_ancestor(repo.history(), &id, &h)?
            {
                errors.push(format!(
                    "error: the branch '{name}' is not fully merged\nhint: If you are sure you want to delete it, run 'git branch -D {name}'"
                ));
                continue;
            }
            repo.refs().delete_if(&full, &Expected::Value(seen))?;
            let _ = std::fs::remove_file(repo.reflog_path(&full));
            out.push_str(&format!(
                "Deleted branch {name} (was {}).\n",
                abbrev(&repo, &id)
            ));
        }
        emit(out.as_bytes());
        return match errors.is_empty() {
            true => Ok(()),
            false => Err(Fail::Code(1, errors.join("\n"))),
        };
    }
    if positional.is_empty() || list {
        let mut out = String::new();
        let current = head_branch(&repo);
        if current.is_none()
            && let Ok(h) = repo.head_id()
        {
            let label = detached_label(&repo, &h).unwrap_or_else(|| "no branch".into());
            out.push_str(&format!("* ({label})\n"));
        }
        let worktrees = repo.worktree_list()?;
        for (name, _) in repo.refs().list()? {
            if let Some(short) = name.strip_prefix("refs/heads/") {
                let is_this = |branch: &Option<String>| branch.as_ref() == Some(&name);
                let mark = if is_this(&current) {
                    '*'
                } else if worktrees.iter().any(|w| is_this(&w.branch)) {
                    '+'
                } else {
                    ' '
                };
                out.push_str(&format!("{mark} {short}\n"));
            }
        }
        emit(out.as_bytes());
        return Ok(());
    }
    if positional.len() > 2 {
        return Err(usage("branch", SYN));
    }
    let name = &positional[0];
    if !puregit::refs::is_valid_ref_name(&format!("refs/heads/{name}")) || name.starts_with('-') {
        return Err(format!("'{name}' is not a valid branch name").into());
    }
    let full = format!("refs/heads/{name}");
    let old = repo.refs().resolve(&full).ok();
    if force {
        if let Some(user) = repo.worktree_list()?.iter().find(|w| w.uses(&full)) {
            return Err(format!(
                "cannot force update the branch '{name}' used by worktree at '{}'",
                worktree_name(user)
            )
            .into());
        }
    } else if repo.refs().lookup(&full).is_ok() {
        return Err(format!("a branch named '{name}' already exists").into());
    }
    let start = match positional.get(1) {
        Some(s) => resolve_commit(&repo, s)
            .map_err(|_| Fail::Fatal(format!("not a valid object name: '{s}'")))?,
        None => repo
            .head_id()
            .map_err(|_| Fail::Fatal("not a valid object name: 'HEAD'".into()))?,
    };
    match old {
        Some(old) => {
            let from = positional.get(1).map_or("HEAD", String::as_str);
            reset_branch(&repo, &full, &old, &start, from)
        }
        None => Ok(repo.create_branch(name, Some(start))?),
    }
}

/// Moves the branch `full` from `old` to `new`, which was given as `name`.
fn reset_branch(
    repo: &Repository,
    full: &str,
    old: &ObjectId,
    new: &ObjectId,
    name: &str,
) -> CmdResult {
    let expected = Expected::from(*old);
    repo.refs()
        .update_if(full, &Reference::Direct(*new), &expected)?;
    repo.write_reflog(full, old, new, &format!("branch: Reset to {name}"));
    Ok(())
}

/// The path of a worktree as git prints it (with `/` separators on Windows too).
fn worktree_name(worktree: &Worktree) -> String {
    String::from_utf8_lossy(&path_bytes(&worktree.path)).into_owned()
}

/// Moves `HEAD` to `new_head` (a branch ref or a detached commit) and makes the
/// index and work tree match the commit, carrying local changes over — or
/// refuses, having changed nothing. With `create`, that branch is created on
/// the way; it is not left behind if the switch fails.
fn switch_head(
    repo: &Repository,
    new_head: Reference,
    commit_id: &ObjectId,
    to_label: &str,
    create: Option<&str>,
    opts: SwitchOpts,
) -> CmdResult {
    let old = repo.head_id().ok();
    let from = match head_branch(repo) {
        Some(b) => shorten_ref(&b),
        None => old.map(|id| id.to_hex()).unwrap_or_default(),
    };
    let plan = plan_switch(repo, commit_id, opts.mode)?;
    if let Some(name) = create {
        repo.create_branch(name, Some(*commit_id))?;
    }
    let done = plan
        .apply(repo)
        .and_then(|()| repo.refs().update("HEAD", &new_head));
    if let Err(e) = done {
        if let Some(name) = create {
            let _ = repo.refs().delete(&format!("refs/heads/{name}"));
        }
        return Err(e.into());
    }
    append_head_log(
        repo,
        &old.unwrap_or_else(|| ObjectId::zero(repo.algo())),
        commit_id,
        &format!("checkout: moving from {from} to {to_label}"),
    )?;
    repo.clear_merge_state()?;
    show_carried(repo, opts)
}

/// The options shared by every way of switching branches.
#[derive(Clone, Copy)]
struct SwitchOpts {
    quiet: bool,
    mode: CheckoutMode,
    /// Whether to switch to a branch that another worktree uses.
    ignore_worktrees: bool,
}

/// Verifies a switch from `HEAD` to `commit_id`, reporting a refusal as git does.
fn plan_switch(
    repo: &Repository,
    commit_id: &ObjectId,
    mode: CheckoutMode,
) -> Result<SwitchPlan, Fail> {
    work_tree(repo, "checkout")?;
    repo.plan_switch(repo.head_id().ok().as_ref(), commit_id, mode)
        .map_err(|e| match e {
            puregit::Error::WouldOverwrite(o) => switch_refused(repo, &o, mode),
            e => e.into(),
        })
}

/// `checkout` / `checkout HEAD`: `HEAD` stays, but the switch rules still
/// apply (`-f` restores the files), and local changes are listed.
fn checkout_in_place(repo: &Repository, opts: SwitchOpts) -> CmdResult {
    let id = repo
        .head_id()
        .map_err(|_| Fail::Fatal("You are on a branch yet to be born".into()))?;
    plan_switch(repo, &id, opts.mode)?.apply(repo)?;
    repo.clear_merge_state()?;
    show_carried(repo, opts)
}

/// Lists the local changes a switch kept (`M\tfile`), on stdout.
fn show_carried(repo: &Repository, opts: SwitchOpts) -> CmdResult {
    if opts.quiet || opts.mode != CheckoutMode::Safe {
        return Ok(());
    }
    let mut out = String::new();
    for (path, change) in repo.local_changes()? {
        let letter = match change {
            LocalChange::Added => 'A',
            LocalChange::Deleted => 'D',
            LocalChange::TypeChanged => 'T',
            _ => 'M',
        };
        out.push_str(&format!("{letter}\t{}\n", quote_path(&path)));
    }
    emit(out.as_bytes());
    Ok(())
}

/// Reports a refused checkout or switch in git's words.
fn switch_refused(repo: &Repository, o: &Overwrites, mode: CheckoutMode) -> Fail {
    if !o.unmerged.is_empty() {
        let mut out = Vec::new();
        for p in &o.unmerged {
            out.extend_from_slice(p);
            out.extend_from_slice(b": needs merge\n");
        }
        emit(&out);
        return Fail::Code(
            1,
            "error: you need to resolve your current index first".into(),
        );
    }
    if mode != CheckoutMode::Safe {
        if let Some(p) = o.local_changes.first() {
            emit_err(&not_up_to_date(p));
            return Fail::Code(128, String::new());
        }
        // Discarding changes, git stops at the first untracked path.
        let file = o.untracked_overwritten.first();
        let dir = o.directories.first();
        let mut msg = b"error: ".to_vec();
        match (file, dir) {
            (Some(f), d) if d.is_none_or(|d| f < d) => {
                msg.extend_from_slice(b"Untracked working tree file '");
                msg.extend_from_slice(f);
                msg.extend_from_slice(b"' would be overwritten by merge.\n");
            }
            (_, d) => {
                msg.extend_from_slice(b"Updating '");
                msg.extend_from_slice(d.map_or(&b""[..], |d| d));
                msg.extend_from_slice(b"' would lose untracked files in it\n");
            }
        }
        emit_err(&msg);
        return Fail::Code(128, String::new());
    }
    emit_err(&overwrite_report(repo, o, "checkout", "switch branches"));
    Fail::Code(1, String::new())
}

/// What git says about a tracked file it may not replace, where it only names the
/// first one.
fn not_up_to_date(path: &[u8]) -> Vec<u8> {
    [b"error: Entry '", path, b"' not uptodate. Cannot merge.\n"].concat()
}

/// The message git prints when `what` ("checkout" or "merge") would overwrite
/// local work: one paragraph per kind of problem, each with its advice. Paths
/// are printed raw, as git does here.
fn overwrite_report(repo: &Repository, o: &Overwrites, what: &str, before: &str) -> Vec<u8> {
    // The advice can be turned off, which leaves an empty line in its place.
    let advice = std::env::var("GIT_ADVICE").map_or(true, |v| !is_false(&v))
        && repo.effective_config().is_ok_and(|c| {
            c.get("advice", None, "commitbeforemerge")
                .is_none_or(|v| !is_false(v))
        });
    let commit = format!("Please commit your changes or stash them before you {before}.");
    let remove = format!("Please move or remove them before you {before}.");
    let untracked = "The following untracked working tree files would be";
    let groups = [
        (
            &o.local_changes,
            format!("Your local changes to the following files would be overwritten by {what}:"),
            &commit[..],
        ),
        (
            &o.directories,
            "Updating the following directories would lose untracked files in them:".into(),
            "",
        ),
        (
            &o.untracked_overwritten,
            format!("{untracked} overwritten by {what}:"),
            &remove,
        ),
        (
            &o.untracked_removed,
            format!("{untracked} removed by {what}:"),
            &remove,
        ),
    ];
    let mut msg = Vec::new();
    for (paths, headline, hint) in groups {
        if paths.is_empty() {
            continue;
        }
        msg.extend_from_slice(format!("error: {headline}\n").as_bytes());
        for p in paths {
            msg.push(b'\t');
            msg.extend_from_slice(p);
            msg.push(b'\n');
        }
        msg.extend_from_slice(if advice { hint.as_bytes() } else { b"" });
        msg.push(b'\n');
    }
    msg.extend_from_slice(b"Aborting\n");
    msg
}

/// Whether a config or environment value is one of git's spellings of false.
fn is_false(v: &str) -> bool {
    ["false", "no", "off", "0", ""]
        .iter()
        .any(|f| v.eq_ignore_ascii_case(f))
}

/// Writes raw bytes (paths need not be UTF-8) to stderr.
fn emit_err(bytes: &[u8]) {
    let _ = std::io::stderr().lock().write_all(bytes);
}

/// The reflog of `refname`, if there is one. The names in it need not be UTF-8,
/// but nothing here is after those.
fn read_log(repo: &Repository, refname: &str) -> Option<String> {
    let log = std::fs::read(repo.reflog_path(refname)).ok()?;
    Some(String::from_utf8_lossy(&log).into_owned())
}

/// Appends an entry to `logs/HEAD` (git's reflog for `HEAD`).
fn append_head_log(repo: &Repository, old: &ObjectId, new: &ObjectId, msg: &str) -> CmdResult {
    let who = repo.reflog_identity()?;
    let mut line = format!("{} {} ", old.to_hex(), new.to_hex()).into_bytes();
    who.write_to(&mut line);
    line.extend_from_slice(format!("\t{msg}\n").as_bytes());
    let dir = repo.git_dir().join("logs");
    std::fs::create_dir_all(&dir)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("HEAD"))?;
    f.write_all(&line)?;
    Ok(())
}

/// The "<abbrev> <subject>" description of a commit.
fn one_line(repo: &Repository, id: &ObjectId) -> String {
    let subject = read_commit(repo, id)
        .map(|c| subject_of(&c.message))
        .unwrap_or_default();
    format!("{} {subject}", abbrev(repo, id))
}

/// Switches to an existing branch, printing git's messages to stderr.
fn switch_branch(repo: &Repository, name: &str, opts: SwitchOpts) -> CmdResult {
    let full = format!("refs/heads/{name}");
    let id = repo.refs().resolve(&full)?;
    let was_detached = head_branch(repo).is_none();
    let current = head_branch(repo);
    if !opts.ignore_worktrees
        && current.as_ref() != Some(&full)
        && let Some(user) = repo.branch_used_elsewhere(&full)?
    {
        return Err(format!(
            "'{name}' is already used by worktree at '{}'",
            worktree_name(&user)
        )
        .into());
    }
    let prev = repo.head_id().ok();
    let head = Reference::Symbolic(full.clone());
    switch_head(repo, head, &id, name, None, opts)?;
    if !opts.quiet {
        if current.as_deref() == Some(full.as_str()) {
            eprintln!("Already on '{name}'");
        } else {
            if was_detached && let Some(p) = prev {
                eprintln!("Previous HEAD position was {}", one_line(repo, &p));
            }
            eprintln!("Switched to branch '{name}'");
        }
    }
    Ok(())
}

/// Detaches `HEAD` at `spec`, printing git's messages to stderr.
fn switch_detached(repo: &Repository, spec: &str, opts: SwitchOpts) -> CmdResult {
    let id = resolve_commit(repo, spec)?;
    let was_detached = head_branch(repo).is_none();
    let prev = repo.head_id().ok();
    switch_head(repo, Reference::Direct(id), &id, spec, None, opts)?;
    if !opts.quiet {
        if was_detached
            && let Some(p) = prev
            && p != id
        {
            eprintln!("Previous HEAD position was {}", one_line(repo, &p));
        }
        eprintln!("HEAD is now at {}", one_line(repo, &id));
    }
    Ok(())
}

/// Creates branch `name` at `start` (default `HEAD`) and switches to it. Without
/// a start point the work tree and index are not looked at, let alone changed
/// (so it works with unresolved conflicts), unless `checkout -f` asks for it.
fn switch_new(repo: &Repository, name: &str, start: Option<&str>, opts: SwitchOpts) -> CmdResult {
    let full = format!("refs/heads/{name}");
    if !puregit::refs::is_valid_ref_name(&full) {
        return Err(format!("'{name}' is not a valid branch name").into());
    }
    if repo.refs().lookup(&full).is_ok() {
        return Err(format!("a branch named '{name}' already exists").into());
    }
    let id = match start {
        Some(s) => resolve_commit(repo, s)?,
        None => match repo.head_id() {
            Ok(id) => id,
            Err(_) if head_branch(repo).is_some() => {
                // An unborn branch: there is no commit to create the new one
                // at, so it becomes the unborn branch instead.
                repo.refs().update("HEAD", &Reference::Symbolic(full))?;
                if !opts.quiet {
                    eprintln!("Switched to a new branch '{name}'");
                }
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        },
    };
    let head = Reference::Symbolic(full);
    if start.is_some() || opts.mode != CheckoutMode::Safe {
        switch_head(repo, head, &id, name, Some(name), opts)?;
    } else {
        let from = head_branch(repo).map_or_else(|| id.to_hex(), |b| shorten_ref(&b));
        repo.create_branch(name, Some(id))?;
        repo.refs().update("HEAD", &head)?;
        let msg = format!("checkout: moving from {from} to {name}");
        append_head_log(repo, &id, &id, &msg)?;
        repo.clear_merge_state()?;
    }
    if !opts.quiet {
        eprintln!("Switched to a new branch '{name}'");
    }
    Ok(())
}

fn cmd_checkout(args: &[String]) -> CmdResult {
    const SYN: &str =
        "checkout [<options>] <branch>\n   or: git checkout [<options>] [<branch>] -- <file>...";
    let mut quiet = false;
    let mut detach = false;
    let mut ignore_worktrees = false;
    let mut mode = CheckoutMode::Safe;
    let mut new_branch: Option<String> = None;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-q" | "--quiet" => quiet = true,
            "-f" | "--force" => mode = CheckoutMode::Force,
            "--ignore-other-worktrees" => ignore_worktrees = true,
            "--detach" => detach = true,
            "-b" => {
                i += 1;
                new_branch = Some(args.get(i).ok_or_else(|| usage("checkout", SYN))?.clone());
            }
            s if s.starts_with('-') => return Err(unknown_option("checkout", s, SYN)),
            s => positional.push(s.to_string()),
        }
        i += 1;
    }
    let repo = open_here()?;
    let opts = SwitchOpts {
        quiet,
        mode,
        ignore_worktrees,
    };
    if let Some(nb) = new_branch {
        return switch_new(&repo, &nb, positional.first().map(String::as_str), opts);
    }
    let target = positional.first().cloned();
    if detach {
        return switch_detached(&repo, target.as_deref().unwrap_or("HEAD"), opts);
    }
    let target = match target {
        Some(t) if t != "HEAD" => t,
        // Neither moves HEAD, nor detaches it.
        _ => return checkout_in_place(&repo, opts),
    };
    if repo.refs().lookup(&format!("refs/heads/{target}")).is_ok() {
        return switch_branch(&repo, &target, opts);
    }
    if resolve(&repo, &target).is_ok_and(|id| peel_to(&repo, id, ObjectType::Commit).is_ok()) {
        return switch_detached(&repo, &target, opts);
    }
    Err(Fail::Code(
        1,
        format!("error: pathspec '{target}' did not match any file(s) known to git"),
    ))
}

fn cmd_switch(args: &[String]) -> CmdResult {
    const SYN: &str = "switch [<options>] [<branch>]";
    let mut quiet = false;
    let mut detach = false;
    let mut ignore_worktrees = false;
    let mut mode = CheckoutMode::Safe;
    let mut create: Option<String> = None;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-q" | "--quiet" => quiet = true,
            "-f" | "--force" => mode = CheckoutMode::Force,
            // Unlike --force, this still protects untracked files.
            "--discard-changes" => {
                if mode == CheckoutMode::Safe {
                    mode = CheckoutMode::DiscardChanges;
                }
            }
            "--ignore-other-worktrees" => ignore_worktrees = true,
            "-d" | "--detach" => detach = true,
            "-c" | "--create" => {
                i += 1;
                create = Some(args.get(i).ok_or_else(|| usage("switch", SYN))?.clone());
            }
            s if s.starts_with('-') => return Err(unknown_option("switch", s, SYN)),
            s => positional.push(s.to_string()),
        }
        i += 1;
    }
    let repo = open_here()?;
    // Unlike `checkout`, this never abandons an operation in progress.
    for (file, doing, command) in [
        ("MERGE_HEAD", "merging", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-picking", "cherry-pick"),
        ("REVERT_HEAD", "reverting", "revert"),
    ] {
        if repo.git_dir().join(file).exists() {
            return Err(format!(
                "cannot switch branch while {doing}\n\
                 Consider \"git {command} --quit\" or \"git worktree add\"."
            )
            .into());
        }
    }
    let opts = SwitchOpts {
        quiet,
        mode,
        ignore_worktrees,
    };
    if let Some(nb) = create {
        let opts = match positional.is_empty() {
            // With no start point there is nothing to switch, so git keeps the
            // changes even when told to discard them.
            true => SwitchOpts {
                mode: CheckoutMode::Safe,
                ..opts
            },
            false => opts,
        };
        return switch_new(&repo, &nb, positional.first().map(String::as_str), opts);
    }
    let target = positional
        .first()
        .cloned()
        .ok_or_else(|| Fail::Fatal("missing branch or commit argument".into()))?;
    if detach {
        return switch_detached(&repo, &target, opts);
    }
    if repo.refs().lookup(&format!("refs/heads/{target}")).is_ok() {
        return switch_branch(&repo, &target, opts);
    }
    if resolve(&repo, &target).is_ok() {
        return Err(format!("a branch is expected, got '{target}'").into());
    }
    Err(format!("invalid reference: {target}").into())
}

/// `reset [--soft|--mixed|--hard] [-q] [<commit>]` — move the current branch to
/// `<commit>` (default `HEAD`); `--mixed` (default) also resets the index,
/// `--hard` also overwrites the working tree, `--soft` moves the ref only.
fn cmd_reset(args: &[String]) -> CmdResult {
    use puregit::repository::ResetMode;
    const SYN: &str = "reset [--mixed | --soft | --hard] [-q] [<commit>]";

    let mut mode = ResetMode::Mixed;
    let mut quiet = false;
    let mut target = None;
    for arg in args {
        match arg.as_str() {
            "--soft" => mode = ResetMode::Soft,
            "--mixed" => mode = ResetMode::Mixed,
            "--hard" => mode = ResetMode::Hard,
            "-q" | "--quiet" => quiet = true,
            other if other.starts_with('-') => return Err(unknown_option("reset", other, SYN)),
            other => target = Some(other.to_string()),
        }
    }
    let target = target.unwrap_or_else(|| "HEAD".to_string());

    let repo = open_here()?;
    let commit = resolve_commit(&repo, &target)?;
    if mode == ResetMode::Soft
        && (repo.merge_state()?.is_some() || repo.index()?.entries.iter().any(|e| e.stage != 0))
    {
        return Err("Cannot do a soft reset in the middle of a merge.".into());
    }
    if let Err(e) = repo.reset_to(mode, &commit, &target) {
        return Err(match e {
            puregit::Error::WouldOverwrite(o) => reset_refused(&o, &target),
            e => e.into(),
        });
    }
    if quiet {
        return Ok(());
    }
    match mode {
        ResetMode::Hard => println!("HEAD is now at {}", one_line(&repo, &commit)),
        // Inside the git directory there are no files to compare with.
        ResetMode::Mixed if repo.work_tree().is_none() => {}
        ResetMode::Mixed => {
            let st = puregit::status::status(&repo)?;
            if !st.unstaged.is_empty() {
                let mut out = String::from("Unstaged changes after reset:\n");
                for (p, c) in &st.unstaged {
                    let l = match c {
                        puregit::status::Change::Deleted => 'D',
                        _ => 'M',
                    };
                    out.push_str(&format!("{l}\t{}\n", quote_path(p)));
                }
                emit(out.as_bytes());
            }
        }
        ResetMode::Soft => {}
    }
    Ok(())
}

/// Reports a refused `reset` to `target` (or an aborted merge) in git's words.
fn reset_refused(o: &Overwrites, target: &str) -> Fail {
    let dir = o.directories.first();
    let file = o.untracked_overwritten.first();
    let msg = match (o.local_changes.first(), dir, file) {
        (Some(p), _, _) => not_up_to_date(p),
        (_, Some(p), _) => [
            b"error: Updating '",
            &p[..],
            b"' would lose untracked files in it\n",
        ]
        .concat(),
        (_, _, p) => untracked_in_the_way(p.map_or(b"", |p| p)),
    };
    emit_err(&msg);
    Fail::Fatal(format!(
        "Could not reset index file to revision '{target}'."
    ))
}

/// What git says about an untracked file it may not overwrite, where it only
/// names the first one.
fn untracked_in_the_way(path: &[u8]) -> Vec<u8> {
    [
        b"error: Untracked working tree file '",
        path,
        b"' would be overwritten by merge.\n",
    ]
    .concat()
}

fn cmd_tag(args: &[String]) -> CmdResult {
    const SYN: &str = "tag [-a] [-f] [-m <msg>] <tagname> [<commit>]\n   or: git tag -d <tagname>...\n   or: git tag -l [<pattern>...]";
    let mut annotate = false;
    let mut delete = false;
    let mut force = false;
    let mut list = false;
    let mut messages = Vec::new();
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-a" | "--annotate" => annotate = true,
            "-d" | "--delete" => delete = true,
            "-f" | "--force" => force = true,
            "-l" | "--list" => list = true,
            "-m" | "--message" => {
                i += 1;
                messages.push(args.get(i).ok_or_else(|| usage("tag", SYN))?.clone());
            }
            s if s.starts_with('-') => return Err(unknown_option("tag", s, SYN)),
            s => positional.push(s.to_string()),
        }
        i += 1;
    }
    let repo = open_here()?;
    if delete {
        let mut out = String::new();
        for name in &positional {
            let full = format!("refs/tags/{name}");
            let missing = |_| Fail::Code(1, format!("error: tag '{name}' not found."));
            let seen = repo.refs().lookup(&full).map_err(missing)?;
            let id = repo.refs().resolve(&full).map_err(missing)?;
            repo.refs().delete_if(&full, &Expected::Value(seen))?;
            out.push_str(&format!(
                "Deleted tag '{name}' (was {})\n",
                abbrev(&repo, &id)
            ));
        }
        emit(out.as_bytes());
        return Ok(());
    }
    if positional.is_empty() || list {
        let mut out = String::new();
        for (name, _) in repo.refs().list()? {
            if let Some(short) = name.strip_prefix("refs/tags/") {
                out.push_str(&format!("{short}\n"));
            }
        }
        emit(out.as_bytes());
        return Ok(());
    }
    if positional.len() > 2 {
        return Err(usage("tag", SYN));
    }
    let name = &positional[0];
    let full = format!("refs/tags/{name}");
    if !puregit::refs::is_valid_ref_name(&full) {
        return Err(format!("'{name}' is not a valid tag name.").into());
    }
    // Someone else's tag is not to be replaced, even one made meanwhile.
    let expected = match repo.refs().lookup(&full) {
        Ok(_) if !force => return Err(format!("tag '{name}' already exists").into()),
        Ok(seen) => Expected::Value(seen),
        Err(_) if force => Expected::Any,
        Err(_) => Expected::Missing,
    };
    let target = match positional.get(1) {
        Some(rev) => resolve_object(&repo, rev)?,
        None => repo
            .head_id()
            .map_err(|_| Fail::Fatal("Failed to resolve 'HEAD' as a valid ref.".into()))?,
    };
    let id = if annotate || !messages.is_empty() {
        if messages.is_empty() {
            return Err("puregit tag -a requires -m <message>".into());
        }
        let (ty, _) = read_raw(&repo, &target)?;
        let tag = Tag {
            object: target,
            object_type: ty,
            name: name.as_bytes().to_vec(),
            tagger: Some(ident(&repo, "COMMITTER")?),
            message: clean_message(&messages),
        };
        repo.write_object(ObjectType::Tag, &tag.serialize())?
    } else {
        target
    };
    repo.refs()
        .update_if(&full, &Reference::Direct(id), &expected)?;
    Ok(())
}

/// `ls-tree [<options>] <tree-ish> [<path>...]` — lists a tree. Like git, it
/// is relative to the current directory: with no paths it lists the entries of
/// that directory in the tree, and paths are resolved against it. A path
/// naming a directory selects its entry, one ending in `/` what is in it.
/// `--full-name` prints names from the root; `--full-tree` also ignores the
/// current directory for choosing entries.
fn cmd_ls_tree(args: &[String]) -> CmdResult {
    const SYN: &str = "ls-tree [<options>] <tree-ish> [<path>...]";
    let mut opts = LsTreeOpts {
        recursive: false,
        show_trees: false,
        only_trees: false,
        name_only: false,
        nul: false,
        full_name: false,
        specs: Vec::new(),
    };
    let mut full_tree = false;
    let mut only_paths = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            s if only_paths => positional.push(s),
            "-r" => opts.recursive = true,
            "-t" => opts.show_trees = true,
            "-d" => opts.only_trees = true,
            "-z" => opts.nul = true,
            "--name-only" | "--name-status" => opts.name_only = true,
            "--full-name" => opts.full_name = true,
            "--full-tree" => full_tree = true,
            "--" => only_paths = true,
            s if s.starts_with('-') => return Err(unknown_option("ls-tree", s, SYN)),
            s => positional.push(s),
        }
    }
    let Some((rev, paths)) = positional.split_first() else {
        return Err(usage("ls-tree", SYN));
    };
    let repo = open_here()?;
    let id = resolve_object(&repo, rev)?;
    let mut cwd = Cwd::of(&repo)?;
    if full_tree {
        cwd.prefix.clear();
    }
    for p in paths {
        opts.specs.push(cwd.spec(p)?);
    }
    if opts.specs.is_empty() {
        opts.specs.push(cwd.prefix.clone());
    }
    // `-d -r` lists every tree it passes through, as `-t` does.
    opts.show_trees |= opts.only_trees && opts.recursive;
    let tree = peel_to(&repo, id, ObjectType::Tree)
        .map_err(|_| Fail::Fatal("not a tree object".into()))?;
    let mut out = Vec::new();
    ls_tree_into(&repo, &tree, b"", &cwd, &opts, &mut out)?;
    emit(&out);
    Ok(())
}

struct LsTreeOpts {
    recursive: bool,
    show_trees: bool,
    only_trees: bool,
    name_only: bool,
    nul: bool,
    /// Print names from the root rather than from the current directory.
    full_name: bool,
    /// The repository paths to list (an empty one selects everything).
    specs: Vec<Vec<u8>>,
}

fn ls_tree_into(
    repo: &Repository,
    tree: &ObjectId,
    prefix: &[u8],
    cwd: &Cwd,
    o: &LsTreeOpts,
    out: &mut Vec<u8>,
) -> CmdResult {
    let t = match repo.read_object(tree)? {
        Object::Tree(t) => t,
        _ => return Err("not a tree object".into()),
    };
    for e in &t.entries {
        let mut path = prefix.to_vec();
        path.extend_from_slice(&e.name);
        let is_tree = e.mode == FileMode::Tree;
        let matched = selected(&path, &o.specs);
        let mut sub = path.clone();
        sub.push(b'/');
        // A spec for something inside this tree leads into it even without
        // `-r` (`dir/` is such a spec, `dir` is not).
        let leads_in = is_tree && o.specs.iter().any(|s| s.starts_with(&sub));
        let descend = leads_in || (is_tree && matched && o.recursive);
        let show = if descend {
            o.show_trees
        } else {
            matched && (is_tree || !o.only_trees)
        };
        if show {
            if !o.name_only {
                out.extend_from_slice(
                    format!("{:06o} {} {}\t", mode_num(e.mode), mode_kind(e.mode), e.id).as_bytes(),
                );
            }
            let name = if o.full_name {
                path
            } else {
                cwd.relative(&path)
            };
            if o.nul {
                out.extend_from_slice(&name);
                out.push(0);
            } else {
                out.extend_from_slice(quote_path(&name).as_bytes());
                out.push(b'\n');
            }
        }
        if descend {
            ls_tree_into(repo, &e.id, &sub, cwd, o, out)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// config
// ---------------------------------------------------------------------------

/// Splits `section[.subsection].name` into its parts.
fn split_key(key: &str) -> Result<(String, Option<String>, String), Fail> {
    let first = key.find('.');
    let last = key.rfind('.');
    match (first, last) {
        (Some(f), Some(l)) if f > 0 && l + 1 < key.len() => {
            let section = key[..f].to_string();
            let name = key[l + 1..].to_string();
            let sub = if f == l {
                None
            } else {
                Some(key[f + 1..l].to_string())
            };
            Ok((section, sub, name))
        }
        _ => Err(Fail::Code(
            1,
            format!("error: key does not contain a section: {key}"),
        )),
    }
}

fn cmd_config(args: &[String]) -> CmdResult {
    const SYN: &str = "config [<options>] <name> [<value>]";
    let mut action = "auto";
    let mut local = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "--get" => action = "get",
            "--get-all" => action = "get-all",
            "--unset" => action = "unset",
            "--add" => action = "add",
            "--local" => local = true,
            s if s.starts_with('-') => return Err(unknown_option("config", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    let repo = open_here()?;
    let mut cfg = repo.config()?;
    let key = positional.first().ok_or_else(|| usage("config", SYN))?;
    let (section, sub, name) = split_key(key)?;
    let action = match (action, positional.len()) {
        ("auto", 1) => "get",
        ("auto", 2) => "set",
        (a, _) => a,
    };
    match action {
        "get" | "get-all" => {
            // Reading takes the user's and the system's files into account;
            // writing is always about the repository's.
            if !local {
                cfg = repo.effective_config()?;
            }
            let values = cfg.get_all(&section, sub.as_deref(), &name);
            if values.is_empty() {
                return Err(Fail::Code(1, String::new()));
            }
            let mut out = String::new();
            if action == "get" {
                out.push_str(values[values.len() - 1]);
                out.push('\n');
            } else {
                for v in values {
                    out.push_str(v);
                    out.push('\n');
                }
            }
            emit(out.as_bytes());
            Ok(())
        }
        "set" => {
            let value = positional.get(1).ok_or_else(|| usage("config", SYN))?;
            cfg.set(&section, sub.as_deref(), &name, value);
            repo.write_config(&cfg)?;
            Ok(())
        }
        "unset" => {
            if cfg.get(&section, sub.as_deref(), &name).is_none() {
                return Err(Fail::Code(5, String::new()));
            }
            // Rebuild without the key (Config has no removal API).
            let text = cfg.serialize();
            let mut kept = puregit::config::Config::new();
            for (s, ss, n, v) in config_entries(&text) {
                let same = s.eq_ignore_ascii_case(&section)
                    && ss.as_deref() == sub.as_deref()
                    && n.eq_ignore_ascii_case(&name);
                if !same {
                    kept_push(&mut kept, &s, ss.as_deref(), &n, &v);
                }
            }
            repo.write_config(&kept)?;
            Ok(())
        }
        _ => Err(usage("config", SYN)),
    }
}

/// Appends a value to a config without replacing existing ones.
fn kept_push(cfg: &mut puregit::config::Config, s: &str, ss: Option<&str>, n: &str, v: &str) {
    let existing: Vec<String> = cfg
        .get_all(s, ss, n)
        .into_iter()
        .map(String::from)
        .collect();
    if existing.is_empty() {
        cfg.set(s, ss, n, v);
    } else {
        // Multi-valued: re-set by serializing through text.
        let mut text = cfg.serialize();
        let header = match ss {
            Some(sub) => format!("[{s} \"{sub}\"]\n"),
            None => format!("[{s}]\n"),
        };
        text.push_str(&header);
        text.push_str(&format!("\t{n} = {v}\n"));
        if let Ok(c) = puregit::config::Config::parse(&text) {
            *cfg = c;
        }
    }
}

/// The `(section, subsection, name, value)` entries of serialized config text.
fn config_entries(text: &str) -> Vec<(String, Option<String>, String, String)> {
    let mut out = Vec::new();
    let mut cur: Option<(String, Option<String>)> = None;
    for line in text.lines() {
        let l = line.trim();
        if let Some(h) = l.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            cur = Some(match h.split_once(' ') {
                Some((s, ss)) => (s.to_string(), Some(ss.trim().trim_matches('"').to_string())),
                None => (h.to_string(), None),
            });
        } else if let (Some((s, ss)), Some((n, v))) = (&cur, l.split_once('=')) {
            out.push((
                s.clone(),
                ss.clone(),
                n.trim().to_string(),
                v.trim().to_string(),
            ));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// History: reflog / merge / merge-base
// ---------------------------------------------------------------------------

/// `reflog [<ref>]` — print a ref's update log; `reflog expire [--expire=<secs>]
/// [<ref>]` — drop entries older than `<secs>` ago (default 90 days).
fn cmd_reflog(args: &[String]) -> CmdResult {
    if args.first().map(String::as_str) == Some("expire") {
        return cmd_reflog_expire(&args[1..]);
    }
    let refname = args.first().map(String::as_str).unwrap_or("HEAD");
    let repo = open_here()?;
    let full = if refname == "HEAD" {
        "HEAD".to_string()
    } else {
        dwim_ref_name(&repo, refname).unwrap_or_else(|| refname.to_string())
    };
    if !safe_ref_name(&full) {
        return Err(format!("invalid ref name '{refname}'").into());
    }
    let content = read_log(&repo, &full).unwrap_or_default();

    // Entries are appended oldest-first; git numbers them newest-first as @{0}.
    let lines: Vec<&str> = content.lines().collect();
    let mut out = String::new();
    for (i, line) in lines.iter().rev().enumerate() {
        let Some((meta, message)) = line.split_once('\t') else {
            continue;
        };
        let new = meta.split_whitespace().nth(1).unwrap_or("");
        let short = match ObjectId::from_hex(repo.algo(), new) {
            Ok(id) => abbrev(&repo, &id),
            Err(_) => new.to_string(),
        };
        out.push_str(&format!("{short} {refname}@{{{i}}}: {message}\n"));
    }
    emit(out.as_bytes());
    Ok(())
}

/// `reflog expire [--expire=<seconds>] [<ref>]` — drop entries in `logs/<ref>`
/// older than `<seconds>` ago (default 90 days), matching `git reflog expire`.
fn cmd_reflog_expire(args: &[String]) -> CmdResult {
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut seconds: i64 = 90 * 24 * 60 * 60; // 90 days
    let mut refname = "HEAD".to_string();
    for arg in args {
        if let Some(v) = arg.strip_prefix("--expire=") {
            seconds = v
                .parse()
                .map_err(|_| format!("reflog expire: bad --expire value {v:?}"))?;
        } else {
            refname = arg.clone();
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let repo = open_here()?;
    let removed = repo.reflog_expire(&refname, now - seconds)?;
    eprintln!(
        "reflog expire: dropped {removed} entr{}",
        if removed == 1 { "y" } else { "ies" }
    );
    Ok(())
}

const MERGE_SYN: &str =
    "merge [<options>] [<commit>]\n   or: git merge --abort\n   or: git merge --continue";

/// The options of `merge`.
struct MergeArgs {
    messages: Vec<String>,
    file: Option<String>,
    into_name: Option<String>,
    fast_forward: Option<puregit::merge::FastForward>,
    commit: bool,
    quiet: bool,
    stat: Option<bool>,
    /// How many commits to list in the message.
    log: Option<usize>,
    allow_unrelated: bool,
    commits: Vec<String>,
}

/// The number of commits `--log` lists unless told otherwise.
const MERGE_LOG: usize = 20;

fn parse_merge(args: &[String]) -> Result<MergeArgs, Fail> {
    use puregit::merge::FastForward;
    let mut m = MergeArgs {
        messages: Vec::new(),
        file: None,
        into_name: None,
        fast_forward: None,
        commit: true,
        quiet: false,
        stat: None,
        log: None,
        allow_unrelated: false,
        commits: Vec::new(),
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        // The value of an option, either in the same argument or the next.
        let mut value = |attached: Option<&str>| match attached {
            Some(v) => Ok(v.to_string()),
            None => rest.next().cloned().ok_or_else(|| {
                let what = match arg.strip_prefix("--") {
                    Some(name) => format!("option `{name}'"),
                    None => format!("switch `{}'", arg.trim_start_matches('-')),
                };
                Fail::Code(129, format!("error: {what} requires a value"))
            }),
        };
        let (name, attached) = match arg.split_once('=') {
            Some((name, v)) if name.starts_with("--") => (name, Some(v)),
            _ if !arg.starts_with("--") && arg.starts_with('-') && arg.len() > 2 => {
                // `-mtext`; other letters can be combined, but are few.
                match arg.get(..2) {
                    Some(name @ ("-m" | "-F" | "-s")) => (name, Some(&arg[2..])),
                    _ => (&arg[..], None),
                }
            }
            _ => (&arg[..], None),
        };
        match (name, attached) {
            ("-m" | "--message", v) => m.messages.push(value(v)?),
            ("-F" | "--file", v) => m.file = Some(value(v)?),
            ("--into-name", v) => m.into_name = Some(value(v)?),
            ("--log", Some(v)) => {
                m.log = Some(v.parse().map_err(|_| {
                    Fail::Code(129, "error: option `log' expects a numerical value".into())
                })?);
            }
            ("-s" | "--strategy", v) => {
                let strategy = value(v)?;
                if !["ort", "recursive"].contains(&&strategy[..]) {
                    return Err(Fail::Code(
                        1,
                        format!(
                            "Could not find merge strategy '{strategy}'.\n\
                             Available strategies are: ort."
                        ),
                    ));
                }
            }
            (_, Some(_)) => return Err(unknown_option("merge", arg, MERGE_SYN)),
            ("--no-message", _) => m.messages.clear(),
            ("--log", _) => m.log = Some(MERGE_LOG),
            ("--no-log", _) => m.log = Some(0),
            ("--ff", _) => m.fast_forward = Some(FastForward::Allowed),
            ("--no-ff", _) => m.fast_forward = Some(FastForward::Never),
            ("--ff-only", _) => m.fast_forward = Some(FastForward::Only),
            ("--commit", _) => m.commit = true,
            ("--no-commit", _) => m.commit = false,
            ("--stat" | "--summary", _) => m.stat = Some(true),
            ("-n" | "--no-stat" | "--no-summary", _) => m.stat = Some(false),
            ("-q" | "--quiet", _) => m.quiet = true,
            ("--no-quiet" | "-v" | "--verbose", _) => m.quiet = false,
            ("--allow-unrelated-histories", _) => m.allow_unrelated = true,
            ("--no-allow-unrelated-histories", _) => m.allow_unrelated = false,
            // What happens anyway: there is no editor, hook, signing,
            // squashing or progress display here.
            (
                "--no-edit" | "--no-verify" | "--no-gpg-sign" | "--no-squash" | "--no-progress",
                _,
            ) => {}
            ("--", _) => {
                m.commits.extend(rest.cloned());
                break;
            }
            (s, _) if s.starts_with('-') && s.len() > 1 => {
                return Err(unknown_option("merge", arg, MERGE_SYN));
            }
            (s, _) => m.commits.push(s.to_string()),
        }
    }
    Ok(m)
}

/// Ends or concludes a merge in progress: `--abort`, `--quit`, `--continue`.
fn merge_in_progress(action: &str) -> CmdResult {
    let repo = open_here()?;
    work_tree(&repo, "merge")?;
    let merging = repo.merge_state()?.is_some();
    match action {
        "--quit" => Ok(repo.clear_merge_state()?),
        "--abort" => {
            if !merging {
                return Err("There is no merge to abort (MERGE_HEAD missing).".into());
            }
            repo.abort_merge().map_err(|e| match e {
                puregit::Error::WouldOverwrite(o) => reset_refused(&o, "HEAD"),
                e => e.into(),
            })
        }
        _ if !merging => Err("There is no merge in progress (MERGE_HEAD missing).".into()),
        _ => cmd_commit(&[]),
    }
}

/// `merge [<options>] [<commit>]`, and `--abort`, `--quit` and `--continue`.
fn cmd_merge(args: &[String]) -> CmdResult {
    use puregit::merge::{FastForward, MergeOptions, MergeStatus};
    if let Some(action) = args
        .iter()
        .find(|a| ["--abort", "--quit", "--continue"].contains(&&a[..]))
    {
        if args.len() > 1 {
            return Err(Fail::Usage(format!(
                "fatal: {action} expects no arguments\n\nusage: git {MERGE_SYN}"
            )));
        }
        return merge_in_progress(action);
    }
    let mut opts = parse_merge(args)?;
    let repo = open_here()?;
    if repo.work_tree().is_none() {
        return Err("this operation must be run in a work tree".into());
    }
    if repo.index()?.entries.iter().any(|e| e.stage != 0) {
        return Err(unresolved(&repo, "Merging")?);
    }
    for (file, what) in [("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick")] {
        if repo.git_dir().join(file).exists() {
            let hint = match advice(&repo, "resolveConflict")? {
                true => "\nPlease, commit your changes before you merge.",
                false => "",
            };
            return Err(
                format!("You have not concluded your {what} ({file} exists).{hint}").into(),
            );
        }
    }

    let config = repo.effective_config()?;
    let fast_forward = opts
        .fast_forward
        .unwrap_or_else(|| match config.get("merge", None, "ff") {
            Some("only") => FastForward::Only,
            Some(v) if is_false(v) => FastForward::Never,
            _ => FastForward::Allowed,
        });
    let head = repo.head_id().ok();
    let branch = head_branch(&repo);

    if opts.commits.is_empty() {
        // Whatever the branch follows.
        let branch = branch.as_deref().ok_or("No current branch.")?;
        let upstream = upstream_ref(&repo, branch).ok_or("No remote for the current branch.")?;
        opts.commits.push(upstream);
    }
    if head.is_none() {
        if fast_forward == FastForward::Never {
            return Err("Non-fast-forward commit does not make sense into an empty head".into());
        }
        if opts.commits.len() > 1 {
            return Err("Can merge only exactly one commit into empty head".into());
        }
    }
    let mut ids = Vec::new();
    for name in &opts.commits {
        let not_mergeable = |before: String| {
            Fail::Code(
                1,
                format!("{before}merge: {name} - not something we can merge"),
            )
        };
        let id = resolve(&repo, name).map_err(|_| not_mergeable(String::new()))?;
        ids.push(peel_to(&repo, id, ObjectType::Commit).map_err(|_| {
            let found = peel_tags(&repo, id)
                .ok()
                .and_then(|id| read_raw(&repo, &id).ok())
                .map(|(t, _)| {
                    format!(
                        "error: {name}: expected commit type, but the object dereferences to \
                         {t} type\n"
                    )
                });
            not_mergeable(found.unwrap_or_default())
        })?);
    }
    let [their] = ids[..] else {
        return Err(
            "merging more than one commit at a time (an octopus merge) is not \
                    supported by puregit"
                .into(),
        );
    };
    let name = &opts.commits[0];

    let given = match &opts.file {
        Some(file) => {
            let text = std::fs::read(file)
                .map_err(|_| Fail::Code(129, format!("error: could not read file '{file}'")))?;
            Some(clean_prepared(&text, false))
        }
        None if opts.messages.is_empty() => None,
        None => Some(clean_message(&opts.messages)),
    };
    let have_message = given.is_some();
    let mut message = match given {
        Some(m) => m,
        None => {
            let dest = match (&opts.into_name, &branch) {
                (Some(name), _) => name.clone(),
                (_, Some(b)) => b.strip_prefix("refs/heads/").unwrap_or(b).to_string(),
                _ => "HEAD".to_string(),
            };
            merge_message(&repo, name, &dest)?
        }
    };
    let log = opts
        .log
        .unwrap_or_else(|| match config.get("merge", None, "log") {
            None => 0,
            Some(v) => v.parse().unwrap_or(if is_false(v) { 0 } else { MERGE_LOG }),
        });
    if log > 0
        && let Some(head) = &head
    {
        message.extend_from_slice(&merge_log(&repo, name, head, &their, log)?);
    }

    // Only needed where conflicts show the ancestor.
    let ancestor = match (&head, config.get("merge", None, "conflictstyle")) {
        (Some(head), Some(style)) if style != "merge" => {
            puregit::walk::merge_base(repo.history(), head, &their)?.map(|id| abbrev(&repo, &id))
        }
        _ => None,
    };
    let options = MergeOptions::new(name.as_bytes())
        .with_fast_forward(fast_forward)
        .with_commit(opts.commit && !message.is_empty())
        .with_allow_unrelated(opts.allow_unrelated)
        .with_explicit_message(have_message)
        .with_ancestor_name(ancestor.as_deref().map(str::as_bytes));
    let (author, committer) = match (ident(&repo, "COMMITTER"), ident(&repo, "AUTHOR")) {
        (Ok(committer), Ok(author)) => (author, committer),
        (Err(e), _) | (_, Err(e)) => {
            // That is no obstacle as long as no commit is to be made.
            let odb = repo.history();
            let moves_only = match &head {
                None => true,
                Some(head) => {
                    fast_forward == FastForward::Only
                        || puregit::walk::is_ancestor(odb, &their, head)?
                        || (fast_forward == FastForward::Allowed
                            && puregit::walk::is_ancestor(odb, head, &their)?)
                }
            };
            if !moves_only {
                return Err(e);
            }
            let who = repo.reflog_identity()?;
            (who.clone(), who)
        }
    };
    let report = repo.start_merge(&their, author, committer, &message, &options);
    let report = match report {
        Err(puregit::Error::WouldOverwrite(o)) => {
            return Err(merge_refused(&repo, &their, &o, opts.quiet)?);
        }
        other => other?,
    };

    if let Some(needed) = report.rename_limit_needed {
        emit_err(
            format!(
                "warning: exhaustive rename detection was skipped due to too many files.\n\
                 warning: you may want to set your merge.renamelimit variable to at least \
                 {needed} and retry the command.\n"
            )
            .as_bytes(),
        );
    }
    let mut out = Vec::new();
    for line in &report.messages {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    let new = match report.status {
        MergeStatus::AlreadyUpToDate => {
            if !opts.quiet {
                println!("Already up to date.");
            }
            return Ok(());
        }
        MergeStatus::NotFastForward => {
            if advice(&repo, "diverging")? {
                emit_err(
                    b"hint: Diverging branches can't be fast-forwarded, you need to either:\n\
                      hint:\n\
                      hint: \tgit merge --no-ff\n\
                      hint:\n\
                      hint: or:\n\
                      hint:\n\
                      hint: \tgit rebase\n\
                      hint:\n\
                      hint: Disable this message with \"git config set advice.diverging false\"\n",
                );
            }
            return Err("Not possible to fast-forward, aborting.".into());
        }
        MergeStatus::Unrelated => return Err("refusing to merge unrelated histories".into()),
        MergeStatus::Uncommitted => {
            if opts.commit {
                emit(&out);
                return Err(Fail::Code(
                    1,
                    "error: Empty commit message.\n\
                     Not committing merge; use 'git commit' to complete the merge."
                        .into(),
                ));
            }
            emit(&out);
            eprintln!("Automatic merge went well; stopped before committing as requested");
            return Ok(());
        }
        MergeStatus::FastForward(id) => {
            if let Some(head) = head.as_ref().filter(|_| !opts.quiet) {
                out.extend_from_slice(
                    format!("Updating {}..{}\n", abbrev(&repo, head), abbrev(&repo, &id))
                        .as_bytes(),
                );
                out.extend_from_slice(match have_message {
                    true => b"Fast-forward (no commit created; -m option ignored)\n",
                    false => b"Fast-forward\n",
                });
            }
            id
        }
        MergeStatus::Merged(id) => {
            if !opts.quiet {
                out.extend_from_slice(b"Merge made by the 'ort' strategy.\n");
            }
            id
        }
        _ => {
            out.extend_from_slice(
                b"Automatic merge failed; fix conflicts and then commit the result.\n",
            );
            emit(&out);
            return Err(Fail::Code(1, String::new()));
        }
    };
    let Some(head) = head.filter(|_| !opts.quiet) else {
        emit(&out);
        return Ok(());
    };
    let stat = opts.stat.unwrap_or_else(|| {
        let configured = config.get("merge", None, "stat");
        let configured = configured.or_else(|| config.get("merge", None, "diffstat"));
        configured.is_none_or(|v| !is_false(v))
    });
    if stat {
        let trees = [
            read_commit(&repo, &head)?.tree,
            read_commit(&repo, &new)?.tree,
        ];
        let formats = Formats {
            stat: true,
            summary: true,
            ..Formats::NONE
        };
        out.extend(tree_stat(&repo, Some(&trees[0]), &trees[1], formats)?);
    }
    emit(&out);
    Ok(())
}

/// What the argument `name` of a merge refers to, as git words it.
enum MergeSource<'a> {
    /// A branch, and whether some of its latest commits are left out
    /// (`branch~2`).
    Branch(&'a str, bool),
    Tag,
    Remote,
    Commit,
}

fn merge_source<'a>(repo: &Repository, name: &'a str) -> MergeSource<'a> {
    let kind = |name: &str| dwim_ref_name(repo, name);
    match kind(name) {
        Some(full) if full.starts_with("refs/heads/") => return MergeSource::Branch(name, false),
        Some(full) if full.starts_with("refs/tags/") => return MergeSource::Tag,
        Some(full) if full.starts_with("refs/remotes/") => return MergeSource::Remote,
        _ => {}
    }
    // `branch^^` and `branch~<n>` are still that branch.
    let plain = name.trim_end_matches('^');
    let (plain, early) = match name.rsplit_once('~') {
        _ if plain != name => (plain, true),
        Some((plain, n)) if n.bytes().all(|b| b.is_ascii_digit()) => {
            (plain, n.is_empty() || n.bytes().any(|b| b != b'0'))
        }
        _ => return MergeSource::Commit,
    };
    match dwim_ref_name(repo, plain) {
        Some(full) if full.starts_with("refs/heads/") => MergeSource::Branch(plain, early),
        _ => MergeSource::Commit,
    }
}

/// The message git writes for merging `name` into the branch `dest`.
fn merge_message(repo: &Repository, name: &str, dest: &str) -> Result<Vec<u8>, Fail> {
    let mut tag_message = None;
    let mut message = match merge_source(repo, name) {
        MergeSource::Branch(name, false) => format!("Merge branch '{name}'"),
        MergeSource::Branch(name, true) => format!("Merge branch '{name}' (early part)"),
        MergeSource::Remote => format!("Merge remote-tracking branch '{name}'"),
        MergeSource::Commit => format!("Merge commit '{name}'"),
        MergeSource::Tag => {
            // An annotated tag's own message is worth keeping.
            if let Some((_, id)) = dwim_ref(repo, name)
                && let Object::Tag(tag) = repo.read_object(&id)?
            {
                tag_message = Some(clean_prepared(&tag.message, false));
            }
            format!("Merge tag '{name}'")
        }
    };
    if !merges_silently_into(repo, dest)? {
        message.push_str(&format!(" into {dest}"));
    }
    message.push('\n');
    let mut message = message.into_bytes();
    if let Some(text) = tag_message.filter(|t| !t.is_empty()) {
        message.push(b'\n');
        message.extend_from_slice(&text);
    }
    Ok(message)
}

/// Whether merges into `dest` go without saying so: that is so for the branches
/// `merge.suppressDest` matches, or without it the usual main branches.
fn merges_silently_into(repo: &Repository, dest: &str) -> Result<bool, Fail> {
    use puregit::pathspec::Pathspec;
    let config = repo.effective_config()?;
    let set = config.get_all("merge", None, "suppressdest");
    if set.is_empty() {
        return Ok(["main", "master"].contains(&dest));
    }
    // An empty value discards those before it.
    let from = set
        .iter()
        .rposition(|v| v.is_empty())
        .map_or(0, |at| at + 1);
    Ok(set[from..].iter().any(|pattern| {
        *pattern == dest
            || (pattern.contains(['*', '?', '['])
                && Pathspec::parse(b"", [pattern.as_bytes()])
                    .is_ok_and(|p| p.matches(dest.as_bytes())))
    }))
}

/// The list of commits being merged that `--log` adds to the message: the
/// subjects of up to `limit`, newest first, merges left out.
fn merge_log(
    repo: &Repository,
    name: &str,
    head: &ObjectId,
    their: &ObjectId,
    limit: usize,
) -> Result<Vec<u8>, Fail> {
    let known: BTreeSet<ObjectId> = walk_by_date(repo, &[*head])?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let subjects: Vec<String> = walk_by_date(repo, &[*their])?
        .into_iter()
        .filter(|(id, c)| c.parents.len() < 2 && !known.contains(id))
        .map(|(_, c)| subject_of(&c.message))
        .collect();
    if subjects.is_empty() {
        return Ok(Vec::new());
    }
    let what = match merge_source(repo, name) {
        MergeSource::Branch(name, true) => format!("'{name}' (early part)"),
        MergeSource::Branch(..) | MergeSource::Remote => name.to_string(),
        MergeSource::Tag => format!("tag '{name}'"),
        MergeSource::Commit => format!("commit '{name}'"),
    };
    let mut out = format!("\n* {what}:");
    if subjects.len() > limit {
        out.push_str(&format!(" ({} commits)", subjects.len()));
    }
    out.push('\n');
    for s in subjects.iter().take(limit) {
        out.push_str(&format!("  {s}\n"));
    }
    if subjects.len() > limit {
        out.push_str("  ...\n");
    }
    Ok(out.into_bytes())
}

/// Reports a refused merge in git's words. A fast-forward fails like a checkout
/// (exit 1); a true merge fails as a failed merge strategy (exit 2).
fn merge_refused(
    repo: &Repository,
    their: &ObjectId,
    o: &Overwrites,
    quiet: bool,
) -> Result<Fail, Fail> {
    const FAILED: &str = "Merge with strategy ort failed.";
    let Ok(ours) = repo.head_id() else {
        // Into an unborn branch: git stops at the first path.
        let staged = o.local_changes.first().map(|p| {
            [
                b"error: Entry '",
                &p[..],
                b"' would be overwritten by merge. Cannot merge.\n",
            ]
            .concat()
        });
        let untracked = o.paths().next().unwrap_or_default();
        emit_err(&staged.unwrap_or_else(|| untracked_in_the_way(untracked)));
        return Ok(Fail::Fatal("read-tree failed".into()));
    };
    if !o.staged.is_empty() {
        // Before a true merge git saves the state as a stash, which it cannot
        // do with an intent-to-add entry.
        let pending = repo.index().ok().and_then(|i| {
            i.entries
                .into_iter()
                .find(|e| e.extended_flags & puregit::index::EXT_INTENT_TO_ADD != 0)
        });
        let mut msg = b"error: ".to_vec();
        if let Some(e) = pending {
            msg.extend_from_slice(b"Entry '");
            msg.extend_from_slice(&e.path);
            msg.extend_from_slice(
                b"' not uptodate. Cannot merge.\nCannot save the current worktree state\n",
            );
            emit_err(&msg);
            return Ok(Fail::Fatal("stash failed".into()));
        }
        msg.extend_from_slice(
            b"Your local changes to the following files would be overwritten by merge:\n ",
        );
        for p in &o.staged {
            msg.push(b' ');
            msg.extend_from_slice(p);
        }
        msg.push(b'\n');
        emit_err(&msg);
        return Ok(Fail::Code(2, FAILED.into()));
    }
    let report = overwrite_report(repo, o, "merge", "merge");
    if puregit::walk::is_ancestor(repo.history(), &ours, their)? {
        if !quiet {
            println!("Updating {}..{}", abbrev(repo, &ours), abbrev(repo, their));
        }
        emit_err(&report);
        return Ok(Fail::Code(1, String::new()));
    }
    emit_err(&report);
    Ok(Fail::Code(2, FAILED.into()))
}

fn cmd_merge_base(args: &[String]) -> CmdResult {
    const SYN: &str = "merge-base [-a | --all] <commit> <commit>...\n   or: git merge-base --is-ancestor <commit> <commit>";
    let mut is_ancestor = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "--is-ancestor" => is_ancestor = true,
            s if s.starts_with('-') => return Err(unknown_option("merge-base", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    if positional.len() != 2 {
        return Err(usage("merge-base", SYN));
    }
    let repo = open_here()?;
    let resolve_c = |spec: &str| -> Result<ObjectId, Fail> {
        let id = resolve_object(&repo, spec)?;
        peel_to(&repo, id, ObjectType::Commit)
            .map_err(|_| Fail::Fatal(format!("Not a valid commit name {spec}")))
    };
    let a = resolve_c(&positional[0])?;
    let b = resolve_c(&positional[1])?;

    if is_ancestor {
        // `--is-ancestor <a> <b>`: exit 0 if a is an ancestor of b, else 1 —
        // no output, matching git.
        return if puregit::walk::is_ancestor(repo.history(), &a, &b)? {
            Ok(())
        } else {
            Err(Fail::Code(1, String::new()))
        };
    }

    match puregit::walk::merge_base(repo.history(), &a, &b)? {
        Some(base) => {
            println!("{base}");
            Ok(())
        }
        // git prints nothing and exits 1 when there is no common ancestor.
        None => Err(Fail::Code(1, String::new())),
    }
}

// ---------------------------------------------------------------------------
// LFS
// ---------------------------------------------------------------------------

fn cmd_lfs(args: &[String]) -> CmdResult {
    use puregit::lfs::Pointer;
    let sub = args.first().map(String::as_str).unwrap_or("");
    let repo = open_here()?;
    match sub {
        "track" => {
            let pattern = args.get(1).ok_or("lfs track: missing <pattern>")?;
            repo.lfs_track(pattern)?;
            println!("Tracking \"{pattern}\"");
            Ok(())
        }
        "ls-files" => {
            let index = repo.index()?;
            for entry in &index.entries {
                if entry.stage != 0 {
                    continue;
                }
                if let Ok((_, blob)) = repo.objects().read(&entry.id)
                    && let Ok(ptr) = Pointer::parse(&blob)
                {
                    println!(
                        "{} * {}",
                        &ptr.oid[..10],
                        String::from_utf8_lossy(&entry.path)
                    );
                }
            }
            Ok(())
        }
        "pull" => cmd_lfs_pull(&repo),
        other => Err(format!("lfs: unknown subcommand '{other}' (try track|ls-files|pull)").into()),
    }
}

#[cfg(feature = "http")]
fn cmd_lfs_pull(repo: &Repository) -> CmdResult {
    use puregit::lfs::batch::Operation;
    use puregit::lfs::transfer::LfsClient;

    let url = repo
        .effective_config()?
        .get("remote", Some("origin"), "url")
        .map(String::from)
        .ok_or("lfs pull: no remote.origin.url configured")?;
    let client = LfsClient::new(LfsClient::endpoint_from_remote(&url));

    let n = repo.lfs_smudge_worktree(|p| {
        let results = client.batch(Operation::Download, std::slice::from_ref(p))?;
        let action = results
            .first()
            .and_then(|r| r.download.as_ref())
            .ok_or_else(|| puregit::Error::Protocol("lfs pull: no download action".into()))?;
        client.download(p, action)
    })?;
    println!("Downloaded {n} LFS object(s).");
    Ok(())
}

#[cfg(not(feature = "http"))]
fn cmd_lfs_pull(_repo: &Repository) -> CmdResult {
    Err("lfs pull: this build lacks the `http` feature".into())
}

// ---------------------------------------------------------------------------
// Maintenance: gc / fsck / prune / commit-graph / multi-pack-index / worktree
// ---------------------------------------------------------------------------

/// `fsck` — verify object connectivity and integrity. Prints each missing or
/// malformed object and each dangling loose object (`dangling <type> <id>`,
/// as git does), and exits non-zero if any integrity problem (not merely
/// dangling) was found.
fn cmd_fsck(args: &[String]) -> CmdResult {
    let mut dangling = true;
    for arg in args {
        match arg.as_str() {
            "--no-dangling" => dangling = false,
            "--dangling" => dangling = true,
            "--no-progress" | "--full" => {}
            s => return Err(unknown_option("fsck", s, "[--no-dangling]")),
        }
    }
    let repo = open_here()?;
    let report = puregit::fsck::fsck(&repo)?;

    let mut out = String::new();
    for p in &report.problems {
        match &p.referenced_by {
            Some(parent) => out.push_str(&format!(
                "{} ({}, referenced by {parent})\n",
                p.message, p.id
            )),
            None => out.push_str(&format!("{} ({})\n", p.message, p.id)),
        }
    }
    for id in report.dangling.iter().filter(|_| dangling) {
        let ty = repo
            .objects()
            .read(id)
            .map(|(t, _)| t.as_str())
            .unwrap_or("object");
        out.push_str(&format!("dangling {ty} {id}\n"));
    }
    emit(out.as_bytes());
    if report.is_ok() {
        Ok(())
    } else {
        Err(Fail::Code(
            2,
            format!(
                "error: {} integrity problem(s) found",
                report.problems.len()
            ),
        ))
    }
}

/// `commit-graph write|verify` — write the `objects/info/commit-graph` cache
/// (covering all commits reachable from refs/HEAD) or parse-and-verify it.
fn cmd_commit_graph(args: &[String]) -> CmdResult {
    let sub = args.first().map(String::as_str).unwrap_or("write");
    let repo = open_here()?;
    match sub {
        "write" => {
            let n = repo.write_commit_graph()?;
            eprintln!("commit-graph: wrote {n} commit(s)");
            Ok(())
        }
        "verify" => {
            let path = repo.git_path("objects/info/commit-graph");
            let data = std::fs::read(&path).map_err(|e| format!("reading commit-graph: {e}"))?;
            let g = puregit::commit_graph::CommitGraph::parse(repo.algo(), &data)?;
            eprintln!("commit-graph: OK, {} commit(s)", g.len());
            Ok(())
        }
        other => Err(format!("commit-graph: unknown subcommand '{other}'").into()),
    }
}

/// `multi-pack-index write|verify` — write `objects/pack/multi-pack-index`
/// covering every `.idx`, or parse-and-verify it.
fn cmd_multi_pack_index(args: &[String]) -> CmdResult {
    let sub = args.first().map(String::as_str).unwrap_or("write");
    let repo = open_here()?;
    match sub {
        "write" => {
            let n = repo.write_multi_pack_index()?;
            eprintln!("multi-pack-index: wrote an index over {n} pack(s)");
            Ok(())
        }
        "verify" => {
            let path = repo.git_path("objects/pack/multi-pack-index");
            let data =
                std::fs::read(&path).map_err(|e| format!("reading multi-pack-index: {e}"))?;
            let m = puregit::multi_pack_index::MultiPackIndex::parse(repo.algo(), &data)?;
            eprintln!(
                "multi-pack-index: OK, {} object(s) over {} pack(s)",
                m.len(),
                m.pack_names().len()
            );
            Ok(())
        }
        other => Err(format!("multi-pack-index: unknown subcommand '{other}'").into()),
    }
}

const WORKTREE_ADD_SYN: &str = "add [-f] [--detach] [--checkout] [--lock [--reason <string>]]\n                        [(-b | -B) <new-branch>] <path> [<commit-ish>]";

/// `worktree add|list|lock|prune|remove|unlock` — manages linked worktrees.
fn cmd_worktree(args: &[String]) -> CmdResult {
    let usages = || {
        [
            WORKTREE_ADD_SYN,
            "list [-v | --porcelain [-z]]",
            "lock [--reason <string>] <worktree>",
            "prune [-n] [-v] [--expire <expire>]",
            "remove [-f] <worktree>",
            "unlock <worktree>",
        ]
        .join("\n   or: git worktree ")
    };
    let Some(sub) = args.first() else {
        let usages = usages();
        return Err(Fail::Usage(format!(
            "error: need a subcommand\nusage: git worktree {usages}"
        )));
    };
    let rest = &args[1..];
    match sub.as_str() {
        "add" => worktree_add(rest),
        "list" => worktree_list(rest),
        "lock" => worktree_lock(rest),
        "prune" => worktree_prune(rest),
        "remove" => worktree_remove(rest),
        "unlock" => {
            let [arg] = rest else {
                return Err(usage("worktree", "unlock <worktree>"));
            };
            let repo = open_here()?;
            let worktree = the_worktree(&repo, arg)?;
            // Named in messages as it was given.
            if worktree.name.is_some() && worktree.locked.is_none() {
                return Err(format!("'{arg}' is not locked").into());
            }
            repo.unlock_worktree(&worktree).map_err(plain)
        }
        "move" | "repair" => Err(format!("worktree {sub} is not supported").into()),
        _ => Err(Fail::Usage(format!(
            "error: unknown subcommand: `{sub}'\nusage: git worktree {}",
            usages()
        ))),
    }
}

/// The worktree that `arg` names on the command line.
fn the_worktree(repo: &Repository, arg: &str) -> Result<Worktree, Fail> {
    repo.find_worktree(Path::new(arg))?
        .ok_or_else(|| format!("'{arg}' is not a working tree").into())
}

/// `worktree add <path> [<commit-ish>]` — checks out a branch or commit in a new
/// linked worktree. Without either, a branch named after the directory is
/// checked out, and created first if there is none.
fn worktree_add(args: &[String]) -> CmdResult {
    let bad_usage = || usage("worktree", WORKTREE_ADD_SYN);
    let (mut quiet, mut detach, mut lock) = (false, false, false);
    let mut checkout = true;
    let mut force = 0u8;
    // The branch to create, and whether it may exist already (`-B`).
    let mut create: Option<(String, bool)> = None;
    let mut reason = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-f" | "--force" => force = force.saturating_add(1),
            "-q" | "--quiet" => quiet = true,
            "-d" | "--detach" => detach = true,
            "--checkout" => checkout = true,
            "--no-checkout" => checkout = false,
            "--lock" => lock = true,
            "-b" | "-B" => {
                let name = args.next().ok_or_else(|| {
                    Fail::Usage(format!("error: switch `{}' requires a value", &a[1..]))
                })?;
                if create.is_some() {
                    detach = true; // refused below
                }
                create = Some((name.clone(), a == "-B"));
            }
            "--reason" => reason = Some(args.next().ok_or_else(bad_usage)?.clone()),
            s if s.starts_with("--reason=") => reason = Some(s["--reason=".len()..].into()),
            "--" => positional.extend(args.by_ref().map(String::as_str)),
            s if s.starts_with('-') && s.len() > 1 => {
                return Err(unknown_option("worktree", s, WORKTREE_ADD_SYN));
            }
            s => positional.push(s),
        }
    }
    if detach && create.is_some() {
        return Err("options '-b', '-B', and '--detach' cannot be used together".into());
    }
    if reason.is_some() && !lock {
        return Err("the option '--reason' requires '--lock'".into());
    }
    let (path, commit_ish) = match positional[..] {
        [path] => (path, None),
        [path, commit_ish] => (path, Some(commit_ish)),
        _ => return Err(bad_usage()),
    };

    let repo = open_here()?;
    let exists = |name: &str| repo.refs().lookup(&format!("refs/heads/{name}")).is_ok();
    // The branch to check out, if it is one.
    let mut branch = create.as_ref().map(|(name, _)| name.clone());
    let mut new = create.is_some();
    if !detach && branch.is_none() {
        match commit_ish {
            Some(name) => branch = exists(name).then(|| name.to_string()),
            None => {
                let trimmed = path.trim_end_matches(std::path::is_separator);
                let name = trimmed.rsplit(std::path::is_separator).next();
                let name = name.unwrap_or_default().to_string();
                new = !exists(&name);
                branch = Some(name);
            }
        }
    }
    let start = commit_ish.unwrap_or("HEAD");
    let commit = resolve_commit(&repo, start)
        .map_err(|_| Fail::Fatal(format!("invalid reference: {start}")))?;

    let full = branch.as_ref().map(|name| format!("refs/heads/{name}"));
    let user = match &full {
        Some(full) => (repo.worktree_list()?.into_iter()).find(|w| w.uses(full)),
        None => None,
    };
    let may_exist = create.as_ref().is_some_and(|(_, reset)| *reset);
    let used = |name: &str, user: &Worktree| -> Fail {
        let at = worktree_name(user);
        format!("'{name}' is already used by worktree at '{at}'").into()
    };
    if may_exist
        && force == 0
        && let (Some(name), Some(user)) = (&branch, &user)
    {
        return Err(used(name, user));
    }
    let old = full
        .as_ref()
        .and_then(|full| repo.refs().resolve(full).ok());
    if !quiet {
        eprintln!(
            "Preparing worktree ({})",
            match (&branch, &old) {
                (Some(name), Some(old)) if may_exist => {
                    format!("resetting branch '{name}'; was at {}", abbrev(&repo, old))
                }
                (Some(name), _) if new => format!("new branch '{name}'"),
                (Some(name), _) => format!("checking out '{name}'"),
                (None, _) => format!("detached HEAD {}", abbrev(&repo, &commit)),
            }
        );
    }

    let mut undo = None;
    if let (Some(name), Some(full), true) = (&branch, &full, new) {
        // Git has another process of its own create the branch, which is
        // where this exit code is from.
        if !puregit::refs::is_valid_ref_name(full) || name.starts_with('-') {
            let message = format!("fatal: '{name}' is not a valid branch name");
            return Err(Fail::Code(255, message));
        }
        if exists(name) && !may_exist {
            let message = format!("fatal: a branch named '{name}' already exists");
            return Err(Fail::Code(255, message));
        }
        match &old {
            Some(old) => reset_branch(&repo, full, old, &commit, start)?,
            None => repo.create_branch(name, Some(commit))?,
        }
        undo = Some((full.clone(), old));
    }
    let head = match full {
        Some(full) => WorktreeHead::Branch(full),
        None => WorktreeHead::Detached(commit),
    };
    let mut worktree = NewWorktree::new(path, head);
    worktree.checkout = checkout;
    worktree.force = force;
    worktree.lock = lock.then(|| reason.unwrap_or_default());
    let made = match repo.create_worktree(&worktree) {
        Ok(made) => made,
        Err(e) => {
            // The branch was made for this alone.
            match undo {
                Some((full, None)) => {
                    let _ = repo.refs().delete(&full);
                    let _ = std::fs::remove_file(repo.reflog_path(&full));
                }
                Some((full, Some(old))) => {
                    let _ = reset_branch(&repo, &full, &commit, &old, &old.to_hex());
                }
                None => {}
            }
            return Err(plain(e));
        }
    };
    if !quiet && checkout {
        println!("HEAD is now at {}", one_line(&made, &made.head_id()?));
    }
    Ok(())
}

/// `worktree list [-v | --porcelain [-z]]` — the main worktree, then the linked
/// ones, each with what it has checked out.
fn worktree_list(args: &[String]) -> CmdResult {
    const SYN: &str = "list [-v | --porcelain [-z]]";
    let (mut verbose, mut porcelain, mut nul) = (false, false, false);
    for a in args {
        match a.as_str() {
            "-v" | "--verbose" => verbose = true,
            "--porcelain" => porcelain = true,
            "-z" => nul = true,
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, SYN)),
            _ => return Err(usage("worktree", SYN)),
        }
    }
    if verbose && porcelain {
        return Err("options '--verbose' and '--porcelain' cannot be used together".into());
    }
    if nul && !porcelain {
        return Err("the option '-z' requires '--porcelain'".into());
    }
    let repo = open_here()?;
    let list = repo.worktree_list()?;
    let null = ObjectId::zero(repo.algo());
    let mut out = String::new();
    if porcelain {
        let end = if nul { '\0' } else { '\n' };
        for w in &list {
            let mut line = |text: String| {
                out.push_str(&text);
                out.push(end);
            };
            line(format!("worktree {}", worktree_name(w)));
            if w.bare {
                line("bare".into());
            } else {
                line(format!("HEAD {}", w.head.unwrap_or(null)));
                match &w.branch {
                    Some(branch) => line(format!("branch {branch}")),
                    None => line("detached".into()),
                }
            }
            for (what, reason) in [("locked", &w.locked), ("prunable", &w.prunable)] {
                match reason.as_deref() {
                    None => {}
                    Some("") => line(what.into()),
                    Some(reason) if nul => line(format!("{what} {reason}")),
                    Some(reason) => line(format!("{what} {}", quote_path(reason.as_bytes()))),
                }
            }
            line(String::new());
        }
        emit(out.as_bytes());
        return Ok(());
    }

    let paths: Vec<String> = (list.iter())
        .map(|w| quote_path(&path_bytes(&w.path)))
        .collect();
    let width = paths.iter().map(|p| p.chars().count()).max().unwrap_or(0);
    let ids: Vec<String> = (list.iter())
        .map(|w| match &w.head {
            Some(id) => abbrev(&repo, id),
            None => null.to_hex()[..7].to_string(),
        })
        .collect();
    let id_width = ids.iter().map(String::len).max().unwrap_or(0);
    for ((w, path), id) in list.iter().zip(&paths).zip(&ids) {
        out.push_str(&format!("{path:<width$} "));
        out.push_str(&match (&w.branch, w.bare) {
            (_, true) => "(bare)".to_string(),
            (Some(branch), _) => format!("{id:<id_width$} [{}]", shorten_ref(branch)),
            (None, _) => format!("{id:<id_width$} (detached HEAD)"),
        });
        for (what, reason) in [("locked", &w.locked), ("prunable", &w.prunable)] {
            match reason.as_deref() {
                None => {}
                Some(reason) if verbose && !reason.is_empty() => {
                    out.push_str(&format!("\n\t{what}: {reason}"));
                }
                Some(_) => out.push_str(&format!(" {what}")),
            }
        }
        out.push('\n');
    }
    emit(out.as_bytes());
    Ok(())
}

/// `worktree lock [--reason <string>] <worktree>` — protects a linked worktree
/// from being removed or pruned, say while the disk it is on is not there.
fn worktree_lock(args: &[String]) -> CmdResult {
    const SYN: &str = "lock [--reason <string>] <worktree>";
    let mut reason = String::new();
    let mut positional = Vec::new();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--reason" => reason = args.next().ok_or_else(|| usage("worktree", SYN))?.clone(),
            s if s.starts_with("--reason=") => reason = s["--reason=".len()..].to_string(),
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, SYN)),
            s => positional.push(s),
        }
    }
    let [arg] = positional[..] else {
        return Err(usage("worktree", SYN));
    };
    let repo = open_here()?;
    let worktree = the_worktree(&repo, arg)?;
    if worktree.name.is_some()
        && let Some(old) = &worktree.locked
    {
        return Err(match old.as_str() {
            "" => format!("'{arg}' is already locked"),
            _ => format!("'{arg}' is already locked, reason: {old}"),
        }
        .into());
    }
    repo.lock_worktree(&worktree, &reason).map_err(plain)
}

/// `worktree remove [-f] <worktree>` — deletes a linked worktree and its files.
fn worktree_remove(args: &[String]) -> CmdResult {
    const SYN: &str = "remove [-f] <worktree>";
    let mut force = 0u8;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "-f" | "--force" => force = force.saturating_add(1),
            "-ff" => force = 2,
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, SYN)),
            s => positional.push(s),
        }
    }
    let [arg] = positional[..] else {
        return Err(usage("worktree", SYN));
    };
    let repo = open_here()?;
    let mut worktree = the_worktree(&repo, arg)?;
    let result = repo.remove_worktree(&worktree, force);
    result.map_err(|e| match plain(e) {
        // Git names it in its messages as it was given.
        Fail::Fatal(m) => {
            let path = std::mem::take(&mut worktree.path);
            let ours = format!("'{}'", path.display());
            Fail::Fatal(match m.strip_prefix(&ours) {
                Some(rest) => format!("'{arg}'{rest}"),
                None => m,
            })
        }
        other => other,
    })
}

/// `worktree prune [-n] [-v] [--expire <time>]` — cleans up after worktrees whose
/// files were deleted.
fn worktree_prune(args: &[String]) -> CmdResult {
    const SYN: &str = "prune [-n] [-v] [--expire <expire>]";
    let (mut dry_run, mut verbose) = (false, false);
    let mut expire = None;
    let mut args = args.iter();
    while let Some(a) = args.next() {
        let time = match a.as_str() {
            "-n" | "--dry-run" => {
                dry_run = true;
                continue;
            }
            "-v" | "--verbose" => {
                verbose = true;
                continue;
            }
            "--expire" => args.next().ok_or_else(|| usage("worktree", SYN))?.as_str(),
            s if s.starts_with("--expire=") => &s["--expire=".len()..],
            s if s.starts_with('-') => return Err(unknown_option("worktree", s, SYN)),
            _ => return Err(usage("worktree", SYN)),
        };
        expire = Some(match time {
            "now" | "all" => None,
            "never" => return Ok(()),
            // In seconds since 1970; no other form is understood.
            _ => {
                let seconds: u32 = (time.strip_prefix('@').unwrap_or(time).parse())
                    .map_err(|_| format!("malformed expiration date '{time}'"))?;
                let since = std::time::Duration::from_secs(seconds.into());
                Some(std::time::SystemTime::UNIX_EPOCH + since)
            }
        });
    }
    let repo = open_here()?;
    let pruned = repo.prune_worktrees(expire.flatten(), dry_run)?;
    if dry_run || verbose {
        for (name, why) in pruned {
            eprintln!("Removing worktrees/{name}: {why}");
        }
    }
    Ok(())
}

/// `verify-pack <packfile>` — validate a pack against its `.idx`. The index path
/// is derived by swapping the `.pack` suffix for `.idx`. Runs in a repository so
/// bases of a thin pack can be resolved from the object store.
fn cmd_verify_pack(args: &[String]) -> CmdResult {
    let pack_path = args
        .first()
        .ok_or_else(|| usage("verify-pack", "<pack>.idx..."))?;
    let pack_path = match pack_path.strip_suffix(".idx") {
        Some(stem) => format!("{stem}.pack"),
        None => pack_path.clone(),
    };
    let idx_path = match pack_path.strip_suffix(".pack") {
        Some(stem) => format!("{stem}.idx"),
        None => format!("{pack_path}.idx"),
    };
    let pack = std::fs::read(&pack_path).map_err(|e| format!("reading {pack_path}: {e}"))?;
    let idx = std::fs::read(&idx_path).map_err(|e| format!("reading {idx_path}: {e}"))?;

    let repo = open_here()?;
    let resolver = |id: &ObjectId| repo.objects().read(id);
    let v = puregit::pack::verify_pack(&pack, &idx, repo.algo(), &resolver)?;

    for p in &v.problems {
        println!("{p}");
    }
    if v.is_ok() {
        eprintln!("verify-pack: {} object(s) ok", v.objects);
        Ok(())
    } else {
        Err(format!("{} problem(s) found", v.problems.len()).into())
    }
}

/// `unpack-objects [-q] [<pack>]` — explode a packfile into loose objects. Like
/// git, the pack is read from stdin; a path argument is accepted as a
/// convenience.
fn cmd_unpack_objects(args: &[String]) -> CmdResult {
    let mut quiet = false;
    let mut path = None;
    for a in args {
        match a.as_str() {
            "-q" => quiet = true,
            "-n" | "--strict" => {}
            s if s.starts_with('-') => {
                return Err(usage("unpack-objects", "[-n] [-q] [-r] [--strict]"));
            }
            s => path = Some(s.to_string()),
        }
    }
    let pack = match &path {
        Some(p) => std::fs::read(p).map_err(|e| format!("reading {p}: {e}"))?,
        None => {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf)?;
            buf
        }
    };
    let repo = open_here()?;
    let ids = repo.ingest_pack(&pack)?;
    if !quiet {
        eprintln!("Unpacking objects: 100% ({0}/{0}), done.", ids.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roff_escapes_backslashes_and_leading_control() {
        assert_eq!(roff_escape("a\\b"), "a\\\\b");
        // A line starting with a roff control char is neutralised with \&.
        assert_eq!(roff_escape(".hidden"), "\\&.hidden");
        assert_eq!(roff_escape("'quote"), "\\&'quote");
        assert_eq!(roff_escape("plain"), "plain");
    }

    #[test]
    fn manpage_has_required_roff_sections() {
        let man = manpage();
        assert!(man.starts_with(".TH PUREGIT 1 "));
        for section in [
            ".SH NAME",
            ".SH SYNOPSIS",
            ".SH DESCRIPTION",
            ".SH COMMANDS",
            ".SH EXIT STATUS",
        ] {
            assert!(man.contains(section), "man page missing {section}");
        }
        // The command table is derived from USAGE, so a known command appears.
        assert!(man.contains(".B init"));
        // Exit-status parity is documented.
        assert!(man.contains(".B 128"));
        assert!(man.contains(".B 129"));
    }

    #[test]
    fn dates_in_their_zone() {
        let mut sig = Signature {
            name: vec![],
            email: vec![],
            time: 1_700_000_000,
            tz: b"+0000".to_vec(),
        };
        assert_eq!(fmt_date(&sig), "Tue Nov 14 22:13:20 2023 +0000");
        assert_eq!(fmt_date_iso(&sig), "2023-11-14 22:13:20 +0000");
        sig.tz = b"-0330".to_vec();
        assert_eq!(fmt_date(&sig), "Tue Nov 14 18:43:20 2023 -0330");
        sig.tz = b"+0900".to_vec();
        assert_eq!(fmt_date_iso(&sig), "2023-11-15 07:13:20 +0900");
    }

    #[test]
    fn quoting_matches_git() {
        assert_eq!(quote_path(b"plain name.txt"), "plain name.txt");
        assert_eq!(quote_path("caf\u{e9}".as_bytes()), "\"caf\\303\\251\"");
        assert_eq!(quote_path(b"a\"b\\c\td"), "\"a\\\"b\\\\c\\td\"");
    }

    #[test]
    fn message_cleanup() {
        assert_eq!(
            clean_message(&["subject".into(), "body  ".into()]),
            b"subject\n\nbody\n"
        );
        assert_eq!(clean_message(&["\n\nx\n\n\n".into()]), b"x\n");
    }
}
