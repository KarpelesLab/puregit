//! Working-tree status — comparing `HEAD`, the index, and the working tree.
//!
//! [`status`] computes the three-way comparison `git status` reports:
//!
//! - **staged** — the index versus the `HEAD` tree (what a commit would record).
//! - **unstaged** — the working tree versus the index (changes not yet `add`ed).
//! - **untracked** — files in the working tree absent from the index.
//!
//! Paths are raw bytes relative to the working-tree root. Untracked paths are
//! filtered through the repository's ignore rules (`core.excludesFile`,
//! `.git/info/exclude`, and every `.gitignore` in the work tree, nested ones
//! included; see [`crate::ignore`] and [`load_ignore`]). Excluded directories
//! are not descended into. Renames are not detected: a moved file shows as a
//! deletion plus an addition, like `git status --no-renames`.

use alloc::vec::Vec;
use std::path::Path;

use crate::error::{Error, Result};
use crate::hash::hash_object;
use crate::object::tree::FileMode;
use crate::object::{Object, ObjectType};
use crate::oid::ObjectId;
use crate::repository::Repository;

/// How a path changed between two of the three states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// Present on the newer side, absent on the older.
    Added,
    /// Present on both with differing content.
    Modified,
    /// Absent on the newer side, present on the older.
    Deleted,
}

/// The result of [`status`]: staged, unstaged, and untracked path lists.
#[derive(Debug, Clone, Default)]
pub struct Status {
    /// Index versus `HEAD` (staged for the next commit).
    pub staged: Vec<(Vec<u8>, Change)>,
    /// Working tree versus index (not yet staged).
    pub unstaged: Vec<(Vec<u8>, Change)>,
    /// Working-tree paths not in the index.
    pub untracked: Vec<Vec<u8>>,
}

impl Status {
    /// Whether the working tree and index are clean relative to `HEAD`.
    pub fn is_clean(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty() && self.untracked.is_empty()
    }
}

/// Computes the working-tree status of `repo` (requires a non-bare repository).
pub fn status(repo: &Repository) -> Result<Status> {
    use alloc::collections::{BTreeMap, BTreeSet};

    let work = repo
        .work_tree()
        .ok_or_else(|| Error::Io("status: bare repository has no work tree".into()))?
        .to_path_buf();

    // HEAD tree, flattened to path → (mode, id) (empty on an unborn branch).
    let head_map: BTreeMap<Vec<u8>, (FileMode, ObjectId)> = match repo.head_id() {
        Ok(commit_id) => {
            let commit = match repo.read_object(&commit_id)? {
                Object::Commit(c) => c,
                _ => return Err(Error::Parse("HEAD is not a commit".into())),
            };
            crate::walk::flatten_tree(repo.objects(), &commit.tree)?
        }
        Err(_) => BTreeMap::new(),
    };

    // Index (stage 0), path → entry. Every stage counts as tracked.
    let index = repo.index()?;
    let index_map: BTreeMap<Vec<u8>, &crate::index::IndexEntry> = index
        .entries
        .iter()
        .filter(|e| e.stage == 0)
        .map(|e| (e.path.clone(), e))
        .collect();
    let tracked: BTreeSet<&[u8]> = index.entries.iter().map(|e| &e.path[..]).collect();

    // Staged: index vs HEAD — the content *or* the mode (e.g. a staged
    // `chmod +x`) differing counts. An intent-to-add entry (`git add -N`) is
    // a placeholder, not staged content: git reports it as added in the work
    // tree instead.
    let mut staged = Vec::new();
    for (path, e) in &index_map {
        if is_intent_to_add(e) {
            continue;
        }
        let mode = FileMode::from_mode_bits(e.mode)?;
        match head_map.get(path) {
            None => staged.push((path.clone(), Change::Added)),
            Some(&(h_mode, h_id)) if h_id != e.id || h_mode != mode => {
                staged.push((path.clone(), Change::Modified))
            }
            Some(_) => {}
        }
    }
    for path in head_map.keys() {
        if !tracked.contains(&path[..]) {
            staged.push((path.clone(), Change::Deleted));
        }
    }

    // Working-tree files, relative paths.
    // The walk reads each directory's `.gitignore` as it enters it, and skips
    // ignored files and directories, so `worktree_files` holds only the
    // non-ignored files.
    //
    // One race-free handle on the work tree serves both the walk and the
    // per-entry comparison below: every path is looked up beneath it with
    // symbolic links refused, so neither can be led outside the work tree.
    let wd = crate::worktree_fs::WorkDir::open(&work)?;
    let mut ignore = base_ignore(repo, &work, ExcludesFile::Default);
    let mut worktree_files = BTreeSet::new();
    walk_worktree(&wd, &mut ignore, &mut Some(&mut worktree_files))?;
    let filemode = repo
        .config()
        .ok()
        .and_then(|c| c.get("core", None, "filemode").map(|v| v != "false"))
        .unwrap_or(cfg!(unix));

    // Unstaged: index vs working tree.
    let mut unstaged = Vec::new();
    for (path, e) in &index_map {
        // Defense in depth (D4): `Index::parse` rejects unsafe paths, but
        // re-validate so a stray unvalidated path is skipped rather than
        // looked up (the lookup itself refuses `..` and links regardless).
        if !crate::index::is_safe_index_path(path) {
            continue;
        }
        // A gitlink (submodule) is a directory with its own repository;
        // its state is not part of this tree's status.
        if e.mode & 0o170000 == 0o160000 {
            continue;
        }
        match worktree_blob(&wd, path) {
            None => unstaged.push((path.clone(), Change::Deleted)),
            Some(_) if is_intent_to_add(e) => unstaged.push((path.clone(), Change::Added)),
            Some(entry) => {
                let index_mode = FileMode::from_mode_bits(e.mode)?;
                let wt_id = hash_object(repo.algo(), ObjectType::Blob, &entry.content);
                if wt_id != e.id || !modes_agree(index_mode, entry.mode, filemode) {
                    unstaged.push((path.clone(), Change::Modified));
                }
            }
        }
    }

    // Untracked: non-ignored working-tree files not in the index. (Tracked
    // paths are compared straight from the index above, so an ignore rule
    // never hides a change to them.)
    let mut untracked = Vec::new();
    for path in &worktree_files {
        if !tracked.contains(&path[..]) {
            untracked.push(path.clone());
        }
    }

    staged.sort();
    unstaged.sort();
    untracked.sort();
    Ok(Status {
        staged,
        unstaged,
        untracked,
    })
}

/// Whether an index entry is an intent-to-add placeholder (`git add -N`).
fn is_intent_to_add(e: &crate::index::IndexEntry) -> bool {
    e.extended_flags & crate::index::EXT_INTENT_TO_ADD != 0
}

/// Reads a working-tree path the way git would stage it, through the
/// race-free [`WorkDir`](crate::worktree_fs::WorkDir): a symlink yields its
/// *target* (not the file it points at) with [`FileMode::Symlink`]; a regular
/// file yields its content with its executable bit.
///
/// `None` if the path is missing, is not a file/symlink (e.g. replaced by a
/// directory), or lies behind a symbolic link — a tracked `sub/f` whose `sub`
/// became a link to elsewhere is *gone* from the work tree, exactly as git
/// (which never follows a link in a tracked path's leading directories)
/// reports it; the file at the far end is never read. Any other failure to
/// read it (permissions, ...) also counts as missing, as it always has here,
/// so one unreadable file does not abort the whole status.
fn worktree_blob(
    wd: &crate::worktree_fs::WorkDir,
    rel: &[u8],
) -> Option<crate::worktree_fs::WorkEntry> {
    wd.read(rel).ok().flatten()
}

/// Whether the index mode and the working-tree file's mode agree, as git
/// judges it: the executable bit only counts when `core.filemode` is on, and
/// on a platform without symlinks a symlink is checked out as a plain file
/// holding the target.
fn modes_agree(index: FileMode, worktree: FileMode, filemode: bool) -> bool {
    use FileMode::*;
    match (index, worktree) {
        (Symlink, Symlink) => true,
        (Symlink, _) => !cfg!(unix),
        (_, Symlink) => false,
        (a, b) => !filemode || a == b,
    }
}

/// Where to take the `core.excludesFile` (global, per-user ignore file) from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcludesFile<'a> {
    /// Resolve it as git does: `core.excludesFile` from the repository config,
    /// else from the global config (`$XDG_CONFIG_HOME/git/config`, then
    /// `~/.gitconfig`), else the default `$XDG_CONFIG_HOME/git/ignore`
    /// (`~/.config/git/ignore`). A leading `~/` is expanded.
    Default,
    /// Read this file instead (missing is fine).
    Path(&'a Path),
    /// Read no per-user excludes file (repository rules only) — useful for
    /// reproducible results independent of the user's environment.
    None,
}

/// Loads the repository's complete ignore rules, lowest precedence first:
/// `core.excludesFile` (see [`ExcludesFile::Default`]), `.git/info/exclude`,
/// the root `.gitignore`, then every nested `.gitignore` in the work tree. Like
/// git, the `.gitignore` of an ignored directory is never read. Missing files
/// are skipped. A bare repository yields only the first two sources.
///
/// The result answers [`Ignore::is_ignored`](crate::ignore::Ignore::is_ignored)
/// / [`is_ignored_dir`](crate::ignore::Ignore::is_ignored_dir) for any path.
pub fn load_ignore(repo: &Repository) -> Result<crate::ignore::Ignore> {
    load_ignore_with(repo, ExcludesFile::Default)
}

/// [`load_ignore`], choosing where the per-user excludes file comes from.
pub fn load_ignore_with(
    repo: &Repository,
    excludes: ExcludesFile<'_>,
) -> Result<crate::ignore::Ignore> {
    let Some(work) = repo.work_tree().map(Path::to_path_buf) else {
        return Ok(base_ignore(repo, repo.git_dir(), excludes));
    };
    let mut ignore = base_ignore(repo, &work, excludes);
    let wd = crate::worktree_fs::WorkDir::open(&work)?;
    walk_worktree(&wd, &mut ignore, &mut None)?;
    Ok(ignore)
}

/// The non-tree ignore sources: the per-user excludes file, then
/// `.git/info/exclude`. `work` anchors a relative `core.excludesFile`.
fn base_ignore(
    repo: &Repository,
    work: &Path,
    excludes: ExcludesFile<'_>,
) -> crate::ignore::Ignore {
    let mut ignore = crate::ignore::Ignore::new();
    let path = match excludes {
        ExcludesFile::Default => user_config_file(repo, work, "excludesfile", "ignore"),
        ExcludesFile::Path(p) => Some(p.to_path_buf()),
        ExcludesFile::None => None,
    };
    if let Some(path) = path
        && let Ok(bytes) = std::fs::read(path)
    {
        ignore.add_bytes(&bytes);
    }
    if let Ok(bytes) = std::fs::read(repo.git_dir().join("info").join("exclude")) {
        ignore.add_bytes(&bytes);
    }
    ignore
}

/// Resolves a per-user file named by the `core.<key>` setting the way git does
/// (see [`ExcludesFile::Default`]), defaulting to `default_name` in git's
/// directory under `$XDG_CONFIG_HOME`. Serves `core.excludesFile` (`ignore`)
/// and `core.attributesFile` (`attributes`).
pub(crate) fn user_config_file(
    repo: &Repository,
    work: &Path,
    key: &str,
    default_name: &str,
) -> Option<std::path::PathBuf> {
    let home = env_path("HOME").or_else(|| env_path("USERPROFILE"));
    let xdg = env_path("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")));

    // Repository config wins over the global files; among the global files
    // `~/.gitconfig` is read after the XDG one, so it wins over it.
    let mut configured = repo
        .config()
        .ok()
        .and_then(|c| c.get("core", None, key).map(str::to_string));
    if configured.is_none() {
        let globals = [
            xdg.as_ref().map(|x| x.join("git").join("config")),
            home.as_ref().map(|h| h.join(".gitconfig")),
        ];
        for file in globals.into_iter().flatten() {
            if let Ok(text) = std::fs::read_to_string(&file)
                && let Ok(cfg) = crate::config::Config::parse(&text)
                && let Some(v) = cfg.get("core", None, key)
            {
                configured = Some(v.to_string());
            }
        }
    }

    match configured {
        Some(v) if v.is_empty() => None,
        Some(v) => {
            if let Some(rest) = v.strip_prefix("~/") {
                Some(home?.join(rest))
            } else {
                Some(work.join(v)) // absolute paths replace `work` in `join`
            }
        }
        None => Some(xdg?.join("git").join(default_name)),
    }
}

/// An environment variable as a path, treating unset and empty alike.
fn env_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

/// Walks the working tree held open by `work`, skipping `.git`.
///
/// On entering each directory it adds that directory's `.gitignore` to
/// `ignore` (so parents are always added before their children, as the
/// last-match-wins order requires), then skips ignored entries — an ignored
/// directory is not descended into. Non-ignored regular files and symbolic
/// links go to `out`, when given (as git, other file types are not listed).
///
/// The walk is race-free ([`toctou`]): each directory is held open and every
/// entry is looked up from that handle, beneath it, with symbolic links
/// refused. A directory swapped for a link while the walk runs therefore
/// fails to open (and is skipped) instead of leading the walk — or the
/// `.gitignore` read — outside the work tree. As in git (since 2.32), a
/// `.gitignore` that is itself a symbolic link is not followed.
fn walk_worktree(
    work: &crate::worktree_fs::WorkDir,
    ignore: &mut crate::ignore::Ignore,
    out: &mut Option<&mut alloc::collections::BTreeSet<Vec<u8>>>,
) -> Result<()> {
    walk_dir(work.root(), Vec::new(), ignore, out)
}

/// One directory of [`walk_worktree`]: `dir` is open on the work-tree
/// directory `rel_dir` (repository-relative, empty for the root).
fn walk_dir(
    dir: &toctou::Dir,
    rel_dir: Vec<u8>,
    ignore: &mut crate::ignore::Ignore,
    out: &mut Option<&mut alloc::collections::BTreeSet<Vec<u8>>>,
) -> Result<()> {
    use toctou::oscall::fs::FileType;

    if let Ok(handle) = dir.open_file(".gitignore") {
        ignore.add_bytes_in(&rel_dir, &read_handle(&handle)?);
    }
    // Collect the entries first: the listing borrows from its handle, and the
    // recursion below opens further handles.
    let mut entries: Vec<(Vec<u8>, Option<FileType>)> = Vec::new();
    let mut list = dir.list().map_err(crate::worktree_fs::fs_err)?;
    while let Some(entry) = list
        .next()
        .map_err(|e| crate::worktree_fs::fs_err(e.into()))?
    {
        if entry.name() != b".git" {
            entries.push((entry.name().to_vec(), entry.file_type()));
        }
    }
    drop(list);

    for (name, file_type) in entries {
        let file_type = match file_type {
            Some(t) if t != FileType::Unknown => t,
            // The system did not say while listing: ask, without following.
            _ => match dir.symlink_metadata(&name[..]) {
                Ok(m) => m.file_type(),
                Err(_) => continue, // gone since the listing
            },
        };
        let mut rel = rel_dir.clone();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(&name);
        match file_type {
            FileType::Directory => {
                if ignore.is_ignored_dir(&rel) {
                    continue;
                }
                // Refuses a link (and anything no longer a directory): the
                // entry changed since the listing, so it is skipped.
                if let Ok(sub) = dir.open_dir(&name[..]) {
                    walk_dir(&sub, rel, ignore, out)?;
                }
            }
            FileType::File | FileType::Symlink => {
                if !ignore.is_ignored(&rel)
                    && let Some(out) = out.as_deref_mut()
                {
                    out.insert(rel);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Reads all of an open file.
fn read_handle(handle: &toctou::oscall::OwnedHandle) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = toctou::oscall::io::read(handle, &mut buf)
            .map_err(|e| crate::worktree_fs::fs_err(e.into()))?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::Signature;

    fn sig() -> Signature {
        Signature {
            name: b"T".to_vec(),
            email: b"t@e".to_vec(),
            time: 0,
            tz: b"+0000".to_vec(),
        }
    }

    #[test]
    fn reports_staged_unstaged_untracked() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-status-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();

        // Commit one file.
        std::fs::write(dir.join("committed.txt"), b"v1\n").unwrap();
        repo.add_path("committed.txt").unwrap();
        repo.commit(b"c\n", sig(), sig()).unwrap();
        assert!(status(&repo).unwrap().is_clean());

        // Modify the committed file in the working tree (unstaged).
        std::fs::write(dir.join("committed.txt"), b"v2\n").unwrap();
        // Stage a brand-new file (staged add).
        std::fs::write(dir.join("staged.txt"), b"new\n").unwrap();
        repo.add_path("staged.txt").unwrap();
        // Leave an untracked file.
        std::fs::write(dir.join("untracked.txt"), b"loose\n").unwrap();

        let st = status(&repo).unwrap();
        assert!(
            st.staged
                .iter()
                .any(|(p, c)| p == b"staged.txt" && *c == Change::Added)
        );
        assert!(
            st.unstaged
                .iter()
                .any(|(p, c)| p == b"committed.txt" && *c == Change::Modified)
        );
        assert!(st.untracked.iter().any(|p| p == b"untracked.txt"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gitignore_filters_untracked() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-status-ign-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();

        std::fs::write(dir.join(".gitignore"), b"*.log\nbuild/\n").unwrap();
        std::fs::write(dir.join("keep.txt"), b"k\n").unwrap();
        std::fs::write(dir.join("debug.log"), b"noise\n").unwrap();
        std::fs::create_dir_all(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/out.bin"), b"art\n").unwrap();

        let st = status(&repo).unwrap();
        // The ignored files are absent; the real untracked ones remain.
        assert!(st.untracked.iter().any(|p| p == b"keep.txt"));
        assert!(st.untracked.iter().any(|p| p == b".gitignore"));
        assert!(!st.untracked.iter().any(|p| p == b"debug.log"));
        assert!(!st.untracked.iter().any(|p| p == b"build/out.bin"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_mode_change_and_intent_to_add() {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-status-mode-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("tool.sh"), b"echo\n").unwrap();
        repo.add_path("tool.sh").unwrap();
        repo.commit(b"c\n", sig(), sig()).unwrap();

        // Stage only a mode change (content identical).
        let mut index = repo.index().unwrap();
        index.entries[0].mode = 0o100755;
        // And an intent-to-add placeholder for a new file.
        std::fs::write(dir.join("later.txt"), b"later\n").unwrap();
        let mut ita = index.entries[0].clone();
        ita.path = b"later.txt".to_vec();
        ita.mode = 0o100644;
        ita.id = hash_object(repo.algo(), ObjectType::Blob, b"");
        ita.extended_flags = crate::index::EXT_INTENT_TO_ADD;
        index.entries.push(ita);
        repo.write_index(&index).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("tool.sh");
            let mut perm = std::fs::metadata(&p).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&p, perm).unwrap();
        }

        let st = status(&repo).unwrap();
        assert_eq!(
            st.staged,
            alloc::vec![(b"tool.sh".to_vec(), Change::Modified)]
        );
        // git: " A later.txt" — added in the work tree, nothing staged.
        assert_eq!(
            st.unstaged,
            alloc::vec![(b"later.txt".to_vec(), Change::Added)]
        );
        assert!(st.untracked.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_staged_and_compared_as_links() {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-status-link-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("target.txt"), b"content\n").unwrap();
        std::os::unix::fs::symlink("target.txt", dir.join("link")).unwrap();
        repo.add_path("target.txt").unwrap();
        let id = repo.add_path("link").unwrap();
        // The blob is the link text, the mode 120000.
        assert_eq!(
            id,
            hash_object(repo.algo(), ObjectType::Blob, b"target.txt")
        );
        assert_eq!(repo.index().unwrap().get(b"link").unwrap().mode, 0o120000);
        repo.commit(b"c\n", sig(), sig()).unwrap();
        assert!(status(&repo).unwrap().is_clean());

        // Editing the target does not modify the link; retargeting does.
        std::fs::write(dir.join("target.txt"), b"changed\n").unwrap();
        let st = status(&repo).unwrap();
        assert_eq!(
            st.unstaged,
            alloc::vec![(b"target.txt".to_vec(), Change::Modified)]
        );
        std::fs::remove_file(dir.join("link")).unwrap();
        std::os::unix::fs::symlink("elsewhere", dir.join("link")).unwrap();
        let st = status(&repo).unwrap();
        assert!(st.unstaged.contains(&(b"link".to_vec(), Change::Modified)));
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// A tracked `sub/f` whose directory `sub` is swapped for a symbolic link
    /// to an outside directory holding an identical `f`: git (2.55) reports
    /// ` D sub/f` and `?? sub` — the path is gone from the work tree, and the
    /// link is a new untracked entry. The outside file must never be read:
    /// were it followed, its matching content would hide the deletion.
    #[cfg(unix)]
    #[test]
    fn path_behind_symlinked_directory_is_deleted() {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-status-sublink-{}", core::line!()));
        let outside = std::env::temp_dir().join(alloc::format!(
            "puregit-status-sublink-out-{}",
            core::line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("sub/f"), b"same\n").unwrap();
        repo.add_path("sub/f").unwrap();
        repo.commit(b"c\n", sig(), sig()).unwrap();
        assert!(status(&repo).unwrap().is_clean());

        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        std::fs::write(outside.join("f"), b"same\n").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("sub")).unwrap();

        let st = status(&repo).unwrap();
        assert!(st.staged.is_empty());
        assert_eq!(
            st.unstaged,
            alloc::vec![(b"sub/f".to_vec(), Change::Deleted)]
        );
        assert_eq!(st.untracked, alloc::vec![b"sub".to_vec()]);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn nested_gitignore_and_excludes_file() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-status-ign-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub/gen")).unwrap();
        let repo = Repository::init(&dir).unwrap();

        // A nested `.gitignore` anchors to its own directory and overrides root.
        std::fs::write(dir.join(".gitignore"), b"*.log\n").unwrap();
        std::fs::write(dir.join("sub/.gitignore"), b"/local\ngen/\n!keep.log\n").unwrap();
        for f in [
            "local",
            "sub/local",
            "sub/gen/x",
            "sub/keep.log",
            "sub/a.log",
            "x.tmp",
        ] {
            std::fs::write(dir.join(f), b"x\n").unwrap();
        }
        // A per-user excludes file, named by `core.excludesFile`.
        let excl = dir.join("my-excludes");
        std::fs::write(&excl, b"*.tmp\nmy-excludes\n").unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set("core", None, "excludesFile", excl.to_str().unwrap());
        repo.write_config(&cfg).unwrap();

        let st = status(&repo).unwrap();
        let has = |p: &str| st.untracked.iter().any(|u| u == p.as_bytes());
        assert!(has("local"));
        assert!(has("sub/keep.log"));
        assert!(!has("sub/local"));
        assert!(!has("sub/gen/x"));
        assert!(!has("sub/a.log"));
        assert!(!has("x.tmp"));
        assert!(!has("my-excludes"));

        // The same rules through the public loader, directories included.
        let ig = repo.ignore().unwrap();
        assert!(ig.is_ignored_dir(b"sub/gen"));
        assert!(!ig.is_ignored_dir(b"sub"));
        assert!(ig.is_ignored(b"x.tmp"));
        // ...and without the per-user file.
        let ig = load_ignore_with(&repo, ExcludesFile::None).unwrap();
        assert!(!ig.is_ignored(b"x.tmp"));
        assert!(ig.is_ignored(b"sub/local"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
