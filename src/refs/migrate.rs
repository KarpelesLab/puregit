//! Offline migration of a single-worktree reference store. Build the new
//! store in a private directory and compare every ref and reflog with the
//! source before moving anything. Keep the original files until the new
//! configuration has been published.
use super::*;
use crate::config::Config;
use crate::repository::Repository;
use crate::vfs::StdFs;
use crate::worktree_fs::WorkDir;
use std::path::{Path, PathBuf};
use toctou::oscall::fs::FileType;

#[derive(Default, PartialEq, Eq)]
struct Snapshot {
    refs: BTreeMap<String, Reference>,
    logs: BTreeMap<String, Vec<u8>>,
}

fn invalid() -> Error {
    Error::Reference("unexpected or invalid reference storage during migration".into())
}

fn root_ref(name: &str) -> bool {
    name == "HEAD"
        || matches!(
            name,
            "AUTO_MERGE"
                | "BISECT_EXPECTED_REV"
                | "NOTES_MERGE_PARTIAL"
                | "NOTES_MERGE_REF"
                | "MERGE_AUTOSTASH"
        )
        || (name.ends_with("_HEAD")
            && !matches!(name, "FETCH_HEAD" | "MERGE_HEAD")
            && name.bytes().all(|c| c == b'_' || c.is_ascii_uppercase()))
}

fn check_name(name: &str) -> Result<()> {
    if is_valid_ref_name(name) && (root_ref(name) || name.starts_with("refs/")) {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn require(dir: &WorkDir, name: &str) -> Result<Vec<u8>> {
    dir.read_file(name.as_bytes())?.ok_or_else(invalid)
}

fn visit(
    dir: &WorkDir,
    root: &str,
    mut file: impl FnMut(&str, Vec<u8>) -> Result<()>,
) -> Result<()> {
    if dir.kind(root.as_bytes())? != Some(FileType::Directory) {
        return Err(invalid());
    }
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        for (leaf, kind) in dir.list_dir(path.as_bytes())? {
            let leaf = std::str::from_utf8(&leaf).map_err(|_| invalid())?;
            let full = format!("{path}/{leaf}");
            if !is_valid_ref_name(&full) {
                return Err(invalid());
            }
            match kind {
                FileType::Directory => pending.push(full),
                FileType::File => file(&full, require(dir, &full)?)?,
                _ => return Err(invalid()),
            }
        }
    }
    Ok(())
}

impl Snapshot {
    fn read(root: &Path, algo: HashAlgo, tables: bool) -> Result<Self> {
        let dir = WorkDir::open(root)?;
        let mut out = Self::default();
        if tables {
            let stack = reftable::Stack::load(&StdFs::new(root), algo, true)?;
            out.refs = stack.refs;
            for ((key, _), line) in stack.logs {
                out.logs.entry(key).or_default().extend(line);
            }
        } else {
            if let Some(data) = dir.read_file(b"packed-refs")? {
                let packed = parse_packed_refs(algo, &data)?;
                // The normal reader tolerates malformed names. A migration
                // must never silently leave a record behind.
                let count = data
                    .split(|&c| c == b'\n')
                    .filter(|s| !matches!(s.first(), None | Some(b'#' | b'^')))
                    .count();
                if packed.len() != count {
                    return Err(invalid());
                }
                for entry in packed {
                    if !entry.name.starts_with("refs/")
                        || out
                            .refs
                            .insert(entry.name, Reference::Direct(entry.id))
                            .is_some()
                    {
                        return Err(invalid());
                    }
                }
            }
            for (leaf, _) in dir.list_root()? {
                let Ok(key) = std::str::from_utf8(&leaf) else {
                    continue;
                };
                if root_ref(key) {
                    out.refs
                        .insert(key.into(), Reference::parse(algo, &require(&dir, key)?)?);
                }
            }
            visit(&dir, "refs", |key, data| {
                out.refs
                    .insert(key.to_owned(), Reference::parse(algo, &data)?);
                Ok(())
            })?;
            if dir.kind(b"logs")?.is_some() {
                visit(&dir, "logs", |path, data| {
                    if !data.is_empty() {
                        out.logs.insert(path[5..].to_string(), data);
                    }
                    Ok(())
                })?;
            }
        }
        if !out.refs.contains_key("HEAD") {
            return Err(invalid());
        }
        for (key, value) in &out.refs {
            check_name(key)?;
            if key
                .match_indices('/')
                .any(|(i, _)| out.refs.contains_key(&key[..i]))
            {
                return Err(invalid());
            }
            match value {
                Reference::Direct(id) if id.is_zero() => return Err(invalid()),
                Reference::Symbolic(target) if !target.starts_with("refs/") => {
                    return Err(invalid());
                }
                _ => (),
            }
        }
        for (key, data) in &out.logs {
            check_name(key)?;
            if !data.ends_with(b"\n") {
                return Err(invalid());
            }
        }
        Ok(out)
    }

    fn write(&self, dir: &WorkDir, repo: &Repository, tables: bool) -> Result<()> {
        let algo = repo.algo();
        let mut peeled = BTreeMap::new();
        for value in self.refs.values() {
            if let Reference::Direct(id) = value
                && let alloc::collections::btree_map::Entry::Vacant(entry) = peeled.entry(*id)
            {
                entry.insert(peel_ref(repo.objects(), *id)?);
            }
        }
        dir.create_dir(b"refs")?;
        if tables {
            dir.create_dir(b"reftable")?;
            dir.create_new(b"HEAD", b"ref: refs/heads/.invalid\n", false)?;
            dir.create_new(
                b"refs/heads",
                b"this repository uses the reftable format\n",
                false,
            )?;
            let data = reftable::snapshot(algo, &self.refs, &self.logs, &peeled)?;
            let max = u64::from_be_bytes(data[16..24].try_into().map_err(|_| invalid())?);
            let name = format!("0x000000000001-0x{max:012x}-00000001.ref");
            dir.create_new(format!("reftable/{name}").as_bytes(), &data, false)?;
            dir.create_new(
                b"reftable/tables.list",
                format!("{name}\n").as_bytes(),
                false,
            )?;
        } else {
            use std::io::Write;
            dir.create_dir(b"refs/heads")?;
            dir.create_dir(b"refs/tags")?;
            let mut packed = dir.create_new(
                b"packed-refs",
                b"# pack-refs with: peeled fully-peeled sorted \n",
                false,
            )?;
            for (name, value) in &self.refs {
                if let Reference::Direct(id) = value
                    && name.starts_with("refs/")
                    && !is_per_worktree_ref(name)
                {
                    writeln!(packed, "{id} {name}")?;
                    if let Some(Some(target)) = peeled.get(id) {
                        writeln!(packed, "^{target}")?;
                    }
                } else {
                    if let Some((parent, _)) = name.rsplit_once('/') {
                        dir.create_dir_all(parent.as_bytes())?;
                    }
                    dir.create_new(name.as_bytes(), &value.to_file_contents(), false)?;
                }
            }
            for (name, log) in &self.logs {
                let path = format!("logs/{name}");
                dir.create_dir_all(path.rsplit_once('/').ok_or_else(invalid)?.0.as_bytes())?;
                dir.create_new(path.as_bytes(), log, false)?;
            }
        }
        Ok(())
    }
}

fn check_layout(dir: &WorkDir, tables: bool, locked: bool) -> Result<()> {
    if !matches!(dir.kind(b"worktrees")?, None | Some(FileType::Directory))
        || !dir.list_dir(b"worktrees")?.is_empty()
    {
        return Err(Error::Unsupported(
            "migrating repositories with worktrees is not supported yet".into(),
        ));
    }
    if !tables {
        if dir.kind(b"reftable")?.is_some()
            || !matches!(dir.kind(b"packed-refs")?, None | Some(FileType::File))
        {
            return Err(invalid());
        }
        return Ok(());
    }
    if dir.kind(b"reftable")? != Some(FileType::Directory)
        || dir.kind(b"refs")? != Some(FileType::Directory)
        || dir.list_dir(b"refs")?.len() != 1
        || require(dir, "refs/heads")?.trim_ascii_end()
            != b"this repository uses the reftable format"
        || require(dir, "HEAD")?.trim_ascii_end() != b"ref: refs/heads/.invalid"
        || dir.kind(b"packed-refs")?.is_some()
        || dir.kind(b"logs")?.is_some()
    {
        return Err(invalid());
    }
    for (name, _) in dir.list_root()? {
        if let Ok(key) = std::str::from_utf8(&name)
            && key != "HEAD"
            && root_ref(key)
        {
            return Err(invalid());
        }
    }
    let bytes = require(dir, "reftable/tables.list")?;
    let mut files: alloc::collections::BTreeSet<_> = bytes
        .split(|&b| b == b'\n')
        .map(|s| s.trim_ascii_end())
        .filter(|s| !s.is_empty())
        .collect();
    files.insert(b"tables.list");
    if locked {
        files.insert(b"tables.list.lock");
    }
    for (file, kind) in dir.list_dir(b"reftable")? {
        if kind != FileType::File || !files.remove(file.as_slice()) {
            return Err(invalid());
        }
    }
    if !files.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

fn config_text(text: &str, to_tables: bool) -> Result<String> {
    let mut config = Config::parse(text)?;
    if to_tables {
        config.set("extensions", None, "refstorage", "reftable");
    } else {
        config.unset("extensions", None, "refstorage");
    }
    let extensions = config
        .iter()
        .any(|(section, _, _, _)| section == "extensions");
    config.set(
        "core",
        None,
        "repositoryformatversion",
        if extensions { "1" } else { "0" },
    );
    let text = config.edit_text(text, "extensions.refstorage")?;
    config.edit_text(&text, "core.repositoryformatversion")
}

struct Changes<'a> {
    dir: &'a WorkDir,
    locks: Vec<&'static [u8]>,
    moved: Vec<(String, String)>,
}

impl Drop for Changes<'_> {
    fn drop(&mut self) {
        for &lock in &self.locks {
            let _ = self.dir.remove_file(lock);
        }
    }
}

impl Changes<'_> {
    fn lock(&mut self, path: &'static [u8]) -> Result<()> {
        self.dir.create_private(path)?;
        self.locks.push(path);
        Ok(())
    }

    fn move_entry(&mut self, from: String, to: String) -> Result<()> {
        if self.dir.kind(to.as_bytes())?.is_some() {
            return Err(Error::Reference(format!("{to} appeared during migration")));
        }
        self.dir.rename(from.as_bytes(), to.as_bytes())?;
        self.moved.push((from, to));
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        while let Some((from, to)) = self.moved.pop() {
            if self.dir.kind(from.as_bytes())?.is_some() {
                return Err(invalid());
            }
            self.dir.rename(to.as_bytes(), from.as_bytes())?;
        }
        Ok(())
    }
}

impl Repository {
    /// Convert this repository to reftables or files. Like Git, require
    /// exclusive use and no linked worktrees. The caller must reopen the
    /// repository after migration. A dry run returns the staged directory.
    pub fn migrate_refs(
        self,
        reftable: bool,
        reflogs: bool,
        dry_run: bool,
    ) -> Result<Option<PathBuf>> {
        use std::io::Write;
        let root = self.common_dir();
        let algo = self.algo();
        let dir = WorkDir::open(root)?;
        let before = self.refs().is_reftable();
        if before == reftable {
            return Err(Error::Reference(format!(
                "repository already uses '{}' format",
                if before { "reftable" } else { "files" }
            )));
        }
        check_layout(&dir, before, false)?;
        let original = require(&dir, "config")?;
        let next = config_text(
            std::str::from_utf8(&original).map_err(|_| invalid())?,
            reftable,
        )?;
        let mut source = Snapshot::read(root, algo, before)?;
        if !reflogs {
            source.logs.clear();
        }

        let stage = (0..128)
            .map(|n| format!("ref_migration.{}-{n}", std::process::id()))
            .find(|name| dir.create_private_dir(name.as_bytes()).is_ok())
            .ok_or_else(|| Error::Io("cannot create ref migration directory".into()))?;
        let path = root.join(&stage);
        let build = || -> Result<()> {
            source.write(&dir.subdir(stage.as_bytes())?, &self, reftable)?;
            if Snapshot::read(&path, algo, reftable)? != source {
                return Err(Error::Reference(
                    "migration changed references or reflogs".into(),
                ));
            }
            Ok(())
        };
        if let Err(e) = build() {
            let _ = dir.remove_dir_all(stage.as_bytes());
            return Err(e);
        }
        if dry_run {
            return Ok(Some(path));
        }
        let mut changes = Changes {
            dir: &dir,
            locks: Vec::new(),
            moved: Vec::new(),
        };
        let previous = format!("{stage}/previous");
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            dir.open_file(b"config")?.metadata()?.permissions().mode()
        };
        #[cfg(not(unix))]
        let mode = 0o666;
        let result = dir.write_atomic_checked(b"config", mode, |file| {
            file.write_all(next.as_bytes())?;
            file.sync_all()?;
            changes.lock(b"HEAD.lock")?;
            changes.lock(b"packed-refs.lock")?;
            if before {
                changes.lock(b"reftable/tables.list.lock")?;
            }
            check_layout(&dir, before, true)?;
            let mut current = Snapshot::read(root, algo, before)?;
            if !reflogs {
                current.logs.clear();
            }
            if current != source || require(&dir, "config")? != original {
                return Err(Error::Reference(
                    "repository changed during migration".into(),
                ));
            }
            drop(current);
            let entries = dir.list_dir(stage.as_bytes())?;
            dir.create_private_dir(previous.as_bytes())?;
            for key in ["refs", "logs", "packed-refs", "reftable"]
                .into_iter()
                .chain(
                    source
                        .refs
                        .keys()
                        .map(String::as_str)
                        .filter(|key| root_ref(key)),
                )
            {
                if dir.kind(key.as_bytes())?.is_some() {
                    changes.move_entry(key.to_owned(), format!("{previous}/{key}"))?;
                }
            }
            // Verify the actual directories we moved, including loose refs
            // created since the last snapshot. Roll back on any difference.
            let mut saved = Snapshot::read(&root.join(&previous), algo, before)?;
            if !reflogs {
                saved.logs.clear();
            }
            if saved != source {
                return Err(invalid());
            }
            drop(saved);
            for (leaf, _) in entries {
                let key = String::from_utf8(leaf).map_err(|_| invalid())?;
                changes.move_entry(format!("{stage}/{key}"), key)?;
            }
            if Snapshot::read(root, algo, reftable)? != source {
                return Err(invalid());
            }
            Ok(Some(()))
        });
        if result.is_err() && changes.rollback().is_err() {
            return Err(Error::Io(format!(
                "migration rollback incomplete, recovery files in {}",
                path.display()
            )));
        }
        drop(changes);
        dir.remove_dir_all(stage.as_bytes())?;
        result.map(|_| None)
    }
}
