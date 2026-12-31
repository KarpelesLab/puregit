//! Submodules as the repository around them sees them: which commit they are
//! at, and whether they hold work that is recorded nowhere.
//!
//! `status` reports that, and `checkout` lists it with the changes it carries
//! over. How much of it to overlook is up to `submodule.<name>.ignore` (in the
//! configuration or in `.gitmodules`) and `diff.ignoreSubmodules`.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::path::PathBuf;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::repository::Repository;
use crate::status::{StatusOptions, UntrackedFiles, status_with};
use crate::worktree_fs::WorkDir;

/// What to overlook in submodules (git's `--ignore-submodules`), from nothing
/// to everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum IgnoreSubmodules {
    /// Nothing.
    #[default]
    None,
    /// Untracked files in them.
    Untracked,
    /// All uncommitted work in them; only another commit counts.
    Dirty,
    /// Everything about them, down to one that is missing.
    All,
}

impl IgnoreSubmodules {
    /// Reads a setting's value, or that of git's option: `none`, `untracked`,
    /// `dirty` or `all`.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "none" => Self::None,
            "untracked" => Self::Untracked,
            "dirty" => Self::Dirty,
            "all" => Self::All,
            _ => return None,
        })
    }

    /// [`from_name`](Self::from_name) for a value nobody may get wrong.
    fn from_setting(name: &str) -> Result<Self> {
        Self::from_name(name).ok_or_else(|| {
            Error::Config(alloc::format!("bad --ignore-submodules argument: {name}"))
        })
    }

    /// The `diff.ignoreSubmodules` setting of `config`, by default
    /// [`None`](Self::None). A value that is not one is an error.
    pub fn configured(config: &Config) -> Result<Self> {
        match config.get("diff", None, "ignoresubmodules") {
            Some(v) => Self::from_setting(v),
            None => Ok(Self::None),
        }
    }
}

/// How a submodule in the work tree differs from the commit recorded for it. At
/// least one of these is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SubmoduleChange {
    /// Another commit is checked out.
    pub new_commits: bool,
    /// Tracked files are changed, staged or not.
    pub modified_content: bool,
    /// There are files that are neither tracked nor ignored.
    pub untracked_content: bool,
}

/// How much to overlook in each submodule of a repository, by its path.
pub(crate) struct SubmoduleRules {
    /// The rule for all of them, no matter what is configured.
    all: Option<IgnoreSubmodules>,
    /// The rules of single ones.
    single: Vec<(Vec<u8>, IgnoreSubmodules)>,
    /// The rule for the others.
    default: IgnoreSubmodules,
}

impl SubmoduleRules {
    /// Gathers the rules for `repo`: `all` if given, else the configuration,
    /// else `default`.
    pub(crate) fn new(
        repo: &Repository,
        wd: &WorkDir,
        all: Option<IgnoreSubmodules>,
        default: IgnoreSubmodules,
    ) -> Result<SubmoduleRules> {
        let mut single = Vec::new();
        if all.is_none()
            && let Some(modules) = read_modules(repo, wd)?
        {
            let config = repo.effective_config()?;
            for name in modules.subsections("submodule") {
                let get = |c: &Config, key| c.get("submodule", Some(name), key).map(str::to_string);
                let Some(path) = get(&modules, "path") else {
                    continue;
                };
                // The user's own configuration must be right; for a mistake in
                // the shared file, git has but a warning.
                let rule = match get(&config, "ignore") {
                    Some(v) => Some(IgnoreSubmodules::from_setting(&v)?),
                    None => get(&modules, "ignore").and_then(|v| IgnoreSubmodules::from_name(&v)),
                };
                if let Some(rule) = rule {
                    single.push((path.into_bytes(), rule));
                }
            }
        }
        Ok(SubmoduleRules {
            all,
            single,
            default,
        })
    }

    /// What to overlook in the submodule at `path`.
    pub(crate) fn at(&self, path: &[u8]) -> IgnoreSubmodules {
        self.all.unwrap_or_else(|| {
            let single = self.single.iter().find(|(p, _)| p == path);
            single.map_or(self.default, |(_, rule)| *rule)
        })
    }
}

/// `.gitmodules`: the file, or if it is gone, the staged one. A malformed one
/// is of no use.
fn read_modules(repo: &Repository, wd: &WorkDir) -> Result<Option<Config>> {
    const FILE: &[u8] = b".gitmodules";
    let content = match wd.read_file(FILE)? {
        Some(content) => content,
        None => match repo.index()?.get(FILE) {
            Some(entry) => repo
                .objects()
                .read_typed(&entry.id, crate::object::ObjectType::Blob)?,
            None => return Ok(None),
        },
    };
    Ok(Config::parse(&String::from_utf8_lossy(&content)).ok())
}

impl Repository {
    /// Opens the submodule checked out at the work-tree path `path`. `None` if
    /// there is no repository right there, or it cannot be opened.
    pub fn submodule(&self, path: &[u8]) -> Option<Repository> {
        let work = self.work_tree()?;
        // Nothing is looked for behind symbolic links.
        let wd = WorkDir::open(work).ok()?;
        let git = [path, b"/.git"].concat();
        let work = work.join(os_path(path)?);
        // Opened as exactly this: a search from there on would go on to the
        // repository around it.
        let git_dir = match wd.kind(&git).ok()?? {
            toctou::oscall::fs::FileType::Directory => work.join(".git"),
            toctou::oscall::fs::FileType::File => {
                let file = wd.read_file(&git).ok()??;
                let target = file.strip_prefix(b"gitdir:")?.trim_ascii();
                // An absolute path replaces the first part.
                work.join(os_path(target)?)
            }
            _ => return None,
        };
        // What points elsewhere for its objects is a linked worktree.
        if !git_dir.join("objects").is_dir() || !git_dir.join("HEAD").is_file() {
            return None;
        }
        let algo = super::detect_algo(&git_dir).ok()?;
        Self::assemble(git_dir, Some(work), algo).ok()
    }

    /// Compares the submodule at `path` with the commit `recorded` for it.
    /// `None` if it is unchanged as far as `ignore` lets it be seen, or not
    /// checked out.
    pub(crate) fn submodule_change(
        &self,
        path: &[u8],
        recorded: &ObjectId,
        ignore: IgnoreSubmodules,
    ) -> Result<Option<SubmoduleChange>> {
        if ignore == IgnoreSubmodules::All {
            return Ok(None);
        }
        let Some(sub) = self.submodule(path) else {
            return Ok(None);
        };
        let mut change = SubmoduleChange {
            // Without any commit, there is no other one either.
            new_commits: sub.head_id().is_ok_and(|head| head != *recorded),
            ..SubmoduleChange::default()
        };
        if ignore < IgnoreSubmodules::Dirty {
            // git runs `git status` in there, with the settings found there.
            let config = sub.effective_config()?;
            let hidden = ["no", "false", "off", "0"];
            let mode = config.get("status", None, "showuntrackedfiles");
            let mut options = StatusOptions::new().with_renames(None);
            if ignore == IgnoreSubmodules::Untracked
                || mode.is_some_and(|m| hidden.iter().any(|h| m.eq_ignore_ascii_case(h)))
            {
                options.untracked = UntrackedFiles::No;
            }
            options.submodule_default = IgnoreSubmodules::configured(&config)?;
            let status = status_with(&sub, &options)?;
            change.modified_content = !status.staged.is_empty() || !status.unmerged.is_empty();
            change.untracked_content = !status.untracked.is_empty();
            for c in &status.unstaged {
                // Untracked files in a submodule's submodule are untracked
                // content here, too, and no more than that.
                let sub = c.submodule;
                change.untracked_content |= sub.is_some_and(|s| s.untracked_content);
                change.modified_content |= sub.is_none_or(|s| s.new_commits || s.modified_content);
            }
        }
        Ok((change != SubmoduleChange::default()).then_some(change))
    }
}

/// A path from bytes, as the system wants it.
fn os_path(path: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(path).ok().map(PathBuf::from)
    }
}
