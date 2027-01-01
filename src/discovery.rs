//! Finding the repository a path belongs to.
//!
//! A work tree has its repository in `.git`, which is one of two things
//! (`gitrepository-layout(5)`): the git directory itself, or a file saying
//! `gitdir: <path>`. The latter is found in worktrees made by `git worktree
//! add`, in submodules, and after `git init --separate-git-dir`.
//!
//! The git directory of a *linked worktree* holds what is particular to that
//! worktree: its `HEAD`, index, reflog of `HEAD`, the state of a merge. The rest
//! — objects, branches, configuration — is in the *common directory* that the
//! file `commondir` in it names, which is the git directory of the repository
//! the worktree was made from. Everywhere else the two are the same.
//!
//! There are two ways to look, which differ in what is taken into account:
//!
//! - [`Location::discover`] depends on the path it is given alone, as a library
//!   call should. `Repository::open` uses it.
//! - [`Location::from_environment`] does what the `git` command does, including
//!   the `GIT_*` variables of an [`Environment`].
//!
//! In both a `.git` file that does not lead to a repository is an error. It is
//! never skipped in favour of a repository in a directory further up: a command
//! would then act on something else than what it was started in.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::config::Config;
use crate::error::{Error, Result};

/// A `.git` file larger than this is not one.
const MAX_GITFILE: u64 = 1 << 20;

/// The environment variables described in `git(1)` that say which repository to
/// use, and where its parts are.
///
/// The default is an environment with none of them set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Environment {
    /// `GIT_DIR`: the git directory (or a `gitdir:` file). It is not looked for
    /// then, and the current directory is the root of the work tree, unless
    /// something else is configured.
    pub git_dir: Option<PathBuf>,
    /// `GIT_WORK_TREE`: the root of the work tree.
    pub work_tree: Option<PathBuf>,
    /// `GIT_COMMON_DIR`: the common directory.
    pub common_dir: Option<PathBuf>,
    /// `GIT_INDEX_FILE`: the index. A relative path starts at the root of the
    /// work tree, if the current directory is in it.
    pub index_file: Option<PathBuf>,
    /// `GIT_OBJECT_DIRECTORY`: the directory in the place of `objects`.
    pub object_directory: Option<PathBuf>,
    /// Disable object replacements, as with `GIT_NO_REPLACE_OBJECTS`.
    pub no_replace_objects: bool,
    /// Additional object stores from `GIT_ALTERNATE_OBJECT_DIRECTORIES`.
    pub alternate_object_directories: Vec<PathBuf>,
    /// `GIT_CEILING_DIRECTORIES`: directories not to look in, nor above,
    /// other than the current one. Relative paths are ignored.
    pub ceiling_directories: Vec<PathBuf>,
    /// `GIT_DISCOVERY_ACROSS_FILESYSTEM`: whether to go on looking in a parent
    /// directory on another file system.
    pub across_filesystems: bool,
}

impl Environment {
    /// The environment of this process.
    pub fn from_process() -> Self {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// The environment made up by the variables `var` looks up.
    fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let path = |name: &str| var(name).map(PathBuf::from);
        // For these an empty value is no value; for the others it is an error,
        // reported when it is used.
        let file = |name: &str| path(name).filter(|p| !p.as_os_str().is_empty());
        let mut ceiling_directories = Vec::new();
        // Resolving links may be slow for some directories. Those after an
        // empty entry are to be taken as they are.
        let mut resolve = true;
        for dir in std::env::split_paths(&var("GIT_CEILING_DIRECTORIES").unwrap_or_default()) {
            if dir.as_os_str().is_empty() {
                resolve = false;
            } else if dir.is_absolute() {
                if resolve && let Ok(real) = real_path(&dir) {
                    ceiling_directories.push(real);
                }
                ceiling_directories.push(normalize(&dir));
            }
        }
        Environment {
            git_dir: path("GIT_DIR"),
            work_tree: path("GIT_WORK_TREE"),
            common_dir: file("GIT_COMMON_DIR"),
            index_file: file("GIT_INDEX_FILE"),
            object_directory: file("GIT_OBJECT_DIRECTORY"),
            no_replace_objects: var("GIT_NO_REPLACE_OBJECTS").is_some(),
            alternate_object_directories: crate::odb::alternate_paths(
                var("GIT_ALTERNATE_OBJECT_DIRECTORIES")
                    .unwrap_or_default()
                    .as_encoded_bytes(),
                if cfg!(windows) { b';' } else { b':' },
            )
            .into_iter()
            .map(PathBuf::from)
            .collect(),
            ceiling_directories,
            across_filesystems: var("GIT_DISCOVERY_ACROSS_FILESYSTEM").is_some_and(|v| {
                !["", "false", "no", "off", "0"]
                    .iter()
                    .any(|f| v.eq_ignore_ascii_case(f))
            }),
        }
    }
}

/// Where a repository is. `Repository::open_at` opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    git_dir: PathBuf,
    common_dir: PathBuf,
    linked: bool,
    work_tree: Option<PathBuf>,
    bare: bool,
    gitfile: Option<PathBuf>,
    index_file: Option<PathBuf>,
    object_directory: Option<PathBuf>,
    pub(crate) no_replace_objects: bool,
    pub(crate) alternates: Vec<String>,
}

/// Where the git directory was found, which decides about the work tree.
enum Found<'a> {
    /// As `.git` in this directory.
    In(&'a Path),
    /// It is itself the directory that was looked at.
    Itself,
    /// It was named by `GIT_DIR`, and this is the current directory.
    Named(&'a Path),
}

impl Location {
    /// Finds the repository that `path` is in, looking there and then in each
    /// directory above. `None` if there is none.
    ///
    /// In each directory, a `.git` that is a git directory or a file pointing at
    /// one is accepted, and then the directory itself if it is a git directory.
    /// Found in the latter way, the git directory of a work tree still counts
    /// as that: `path` may lie inside of it.
    ///
    /// The environment is not consulted.
    pub fn discover(path: impl AsRef<Path>) -> Result<Option<Location>> {
        let start = absolute(path.as_ref())?;
        let env = Environment::default();
        for dir in start.ancestors() {
            if let Some(found) = Self::at_with(dir, &env, true)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The repository right at `path` — its work tree's root, or a git directory
    /// — without looking any further. `None` if there is none.
    pub fn at(path: impl AsRef<Path>) -> Result<Option<Location>> {
        Self::at_with(&absolute(path.as_ref())?, &Environment::default(), true)
    }

    /// Finds the repository as the `git` command does when it is started in the
    /// directory `cwd` with the variables `env`. `None` if there is none.
    ///
    /// Unlike with [`discover`](Self::discover), there is no work tree if `cwd`
    /// is inside the git directory, unless one is configured.
    pub fn from_environment(cwd: impl AsRef<Path>, env: &Environment) -> Result<Option<Location>> {
        let cwd = absolute(cwd.as_ref())?;
        let env = &Environment {
            common_dir: env.common_dir.as_ref().map(|dir| cwd.join(dir)),
            object_directory: env.object_directory.as_ref().map(|dir| cwd.join(dir)),
            ..env.clone()
        };
        if let Some(named) = &env.git_dir {
            let not_one = || {
                Error::Io(alloc::format!(
                    "not a git repository: '{}'",
                    named.display()
                ))
            };
            if named.as_os_str().is_empty() {
                return Err(not_one());
            }
            let path = cwd.join(named);
            let (git_dir, gitfile) = if path.is_file() {
                (read_gitfile(&path, env)?, Some(path))
            } else {
                (normalize(&path), None)
            };
            let Some(common_dir) = git_dir_parts(&git_dir, env) else {
                return Err(not_one());
            };
            let found = Found::Named(&cwd);
            return Self::assemble(git_dir, common_dir, gitfile, found, &cwd, env, false).map(Some);
        }

        // The first directory is looked at in any case, then as many as lie
        // between it and the closest ceiling above.
        let below = (env.ceiling_directories.iter())
            .filter_map(|c| cwd.strip_prefix(c).ok())
            .map(|rest| rest.components().count())
            .filter(|&n| n > 0)
            .min();
        let device = device(&cwd);
        for dir in cwd.ancestors().take(below.unwrap_or(usize::MAX)) {
            if !env.across_filesystems && self::device(dir) != device {
                break;
            }
            if let Some(mut found) = Self::at_with(dir, env, false)? {
                found.apply(&cwd, env)?;
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The repository at the absolute path `dir`. With `lenient`, a work tree is
    /// also derived from the git directory.
    fn at_with(dir: &Path, env: &Environment, lenient: bool) -> Result<Option<Location>> {
        let dot_git = dir.join(".git");
        let kind = match std::fs::metadata(&dot_git) {
            Ok(meta) => Some(meta),
            // Missing, a link to nowhere, or `dir` is not even a directory.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                None
            }
            Err(e) => {
                return Err(Error::Io(alloc::format!("{}: {e}", dot_git.display())));
            }
        };
        match kind {
            None => {}
            Some(meta) if meta.is_dir() => {
                if let Some(common) = git_dir_parts(&dot_git, env) {
                    let is_link = std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_symlink());
                    let git_dir = match real_path(&dot_git) {
                        Ok(real) if is_link => real,
                        _ => dot_git,
                    };
                    let found = Found::In(dir);
                    return Self::assemble(git_dir, common, None, found, dir, env, lenient)
                        .map(Some);
                }
            }
            Some(meta) if meta.is_file() => {
                let git_dir = read_gitfile(&dot_git, env)?;
                let common = git_dir_parts(&git_dir, env).ok_or_else(|| {
                    Error::Io(alloc::format!(
                        "not a git repository: {}",
                        git_dir.display()
                    ))
                })?;
                let found = Found::In(dir);
                return Self::assemble(git_dir, common, Some(dot_git), found, dir, env, lenient)
                    .map(Some);
            }
            Some(_) => {
                return Err(Error::Io(alloc::format!(
                    "not a regular file: '{}'",
                    dot_git.display()
                )));
            }
        }
        match git_dir_parts(dir, env) {
            Some(common) => {
                let found = Found::Itself;
                Self::assemble(dir.to_path_buf(), common, None, found, dir, env, lenient).map(Some)
            }
            None => Ok(None),
        }
    }

    /// Works out the work tree of a git directory that was found.
    fn assemble(
        git_dir: PathBuf,
        common_dir: PathBuf,
        gitfile: Option<PathBuf>,
        found: Found<'_>,
        cwd: &Path,
        env: &Environment,
        lenient: bool,
    ) -> Result<Location> {
        let linked = !same_path(&git_dir, &common_dir);
        // `core.bare` and `core.worktree` in the shared configuration are about
        // the main worktree alone, unless each worktree has a file of its own
        // to say otherwise.
        let shared = read_config(&common_dir.join("config"))?;
        let mut settings = Config::new();
        if shared.get_bool("extensions", None, "worktreeconfig") == Some(true) {
            settings = shared;
            settings.append(read_config(&git_dir.join("config.worktree"))?);
        } else if !linked {
            settings = shared;
        }
        let bare = settings.get_bool("core", None, "bare");
        let configured = settings
            .get("core", None, "worktree")
            .filter(|_| bare != Some(true))
            .map(|path| {
                let path = git_dir.join(path);
                real_path(&path).unwrap_or_else(|_| normalize(&path))
            });
        let named_dot_git = git_dir.file_name().is_some_and(|n| n == ".git");
        let mut is_bare = bare == Some(true);
        let work_tree = match (configured, found) {
            (Some(path), _) => Some(path),
            (None, _) if is_bare => None,
            (None, Found::In(dir) | Found::Named(dir)) => Some(dir.to_path_buf()),
            (None, Found::Itself) => {
                is_bare = bare.unwrap_or(!linked && !named_dot_git);
                if !lenient || is_bare {
                    None
                } else if linked {
                    linked_work_tree(&git_dir)
                } else if named_dot_git {
                    git_dir.parent().map(Path::to_path_buf)
                } else {
                    None
                }
            }
        };
        let mut location = Location {
            git_dir,
            common_dir,
            linked,
            work_tree,
            bare: is_bare,
            gitfile,
            index_file: None,
            object_directory: None,
            no_replace_objects: false,
            alternates: Vec::new(),
        };
        if env.git_dir.is_some() {
            location.apply(cwd, env)?;
        }
        Ok(location)
    }

    /// Applies the variables that override what was found.
    fn apply(&mut self, cwd: &Path, env: &Environment) -> Result<()> {
        if let Some(path) = &env.work_tree {
            if path.as_os_str().is_empty() {
                return Err(Error::Io("The empty string is not a valid path".into()));
            }
            let path = cwd.join(path);
            self.work_tree = Some(real_path(&path).unwrap_or_else(|_| normalize(&path)));
            self.bare = false;
        }
        self.index_file = env.index_file.as_ref().map(|file| {
            let anchor = match &self.work_tree {
                Some(work) if cwd.starts_with(work) => work,
                _ => cwd,
            };
            normalize(&anchor.join(file))
        });
        self.object_directory = env.object_directory.as_deref().map(normalize);
        self.no_replace_objects = env.no_replace_objects;
        self.alternates = env
            .alternate_object_directories
            .iter()
            .filter_map(|p| cwd.join(p).into_os_string().into_string().ok())
            .collect();
        Ok(())
    }

    /// The location of a repository whose directories are known, for one that
    /// was just created.
    pub(crate) fn known(git_dir: PathBuf, work_tree: Option<PathBuf>) -> Location {
        Location {
            common_dir: git_dir.clone(),
            git_dir,
            linked: false,
            bare: work_tree.is_none(),
            work_tree,
            gitfile: None,
            index_file: None,
            object_directory: None,
            no_replace_objects: false,
            alternates: Vec::new(),
        }
    }

    /// The git directory: that of the worktree, if it is a linked one.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The directory with what all worktrees of the repository share. The same
    /// as [`git_dir`](Self::git_dir) in the main worktree.
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// Whether this is a linked worktree.
    pub fn is_linked(&self) -> bool {
        self.linked
    }

    /// The root of the work tree, if there is one.
    pub fn work_tree(&self) -> Option<&Path> {
        self.work_tree.as_deref()
    }

    /// Whether the repository is a bare one. One that is not can still be
    /// without a [`work_tree`](Self::work_tree) here, when it was found from
    /// inside its git directory.
    pub fn is_bare(&self) -> bool {
        self.bare
    }

    /// The file that led to the git directory, if it was not found directly.
    pub fn gitfile(&self) -> Option<&Path> {
        self.gitfile.as_deref()
    }

    /// The index file.
    pub fn index_file(&self) -> PathBuf {
        match &self.index_file {
            Some(file) => file.clone(),
            None => self.git_dir.join("index"),
        }
    }

    /// The directory of the object store.
    pub fn object_directory(&self) -> PathBuf {
        match &self.object_directory {
            Some(dir) => dir.clone(),
            None => self.common_dir.join("objects"),
        }
    }
}

/// Checks that `dir` is a git directory — a plausible `HEAD`, and `objects` and
/// `refs` in the common directory — and returns that common directory.
fn git_dir_parts(dir: &Path, env: &Environment) -> Option<PathBuf> {
    let head = dir.join("HEAD");
    let meta = std::fs::symlink_metadata(&head).ok()?;
    let valid = if meta.is_symlink() {
        // An old way to have a symbolic ref.
        std::fs::read_link(&head).ok()?.starts_with("refs")
    } else {
        let text = std::fs::read(&head).ok()?;
        let text = text.trim_ascii();
        match text.strip_prefix(b"ref:") {
            Some(target) => target.trim_ascii_start().starts_with(b"refs/"),
            None => text.len() >= 40 && text[..40].iter().all(u8::is_ascii_hexdigit),
        }
    };
    if !valid {
        return None;
    }
    let common = common_dir_of(dir, env)?;
    let objects = match &env.object_directory {
        Some(dir) => dir.clone(),
        None => common.join("objects"),
    };
    (objects.is_dir() && common.join("refs").is_dir()).then_some(common)
}

/// The common directory of the git directory `dir`; `None` if it is unreadable.
fn common_dir_of(dir: &Path, env: &Environment) -> Option<PathBuf> {
    if let Some(common) = &env.common_dir {
        return Some(normalize(common));
    }
    match std::fs::read(dir.join("commondir")) {
        Ok(text) => {
            let path = dir.join(path_from_bytes(trim_newlines(&text)));
            real_path(&path).ok()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(dir.to_path_buf()),
        Err(_) => None,
    }
}

/// The git directory that the `.git` file `file` points at.
fn read_gitfile(file: &Path, env: &Environment) -> Result<PathBuf> {
    let shown = file.display();
    if std::fs::metadata(file)?.len() > MAX_GITFILE {
        return Err(Error::Io(alloc::format!(
            "too large to be a .git file: '{shown}'"
        )));
    }
    let text = std::fs::read(file)
        .map_err(|e| Error::Io(alloc::format!("error reading '{shown}': {e}")))?;
    let Some(path) = text.strip_prefix(b"gitdir: ") else {
        return Err(Error::Io(alloc::format!("invalid gitfile format: {shown}")));
    };
    let path = trim_newlines(path);
    if path.is_empty() {
        return Err(Error::Io(alloc::format!("no path in gitfile: {shown}")));
    }
    let dir = file.parent().unwrap_or(Path::new(""));
    let path = dir.join(path_from_bytes(path));
    match real_path(&path) {
        Ok(real) if git_dir_parts(&real, env).is_some() => Ok(real),
        _ => Err(Error::Io(alloc::format!(
            "not a git repository: {}",
            normalize(&path).display()
        ))),
    }
}

/// The work tree a linked worktree's git directory belongs to, by its `gitdir`
/// file, which names the `.git` file over there.
pub(crate) fn linked_work_tree(git_dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read(git_dir.join("gitdir")).ok()?;
    let text = trim_newlines(&text);
    if text.is_empty() {
        return None;
    }
    let dot_git = normalize(&git_dir.join(path_from_bytes(text)));
    dot_git.parent().map(Path::to_path_buf)
}

/// Reads a configuration file, which may be missing.
fn read_config(file: &Path) -> Result<Config> {
    match std::fs::read(file) {
        Ok(bytes) => Config::parse(&String::from_utf8_lossy(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::new()),
        Err(e) => Err(Error::Io(alloc::format!("{}: {e}", file.display()))),
    }
}

/// `text` without the line ends that follow it.
fn trim_newlines(mut text: &[u8]) -> &[u8] {
    while let [rest @ .., b'\n' | b'\r'] = text {
        text = rest;
    }
    text
}

/// A path as it is written in one of git's files: raw bytes on Unix, UTF-8
/// elsewhere.
pub(crate) fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// The absolute path of `path`, with every symbolic link in it resolved.
///
/// This is [`std::fs::canonicalize`], except that on Windows the result is in
/// the ordinary form where that can be, `C:\dir` rather than `\\?\C:\dir`, which
/// other programs may not understand.
pub fn real_path(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    if cfg!(windows)
        && let Some(text) = real.to_str()
    {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(alloc::format!(r"\\{rest}")));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && rest.as_bytes().get(1) == Some(&b':')
        {
            return Ok(PathBuf::from(rest.to_string()));
        }
    }
    Ok(real)
}

/// Whether both paths lead to the same place.
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((real_path(a), real_path(b)), (Ok(a), Ok(b)) if a == b)
}

/// `path` made absolute. One with `..` in it is resolved, so that its ancestors
/// are those of the directory it names.
fn absolute(path: &Path) -> Result<PathBuf> {
    if path.components().any(|c| c == Component::ParentDir)
        && let Ok(real) = real_path(path)
    {
        return Ok(real);
    }
    // The empty path is the current directory, as `parent` yields it.
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    Ok(normalize(&std::path::absolute(path)?))
}

/// Takes `.` and `..` out of `path` by its text alone.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// What tells the file system `dir` is on from others. Not known on Windows.
fn device(dir: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(dir).ok().map(|m| m.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory with a repository in `main`.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(alloc::format!(
            "puregit-discovery-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        make_git_dir(&dir.join("main/.git"));
        real_path(&dir).unwrap()
    }

    fn make_git_dir(dir: &Path) {
        std::fs::create_dir_all(dir.join("objects")).unwrap();
        std::fs::create_dir_all(dir.join("refs")).unwrap();
        std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(dir.join("config"), "[core]\nbare = false\n").unwrap();
    }

    /// Adds a linked worktree `name` next to `main`, or below it.
    fn link(root: &Path, name: &str) -> PathBuf {
        let admin = root.join("main/.git/worktrees/w");
        let work = root.join(name);
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/w\n").unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            admin.join("gitdir"),
            alloc::format!("{}\n", work.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            work.join(".git"),
            alloc::format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        work
    }

    #[test]
    fn linked_worktrees_have_two_directories() {
        let root = scratch("linked");
        // Below the main checkout, whose `.git` must not be the one found.
        let work = link(&root, "main/inner");
        let found = Location::discover(work.join("sub")).unwrap().unwrap();
        assert_eq!(found.work_tree(), Some(&*work));
        assert_eq!(found.git_dir(), root.join("main/.git/worktrees/w"));
        assert_eq!(found.common_dir(), root.join("main/.git"));
        assert!(found.is_linked() && !found.is_bare());
        assert_eq!(found.gitfile(), Some(&*work.join(".git")));
        // From its git directory: the same.
        let inside = Location::discover(found.git_dir()).unwrap().unwrap();
        assert_eq!(inside.work_tree(), found.work_tree());
        assert_eq!(inside.common_dir(), found.common_dir());

        let main = Location::discover(root.join("main")).unwrap().unwrap();
        assert!(!main.is_linked());
        assert_eq!(main.git_dir(), main.common_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_gitfile_is_an_error() {
        let root = scratch("broken");
        let dir = root.join("main/sub");
        std::fs::create_dir_all(dir.join("deep")).unwrap();
        let find = |text: &str| {
            std::fs::write(dir.join(".git"), text).unwrap();
            Location::discover(dir.join("deep"))
        };
        for bad in ["", "x", "gitdir:", "gitdir: \n", "gitdir: nowhere\n"] {
            assert!(find(bad).is_err(), "{bad:?}");
        }
        // One that says where, relative to itself.
        let found = find("gitdir: ../.git\r\n").unwrap().unwrap();
        assert_eq!(found.git_dir(), root.join("main/.git"));
        assert_eq!(found.work_tree(), Some(&*dir));
        // A directory without a repository in it says nothing.
        std::fs::remove_file(dir.join(".git")).unwrap();
        std::fs::create_dir(dir.join(".git")).unwrap();
        let found = Location::discover(&dir).unwrap().unwrap();
        assert_eq!(found.work_tree(), Some(&*root.join("main")));
        assert_eq!(Location::at(&dir).unwrap(), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_configuration_names_the_work_tree() {
        let root = scratch("config");
        let git = root.join("main/.git");
        let find = |text: &str| {
            std::fs::write(git.join("config"), text).unwrap();
            Location::discover(root.join("main")).unwrap().unwrap()
        };
        std::fs::create_dir(root.join("other")).unwrap();
        let found = find("[core]\nworktree = ../../other\n");
        assert_eq!(found.work_tree(), Some(&*root.join("other")));
        let found = find("[core]\nbare = true\n");
        assert!(found.is_bare() && found.work_tree().is_none());

        // That is about the main worktree only.
        let work = link(&root, "w");
        let found = Location::discover(&work).unwrap().unwrap();
        assert!(!found.is_bare());
        assert_eq!(found.work_tree(), Some(&*work));
        // A worktree can have a file of its own.
        std::fs::write(
            git.join("config"),
            "[extensions]\nworktreeConfig = true\n[core]\nbare = false\n",
        )
        .unwrap();
        std::fs::write(
            git.join("worktrees/w/config.worktree"),
            "[core]\nworktree = ../../../../other\n",
        )
        .unwrap();
        let found = Location::discover(&work).unwrap().unwrap();
        assert_eq!(found.work_tree(), Some(&*root.join("other")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_environment_overrides_and_limits() {
        let root = scratch("env");
        let main = root.join("main");
        let deep = main.join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        let env = Environment::default;
        let find = |cwd: &Path, env: &Environment| Location::from_environment(cwd, env);

        // Found from the inside, there is no work tree.
        let found = find(&main.join(".git"), &env()).unwrap().unwrap();
        assert!(found.work_tree().is_none() && !found.is_bare());

        let mut e = env();
        e.git_dir = Some("../main/.git".into());
        let found = find(&main, &e).unwrap().unwrap();
        assert_eq!(found.git_dir(), main.join(".git"));
        let found = find(&deep, &e);
        assert!(found.is_err(), "a wrong GIT_DIR is not made up for");
        e.git_dir = Some(main.join(".git"));
        e.index_file = Some("idx".into());
        let found = find(&deep, &e).unwrap().unwrap();
        assert_eq!(found.work_tree(), Some(&*deep));
        assert_eq!(found.index_file(), deep.join("idx"));
        e.work_tree = Some("..".into());
        let found = find(&deep, &e).unwrap().unwrap();
        assert_eq!(found.work_tree(), Some(&*main.join("a")));
        assert_eq!(found.index_file(), main.join("a/idx"));

        // Ceilings: the starting point does not count as one.
        for (ceiling, visible) in [
            (&root, true),
            (&main, false),
            (&main.join("a"), false),
            (&deep, true),
        ] {
            let mut e = env();
            e.ceiling_directories = alloc::vec![ceiling.clone()];
            let found = find(&deep, &e).unwrap();
            assert_eq!(found.is_some(), visible, "{}", ceiling.display());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_variables_are_read() {
        let e = Environment::from_vars(|name| {
            Some(OsString::from(match name {
                "GIT_DIR" => "d",
                "GIT_INDEX_FILE" => "",
                "GIT_DISCOVERY_ACROSS_FILESYSTEM" => "0",
                "GIT_CEILING_DIRECTORIES" => "relative",
                _ => return None,
            }))
        });
        assert_eq!(e.git_dir.as_deref(), Some(Path::new("d")));
        assert_eq!((e.index_file, e.across_filesystems), (None, false));
        assert!(e.ceiling_directories.is_empty());
    }
}
