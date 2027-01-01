//! The on-disk repository — the std-level entry point.
//!
//! [`Repository`] wires the [`crate::odb`] loose store, the [`crate::refs`]
//! store, the [`crate::config`] file, and the [`crate::index`] together over a
//! [`crate::vfs::StdFs`] rooted at the git directory. It is the type most
//! callers start from: [`Repository::init`] creates a new repository and
//! [`Repository::open`] discovers an existing one.
//!
//! It provides repository creation/discovery, object read/write, ref
//! resolution (including `HEAD`), config/index access, and the local porcelain
//! built on them (add/rm/mv, commit, branch, checkout, reset, LFS, maintenance).
//! Status lives in `crate::status`, fetch/clone/push in `crate::client`.

use alloc::string::{String, ToString};
use std::path::{Path, PathBuf};

pub(crate) mod conversion;
mod graph;
pub use graph::{GraphLayout, GraphOptions};
mod history;
pub use history::PromisorHandler;
pub mod identity;
pub(crate) mod incoming;
mod maintenance;
pub(crate) mod midx;
mod sparse_index;
pub(crate) mod split_index;
mod staging;
pub use staging::{IndexLock, Stage};
pub(crate) mod submodule;

pub use conversion::{
    CheckoutFilter, CheckoutFilterFactory, FilterHandler, FilterRequest, NoticeHandler, Smudge,
    SmudgeCompletion,
};

use crate::config::Config;
use crate::discovery::{Environment, Location};
use crate::error::{Error, Result};
use crate::index::Index;
use crate::object::{Object, ObjectType};
use crate::odb::{CombinedOdb, ObjectDatabase};
use crate::oid::{HashAlgo, ObjectId};
use crate::refs::{Expected, RefStore, Reference};
use crate::vfs::{StdFs, Vfs};

/// How far [`Repository::reset`] resets — matching `git reset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    /// Move the branch ref only; leave the index and working tree as they are.
    Soft,
    /// Move the branch and reset the index to the target tree (git's default);
    /// the working tree is untouched.
    Mixed,
    /// Move the branch, reset the index, and overwrite the working tree with the
    /// target tree, discarding local modifications.
    Hard,
    /// Restore paths differing from the index, keeping unrelated local edits
    /// and refusing to overwrite unstaged changes (`git reset --merge`).
    Merge,
}

/// An opened git repository.
pub struct Repository {
    /// The git directory, the common directory and the work tree.
    location: Location,
    algo: HashAlgo,
    odb: history::History,
    refs: RefStore<StdFs>,
    /// Told about the conversion of files; see `set_notice_handler`.
    pub(crate) notices: Option<NoticeHandler>,
    filter_handler: Option<FilterHandler>,
    checkout_filters: Option<CheckoutFilterFactory>,
    pub(crate) merge_driver: Option<crate::merge::MergeDriverHandler>,
    #[cfg(any(feature = "client", feature = "server"))]
    pub(crate) receive_hooks: Option<crate::server::ReceiveHookFactory>,
}

impl Repository {
    /// Initializes a new repository at `path`.
    ///
    /// Creates `path/.git` with the standard layout (`objects/`, `refs/heads`,
    /// `refs/tags`, a default `config`, and a `HEAD` pointing at
    /// `refs/heads/main`). The repository uses SHA-1 object names; pass
    /// [`Repository::init_with`] to choose SHA-256.
    pub fn init(path: impl AsRef<Path>) -> Result<Self> {
        Self::init_with(path, HashAlgo::Sha1)
    }

    /// Initializes a new repository with an explicit hash algorithm.
    pub fn init_with(path: impl AsRef<Path>, algo: HashAlgo) -> Result<Self> {
        let work_tree = path.as_ref().to_path_buf();
        Self::init_at(work_tree.join(".git"), Some(work_tree), algo)
    }

    /// Initializes a new repository with its git directory at `git_dir`: a bare
    /// one if there is no `work_tree`.
    ///
    /// If the work tree is not the directory with `git_dir` as its `.git`, it is
    /// for the caller to have the repository found from there, by a `.git` file
    /// (`git init --separate-git-dir`), or the work tree from the repository, by
    /// setting `core.worktree`.
    pub fn init_at(
        git_dir: impl Into<PathBuf>,
        work_tree: Option<PathBuf>,
        algo: HashAlgo,
    ) -> Result<Self> {
        Self::init_with_refs(git_dir, work_tree, algo, false)
    }

    /// Initialize a new repository, optionally using the reftable reference
    /// format. Refuse to change the reference storage of an existing repository.
    pub fn init_with_refs(
        git_dir: impl Into<PathBuf>,
        work_tree: Option<PathBuf>,
        algo: HashAlgo,
        reftable: bool,
    ) -> Result<Self> {
        let git_dir = git_dir.into();
        let fs = StdFs::new(&git_dir);
        if fs.exists("HEAD") && (reftable || fs.exists("reftable/tables.list")) {
            return Err(Error::Reference(
                "cannot reinitialize reftable storage".into(),
            ));
        }

        fs.create_dir_all("objects/pack")?;
        fs.create_dir_all("objects/info")?;
        if reftable {
            fs.create_dir_all("refs")?;
            fs.create_new("refs/heads", b"this repository uses the reftable format\n")?;
            fs.create_dir_all("reftable")?;
            fs.create_new("reftable/tables.list", b"")?;
        } else {
            fs.create_dir_all("refs/heads")?;
            fs.create_dir_all("refs/tags")?;
        }

        let mut config = Config::new();
        config.set(
            "core",
            None,
            "repositoryformatversion",
            if reftable || algo == HashAlgo::Sha256 {
                "1"
            } else {
                "0"
            },
        );
        // Like `git init`'s probe: the executable bit is only meaningful where
        // the filesystem has one (git sets `false` on Windows).
        config.set(
            "core",
            None,
            "filemode",
            if cfg!(unix) { "true" } else { "false" },
        );
        if !cfg!(unix) {
            // Windows requires Developer Mode or a privilege for real links.
            // Use portable placeholders until explicitly enabled.
            config.set("core", None, "symlinks", "false");
        }
        let bare = if work_tree.is_none() { "true" } else { "false" };
        config.set("core", None, "bare", bare);
        if algo == HashAlgo::Sha256 {
            // The extensions.objectformat marker required by SHA-256 repos.
            config.set("extensions", None, "objectformat", "sha256");
        }
        if reftable {
            config.set("extensions", None, "refstorage", "reftable");
        }
        fs.write("config", config.serialize().as_bytes())?;
        // Also like `git init`: does the file system find that file under
        // another spelling? Usual on macOS and Windows.
        if crate::config::layered::folds_case(&git_dir) {
            config.set("core", None, "ignorecase", "true");
            fs.write("config", config.serialize().as_bytes())?;
        }
        if reftable {
            fs.write("HEAD", b"ref: refs/heads/.invalid\n")?;
            RefStore::new(StdFs::new(&git_dir), algo)
                .update("HEAD", &Reference::Symbolic("refs/heads/main".into()))?;
        } else {
            fs.write("HEAD", b"ref: refs/heads/main\n")?;
        }

        Self::assemble(Location::known(git_dir, work_tree), algo)
    }

    /// Opens an existing repository by discovering the git directory at or above
    /// `path`.
    ///
    /// Ascends from `path` toward the filesystem root: the first directory with
    /// a `.git` becomes the work tree. That is the git directory, or a file
    /// saying where it is, as in linked worktrees and submodules; a file that
    /// does not lead to a repository is an error. A directory that is a git
    /// directory itself, such as a bare repository, is accepted as well. This
    /// mirrors `git`'s discovery, so commands work from any subdirectory of a
    /// repository.
    ///
    /// The `GIT_*` environment variables are not consulted: see
    /// [`open_from_env`](Self::open_from_env), and [`crate::discovery`] for the
    /// details.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        match Location::discover(path)? {
            Some(location) => Self::open_at(location),
            None => Err(Error::Io(alloc::format!(
                "no git repository found at {}",
                path.display()
            ))),
        }
    }

    /// Opens the repository that the `git` command would use in the current
    /// directory, as told by `GIT_DIR`, `GIT_WORK_TREE` and the other variables
    /// of [`Environment`].
    ///
    /// Whether the repository belongs to somebody else, which `git` is careful
    /// about, is not checked.
    pub fn open_from_env() -> Result<Self> {
        let cwd = std::env::current_dir()?;
        match Location::from_environment(&cwd, &Environment::from_process())? {
            Some(location) => Self::open_at(location),
            None => Err(Error::Io(
                "not a git repository (or any of the parent directories): .git".into(),
            )),
        }
    }

    /// Opens the repository at a location found before.
    pub fn open_at(location: Location) -> Result<Self> {
        let algo = detect_algo(location.common_dir())?;
        Self::assemble(location, algo)
    }

    fn assemble(location: Location, algo: HashAlgo) -> Result<Self> {
        let odb = CombinedOdb::open_with_alternates(
            StdFs::new(location.object_directory()),
            algo,
            &location.alternates,
        )?;
        let mut repo = Self::with_store(location, odb.into());
        repo.reload_history()?;
        Ok(repo)
    }

    // A promisor fetch shares the installed packs with the reader but must
    // never recursively invoke the reader's missing-object handler.
    fn with_store(location: Location, odb: std::sync::Arc<CombinedOdb<StdFs>>) -> Self {
        let algo = odb.algo();
        let own = StdFs::new(location.git_dir());
        let refs = if location.git_dir() == location.common_dir() {
            RefStore::new(own, algo)
        } else {
            RefStore::with_common(own, StdFs::new(location.common_dir()), algo)
        };
        Repository {
            location,
            algo,
            odb: history::History::new(odb),
            refs,
            notices: None,
            filter_handler: None,
            checkout_filters: None,
            merge_driver: None,
            #[cfg(any(feature = "client", feature = "server"))]
            receive_hooks: None,
        }
    }

    /// Reloads the object database, picking up packs added since `open`.
    ///
    /// [`CombinedOdb`] loads packfiles eagerly at open time, so a pack written
    /// after this repository was opened (e.g. by a just-completed fetch) is not
    /// visible until the store is rebuilt. Call this after ingesting a pack.
    pub fn reload_odb(&mut self) -> Result<()> {
        self.odb.raw = CombinedOdb::open_with_alternates(
            StdFs::new(self.location.object_directory()),
            self.algo,
            &self.location.alternates,
        )?
        .into();
        Ok(())
    }

    /// The git directory path. In a linked worktree this is the directory with
    /// what is particular to that worktree, like its `HEAD` and index; see
    /// [`common_dir`](Self::common_dir) for the rest, and
    /// [`git_path`](Self::git_path) to find a given file.
    pub fn git_dir(&self) -> &Path {
        self.location.git_dir()
    }

    /// The directory with what all worktrees of the repository share, such as
    /// the objects, branches and configuration. In the main worktree, and
    /// without any linked ones, it is the [`git_dir`](Self::git_dir).
    pub fn common_dir(&self) -> &Path {
        self.location.common_dir()
    }

    /// Where the repository was found.
    pub fn location(&self) -> &Location {
        &self.location
    }

    /// Whether the repository is a bare one.
    pub fn is_bare(&self) -> bool {
        self.location.is_bare()
    }

    /// Where the file or directory `name` of a git directory (`info/exclude`,
    /// `MERGE_HEAD`) is: in this worktree's own directory or in the common one,
    /// as `gitrepository-layout(5)` has it, or where `GIT_INDEX_FILE` or
    /// `GIT_OBJECT_DIRECTORY` says, if the repository was opened with regard to
    /// them. This is `git rev-parse --git-path`.
    pub fn git_path(&self, name: &str) -> PathBuf {
        if name == "index" {
            return self.location.index_file();
        }
        if let Some(rest) = name.strip_prefix("objects")
            && let Some(rest) = rest.strip_prefix('/').or(rest.is_empty().then_some(""))
        {
            let objects = self.location.object_directory();
            return match rest {
                "" => objects,
                _ => objects.join(rest),
            };
        }
        match is_shared_path(name) {
            true => self.common_dir().join(name),
            false => self.git_dir().join(name),
        }
    }

    /// The file with the reflog of the ref `refname`, a full name.
    pub fn reflog_path(&self, refname: &str) -> PathBuf {
        // The refs of other worktrees, as `RefStore` knows them.
        let other = match refname.strip_prefix("main-worktree/") {
            Some(rest) => Some((self.common_dir().to_path_buf(), rest)),
            None => refname
                .strip_prefix("worktrees/")
                .and_then(|r| r.split_once('/'))
                .map(|(name, rest)| (self.common_dir().join("worktrees").join(name), rest)),
        };
        match other {
            Some((dir, name)) if crate::refs::is_per_worktree_ref(name) => {
                dir.join("logs").join(name)
            }
            Some((_, name)) => self.git_path(&alloc::format!("logs/{name}")),
            None => self.git_path(&alloc::format!("logs/{refname}")),
        }
    }

    /// Records the shallow boundary in `.git/shallow` (the commits whose parents
    /// are intentionally absent in a shallow clone), or removes the file when the
    /// boundary is empty (the repository is complete). Reading these ids back
    /// bounds later history walks so a missing parent is not an error.
    pub fn write_shallow(&self, oids: &[ObjectId]) -> Result<()> {
        let fs = StdFs::new(self.common_dir());
        if oids.is_empty() {
            let _ = fs.remove_file("shallow");
            return Ok(());
        }
        let mut body = alloc::string::String::new();
        for id in oids {
            body.push_str(&id.to_hex());
            body.push('\n');
        }
        fs.write("shallow", body.as_bytes())
    }

    /// Reads the shallow boundary from `.git/shallow` (empty if the file is
    /// absent — the repository is complete).
    pub fn shallow(&self) -> Result<alloc::vec::Vec<ObjectId>> {
        let fs = StdFs::new(self.common_dir());
        let Ok(bytes) = fs.read("shallow") else {
            return Ok(alloc::vec::Vec::new());
        };
        let text =
            core::str::from_utf8(&bytes).map_err(|_| Error::Parse("shallow: not utf-8".into()))?;
        let mut out = alloc::vec::Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if !line.is_empty() {
                out.push(ObjectId::from_hex(self.algo, line)?);
            }
        }
        Ok(out)
    }

    /// The working-tree root, or `None` for a bare repository.
    pub fn work_tree(&self) -> Option<&Path> {
        self.location.work_tree()
    }

    /// Loads the repository's complete ignore rules — `core.excludesFile`,
    /// `.git/info/exclude`, and every `.gitignore` in the work tree (nested ones
    /// scoped to their directory). Query the result with
    /// [`Ignore::is_ignored`](crate::ignore::Ignore::is_ignored) for files and
    /// [`Ignore::is_ignored_dir`](crate::ignore::Ignore::is_ignored_dir) for
    /// directories. See [`crate::status::load_ignore_with`] to choose (or skip)
    /// the per-user excludes file.
    pub fn ignore(&self) -> Result<crate::ignore::Ignore> {
        crate::status::load_ignore(self)
    }

    /// The repository's object hash algorithm.
    pub fn algo(&self) -> HashAlgo {
        self.algo
    }

    /// The physical object database, without replacement refs or grafts
    /// (loose + packed; reads consult both, writes land
    /// as loose objects).
    pub fn objects(&self) -> &CombinedOdb<StdFs> {
        &self.odb.raw
    }

    /// The reference store.
    pub fn refs(&self) -> &RefStore<StdFs> {
        &self.refs
    }

    /// Reads and parses an object by id.
    pub fn read_object(&self, id: &ObjectId) -> Result<Object> {
        self.odb.read_object(id)
    }

    /// Writes an object, returning its id.
    pub fn write_object(&self, ty: ObjectType, payload: &[u8]) -> Result<ObjectId> {
        self.odb.write(ty, payload)
    }

    /// Resolves `HEAD` to a commit id (following the symbolic ref). Returns
    /// [`Error::NotFound`] on an unborn branch (HEAD points at a ref that does
    /// not exist yet).
    pub fn head_id(&self) -> Result<ObjectId> {
        self.refs.resolve("HEAD")
    }

    /// Reads `HEAD` itself (typically the symbolic ref to the current branch).
    pub fn head(&self) -> Result<Reference> {
        self.refs.lookup("HEAD")
    }

    /// Loads the repository configuration (`.git/config`), and that alone: it
    /// can be changed and written back. For the value of a setting, the user's
    /// configuration counts too: see [`effective_config`](Self::effective_config).
    pub fn config(&self) -> Result<Config> {
        let fs = StdFs::new(self.common_dir());
        match fs.read("config") {
            Ok(bytes) => Config::parse(
                core::str::from_utf8(&bytes)
                    .map_err(|_| Error::Config("config is not valid utf-8".into()))?,
            ),
            Err(_) => Ok(Config::new()),
        }
    }

    /// Loads the configuration that applies to this repository: the system's,
    /// the user's and the repository's files (with `config.worktree`, if that is
    /// enabled) chained in this order, so that
    /// [`Config::get`] returns the setting that wins. Never pass the result to
    /// [`write_config`](Self::write_config).
    ///
    /// `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_SYSTEM` and `GIT_CONFIG_GLOBAL` are
    /// honoured, as are `include.path` and `includeIf` with `gitdir:`,
    /// `gitdir/i:` or `onbranch:`. Command settings supplied with
    /// `GIT_CONFIG_COUNT` take precedence. A user or system file that does not parse is
    /// skipped; files including each other in circles are an error.
    pub fn effective_config(&self) -> Result<Config> {
        crate::config::layered::Places::current().config(self)
    }

    /// Writes the repository configuration back to `.git/config`.
    pub fn write_config(&self, config: &Config) -> Result<()> {
        let fs = StdFs::new(self.common_dir());
        fs.write("config", config.serialize().as_bytes())
    }

    /// Loads the staging index (`.git/index`), or an empty index if absent.
    pub fn index(&self) -> Result<Index> {
        Ok(self.timed_index()?.0)
    }

    /// Capture timestamps and bytes from the same index even if another
    /// writer replaces it during the read.
    pub(crate) fn timed_index(&self) -> Result<(Index, Option<std::time::Duration>)> {
        let (index, time) = self.disk_index()?;
        Ok((self.expand_index(index)?, time))
    }

    /// Read the staging index retaining any sparse directory entries. Use
    /// [`Self::index`] to obtain one entry per tracked file instead.
    pub fn sparse_index(&self) -> Result<Index> {
        Ok(self.disk_index()?.0)
    }

    pub(crate) fn disk_index(&self) -> Result<(Index, Option<std::time::Duration>)> {
        use std::io::Read;
        let mut file = match std::fs::File::open(self.git_path("index")) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Index::new(self.algo), None));
            }
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        let time = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let mut bytes = Vec::with_capacity(meta.len().min(64 << 20) as usize);
        file.read_to_end(&mut bytes)?;
        let mut index = self.parse_index(&bytes)?;
        index.read_from = time.map(|t| t.as_secs() as u32);
        Ok((index, time))
    }

    /// Decode a standalone or split index using this repository's shared bases.
    /// Like [`Self::sparse_index`], this retains sparse directory entries.
    pub fn parse_index(&self, bytes: &[u8]) -> Result<Index> {
        Index::parse_with_shared(self.algo, bytes, |id| {
            split_index::read_shared(&crate::worktree_fs::WorkDir::open(self.git_dir())?, id)
        })
    }

    /// Writes the staging index back to `.git/index`.
    pub fn write_index(&self, index: &Index) -> Result<()> {
        let mut lock = self.lock_index()?;
        lock.prepare(index)?;
        lock.publish()
    }

    /// Clears the cached size of every entry whose file was edited within the
    /// same second as the index about to be replaced was written (git's "racily
    /// clean" entries). Returns the corrected index, or `None` if nothing changed.
    ///
    /// Git trusts an entry's stat data to tell that a file is unmodified, except
    /// when the file is not older than the index itself: it may then have been
    /// edited after it was staged without its times showing it. Writing the
    /// index again makes it newer than that file, which would lift the doubt
    /// and hide the edit for good, from git and from anything else that trusts
    /// the stat data. A size of zero never matches, so the content is compared.
    ///
    /// Only whole seconds count: git ignores the fraction unless it was built to
    /// use it, so an edit is in doubt for up to a second, not for one tick.
    fn smudge_racy_entries(&self, index: &Index) -> Result<Option<Index>> {
        use crate::checkout::WorkCompare;

        let Some(work) = self.work_tree() else {
            return Ok(None);
        };
        let Ok(old) = std::fs::metadata(self.git_path("index")) else {
            return Ok(None); // the first index: nothing was staged before it
        };
        // What counts is the index that the entries come from. The one in place
        // may be newer, if this operation has written it before.
        let old = modified_seconds(&old);
        let Some(written) = index.read_from.or(old).min(old.or(index.read_from)) else {
            return Ok(None); // a file system without times
        };
        let racy = |e: &crate::index::IndexEntry| {
            e.stage == 0
                && e.size != 0
                && e.mtime != (0, 0)
                && e.mtime.0 >= written
                && crate::index::is_safe_index_path(&e.path)
        };
        if !work.is_dir() || !index.entries.iter().any(racy) {
            return Ok(None);
        }
        let wd = crate::worktree_fs::WorkDir::open(work)?;
        let compare = WorkCompare::new(self)?;
        let mut out: Option<Index> = None;
        for (at, e) in index.entries.iter().enumerate().filter(|(_, e)| racy(e)) {
            // A missing or unreadable file does not match its stat data anyway.
            let Ok(Some(file)) = wd.read(&e.path) else {
                continue;
            };
            // Only stat data that still describes the file can mislead.
            let size = file.metadata.len().min(u32::MAX as u64) as u32;
            if size != e.size || modified_seconds(&file.metadata) != Some(e.mtime.0) {
                continue;
            }
            let mode = crate::object::tree::FileMode::from_mode_bits(e.mode)?;
            // One that cannot be told is compared again next time.
            if !compare
                .matches(&e.path, &file, mode, &e.id)
                .unwrap_or(false)
            {
                out.get_or_insert_with(|| index.clone()).entries[at].size = 0;
            }
        }
        Ok(out)
    }

    /// Reads a tree object recursively into the index, replacing its contents
    /// (`git read-tree`). Every non-tree entry is staged at stage 0 with the
    /// tree's mode and blob id; the stat fields (`ctime`/`mtime`/`dev`/… /`size`)
    /// are left zero — git fills them on a later refresh — so a following
    /// `status` re-hashes each path rather than trusting a bogus cached stat.
    pub fn read_tree(&self, tree_id: &ObjectId) -> Result<()> {
        self.write_index(&self.index_from_tree(tree_id)?)
    }

    /// Builds an [`Index`] mirroring a tree (stage-0 entries, zeroed stat
    /// fields). Shared by [`read_tree`](Self::read_tree) and worktree setup.
    pub fn index_from_tree(&self, tree_id: &ObjectId) -> Result<Index> {
        let flat = crate::walk::flatten_tree(&self.odb, tree_id)?;
        let mut index = Index::new(self.algo);
        for (path, (mode, id)) in flat {
            index
                .entries
                .push(crate::checkout::fresh_entry(&path, mode, id));
        }
        Ok(index)
    }

    /// Writes a generated pack and its index into `objects/pack/`.
    ///
    /// The two files are stored as `pack-<hash>.pack` / `pack-<hash>.idx`, where
    /// `<hash>` is the pack trailer hash from [`crate::pack::PackOutput`]. Call
    /// [`Repository::reload_odb`] afterwards to make the packed objects visible
    /// to this handle's object database.
    pub fn write_pack(&self, output: &crate::pack::PackOutput) -> Result<()> {
        let fs = StdFs::new(self.git_path("objects"));
        let stem = alloc::format!("pack/pack-{}", output.hash.to_hex());
        fs.write(&alloc::format!("{stem}.pack"), &output.pack)?;
        fs.write(&alloc::format!("{stem}.idx"), &output.idx)?;
        Ok(())
    }

    /// Enumerates the ids of all loose objects (`objects/ab/cdef…`).
    pub fn loose_object_ids(&self) -> Result<alloc::vec::Vec<ObjectId>> {
        let objects_dir = self.git_path("objects");
        let mut ids = alloc::vec::Vec::new();
        let hex_len = self.algo.hex_len();

        let read = match std::fs::read_dir(&objects_dir) {
            Ok(r) => r,
            Err(_) => return Ok(ids),
        };
        for sub in read {
            let sub = sub?;
            let name = sub.file_name().to_string_lossy().into_owned();
            // Object subdirs are exactly two hex chars; skip pack/, info/, etc.
            if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            for obj in std::fs::read_dir(sub.path())? {
                let obj = obj?;
                let rest = obj.file_name().to_string_lossy().into_owned();
                if rest.len() + 2 != hex_len || !rest.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                let hex = alloc::format!("{name}{rest}");
                if let Ok(id) = ObjectId::from_hex(self.algo, &hex) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }

    /// Packs every loose object into a single packfile and removes the loose
    /// copies (the core of `git gc` / `git repack -d`). Returns the number of
    /// objects packed.
    ///
    /// Objects already in existing packs are left as-is. To combine
    /// existing packs use [`Self::repack_all`].
    pub fn repack(&mut self) -> Result<usize> {
        self.repack_loose(true)
    }

    /// Incremental repack, optionally deleting the redundant loose copies.
    pub fn repack_loose(&mut self, delete: bool) -> Result<usize> {
        let ids = self.loose_object_ids()?;
        if ids.is_empty() {
            return Ok(0);
        }

        let mut writer = crate::pack::PackWriter::new(self.algo);
        for id in &ids {
            let (ty, payload) = self.odb.raw.read(id)?;
            writer.add_owned(ty, payload);
        }
        let out = writer.finish()?;
        self.write_pack(&out)?;

        self.reload_odb()?;
        if delete {
            for id in &ids {
                let _ = std::fs::remove_file(self.loose_path(id));
            }
        }
        Ok(ids.len())
    }

    /// Repacks **every object reachable from every ref** into one packfile and
    /// writes a reachability `.bitmap` and its `.rev` alongside it (the core of
    /// `git repack -adb`). Returns the number of objects packed.
    ///
    /// Unlike [`repack`](Self::repack), which consolidates only loose objects,
    /// this gathers the full reachable closure into a single pack so the bitmap
    /// covers a closed object set — the shape a bitmap requires. Loose copies of
    /// the packed objects are then removed. The bitmap and reverse index are the
    /// git-compatible ones from [`crate::pack::bitmap`].
    pub fn repack_with_bitmap(&mut self) -> Result<usize> {
        let tips: alloc::vec::Vec<ObjectId> = self.refs.list()?.into_values().collect();
        if tips.is_empty() {
            return Ok(0);
        }
        let reachable = crate::walk::reachable_objects(self.objects(), &tips)?;
        if reachable.is_empty() {
            return Ok(0);
        }

        let mut writer = crate::pack::PackWriter::new(self.algo);
        let mut commits = alloc::vec::Vec::new();
        for id in &reachable {
            let (ty, payload) = self.odb.raw.read(id)?;
            if ty == crate::object::ObjectType::Commit {
                commits.push(*id);
            }
            writer.add_owned(ty, payload);
        }
        let out = writer.finish()?;
        self.write_pack(&out)?;

        // Write the bitmap and its reverse index next to the pack.
        let idx = crate::pack::PackIndex::parse(self.algo, &out.idx)?;
        let bitmap = crate::pack::bitmap::write_bitmap(self.objects(), &idx, &out.hash, &commits)?;
        let rev = crate::pack::bitmap::write_reverse_index(&idx, &out.hash)?;
        let fs = StdFs::new(self.git_path("objects"));
        let stem = alloc::format!("pack/pack-{}", out.hash.to_hex());
        fs.write(&alloc::format!("{stem}.bitmap"), &bitmap)?;
        fs.write(&alloc::format!("{stem}.rev"), &rev)?;

        // The packed objects' loose copies are now redundant.
        for id in &reachable {
            let _ = std::fs::remove_file(self.loose_path(id));
        }

        self.reload_odb()?;
        Ok(reachable.len())
    }

    /// The on-disk path of a loose object (`objects/ab/cdef…`).
    fn loose_path(&self, id: &ObjectId) -> PathBuf {
        let hex = id.to_hex();
        self.git_path("objects").join(&hex[..2]).join(&hex[2..])
    }

    /// Removes unreachable loose objects (`git prune`), returning the count.
    ///
    /// Reachability is computed from the refs and, for every worktree of the
    /// repository, `HEAD`, the index and the reflogs (the same roots as
    /// [`crate::fsck`]), as well as `ORIG_HEAD`, `MERGE_HEAD` and similar files;
    /// every loose object not reachable from them is
    /// deleted. Packed objects are left untouched. Unlike git there is no
    /// grace period — all dangling loose objects are removed immediately, so do
    /// not run this concurrently with an operation staging new objects.
    ///
    /// Fails, deleting nothing, if any of that cannot be read or an object is
    /// missing or damaged. In partial clones, only targets referenced by
    /// objects in marked promisor packs may be absent.
    pub fn prune(&mut self) -> Result<usize> {
        let dangling = self.prune_candidates()?;
        for id in &dangling {
            let _ = std::fs::remove_file(self.loose_path(id));
        }
        if !dangling.is_empty() {
            self.reload_odb()?;
        }
        Ok(dangling.len())
    }

    /// Check connectivity and return the loose objects that prune would remove.
    pub fn prune_candidates(&self) -> Result<alloc::vec::Vec<ObjectId>> {
        let mut roots = self.roots()?;
        roots.extend(self.recent_roots()?);
        let report = crate::fsck::check_from(self, &roots)?;
        if let Some(p) = report.problems.first() {
            return Err(Error::Io(alloc::format!(
                "prune: not deleting anything, as the repository is damaged: {} {}",
                p.message,
                p.id
            )));
        }
        let dangling: alloc::vec::Vec<_> = report
            .dangling
            .into_iter()
            .filter(|id| self.loose_path(id).is_file())
            .collect();
        Ok(dangling)
    }

    /// Install a fetch response. Keep large packs intact, adding any missing
    /// bases, and unpack small ones according to fetch.unpackLimit (falling
    /// back to transfer.unpackLimit, then 100). A packfile-uris response can
    /// contain several packs, each depending on objects from the previous one.
    pub fn ingest_fetch(&mut self, mut data: &[u8]) -> Result<alloc::vec::Vec<ObjectId>> {
        let (limit, promisor) = self.fetch_settings()?;
        let mut received = alloc::vec::Vec::new();
        while !data.is_empty() {
            let count = data
                .get(8..12)
                .ok_or_else(|| Error::Pack("pack: truncated header".into()))?;
            let count = u32::from_be_bytes(count.try_into().unwrap());
            let resolver = |id: &ObjectId| self.objects().read(id);
            if count < limit && !promisor {
                let (objects, n) = crate::pack::explode_pack_prefix(data, self.algo, &resolver)?;
                for (id, ty, bytes) in objects {
                    if !self.objects().contains(&id) {
                        self.write_object(ty, &bytes)?;
                    }
                    received.push(id);
                }
                data = &data[n..];
            } else {
                let (output, ids, n) =
                    crate::pack::index_pack_prefix(data, self.algo, true, &resolver)?;
                if promisor {
                    StdFs::new(self.git_path("objects"))
                        .write(&alloc::format!("pack/pack-{}.promisor", output.hash), b"")?;
                }
                self.objects().install_pack(output)?;
                received.extend(ids);
                data = &data[n..];
            }
        }
        Ok(received)
    }

    /// Ingests a received packfile by exploding it into loose objects.
    ///
    /// Decodes every object (resolving deltas, including `REF_DELTA` bases this
    /// repository already has for a thin pack) and writes each as a loose
    /// object. Returns the ids written. See [`Self::ingest_fetch`] to keep
    /// large packs in their compressed form.
    pub fn ingest_pack(&self, pack: &[u8]) -> Result<alloc::vec::Vec<ObjectId>> {
        let resolver = |id: &ObjectId| self.odb.raw.read(id);
        let mut written = alloc::vec::Vec::new();
        // Usually a single packfile, but a `packfile-uris` fetch hands us the
        // inline pack followed by each downloaded pack, concatenated. Decode them
        // in sequence; a later pack's deltas may resolve against objects an
        // earlier pack already wrote (the resolver reads the live odb).
        let mut rest = pack;
        while !rest.is_empty() {
            let (objects, consumed) = crate::pack::explode_pack_prefix(rest, self.algo, &resolver)?;
            for (_, ty, payload) in &objects {
                written.push(self.odb.write(*ty, payload)?);
            }
            rest = &rest[consumed..];
        }
        Ok(written)
    }

    // ---- branches & checkout -----------------------------------------------

    /// Creates a branch `refs/heads/<name>` pointing at `target` (or `HEAD` if
    /// `target` is `None`). Errors if the branch already exists.
    pub fn create_branch(&self, name: &str, target: Option<ObjectId>) -> Result<()> {
        let full = alloc::format!("refs/heads/{name}");
        if self.refs.lookup(&full).is_ok() {
            return Err(Error::Reference(alloc::format!(
                "branch {name} already exists"
            )));
        }
        let id = match target {
            Some(id) => id,
            None => self.head_id()?,
        };
        self.refs
            .update_if(&full, &Reference::Direct(id), &Expected::Missing)?;
        self.write_reflog(
            &full,
            &ObjectId::zero(self.algo),
            &id,
            &alloc::format!("branch: Created from {}", id.to_hex()),
        );
        Ok(())
    }

    /// Checks out a branch: points `HEAD` at it and updates the working tree and
    /// index to match, keeping local changes. Requires a non-bare repo.
    ///
    /// Like `git checkout`, this carries staged and unstaged changes over when
    /// the branches agree on the files concerned, and otherwise refuses with
    /// [`Error::WouldOverwrite`] — which lists every path in the way — having
    /// changed nothing. Use [`checkout_with`](Self::checkout_with) to overwrite
    /// local work deliberately.
    ///
    /// A merge in progress is refused while it has unresolved conflicts; once
    /// they are resolved, switching abandons it, keeping its result as local
    /// changes (as `git checkout` does).
    ///
    /// A branch that another worktree of the repository has checked out is
    /// refused, whatever the mode.
    pub fn checkout(&self, name: &str) -> Result<()> {
        self.checkout_with(name, crate::checkout::CheckoutMode::Safe)
    }

    /// [`checkout`](Self::checkout), choosing what happens to local work that is
    /// in the way: with [`CheckoutMode::Force`] everything is overwritten.
    ///
    /// [`CheckoutMode::Force`]: crate::checkout::CheckoutMode::Force
    pub fn checkout_with(&self, name: &str, mode: crate::checkout::CheckoutMode) -> Result<()> {
        let full = alloc::format!("refs/heads/{name}");
        let commit_id = self.refs.resolve(&full)?;
        self.check_branch_is_free(&full)?;

        // Capture where HEAD was, for the reflog "moving from X to Y" entry.
        let old = self.head_id().ok();
        let old_commit = old.unwrap_or_else(|| ObjectId::zero(self.algo));
        let from = match self.head() {
            Ok(Reference::Symbolic(b)) => b.strip_prefix("refs/heads/").unwrap_or(&b).to_string(),
            _ => old_commit.to_hex(),
        };

        self.plan_switch(old.as_ref(), &commit_id, mode)?
            .apply(self)?;
        self.refs.update("HEAD", &Reference::Symbolic(full))?;
        self.write_reflog(
            "HEAD",
            &old_commit,
            &commit_id,
            &alloc::format!("checkout: moving from {from} to {name}"),
        );
        self.clear_merge_state()
    }

    /// Adds a linked worktree at `path` checked out at `commit` (detached), as
    /// `git worktree add --detach` does. Its git directory is named after `path`.
    /// See [`create_worktree`](Self::create_worktree) for one with a branch.
    pub fn add_worktree(&self, path: &Path, commit: &ObjectId) -> Result<()> {
        use crate::worktrees::{NewWorktree, WorktreeHead};
        self.create_worktree(&NewWorktree::new(path, WorktreeHead::Detached(*commit)))?;
        Ok(())
    }

    /// Lists the linked worktrees that have a commit checked out (name →
    /// commit), whichever worktree this is opened in. See
    /// [`worktree_list`](Self::worktree_list) for more about them, and for the
    /// main one.
    pub fn worktrees(&self) -> Result<alloc::vec::Vec<(String, ObjectId)>> {
        let mut out: alloc::vec::Vec<_> = (self.worktree_list()?.into_iter())
            .filter_map(|w| Some((w.name?, w.head?)))
            .collect();
        out.sort();
        Ok(out)
    }

    /// Resets the current branch to `target`, and — depending on `mode` — the
    /// index and working tree with it (`git reset`).
    ///
    /// - [`ResetMode::Soft`] moves the branch ref only; the index and worktree
    ///   are left as they are (the changes become "staged" relative to the new
    ///   `HEAD`).
    /// - [`ResetMode::Mixed`] (git's default) also resets the index to
    ///   `target`'s tree, so nothing is staged; the worktree is untouched.
    /// - [`ResetMode::Hard`] additionally makes the working tree match
    ///   `target`, discarding local modifications and anything untracked in the
    ///   way of a tracked file. Requires a non-bare repo.
    ///
    /// - [`ResetMode::Merge`] restores the paths that differ from the index
    ///   and unresolved conflicts, preserving unrelated local modifications.
    ///
    /// All modes except [`ResetMode::Soft`] end a merge in progress.
    /// [`ResetMode::Soft`] is refused during one. The previous `HEAD` is recorded
    /// as `ORIG_HEAD`.
    pub fn reset(&self, mode: ResetMode, target: &ObjectId) -> Result<()> {
        self.reset_to(mode, target, &target.to_hex())
    }

    /// [`reset`](Self::reset), recording in the reflog that `target` was given
    /// as `name` (`reset: moving to HEAD~1`).
    pub fn reset_to(&self, mode: ResetMode, target: &ObjectId, name: &str) -> Result<()> {
        let commit = match self.read_object(target)? {
            Object::Commit(c) => c,
            other => {
                return Err(Error::UnexpectedType {
                    expected: ObjectType::Commit,
                    actual: other.object_type(),
                });
            }
        };

        if mode == ResetMode::Soft
            && (self.merge_state()?.is_some() || self.index()?.entries.iter().any(|e| e.stage != 0))
        {
            return Err(Error::Reference(
                "cannot do a soft reset in the middle of a merge".into(),
            ));
        }

        let old = self.head_id().ok();
        if mode != ResetMode::Soft {
            let mut lock = self.lock_index()?;
            match mode {
                ResetMode::Hard => {
                    if self.work_tree().is_none() {
                        return Err(Error::Io(
                            "reset --hard: bare repository has no work tree".into(),
                        ));
                    }
                    self.plan_trees(
                        None,
                        &commit.tree,
                        crate::checkout::CheckoutMode::Force,
                        false,
                    )?
                    .apply_locked(self, lock)?;
                }
                ResetMode::Merge => self
                    .plan_reset_merge(&commit.tree)?
                    .apply_locked(self, lock)?,
                ResetMode::Mixed => {
                    lock.prepare(&self.index_from_tree(&commit.tree)?)?;
                    lock.publish()?;
                }
                ResetMode::Soft => unreachable!(),
            }
        }
        if let Some(old) = &old {
            self.write_state_file("ORIG_HEAD", alloc::format!("{old}\n").as_bytes())?;
        }
        self.move_head(
            old.as_ref(),
            target,
            &alloc::format!("reset: moving to {name}"),
        )?;
        if mode != ResetMode::Soft {
            self.clear_merge_state()?;
        }
        Ok(())
    }

    /// Opens the work tree for race-free access (see
    /// [`crate::worktree_fs`]), or fails with `Error::Io(bare_msg)` for a
    /// bare repository — each caller names its own operation in that
    /// message, as the error text has always done.
    fn work_dir(&self, bare_msg: &str) -> Result<crate::worktree_fs::WorkDir> {
        let work = self.work_tree().ok_or_else(|| Error::Io(bare_msg.into()))?;
        crate::worktree_fs::WorkDir::open(work)
    }

    // ---- local porcelain ---------------------------------------------------

    /// Stages a working-tree file into the index: reads it, writes its blob to
    /// the object store, and inserts/updates the matching index entry (stat
    /// metadata is captured where the platform exposes it). `rel_path` is
    /// relative to the working-tree root; requires a non-bare repository.
    ///
    /// `rel_path` must be a plain repository path (`/`-separated, no `.`/`..`
    /// or empty components, no `.git`) — the same rule the index itself
    /// enforces — and is read through
    /// [`WorkDir`](crate::worktree_fs::WorkDir): beneath the work-tree root,
    /// with symbolic links refused at every directory component. So
    /// `add_path("evil/x")`, where `evil` is a link to a directory outside
    /// the work tree, finds nothing there (and stages a deletion, like any
    /// missing file) rather than reading — and committing — the outside file.
    /// The content, mode and stat metadata all come from that one read, so
    /// the index entry describes exactly the bytes that were hashed.
    pub fn add_path(&self, rel_path: &str) -> Result<ObjectId> {
        self.add_path_bytes(rel_path.as_bytes())
    }

    /// [`add_path`](Self::add_path) for a path that need not be UTF-8, as the
    /// index and status name them.
    ///
    /// The content is converted as the attributes and settings ask for: see
    /// [`crate::convert`], and [`set_notice_handler`](Self::set_notice_handler)
    /// for the warnings about it.
    pub fn add_path_bytes(&self, path: &[u8]) -> Result<ObjectId> {
        self.stage_file(path, false)
    }

    /// [`add_path_bytes`](Self::add_path_bytes) for a tracked file whose
    /// attributes, or the settings concerning line endings, have changed: it is
    /// converted as if it was new (`git add --renormalize`). Otherwise, a file
    /// that was not edited since keeps what is in the index, and one with CRLF
    /// line endings there keeps those, unless it is declared to be text.
    pub fn renormalize_path(&self, path: &[u8]) -> Result<ObjectId> {
        self.stage_file(path, true)
    }

    fn stage_file(&self, path: &[u8], renormalize: bool) -> Result<ObjectId> {
        let mut lock = self.lock_index()?;
        let mut index = self.index()?;
        let action = if renormalize {
            Stage::Renormalize
        } else {
            Stage::File
        };
        self.stage_paths(&mut index, &[(path.to_vec(), action)].into())?;
        let id = index.get(path).map_or(ObjectId::zero(self.algo), |e| e.id);
        lock.prepare(&index)?;
        lock.publish()?;
        Ok(id)
    }

    // ---- Git LFS ------------------------------------------------------------

    /// The local LFS object store (`<git-dir>/lfs/objects/`), which like the
    /// object database is shared by all worktrees.
    pub fn lfs_store(&self) -> crate::lfs::LfsStore<StdFs> {
        crate::lfs::LfsStore::new(StdFs::new(self.common_dir().join("lfs")))
    }

    /// Loads the repository's attribute rules, for any path in it: the per-user
    /// `core.attributesFile`, every `.gitattributes` in the work tree (the
    /// index's copy where the work tree has none), and `info/attributes`. A
    /// bare repository has only the first and the last.
    ///
    /// This walks the whole work tree: load once and query many paths. A
    /// `.gitattributes` that is a symbolic link is not followed.
    pub fn lfs_attributes(&self) -> Result<crate::lfs::attributes::Attributes> {
        crate::lfs::attribute_files::for_repository(self)
    }

    /// Loads the attribute rules for the given repository-relative `paths`
    /// alone, from the same files as [`lfs_attributes`](Self::lfs_attributes)
    /// but without walking the work tree. The result must not be asked about
    /// any other path.
    pub fn attributes_for<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<crate::lfs::attributes::Attributes> {
        crate::lfs::attribute_files::for_paths(self, paths)
    }

    /// Check attributes for the requested paths using a tree's attribute
    /// files, or those of the index when `tree` is absent. System, user and
    /// info attributes still apply. Work tree files are never consulted.
    pub fn snapshot_attributes<'a>(
        &self,
        tree: Option<&ObjectId>,
        paths: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<crate::lfs::attributes::Attributes> {
        crate::lfs::attribute_files::for_snapshot(self, tree, paths)
    }

    /// Loads the attribute rules that govern checking out `tree` into the
    /// directory `dest`, which must exist. As git does, they come from the
    /// `.gitattributes` files of the tree being checked out rather than from
    /// the work tree, which may hold another version or none yet; a file in
    /// `dest` is used only where the tree has none. The per-user and
    /// `info/attributes` files apply as in
    /// [`lfs_attributes`](Self::lfs_attributes).
    pub fn lfs_attributes_for_checkout(
        &self,
        tree: &ObjectId,
        dest: &Path,
    ) -> Result<crate::lfs::attributes::Attributes> {
        let dest = crate::worktree_fs::WorkDir::open(dest)?;
        crate::lfs::attribute_files::for_checkout(self, tree, &dest)
    }

    /// The clean filter: stores `content` in the LFS store and returns the
    /// pointer blob bytes that stand in for it in git.
    ///
    /// Content that already is a pointer (see
    /// [`Pointer::for_clean`](crate::lfs::Pointer::for_clean)) is returned
    /// unchanged and not stored, and so is empty content, as by `git lfs clean`.
    pub fn lfs_clean(&self, content: &[u8]) -> Result<alloc::vec::Vec<u8>> {
        if content.is_empty() || crate::lfs::Pointer::parse(content).is_ok() {
            return Ok(content.to_vec());
        }
        let pointer = self.lfs_store().write(content)?;
        Ok(pointer.serialize())
    }

    /// The smudge filter: if `blob` is an LFS pointer whose object is in the
    /// local LFS store, returns the real content; otherwise returns `blob`
    /// unchanged (an un-fetched pointer stays a pointer until `lfs fetch`).
    /// So does a pointer made by way of an LFS *extension*: the object is then
    /// not the file's content but what the extension turned it into.
    ///
    /// This looks at the content only. Whether the filter applies to a path at
    /// all — a pointer committed where no `filter=lfs` rule covers it is an
    /// ordinary file, which git leaves alone — is for the caller to ask
    /// [`lfs_attributes_for_checkout`](Self::lfs_attributes_for_checkout).
    pub fn lfs_smudge(&self, blob: &[u8]) -> Result<alloc::vec::Vec<u8>> {
        if let Ok((pointer, steps)) = crate::lfs::Pointer::parse_with_extensions(blob)
            && steps.is_empty()
        {
            if pointer.size == 0 {
                return Ok(alloc::vec::Vec::new());
            }
            let store = self.lfs_store();
            if store.contains(&pointer.oid) {
                let content = store.read(&pointer.oid)?;
                // Cleaning it must give the pointer back.
                if content.len() as u64 == pointer.size {
                    return Ok(content);
                }
            }
        }
        Ok(blob.to_vec())
    }

    /// Materializes the LFS-pointer files in the working tree to their real
    /// content (the `git lfs pull` / smudge-after-clone step).
    ///
    /// This is done for each index entry that a `filter=lfs` attribute covers
    /// (see [`lfs_attributes`](Self::lfs_attributes)) and whose working-tree
    /// file still is the pointer recorded in the index: if the object is
    /// missing from the local store it is obtained via `fetch` and stored
    /// (hash-verified), then the file is rewritten with the content, keeping
    /// its executable bit. Leave local changes and pointers whose
    /// extensions are unavailable alone. Check intermediate hashes before
    /// publishing any bytes returned by extension commands.
    ///
    /// The index's stat data is brought up to date for the files rewritten, so
    /// that git does not take them for modified. `fetch` is the transfer
    /// callback — the HTTP `LfsClient`, or any closure. If it fails, that ends
    /// the operation, with the files done so far in place. Returns the number
    /// of files smudged.
    pub fn lfs_smudge_worktree<F>(&self, mut fetch: F) -> Result<usize>
    where
        F: FnMut(&crate::lfs::Pointer) -> Result<alloc::vec::Vec<u8>>,
    {
        self.materialize_lfs(&crate::pathspec::Pathspec::default(), |p| {
            fetch(p).map(Some)
        })
    }

    /// Expand selected unchanged pointer files using only locally stored
    /// LFS objects. Missing objects leave their pointers in place.
    pub fn lfs_checkout(&self, paths: &crate::pathspec::Pathspec) -> Result<usize> {
        self.materialize_lfs(paths, |_| Ok(None))
    }

    fn materialize_lfs<F>(&self, paths: &crate::pathspec::Pathspec, fetch: F) -> Result<usize>
    where
        F: FnMut(&crate::lfs::Pointer) -> Result<Option<alloc::vec::Vec<u8>>>,
    {
        let mut smudged = alloc::vec::Vec::new();
        let result = self.lfs_smudge_files(paths, fetch, &mut smudged);
        if !smudged.is_empty() {
            // Downloading takes its time: start from the index as it is now,
            // and touch only what still is the entry that was looked at.
            let mut lock = self.lock_index()?;
            let mut index = self.index()?;
            smudged.sort_by(|a, b| a.path.cmp(&b.path));
            for e in index.entries.iter_mut().filter(|e| e.stage == 0) {
                let at = smudged.binary_search_by(|s| s.path.cmp(&e.path));
                if let Ok(at) = at
                    && smudged[at].id == e.id
                {
                    let s = &smudged[at];
                    (e.ctime, e.mtime) = (s.ctime, s.mtime);
                    (e.dev, e.ino, e.uid, e.gid) = (s.dev, s.ino, s.uid, s.gid);
                    e.size = s.size;
                }
            }
            lock.prepare(&index)?;
            lock.publish()?;
        }
        result
    }

    /// The files of [`lfs_smudge_worktree`](Self::lfs_smudge_worktree). Puts a
    /// fresh index entry in `smudged` for each one rewritten
    /// that is unmodified now.
    fn lfs_smudge_files<F>(
        &self,
        selection: &crate::pathspec::Pathspec,
        mut fetch: F,
        smudged: &mut alloc::vec::Vec<crate::index::IndexEntry>,
    ) -> Result<usize>
    where
        F: FnMut(&crate::lfs::Pointer) -> Result<Option<alloc::vec::Vec<u8>>>,
    {
        use crate::lfs::Pointer;
        use crate::object::tree::FileMode;
        let wd = self.work_dir("lfs pull: bare repository has no work tree")?;
        let store = self.lfs_store();
        let index = self.index()?;
        let paths = index.entries.iter().map(|e| &e.path[..]);
        let converter =
            conversion::Converter::for_paths(self, self.effective_config()?, Some(&index), paths)?;
        let mut count = 0;

        for entry in &index.entries {
            if entry.stage != 0
                || !selection.matches(&entry.path)
                || !converter.attributes.is_lfs(&entry.path)
            {
                continue;
            }
            // Defense in depth (D4): `Index::parse` already rejects unsafe
            // paths, but re-validate here before handing the path to the work
            // tree so this write sink is safe even if reached with an
            // unvalidated path. Skip anything that is not a safe relative path.
            if !crate::index::is_safe_index_path(&entry.path) {
                continue;
            }
            // Read through `WorkDir`: beneath the root, no link crossed. A
            // missing or unreadable file is skipped, as is a symbolic link —
            // its target is never read, nor written through below.
            // Already materialized files may be many gigabytes. Inspect
            // the open handle before allocating space to read a pointer.
            let Ok(crate::worktree_fs::WorkRead::Entry(file)) = wd.read_unless(&entry.path, |m| {
                m.len() >= crate::lfs::MAX_POINTER_LEN as u64
            }) else {
                continue;
            };
            if file.mode == FileMode::Symlink {
                continue;
            }
            let Ok((pointer, steps)) = Pointer::parse_with_extensions(&file.content) else {
                continue;
            };
            let recorded = match self.read_object(&entry.id) {
                Ok(Object::Blob(blob)) => Pointer::parse_with_extensions(&blob),
                _ => continue,
            };
            if !recorded.is_ok_and(|(r, ext)| r == pointer && ext == steps)
                || !converter.can_expand(&steps)
            {
                continue;
            }

            let content = if pointer.size == 0 && steps.is_empty() {
                alloc::vec::Vec::new()
            } else if store.contains(&pointer.oid) {
                store.read(&pointer.oid)?
            } else {
                let Some(content) = fetch(&pointer)? else {
                    continue;
                };
                store.write_verified(&pointer, &content)?;
                content
            };
            if content.len() as u64 != pointer.size {
                return Err(Error::InvalidOid(
                    "LFS object size differs from pointer".into(),
                ));
            }
            let content = converter.undo_extensions(&entry.path, &steps, content)?;
            // Downloads and extension programs can take time. Preserve a
            // concurrent edit and leave the pointer intact on write error.
            if !wd
                .read(&entry.path)?
                .is_some_and(|now| now.content == file.content && now.mode == file.mode)
            {
                continue;
            }
            let mode = if file.mode == FileMode::Executable {
                0o777
            } else {
                0o666
            };
            wd.write_atomic(&entry.path, &content, mode)?;
            count += 1;

            // Vouch for the file only if staging it would record the very blob
            // in the index (a pointer in another form would be a change), and
            // only for what was just written.
            let how = conversion::Clean::compare(Some(&entry.id));
            let at = converter.at(&entry.path)?;
            let cleaned = converter.clean(&at, &entry.path, (&content[..]).into(), how)?;
            if crate::hash::hash_object(self.algo, ObjectType::Blob, &cleaned) == entry.id
                && let Ok(Some(now)) = wd.read(&entry.path)
                && now.content == content
            {
                smudged.push(build_index_entry(
                    &now.metadata,
                    false,
                    &entry.path,
                    entry.id,
                ));
            }
        }
        Ok(count)
    }

    /// Registers an LFS tracking pattern by appending it to the root
    /// `.gitattributes` (the equivalent of `git lfs track <pattern>`).
    /// Idempotent.
    ///
    /// The pattern is escaped as `git lfs track` does: a space is written
    /// `[[:space:]]`, and `#` and `\` are taken literally. Globs stay active.
    pub fn lfs_track(&self, pattern: &str) -> Result<()> {
        let wd = self.work_dir("lfs track: bare repository has no work tree")?;
        // Handled as bytes, so that what is there is kept whatever its
        // encoding. A missing `.gitattributes` starts empty; so does a link,
        // which is not followed.
        let mut out = wd.read_file(b".gitattributes")?.unwrap_or_default();
        let mut line = crate::lfs::attributes::escape_tracked_pattern(pattern.as_bytes());
        line.extend_from_slice(b" filter=lfs diff=lfs merge=lfs -text");
        if out.split(|&b| b == b'\n').any(|l| l.trim_ascii() == line) {
            return Ok(());
        }
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(&line);
        out.push(b'\n');
        // Written beneath the root: whatever was at `.gitattributes` (a link
        // included) is replaced by a regular file, never written through.
        wd.write_file(b".gitattributes", &out, false)?;
        Ok(())
    }

    /// Removes a path from the index and the working tree (`git rm`). It is not
    /// an error for the working-tree file to be already gone.
    pub fn remove_path(&self, rel_path: &str) -> Result<()> {
        self.remove_path_bytes(rel_path.as_bytes())
    }

    /// [`remove_path`](Self::remove_path) for a path that need not be UTF-8.
    pub fn remove_path_bytes(&self, path: &[u8]) -> Result<()> {
        let mut index = self.index()?;
        let before = index.entries.len();
        index.entries.retain(|e| e.path != path);
        if index.entries.len() == before {
            let shown = String::from_utf8_lossy(path);
            return Err(Error::Io(alloc::format!(
                "pathspec '{shown}' did not match any tracked file"
            )));
        }
        self.write_index(&index)?;
        // Best-effort, as before: the file may be gone already. Removal goes
        // through `WorkDir`, so a path under a directory that is (now) a link
        // removes nothing outside the work tree; a link at the leaf is
        // removed itself.
        if let Some(work) = self.work_tree()
            && let Ok(wd) = crate::worktree_fs::WorkDir::open(work)
        {
            let _ = wd.remove_file(path);
        }
        Ok(())
    }

    /// Renames a tracked file or directory in both the working tree and the
    /// index (`git mv`).
    ///
    /// `src` must be tracked and `dst` must not already be. The working-tree
    /// file is moved (creating destination directories) and the index entry is
    /// re-pathed, preserving its blob id and mode — no re-hash. A directory
    /// moves with everything in it, tracked or not. Both paths are relative to
    /// the work-tree root and `dst` is validated against path traversal.
    pub fn mv(&self, src: &str, dst: &str) -> Result<()> {
        self.mv_all(&[(src, dst)], false)
    }

    /// [`mv`](Self::mv) for several `(source, destination)` pairs, with the
    /// index written once at the end. Paths need not be UTF-8.
    ///
    /// With `overwrite`, a destination that is a file already, tracked or not,
    /// is replaced. Without it, a tracked one is an error; the caller is to
    /// look for untracked ones.
    ///
    /// All pairs are checked against the index before anything is moved. If
    /// moving one fails nevertheless, the index still records the pairs moved
    /// up to then, so that it agrees with the work tree. Moves that also
    /// edit submodule metadata instead try to roll back the batch on failure.
    pub fn mv_all<S, D>(&self, moves: &[(S, D)], overwrite: bool) -> Result<()>
    where
        S: AsRef<[u8]>,
        D: AsRef<[u8]>,
    {
        /// Whether `path` is `dir`, or lies in it.
        fn within(path: &[u8], dir: &[u8]) -> bool {
            path.strip_prefix(dir)
                .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
        }
        let wd = self.work_dir("cannot mv: bare repository has no work tree")?;

        let lock = self.lock_index()?;
        let mut index = self.index()?;
        for (src, dst) in moves {
            let (src, dst) = (src.as_ref(), dst.as_ref());
            let (from, to) = (String::from_utf8_lossy(src), String::from_utf8_lossy(dst));
            let mut sources = (index.entries.iter())
                .filter(|e| within(&e.path, src))
                .peekable();
            if src.is_empty() || sources.peek().is_none() {
                return Err(Error::Io(alloc::format!(
                    "mv: '{from}' is not under version control"
                )));
            }
            if sources.any(|e| e.stage != 0) {
                return Err(Error::Io(alloc::format!("mv: '{from}' has conflicts")));
            }
            if !overwrite && index.entries.iter().any(|e| e.path == dst) {
                return Err(Error::Io(alloc::format!(
                    "mv: destination '{to}' already exists in the index"
                )));
            }
            if !crate::index::is_safe_index_path(dst) {
                return Err(Error::Io(alloc::format!(
                    "mv: unsafe destination path '{to}'"
                )));
            }
            if within(dst, src) {
                return Err(Error::Io(alloc::format!(
                    "mv: cannot move '{from}' into itself"
                )));
            }
        }

        let modules = crate::worktrees::ModuleChanges::moving(self, &index, moves)?;
        let staged = modules.stage()?;
        let reconnect = !staged.is_empty();
        let mut done = 0;
        let mut result = Ok(());
        for (src, dst) in moves {
            let (src, dst) = (src.as_ref(), dst.as_ref());
            // `WorkDir::rename` creates `dst`'s missing parents and moves the
            // entry with neither path crossing a link, so neither end of the
            // move can be redirected outside the work tree. Every failure is
            // reported as `Error::Io`, as before.
            result = wd.rename(src, dst).map_err(|e| match e {
                Error::Io(m) => Error::Io(m),
                other => Error::Io(other.to_string()),
            });
            if result.is_err() {
                break;
            }
            done += 1;
            // What was tracked at the destination is gone. So is what was in a
            // directory of that name, or a file in the place of a directory
            // leading there: the index cannot hold both.
            index.entries.retain(|e| {
                within(&e.path, src) || !(within(&e.path, dst) || within(dst, &e.path))
            });
            for e in &mut index.entries {
                if within(&e.path, src) {
                    e.path.splice(..src.len(), dst.iter().copied());
                }
            }
        }
        if (result.is_ok() || !reconnect)
            && let Err(e) = modules.publish(staged, self, &mut index, lock)
        {
            result = Err(e);
        }
        if result.is_err() && reconnect {
            for (from, to) in moves[..done].iter().rev() {
                if wd.kind(from.as_ref())?.is_none() {
                    wd.rename(to.as_ref(), from.as_ref())?;
                }
            }
        }
        result
    }

    /// Creates a commit from the current index and advances the current branch.
    ///
    /// Builds the tree from the staged index, uses the resolved `HEAD` (if any)
    /// as the parent, writes the commit object, and updates the ref that
    /// `HEAD` points at (creating it for an unborn branch). Returns the new
    /// commit id.
    ///
    /// If a merge is in progress ([`merge_state`](Self::merge_state)), this
    /// concludes it: the merged commits become further parents, and the state is
    /// cleared. That fails while there are unresolved conflicts.
    pub fn commit(
        &self,
        message: &[u8],
        author: crate::object::Signature,
        committer: crate::object::Signature,
    ) -> Result<ObjectId> {
        let tree = crate::tree_builder::write_tree_from_index(&self.odb, &self.index()?)?;

        self.commit_snapshot(tree, self.head_id().ok(), false, message, author, committer)
    }

    /// Commit a prepared tree against the expected tip, without re-reading
    /// the index. Amending replaces the tip and retains its parents.
    pub fn commit_snapshot(
        &self,
        tree: ObjectId,
        old: Option<ObjectId>,
        amend: bool,
        message: &[u8],
        author: crate::object::Signature,
        committer: crate::object::Signature,
    ) -> Result<ObjectId> {
        self.commit_snapshot_with_signer(tree, old, amend, message, (author, committer), |_| {
            Ok(None)
        })
    }

    /// Like [`Self::commit_snapshot`], with an optional signature supplied by
    /// the caller after resolving all parents. Return an armored signature or
    /// None for an unsigned commit. A signing error leaves HEAD and merge
    /// state untouched. This method never launches an external program.
    pub fn commit_snapshot_with_signer<E: From<Error>>(
        &self,
        tree: ObjectId,
        old: Option<ObjectId>,
        amend: bool,
        message: &[u8],
        identities: (crate::object::Signature, crate::object::Signature),
        sign: impl FnOnce(
            &crate::object::Commit,
        ) -> core::result::Result<Option<alloc::vec::Vec<u8>>, E>,
    ) -> core::result::Result<ObjectId, E> {
        let (author, committer) = identities;
        let merging = self.merge_state()?;
        let mut parents: alloc::vec::Vec<ObjectId> = if amend {
            if merging.is_some() {
                return Err(Error::Reference("cannot amend during a merge".into()).into());
            }
            let id = old.ok_or_else(|| Error::Reference("nothing to amend".into()))?;
            let Object::Commit(previous) = self.read_object(&id)? else {
                return Err(Error::Reference("HEAD is not a commit".into()).into());
            };
            previous.parents
        } else {
            old.into_iter().collect()
        };
        if let Some(state) = &merging {
            for head in &state.heads {
                if !parents.contains(head) {
                    parents.push(*head);
                }
            }
            // A parent the others contain adds nothing, unless it was asked
            // for.
            if !state.no_fast_forward {
                let mut needed = alloc::vec::Vec::new();
                for (i, p) in parents.iter().enumerate() {
                    let mut contained = false;
                    for (j, other) in parents.iter().enumerate() {
                        contained |= i != j && crate::walk::is_ancestor(&self.odb, p, other)?;
                    }
                    if !contained {
                        needed.push(*p);
                    }
                }
                parents = needed;
            }
        }

        let mut commit = crate::object::Commit {
            tree,
            parents,
            author,
            committer,
            extra_headers: alloc::vec::Vec::new(),
            message: message.to_vec(),
        };
        if let Some(armor) = sign(&commit)? {
            commit.append_signature(&armor);
        }
        let id = self.odb.write(ObjectType::Commit, &commit.serialize())?;
        // Reflog: "commit: <summary>" on the branch (mirrored to HEAD).
        let kind = match (&old, &merging) {
            (None, _) => " (initial)",
            (_, Some(_)) => " (merge)",
            _ if amend => " (amend)",
            _ if self.read_state_file("CHERRY_PICK_HEAD")?.is_some() => " (cherry-pick)",
            _ => "",
        };
        let summary = String::from_utf8_lossy(commit_summary(message));
        self.move_head(
            old.as_ref(),
            &id,
            &alloc::format!("commit{kind}: {summary}"),
        )?;
        self.clear_merge_state()?;
        Ok(id)
    }

    /// Points the branch that `HEAD` references at `id`. If `HEAD` is detached
    /// (a direct ref), updates `HEAD` itself.
    ///
    /// It is not checked what the branch was before; for that, there is
    /// [`RefStore::update_if`].
    pub fn update_current_branch(&self, id: &ObjectId) -> Result<()> {
        match self.head()? {
            Reference::Symbolic(branch) => self.refs.update(&branch, &Reference::Direct(*id)),
            Reference::Direct(_) => self.refs.update("HEAD", &Reference::Direct(*id)),
        }
    }

    /// Appends a reflog entry for `refname` (`logs/<refname>`), and mirrors it to
    /// `logs/HEAD` when `refname` is the branch `HEAD` currently points at — so
    /// `git reflog` (which reads `logs/HEAD`) shows commits/resets on the current
    /// branch. Best-effort: a reflog write failure never fails the ref update.
    pub fn write_reflog(&self, refname: &str, old: &ObjectId, new: &ObjectId, message: &str) {
        let line = self.reflog_line(old, new, message);
        let _ = self.append_log_file(refname, &line);
        if refname != "HEAD"
            && let Ok(Reference::Symbolic(head_branch)) = self.head()
            && head_branch == refname
        {
            let _ = self.append_log_file("HEAD", &line);
        }
    }

    /// Append only to the named reflog. Use this when a transaction also
    /// updates HEAD and supplies its own separate HEAD entry.
    pub fn write_reflog_only(&self, refname: &str, old: &ObjectId, new: &ObjectId, message: &str) {
        let _ = self.append_log_file(refname, &self.reflog_line(old, new, message));
    }

    fn reflog_line(&self, old: &ObjectId, new: &ObjectId, message: &str) -> alloc::vec::Vec<u8> {
        let sig = self
            .reflog_identity()
            .unwrap_or_else(|_| self.signature_now());
        let mut line = alloc::format!("{} {} ", old.to_hex(), new.to_hex()).into_bytes();
        sig.write_to(&mut line);
        // Git leaves out the tab if there is nothing to follow.
        if !message.is_empty() {
            line.push(b'\t');
            line.extend_from_slice(message.as_bytes());
        }
        line.push(b'\n');
        line
    }

    /// Expires reflog entries for `refname` older than `expire_before` (a Unix
    /// timestamp), rewriting `logs/<refname>` with only the entries at or after
    /// the cutoff. Returns how many entries were dropped (0 if there is no log).
    /// This is `git reflog expire`'s core: prune stale history so unreachable
    /// objects it pinned can later be `gc`'d.
    pub fn reflog_expire(&self, refname: &str, expire_before: i64) -> Result<usize> {
        let path = self.reflog_path(refname);
        // As bytes: names in there need not be UTF-8.
        let content = if self.refs.is_reftable() {
            self.refs.table_logs()?.remove(refname).unwrap_or_default()
        } else {
            match std::fs::read(&path) {
                Ok(c) => c,
                Err(_) => return Ok(0),
            }
        };
        let mut kept = alloc::vec::Vec::new();
        let mut removed = 0usize;
        for raw in content.split_inclusive(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(raw);
            // A reflog line is "<old> <new> <ident> <email> <time> <tz>\t<msg>";
            // the two whitespace tokens before the TAB are <time> <tz>.
            let time = line
                .split_once('\t')
                .and_then(|(meta, _)| meta.rsplit(' ').nth(1))
                .and_then(|t| t.parse::<i64>().ok())
                .unwrap_or(i64::MAX); // unparseable → keep (fail safe)
            kept.push((time >= expire_before).then_some(raw));
            if time < expire_before {
                removed += 1;
            }
        }
        if self.refs.is_reftable() {
            if removed > 0 {
                self.refs.edit_table_log(refname, &content, &kept, None)?;
            }
        } else {
            let data: alloc::vec::Vec<u8> = kept.into_iter().flatten().flatten().copied().collect();
            std::fs::write(&path, data).map_err(|e| Error::Io(e.to_string()))?;
        }
        Ok(removed)
    }

    /// Appends one raw line to `logs/<refname>`, creating parent directories.
    fn append_log_file(&self, refname: &str, line: &[u8]) -> Result<()> {
        if self.refs.is_reftable() {
            return self.refs.append_table_log(refname, line);
        }
        use std::io::Write;
        let path = self.reflog_path(refname);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::Io(e.to_string()))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| Error::Io(e.to_string()))?;
        f.write_all(line).map_err(|e| Error::Io(e.to_string()))
    }
}

/// Builds an index entry for a freshly-staged file, capturing stat metadata
/// where the platform exposes it (including Windows file times).
///
/// `meta` is the [`WorkEntry::metadata`](crate::worktree_fs::WorkEntry) of
/// the very read whose content was hashed — for a symlink (`is_link`) the
/// link's own stat, as git records it, not its target's — so no second,
/// racy, by-path `stat` can describe a different file than the blob.
pub(crate) fn build_index_entry(
    meta: &std::fs::Metadata,
    is_link: bool,
    rel: &[u8],
    id: ObjectId,
) -> crate::index::IndexEntry {
    let size = meta.len().min(u32::MAX as u64) as u32;
    let (ctime, mtime, dev, ino, mut mode, uid, gid) = stat_fields(meta);
    if is_link {
        mode = 0o120000;
    }
    crate::index::IndexEntry {
        ctime,
        mtime,
        dev,
        ino,
        mode,
        uid,
        gid,
        size,
        id,
        stage: 0,
        assume_valid: false,
        extended_flags: 0,
        path: rel.to_vec(),
    }
}

/// Whether `meta`, of the file at the path of `e`, is what this entry of an
/// index written at the time `written` has on record, so that git would take
/// the file for unmodified without looking at it. That is not so if it could
/// have been edited in the second in which the index was written.
fn describes_file(
    written: Option<u32>,
    e: &crate::index::IndexEntry,
    meta: &std::fs::Metadata,
) -> bool {
    let known = |a: (u32, u32), b: (u32, u32)| a.0 == b.0 && (a.1 == b.1 || a.1 == 0);
    let now = build_index_entry(meta, false, b"", e.id);
    e.stage == 0
        && e.size != 0
        && e.size == now.size
        && e.mtime.0 != 0
        && written.is_some_and(|written| e.mtime.0 < written)
        && modified_seconds(meta) == Some(e.mtime.0)
        // Elsewhere, there is nothing else to go by.
        && (!cfg!(unix)
            || known(e.mtime, now.mtime)
                && known(e.ctime, now.ctime)
                && (e.ino, e.uid, e.gid) == (now.ino, now.uid, now.gid))
}

/// The modification time of a file in seconds since 1970, cut to 32 bits as the
/// index stores it. Unlike [`stat_fields`] this works on every system.
fn modified_seconds(meta: &std::fs::Metadata) -> Option<u32> {
    let time = meta.modified().ok()?;
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since.as_secs() as u32)
}

#[cfg(unix)]
#[allow(clippy::type_complexity)]
fn stat_fields(meta: &std::fs::Metadata) -> ((u32, u32), (u32, u32), u32, u32, u32, u32, u32) {
    use std::os::unix::fs::MetadataExt;
    let exec = meta.mode() & 0o111 != 0;
    let git_mode = if exec { 0o100755 } else { 0o100644 };
    (
        (meta.ctime() as u32, meta.ctime_nsec() as u32),
        (meta.mtime() as u32, meta.mtime_nsec() as u32),
        meta.dev() as u32,
        meta.ino() as u32,
        git_mode,
        meta.uid(),
        meta.gid(),
    )
}

#[cfg(not(unix))]
#[allow(clippy::type_complexity)]
fn stat_fields(meta: &std::fs::Metadata) -> ((u32, u32), (u32, u32), u32, u32, u32, u32, u32) {
    // Git for Windows uses creation time as st_ctime. This is useful to
    // Git's index reader but is not proof that a file has not been edited.
    let time = |value: std::io::Result<std::time::SystemTime>| {
        value
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as u32, d.subsec_nanos()))
            .unwrap_or_default()
    };
    (
        time(meta.created()),
        time(meta.modified()),
        0,
        0,
        0o100644,
        0,
        0,
    )
}

/// The first line of a commit message (its summary), for reflog entries.
fn commit_summary(message: &[u8]) -> &[u8] {
    match message.iter().position(|&b| b == b'\n') {
        Some(nl) => &message[..nl],
        None => message,
    }
}

/// The raw stat/index mode bits for a tree [`FileMode`].
pub(crate) fn mode_bits(mode: crate::object::tree::FileMode) -> u32 {
    use crate::object::tree::FileMode;
    match mode {
        FileMode::Tree => 0o040000,
        FileMode::Regular => 0o100644,
        FileMode::Executable => 0o100755,
        FileMode::Symlink => 0o120000,
        FileMode::Gitlink => 0o160000,
    }
}

/// Whether the file `name` of a git directory is one all worktrees share.
fn is_shared_path(name: &str) -> bool {
    use crate::refs::is_per_worktree_ref;
    let (first, rest) = name.split_once('/').unwrap_or((name, ""));
    match first {
        "refs" => !is_per_worktree_ref(name),
        "logs" => rest.is_empty() || !is_per_worktree_ref(rest),
        "info" => rest != "sparse-checkout",
        "branches" | "common" | "hooks" | "lost-found" | "objects" | "remotes" | "rr-cache"
        | "svn" | "worktrees" => true,
        _ => matches!(
            name.strip_suffix(".lock").unwrap_or(name),
            "config" | "gc.pid" | "packed-refs" | "shallow"
        ),
    }
}

/// Determines a repository's object format from its config
/// (`extensions.objectformat`), defaulting to SHA-1.
fn detect_algo(git_dir: &Path) -> Result<HashAlgo> {
    let fs = StdFs::new(git_dir);
    let bytes = match fs.read("config") {
        Ok(b) => b,
        Err(_) => return Ok(HashAlgo::Sha1),
    };
    let cfg = Config::parse(&String::from_utf8_lossy(&bytes))?;
    if cfg
        .get("extensions", None, "refstorage")
        .is_some_and(|v| v.eq_ignore_ascii_case("reftable"))
        && !fs.exists("reftable/tables.list")
    {
        return Err(Error::Reference("missing reftable stack".into()));
    }
    match cfg.get("extensions", None, "objectformat") {
        Some("sha256") => Ok(HashAlgo::Sha256),
        _ => Ok(HashAlgo::Sha1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(alloc::format!("puregit-repo-{name}-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn init_open_roundtrip() {
        let dir = scratch("init");
        let repo = Repository::init(&dir).unwrap();
        assert_eq!(repo.algo(), HashAlgo::Sha1);

        // HEAD is the symbolic ref to main.
        match repo.head().unwrap() {
            Reference::Symbolic(t) => assert_eq!(t, "refs/heads/main"),
            _ => panic!("expected symbolic HEAD"),
        }

        // Write a blob and read it back.
        let id = repo.write_object(ObjectType::Blob, b"hello\n").unwrap();
        let obj = repo.read_object(&id).unwrap();
        assert_eq!(obj, Object::Blob(b"hello\n".to_vec()));

        // Reopen and find the same object.
        let repo2 = Repository::open(&dir).unwrap();
        assert!(repo2.objects().contains(&id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_discovers_from_subdirectory() {
        let dir = scratch("discover");
        let repo = Repository::init(&dir).unwrap();
        let id = repo.write_object(ObjectType::Blob, b"hi\n").unwrap();

        // A nested subdirectory.
        let sub = dir.join("a").join("b");
        std::fs::create_dir_all(&sub).unwrap();

        // Opening from the subdirectory finds the repo above it.
        let found = Repository::open(&sub).unwrap();
        assert_eq!(found.work_tree().unwrap(), dir.as_path());
        assert!(found.objects().contains(&id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_and_private_files() {
        for shared in [
            "config",
            "config.lock",
            "packed-refs",
            "shallow",
            "info/exclude",
            "logs",
            "logs/refs/heads/x",
            "refs/heads/x",
            "objects/pack",
            "hooks",
            "worktrees/x/HEAD",
        ] {
            assert!(is_shared_path(shared), "{shared}");
        }
        for own in [
            "HEAD",
            "HEAD.lock",
            "MERGE_HEAD",
            "config.worktree",
            "info/sparse-checkout",
            "logs/HEAD",
            "logs/refs/bisect/bad",
            "refs/worktree/x",
            "modules/x",
            "commondir",
        ] {
            assert!(!is_shared_path(own), "{own}");
        }
    }

    #[test]
    fn sha256_repo() {
        let dir = scratch("sha256");
        let repo = Repository::init_with(&dir, HashAlgo::Sha256).unwrap();
        assert_eq!(repo.algo(), HashAlgo::Sha256);
        let repo2 = Repository::open(&dir).unwrap();
        assert_eq!(repo2.algo(), HashAlgo::Sha256);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sig() -> crate::object::Signature {
        crate::object::Signature {
            name: b"Tester".to_vec(),
            email: b"t@example.com".to_vec(),
            time: 1_700_000_000,
            tz: b"+0000".to_vec(),
        }
    }

    #[test]
    fn repack_with_bitmap_produces_a_valid_bitmap() {
        let dir = scratch("bitmap");
        let mut repo = Repository::init(&dir).unwrap();
        for i in 0..4 {
            std::fs::write(dir.join("f.txt"), alloc::format!("line {i}\n")).unwrap();
            repo.add_path("f.txt").unwrap();
            repo.commit(alloc::format!("c{i}\n").as_bytes(), sig(), sig())
                .unwrap();
        }

        let packed = repo.repack_with_bitmap().unwrap();
        assert!(packed >= 8); // 4 commits + trees + blobs

        // The pack, its index, the bitmap, and the reverse index all landed.
        let pack_dir = repo.git_dir().join("objects/pack");
        let has = |ext: &str| {
            std::fs::read_dir(&pack_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().ends_with(ext))
        };
        assert!(has(".pack") && has(".idx") && has(".bitmap") && has(".rev"));

        // The bitmap parses: BITM header with one entry per commit, then four
        // type bitmaps.
        let bm_path = std::fs::read_dir(&pack_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().ends_with(".bitmap"))
            .unwrap()
            .path();
        let bm = std::fs::read(&bm_path).unwrap();
        assert_eq!(&bm[..4], b"BITM");
        assert_eq!(u32::from_be_bytes([bm[8], bm[9], bm[10], bm[11]]), 4); // 4 commits
        let mut off = 12 + HashAlgo::Sha1.raw_len();
        for _ in 0..4 {
            let (_, n) = crate::pack::ewah::Ewah::from_bytes(&bm[off..]).unwrap();
            off += n;
        }

        // Objects are still readable after the loose copies were removed.
        assert!(repo.objects().contains(&repo.head_id().unwrap()));
    }

    #[test]
    fn add_commit_log_cycle() {
        let dir = scratch("commit");
        let repo = Repository::init(&dir).unwrap();

        // Stage two files (one nested) and commit.
        std::fs::write(dir.join("a.txt"), b"hello\n").unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), b"fn main() {}\n").unwrap();
        repo.add_path("a.txt").unwrap();
        repo.add_path("src/main.rs").unwrap();

        let c1 = repo.commit(b"first\n", sig(), sig()).unwrap();
        assert_eq!(repo.head_id().unwrap(), c1);

        // The branch ref now points at the commit.
        assert_eq!(repo.refs().resolve("refs/heads/main").unwrap(), c1);

        // A second commit has the first as its parent.
        std::fs::write(dir.join("a.txt"), b"hello\nworld\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let c2 = repo.commit(b"second\n", sig(), sig()).unwrap();

        let commit2 = match repo.read_object(&c2).unwrap() {
            Object::Commit(c) => c,
            _ => panic!("not a commit"),
        };
        assert_eq!(commit2.parents, alloc::vec![c1]);

        // History walks back through both commits.
        let history: alloc::vec::Vec<_> = crate::walk::RevWalk::new(repo.objects(), &[c2])
            .map(|r| r.unwrap().0)
            .collect();
        assert_eq!(history, alloc::vec![c2, c1]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_stages_deletion_and_rm() {
        let dir = scratch("rm");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"a\n").unwrap();
        std::fs::write(dir.join("b.txt"), b"b\n").unwrap();
        repo.add_path("a.txt").unwrap();
        repo.add_path("b.txt").unwrap();
        assert_eq!(repo.index().unwrap().entries.len(), 2);

        // Deleting the file then `add`-ing stages the removal.
        std::fs::remove_file(dir.join("a.txt")).unwrap();
        repo.add_path("a.txt").unwrap();
        let idx = repo.index().unwrap();
        assert_eq!(idx.entries.len(), 1);
        assert!(idx.get(b"a.txt").is_none());

        // `rm` removes from the index and the work tree.
        repo.remove_path("b.txt").unwrap();
        assert_eq!(repo.index().unwrap().entries.len(), 0);
        assert!(!dir.join("b.txt").exists());
        // Removing an untracked path errors.
        assert!(repo.remove_path("nope.txt").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lfs_clean_store_smudge_cycle() {
        use crate::lfs::Pointer;

        let dir = scratch("lfs");
        let repo = Repository::init(&dir).unwrap();
        repo.lfs_track("*.bin").unwrap();

        // A "large" binary file (bigger than a pointer).
        let big: alloc::vec::Vec<u8> = (0..5000u32).map(|i| (i % 256) as u8).collect();
        std::fs::write(dir.join("asset.bin"), &big).unwrap();

        // add runs the clean filter: the committed blob is a pointer, the real
        // content lands in the LFS store.
        repo.add_path("asset.bin").unwrap();
        let idx = repo.index().unwrap();
        let entry = idx.get(b"asset.bin").unwrap();
        let (_, blob) = repo.objects().read(&entry.id).unwrap();
        assert!(
            Pointer::is_pointer(&blob),
            "committed blob should be a pointer"
        );
        let pointer = Pointer::parse(&blob).unwrap();
        assert_eq!(pointer, Pointer::for_content(&big));
        assert!(repo.lfs_store().contains(&pointer.oid));

        // The pointer blob is tiny; the real content is stored out of band.
        assert!(blob.len() < 200);

        // The smudge filter restores the real content from the local store.
        assert_eq!(repo.lfs_smudge(&blob).unwrap(), big);

        // A non-tracked file is stored inline (no pointer).
        std::fs::write(dir.join("notes.txt"), b"plain\n").unwrap();
        repo.add_path("notes.txt").unwrap();
        let (_, txt) = repo
            .objects()
            .read(&repo.index().unwrap().get(b"notes.txt").unwrap().id)
            .unwrap();
        assert_eq!(txt, b"plain\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_tree_roundtrips_the_index() {
        // Build a repo with a nested tree, capture its index, write the tree,
        // then read that tree back into a fresh index and compare.
        let dir = scratch("readtree");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"aaa\n").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/b.txt"), b"bbb\n").unwrap();
        repo.add_path("a.txt").unwrap();
        repo.add_path("sub/b.txt").unwrap();
        let tree =
            crate::tree_builder::write_tree_from_index(repo.objects(), &repo.index().unwrap())
                .unwrap();

        // Read the tree into the index; the staged (path, mode, id) set must
        // match what write-tree consumed, across the subdirectory boundary.
        repo.read_tree(&tree).unwrap();
        let idx = repo.index().unwrap();
        let mut got: Vec<(Vec<u8>, u32, ObjectId)> = idx
            .entries
            .iter()
            .map(|e| (e.path.clone(), e.mode, e.id))
            .collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, b"a.txt");
        assert_eq!(got[0].1, 0o100644);
        assert_eq!(got[1].0, b"sub/b.txt");
        // Re-writing the tree from the read-back index yields the same tree id.
        let tree2 = crate::tree_builder::write_tree_from_index(repo.objects(), &idx).unwrap();
        assert_eq!(tree, tree2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mv_all_moves_directories_and_keeps_the_index_entries() {
        let dir = scratch("mvall");
        let repo = Repository::init(&dir).unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        for name in ["a", "b", "d/x", "d/s/y", "dd"] {
            write(name, name);
            repo.add_path(name).unwrap();
        }
        let id = |name: &str| repo.index().unwrap().get(name.as_bytes()).map(|e| e.id);
        let (a, x) = (id("a"), id("d/x"));
        write("a", "edited"); // must not be staged by the move
        write("d/untracked", "u");

        // Nothing moves unless every pair is fine.
        assert!(repo.mv_all(&[("d", "e"), ("a", "b")], false).is_err());
        assert!(repo.mv_all(&[("d", "e"), ("none", "n")], true).is_err());
        assert!(repo.mv_all(&[("d", "d/in")], true).is_err());
        assert!(repo.mv_all(&[("d", "e"), ("a", ".git/x")], true).is_err());
        assert!(dir.join("d/x").exists());

        repo.mv_all(&[("d", "e"), ("a", "b")], true).unwrap();
        let index = repo.index().unwrap();
        let paths: alloc::vec::Vec<_> = index.entries.iter().map(|e| &e.path[..]).collect();
        assert_eq!(paths, [&b"b"[..], b"dd", b"e/s/y", b"e/x"]);
        assert_eq!((id("b"), id("e/x")), (a, x));
        assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"edited");
        assert!(dir.join("e/untracked").exists() && !dir.join("d").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mv_renames_tracked_file() {
        let dir = scratch("mv");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hi\n").unwrap();
        repo.add_path("a.txt").unwrap();

        repo.mv("a.txt", "sub/b.txt").unwrap();
        assert!(!dir.join("a.txt").exists());
        assert_eq!(std::fs::read(dir.join("sub/b.txt")).unwrap(), b"hi\n");
        let idx = repo.index().unwrap();
        assert!(idx.get(b"sub/b.txt").is_some());
        assert!(idx.get(b"a.txt").is_none());

        // Moving an untracked path is rejected.
        std::fs::write(dir.join("c.txt"), b"x").unwrap();
        assert!(repo.mv("c.txt", "d.txt").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_mixed_and_hard() {
        let dir = scratch("reset");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"v1\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let c1 = repo.commit(b"c1\n", sig(), sig()).unwrap();
        let c1_tree = match repo.read_object(&c1).unwrap() {
            Object::Commit(c) => c.tree,
            _ => panic!("c1 not a commit"),
        };

        // Stage a change so the index diverges from c1.
        std::fs::write(dir.join("a.txt"), b"v2\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let staged =
            crate::tree_builder::write_tree_from_index(repo.objects(), &repo.index().unwrap())
                .unwrap();
        assert_ne!(staged, c1_tree);

        // --mixed resets the index back to c1 but leaves the worktree file.
        repo.reset(ResetMode::Mixed, &c1).unwrap();
        let idx_tree =
            crate::tree_builder::write_tree_from_index(repo.objects(), &repo.index().unwrap())
                .unwrap();
        assert_eq!(idx_tree, c1_tree);
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"v2\n");

        // --hard restores the worktree to c1 as well.
        std::fs::write(dir.join("a.txt"), b"v2\n").unwrap();
        repo.add_path("a.txt").unwrap();
        repo.reset(ResetMode::Hard, &c1).unwrap();
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"v1\n");
        assert_eq!(repo.head_id().unwrap(), c1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkout_and_hard_reset_remove_files_the_target_lacks() {
        let dir = scratch("switch");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("keep.txt"), b"keep\n").unwrap();
        repo.add_path("keep.txt").unwrap();
        let c1 = repo.commit(b"c1\n", sig(), sig()).unwrap();
        std::fs::create_dir_all(dir.join("sub/dir")).unwrap();
        std::fs::write(dir.join("sub/dir/extra.txt"), b"extra\n").unwrap();
        repo.add_path("sub/dir/extra.txt").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("keep.txt", dir.join("link")).unwrap();
            repo.add_path("link").unwrap();
        }
        let c2 = repo.commit(b"c2\n", sig(), sig()).unwrap();

        // Back to c1: the files only c2 tracks disappear, emptied dirs too.
        repo.create_branch("old", Some(c1)).unwrap();
        repo.checkout("old").unwrap();
        assert!(!dir.join("sub").exists());
        assert!(std::fs::symlink_metadata(dir.join("link")).is_err());
        assert!(crate::status::status(&repo).unwrap().is_clean());

        // Forward again with reset --hard, then re-checkout the same tree
        // (an existing tracked symlink must not block the rewrite).
        repo.reset(ResetMode::Hard, &c2).unwrap();
        assert!(dir.join("sub/dir/extra.txt").exists());
        repo.reset(ResetMode::Hard, &c2).unwrap();
        assert!(crate::status::status(&repo).unwrap().is_clean());
        repo.reset(ResetMode::Hard, &c1).unwrap();
        assert!(!dir.join("sub").exists());
        assert!(crate::status::status(&repo).unwrap().is_clean());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflog_expire_drops_old_entries() {
        let dir = scratch("reflogexpire");
        let repo = Repository::init(&dir).unwrap();
        // Two hand-written reflog entries: one old (time 1000), one new (2000).
        let zero = ObjectId::zero(HashAlgo::Sha1).to_hex();
        std::fs::create_dir_all(dir.join(".git/logs")).unwrap();
        std::fs::write(
            dir.join(".git/logs/HEAD"),
            alloc::format!(
                "{zero} {zero} T <t@e> 1000 +0000\told\n{zero} {zero} T <t@e> 2000 +0000\tnew\n"
            ),
        )
        .unwrap();

        // Expire everything before t=1500: the old entry goes, the new stays.
        let removed = repo.reflog_expire("HEAD", 1500).unwrap();
        assert_eq!(removed, 1);
        let after = std::fs::read_to_string(dir.join(".git/logs/HEAD")).unwrap();
        assert!(!after.contains("\told"));
        assert!(after.contains("\tnew"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_add_and_list() {
        let dir = scratch("wtmain");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hi\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let tip = repo.commit(b"c\n", sig(), sig()).unwrap();

        let wt_path = std::env::temp_dir().join(alloc::format!("puregit-linked-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&wt_path);
        repo.add_worktree(&wt_path, &tip).unwrap();

        // The tree was checked out and the linked-worktree files were created.
        assert_eq!(std::fs::read(wt_path.join("a.txt")).unwrap(), b"hi\n");
        assert!(
            std::fs::read_to_string(wt_path.join(".git"))
                .unwrap()
                .starts_with("gitdir: ")
        );
        let name = wt_path.file_name().unwrap().to_str().unwrap();
        assert!(
            dir.join(alloc::format!(".git/worktrees/{name}/HEAD"))
                .exists()
        );
        assert!(
            dir.join(alloc::format!(".git/worktrees/{name}/index"))
                .exists()
        );

        // worktrees() lists it, resolving HEAD to the tip.
        assert!(repo.worktrees().unwrap().iter().any(|(_n, id)| *id == tip));
        // It is one that can be worked in.
        let linked = Repository::open(&wt_path).unwrap();
        assert_ne!(linked.git_dir(), repo.git_dir());
        assert_eq!(linked.head_id().unwrap(), tip);
        assert_eq!(linked.worktrees().unwrap(), repo.worktrees().unwrap());
        // Re-adding the same worktree fails.
        assert!(repo.add_worktree(&wt_path, &tip).is_err());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&wt_path);
    }

    #[test]
    fn ref_update_uses_a_lockfile() {
        let dir = scratch("reflock");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"x\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let tip = repo.commit(b"c\n", sig(), sig()).unwrap();

        // A held lockfile blocks an update of that ref.
        std::fs::create_dir_all(dir.join(".git/refs/heads")).unwrap();
        std::fs::write(dir.join(".git/refs/heads/locked.lock"), b"held").unwrap();
        assert!(
            repo.refs()
                .update("refs/heads/locked", &Reference::Direct(tip))
                .is_err()
        );

        // A normal update succeeds and leaves no `.lock` artifact behind.
        repo.create_branch("clean", None).unwrap();
        assert_eq!(repo.refs().resolve("refs/heads/clean").unwrap(), tip);
        assert!(!dir.join(".git/refs/heads/clean.lock").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Several writers commit to one branch at the same time. A commit may fail,
    /// but one that was reported as made has to be in the history.
    #[test]
    fn simultaneous_commits_are_not_lost() {
        let dir = scratch("commitrace");
        Repository::init(&dir).unwrap();
        let made: Vec<ObjectId> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|n| {
                    let dir = &dir;
                    scope.spawn(move || {
                        let repo = Repository::open(dir).unwrap();
                        let commit = |i| {
                            let message = alloc::format!("{n}.{i}\n");
                            repo.commit(message.as_bytes(), sig(), sig()).ok()
                        };
                        (0..20).filter_map(commit).collect::<Vec<_>>()
                    })
                })
                .collect();
            (threads.into_iter())
                .flat_map(|t| t.join().unwrap())
                .collect()
        });
        let repo = Repository::open(&dir).unwrap();
        let tip = repo.head_id().unwrap();
        assert!(!made.is_empty());
        for id in &made {
            assert!(crate::walk::is_ancestor(repo.objects(), id, &tip).unwrap());
        }
        // Nor does it replace what came in between, on a branch or detached.
        for detach in [false, true] {
            if detach {
                let head = Reference::Direct(repo.head_id().unwrap());
                repo.refs().update("HEAD", &head).unwrap();
            }
            let old = repo.head_id().unwrap();
            let new = repo.commit(b"next\n", sig(), sig()).unwrap();
            assert!(repo.move_head(Some(&old), &old, "stale").is_err());
            assert!(repo.move_head(None, &old, "stale").is_err());
            assert_eq!(repo.head_id().unwrap(), new);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_removes_a_packed_ref() {
        let dir = scratch("packeddel");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"x\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let tip = repo.commit(b"c\n", sig(), sig()).unwrap();

        // Simulate a packed ref: write refs/tags/v1 into packed-refs and ensure
        // no loose file exists for it.
        let packed = alloc::format!(
            "# pack-refs with: peeled fully-peeled sorted \n{} refs/tags/v1\n",
            tip.to_hex()
        );
        std::fs::write(dir.join(".git/packed-refs"), packed).unwrap();
        assert_eq!(repo.refs().resolve("refs/tags/v1").unwrap(), tip);

        // Deleting it must remove it from packed-refs (not just the missing loose
        // file), so it does not resurrect.
        repo.refs().delete("refs/tags/v1").unwrap();
        assert!(repo.refs().resolve("refs/tags/v1").is_err());
        let after = std::fs::read_to_string(dir.join(".git/packed-refs")).unwrap();
        assert!(!after.contains("refs/tags/v1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_and_reset_write_reflog() {
        let dir = scratch("reflog");
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"v1\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let c1 = repo.commit(b"first\n", sig(), sig()).unwrap();
        std::fs::write(dir.join("a.txt"), b"v2\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let c2 = repo.commit(b"second\n", sig(), sig()).unwrap();
        repo.reset(ResetMode::Soft, &c1).unwrap();

        // logs/HEAD records both commits and the reset, oldest-first.
        let head_log = std::fs::read_to_string(dir.join(".git/logs/HEAD")).unwrap();
        let lines: Vec<&str> = head_log.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("commit (initial): first"));
        assert!(lines[0].starts_with(&alloc::format!(
            "{} {}",
            ObjectId::zero(HashAlgo::Sha1).to_hex(),
            c1.to_hex()
        )));
        assert!(lines[1].contains("commit: second"));
        assert!(lines[2].contains(&alloc::format!("reset: moving to {}", c1.to_hex())));
        // The branch's own log mirrors the same entries.
        let branch_log = std::fs::read_to_string(dir.join(".git/logs/refs/heads/main")).unwrap();
        assert_eq!(branch_log.lines().count(), 3);
        // The reset moved HEAD back to c1 (not c2).
        assert_eq!(repo.head_id().unwrap(), c1);
        let _ = c2;

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_removes_only_unreachable_loose_objects() {
        let dir = scratch("prune");
        let mut repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let tip = repo.commit(b"c\n", sig(), sig()).unwrap();

        // A stray, unreferenced blob is prunable; the committed graph is not.
        let stray = repo
            .write_object(ObjectType::Blob, b"unreferenced\n")
            .unwrap();
        assert!(repo.objects().contains(&stray));

        let removed = repo.prune().unwrap();
        assert_eq!(removed, 1);
        assert!(!repo.objects().contains(&stray));
        // Everything reachable from HEAD survives.
        assert!(repo.objects().contains(&tip));
        assert!(crate::fsck::fsck(&repo).unwrap().dangling.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repack_consolidates_loose_objects() {
        let dir = scratch("repack");
        let mut repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello\n").unwrap();
        repo.add_path("a.txt").unwrap();
        let tip = repo.commit(b"c\n", sig(), sig()).unwrap();

        let loose_before = repo.loose_object_ids().unwrap().len();
        assert!(loose_before >= 3); // blob + tree + commit

        let packed = repo.repack().unwrap();
        assert_eq!(packed, loose_before);

        // The loose objects are gone, but everything still reads (from the pack).
        assert_eq!(repo.loose_object_ids().unwrap().len(), 0);
        assert!(repo.objects().pack_count() >= 1);
        assert!(repo.objects().contains(&tip));
        match repo.read_object(&tip).unwrap() {
            Object::Commit(c) => assert_eq!(c.summary(), b"c"),
            _ => panic!("tip not a commit after repack"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A work tree with a directory `evil` that is a symbolic link to an
    /// outside directory holding a file `x` — the shape of the
    /// "write/read/delete through a symlinked directory" attacks. Returns
    /// `(work tree, outside dir)`.
    #[cfg(unix)]
    fn with_evil_link(name: &str) -> (PathBuf, PathBuf) {
        let dir = scratch(name);
        let outside = scratch(&alloc::format!("{name}-outside"));
        std::fs::write(outside.join("x"), b"outside secret\n").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("evil")).unwrap();
        (dir, outside)
    }

    #[cfg(unix)]
    #[test]
    fn add_path_never_reads_through_a_symlinked_directory() {
        let (dir, outside) = with_evil_link("addlink");
        let repo = Repository::init(&dir).unwrap();

        // `evil/x` is only reachable through the link: nothing is read, and
        // the add degrades to staging a (no-op) deletion.
        let id = repo.add_path("evil/x").unwrap();
        assert!(id.is_zero());
        assert!(repo.index().unwrap().entries.is_empty());
        let secret = repo.objects().contains(&crate::hash::hash_object(
            HashAlgo::Sha1,
            ObjectType::Blob,
            b"outside secret\n",
        ));
        assert!(!secret, "the outside file's content must not be stored");

        // The link itself stages as a link (mode 120000, target as content).
        let id = repo.add_path("evil").unwrap();
        let index = repo.index().unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.entries[0].mode, 0o120000);
        match repo.read_object(&id).unwrap() {
            Object::Blob(b) => assert_eq!(b, outside.as_os_str().as_encoded_bytes()),
            other => panic!("expected a blob, got {:?}", other.object_type()),
        }

        // Unsafe paths are refused outright.
        assert!(repo.add_path("../x").is_err());
        assert!(repo.add_path(".git/config").is_err());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn remove_and_reset_never_delete_through_a_symlinked_directory() {
        let dir = scratch("rmlink");
        let outside = scratch("rmlink-outside");
        std::fs::write(outside.join("x"), b"outside\n").unwrap();
        let repo = Repository::init(&dir).unwrap();
        std::fs::write(dir.join("keep.txt"), b"keep\n").unwrap();
        repo.add_path("keep.txt").unwrap();
        let c0 = repo.commit(b"c0\n", sig(), sig()).unwrap();
        std::fs::create_dir_all(dir.join("evil")).unwrap();
        std::fs::write(dir.join("evil/x"), b"inside\n").unwrap();
        repo.add_path("evil/x").unwrap();
        repo.commit(b"c1\n", sig(), sig()).unwrap();

        // Swap the tracked directory for a link to the outside directory.
        std::fs::remove_dir_all(dir.join("evil")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("evil")).unwrap();

        // `git rm evil/x` unstages it but deletes nothing outside.
        repo.remove_path("evil/x").unwrap();
        assert!(outside.join("x").exists());
        repo.add_path("keep.txt").unwrap(); // index is just keep.txt again

        // Re-stage `evil/x` (by index edit: the work-tree read would refuse
        // the link), then `reset --hard` to c0, where it is stale.
        let mut index = repo.index().unwrap();
        let mut entry = index.entries[0].clone();
        entry.path = b"evil/x".to_vec();
        index.entries.push(entry);
        repo.write_index(&index).unwrap();
        repo.reset(ResetMode::Hard, &c0).unwrap();
        assert!(
            outside.join("x").exists(),
            "reset must not delete through the link"
        );
        assert_eq!(std::fs::read(dir.join("keep.txt")).unwrap(), b"keep\n");

        // `git mv` into the linked directory fails, landing nothing outside.
        assert!(repo.mv("keep.txt", "evil/keep.txt").is_err());
        assert!(!outside.join("keep.txt").exists());
        assert!(dir.join("keep.txt").exists());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// An edit made in the same second as the index was written must stay
    /// visible after the index is written again, however often.
    #[test]
    fn rewriting_the_index_does_not_hide_a_racy_edit() {
        use std::time::{Duration, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(alloc::format!("puregit-racy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        // Staged at `second`; the index was written 2 ms later, and another
        // 5 ms later came an edit that kept the size.
        let second = 1_700_000_000;
        let write = |name: &str, data: &[u8], secs: u64, ms: u64| {
            std::fs::write(dir.join(name), data).unwrap();
            let file = std::fs::File::options().write(true).open(dir.join(name));
            let time = UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_millis(ms);
            file.unwrap().set_modified(time).unwrap();
        };
        for name in ["edited", "kept", "old"] {
            std::fs::write(dir.join(name), b"one\n").unwrap();
            repo.add_path(name).unwrap();
        }
        let mut index = repo.index().unwrap();
        for e in &mut index.entries {
            e.mtime = (second as u32, 0);
        }
        // Older than the index, so beyond doubt: it is not even looked at.
        index.entries[2].mtime.0 -= 1;
        write("edited", b"two\n", second, 7);
        write("kept", b"one\n", second, 0);
        write("old", b"two\n", second - 1, 0);
        write(".git/index", &index.serialize(), second, 2);

        // An operation that writes the index twice, as a merge does, starts from
        // what it read both times, though the file is newer by the second.
        let index = repo.index().unwrap();
        for round in 1..=2 {
            repo.write_index(&index).unwrap();
            let written = repo.index().unwrap();
            let sizes: Vec<_> = written.entries.iter().map(|e| e.size).collect();
            assert_eq!(sizes, [0, 4, 4], "write {round}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
