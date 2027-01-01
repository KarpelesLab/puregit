//! The working tree — materializing trees to disk and reporting status.
//!
//! This is the std-only layer that bridges the object store and the user's
//! files: [`checkout_tree`] writes a tree's blobs into the working directory
//! (the core of `git checkout` / `git clone`'s final step). Index-aware status
//! (work tree vs index vs `HEAD`) lives in `crate::status`; [`FileStatus`] is
//! the per-path vocabulary for it.
//!
//! # Safety against hostile trees
//!
//! A tree being checked out usually comes from a remote, so its entry names
//! and its shape are attacker-controlled. Two layers keep the checkout inside
//! the destination:
//!
//! 1. **Name validation.** Every entry name must pass
//!    [`is_safe_path_component`] — a single, non-empty component that is not
//!    `.`/`..`, contains no separator, and is no spelling of `.git` — or the
//!    checkout fails before anything is written for that entry.
//! 2. **Race-free writes.** All writes go through a single [`WorkDir`]
//!    opened on the destination root. Paths are handed to it as
//!    repository-relative byte strings and resolved *beneath* the held root
//!    handle with symbolic links refused at every component. A symlinked
//!    directory sitting in the path of a subtree
//!    (planted beforehand, or swapped in mid-checkout) therefore makes the
//!    checkout fail rather than being followed — there is no check-then-use
//!    window as there was with `symlink_metadata` + `canonicalize` guards on
//!    joined paths (the CVE-2021-21300 class).
//!
//! A non-directory already at a *leaf* (a stale file, or a symlink) is removed
//! and replaced by the new file or link — never written through — which is
//! what git does too.

use alloc::string::String;
use alloc::vec::Vec;
use std::path::Path;

use crate::error::{Error, Result};
use crate::object::Object;
#[cfg(test)]
use crate::object::Tree;
use crate::object::tree::FileMode;
use crate::object::tree::is_safe_path_component;
use crate::oid::ObjectId;
use crate::repository::Repository;
use crate::repository::conversion::{Converter, SmudgeQueue};
use crate::worktree_fs::WorkDir;

/// The status of a path relative to the index / `HEAD` (for `git status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// Tracked and unchanged.
    Unmodified,
    /// Tracked and modified in the working tree.
    Modified,
    /// Present in the working tree but not the index.
    Untracked,
    /// In the index but missing from the working tree.
    Deleted,
    /// Newly staged (in the index, not in `HEAD`).
    Added,
}

/// Recursively writes the contents of the tree `tree_id` into `dest`.
///
/// Regular and executable files are created with their blob contents (after the
/// LFS smudge filter and the conversion of line endings and the like, where the
/// tree's `.gitattributes` or the settings apply them; see [`crate::convert`]);
/// subtrees become subdirectories; symlink entries become symlinks (a regular
/// file with the target text on platforms without symlink support); and gitlink
/// (submodule) entries create an empty mount-point directory (the submodule is
/// not recursed into). Existing files at the destination are overwritten.
///
/// `dest` is created if it does not exist yet; the `dest` path itself is
/// trusted (as any path the caller names is). Everything *beneath* it is
/// written through a [`WorkDir`], so no entry can be written through a
/// symbolic link or land outside `dest` — see the [module docs](self). An
/// unsafe entry name, or a link / file in the way of a directory, is an error;
/// entries processed before the error remain on disk.
pub fn checkout_tree(repo: &Repository, tree_id: &ObjectId, dest: &Path) -> Result<()> {
    materialize(repo, tree_id, dest, None)
}

/// Populate a new work tree and its index together. Unlike a subsequent
/// read-tree, this records the metadata of regular files as they are written.
/// Intended for freshly initialized clones. Existing files can be replaced.
pub fn checkout_and_index(repo: &Repository, tree_id: &ObjectId) -> Result<()> {
    let dest = repo
        .work_tree()
        .ok_or_else(|| Error::Unsupported("cannot check out a bare repository".into()))?;
    let mut lock = repo.lock_index()?;
    let mut index = crate::index::Index::new(repo.algo());
    materialize(repo, tree_id, dest, Some(&mut index))?;
    lock.prepare(&index)?;
    lock.publish()
}

fn materialize(
    repo: &Repository,
    tree_id: &ObjectId,
    dest: &Path,
    mut index: Option<&mut crate::index::Index>,
) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    let wd = WorkDir::open(dest)?;
    let converter = Converter::for_checkout(repo, tree_id, &wd)?;
    let wd = wd.with_symlinks(converter.symlinks());
    let mut queue = SmudgeQueue::new(&converter);
    crate::walk::visit_tree(repo.history(), tree_id, |path, entry| {
        if !is_safe_path_component(&entry.name) {
            return Err(Error::Unsupported(alloc::format!(
                "checkout: unsafe tree entry name {:?}",
                String::from_utf8_lossy(&entry.name)
            )));
        }
        if entry.mode == FileMode::Tree {
            wd.create_dir_all(path)?;
        } else {
            let file = write_entry(repo, &wd, &mut queue, entry.mode, &entry.id, path)?;
            if let Some(index) = index.as_mut() {
                let mut staged = match file {
                    Some(file) => crate::repository::build_index_entry(
                        &file.metadata()?,
                        false,
                        path,
                        entry.id,
                    ),
                    None => crate::checkout::fresh_entry(path, entry.mode, entry.id),
                };
                // The tree's mode is authoritative on systems without executable bits.
                staged.mode = crate::repository::mode_bits(entry.mode);
                index.entries.push(staged);
            }
        }
        Ok(true)
    })?;
    queue.finish(|path, mode, id, bytes| {
        let file = converter.write_regular(&wd, &path, &bytes, mode)?;
        if let Some(index) = index.as_mut() {
            let pos = index
                .entries
                .binary_search_by(|e| e.path.cmp(&path))
                .map_err(|_| Error::Parse("missing delayed index entry".into()))?;
            let mut entry =
                crate::repository::build_index_entry(&file.metadata()?, false, &path, id);
            entry.mode = crate::repository::mode_bits(mode);
            index.entries[pos] = entry;
        }
        Ok(())
    })
}

/// Materializes one non-tree entry at the repository-relative path `rel`.
///
/// Every write goes through `wd`, which refuses to cross a symbolic link at
/// any component of `rel`; a link (or file) already at `rel` itself is
/// replaced, never followed, except that a gitlink needs a real directory
/// there and fails instead.
pub(crate) fn write_path(
    repo: &Repository,
    wd: &WorkDir,
    queue: &mut SmudgeQueue<'_, '_>,
    mode: FileMode,
    id: &ObjectId,
    rel: &[u8],
) -> Result<()> {
    write_entry(repo, wd, queue, mode, id, rel).map(drop)
}

fn write_entry(
    repo: &Repository,
    wd: &WorkDir,
    queue: &mut SmudgeQueue<'_, '_>,
    mode: FileMode,
    id: &ObjectId,
    rel: &[u8],
) -> Result<Option<std::fs::File>> {
    match mode {
        FileMode::Tree => Err(Error::Parse(
            "checkout: a tree where a file was expected".into(),
        )),
        FileMode::Regular | FileMode::Executable => {
            let blob = read_blob(repo, id)?;
            // Convert, and apply the LFS smudge filter where the attributes ask for it: a
            // pointer whose object is in the local store is materialized to
            // its real content. Elsewhere, a pointer is an ordinary file.
            let Some(content) = queue.submit(rel, mode, id, blob)? else {
                return Ok(None);
            };
            queue
                .converter()
                .write_regular(wd, rel, &content, mode)
                .map(Some)
        }
        FileMode::Symlink => {
            // A symlink blob's content is the link target. The link is
            // created *at* `rel` (its parents resolved without following any
            // link); its target is never resolved by the checkout.
            let target = read_blob(repo, id)?;
            wd.write_symlink(rel, &target).map(|()| None)
        }
        FileMode::Gitlink => {
            // A gitlink names a commit in a submodule. A plain checkout does
            // not recurse into the submodule; it just creates the (empty)
            // mount-point directory, leaving population to `submodule update`.
            wd.create_dir_all(rel).map(|()| None)
        }
    }
}

fn read_blob(repo: &Repository, id: &ObjectId) -> Result<Vec<u8>> {
    match repo.read_object(id)? {
        Object::Blob(b) => Ok(b),
        other => Err(Error::UnexpectedType {
            expected: crate::object::ObjectType::Blob,
            actual: other.object_type(),
        }),
    }
}

/// The tree mode git records for a regular working-tree file: executable when
/// any execute bit is set (Unix), otherwise — and always elsewhere — regular.
#[cfg(unix)]
pub(crate) fn file_mode_of(meta: &std::fs::Metadata) -> FileMode {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        FileMode::Executable
    } else {
        FileMode::Regular
    }
}

#[cfg(not(unix))]
pub(crate) fn file_mode_of(_meta: &std::fs::Metadata) -> FileMode {
    FileMode::Regular
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::ObjectType;
    use crate::object::tree::TreeEntry;

    /// Builds a fresh repository in a per-test-unique temp directory.
    fn temp_repo(tag: &str) -> (std::path::PathBuf, Repository) {
        let dir = std::env::temp_dir().join(alloc::format!(
            "puregit-checkout-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        (dir, repo)
    }

    /// Writes a tree whose single entry has the raw `name`, bypassing the
    /// `Tree::parse` name invariant, and attempts to check it out. The tree is
    /// hashed and stored via the object database directly so `checkout_tree`
    /// reads it back through `Tree::parse` — proving the checkout guard fires
    /// for names that survive parsing (`.git`, `..`).
    fn checkout_with_entry_name(repo: &Repository, name: &[u8], dest: &Path) -> Result<()> {
        let blob = repo.write_object(ObjectType::Blob, b"data").unwrap();
        let tree = Tree {
            entries: alloc::vec![TreeEntry {
                mode: FileMode::Regular,
                name: name.to_vec(),
                id: blob,
            }],
        };
        let tree_id = repo
            .write_object(ObjectType::Tree, &tree.serialize())
            .unwrap();
        checkout_tree(repo, &tree_id, dest)
    }

    #[test]
    fn rejects_dotdot_entry_name() {
        let (dir, repo) = temp_repo("dotdot");
        let out = dir.join("work");
        let err = checkout_with_entry_name(&repo, b"..", &out).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)));
        // Nothing was written above the destination.
        assert!(!dir.join("data").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_dot_git_entry_name() {
        let (dir, repo) = temp_repo("dotgit");
        let out = dir.join("work");
        // Plain, trailing-dot, and 8.3 short-name forms all reject.
        for name in [&b".git"[..], b".git.", b".GIT", b"git~1"] {
            let err = checkout_with_entry_name(&repo, name, &out).unwrap_err();
            assert!(
                matches!(err, Error::Unsupported(_)),
                "name {name:?} should be rejected"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_absolute_path_entry_name() {
        // An absolute path contains a `/`, so it is rejected already at
        // `Tree::parse` — the guarantee holds at the parse boundary. Craft the
        // raw tree bytes so the slash is not stripped by any helper.
        let mut payload = Vec::new();
        payload.extend_from_slice(b"100644 ");
        payload.extend_from_slice(b"/etc/passwd");
        payload.push(0);
        payload.extend_from_slice(&[0u8; 20]);
        let err = Tree::parse(crate::oid::HashAlgo::Sha1, &payload).unwrap_err();
        assert!(matches!(err, Error::Parse(_)));
    }

    #[test]
    fn parse_rejects_slash_and_empty_names() {
        // A `/` in the name is not a single component.
        let mut payload = Vec::new();
        payload.extend_from_slice(b"100644 a/b");
        payload.push(0);
        payload.extend_from_slice(&[0u8; 20]);
        assert!(Tree::parse(crate::oid::HashAlgo::Sha1, &payload).is_err());

        // An empty name.
        let mut payload = Vec::new();
        payload.extend_from_slice(b"100644 ");
        payload.push(0);
        payload.extend_from_slice(&[0u8; 20]);
        assert!(Tree::parse(crate::oid::HashAlgo::Sha1, &payload).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn materializes_symlink() {
        let (dir, repo) = temp_repo("symlink");
        // The blob content is the link target.
        let target = repo.write_object(ObjectType::Blob, b"a.txt").unwrap();
        let tree = Tree {
            entries: alloc::vec![TreeEntry {
                mode: FileMode::Symlink,
                name: b"link".to_vec(),
                id: target,
            }],
        };
        let tree_id = repo
            .write_object(ObjectType::Tree, &tree.serialize())
            .unwrap();
        let out = dir.join("work");
        checkout_tree(&repo, &tree_id, &out).unwrap();

        let md = std::fs::symlink_metadata(out.join("link")).unwrap();
        assert!(md.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(out.join("link")).unwrap(),
            Path::new("a.txt")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn materializes_gitlink_as_empty_dir() {
        let (dir, repo) = temp_repo("gitlink");
        // A gitlink id need not exist locally (it names a submodule commit).
        let tree = Tree {
            entries: alloc::vec![TreeEntry {
                mode: FileMode::Gitlink,
                name: b"sub".to_vec(),
                id: ObjectId::zero(repo.algo()),
            }],
        };
        let tree_id = repo
            .write_object(ObjectType::Tree, &tree.serialize())
            .unwrap();
        let out = dir.join("work");
        checkout_tree(&repo, &tree_id, &out).unwrap();

        assert!(out.join("sub").is_dir());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stores a one-entry tree `{ name: id }` with `mode` and returns its id.
    fn one_entry_tree(repo: &Repository, mode: FileMode, name: &[u8], id: ObjectId) -> ObjectId {
        let tree = Tree {
            entries: alloc::vec![TreeEntry {
                mode,
                name: name.to_vec(),
                id,
            }],
        };
        repo.write_object(ObjectType::Tree, &tree.serialize())
            .unwrap()
    }

    #[test]
    fn writes_nested_files_and_overwrites_existing() {
        let (dir, repo) = temp_repo("nested");
        let blob = repo.write_object(ObjectType::Blob, b"new\n").unwrap();
        let script = repo.write_object(ObjectType::Blob, b"#!/bin/sh\n").unwrap();
        let inner = Tree {
            entries: alloc::vec![
                TreeEntry {
                    mode: FileMode::Regular,
                    name: b"file".to_vec(),
                    id: blob,
                },
                TreeEntry {
                    mode: FileMode::Executable,
                    name: b"run.sh".to_vec(),
                    id: script,
                },
            ],
        };
        let inner_id = repo
            .write_object(ObjectType::Tree, &inner.serialize())
            .unwrap();
        let tree_id = one_entry_tree(&repo, FileMode::Tree, b"sub", inner_id);

        // A stale file already at the destination is replaced.
        let out = dir.join("work");
        std::fs::create_dir_all(out.join("sub")).unwrap();
        std::fs::write(out.join("sub/file"), b"old contents").unwrap();
        checkout_tree(&repo, &tree_id, &out).unwrap();

        assert_eq!(std::fs::read(out.join("sub/file")).unwrap(), b"new\n");
        assert_eq!(
            std::fs::read(out.join("sub/run.sh")).unwrap(),
            b"#!/bin/sh\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |p: &str| std::fs::metadata(out.join(p)).unwrap().permissions().mode() & 0o111;
            assert_ne!(mode("sub/run.sh"), 0, "executable bit set");
            assert_eq!(mode("sub/file"), 0, "regular file not executable");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn refuses_to_write_through_symlinked_directory() {
        let (dir, repo) = temp_repo("symdir");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        // The tree has `sub/file`; the destination already holds
        // `sub -> <outside>`. Following the link would plant `file` outside.
        let blob = repo.write_object(ObjectType::Blob, b"payload").unwrap();
        let inner_id = one_entry_tree(&repo, FileMode::Regular, b"file", blob);
        let tree_id = one_entry_tree(&repo, FileMode::Tree, b"sub", inner_id);

        let out = dir.join("work");
        std::fs::create_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&outside, out.join("sub")).unwrap();

        assert!(checkout_tree(&repo, &tree_id, &out).is_err());
        // Nothing landed outside, and the link was left alone (not followed,
        // not silently replaced by a directory).
        assert!(!outside.join("file").exists());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        assert!(
            std::fs::symlink_metadata(out.join("sub"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn replaces_symlink_at_leaf_without_following() {
        let (dir, repo) = temp_repo("symleaf");
        let outside = dir.join("outside-target");
        std::fs::write(&outside, b"untouched").unwrap();

        // `name` in the work tree is a link to a file outside; the tree has a
        // regular file `name`. The link is replaced, its target untouched.
        let blob = repo.write_object(ObjectType::Blob, b"in tree").unwrap();
        let tree_id = one_entry_tree(&repo, FileMode::Regular, b"name", blob);
        let out = dir.join("work");
        std::fs::create_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&outside, out.join("name")).unwrap();

        checkout_tree(&repo, &tree_id, &out).unwrap();
        let md = std::fs::symlink_metadata(out.join("name")).unwrap();
        assert!(md.file_type().is_file());
        assert_eq!(std::fs::read(out.join("name")).unwrap(), b"in tree");
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe_component_matrix() {
        assert!(is_safe_path_component(b"src"));
        assert!(is_safe_path_component(b"a.txt"));
        assert!(!is_safe_path_component(b""));
        assert!(!is_safe_path_component(b"."));
        assert!(!is_safe_path_component(b".."));
        assert!(!is_safe_path_component(b"a/b"));
        assert_eq!(is_safe_path_component(b"a\\b"), cfg!(unix));
        assert!(!is_safe_path_component(b".git"));
        assert!(!is_safe_path_component(b".GIT"));
        assert!(!is_safe_path_component(b".git."));
        assert!(!is_safe_path_component(b".git "));
        assert!(!is_safe_path_component(b"git~1"));
        assert_eq!(is_safe_path_component(b"C:"), cfg!(unix));
    }
}
