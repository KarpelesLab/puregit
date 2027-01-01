//! The worktrees of a repository (`git worktree`).
//!
//! Besides the *main* worktree, a repository can have any number of *linked*
//! ones, each with a branch or commit of its own checked out and all sharing
//! one object store and one set of branches. What a linked worktree has to
//! itself is kept in `worktrees/<name>/` in the common directory; see
//! [`crate::discovery`] for how the parts are found from one another. (Files in
//! the work tree are the subject of [`crate::worktree`].)
//!
//! Sharing branches takes some care, which this module is about as well:
//!
//! - a branch is checked out in one worktree at most. Moving it from another
//!   one would leave the files there out of date without a trace;
//! - an object is needed if *any* worktree refers to it. The index and the
//!   detached `HEAD` of a linked worktree are recorded nowhere else.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
mod relocate;
pub(crate) use relocate::ModuleChanges;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::Config;
use crate::discovery::{Location, linked_work_tree, normalize, real_path, same_path};
use crate::error::{Error, Result};
use crate::index::Index;
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::refs::{RefStore, Reference, is_per_worktree_ref};
use crate::repository::{Repository, ResetMode};
use crate::vfs::StdFs;
use crate::worktree_fs::WorkDir;

/// One worktree of a repository, as [`Repository::worktree_list`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Worktree {
    /// Its name below `worktrees/`; `None` for the main worktree.
    pub name: Option<String>,
    /// The root of its work tree. For a main worktree without one (a bare
    /// repository) and for one whose git directory is kept elsewhere (a
    /// submodule), this is the git directory, as in `git worktree list`.
    pub path: PathBuf,
    /// Its own git directory.
    pub git_dir: PathBuf,
    /// Whether this is the main worktree of a bare repository, and so none.
    pub bare: bool,
    /// The commit checked out; `None` on a branch without any.
    pub head: Option<ObjectId>,
    /// The full name of the branch checked out; `None` if `HEAD` is detached.
    pub branch: Option<String>,
    /// The branch that a rebase or bisection will go back to when it is done.
    pub pending: Option<String>,
    /// Set if it is locked against being pruned or removed, with the reason
    /// given for that, which may be empty.
    pub locked: Option<String>,
    /// Set if its files are gone, so that
    /// [`prune_worktrees`](Repository::prune_worktrees) would remove it, with an
    /// explanation. Never set for one that is locked.
    pub prunable: Option<String>,
}

impl Worktree {
    /// Whether the branch `full` (`refs/heads/...`) belongs to this worktree
    /// for now: checked out there, or about to be again.
    pub fn uses(&self, full: &str) -> bool {
        [&self.branch, &self.pending]
            .into_iter()
            .any(|b| b.as_deref() == Some(full))
    }
}

/// What to check out in a new worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeHead {
    /// A branch, which must exist, by its full name (`refs/heads/...`).
    Branch(String),
    /// An unborn local branch with an empty index and no commit.
    Orphan(String),
    /// A commit.
    Detached(ObjectId),
}

/// The worktree [`Repository::create_worktree`] is to make.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NewWorktree {
    /// Where. The directory may exist if it is empty.
    pub path: PathBuf,
    /// What to check out.
    pub head: WorktreeHead,
    /// Whether to write the files at all (default: yes).
    pub checkout: bool,
    /// Write relative links. Enable extensions.relativeWorktrees before use.
    pub relative_paths: bool,
    /// Lock it, for this reason (which may be empty).
    pub lock: Option<String>,
    /// With 1 or more, check out a branch even if another worktree uses it, and
    /// take the place of a registered worktree whose files are gone; with 2 or
    /// more, even if that one is locked.
    pub force: u8,
}

impl NewWorktree {
    /// A worktree at `path`, with everything else as `git worktree add` has it.
    pub fn new(path: impl Into<PathBuf>, head: WorktreeHead) -> Self {
        NewWorktree {
            path: path.into(),
            head,
            checkout: true,
            relative_paths: false,
            lock: None,
            force: 0,
        }
    }
}

/// The files in a git directory, other than refs with a reflog, that name
/// objects an operation in progress or a user may want back.
const FILES_WITH_IDS: [&str; 20] = [
    "NOTES_MERGE_PARTIAL",
    "ORIG_HEAD",
    "FETCH_HEAD",
    "MERGE_HEAD",
    "MERGE_AUTOSTASH",
    "AUTO_MERGE",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "sequencer/head",
    "sequencer/abort-safety",
    "sequencer/start-index",
    "sequencer/step-index",
    "rebase-merge/autostash",
    "rebase-merge/orig-head",
    "rebase-merge/onto",
    "rebase-merge/amend",
    "rebase-apply/autostash",
    "rebase-apply/orig-head",
    "rebase-apply/onto",
];

impl Repository {
    /// Lists the worktrees: the main one, then the linked ones by path. The
    /// result is the same from each of them.
    ///
    /// One whose directory in `worktrees/` does not say where it is is left out.
    pub fn worktree_list(&self) -> Result<Vec<Worktree>> {
        let common = real_path(self.common_dir())?;
        let bare = Location::at(&common)?.is_some_and(|l| l.is_bare());
        let path = match common.file_name() {
            Some(name) if name == ".git" => common.parent().unwrap_or(&common).to_path_buf(),
            _ => common.clone(),
        };
        let mut list = Vec::new();
        for dir in self.linked_git_dirs()? {
            let Some(path) = linked_work_tree(&dir) else {
                continue;
            };
            let locked = match std::fs::read(dir.join("locked")) {
                Ok(reason) => Some(String::from_utf8_lossy(&reason).trim_end().to_string()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                // It is locked, whatever is wrong with the file.
                Err(_) => Some(String::new()),
            };
            let prunable = match locked {
                Some(_) => None,
                None => why_prunable(&dir, None),
            };
            list.push(Worktree {
                name: dir.file_name().map(|n| n.to_string_lossy().into_owned()),
                path: real_path(&path).unwrap_or(path),
                bare: false,
                locked,
                prunable,
                ..self.worktree_at(dir)
            });
        }
        list.sort_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
        let mut main = self.worktree_at(common);
        main.path = path;
        main.bare = bare;
        if bare {
            // Its `HEAD` says which branch to clone; it is not checked out.
            (main.head, main.branch) = (None, None);
        }
        list.insert(0, main);
        Ok(list)
    }

    /// The worktree with the git directory `git_dir`, as far as that tells.
    fn worktree_at(&self, git_dir: PathBuf) -> Worktree {
        let refs = self.refs_of(&git_dir);
        let (head, branch) = match refs.lookup("HEAD") {
            Ok(Reference::Symbolic(name)) => (refs.resolve(&name).ok(), Some(name)),
            Ok(Reference::Direct(id)) => (Some(id), None),
            Err(_) => (None, None),
        };
        let read = |name: &str| {
            let text = std::fs::read(git_dir.join(name)).ok()?;
            Some(String::from_utf8_lossy(&text).trim().to_string())
        };
        let pending = read("rebase-merge/head-name")
            .or_else(|| read("rebase-apply/head-name"))
            .filter(|name| name.starts_with("refs/heads/"))
            .or_else(|| {
                read("BISECT_LOG")?;
                read("BISECT_START").map(|name| alloc::format!("refs/heads/{name}"))
            });
        Worktree {
            name: None,
            path: git_dir.clone(),
            git_dir,
            bare: false,
            head,
            branch,
            pending,
            locked: None,
            prunable: None,
        }
    }

    /// The ref store of the worktree with the git directory `git_dir`.
    fn refs_of(&self, git_dir: &Path) -> RefStore<StdFs> {
        let common = StdFs::new(self.common_dir());
        RefStore::with_common(StdFs::new(git_dir), common, self.algo())
    }

    /// The directories in `worktrees/`, whatever state they are in.
    fn linked_git_dirs(&self) -> Result<Vec<PathBuf>> {
        // Match the canonical parent checked when opening the paired
        // gitfiles, even for a repository reached through an 8.3 name.
        let entries = match std::fs::read_dir(real_path(self.common_dir())?.join("worktrees")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                out.push(entry.path());
            }
        }
        out.sort();
        Ok(out)
    }

    /// Whether `worktree` is the one this repository was opened in.
    pub fn is_current_worktree(&self, worktree: &Worktree) -> bool {
        same_path(self.git_dir(), &worktree.git_dir)
    }

    /// The worktree, other than the current one, that uses the branch `full`
    /// (`refs/heads/...`).
    pub fn branch_used_elsewhere(&self, full: &str) -> Result<Option<Worktree>> {
        Ok((self.worktree_list()?.into_iter())
            .find(|w| w.uses(full) && !self.is_current_worktree(w)))
    }

    /// Fails if another worktree uses the branch `full`.
    pub(crate) fn check_branch_is_free(&self, full: &str) -> Result<()> {
        match self.branch_used_elsewhere(full)? {
            Some(worktree) => Err(already_used(full, &worktree)),
            None => Ok(()),
        }
    }

    /// Finds the worktree that `arg` names: by its path, or by the last
    /// components of it if these are those of no other one.
    pub fn find_worktree(&self, arg: &Path) -> Result<Option<Worktree>> {
        let list = self.worktree_list()?;
        let mut ending = list
            .iter()
            .filter(|w| !arg.as_os_str().is_empty() && w.path.ends_with(arg));
        if let (Some(only), None) = (ending.next(), ending.next()) {
            return Ok(Some(only.clone()));
        }
        let path = match real_path(arg) {
            Ok(path) => path,
            Err(_) => resolve_missing(arg)?,
        };
        Ok(list.into_iter().find(|w| w.path == path))
    }

    /// Makes a linked worktree and checks it out (`git worktree add`), and
    /// returns the repository as opened in there.
    ///
    /// If it fails, nothing is left behind.
    pub fn create_worktree(&self, new: &NewWorktree) -> Result<Repository> {
        let shown = new.path.display();
        let commit = match &new.head {
            WorktreeHead::Branch(full) => Some(self.refs().resolve(full)?),
            WorktreeHead::Detached(id) => Some(*id),
            WorktreeHead::Orphan(full) => {
                if !full.starts_with("refs/heads/") || !crate::refs::is_valid_ref_name(full) {
                    return Err(Error::Io("invalid orphan branch".into()));
                }
                None
            }
        };
        if let Some(commit) = commit {
            self.commit_tree(&commit)?;
        }
        if new.path.as_os_str().is_empty() {
            return Err(Error::Io("'' is not a path for a worktree".into()));
        }
        // An empty directory will do, as will a missing one.
        let existed = std::fs::symlink_metadata(&new.path).is_ok();
        let empty = std::fs::read_dir(&new.path).is_ok_and(|mut dir| dir.next().is_none());
        if existed && !empty {
            return Err(Error::Io(alloc::format!("'{shown}' already exists")));
        }

        // Another one may be registered there, whose files are gone.
        let path = match existed {
            true => real_path(&new.path)?,
            false => resolve_missing(&new.path)?,
        };
        let list = self.worktree_list()?;
        let old = list.iter().find(|w| w.name.is_some() && w.path == path);
        if let Some(old) = old {
            if old.locked.is_some() && new.force < 2 {
                return Err(Error::Io(alloc::format!(
                    "'{shown}' is a missing but locked worktree;\n\
                     use 'add -f -f' to override, or 'unlock' and 'prune' or 'remove' to clear"
                )));
            }
            if new.force < 1 {
                return Err(Error::Io(alloc::format!(
                    "'{shown}' is a missing but already registered worktree;\n\
                     use 'add -f' to override, or 'prune' or 'remove' to clear"
                )));
            }
        }
        if let WorktreeHead::Branch(full) | WorktreeHead::Orphan(full) = &new.head
            && new.force == 0
            && let Some(user) = list.iter().find(|w| w.uses(full))
        {
            return Err(already_used(full, user));
        }
        if let WorktreeHead::Orphan(full) = &new.head
            && self.refs().lookup(full).is_ok()
        {
            let name = &full["refs/heads/".len()..];
            return Err(Error::Io(alloc::format!(
                "a branch named '{name}' already exists"
            )));
        }
        if let Some(old) = old {
            self.forget_worktree(old)?;
        }

        // The first directory created on the way, to be removed on failure.
        let created = (path.ancestors())
            .take_while(|dir| std::fs::symlink_metadata(dir).is_err())
            .last()
            .map(Path::to_path_buf);
        let git_dir = self.new_linked_dir(&path)?;
        let made = self.fill_worktree(new, &path, &git_dir, commit.as_ref());
        if made.is_err() {
            let _ = std::fs::remove_dir_all(&git_dir);
            if let Some(created) = created {
                let _ = std::fs::remove_dir_all(created);
            } else if let Ok(entries) = std::fs::read_dir(&path) {
                // It was there, and empty.
                for entry in entries.flatten() {
                    let _ = match entry.file_type() {
                        Ok(t) if t.is_dir() => std::fs::remove_dir_all(entry.path()),
                        _ => std::fs::remove_file(entry.path()),
                    };
                }
            }
        }
        made
    }

    /// Creates a directory in `worktrees/` for a worktree at `path`, named after
    /// it, with a number added if the name is taken.
    fn new_linked_dir(&self, path: &Path) -> Result<PathBuf> {
        let base = path.file_name().unwrap_or_default().to_string_lossy();
        let base = ref_component(&base);
        let all = real_path(self.common_dir())?.join("worktrees");
        std::fs::create_dir_all(&all)?;
        let mut name = base.clone();
        let mut n = 0;
        loop {
            let dir = all.join(&name);
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    n += 1;
                    name = alloc::format!("{base}{n}");
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Writes everything that makes up the worktree at `path`, with the git
    /// directory `git_dir`.
    fn fill_worktree(
        &self,
        new: &NewWorktree,
        path: &Path,
        git_dir: &Path,
        commit: Option<&ObjectId>,
    ) -> Result<Repository> {
        // Until it is complete, nobody is to take it for an abandoned one.
        let reason = new.lock.as_deref().unwrap_or("initializing");
        write_line(&git_dir.join("locked"), reason.as_bytes())?;
        std::fs::create_dir_all(path)?;
        let path = real_path(path)?;
        let dot_git = path.join(".git");
        let back = relocate::contents(git_dir, &dot_git, b"", new.relative_paths)?;
        WorkDir::open(git_dir)?.write_atomic(b"gitdir", &back, 0o666)?;
        write_line(&git_dir.join("commondir"), b"../..")?;
        std::fs::create_dir_all(git_dir.join("refs"))?;
        let head = match &new.head {
            WorktreeHead::Branch(full) | WorktreeHead::Orphan(full) => {
                Reference::Symbolic(full.clone())
            }
            WorktreeHead::Detached(id) => Reference::Direct(*id),
        };
        if self.refs().is_reftable() {
            RefStore::init_tables(StdFs::new(git_dir), self.algo(), &head)?;
        } else {
            std::fs::write(git_dir.join("HEAD"), head.to_file_contents())?;
        }
        let front = relocate::contents(&path, git_dir, b"gitdir: ", new.relative_paths)?;
        WorkDir::open(&path)?.write_atomic(b".git", &front, 0o666)?;

        // Settings of this worktree apply to the new one too, other than those
        // about the place of this one.
        if self
            .config()?
            .get_bool("extensions", None, "worktreeconfig")
            == Some(true)
            && let Ok(text) = std::fs::read(self.git_dir().join("config.worktree"))
        {
            let mut config = Config::parse(&String::from_utf8_lossy(&text))?;
            config.unset("core", None, "bare");
            config.unset("core", None, "worktree");
            std::fs::write(git_dir.join("config.worktree"), config.serialize())?;
        }

        let location = Location::at(&path)?
            .ok_or_else(|| Error::Io(alloc::format!("no worktree at {}", path.display())))?;
        let mut made = Repository::open_at(location)?;
        made.notices = self.notices.clone();
        if let Some(commit) = commit {
            made.write_reflog("HEAD", &ObjectId::zero(self.algo()), commit, "");
            if new.checkout {
                made.reset_to(ResetMode::Hard, commit, "HEAD")?;
            }
        } else if new.checkout {
            made.write_index(&crate::index::Index::new(self.algo()))?;
        }
        if new.lock.is_none() {
            std::fs::remove_file(git_dir.join("locked"))?;
        } else if reason.is_empty() {
            std::fs::write(git_dir.join("locked"), b"")?;
        }
        Ok(made)
    }

    /// Deletes a linked worktree with its files (`git worktree remove`).
    ///
    /// One that is not clean — ignored files do not matter — is removed only
    /// with a `force` of 1 or more, one that is locked only with 2 or more. If
    /// the files are gone already, the rest is cleaned up.
    pub fn remove_worktree(&self, worktree: &Worktree, force: u8) -> Result<()> {
        let shown = worktree.path.display();
        if worktree.name.is_none() {
            return Err(Error::Io(alloc::format!(
                "'{shown}' is a main working tree"
            )));
        }
        if let Some(reason) = &worktree.locked
            && force < 2
        {
            let how = "use 'remove -f -f' to override or unlock first";
            return Err(Error::Io(match reason.as_str() {
                "" => alloc::format!("cannot remove a locked working tree;\n{how}"),
                _ => alloc::format!(
                    "cannot remove a locked working tree, lock reason: {reason}\n{how}"
                ),
            }));
        }
        if std::fs::symlink_metadata(&worktree.path).is_ok() {
            // Whatever is there now must be the worktree in question.
            let invalid = |why: String| {
                Error::Io(alloc::format!(
                    "validation failed, cannot remove working tree: {why}"
                ))
            };
            let dot_git = worktree.path.join(".git");
            if std::fs::symlink_metadata(&dot_git).is_err() {
                return Err(invalid(alloc::format!(
                    "'{}' does not exist",
                    dot_git.display()
                )));
            }
            let there = Location::at(&worktree.path)
                .ok()
                .flatten()
                .filter(|l| l.gitfile().is_some() && same_path(l.git_dir(), &worktree.git_dir))
                .ok_or_else(|| {
                    invalid(alloc::format!(
                        "'{}' does not point back to '{}'",
                        dot_git.display(),
                        worktree.git_dir.display()
                    ))
                })?;
            if force == 0 {
                let mut modules = std::fs::read_dir(worktree.git_dir.join("modules"));
                if modules.as_mut().is_ok_and(|dir| dir.next().is_some()) {
                    return Err(Error::Io(
                        "working trees containing submodules cannot be moved or removed".into(),
                    ));
                }
                let options = crate::status::StatusOptions::default();
                let there = Repository::open_at(there)?;
                if !crate::status::status_with(&there, &options)?.is_clean() {
                    return Err(Error::Io(alloc::format!(
                        "'{shown}' contains modified or untracked files, \
                         use --force to delete it"
                    )));
                }
            }
            if self.common_dir().starts_with(&worktree.path) {
                return Err(invalid(alloc::format!(
                    "the repository itself is in '{shown}'"
                )));
            }
            std::fs::remove_dir_all(&worktree.path)
                .map_err(|e| Error::Io(alloc::format!("failed to delete '{shown}': {e}")))?;
        }
        self.forget_worktree(worktree)
    }

    /// Deletes the git directory of a linked worktree.
    fn forget_worktree(&self, worktree: &Worktree) -> Result<()> {
        if worktree.name.is_none() {
            return Err(Error::Io("the main worktree cannot be removed".into()));
        }
        std::fs::remove_dir_all(&worktree.git_dir)?;
        // Succeeds only if that was the last one.
        let _ = std::fs::remove_dir(self.common_dir().join("worktrees"));
        Ok(())
    }

    /// Cleans up after the worktrees whose files are gone (`git worktree prune`)
    /// and returns the name of each with an explanation. Locked ones are kept,
    /// and with `expire`, so are those used after that time. With `dry_run`,
    /// they are only listed.
    pub fn prune_worktrees(
        &self,
        expire: Option<SystemTime>,
        dry_run: bool,
    ) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        for dir in self.linked_git_dirs()? {
            if std::fs::symlink_metadata(dir.join("locked")).is_ok() {
                continue;
            }
            let Some(why) = why_prunable(&dir, expire) else {
                continue;
            };
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            out.push((name.into_owned(), why));
            if !dry_run {
                std::fs::remove_dir_all(&dir)?;
            }
        }
        if !dry_run {
            let _ = std::fs::remove_dir(self.common_dir().join("worktrees"));
        }
        Ok(out)
    }

    /// Protects a linked worktree from being pruned or removed, for `reason`
    /// (which may be empty).
    pub fn lock_worktree(&self, worktree: &Worktree, reason: &str) -> Result<()> {
        if worktree.name.is_none() {
            return Err(Error::Io(
                "The main working tree cannot be locked or unlocked".into(),
            ));
        }
        if let Some(old) = &worktree.locked {
            let shown = worktree.path.display();
            return Err(Error::Io(match old.as_str() {
                "" => alloc::format!("'{shown}' is already locked"),
                _ => alloc::format!("'{shown}' is already locked, reason: {old}"),
            }));
        }
        let file = worktree.git_dir.join("locked");
        match reason {
            "" => Ok(std::fs::write(file, b"")?),
            _ => write_line(&file, reason.as_bytes()),
        }
    }

    /// Undoes [`lock_worktree`](Self::lock_worktree).
    pub fn unlock_worktree(&self, worktree: &Worktree) -> Result<()> {
        if worktree.name.is_none() {
            return Err(Error::Io(
                "The main working tree cannot be locked or unlocked".into(),
            ));
        }
        if worktree.locked.is_none() {
            let shown = worktree.path.display();
            return Err(Error::Io(alloc::format!("'{shown}' is not locked")));
        }
        Ok(std::fs::remove_file(worktree.git_dir.join("locked"))?)
    }

    /// The objects everything that is in use can be reached from, in all
    /// worktrees: the refs, each `HEAD`, what is staged in each index, and what
    /// the reflogs remember, as far as that still exists.
    ///
    /// Fails if one of these cannot be read, as it is then not known what is in
    /// use.
    pub(crate) fn roots(&self) -> Result<Vec<ObjectId>> {
        self.roots_for_check(true, true, None)
    }

    pub(crate) fn roots_for_check(
        &self,
        reflogs: bool,
        cache: bool,
        mut blobs: Option<&mut Vec<ObjectId>>,
    ) -> Result<Vec<ObjectId>> {
        let mut roots: Vec<ObjectId> = self.refs().list()?.into_values().collect();
        let mut remembered = Vec::new();
        // The regular index is visited in the worktree loop. Only an
        // alternate index can contribute extra roots here. Its shared
        // base still lives in the worktree's private git directory.
        let index = self.git_path("index");
        if cache && index != self.git_dir().join("index") {
            self.add_index(&index, self.git_dir(), &mut roots, blobs.as_deref_mut())?;
        }
        for dir in self.git_dirs()? {
            let refs = self.refs_of(&dir);
            match refs.lookup("HEAD") {
                Ok(Reference::Direct(id)) => roots.push(id),
                // Among the refs, unless there is no commit yet.
                Ok(Reference::Symbolic(_)) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
            roots.extend(
                (refs.list()?.into_iter())
                    .filter(|(name, _)| is_per_worktree_ref(name))
                    .map(|(_, id)| id),
            );
            if cache {
                self.add_index(&dir.join("index"), &dir, &mut roots, blobs.as_deref_mut())?;
            }
            if reflogs {
                for log in refs.table_logs()?.into_values() {
                    for line in log.split(|&c| c == b'\n') {
                        remembered.extend(
                            line.split(|&c| c == b' ')
                                .take(2)
                                .filter_map(|hex| self.parse_id(hex)),
                        );
                    }
                }
                self.add_reflogs(&dir.join("logs"), &mut remembered)?;
            }
        }
        roots.extend(
            remembered
                .into_iter()
                .filter(|id| self.objects().contains(id)),
        );
        Ok(roots)
    }

    /// Further objects that a worktree has a use for, though git does not count
    /// them as in use: what `ORIG_HEAD`, `MERGE_HEAD` and the like name. Git
    /// leaves them alone for being recent.
    pub(crate) fn recent_roots(&self) -> Result<Vec<ObjectId>> {
        let mut out = Vec::new();
        for dir in self.git_dirs()? {
            let dir = WorkDir::open(&dir)?;
            for name in FILES_WITH_IDS {
                let Some(text) = dir.read_file(name.as_bytes())? else {
                    continue;
                };
                out.extend(
                    text.split(|&b| b == b'\n').filter_map(|line| {
                        self.parse_id(line.split(u8::is_ascii_whitespace).next()?)
                    }),
                );
            }
        }
        out.retain(|id| self.objects().contains(id));
        Ok(out)
    }

    /// The git directory of every worktree, the common one first.
    pub(crate) fn git_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut dirs = alloc::vec![self.common_dir().to_path_buf()];
        dirs.extend(self.linked_git_dirs()?);
        Ok(dirs)
    }

    fn parse_id(&self, hex: &[u8]) -> Option<ObjectId> {
        let id = ObjectId::from_hex(self.algo(), core::str::from_utf8(hex).ok()?).ok()?;
        (!id.is_zero()).then_some(id)
    }

    /// Adds the objects staged in the index `file`, which may be missing.
    fn add_index(
        &self,
        file: &Path,
        admin: &Path,
        out: &mut Vec<ObjectId>,
        mut blobs: Option<&mut Vec<ObjectId>>,
    ) -> Result<()> {
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::Io(alloc::format!("{}: {e}", file.display()))),
        };
        let index = Index::parse_with_shared(self.algo(), &bytes, |id| {
            crate::repository::split_index::read_shared(&WorkDir::open(admin)?, id)
        })?;
        for e in &index.entries {
            // The commit of a submodule is in another repository, and the
            // empty blob of `add -N` need not exist.
            let elsewhere = e.mode & 0o170000 == 0o160000;
            let intent = e.extended_flags & crate::index::EXT_INTENT_TO_ADD != 0;
            if elsewhere || intent {
                continue;
            }
            if !e.is_sparse_directory()
                && let Some(ids) = blobs.as_deref_mut()
            {
                ids.push(e.id);
            } else {
                out.push(e.id);
            }
        }
        Ok(())
    }

    /// Adds every id in the reflogs below the directory `dir`.
    fn add_reflogs(&self, dir: &Path, out: &mut Vec<ObjectId>) -> Result<()> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                self.add_reflogs(&entry.path(), out)?;
                continue;
            }
            for line in std::fs::read(entry.path())?.split(|&b| b == b'\n') {
                let ids = line.split(|&b| b == b' ').take(2);
                out.extend(ids.filter_map(|hex| self.parse_id(hex)));
            }
        }
        Ok(())
    }
}

/// The refusal to touch the branch `full`, which `worktree` uses.
fn already_used(full: &str, worktree: &Worktree) -> Error {
    Error::Reference(alloc::format!(
        "'{}' is already used by worktree at '{}'",
        full.strip_prefix("refs/heads/").unwrap_or(full),
        String::from_utf8_lossy(&path_to_bytes(&worktree.path))
    ))
}

/// Why the linked worktree with the git directory `dir` is of no use any more,
/// if so. It is not if it was used after the time `expire`.
fn why_prunable(dir: &Path, expire: Option<SystemTime>) -> Option<String> {
    match std::fs::metadata(dir.join("gitdir")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Some("gitdir file does not exist".into());
        }
        // No telling: leave it alone.
        Err(_) => return None,
        Ok(_) => {}
    }
    let Some(work) = linked_work_tree(dir) else {
        return Some("invalid gitdir file".into());
    };
    if work.join(".git").try_exists().unwrap_or(true) {
        return None;
    }
    if let Some(expire) = expire
        && let Ok(used) = std::fs::metadata(dir.join("index")).and_then(|m| m.modified())
        && used > expire
    {
        return None;
    }
    Some("gitdir file points to non-existent location".into())
}

/// The real path that `path`, which does not exist, will have.
fn resolve_missing(path: &Path) -> Result<PathBuf> {
    let path = normalize(&std::path::absolute(path)?);
    for dir in path.ancestors() {
        if let Ok(real) = real_path(dir)
            && let Ok(rest) = path.strip_prefix(dir)
        {
            return Ok(match rest.as_os_str().is_empty() {
                true => real,
                false => real.join(rest),
            });
        }
    }
    Ok(path)
}

/// Turns `name` into something that can be part of a ref name, as the refs of a
/// worktree can be named `worktrees/<name>/...` from others.
fn ref_component(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        match c {
            '.' if out.ends_with('.') => {}
            '{' if out.ends_with('@') => out.push('-'),
            c if c.is_ascii_control() || " ~^:?*[\\/".contains(c) => out.push('-'),
            c => out.push(c),
        }
    }
    while let Some(rest) = out.strip_suffix(".lock") {
        out.truncate(rest.len());
    }
    if out.starts_with('.') {
        out.replace_range(..1, "-");
    }
    if out.is_empty() {
        out.push_str("worktree");
    }
    out
}

/// The bytes of `path` as git's files have it, with `/` on Windows too.
pub(crate) fn path_to_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

fn write_line(file: &Path, line: &[u8]) -> Result<()> {
    Ok(std::fs::write(file, [line, b"\n"].concat())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{ObjectType, Signature};

    fn sig() -> Signature {
        Signature {
            name: b"T".to_vec(),
            email: b"t@example.com".to_vec(),
            time: 1_700_000_000,
            tz: b"+0000".to_vec(),
        }
    }

    /// A repository in `<dir>/main` with one commit.
    fn scratch(name: &str) -> (PathBuf, Repository, ObjectId) {
        let dir = std::env::temp_dir().join(alloc::format!(
            "puregit-worktrees-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = real_path(&dir).unwrap();
        let repo = Repository::init(dir.join("main")).unwrap();
        std::fs::write(dir.join("main/a"), "a\n").unwrap();
        repo.add_path("a").unwrap();
        let id = repo.commit(b"one\n", sig(), sig()).unwrap();
        (dir, repo, id)
    }

    #[test]
    fn a_linked_worktree_leaves_the_main_one_alone() {
        let (dir, main, one) = scratch("apart");
        main.create_branch("side", None).unwrap();
        let head = WorktreeHead::Branch("refs/heads/side".into());
        // Inside the main checkout, where it could be mistaken for that.
        let new = NewWorktree::new(dir.join("main/wt"), head);
        main.create_worktree(&new).unwrap();
        let wt = Repository::open(dir.join("main/wt")).unwrap();
        assert_eq!(wt.common_dir(), main.git_dir());
        assert_ne!(wt.git_dir(), main.git_dir());
        assert!(crate::status::status(&wt).unwrap().is_clean());

        std::fs::write(dir.join("main/wt/a"), "b\n").unwrap();
        wt.add_path("a").unwrap();
        let two = wt.commit(b"two\n", sig(), sig()).unwrap();
        assert_eq!(wt.head_id().unwrap(), two);
        assert_eq!(main.head_id().unwrap(), one);
        // Objects and branches are shared.
        assert_eq!(main.refs().resolve("refs/heads/side").unwrap(), two);
        assert!(main.objects().contains(&two));
        assert_eq!(main.refs().resolve("worktrees/wt/HEAD").unwrap(), two);
        assert_eq!(wt.refs().resolve("main-worktree/HEAD").unwrap(), one);
        let log = |repo: &Repository, name: &str| {
            let text = std::fs::read_to_string(repo.reflog_path(name)).unwrap();
            text.contains("commit: two")
        };
        assert!(log(&wt, "HEAD") && !log(&main, "HEAD"));
        assert!(log(&main, "refs/heads/side"));
        assert_eq!(main.index().unwrap().entries[0].id, {
            crate::hash::hash_object(main.algo(), ObjectType::Blob, b"a\n")
        });

        // Neither takes the branch of the other.
        assert!(main.checkout("side").is_err());
        assert!(wt.checkout("main").is_err());
        assert_eq!(main.head_id().unwrap(), one);
        // Both see the same list.
        let list = main.worktree_list().unwrap();
        assert_eq!(list, wt.worktree_list().unwrap());
        assert_eq!(list.len(), 2);
        assert!(main.is_current_worktree(&list[0]) && wt.is_current_worktree(&list[1]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_keeps_what_any_worktree_uses() {
        let (dir, mut main, one) = scratch("roots");
        let new = NewWorktree::new(dir.join("wt"), WorktreeHead::Detached(one));
        let wt = main.create_worktree(&new).unwrap();
        // A commit only the detached HEAD has, one only its reflog has, and a
        // blob that is just staged.
        std::fs::write(dir.join("wt/a"), "b\n").unwrap();
        wt.add_path("a").unwrap();
        let kept = wt.commit(b"two\n", sig(), sig()).unwrap();
        wt.reset(ResetMode::Hard, &one).unwrap();
        std::fs::write(dir.join("wt/a"), "c\n").unwrap();
        wt.add_path("a").unwrap();
        let detached = wt.commit(b"three\n", sig(), sig()).unwrap();
        std::fs::write(dir.join("wt/new"), "staged\n").unwrap();
        let staged = wt.add_path("new").unwrap();
        let own = "refs/worktree/mine";
        let loose = main.write_object(ObjectType::Blob, b"by ref\n").unwrap();
        wt.refs().update(own, &Reference::Direct(loose)).unwrap();
        assert!(main.refs().resolve(own).is_err());
        let stray = main.write_object(ObjectType::Blob, b"stray\n").unwrap();

        assert_eq!(main.prune().unwrap(), 1);
        for id in [kept, detached, staged, loose] {
            assert!(main.objects().contains(&id));
        }
        assert!(!main.objects().contains(&stray));

        // If it cannot be known what a worktree uses, nothing is deleted.
        let stray = main.write_object(ObjectType::Blob, b"stray\n").unwrap();
        std::fs::write(wt.git_dir().join("index"), "garbage").unwrap();
        assert!(main.prune().is_err());
        assert!(main.objects().contains(&stray));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_lock_and_prune() {
        let (dir, main, one) = scratch("remove");
        let add = |name: &str| {
            let new = NewWorktree::new(dir.join(name), WorktreeHead::Detached(one));
            main.create_worktree(&new).unwrap();
        };
        let find = |name: &str| main.find_worktree(&dir.join(name)).unwrap();
        add("x/same");
        add("y/same");
        let (x, y) = (find("x/same").unwrap(), find("y/same").unwrap());
        assert_eq!(
            (x.name.as_deref(), y.name.as_deref()),
            (Some("same"), Some("same1"))
        );
        assert!(main.find_worktree(Path::new("same")).unwrap().is_none());
        assert_eq!(
            main.find_worktree(Path::new("y/same")).unwrap(),
            find("y/same")
        );

        std::fs::write(dir.join("x/same/new"), "").unwrap();
        assert!(main.remove_worktree(&x, 0).is_err());
        main.lock_worktree(&x, "why").unwrap();
        let x = find("x/same").unwrap();
        assert_eq!(x.locked.as_deref(), Some("why"));
        assert!(main.remove_worktree(&x, 1).is_err());
        main.unlock_worktree(&x).unwrap();
        let x = find("x/same").unwrap();
        main.remove_worktree(&x, 1).unwrap();
        assert!(!x.path.exists() && !x.git_dir.exists());

        // Something else is in its place: it is not deleted.
        std::fs::remove_dir_all(&y.path).unwrap();
        std::fs::create_dir(&y.path).unwrap();
        std::fs::write(y.path.join("precious"), "").unwrap();
        assert!(main.remove_worktree(&y, 2).is_err());
        assert!(y.path.join("precious").exists());

        assert!(find("y/same").unwrap().prunable.is_some());
        assert_eq!(main.prune_worktrees(None, true).unwrap().len(), 1);
        assert!(find("y/same").is_some());
        let long_ago = SystemTime::now() - std::time::Duration::from_secs(3600);
        assert!(
            main.prune_worktrees(Some(long_ago), false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(main.prune_worktrees(None, false).unwrap().len(), 1);
        assert!(find("y/same").is_none());

        let list = main.worktree_list().unwrap();
        assert!(main.remove_worktree(&list[0], 2).is_err());
        assert!(dir.join("main/a").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_worktree_leaves_nothing() {
        let (dir, main, one) = scratch("failed");
        let blob = main.write_object(ObjectType::Blob, b"x").unwrap();
        let add = |path: &str, head| main.create_worktree(&NewWorktree::new(dir.join(path), head));
        assert!(add("p/q", WorktreeHead::Detached(blob)).is_err());
        assert!(add("main", WorktreeHead::Detached(one)).is_err());
        assert!(add("p/q", WorktreeHead::Branch("refs/heads/main".into())).is_err());
        assert!(!dir.join("p").exists());
        assert!(!dir.join("main/.git/worktrees").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_fit_into_refs() {
        for (path, name) in [
            ("wt", "wt"),
            ("sp ace~x.lock", "sp-ace-x"),
            ("..d", "-d"),
            ("d.", "d."),
            ("a@{b", "a@-b"),
            ("", "worktree"),
        ] {
            assert_eq!(ref_component(path), name);
        }
    }
}
