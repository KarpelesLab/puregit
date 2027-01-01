//! The working directory's .git file names its private git directory.
//! That directory has a gitdir file pointing back at .git.
use super::*;
mod modules;
use crate::discovery::path_from_bytes;
use crate::worktree_fs::{fs_err, to_std_file};
pub(crate) use modules::ModuleChanges;
use std::io::Write;

fn relative(from: &Path, to: &Path) -> PathBuf {
    let shared = from
        .components()
        .zip(to.components())
        .take_while(|(a, b)| a == b)
        .count();
    if shared == 0 {
        return to.to_owned();
    }
    let mut path = PathBuf::new();
    for _ in from.components().skip(shared) {
        path.push("..");
    }
    path.extend(to.components().skip(shared));
    path
}

pub(super) fn contents(
    from: &Path,
    to: &Path,
    prefix: &[u8],
    use_relative: bool,
) -> Result<Vec<u8>> {
    let path = if use_relative {
        relative(from, to)
    } else {
        to.to_owned()
    };
    let bytes = path_to_bytes(&path);
    if bytes.contains(&b'\n') || bytes.contains(&b'\r') {
        return Err(Error::Io("invalid worktree path".into()));
    }
    Ok([prefix, &bytes, b"\n"].concat())
}

fn gitfile(work: &WorkDir, root: &Path) -> Result<Option<PathBuf>> {
    let Some(bytes) = work.read_file(b".git")? else {
        return Ok(None);
    };
    let value = bytes
        .strip_prefix(b"gitdir: ")
        .ok_or_else(|| Error::Io("invalid worktree .git file".into()))?;
    let value = value.strip_suffix(b"\n").unwrap_or(value);
    let target = path_from_bytes(value.strip_suffix(b"\r").unwrap_or(value));
    if target.as_os_str().is_empty() {
        return Err(Error::Io("empty gitdir".into()));
    }
    Ok(Some(normalize(&root.join(target))))
}

// Stage both links before moving a directory. Failure to acquire a lock
// leaves the other link untouched, including an existing user's lock.
pub(crate) struct Update {
    #[cfg(not(windows))]
    dir: WorkDir,
    #[cfg(windows)]
    original: PathBuf,
    #[cfg(windows)]
    destination: Option<PathBuf>,
    #[cfg(windows)]
    identity: (u64, u64),
    file: &'static [u8],
    data: Vec<u8>,
    lock: Vec<u8>,
    pending: bool,
}

impl Update {
    fn stage(
        dir: &WorkDir,
        file: &'static [u8],
        data: Vec<u8>,
        _destination: Option<&Path>,
    ) -> Result<Self> {
        #[cfg(windows)]
        let meta = dir.root().metadata().map_err(fs_err)?;
        let mut update = Self {
            #[cfg(not(windows))]
            dir: dir.try_clone()?,
            #[cfg(windows)]
            original: dir.relocation_path().to_owned(),
            #[cfg(windows)]
            destination: _destination.map(Path::to_owned),
            #[cfg(windows)]
            identity: (meta.device(), meta.inode()),
            file,
            data,
            lock: [file, b".lock"].concat(),
            pending: false,
        };
        let opts = toctou::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o666);
        let handle = dir
            .root()
            .open_with(&update.lock[..], &opts)
            .map_err(fs_err)?;
        update.pending = true;
        to_std_file(handle).write_all(&update.data)?;
        Ok(update)
    }

    #[cfg(not(windows))]
    fn directory(&self, _moved: bool) -> Result<&WorkDir> {
        Ok(&self.dir)
    }

    // Windows can reject a directory rename while any child directory is
    // open. Retain the identity instead and verify the reopened directory
    // before touching the lock, both after a move and during rollback.
    #[cfg(windows)]
    fn directory(&self, moved: bool) -> Result<WorkDir> {
        let path = if moved {
            self.destination.as_ref().unwrap_or(&self.original)
        } else {
            &self.original
        };
        let dir = WorkDir::open(path)?;
        let meta = dir.root().metadata().map_err(fs_err)?;
        if self.identity != (meta.device(), meta.inode()) {
            return Err(Error::Io("worktree directory changed during move".into()));
        }
        Ok(dir)
    }

    fn publish(&mut self) -> Result<()> {
        self.directory(true)?.rename(&self.lock, self.file)?;
        self.pending = false;
        Ok(())
    }

    fn restore(&self, moved: bool, previous: &[u8]) -> Result<()> {
        let dir = self.directory(moved)?;
        if dir.read_file(self.file)?.as_ref() == Some(&self.data) {
            dir.write_atomic(self.file, previous, 0o666)?;
        }
        Ok(())
    }
}

impl Drop for Update {
    fn drop(&mut self) {
        if self.pending
            && let Ok(dir) = self.directory(false).or_else(|_| self.directory(true))
        {
            let _ = dir.remove_file(&self.lock);
        }
    }
}

struct Links {
    work: WorkDir,
    admin: WorkDir,
    git_dir: PathBuf,
}

impl Links {
    fn open(repo: &Repository, path: &Path, git_dir: &Path) -> Result<Self> {
        let root = real_path(repo.common_dir())?.join("worktrees");
        if git_dir.parent() != Some(&root)
            || !WorkDir::open(repo.common_dir())?
                .kind(b"worktrees")?
                .is_some_and(|k| k == oscall::fs::FileType::Directory)
            || !WorkDir::open(&root)?
                .kind(&path_to_bytes(Path::new(git_dir.file_name().unwrap())))?
                .is_some_and(|k| k == oscall::fs::FileType::Directory)
        {
            return Err(Error::Io("not a linked worktree of this repository".into()));
        }
        let admin = WorkDir::open(git_dir)?;
        let work = WorkDir::open(path)?;
        if admin
            .read_file(b"commondir")?
            .is_none_or(|s| s.trim_ascii() != b"../..")
            || admin.read_file(b"HEAD")?.is_none()
            || admin
                .kind(b"gitdir")?
                .is_some_and(|k| k != oscall::fs::FileType::File)
            || work
                .kind(b".git")?
                .is_some_and(|k| k != oscall::fs::FileType::File)
        {
            return Err(Error::Io("invalid worktree metadata".into()));
        }
        Ok(Self {
            work,
            admin,
            git_dir: git_dir.to_owned(),
        })
    }

    fn prepare(&self, path: &Path, use_relative: bool) -> Result<(Option<Update>, Option<Update>)> {
        self.prepare_at(path, &self.git_dir, use_relative)
    }

    fn prepare_at(
        &self,
        path: &Path,
        git_dir: &Path,
        use_relative: bool,
    ) -> Result<(Option<Update>, Option<Update>)> {
        let front = contents(path, git_dir, b"gitdir: ", use_relative)?;
        let back = contents(git_dir, &path.join(".git"), b"", use_relative)?;
        let gitfile = if self.work.read_file(b".git")?.as_ref() != Some(&front) {
            Some(Update::stage(&self.work, b".git", front, Some(path))?)
        } else {
            None
        };
        let gitdir = if self.admin.read_file(b"gitdir")?.as_ref() != Some(&back) {
            Some(Update::stage(&self.admin, b"gitdir", back, Some(git_dir))?)
        } else {
            None
        };
        Ok((gitfile, gitdir))
    }
}

impl Repository {
    /// Move the main worktree's metadata on the same filesystem and retarget
    /// its gitfile and linked checkouts. Reopen the repository after the move.
    pub fn separate_git_dir(self, destination: &Path) -> Result<()> {
        use oscall::fs::FileType;
        let invalid = || Error::Io("invalid separate git directory".into());
        let path = real_path(self.work_tree().ok_or_else(invalid)?)?;
        let src = real_path(self.git_dir())?;
        if !same_path(&src, self.common_dir()) {
            return Err(Error::Io("cannot separate a linked worktree".into()));
        }
        let work = WorkDir::open(&path)?;
        match work.kind(b".git")? {
            Some(FileType::Directory) if src == path.join(".git") => (),
            Some(FileType::File) if gitfile(&work, &path)?.is_some_and(|p| same_path(&src, &p)) => {
            }
            _ => return Err(invalid()),
        }
        let dst = resolve_missing(destination)?;
        if dst == path.join(".git") || dst.starts_with(&src) && dst != src || path.starts_with(&src)
        {
            return Err(invalid());
        }
        if src == dst {
            return Ok(());
        }
        let mut modules = ModuleChanges::default();
        modules.relocate(&work, &path, &src, &dst, self.algo())?;
        let source = WorkDir::open(src.parent().ok_or_else(invalid)?)?;
        let parent = WorkDir::open(dst.parent().ok_or_else(invalid)?)?;
        let from = path_to_bytes(Path::new(src.file_name().ok_or_else(invalid)?));
        let to = path_to_bytes(Path::new(dst.file_name().ok_or_else(invalid)?));
        let existed = parent.kind(&to)?;
        if existed.is_some()
            && (existed != Some(FileType::Directory) || !parent.list_dir(&to)?.is_empty())
        {
            return Err(Error::Io(format!(
                "unable to move {} to {}: Directory not empty",
                src.display(),
                dst.display()
            )));
        }
        let mut linked = Vec::new();
        for admin in self.linked_git_dirs()? {
            let admin = real_path(admin)?;
            let root = linked_work_tree(&admin).ok_or_else(invalid)?;
            let links = Links::open(&self, &root, &admin)?;

            if !gitfile(&links.work, &root)?.is_some_and(|p| same_path(&p, &admin)) {
                return Err(Error::Io("worktree links do not agree".into()));
            }
            let new_admin = dst.join(admin.strip_prefix(&src).map_err(|_| invalid())?);
            modules.relocate(&links.work, &root, &admin, &new_admin, self.algo())?;
            let relative = links
                .admin
                .read_file(b"gitdir")?
                .is_some_and(|s| path_from_bytes(&s).is_relative());
            linked.push((links, root, new_admin, relative));
        }
        // Acquire all locks before moving any user's directory.
        let mut main = Update::stage(
            &work,
            b".git",
            contents(&path, &dst, b"gitdir: ", false)?,
            None,
        )?;
        let mut staged = modules.stage()?;
        for (links, root, admin, relative) in &linked {
            let (front, back) = links.prepare_at(root, admin, *relative)?;
            for update in [front, back].into_iter().flatten() {
                let previous = update
                    .directory(false)?
                    .read_file(update.file)?
                    .ok_or_else(invalid)?;
                staged.push((update, previous));
            }
        }
        // Release descendant handles before renaming their ancestor.
        drop((self, linked));
        // Windows cannot rename a directory over an empty directory. Wait
        // until all the locks are held, and restore the empty target on error.
        #[cfg(windows)]
        if existed.is_some() {
            parent.root().remove_dir(&to[..]).map_err(fs_err)?;
        }
        if let Err(e) = source.root().rename(&from[..], parent.root(), &to[..]) {
            #[cfg(windows)]
            if existed.is_some() {
                parent.create_dir_all(&to)?;
            }
            return Err(fs_err(e));
        }
        let result = (|| {
            for (update, _) in &mut staged {
                update.publish()?;
            }
            main.publish()
        })();
        if result.is_err() && source.kind(&from)?.is_none() {
            parent
                .root()
                .rename(&to[..], source.root(), &from[..])
                .map_err(fs_err)?;
            for (update, data) in staged.iter().rev() {
                if !update.pending {
                    update.restore(false, data)?;
                }
            }
            if existed.is_some() {
                parent.create_dir_all(&to)?;
            }
        }
        result
    }

    /// Move an entire linked worktree on the same filesystem, preserving
    /// staged, unstaged, ignored and untracked files. No checkout takes place.
    pub fn move_worktree(
        &self,
        wt: &Worktree,
        destination: &Path,
        force: u8,
        use_relative: bool,
    ) -> Result<()> {
        if wt.name.is_none() {
            return Err(Error::Io(format!(
                "'{}' is a main working tree",
                wt.path.display()
            )));
        }
        if let Some(reason) = &wt.locked
            && force < 2
        {
            let why = if reason.is_empty() {
                String::from(";")
            } else {
                format!(", lock reason: {reason}")
            };
            return Err(Error::Io(format!(
                "cannot move a locked working tree{why}\nuse 'move -f -f' to override or unlock first"
            )));
        }
        let src = &wt.path;
        let links = Links::open(self, src, &wt.git_dir)?;
        if !linked_work_tree(&wt.git_dir).is_some_and(|w| same_path(&w, src))
            || !gitfile(&links.work, src)?.is_some_and(|p| same_path(&p, &wt.git_dir))
        {
            return Err(Error::Io("worktree links do not agree".into()));
        }
        if links.admin.kind(b"modules")?.is_some() {
            return Err(Error::Io(
                "working trees containing submodules cannot be moved".into(),
            ));
        }
        let base = src
            .file_name()
            .ok_or_else(|| Error::Io("invalid worktree path".into()))?;
        let target = if destination.is_dir() {
            destination.join(base)
        } else {
            destination.to_owned()
        };
        let dst = resolve_missing(&target)?;
        if dst.starts_with(src)
            || dst.starts_with(real_path(self.common_dir())?)
            || self
                .worktree_list()?
                .iter()
                .any(|w| same_path(&w.path, &dst))
        {
            return Err(Error::Io(format!("'{}' already exists", target.display())));
        }
        let source = WorkDir::open(src.parent().unwrap())?;
        let parent = WorkDir::open(
            dst.parent()
                .ok_or_else(|| Error::Io("invalid worktree destination".into()))?,
        )?;
        let from = path_to_bytes(Path::new(base));
        let to = path_to_bytes(Path::new(
            dst.file_name()
                .ok_or_else(|| Error::Io("invalid worktree destination".into()))?,
        ));
        if parent.kind(&to)?.is_some() {
            return Err(Error::Io(format!("'{}' already exists", target.display())));
        }
        let (front, back) = links.prepare(&dst, use_relative)?;
        let previous = links
            .work
            .read_file(b".git")?
            .ok_or_else(|| Error::Io("missing .git file".into()))?;
        source
            .root()
            .rename(&from[..], parent.root(), &to[..])
            .map_err(fs_err)?;
        let result = (|| {
            if let Some(mut update) = front {
                update.publish()?;
            }
            if let Some(mut update) = back {
                update.publish()?;
            }
            Ok(())
        })();
        if result.is_err()
            && source.kind(&from)?.is_none()
            && parent
                .root()
                .rename(&to[..], source.root(), &from[..])
                .is_ok()
        {
            links.work.write_atomic(b".git", &previous, 0o666)?;
        }
        result
    }

    /// Reconnect a linked worktree moved by hand. Only recognized gitfiles
    /// and registered private directories are eligible for repair.
    pub fn repair_worktree(&self, path: &Path, use_relative: bool) -> Result<Vec<String>> {
        let path = real_path(path)?;
        if self.work_tree().is_some_and(|p| same_path(p, &path))
            && same_path(self.git_dir(), self.common_dir())
        {
            return Ok(Vec::new());
        }
        let work = WorkDir::open(&path)?;
        let current = gitfile(&work, &path)?;
        let dirs = self.linked_git_dirs()?;
        let by_path = dirs
            .iter()
            .find(|d| linked_work_tree(d).is_some_and(|p| same_path(&p, &path)));
        let by_file = current
            .as_ref()
            .and_then(|p| dirs.iter().find(|d| same_path(d, p)));
        let inferred = current
            .as_ref()
            .filter(|p| {
                !p.exists() && p.parent().and_then(Path::file_name) == Some("worktrees".as_ref())
            })
            .and_then(|p| dirs.iter().find(|d| d.file_name() == p.file_name()));
        let git_dir = by_file
            .or(by_path)
            .or(inferred)
            .ok_or_else(|| Error::Io(format!("not a linked worktree: {}", path.display())))?;
        if by_path.is_some_and(|d| d != git_dir)
            || current.as_ref().is_some_and(|p| {
                !same_path(p, git_dir) && (p.exists() || inferred != Some(git_dir))
            })
            || linked_work_tree(git_dir)
                .is_some_and(|p| !same_path(&p, &path) && p.join(".git").exists())
        {
            return Err(Error::Io(
                "worktree already belongs to another location".into(),
            ));
        }
        let links = Links::open(self, &path, git_dir)?;
        let (front, back) = links.prepare(&path, use_relative)?;
        let mut messages = Vec::new();
        if let Some(mut update) = front {
            update.publish()?;
            messages.push(format!("repair: .git file broken: {}", path.display()));
        }
        if let Some(mut update) = back {
            update.publish()?;
            messages.push(format!(
                "repair: gitdir incorrect: {}",
                git_dir.join("gitdir").display()
            ));
        }
        Ok(messages)
    }
}
