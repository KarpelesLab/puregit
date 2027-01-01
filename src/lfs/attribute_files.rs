//! Finding and reading the attribute files of a repository.
//!
//! [`Attributes`] only knows bytes; this std-only module decides which files
//! feed it, in `gitattributes(5)`'s order of precedence, lowest first:
//!
//! 1. the system-wide file, `/etc/gitattributes` (git fixes its location when
//!    it is built; see [`crate::config`]'s `layered` for Windows), unless
//!    `$GIT_ATTR_NOSYSTEM` is true;
//! 2. the per-user file: `core.attributesFile`, by default
//!    `$XDG_CONFIG_HOME/git/attributes`;
//! 3. the `.gitattributes` of each directory, from the root down;
//! 4. `$GIT_DIR/info/attributes`.
//!
//! `core.ignoreCase` decides whether their patterns disregard case.
//!
//! A `.gitattributes` can come from two places. Normally the work tree's file
//! is used, and the index's copy only if the work tree has none. A checkout
//! turns that around: the version being checked out decides, and the work
//! tree's file — which the checkout may be about to replace, or may not have
//! written yet — is the fallback. A *symbolic link* named `.gitattributes` in
//! the work tree is never followed and counts as missing.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use toctou::oscall::fs::FileType;

use super::attributes::Attributes;
use crate::config::Config;
use crate::config::layered::{self, Places};
use crate::error::{Error, Result};
use crate::index::Index;
use crate::object::Object;
use crate::object::tree::FileMode;
use crate::oid::ObjectId;
use crate::repository::Repository;
use crate::worktree_fs::WorkDir;

/// The name of the in-tree attribute files.
const NAME: &[u8] = b".gitattributes";

/// The in-tree files found: directory (empty for the root) to content. The
/// map's order puts a directory before those inside it, as precedence needs.
type Files = BTreeMap<Vec<u8>, Vec<u8>>;

/// The rules that apply to the given repository-relative `paths`, from the work
/// tree with the index as the fallback. Reads only the files that can matter,
/// so the result must not be asked about any other path.
pub(crate) fn for_paths<'a>(
    repo: &Repository,
    paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<Attributes> {
    for_paths_with(repo, &repo.effective_config()?, None, paths)
}

/// [`for_paths`], for when the effective configuration, and perhaps the index,
/// have been read already.
pub(crate) fn for_paths_with<'a>(
    repo: &Repository,
    config: &Config,
    index: Option<&Index>,
    paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<Attributes> {
    let mut files = Files::new();
    if let Some(work) = repo.work_tree() {
        let dirs = directories(paths);
        let wd = WorkDir::open(work)?;
        let mut missing = BTreeSet::new();
        for dir in dirs {
            match read_work(&wd, dir) {
                Some(data) => {
                    files.insert(dir.to_vec(), data);
                }
                None => {
                    missing.insert(dir);
                }
            }
        }
        if !missing.is_empty() {
            let wanted = |dir: &[u8]| missing.contains(dir);
            match index {
                Some(index) => add_from_index(repo, index, &mut files, wanted)?,
                None => add_from_index(repo, &repo.index()?, &mut files, wanted)?,
            }
        }
    }
    Ok(assemble_with(repo, &Places::current(), config, files))
}

fn directories<'a>(paths: impl IntoIterator<Item = &'a [u8]>) -> BTreeSet<&'a [u8]> {
    let mut dirs: BTreeSet<&[u8]> = BTreeSet::new();
    for path in paths {
        // Upwards, until a directory already seen (then so are its parents).
        let mut dir = path;
        while !dir.is_empty() {
            dir = parent(dir);
            if !dirs.insert(dir) {
                break;
            }
        }
    }
    dirs
}

/// Load only the requested directories from the index or an explicit tree,
/// without falling back to work tree files.
pub(crate) fn for_snapshot<'a>(
    repo: &Repository,
    tree: Option<&ObjectId>,
    paths: impl IntoIterator<Item = &'a [u8]>,
) -> Result<Attributes> {
    let wanted = directories(paths);
    let mut files = Files::new();
    if let Some(tree) = tree {
        crate::walk::visit_tree(repo.history(), tree, |path, entry| {
            if entry.mode == FileMode::Tree {
                return Ok(wanted.contains(path));
            }
            if entry.name == NAME && matches!(entry.mode, FileMode::Regular | FileMode::Executable)
            {
                files.insert(parent(path).to_vec(), read_blob(repo, &entry.id)?);
            }
            Ok(false)
        })?;
    } else {
        add_from_index(repo, &repo.index()?, &mut files, |dir| wanted.contains(dir))?;
    }
    assemble(repo, &Places::current(), files)
}

/// The rules for any path of the repository, from the work tree with the index
/// as the fallback. Walks the whole work tree, ignored directories included (a
/// file in one can still be tracked).
pub(crate) fn for_repository(repo: &Repository) -> Result<Attributes> {
    let mut files = Files::new();
    if let Some(work) = repo.work_tree() {
        let wd = WorkDir::open(work)?;
        walk(&wd, wd.root(), Vec::new(), &mut files);
        // Whatever the walk did not find is missing from the work tree.
        let found: BTreeSet<Vec<u8>> = files.keys().cloned().collect();
        add_from_index(repo, &repo.index()?, &mut files, |dir| !found.contains(dir))?;
    }
    assemble(repo, &Places::current(), files)
}

/// The rules that decide how the files of `tree` are written when it is checked
/// out into `dest`: the tree's own `.gitattributes`, and `dest`'s only for
/// directories where the tree has none.
pub(crate) fn for_checkout(
    repo: &Repository,
    tree: &ObjectId,
    dest: &WorkDir,
) -> Result<Attributes> {
    for_checkout_with(repo, &repo.effective_config()?, tree, dest)
}

/// [`for_checkout`], for when the effective configuration has been read already.
pub(crate) fn for_checkout_with(
    repo: &Repository,
    config: &Config,
    tree: &ObjectId,
    dest: &WorkDir,
) -> Result<Attributes> {
    let mut files = Files::new();
    if let Some(data) = read_work(dest, b"") {
        files.insert(Vec::new(), data);
    }
    crate::walk::visit_tree(repo.history(), tree, |path, entry| {
        if entry.mode == FileMode::Tree {
            if let Some(data) = read_work(dest, path) {
                files.insert(path.to_vec(), data);
            }
        } else if entry.mode != FileMode::Gitlink && entry.name == NAME {
            files.insert(parent(path).to_vec(), read_blob(repo, &entry.id)?);
        }
        Ok(true)
    })?;
    Ok(assemble_with(repo, &Places::current(), config, files))
}

/// Puts the sources together in order of precedence.
pub(crate) fn assemble(repo: &Repository, places: &Places, files: Files) -> Result<Attributes> {
    let config = places.config(repo)?;
    Ok(assemble_with(repo, places, &config, files))
}

fn assemble_with(repo: &Repository, places: &Places, config: &Config, files: Files) -> Attributes {
    let mut attrs = Attributes::default();
    attrs.set_case(layered::case(repo, config));
    if let Some(path) = places.system_attributes()
        && let Ok(data) = std::fs::read(path)
    {
        attrs.add_bytes(&data);
    }
    // A relative `core.attributesFile` is taken from the work-tree root.
    let anchor = repo.work_tree().unwrap_or(repo.git_dir());
    if let Some(path) = places.user_file(config, anchor, "attributesfile", "attributes")
        && let Ok(data) = std::fs::read(path)
    {
        attrs.add_bytes(&data);
    }
    for (dir, data) in &files {
        attrs.add_bytes_in(dir, data);
    }
    if let Ok(data) = std::fs::read(repo.git_path("info/attributes")) {
        attrs.add_bytes(&data);
    }
    attrs
}

/// Reads `dir`'s `.gitattributes` in the work tree. `None` means missing (a
/// symbolic link counts as that), so that a fallback applies. Anything else
/// there that cannot be read, such as a directory, is a file without rules.
fn read_work(wd: &WorkDir, dir: &[u8]) -> Option<Vec<u8>> {
    let rel = join(dir, NAME);
    match wd.kind(&rel) {
        Ok(None | Some(FileType::Symlink)) => None,
        _ => Some(wd.read_file(&rel).ok().flatten().unwrap_or_default()),
    }
}

/// Adds the index's `.gitattributes` for the directories `wanted` selects.
fn add_from_index(
    repo: &Repository,
    index: &Index,
    files: &mut Files,
    wanted: impl Fn(&[u8]) -> bool,
) -> Result<()> {
    for entry in &index.entries {
        if !entry.path.ends_with(NAME) {
            continue;
        }
        let dir = parent(&entry.path);
        let name_at = if dir.is_empty() { 0 } else { dir.len() + 1 };
        if entry.stage == 0 && &entry.path[name_at..] == NAME && wanted(dir) {
            files.insert(dir.to_vec(), read_blob(repo, &entry.id)?);
        }
    }
    Ok(())
}

/// Collects every `.gitattributes` in and below `dir`, which is open on the
/// directory `rel`. Like the ignore walk (`crate::status`), it looks each entry
/// up from the open directory and never enters a link. What cannot be listed is
/// skipped.
fn walk(wd: &WorkDir, dir: &toctou::Dir, rel: Vec<u8>, files: &mut Files) {
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut own = false;
    if let Ok(mut list) = dir.list() {
        while let Ok(Some(entry)) = list.next() {
            if entry.name() == NAME {
                own = true;
            } else if entry.name() != b".git"
                && matches!(
                    entry.file_type(),
                    None | Some(FileType::Directory | FileType::Unknown)
                )
            {
                names.push(entry.name().to_vec());
            }
        }
    }
    if own && let Some(data) = read_work(wd, &rel) {
        files.insert(rel.clone(), data);
    }
    for name in names {
        // Refuses a link and anything that is not a directory.
        if let Ok(sub) = dir.open_dir(&name[..]) {
            walk(wd, &sub, join(&rel, &name), files);
        }
    }
}

/// The directory part of a repository-relative path (empty for the root).
fn parent(path: &[u8]) -> &[u8] {
    let at = path.iter().rposition(|&b| b == b'/').unwrap_or(0);
    &path[..at]
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = dir.to_vec();
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

fn read_blob(repo: &Repository, id: &ObjectId) -> Result<Vec<u8>> {
    match repo.read_object(id)? {
        Object::Blob(data) => Ok(data),
        other => Err(Error::UnexpectedType {
            expected: crate::object::ObjectType::Blob,
            actual: other.object_type(),
        }),
    }
}
