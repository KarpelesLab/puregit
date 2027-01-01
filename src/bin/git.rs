//! `git` — a thin command-line front end over the puregit library.
//!
//! This wires the plumbing/porcelain commands to the crate's public API so the
//! engine can be exercised end to end. Output formats, exit codes and the
//! wording of common errors follow real git (`tests/interop_cli*.rs` compares
//! the two side by side); unimplemented options are rejected as usage errors
//! rather than silently ignored.

mod add;
mod alias;
mod am;
mod apply;
mod archive;
mod bisect;
mod blame;
mod branch;
mod bundle;
mod cat_file;
mod check_attr;
mod check_ignore;
mod checkout;
mod cherry;
mod clean;
mod clone;
mod color;
mod commit;
mod commit_graph;
mod commit_tree;
mod completion;
mod config;
mod credential;
mod diff;
mod diff_driver;
mod diff_tree;
mod difftool;
mod editor;
mod external;
mod fast;
mod fetch;
mod filters;
mod format_patch;
mod fsck;
mod global;
mod grep;
mod hash_object;
mod help;
mod hooks;
mod info;
mod init;
mod interactive;
mod lfs;
mod log;
mod ls_files;
mod ls_tree;
mod mail;
mod mailmap;
mod maintenance;
mod merge;
mod merge_base;
mod merge_driver;
mod merge_file;
mod merge_tree;
mod mergetool;
mod mktree;
mod multi_pack_index;
mod mv;
mod names;
mod network;
mod notes;
mod packs;
mod push;
mod range_diff;
mod read_tree;
mod rebase;
mod ref_commands;
mod reflog;
mod remote;
mod replace;
mod replay;
mod rerere;
mod reset;
mod restore;
mod rev_parse;
mod rm;
mod search;
#[cfg(feature = "server")]
mod serve;
mod shortlog;
mod show;
mod signing;
mod sparse;
mod stash;
mod status;
mod submodule;
mod switch;
mod tag;
mod trailers;
mod unpack_objects;
mod update_index;
mod verify_pack;
mod word_diff;
mod worktree;
mod write_tree;

use add::{Tracked, cmd_add, is_trackable, tracked_changes};
use branch::cmd_branch;
use cat_file::cmd_cat_file;
use check_ignore::cmd_check_ignore;
use checkout::cmd_checkout;
use clone::cmd_clone;
use commit::{clean_prepared, cmd_commit, tree_stat, unresolved};
use commit_graph::cmd_commit_graph;
use commit_tree::cmd_commit_tree;
use completion::cmd_completion;
use config::cmd_config;
use diff::cmd_diff;
use diff_tree::cmd_diff_tree;
use fsck::cmd_fsck;
use hash_object::cmd_hash_object;
use help::cmd_help;
#[cfg(test)]
use help::{manpage, roff_escape};
use init::cmd_init;
use lfs::cmd_lfs;
use log::cmd_log;
use ls_files::cmd_ls_files;
use ls_tree::cmd_ls_tree;
use merge::cmd_merge;
use merge_base::cmd_merge_base;
use mktree::cmd_mktree;
use multi_pack_index::cmd_multi_pack_index;
use mv::cmd_mv;
use read_tree::cmd_read_tree;
use reflog::cmd_reflog;
use reset::{cmd_reset, reset_refused, untracked_in_the_way};
use rev_parse::cmd_rev_parse;
use rm::cmd_rm;
use show::cmd_show;
use status::{StatusConfig, cmd_status, rename_threshold, status_bool, upstream_ref};
use switch::cmd_switch;
use tag::cmd_tag;
use unpack_objects::cmd_unpack_objects;
use verify_pack::cmd_verify_pack;
use worktree::cmd_worktree;
use write_tree::cmd_write_tree;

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
    if let Err(e) = global::parse(&mut raw) {
        return finish(Err(e));
    }
    match alias::expand(&mut raw).and_then(|status| match status {
        Some(code) => Ok(Some(code)),
        None => global::page(&raw),
    }) {
        Ok(Some(code)) => return code,
        Ok(None) => (),
        Err(e) => return finish(Err(e)),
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
    if command == "add"
        && rest
            .iter()
            .take_while(|s| s.as_str() != "--")
            .any(|s| matches!(s.as_str(), "-i" | "--interactive"))
    {
        return finish(interactive::menu::run(&raw[1..]));
    }
    if matches!(command.as_str(), "add" | "reset" | "restore" | "checkout")
        && rest
            .iter()
            .take_while(|s| s.as_str() != "--")
            .any(|arg| matches!(arg.as_str(), "-p" | "--patch"))
    {
        return finish(interactive::run(command, &raw[1..]));
    }
    // The commands that take the names of files as they are.
    let by_name: Option<PathCommand> = match command.as_str() {
        "sparse-checkout" => Some(sparse::run),
        "restore" => Some(restore::restore),
        "checkout-index" => Some(restore::checkout_index),
        "checkout" if raw[1..].iter().any(|a| a == b"--") => Some(restore::checkout),
        "reset" if raw[1..].iter().any(|a| a == b"--") => Some(restore::reset),
        "add" => Some(cmd_add),
        "grep" => Some(grep::run),
        "commit" => Some(cmd_commit),
        "rm" => Some(cmd_rm),
        "mv" => Some(cmd_mv),
        "status" => Some(cmd_status),
        "clean" => Some(clean::run),
        "check-attr" => Some(check_attr::run),
        "check-ignore" => Some(cmd_check_ignore),
        "ls-files" => Some(cmd_ls_files),
        "update-index" => Some(update_index::run),
        "write-tree" => Some(cmd_write_tree),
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
        #[cfg(feature = "server")]
        "upload-pack" | "receive-pack" => serve::pack(command, rest),
        #[cfg(feature = "server")]
        "daemon" => serve::daemon(rest),
        #[cfg(feature = "server")]
        "http-backend" => serve::http_backend(rest),
        "init" => cmd_init(rest),
        "hook" => hooks::command(rest),
        "var" => info::var(rest),
        "count-objects" => info::count(rest),
        "bundle" => bundle::run(rest),
        "notes" => notes::run(rest),
        "bisect" => bisect::run(rest),
        "blame" => blame::run(rest, false),
        "annotate" => blame::run(rest, true),
        "am" => am::run(rest),
        "mailinfo" => mail::info(rest),
        "mailsplit" => mail::split(rest),
        "format-patch" => format_patch::run(rest),
        "apply" => apply::run(rest),
        "archive" => archive::run(rest),
        "get-tar-commit-id" => archive::tar_commit(rest),
        "interpret-trailers" => trailers::run(rest),
        "submodule" => submodule::run(rest),
        "credential" => credential::run(rest),
        "hash-object" => cmd_hash_object(rest),
        "cat-file" => cmd_cat_file(rest),
        "replace" => replace::run(rest),
        "rev-parse" => cmd_rev_parse(rest),
        "read-tree" => cmd_read_tree(rest),
        "mktree" => cmd_mktree(rest),
        "commit-tree" => cmd_commit_tree(rest),
        "log" => cmd_log(rest),
        "describe" => names::describe(rest),
        "cherry" => cherry::run(rest),
        "rerere" => rerere::run(rest),
        "range-diff" => range_diff::run(rest),
        "shortlog" => shortlog::command(rest),
        "check-mailmap" => mailmap::check(rest),
        "name-rev" => names::name_rev(rest),
        "rev-list" => log::rev_list(rest),
        "reflog" => cmd_reflog(rest),
        "show" => cmd_show(rest),
        "branch" => cmd_branch(rest),
        "check-ref-format" => ref_commands::check_format(rest),
        "symbolic-ref" => ref_commands::symbolic(rest),
        "show-ref" => ref_commands::show(rest),
        "update-ref" => ref_commands::update(rest),
        "for-each-ref" => ref_commands::each(rest),
        "remote" => remote::run(rest),
        "push" => push::run(rest),
        "fast-export" => fast::export_stream(rest),
        "fast-import" => fast::import_stream(rest),
        "fetch" => fetch::run(rest, false),
        "pull" => fetch::run(rest, true),
        "ls-remote" => network::ls_remote(rest),
        "checkout" => cmd_checkout(rest),
        "switch" => cmd_switch(rest),
        "reset" => cmd_reset(rest),
        "config" => cmd_config(rest),
        "gc" => maintenance::gc(rest),
        "repack" => maintenance::repack(rest),
        "refs" => ref_commands::refs(rest),
        "pack-refs" => maintenance::pack_refs(rest),
        "fsck" => cmd_fsck(rest),
        "prune" => maintenance::prune(rest),
        "commit-graph" => cmd_commit_graph(rest),
        "multi-pack-index" => cmd_multi_pack_index(rest),
        "worktree" => cmd_worktree(rest),
        "merge-tree" => merge_tree::run(rest),
        "mergetool" => mergetool::run(rest),
        "merge-file" => merge_file::run(rest),
        "merge-base" => cmd_merge_base(rest),
        "rebase" => rebase::run(rest),
        "cherry-pick" => replay::run(rest, puregit::merge::ReplayKind::Pick),
        "revert" => replay::run(rest, puregit::merge::ReplayKind::Revert),
        "stash" => stash::run(rest),
        "merge" => cmd_merge(rest),
        "lfs" => cmd_lfs(rest),
        "tag" => cmd_tag(rest),
        "ls-tree" => cmd_ls_tree(rest),
        "diff-tree" => cmd_diff_tree(rest),
        "diff-files" | "diff-index" => diff::run(command, rest),
        "diff" => cmd_diff(rest),
        "difftool" => diff::run(command, rest),
        "pack-objects" => packs::pack_objects(rest),
        "index-pack" => packs::index_pack(rest),
        "unpack-objects" => cmd_unpack_objects(rest),
        "verify-commit" | "verify-tag" => signing::verify(command, rest),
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
    hook run [--ignore-missing] <name> [-- <args>...]
    init [--bare] [-b <branch>] [--object-format=<fmt>] [--ref-format=<fmt>] [<dir>]
                                create an empty repository
    interpret-trailers [--parse] [--trailer <key>=<value>]... [<file>...]
    am [<mbox>...] | --continue | --skip | --abort | --quit
    mailinfo [-k | -b] [-m] <msg> <patch>
    mailsplit [-b] [-o<directory>] [<mbox>...]
    format-patch [--stdout | -o <dir>] [--root] [-<n>] [<range>]
    apply [--check] [--3way | --reject] [--index | --cached] [-R] [-p<n>] [<patch>...]
    archive [--format=<fmt>] [--prefix=<prefix>] [-o <file>] <tree-ish> [<path>...]
    get-tar-commit-id         read the commit ID from a Git tar archive
    bundle (create|verify|list-heads|unbundle) [<options>] <file> [<rev>...]
    bisect (start|good|bad|skip|next|log|replay|terms|visualize|run|reset)
    blame [-L <start>,<end>] [<rev>] [--] <path>
    annotate [<options>] [<rev>] [--] <path>
    notes [--ref=<ref>] [list|show|add|append|copy|edit|remove|prune|get-ref] [<object>]
    var (-l | <variable>)      show a Git logical variable
    count-objects [-v] [-H]    report object storage usage
    credential (fill|approve|reject|capability)
    hash-object [-w] [-t <type>] [--path=<file>|--no-filters] [--stdin] <file>...
                                compute an object id (and optionally store it)
    cat-file -t|-p|-s|-e <object>  show an object's type, contents, or size
    cat-file --batch[-check] | --batch-command [--buffer] [-Z] [--batch-all-objects]
    rev-parse <rev>...          resolve revisions to object ids
    add [-i|-p|-A|-u|--renormalize] [-f] [-n] [-N] <pathspec>...
                                stage working-tree files (or deletions)
    rm [--cached] [-r] [-f] <file>...
                                remove files from the index and work tree
    mv [-f] [-k] [-n] [-v] <source>... <dest>
                                move/rename tracked files and directories
    write-tree                  write the index out as a tree, print its id
    update-index [--add] [--remove] [--refresh] [--cacheinfo <mode>,<id>,<path>] [<file>...]
    read-tree <tree-ish>        load a tree into the index (replacing it)
    mktree                      read `ls-tree` lines from stdin, write a tree
    commit-tree <tree> [-p <parent>]... [-m <msg>]
                                create a commit object, print its id
    commit [--amend] [-as] [-S[<key>]] [-m <msg>|-F <file>] [--] [<pathspec>...]
                                commit the index or selected paths
    grep [-inw] [--cached] <pattern> [<tree>...] [-- <path>...]
    describe [--tags] [<rev>]    describe a commit using a reachable tag
    rerere [status|diff|forget]  reuse recorded conflict resolutions
    fast-export [<revisions>]    export branches and tags as a Git stream
    fast-import [<options>]      import a stream of Git objects and refs
    range-diff <old> <new>       compare two versions of a patch series
    cherry [-v] [<upstream>]     find changes missing upstream
    shortlog [-sne] [<range>]    summarize commits by contributor
    check-mailmap <contact>...   resolve canonical identities
    name-rev [--tags] <rev>...   name commits relative to refs
    rev-list [--count] [--parents] [--objects] <rev>... [-- <path>...]
    log [<rev>] [-n <n>] [--oneline] [--format=<fmt>] [-p|--cc|-c] [--] [<path>...]
                                show commit history
    replace [-f] <old> <new>    replace an object, or use -l, -d or --graft
    reflog [<ref>]              show the update log of a ref (default HEAD)
    show [--cc|-c] [<object>] [--] [<path>...]
                                show a commit (with patch), tag, tree, or blob
    status [--porcelain] [--] [<pathspec>...]
                                show working-tree status
    sparse-checkout (init|set|add|list|reapply|disable|check-rules)
    stash [push|list|show|apply|pop|drop|clear]
                                save or restore local changes
    clean [-ndfxX] [<path>...]  remove untracked files
    check-attr <attr> <path>... report the attributes of paths
    check-ignore <path>...      print the paths the ignore rules exclude
    fetch [--prune] [--tags] [<remote> [<refspec>...]]
    pull [--ff-only | --rebase] [<remote> [<branch>]]
    push [-u] [--force-with-lease] [<remote> [<refspec>...]]
    check-ref-format [--branch] <refname>
    for-each-ref [--format=<format>] [--sort=<key>] [<pattern>...]
    show-ref [--head] [--heads] [--tags] [--verify] [<pattern>...]
    update-ref [-d] [-m <reason>] <name> <new-id> [<old-id>]
    symbolic-ref [--short] [-q] <name> [<ref>]
    remote [-v] [add|remove|rename|set-url|get-url|show]
    ls-remote [--heads|--tags] [<remote>] [<patterns>...]
    branch [-d] [<name> [<start>]]  list, create, or delete branches
    restore [-p] [--staged] [--worktree] [--source=<tree>] -- <path>...
    checkout-index [-a] [-f] [--] [<path>...]
    checkout [-f] [-b <new>] <branch>|<commit>
                                switch branches or detach HEAD
    switch [-f] [-c <new>] <branch>
                                switch branches
    reset [-p|--soft|--mixed|--hard] [<commit>]
                                move HEAD (and index/work tree) to a commit
    config [--global|--system|--local|--worktree|--file <path>] [--show-origin] <key> [<value>]
    ls-files [-s] [--full-name] [<pathspec>...]
                                list the files in the index
    gc [--auto] [--prune=<date>]   collect loose objects and consolidate packs
    repack [-ad]                write a new pack
    refs migrate --ref-format=<files|reftable>   change reference storage
    pack-refs [--all]           consolidate loose refs
    fsck                        verify object connectivity and integrity
    prune                       delete unreachable loose objects
    commit-graph write|verify   write or verify the commit-graph cache
    multi-pack-index write|verify  write or verify the multi-pack-index
    worktree add [-b <new-branch>] <path> [<commit>]
                                check out a branch or commit in another directory
    worktree list|remove|prune|lock|unlock
                                manage linked worktrees
    merge-tree <a> <b>          merge trees without updating the work tree
    mergetool [-y] [-t <tool>] [--] [<path>...]
    merge-file <ours> <base> <theirs>
                                perform a three-way file merge
    merge-base <a> <b>...       find the best common ancestors of commits
    rebase [<upstream>]         replay a branch on a new base
    cherry-pick <commit>...     apply changes from existing commits
    revert <commit>...          reverse changes made by existing commits
    merge <branch>...           merge branches into the current branch
    lfs track <pattern>         track a path pattern with Git LFS
    lfs ls-files                list LFS-pointer files in the index
    lfs fetch [remote [ref...]] download LFS objects without changing the worktree
    lfs push <remote> <ref>...  upload LFS objects from outgoing history
    lfs pull                    download LFS objects for the current checkout
    lfs lock | locks | unlock   manage remote file locks
    lfs checkout [<path>...]    expand pointers using locally stored objects
    lfs pointer                 create or check an LFS pointer
    tag [-a|-s|-v] [-m <msg>] [-d] <name> [<commit>]
                                create, delete, or list tags
    ls-tree [-r] [-t] [-d] [--name-only] <tree-ish> [<path>...]
                                list the entries of a tree
    diff-files [<options>] [--] [<path>...]
    diff-index [--cached] [<options>] <tree-ish> [--] [<path>...]
    diff-tree [-r] [-M] [--name-only|--name-status|-p] <a> <b> [--] [<path>...]
                                compare two trees
    difftool [-y] [-d] [-t <tool> | -x <command>] [<commit>...] [--] [<path>...]
    diff [--cached] [<commit> [<commit>]] [--] [<path>...]
                                unified diff of the work tree, index, or commits
    index-pack [--stdin] [<pack>]  verify and index a pack
    pack-objects [--revs] (--stdout | <base-name>)
    daemon [--base-path=<path>] serve git protocol requests (server feature)
    http-backend                handle a smart HTTP CGI request (server feature)
    upload-pack <directory>     serve a fetch (server feature)
    receive-pack <directory>    accept a push (server feature)
    unpack-objects [<pack>]     explode a packfile (default: stdin) into objects
    verify-commit [-v] [--raw] <commit>...  check commit signatures
    verify-tag [-v] [--raw] <tag>...  check tag signatures
    verify-pack <pack>          check a packfile against its .idx
    submodule [status|init|sync|update|add|foreach] [<options>] [<path>...]
    clone [--recurse-submodules] [-b <name>] [--depth <n>] [--filter=<spec>] [--single-branch] [--mirror] <url> [<dir>]
    completion [bash|zsh|fish]           print a shell completion script
    version                     print the puregit version";

/// The subcommands offered for shell completion (kept in sync with `main`'s
/// dispatch and `USAGE`).
const SUBCOMMANDS: &[&str] = &[
    "init",
    "hook",
    "var",
    "count-objects",
    "bundle",
    "notes",
    "bisect",
    "blame",
    "annotate",
    "am",
    "mailinfo",
    "mailsplit",
    "format-patch",
    "apply",
    "archive",
    "get-tar-commit-id",
    "interpret-trailers",
    "credential",
    "hash-object",
    "cat-file",
    "replace",
    "rev-parse",
    "add",
    "rm",
    "mv",
    "write-tree",
    "read-tree",
    "update-index",
    "rebase",
    "mktree",
    "commit-tree",
    "commit",
    "log",
    "describe",
    "cherry",
    "range-diff",
    "rerere",
    "shortlog",
    "check-mailmap",
    "name-rev",
    "grep",
    "rev-list",
    "reflog",
    "show",
    "status",
    "sparse-checkout",
    "stash",
    "clean",
    "check-attr",
    "check-ignore",
    "branch",
    "check-ref-format",
    "symbolic-ref",
    "show-ref",
    "update-ref",
    "for-each-ref",
    "remote",
    "push",
    "fast-export",
    "fast-import",
    "fetch",
    "pull",
    "ls-remote",
    "restore",
    "checkout-index",
    "checkout",
    "switch",
    "reset",
    "config",
    "ls-files",
    "gc",
    "commit-graph",
    "multi-pack-index",
    "refs",
    "pack-refs",
    "repack",
    "fsck",
    "prune",
    "worktree",
    "merge-tree",
    "mergetool",
    "merge-file",
    "merge-base",
    "cherry-pick",
    "revert",
    "merge",
    "lfs",
    "tag",
    "ls-tree",
    "diff-tree",
    "diff-files",
    "diff-index",
    "diff",
    "difftool",
    "index-pack",
    "pack-objects",
    #[cfg(feature = "server")]
    "daemon",
    #[cfg(feature = "server")]
    "http-backend",
    #[cfg(feature = "server")]
    "upload-pack",
    #[cfg(feature = "server")]
    "receive-pack",
    "unpack-objects",
    "verify-commit",
    "verify-tag",
    "verify-pack",
    "clone",
    "submodule",
    "completion",
    "version",
];

// ---------------------------------------------------------------------------
// Repository discovery and small helpers
// ---------------------------------------------------------------------------

/// Opens the repository containing the current directory (searching upward), or
/// the one that `GIT_DIR` and the other variables of [`Environment`] name.
fn open_here() -> Result<Repository, Fail> {
    open_optional()?
        .ok_or_else(|| "not a git repository (or any of the parent directories): .git".into())
}

fn open_optional() -> Result<Option<Repository>, Fail> {
    let cwd = std::env::current_dir()?;
    let mut env = Environment::from_process();
    env.no_replace_objects |= NO_REPLACE.get();
    let Some(location) = Location::from_environment(&cwd, &env).map_err(plain)? else {
        return Ok(None);
    };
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
    filters::enable(&mut repo);
    network::enable_promisors(&mut repo)?;
    merge_driver::enable(&mut repo);
    print_notices(&mut repo, true);
    Ok(Some(repo))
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

/// Shortest unique abbreviation. A work-tree id may not itself be stored.
fn abbrev_len(repo: &Repository, id: &ObjectId, min: usize) -> String {
    let hex = id.to_hex();
    let mut len = min.clamp(4, hex.len());
    while len < hex.len() {
        let Ok(found) = repo.objects().prefix_matches(&hex[..len]) else {
            return hex;
        };
        if found.iter().all(|candidate| candidate == id) {
            break;
        }
        len += 1;
    }
    hex[..len].into()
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
    let previous = switch::previous(repo, base);
    let base = previous.as_deref().unwrap_or(base);
    let algo = repo.algo();
    if base == "FETCH_HEAD" {
        let data = WorkDir::open(repo.git_dir())
            .and_then(|d| d.read_file(b"FETCH_HEAD"))
            .ok()
            .flatten()
            .ok_or(RevErr::Unknown)?;
        let hex = data
            .split(|&b| b == b'\t' || b == b'\n')
            .next()
            .ok_or(RevErr::Unknown)?;
        return ObjectId::from_hex(algo, std::str::from_utf8(hex).map_err(|_| RevErr::Unknown)?)
            .map_err(|_| RevErr::Unknown);
    }
    if let Some(name) = base
        .strip_suffix("@{upstream}")
        .or_else(|| base.strip_suffix("@{u}"))
    {
        let branch = if name.is_empty() || name == "HEAD" {
            head_branch(repo)
        } else {
            dwim_ref_name(repo, name)
        }
        .ok_or(RevErr::Unknown)?;
        let upstream = upstream_ref(repo, &branch).ok_or(RevErr::Unknown)?;
        return repo.refs().resolve(&upstream).map_err(|_| RevErr::Unknown);
    }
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
        let line = log
            .lines()
            .rev()
            .filter(|l| !l.is_empty())
            .nth(n)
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
        let matches = repo
            .objects()
            .prefix_matches(base)
            .map_err(|_| RevErr::Unknown)?;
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
    let mut seen = BTreeSet::new();
    loop {
        if !seen.insert(id) {
            return Err(RevErr::Unknown);
        }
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
    let mut seen = BTreeSet::new();
    loop {
        if !seen.insert(id) {
            return Err(RevErr::Unknown);
        }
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
    resolve_with_mode(repo, spec).map(|(id, _)| id)
}

/// Keep the file mode for path expressions used by cat-file batch formats.
fn resolve_with_mode(repo: &Repository, spec: &str) -> Result<(ObjectId, Option<u32>), RevErr> {
    if let Some((stage, path)) = split_stage(spec) {
        let path = rev_path(repo, path)?;
        let index = repo.index().map_err(|_| RevErr::Unknown)?;
        return index
            .entries
            .iter()
            .find(|e| e.stage == stage && e.path == path.as_bytes())
            .map(|e| (e.id, Some(e.mode)))
            .ok_or(RevErr::PathNotInIndex(path));
    }
    if let Some((rev, path)) = spec.split_once(':') {
        let id = resolve(repo, rev)?;
        let tree = peel_to(repo, id, ObjectType::Tree)?;
        let path = rev_path(repo, path)?;
        return tree_lookup(repo, tree, &path)
            .map(|(mode, id)| (id, (!path.is_empty()).then(|| mode_num(mode))))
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
    Ok((id, None))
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
// Ref display
// ---------------------------------------------------------------------------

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
// Working directory, pathspecs and common argument handling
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
    fn load(repo: &Repository, full: bool) -> Decorations {
        Self::render(repo, full, &Default::default(), &Default::default())
    }

    fn render(
        repo: &Repository,
        full: bool,
        colors: &color::Palette,
        refs_color: &color::Palette,
    ) -> Decorations {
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
            let label = if full && is_tag {
                format!("tag: {name}")
            } else if full {
                name.clone()
            } else {
                label
            };
            let slot = if is_tag {
                "tag"
            } else if name.starts_with("refs/heads/") {
                "branch"
            } else if name.starts_with("refs/remotes/") {
                "remoteBranch"
            } else if name == "refs/stash" {
                "stash"
            } else {
                ""
            };
            let label = if is_tag {
                refs_color.paint(slot, "tag: ") + &refs_color.paint(slot, &label[5..])
            } else {
                refs_color.paint(slot, &label)
            };
            by_id.entry(*id).or_default().push(label.clone());
            if is_tag {
                let mut cur = *id;
                let mut seen = BTreeSet::new();
                while seen.insert(cur)
                    && let Ok(Object::Tag(t)) = repo.read_object(&cur)
                {
                    cur = t.object;
                    by_id.entry(cur).or_default().push(label.clone());
                }
            }
        }
        if let Ok(head_id) = repo.head_id() {
            let mut label = refs_color.paint("HEAD", "HEAD");
            if let Some(b) = head_branch {
                label.push_str(&colors.paint("commit", " -> "));
                label
                    .push_str(&refs_color.paint("branch", &if full { b } else { shorten_ref(&b) }));
            }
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
    Short,
    Full,
    Fuller,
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
    map: &puregit::mailmap::Mailmap,
    (side, note, use_color): (u8, Option<&[u8]>, bool),
) -> Vec<u8> {
    let mut out = Vec::new();
    let ids = |ids: &[ObjectId], show: &dyn Fn(&ObjectId) -> String| {
        ids.iter().map(show).collect::<Vec<_>>().join(" ")
    };
    let mut rest = template;
    while let Some(at) = rest.find('%') {
        out.extend(rest[..at].bytes());
        rest = &rest[at + 1..];
        if let Some(hex) = rest.strip_prefix('x').and_then(|s| s.get(..2))
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            rest = &rest[3..];
            continue;
        }
        if let Some(color_spec) = rest.strip_prefix('C') {
            let parsed = if let Some((spec, tail)) =
                color_spec.strip_prefix('(').and_then(|s| s.split_once(')'))
            {
                Some((spec, tail))
            } else {
                ["red", "green", "blue", "reset"]
                    .into_iter()
                    .find_map(|c| color_spec.strip_prefix(c).map(|tail| (c, tail)))
            };
            if let Some((spec, tail)) = parsed {
                let (show, code) = if let Some(code) = spec.strip_prefix("always,") {
                    (true, code)
                } else {
                    (use_color, spec.strip_prefix("auto,").unwrap_or(spec))
                };
                if show
                    && code != "auto"
                    && let Ok(esc) = color::parse(code)
                {
                    out.extend(esc.as_bytes());
                }
                rest = tail;
                continue;
            }
        }
        let who = match rest.as_bytes().first() {
            Some(b'a') => Some(&c.author),
            Some(b'c') => Some(&c.committer),
            _ => None,
        };
        let letter = rest.as_bytes().get(usize::from(who.is_some()));
        let value: Option<Vec<u8>> = match (who, letter) {
            (Some(who), Some(field @ (b'N' | b'E' | b'L'))) => {
                let (name, email) = map.resolve(&who.name, &who.email);
                Some(
                    match field {
                        b'N' => name,
                        b'E' => email,
                        _ => email.split(|&b| b == b'@').next().unwrap_or_default(),
                    }
                    .to_vec(),
                )
            }
            (Some(who), Some(b'n')) => Some(who.name.clone()),
            (Some(who), Some(b'e')) => Some(who.email.clone()),
            (Some(who), Some(b't')) => Some(who.time.to_string().into()),
            (Some(who), Some(b'd')) => Some(fmt_date(who).into()),
            (Some(who), Some(b'i')) => Some(fmt_date_iso(who).into()),
            (Some(who), Some(b's')) => Some(fmt_date_iso(who).as_bytes()[..10].to_vec()),
            (Some(who), Some(b'I')) => {
                let iso = fmt_date_iso(who);
                let (date, tz) = iso.rsplit_once(' ').unwrap();
                let mut tz = tz.to_owned();
                if tz == "+0000" {
                    tz = "Z".into();
                } else if tz.len() == 5 && tz.is_ascii() {
                    tz.insert(3, ':');
                }
                Some(format!("{}{tz}", date.replace(' ', "T")).into())
            }
            (Some(who), Some(b'l')) => Some(
                who.email
                    .split(|b| *b == b'@')
                    .next()
                    .unwrap_or_default()
                    .to_vec(),
            ),
            (None, Some(b'N')) => note.map(<[u8]>::to_vec),
            (None, Some(b'm')) => Some(vec![side]),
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

/// Use the commit's declared charset for display. As with Git, retain raw
/// bytes if any field is malformed or the encoding is unknown.
fn commit_in_utf8(mut c: Commit) -> Commit {
    let Some(name) = c
        .extra_headers
        .split(|&b| b == b'\n')
        .find_map(|l| l.strip_prefix(b"encoding "))
    else {
        return c;
    };
    let fields = [
        &mut c.message,
        &mut c.author.name,
        &mut c.author.email,
        &mut c.committer.name,
        &mut c.committer.email,
    ];
    let mut changes = Vec::new();
    for (i, text) in fields.iter().enumerate() {
        match puregit::convert::decode_text(name, text) {
            None => return c,
            Some(std::borrow::Cow::Borrowed(_)) => (),
            Some(std::borrow::Cow::Owned(s)) => changes.push((i, s.into_bytes())),
        }
    }
    for (i, bytes) in changes {
        *fields[i] = bytes;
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
    spec: Pathspec,
    first_parent: bool,
    shallow: BTreeSet<ObjectId>,
    cutoff: Option<i64>,
    graph: Option<puregit::commit_graph::CommitGraph>,
    queue: std::collections::BinaryHeap<(i64, std::cmp::Reverse<u64>, ObjectId)>,
    /// The commits in `queue`.
    pending: BTreeMap<ObjectId, Commit>,
    seen: BTreeSet<ObjectId>,
}

impl<'r> LogWalk<'r> {
    fn new(repo: &'r Repository, tips: &[ObjectId], spec: &Pathspec) -> Result<Self, Fail> {
        let mut walk = LogWalk {
            repo,
            spec: spec.clone(),
            shallow: repo.shallow()?.into_iter().collect(),
            cutoff: None,
            graph: None,
            first_parent: false,
            queue: Default::default(),
            pending: BTreeMap::new(),
            seen: BTreeSet::new(),
        };
        for tip in tips {
            walk.push(*tip, read_commit(repo, tip)?);
        }
        Ok(walk)
    }

    fn push(&mut self, id: ObjectId, mut c: Commit) {
        if self.seen.insert(id) {
            if self.shallow.contains(&id) {
                c.parents.clear();
            }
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
            if self.cutoff.is_some_and(|t| c.committer.time < t) {
                continue;
            }
            // A negative filter means TREESAME to the first parent.
            // This is also the only parent that simplification follows.
            if let Some(graph) = &self.graph
                && let Some(pos) = graph.position_of(&id)
                && let [item] = self.spec.items()
                && item.is_plain()
                && !item.magic().exclude
                && !graph.may_change_path(pos, item.path())
            {
                if let Some(p) = c.parents.first()
                    && !self.seen.contains(p)
                {
                    self.push(*p, read_commit(self.repo, p)?);
                }
                continue;
            }
            // A missing parent (at the boundary of a shallow clone) ends that
            // line of history.
            let mut parents = Vec::new();
            let limit = if self.first_parent { 1 } else { usize::MAX };
            for p in c.parents.iter().take(limit) {
                if self.spec.is_empty() && self.seen.contains(p) {
                    continue;
                }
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
                    Ok(tree_changes(self.repo, old, new, &self.spec, Depth::First)?.is_empty())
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
        "short" => Ok(Pretty::Short),
        "full" => Ok(Pretty::Full),
        "fuller" => Ok(Pretty::Fuller),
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
    colors: color::Palette,
    notes: Option<Vec<puregit::notes::Notes<'r>>>,
    pretty: Pretty,
    merges: MergeDiff,
    /// What to print of each commit's changes.
    formats: Formats,
    /// The paths whose changes to print.
    spec: Pathspec,
    decor: Decorations,
    identities: &'r mailmap::Identities,
    side: u8,
    mark: Option<u8>,
    parent_ids: bool,
    abbreviation: Option<usize>,
    first_parent: bool,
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
        identities: &'r mailmap::Identities,
    ) -> Result<Self, Fail> {
        let colors = if opts.presentation.color_enabled() {
            color::Palette::new(
                &repo.effective_config()?,
                "diff",
                true,
                &[("commit", "yellow")],
            )?
        } else {
            color::Palette::default()
        };
        Ok(CommitPrinter {
            colors,
            notes: None,
            identities,
            side: b'>',
            mark: None,
            formats: opts.formats(default)?,
            differ: Differ::new(repo, opts),
            parent_ids: false,
            abbreviation: matches!(pretty, Pretty::Oneline).then_some(7),
            first_parent: false,
            decor: match pretty {
                Pretty::Format { ref template, .. }
                    if template.contains("%d") || template.contains("%D") =>
                {
                    Decorations::load(repo, false)
                }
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
    fn header(&self, id: &ObjectId, c: &Commit, note: Option<&[u8]>) -> Vec<u8> {
        let repo = self.differ.repo;
        if let Pretty::Format { template, .. } = &self.pretty {
            return expand_format(
                repo,
                id,
                c,
                template,
                &self.decor,
                &self.identities.map,
                (self.side, note, self.colors.active()),
            );
        }
        let mut title = self
            .abbreviation
            .map_or_else(|| id.to_hex(), |n| abbrev_len(repo, id, n));
        if let Some(mark) = self.mark {
            title = format!("{} {title}", mark as char);
        }
        if self.parent_ids {
            for parent in &c.parents {
                title.push(' ');
                title.push_str(
                    &self
                        .abbreviation
                        .map_or_else(|| parent.to_hex(), |n| abbrev_len(repo, parent, n)),
                );
            }
        }
        if !matches!(self.pretty, Pretty::Oneline | Pretty::FullOneline) {
            title.insert_str(0, "commit ");
        }
        title = self.colors.paint("commit", &title);
        if let Some(names) = self.decor.by_id.get(id) {
            title.push_str(&self.colors.paint("commit", " ("));
            title.push_str(&names.join(&self.colors.paint("commit", ", ")));
            title.push_str(&self.colors.paint("commit", ")"));
        }
        match &self.pretty {
            Pretty::Oneline | Pretty::FullOneline => {
                let mut s = format!("{title} ").into_bytes();
                s.extend(subject_bytes(&c.message));
                s.push(b'\n');
                s
            }
            Pretty::Format { .. } => unreachable!(),
            Pretty::Medium | Pretty::Full | Pretty::Fuller | Pretty::Short => {
                let mut s = format!("{title}\n").into_bytes();
                if c.parents.len() > 1 {
                    let ps: Vec<String> = c.parents.iter().map(|p| abbrev(repo, p)).collect();
                    s.extend(format!("Merge: {}\n", ps.join(" ")).bytes());
                }
                let fuller = matches!(self.pretty, Pretty::Fuller);
                s.extend_from_slice(if fuller { b"Author:     " } else { b"Author: " });
                s.extend(self.identities.person(&c.author));
                if fuller {
                    s.extend(format!("\nAuthorDate: {}", fmt_date(&c.author)).bytes());
                } else if matches!(self.pretty, Pretty::Medium) {
                    s.extend(format!("\nDate:   {}", fmt_date(&c.author)).bytes());
                }
                if matches!(self.pretty, Pretty::Full | Pretty::Fuller) {
                    s.extend_from_slice(if fuller {
                        b"\nCommit:     "
                    } else {
                        b"\nCommit: "
                    });
                    s.extend(self.identities.person(&c.committer));
                    if fuller {
                        s.extend(format!("\nCommitDate: {}", fmt_date(&c.committer)).bytes());
                    }
                }
                s.extend(b"\n\n");
                let message = if matches!(self.pretty, Pretty::Short) {
                    let mut lines = c
                        .message
                        .split(|b| *b == b'\n')
                        .skip_while(|l| l.trim_ascii().is_empty());
                    lines.next().unwrap_or_default()
                } else {
                    &c.message
                };
                s.extend(indent_message(message));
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
        let combined = c.parents.len() > 1 && !self.first_parent;
        if self.formats == Formats::NONE || (combined && self.merges == MergeDiff::Omit) {
            return Ok(false);
        }
        let mut against = Vec::new();
        for p in c
            .parents
            .iter()
            .take(if self.first_parent { 1 } else { usize::MAX })
        {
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
        self.selected_commit(id, c, None, out)
    }

    fn selected_commit(
        &mut self,
        id: &ObjectId,
        c: Commit,
        selected: Option<&[Change]>,
        out: &mut Vec<u8>,
    ) -> CmdResult {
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
        let note = self
            .notes
            .as_ref()
            .map(|refs| notes::render(refs, id, &self.pretty))
            .transpose()?;
        out.extend(self.header(id, &c, note.as_deref()));
        if !matches!(self.pretty, Pretty::Format { .. })
            && let Some(note) = note
        {
            out.extend(note);
        }
        if terminated && !silent {
            out.push(b'\n');
        }
        let mut changes = Vec::new();
        let set_off = if let Some(selected) = selected {
            if self.formats != Formats::NONE {
                self.differ.print(selected, self.formats, &mut changes)?;
                !selected.is_empty()
            } else {
                false
            }
        } else {
            self.changes(&c, &mut changes)?
        };
        let combined = c.parents.len() > 1 && !self.first_parent;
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
                    let fuller = matches!(self.pretty, Pretty::Fuller);
                    out.extend_from_slice(if fuller { b"Tagger:     " } else { b"Tagger: " });
                    out.extend(person(tagger));
                    if fuller {
                        out.extend(format!("\nTaggerDate: {}\n", fmt_date(tagger)).bytes());
                    } else if matches!(self.pretty, Pretty::Full | Pretty::Short) {
                        out.push(b'\n');
                    } else {
                        out.extend(format!("\nDate:   {}\n", fmt_date(tagger)).bytes());
                    }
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
    use puregit::walk::{TreeVisit, visit_tree_changes};
    let mut out = Vec::new();
    visit_tree_changes(repo.history(), old, new, |path, old, new| {
        let dir = old.or(new).is_some_and(|(m, _)| m.is_tree());
        if dir && depth != Depth::Entries {
            return if spec.may_match_beneath(path) {
                TreeVisit::Descend
            } else {
                TreeVisit::Skip
            };
        }
        if spec.matches(path) || (dir && names_directory(spec, path)) {
            out.push(Change::new(path, old.map(side_of), new.map(side_of)));
            if depth == Depth::First {
                return TreeVisit::Stop;
            }
        }
        TreeVisit::Skip
    })?;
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
#[derive(Clone)]
struct DiffOpts {
    /// What was asked for; `None` is `-s`, nothing.
    formats: Option<Formats>,
    hunks: puregit::diff::HunkOptions,
    presentation: word_diff::Presentation,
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
    nul: bool,
    abbrev: usize,
    full_index: bool,
    binary_patch: bool,
    textconv: bool,
    external: bool,
    external_command: Option<String>,
    tool: Option<difftool::Tool>,
    trust_exit_code: bool,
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
        hunks.algorithm = config
            .get("diff", None, "algorithm")
            .and_then(puregit::diff::Algorithm::parse)
            .unwrap_or_default();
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
            presentation: word_diff::Presentation::default(),
            text: false,
            renames: false,
            detect,
            harder: false,
            prefixes: ["a/".into(), "b/".into()],
            mnemonic: false,
            quote_high: on("core", "quotePath")?,
            full_ids: true,
            nul: false,
            abbrev: 7,
            full_index: false,
            binary_patch: false,
            textconv: false,
            external: false,
            tool: None,
            external_command: std::env::var("GIT_EXTERNAL_DIFF")
                .ok()
                .or_else(|| config.get("diff", None, "external").map(str::to_owned)),
            trust_exit_code: std::env::var("GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE")
                .ok()
                .as_deref()
                .and_then(status_bool)
                .or_else(|| config.0.get_bool("diff", None, "trustExitCode"))
                == Some(true),
            stat: [None; 3],
        })
    }

    /// The settings for commands whose output is for people: these also detect
    /// renames unless `diff.renames` says otherwise.
    fn porcelain(repo: &Repository) -> Result<DiffOpts, Fail> {
        let config = StatusConfig(repo.effective_config()?);
        let mut opts = DiffOpts::plumbing(repo)?;
        opts.full_ids = false;
        opts.presentation = word_diff::Presentation::new(&config)?;
        if let Some(v) = config.get("diff", None, "context") {
            opts.hunks.context = v
                .trim()
                .parse()
                .map_err(|_| Fail::Fatal(format!("bad config variable 'diff.context': '{v}'")))?;
        }
        if let Some(v) = config.get("diff", None, "interhunkcontext") {
            opts.hunks.inter_hunk_context = v.trim().parse().map_err(|_| {
                Fail::Fatal(format!(
                    "bad config variable 'diff.interHunkContext': '{v}'"
                ))
            })?;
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
            "-z" => self.nul = true,
            "--full-index" => self.full_index = true,
            "--binary" => {
                self.binary_patch = true;
                self.full_index = true;
            }
            "--no-binary" => self.binary_patch = false,
            "--textconv" => self.textconv = true,
            "--no-textconv" => self.textconv = false,
            "--ext-diff" => self.external = true,
            "--no-ext-diff" => self.external = false,
            "--no-full-index" => self.full_index = false,
            "--abbrev" => {
                self.full_ids = false;
                self.abbrev = 7;
            }
            "--no-abbrev" => {
                self.full_ids = true;
                self.abbrev = usize::MAX;
            }
            _ if arg.starts_with("--abbrev=") => {
                self.full_ids = false;
                self.abbrev = number(&arg[9..], "invalid abbreviation length")?.max(4);
            }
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
            _ if self.presentation.take(arg)? => (),
            "--no-renames" => self.renames = false,
            "--find-copies-harder" => {
                find(self, "", true)?;
                self.harder = true;
            }
            "-w" | "--ignore-all-space" => self.hunks.whitespace = puregit::diff::Whitespace::All,
            "-b" | "--ignore-space-change" => {
                self.hunks.whitespace = self.hunks.whitespace.max(puregit::diff::Whitespace::Change)
            }
            "--ignore-space-at-eol" => {
                self.hunks.whitespace = self.hunks.whitespace.max(puregit::diff::Whitespace::AtEol)
            }
            "--ignore-cr-at-eol" => {
                self.hunks.whitespace = self
                    .hunks
                    .whitespace
                    .max(puregit::diff::Whitespace::CrAtEol)
            }
            "--ignore-blank-lines" => self.hunks.ignore_blank_lines = true,
            "--no-ignore-blank-lines" => self.hunks.ignore_blank_lines = false,
            _ if arg.starts_with("--inter-hunk-context=") => {
                self.hunks.inter_hunk_context = number(
                    &arg["--inter-hunk-context=".len()..],
                    "invalid inter-hunk context",
                )?;
            }
            "--patience" => self.hunks.algorithm = puregit::diff::Algorithm::Patience,
            "--histogram" => self.hunks.algorithm = puregit::diff::Algorithm::Histogram,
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
                    self.hunks.minimal = false;
                    self.hunks.algorithm = puregit::diff::Algorithm::parse(v).ok_or_else(|| {
                        Fail::Usage(format!("error: diff algorithm '{v}' is not supported"))
                    })?;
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
    attributes: std::cell::RefCell<BTreeMap<Vec<u8>, std::rc::Rc<diff_driver::Driver>>>,
    drivers: std::cell::RefCell<BTreeMap<String, std::rc::Rc<diff_driver::Driver>>>,
    text_caches: std::cell::RefCell<BTreeMap<String, Option<diff_driver::TextCache<'r>>>>,
}

impl<'r> Differ<'r> {
    fn new(repo: &'r Repository, opts: DiffOpts) -> Self {
        Differ {
            repo,
            opts,
            attributes: Default::default(),
            drivers: Default::default(),
            text_caches: Default::default(),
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
        let mut drivers = self.drivers.borrow_mut();
        let default = std::rc::Rc::<diff_driver::Driver>::default();
        for path in new {
            let driver = match attributes.get(path, "diff") {
                AttributeValue::Unspecified => default.clone(),
                AttributeValue::Set => diff_driver::Driver::binary(false).into(),
                AttributeValue::Unset => diff_driver::Driver::binary(true).into(),
                AttributeValue::Value(driver) => {
                    let name = String::from_utf8_lossy(&driver).into_owned();
                    match drivers.entry(name) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.get().clone(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            let driver = diff_driver::Driver::load(self.repo, entry.key())?;
                            entry.insert(driver.into()).clone()
                        }
                    }
                }
            };
            known.insert(path.to_vec(), driver);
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

    // Whitespace-only edits also disappear from name lists, stats, and
    // --quiet. A mode change or rename is still significant on its own.
    fn visible(&self, changes: Vec<Change>) -> Result<Vec<Change>, Fail> {
        let opts = &self.opts.hunks;
        if opts.whitespace == puregit::diff::Whitespace::Exact && !opts.ignore_blank_lines {
            return Ok(changes);
        }
        self.load_attributes(changes.iter().map(|c| c.path.as_slice()))?;
        let mut out = Vec::new();
        for c in changes {
            let (a, b) = c.modes();
            if !c.unmerged && c.from.is_none() && a == b && a.is_some() && a != Some(0o040000) {
                let (old, new) = self.display_contents(&c)?;
                if !self.display_binary(c.old_path(), &old)
                    && !self.display_binary(&c.path, &new)
                    && puregit::diff::count_changes_with(&old, &new, opts) == (0, 0)
                {
                    continue;
                }
            }
            out.push(c);
        }
        Ok(out)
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
        let changes = self.visible(changes)?;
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
        let attribute = self.attributes.borrow().get(path).and_then(|d| d.binary);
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

    fn listed_path(&self, path: &[u8]) -> Vec<u8> {
        if self.opts.nul {
            path.to_vec()
        } else {
            self.path(path)
        }
    }

    fn field_separator(&self) -> u8 {
        if self.opts.nul { 0 } else { b'\t' }
    }

    fn terminator(&self) -> u8 {
        if self.opts.nul { 0 } else { b'\n' }
    }

    fn raw_id(&self, side: Option<Side>) -> String {
        let id = side.map_or_else(|| ObjectId::zero(self.repo.algo()), |s| s.1);
        if self.opts.full_ids {
            id.to_hex()
        } else if id.is_zero() {
            "0".repeat(self.opts.abbrev.min(self.repo.algo().raw_len() * 2))
        } else {
            abbrev_len(self.repo, &id, self.opts.abbrev)
        }
    }

    /// Prints ordinary changes in every format but the patch.
    fn lists(&self, changes: &[Change], formats: Formats, out: &mut Vec<u8>) -> CmdResult {
        for c in changes {
            if formats.names {
                out.extend(self.listed_path(&c.path));
            } else if formats.name_status {
                out.extend(self.status_and_path(c));
            } else if formats.raw {
                let (old, new) = c.modes();
                // What is in the work tree has no id that git would know.
                let in_work = c.content.is_some() && !c.hashed;
                out.extend(
                    format!(
                        ":{:06o} {:06o} {} {} ",
                        old.unwrap_or(0),
                        new.unwrap_or(0),
                        self.raw_id(c.old),
                        self.raw_id(c.new.filter(|_| !in_work)),
                    )
                    .bytes(),
                );
                out.extend(self.status_and_path(c));
            } else {
                break;
            }
            out.push(self.terminator());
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
            for (s, c) in stats.iter().zip(changes) {
                match s.counts {
                    Counts::Lines(ins, del) => out.extend(format!("{ins}\t{del}\t").bytes()),
                    Counts::Binary(..) => out.extend(b"-\t-\t"),
                    Counts::Unmerged => out.extend(b"0\t0\t"),
                }
                if self.opts.nul {
                    if let Some(from) = &c.from {
                        out.push(0);
                        out.extend(&from.path);
                        out.push(0);
                    }
                    out.extend(&c.path);
                } else {
                    out.extend(&s.name);
                }
                out.push(self.terminator());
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
            out.extend(format!("{:03}", from.similarity.percent()).bytes());
            out.push(self.field_separator());
            out.extend(self.listed_path(&from.path));
        }
        out.push(self.field_separator());
        out.extend(self.listed_path(&c.path));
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
                    self.opts.presentation.bar(b'+', plus, out);
                    self.opts.presentation.bar(b'-', minus, out);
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

    /// Load both sides of a history comparison from the promisor in one request.
    fn prefetch_changes(&self, changes: &[Change]) -> CmdResult {
        self.repo
            .prefetch_objects(changes.iter().filter(|c| !c.unmerged).flat_map(|c| {
                [c.old, c.new.filter(|_| c.content.is_none())]
                    .into_iter()
                    .flatten()
                    .filter_map(|(mode, id)| {
                        matches!(mode, 0o100644 | 0o100755 | 0o120000).then_some(id)
                    })
            }))?;
        Ok(())
    }

    /// Prints ordinary changes.
    fn print(&self, changes: &[Change], formats: Formats, out: &mut Vec<u8>) -> CmdResult {
        if formats.patch || formats.stat || formats.shortstat || formats.numstat {
            self.prefetch_changes(changes)?;
        }
        let start = out.len();
        self.lists(changes, formats, out)?;
        if formats.patch {
            if out.len() > start {
                out.push(self.terminator());
            }
            self.load_attributes(changes.iter().flat_map(|c| [c.old_path(), &c.path]))?;
            for (i, c) in changes.iter().enumerate() {
                if self.opts.external
                    && let Some(result) = self.external_diff(c, i + 1, changes.len())?
                {
                    out.extend(result);
                } else {
                    out.extend(self.patch(c)?);
                }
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
                out.extend(std::iter::repeat_n(b':', c.len()));
                for old in c {
                    out.extend(format!("{:06o} ", old.modes().0.unwrap_or(0)).bytes());
                }
                out.extend(format!("{:06o} ", one.modes().1.unwrap_or(0)).bytes());
                for old in c {
                    out.extend(format!("{} ", self.raw_id(old.old)).bytes());
                }
                out.extend(format!("{} ", self.raw_id(one.new)).bytes());
            }
            if formats.raw || formats.name_status {
                out.extend(c.iter().map(|c| c.letter() as u8));
                out.push(self.field_separator());
            }
            if formats.raw || formats.name_status || formats.names {
                out.extend(self.listed_path(&one.path));
                out.push(self.terminator());
            }
        }
        if formats.patch {
            if formats != Formats::PATCH && !changes.is_empty() {
                out.push(self.terminator());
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
        let len = self.repo.algo().raw_len() * 2;
        let len = if self.opts.full_index {
            len
        } else {
            self.opts.abbrev.min(len)
        };
        id.map_or_else(|| "0".repeat(len), |id| abbrev_len(self.repo, &id, len))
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
        let (new_mode, new_id, mut new_bytes, in_work) = match merged {
            Merged::Tree(side) => (
                side.map(|s| s.0),
                side.map(|s| s.1),
                side_content(self.repo, *side)?,
                false,
            ),
            Merged::Work(Some((mode, content))) => (Some(*mode), None, content.clone(), true),
            Merged::Work(None) => (None, None, Vec::new(), true),
        };
        self.load_attributes(std::iter::once(path))?;
        let display = |mode: Option<u32>, data: Vec<u8>, stored: bool| {
            if self.opts.textconv && mode.is_some_and(|m| m & 0o170000 == 0o100000) {
                self.convert_blob(path, data, stored)
            } else {
                Ok(data)
            }
        };
        new_bytes = display(new_mode, new_bytes, !in_work)?;
        let old_bytes = olds
            .iter()
            .map(|o| display(o.map(|s| s.0), side_content(self.repo, *o)?, true))
            .collect::<Result<Vec<_>, Fail>>()?;
        let mut contents = old_bytes.iter().chain([&new_bytes]);
        let binary = contents.any(|b| self.display_binary(path, b));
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
        self.patch_from(c, None)
    }

    /// Interactive selection already owns the exact preimages shown.
    fn patch_from(&self, c: &Change, images: Option<(&[u8], &[u8])>) -> Result<Vec<u8>, Fail> {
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
        self.load_attributes([c.old_path(), &c.path[..]].into_iter())?;
        let owned;
        let (old, new) = match images {
            Some(pair) => pair,
            None => {
                owned = self.display_contents(c)?;
                (&owned.0[..], &owned.1[..])
            }
        };
        let binary = self.display_binary(c.old_path(), old) || self.display_binary(&c.path, new);
        let display = |id: Option<ObjectId>| {
            if binary && self.opts.binary_patch {
                id.unwrap_or_else(|| ObjectId::zero(self.repo.algo()))
                    .to_hex()
            } else {
                self.short_id(id)
            }
        };
        s.extend(format!("index {}..{}", display(old_id), display(new_id)).bytes());
        if let (Some(old), Some(new)) = (old_mode, new_mode)
            && old == new
        {
            s.extend(format!(" {old:o}").bytes());
        }
        s.push(b'\n');

        let label = |present: bool, label: &[u8]| {
            if present {
                label.to_vec()
            } else {
                b"/dev/null".to_vec()
            }
        };
        let (from, to) = (label(c.old.is_some(), &a), label(c.new.is_some(), &b));
        if binary {
            if self.opts.binary_patch {
                s.extend(puregit::patch::binary_patch(old, new)?);
            } else {
                s.extend([b"Binary files ", &from[..], b" and ", &to, b" differ\n"].concat());
            }
            return Ok(s);
        }
        let hunks = self.attributes.borrow()[&c.path].hunks(old, new, &self.opts.hunks);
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
        self.opts.presentation.render(
            &mut s,
            &hunks,
            self.attributes.borrow()[&c.path].word_regex.as_deref(),
        )?;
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
    show_carried(repo, opts)?;
    hooks::checkout(repo, Some(id), true)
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
    let log = if repo.refs().is_reftable() {
        repo.refs().table_log(refname).ok()??
    } else {
        std::fs::read(repo.reflog_path(refname)).ok()?
    };
    Some(String::from_utf8_lossy(&log).into_owned())
}

/// Appends an entry to `logs/HEAD` (git's reflog for `HEAD`).
fn append_head_log(repo: &Repository, old: &ObjectId, new: &ObjectId, msg: &str) -> CmdResult {
    if repo.refs().is_reftable() {
        repo.write_reflog_only("HEAD", old, new, msg);
        return Ok(());
    }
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
    hooks::checkout(repo, prev, true)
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
    hooks::checkout(repo, prev, true)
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
    let prev = repo.head_id().ok();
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
                return hooks::checkout(repo, prev, true);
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
    hooks::checkout(repo, prev, true)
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
