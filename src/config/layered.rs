//! The configuration a command acts on: the system's, the user's and the
//! repository's files, one on top of the other.
//!
//! [`Config`](super::Config) is one file's worth of settings, which is what
//! `Repository::config` reads and `Repository::write_config` writes. This
//! std-only module finds the other files, as `git-config(1)` describes, and
//! chains everything into a single `Config`, lowest precedence first — so that
//! `get` answers with the setting that wins and `get_all` lists them all:
//!
//! 1. the system file: `$GIT_CONFIG_SYSTEM`, by default `/etc/gitconfig`, or on
//!    Windows `etc\gitconfig` in the usual place of a Git for Windows
//!    installation. Not read if `$GIT_CONFIG_NOSYSTEM` is true;
//! 2. the user's: `$GIT_CONFIG_GLOBAL`, by default both
//!    `$XDG_CONFIG_HOME/git/config` (`~/.config/git/config`) and `~/.gitconfig`;
//! 3. the repository's `config`, which all its worktrees share, and then, if
//!    `extensions.worktreeConfig` is set in it, this worktree's own
//!    `config.worktree`.
//!
//! `include.path` puts another file in place of the setting naming it, and
//! `includeIf.<condition>.path` does so if the condition holds: `gitdir:`,
//! `gitdir/i:`, `hasconfig:remote.*.url:` and `onbranch:` are known, any other condition is false.
//!
//! A file that is missing, cannot be read or does not parse is skipped, except
//! that the repository's own must parse. Git refuses to run on a malformed
//! user file; what such a file has to say about ignore rules or the display of
//! a status is not worth failing for here. Including files in circles is an
//! error, though, since there is no telling what was meant.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{Config, Key};
use crate::error::{Error, Result};
use crate::ignore::{Case, glob_path};
use crate::refs::Reference;
use crate::repository::Repository;

/// How deep files may include each other, as in git.
const MAX_INCLUDE_DEPTH: usize = 10;

/// Where the files outside the repository are, according to the environment.
#[derive(Debug, Default)]
pub(crate) struct Places {
    /// The user's home directory.
    home: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME`, by default `.config` in the home directory.
    xdg: Option<PathBuf>,
    /// The system configuration file, unless turned off.
    system: Option<PathBuf>,
    /// The user's configuration files, lowest precedence first.
    global: Vec<PathBuf>,
    /// The system attributes file, unless turned off.
    system_attributes: Option<PathBuf>,
}

impl Config {
    /// Load settings together with one source per entry in iteration order.
    /// Command-scope settings have no file name.
    pub fn with_origins(repo: Option<&Repository>) -> Result<(Self, Vec<Option<PathBuf>>)> {
        Places::current().load(repo, true)
    }

    /// All user config paths in lookup order, including missing files.
    pub fn global_files() -> Vec<PathBuf> {
        Places::current().global
    }

    /// System configuration and attributes paths, unless disabled.
    pub fn system_paths() -> (Option<PathBuf>, Option<PathBuf>) {
        let places = Places::current();
        (places.system, places.system_attributes)
    }

    /// The user config file to edit. Prefer an existing XDG file if the
    /// traditional file does not exist.
    pub fn global_file() -> Option<PathBuf> {
        let places = Places::current();
        places
            .global
            .iter()
            .rev()
            .find(|p| p.exists())
            .or(places.global.last())
            .cloned()
    }

    /// The system config selected for explicit reads and edits.
    pub fn system_file() -> Option<PathBuf> {
        Places::from_vars(|key| {
            if key == "GIT_CONFIG_NOSYSTEM" {
                None
            } else {
                std::env::var_os(key)
            }
        })
        .system
    }
}

impl Places {
    /// The places this process is to use. This crate's unit tests use none:
    /// they share a process, whose environment they cannot safely change, and
    /// must not depend on the machine they run on.
    pub(crate) fn current() -> Places {
        if cfg!(test) {
            return Places::default();
        }
        Places::from_vars(|name| std::env::var_os(name))
    }

    /// The places the environment variables `var` looks up stand for.
    fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Places {
        // Unset and empty are the same, except where an empty value is how to
        // say "no file".
        let path = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let is_true = |name: &str| {
            var(name).is_some_and(|v| {
                !["", "false", "no", "off", "0"]
                    .iter()
                    .any(|f| v.eq_ignore_ascii_case(f))
            })
        };
        let etc = if cfg!(windows) {
            path("ProgramFiles").map(|p| p.join("Git").join("etc"))
        } else {
            Some(PathBuf::from("/etc"))
        };
        let home = path("HOME").or_else(|| path("USERPROFILE"));
        let xdg = path("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")));
        let system = if is_true("GIT_CONFIG_NOSYSTEM") {
            None
        } else {
            match var("GIT_CONFIG_SYSTEM") {
                Some(file) => Some(PathBuf::from(file)),
                None => etc.as_ref().map(|e| e.join("gitconfig")),
            }
        };
        let global = match var("GIT_CONFIG_GLOBAL") {
            Some(file) => alloc::vec![PathBuf::from(file)],
            None => [
                xdg.as_ref().map(|x| x.join("git").join("config")),
                home.as_ref().map(|h| h.join(".gitconfig")),
            ]
            .into_iter()
            .flatten()
            .collect(),
        };
        let system_attributes = if is_true("GIT_ATTR_NOSYSTEM") {
            None
        } else {
            etc.map(|e| e.join("gitattributes"))
        };
        Places {
            home,
            xdg,
            system,
            global,
            system_attributes,
        }
    }

    /// The system-wide attributes file, which ranks below all others. It need
    /// not exist.
    pub(crate) fn system_attributes(&self) -> Option<&Path> {
        self.system_attributes.as_deref()
    }

    /// Chains all the configuration that applies to `repo`.
    pub(crate) fn config(&self, repo: &Repository) -> Result<Config> {
        Ok(self.load(Some(repo), false)?.0)
    }

    /// Chains the files outside any repository.
    pub(crate) fn user_config(&self) -> Result<Config> {
        Ok(self.load(None, false)?.0)
    }

    fn load(
        &self,
        repo: Option<&Repository>,
        trace: bool,
    ) -> Result<(Config, Vec<Option<PathBuf>>)> {
        let mut loader = Loader {
            places: self,
            git_dirs: repo.map_or_else(Vec::new, git_dirs),
            branch: repo.and_then(|r| match r.head() {
                Ok(Reference::Symbolic(name)) => {
                    name.strip_prefix("refs/heads/").map(str::to_string)
                }
                _ => None,
            }),
            out: Config::new(),
            origins: trace.then(Vec::new),
            urls: None,
            conditional: false,
            needs_urls: false,
        };
        // Only repositories using hasconfig need a second pass. They can
        // match a URL defined *later* in the file or in a higher scope.
        loop {
            for file in self.system.iter().chain(&self.global) {
                loader.file(file, 0)?;
            }
            if let Some(repo) = repo {
                let own = repo.config()?;
                let per_worktree = own.get_bool("extensions", None, "worktreeconfig") == Some(true);
                loader.entries(own, &repo.common_dir().join("config"), 0)?;
                if per_worktree {
                    loader.file(&repo.git_dir().join("config.worktree"), 0)?;
                }
            }
            loader.command_settings()?;
            if !loader.needs_urls || loader.urls.is_some() {
                break;
            }
            loader.urls = Some(
                loader
                    .out
                    .iter()
                    .filter(|(s, sub, n, _)| *s == "remote" && sub.is_some() && *n == "url")
                    .map(|(_, _, _, v)| v.to_string())
                    .collect(),
            );
            loader.out = Config::new();
            if let Some(origins) = loader.origins.as_mut() {
                origins.clear();
            }
        }
        Ok((loader.out, loader.origins.unwrap_or_default()))
    }

    /// The per-user file that the `core.<key>` setting of `config` names,
    /// defaulting to `default_name` in git's directory under
    /// `$XDG_CONFIG_HOME`. Serves `core.excludesFile` (`ignore`) and
    /// `core.attributesFile` (`attributes`). An empty setting means no file; a
    /// relative one is taken from `anchor`.
    pub(crate) fn user_file(
        &self,
        config: &Config,
        anchor: &Path,
        key: &str,
        default_name: &str,
    ) -> Option<PathBuf> {
        match config.get("core", None, key) {
            Some("") => None,
            Some(value) => self.expand(value, anchor),
            None => Some(self.xdg.as_ref()?.join("git").join(default_name)),
        }
    }

    /// A path as written in a configuration file: `~/` is the home directory
    /// (`None` if there is none), and a relative path starts at `anchor`.
    fn expand(&self, value: &str, anchor: &Path) -> Option<PathBuf> {
        match value.strip_prefix("~/") {
            Some(rest) => Some(self.home.as_ref()?.join(rest)),
            None => Some(anchor.join(value)), // an absolute path replaces it
        }
    }
}

/// How `config` (from [`Places::config`]) wants the case of names treated when
/// matching the ignore and attribute patterns of `repo`.
pub(crate) fn case(repo: &Repository, config: &Config) -> Case {
    let fold = config.get_bool("core", None, "ignorecase") == Some(true);
    Case {
        fold_patterns: fold,
        fold_dirs: fold && folds_case(repo.common_dir()),
    }
}

/// Whether the file system disregards case, found out as git does: by looking
/// for the `config` file of `git_dir`, which must exist, under another spelling.
pub(crate) fn folds_case(git_dir: &Path) -> bool {
    git_dir.join("CoNfIg").exists()
}

/// Reads files into one [`Config`], following their includes.
struct Loader<'a> {
    places: &'a Places,
    /// The repository's git directory in the spellings `gitdir:` can match.
    git_dirs: Vec<Vec<u8>>,
    /// The branch checked out, for `onbranch:`.
    branch: Option<String>,
    out: Config,
    origins: Option<Vec<Option<PathBuf>>>,
    urls: Option<Vec<String>>,
    conditional: bool,
    needs_urls: bool,
}

impl Loader<'_> {
    fn command_settings(&mut self) -> Result<()> {
        if cfg!(test) {
            return Ok(());
        }
        let Ok(count) = std::env::var("GIT_CONFIG_COUNT") else {
            return Ok(());
        };
        let count = count
            .parse::<u32>()
            .map_err(|_| Error::Config("bogus count in GIT_CONFIG_COUNT".into()))?;
        for i in 0..count {
            let read = |what: &str| {
                std::env::var(alloc::format!("GIT_CONFIG_{what}_{i}")).map_err(|_| {
                    Error::Config(alloc::format!(
                        "missing config {} GIT_CONFIG_{what}_{i}",
                        what.to_ascii_lowercase()
                    ))
                })
            };
            let key = read("KEY")?;
            let (section, sub, name) = Config::split_key(&key)?;
            self.out.add(section, sub, name, &read("VALUE")?);
            if let Some(origins) = self.origins.as_mut() {
                origins.push(None);
            }
        }
        Ok(())
    }

    /// Appends the settings of `file`, skipping one that is of no use.
    fn file(&mut self, file: &Path, depth: usize) -> Result<()> {
        if depth > MAX_INCLUDE_DEPTH {
            return Err(Error::Config(alloc::format!(
                "exceeded maximum include depth ({MAX_INCLUDE_DEPTH}) at {}; \
                 the files may be including each other",
                file.display()
            )));
        }
        let Ok(bytes) = std::fs::read(file) else {
            return Ok(());
        };
        match Config::parse(&String::from_utf8_lossy(&bytes)) {
            Ok(config) => self.entries(config, file, depth),
            Err(_) => Ok(()),
        }
    }

    /// Appends `config`, which was read from `file`, with each file it includes
    /// right after the setting that says so.
    fn entries(&mut self, config: Config, file: &Path, depth: usize) -> Result<()> {
        for (key, value) in config.entries {
            if self.conditional
                && key.section == "remote"
                && key.subsection.is_some()
                && key.name == "url"
            {
                return Err(Error::Config("remote URLs cannot be configured in files directly or indirectly included by includeIf.hasconfig:remote.*.url".into()));
            }
            let conditional = key.section == "includeif"
                && key.name == "path"
                && key
                    .subsection
                    .as_deref()
                    .is_some_and(|s| s.starts_with("hasconfig:remote.*.url:"));
            self.needs_urls |= conditional;
            if let Some(origins) = self.origins.as_mut() {
                origins.push(Some(file.to_path_buf()));
            }
            let included = self
                .includes(&key, file)
                .then(|| {
                    let dir = file.parent().unwrap_or(Path::new(""));
                    self.places.expand(&value, dir)
                })
                .flatten();
            self.out.entries.push((key, value));
            if let Some(path) = included {
                let was_conditional = self.conditional;
                self.conditional |= conditional;
                self.file(&path, depth + 1)?;
                self.conditional = was_conditional;
            }
        }
        Ok(())
    }

    /// Whether the setting `key` of `file` is an include that applies.
    fn includes(&self, key: &Key, file: &Path) -> bool {
        if key.name != "path" {
            return false;
        }
        match (&key.section[..], &key.subsection) {
            ("include", None) => true,
            ("includeif", Some(condition)) => match condition.split_once(':') {
                Some(("hasconfig", rule)) => {
                    rule.strip_prefix("remote.*.url:").is_some_and(|pattern| {
                        self.urls.as_ref().is_some_and(|urls| {
                            urls.iter().any(|url| {
                                crate::ignore::glob_url(pattern.as_bytes(), url.as_bytes())
                            })
                        })
                    })
                }
                Some(("gitdir", pattern)) => self.in_git_dir(pattern, file, false),
                Some(("gitdir/i", pattern)) => self.in_git_dir(pattern, file, true),
                Some(("onbranch", pattern)) => self.branch.as_ref().is_some_and(|branch| {
                    glob_path(&open_ended(pattern.into()), branch.as_bytes(), false)
                }),
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether the repository's git directory matches the `gitdir:` condition
    /// `pattern` of `file`.
    fn in_git_dir(&self, pattern: &str, file: &Path, fold: bool) -> bool {
        let pattern = if let Some(rest) = pattern.strip_prefix("~/") {
            let Some(home) = &self.places.home else {
                return false;
            };
            [&literal(&slashed(home))[..], b"/", rest.as_bytes()].concat()
        } else if let Some(rest) = pattern.strip_prefix("./") {
            // Relative to the file itself, wherever a link to it may lie.
            let Some(dir) = std::fs::canonicalize(file)
                .ok()
                .and_then(|f| f.parent().map(slashed))
            else {
                return false;
            };
            [&literal(&dir)[..], b"/", rest.as_bytes()].concat()
        } else if pattern.starts_with('/') || Path::new(pattern).is_absolute() {
            pattern.into()
        } else {
            [&b"**/"[..], pattern.as_bytes()].concat()
        };
        let pattern = open_ended(pattern);
        self.git_dirs
            .iter()
            .any(|dir| glob_path(&pattern, dir, fold))
    }
}

/// A pattern ending in `/` stands for everything below.
fn open_ended(mut pattern: Vec<u8>) -> Vec<u8> {
    if pattern.ends_with(b"/") {
        pattern.extend_from_slice(b"**");
    }
    pattern
}

/// Escapes what is special in a glob, so that `path` stands for itself.
fn literal(path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len());
    for &b in path {
        if matches!(b, b'*' | b'?' | b'[' | b'\\') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out
}

/// The absolute path of the git directory, as it was reached and with symbolic
/// links resolved: a condition may go by either.
fn git_dirs(repo: &Repository) -> Vec<Vec<u8>> {
    [
        std::path::absolute(repo.git_dir()),
        std::fs::canonicalize(repo.git_dir()),
    ]
    .into_iter()
    .flatten()
    .map(|p| slashed(&p))
    .collect()
}

/// A path's bytes with `/` between components, and on Windows without the
/// `\\?\` that canonical paths start with there.
fn slashed(path: &Path) -> Vec<u8> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if !cfg!(windows) {
        return bytes.to_vec();
    }
    let bytes = bytes.strip_prefix(br"\\?\").unwrap_or(bytes);
    bytes
        .iter()
        .map(|&b| if b == b'\\' { b'/' } else { b })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The places given a set of environment variables.
    fn places(vars: &[(&str, &Path)]) -> Places {
        Places::from_vars(|name| {
            let (_, value) = vars.iter().find(|(n, _)| *n == name)?;
            Some(value.as_os_str().to_owned())
        })
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(alloc::format!(
            "puregit-layers-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn environment_selects_the_files() {
        let (home, off, on) = (Path::new("h"), Path::new("0"), Path::new("yes"));
        let p = places(&[("HOME", home)]);
        assert_eq!(
            p.global,
            [home.join(".config/git/config"), home.join(".gitconfig")]
        );
        if cfg!(unix) {
            assert_eq!(p.system.as_deref(), Some(Path::new("/etc/gitconfig")));
            assert_eq!(p.system_attributes(), Some(Path::new("/etc/gitattributes")));
        }
        let file = Path::new("f");
        let p = places(&[("GIT_CONFIG_GLOBAL", file), ("GIT_CONFIG_SYSTEM", file)]);
        assert_eq!(p.global, [file]);
        assert_eq!(p.system.as_deref(), Some(file));
        let p = places(&[("GIT_CONFIG_SYSTEM", file), ("GIT_CONFIG_NOSYSTEM", off)]);
        assert_eq!(p.system.as_deref(), Some(file));
        let p = places(&[
            ("GIT_CONFIG_SYSTEM", file),
            ("GIT_CONFIG_NOSYSTEM", on),
            ("GIT_ATTR_NOSYSTEM", on),
        ]);
        assert_eq!((p.system, p.system_attributes), (None, None));
    }

    #[test]
    fn layers_and_includes_apply_in_order() {
        let dir = scratch("order");
        let repo = Repository::init(dir.join("repo")).unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        write("system", "[a]\n\tk = system\n\tonly = system\n");
        write(
            "user",
            "[a]\nk = before\n[include]\npath = inc\npath = missing\n[a]\nk = after\n\
             [includeIf \"gitdir:repo/\"]\npath = bydir\n\
             [includeIf \"gitdir:other/\"]\npath = inc\n\
             [includeIf \"onbranch:ma*\"]\npath = bybranch\n",
        );
        write("inc", "[a]\nk = included\n");
        write("bydir", "[a]\nk = bydir\n");
        write("bybranch", "[a]\nk = bybranch\n");
        let mut own = repo.config().unwrap();
        own.set("a", None, "k", "repository");
        repo.write_config(&own).unwrap();

        let (system, user) = (dir.join("system"), dir.join("user"));
        let vars = [
            ("GIT_CONFIG_SYSTEM", system.as_path()),
            ("GIT_CONFIG_GLOBAL", user.as_path()),
        ];
        let config = places(&vars).config(&repo).unwrap();
        assert_eq!(
            config.get_all("a", None, "k"),
            [
                "system",
                "before",
                "included",
                "after",
                "bydir",
                "bybranch",
                "repository"
            ]
        );
        assert_eq!(config.get("a", None, "only"), Some("system"));

        write("user", "[include]\npath = user\n");
        assert!(places(&vars).config(&repo).is_err());
        // Not a configuration file at all: skipped.
        write("user", "[a\n");
        assert!(places(&vars).config(&repo).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_attributes_rank_lowest() {
        let dir = scratch("attr");
        let repo = Repository::init(dir.join("repo")).unwrap();
        std::fs::write(dir.join("sys"), "*.a filter=lfs\n*.b filter=lfs\n").unwrap();
        std::fs::write(dir.join("user"), "*.b -filter\n").unwrap();
        let mut own = repo.config().unwrap();
        let user = dir.join("user").to_str().unwrap().replace('\\', "/");
        own.set("core", None, "attributesfile", &user);
        repo.write_config(&own).unwrap();
        let places = Places {
            system_attributes: Some(dir.join("sys")),
            ..Places::default()
        };
        let attrs =
            crate::lfs::attribute_files::assemble(&repo, &places, Default::default()).unwrap();
        assert!(attrs.is_lfs(b"x.a") && !attrs.is_lfs(b"x.b"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
