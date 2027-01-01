//! Reconnect checked-out submodules when the worktree or the containing
//! repository moves. Never use a URL or a module name as a filesystem path.
use super::*;
use crate::checkout::WorkCompare;
use crate::object::FileMode;
use crate::oid::HashAlgo;
use crate::repository::{IndexLock, Stage};
use oscall::fs::FileType;

const FILE: &[u8] = b".gitmodules";

struct Edit {
    dir: WorkDir,
    destination: Option<PathBuf>,
    file: &'static [u8],
    before: Vec<u8>,
    after: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct ModuleChanges(Vec<Edit>);

struct Roots<'a> {
    work: &'a WorkDir,
    src: &'a Path,
    dst: &'a Path,
    admin: &'a WorkDir,
    old: &'a Path,
    new: &'a Path,
    algo: HashAlgo,
}

fn invalid() -> Error {
    Error::Io("inconsistent submodule metadata".into())
}

fn text(bytes: &[u8]) -> Result<&str> {
    core::str::from_utf8(bytes).map_err(|_| invalid())
}

impl ModuleChanges {
    pub(super) fn relocate(
        &mut self,
        work: &WorkDir,
        path: &Path,
        old: &Path,
        new: &Path,
        algo: HashAlgo,
    ) -> Result<()> {
        let admin = WorkDir::open(old)?;
        let roots = Roots {
            work,
            src: path,
            dst: path,
            admin: &admin,
            old,
            new,
            algo,
        };
        self.children(&roots, 0)
    }

    fn children(&mut self, roots: &Roots<'_>, depth: usize) -> Result<()> {
        if roots.admin.kind(b"modules")?.is_none() {
            return Ok(());
        }
        if depth >= 64 {
            return Err(Error::Io("too many nested submodules".into()));
        }
        let Some(bytes) = roots.admin.read_file(b"index")? else {
            return Ok(());
        };
        let index = Index::parse_with_shared(roots.algo, &bytes, |id| {
            crate::repository::split_index::read_shared(roots.admin, id)
        })?;
        for e in index.entries {
            if e.mode == 0o160000 && e.stage == 0 {
                self.module(roots, &e.path, &e.path, depth + 1)?;
            }
        }
        Ok(())
    }

    fn module(&mut self, roots: &Roots<'_>, from: &[u8], to: &[u8], depth: usize) -> Result<()> {
        let dot = [from, b"/.git"].concat();
        match roots.work.kind(&dot)? {
            None | Some(FileType::Directory) => return Ok(()),
            Some(FileType::File) => (),
            _ => return Err(invalid()),
        }
        let work = roots.work.subdir(from)?;
        let src = roots.src.join(path_from_bytes(from));
        let dst = roots.dst.join(path_from_bytes(to));
        let old = gitfile(&work, &src)?.ok_or_else(invalid)?;
        let name = old
            .strip_prefix(roots.old.join("modules"))
            .map_err(|_| invalid())?;
        if !crate::index::is_safe_index_path(&path_to_bytes(name)) {
            return Err(invalid());
        }
        let new = roots.new.join("modules").join(name);
        let admin = roots
            .admin
            .subdir(&path_to_bytes(&Path::new("modules").join(name)))?;
        if admin.kind(b"HEAD")? != Some(FileType::File)
            || (old != new && admin.kind(b"worktrees")?.is_some())
        {
            return Err(invalid());
        }
        let before = admin.read_file(b"config")?.ok_or_else(invalid)?;
        let mut config = Config::parse(text(&before)?)?;
        let original = config.get("core", None, "worktree").ok_or_else(invalid)?;
        if normalize(&old.join(original)) != src {
            return Err(invalid());
        }
        self.children(
            &Roots {
                work: &work,
                src: &src,
                dst: &dst,
                admin: &admin,
                old: &old,
                new: &new,
                algo: roots.algo,
            },
            depth,
        )?;
        let back = path_to_bytes(&relative(&new, &dst));
        config.set("core", None, "worktree", text(&back)?);
        let after = config
            .edit_text(text(&before)?, "core.worktree")?
            .into_bytes();
        if after != before {
            self.0.push(Edit {
                dir: admin,
                destination: (cfg!(windows) && old != new).then(|| new.clone()),
                file: b"config",
                before,
                after,
            });
        }
        let before = work.read_file(b".git")?.ok_or_else(invalid)?;
        let after = contents(&dst, &new, b"gitdir: ", true)?;
        if after != before {
            self.0.push(Edit {
                dir: work,
                destination: (cfg!(windows) && src != dst).then_some(dst),
                file: b".git",
                before,
                after,
            });
        }
        Ok(())
    }

    pub(crate) fn moving<S: AsRef<[u8]>, D: AsRef<[u8]>>(
        repo: &Repository,
        index: &Index,
        moves: &[(S, D)],
    ) -> Result<Self> {
        let mut edits = Self::default();
        let mut links = Vec::new();
        for entry in index.entries.iter().filter(|e| e.mode == 0o160000) {
            for (src, dst) in moves {
                if let Some(rest) = entry.path.strip_prefix(src.as_ref())
                    && (rest.is_empty() || rest.starts_with(b"/"))
                {
                    let to = [dst.as_ref(), rest].concat();
                    if !crate::index::is_safe_index_path(&to) || entry.stage != 0 {
                        return Err(invalid());
                    }
                    links.push((entry.path.as_slice(), to));
                }
            }
        }
        if links.is_empty() {
            return Ok(edits);
        }
        let path = real_path(repo.work_tree().ok_or_else(invalid)?)?;
        let wd = WorkDir::open(&path)?;
        let git = real_path(repo.git_dir())?;
        let admin = WorkDir::open(&git)?;
        let roots = Roots {
            work: &wd,
            src: &path,
            dst: &path,
            admin: &admin,
            old: &git,
            new: &git,
            algo: repo.algo(),
        };
        for (from, to) in &links {
            edits.module(&roots, from, to, 0)?;
        }
        let dirty = || {
            Error::Io("Please stage your changes to .gitmodules or stash them to proceed".into())
        };
        let Some(file) = wd.read(FILE)? else {
            if index.get(FILE).is_some() {
                return Err(dirty());
            }
            return Ok(edits);
        };
        let entry = index.get(FILE).ok_or_else(dirty)?;
        if file.mode == FileMode::Symlink
            || !WorkCompare::new(repo)?.matches(
                FILE,
                &file,
                FileMode::from_mode_bits(entry.mode)?,
                &entry.id,
            )?
            || moves
                .iter()
                .any(|(a, b)| a.as_ref() == FILE || b.as_ref() == FILE)
        {
            return Err(dirty());
        }
        let mut after = text(&file.content)?.to_owned();
        let parsed = Config::parse(&after)?;
        let mut updated = parsed.clone();
        for name in parsed.subsections("submodule") {
            let Some(path) = parsed.get("submodule", Some(name), "path") else {
                continue;
            };
            if let Some((_, to)) = links.iter().find(|(from, _)| *from == path.as_bytes()) {
                updated.set("submodule", Some(name), "path", text(to)?);
                after = updated.edit_text(&after, &format!("submodule.{name}.path"))?;
            }
        }
        if after.as_bytes() != file.content {
            edits.0.push(Edit {
                dir: wd,
                destination: None,
                file: FILE,
                before: file.content,
                after: after.into_bytes(),
            });
        }
        Ok(edits)
    }

    // Consume the edits to release their directory handles before moving
    // a containing directory. Updates keep the information for rollback.
    pub(crate) fn stage(self) -> Result<Vec<(Update, Vec<u8>)>> {
        self.0
            .into_iter()
            .map(|edit| {
                let update = Update::stage(
                    &edit.dir,
                    edit.file,
                    edit.after,
                    edit.destination.as_deref(),
                )?;
                if edit.dir.read_file(edit.file)?.as_ref() != Some(&edit.before) {
                    return Err(invalid());
                }
                Ok((update, edit.before))
            })
            .collect()
    }

    pub(crate) fn publish(
        mut staged: Vec<(Update, Vec<u8>)>,
        repo: &Repository,
        index: &mut Index,
        mut lock: IndexLock<'_>,
    ) -> Result<()> {
        let result = (|| {
            for (update, _) in &mut staged {
                update.publish()?;
            }
            if staged.iter().any(|(update, _)| update.file == FILE) {
                repo.stage_paths(index, &[(FILE.to_vec(), Stage::File)].into())?;
            }
            lock.prepare(index)?;
            lock.publish()
        })();
        if result.is_err() {
            for (update, before) in staged.iter().rev() {
                if !update.pending {
                    update.restore(true, before)?;
                }
            }
        }
        result
    }
}

impl Repository {
    /// Check submodule links and unstaged .gitmodules edits before a dry run.
    pub fn check_submodule_moves<S: AsRef<[u8]>, D: AsRef<[u8]>>(
        &self,
        index: &Index,
        moves: &[(S, D)],
    ) -> Result<()> {
        ModuleChanges::moving(self, index, moves).map(drop)
    }
}
