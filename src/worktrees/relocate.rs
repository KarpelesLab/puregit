//! The working directory's .git file names its private git directory.
//! That directory has a gitdir file pointing back at .git.
use super::*;
use crate::discovery::path_from_bytes;
use crate::worktree_fs::{fs_err, to_std_file};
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
struct Update<'a> {
    dir: &'a WorkDir,
    file: &'static [u8],
    lock: Vec<u8>,
    pending: bool,
}

impl<'a> Update<'a> {
    fn stage(dir: &'a WorkDir, file: &'static [u8], data: &[u8]) -> Result<Self> {
        let lock = [file, b".lock"].concat();
        let opts = toctou::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o666);
        let handle = dir.root().open_with(&lock[..], &opts).map_err(fs_err)?;
        let update = Self {
            dir,
            file,
            lock,
            pending: true,
        };
        to_std_file(handle).write_all(data)?;
        Ok(update)
    }
    fn publish(mut self) -> Result<()> {
        self.dir.rename(&self.lock, self.file)?;
        self.pending = false;
        Ok(())
    }
}
impl Drop for Update<'_> {
    fn drop(&mut self) {
        if self.pending {
            let _ = self.dir.remove_file(&self.lock);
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

    fn prepare<'a>(
        &'a self,
        path: &Path,
        use_relative: bool,
    ) -> Result<(Option<Update<'a>>, Option<Update<'a>>)> {
        self.prepare_at(path, &self.git_dir, use_relative)
    }

    fn prepare_at<'a>(
        &'a self,
        path: &Path,
        git_dir: &Path,
        use_relative: bool,
    ) -> Result<(Option<Update<'a>>, Option<Update<'a>>)> {
        let front = contents(path, git_dir, b"gitdir: ", use_relative)?;
        let back = contents(git_dir, &path.join(".git"), b"", use_relative)?;
        let gitfile = if self.work.read_file(b".git")?.as_ref() != Some(&front) {
            Some(Update::stage(&self.work, b".git", &front)?)
        } else {
            None
        };
        let gitdir = if self.admin.read_file(b"gitdir")?.as_ref() != Some(&back) {
            Some(Update::stage(&self.admin, b"gitdir", &back)?)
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
        let check_modules = |dir: &WorkDir| -> Result<()> {
            if dir.kind(b"modules")?.is_some() {
                return Err(Error::Io(
                    "cannot relocate a repository containing submodule git directories".into(),
                ));
            }
            Ok(())
        };
        check_modules(&WorkDir::open(&src)?)?;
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
            check_modules(&links.admin)?;
            if !gitfile(&links.work, &root)?.is_some_and(|p| same_path(&p, &admin)) {
                return Err(Error::Io("worktree links do not agree".into()));
            }
            let new_admin = dst.join(admin.strip_prefix(&src).map_err(|_| invalid())?);
            let relative = links
                .admin
                .read_file(b"gitdir")?
                .is_some_and(|s| path_from_bytes(&s).is_relative());
            linked.push((links, root, new_admin, relative));
        }
        // Acquire all locks before moving any user's directory. The handles
        // to administrative files remain valid across the directory rename.
        let main = Update::stage(&work, b".git", &contents(&path, &dst, b"gitdir: ", false)?)?;
        let mut staged = Vec::new();
        for (links, root, admin, relative) in &linked {
            let (front, back) = links.prepare_at(root, admin, *relative)?;
            for update in [front, back].into_iter().flatten() {
                let previous = update.dir.read_file(update.file)?.ok_or_else(invalid)?;
                staged.push((update, previous));
            }
        }
        source
            .root()
            .rename(&from[..], parent.root(), &to[..])
            .map_err(fs_err)?;
        let mut undo = Vec::new();
        let result = (|| {
            for (update, previous) in staged {
                let restore = (update.dir, update.file, previous);
                update.publish()?;
                undo.push(restore);
            }
            main.publish()
        })();
        if result.is_err() && source.kind(&from)?.is_none() {
            parent
                .root()
                .rename(&to[..], source.root(), &from[..])
                .map_err(fs_err)?;
            for (dir, file, data) in undo {
                dir.write_atomic(file, &data, 0o666)?;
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
            if let Some(update) = front {
                update.publish()?;
            }
            if let Some(update) = back {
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
        if let Some(update) = front {
            update.publish()?;
            messages.push(format!("repair: .git file broken: {}", path.display()));
        }
        if let Some(update) = back {
            update.publish()?;
            messages.push(format!(
                "repair: gitdir incorrect: {}",
                git_dir.join("gitdir").display()
            ));
        }
        Ok(messages)
    }
}
