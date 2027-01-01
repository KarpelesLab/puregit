//! Object-graph integrity checking (`git fsck`).
//!
//! [`fsck`] verifies a repository's connectivity and object well-formedness: it
//! walks every object reachable from the refs and, in every worktree, `HEAD`, the
//! index and the reflogs, and for
//! each one confirms the object is present, readable (loose objects are
//! re-hashed by the object store on read, so a content/​id mismatch surfaces as
//! an unreadable object), and parses as its declared type. Anything missing or
//! malformed is collected into the [`Report`] rather than aborting the walk, so
//! a single fsck run surfaces every problem at once. In a partial clone,
//! targets directly named by objects in promisor packs may be absent.
//! Checking the physical store never calls the lazy fetch handler.
//!
//! Dangling objects are the tips of unreachable history in the local loose
//! store and pack indexes. Objects borrowed from alternates are never candidates.

mod checks;
mod references;
pub use references::RefDiagnostic;
pub(crate) mod special;
use alloc::collections::BTreeSet;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use checks::Checks;
pub use checks::Diagnostic;

use crate::error::{Error, Result};
use crate::object::tree::FileMode;
use crate::object::{Commit, ObjectType, Tag, Tree};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::repository::Repository;

/// A single integrity problem: an object that is referenced but missing, or
/// present but malformed.
#[derive(Debug, Clone)]
pub struct Problem {
    /// The problematic object's id.
    pub id: ObjectId,
    /// The object that referenced it, if any (`None` for a root ref target).
    pub referenced_by: Option<ObjectId>,
    /// A human-readable description (`missing object`, `malformed tree: …`, …).
    pub message: String,
}

/// The message about an object that does not exist.
const MISSING: &str = "missing object";

impl Problem {
    /// Whether the object is simply not there, as opposed to damaged.
    pub(crate) fn is_missing(&self) -> bool {
        self.message == MISSING
    }
}

/// Options for [`fsck_with`]. Defaults match a normal repository check.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Upgrade ordinary warnings to errors and check historical file modes.
    pub strict: bool,
    /// Skip object formatting diagnostics and extra content hashes.
    pub connectivity_only: bool,
    /// Collect the entire unreachable set as well as its tips.
    pub unreachable: bool,
    /// Ignore reflog entries when computing reachability.
    pub no_reflogs: bool,
    /// Skip reference storage diagnostics.
    pub no_references: bool,
    /// Exclude the indexes from the default set of roots.
    pub no_cache: bool,
    /// Start from these object IDs instead of the default roots.
    pub heads: Vec<ObjectId>,
    /// Report parentless commits.
    pub root: bool,
    /// Report annotated tags.
    pub tags: bool,
}

/// The result of an [`fsck`] run.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Count of reachable objects that read and parsed cleanly.
    pub checked: usize,
    /// Missing or malformed reachable objects.
    pub problems: Vec<Problem>,
    /// Unreachable local objects not referenced by another object.
    pub dangling: Vec<ObjectId>,
    /// Configurable Git object diagnostics, including warnings.
    pub diagnostics: Vec<Diagnostic>,
    /// Loose and packed reference diagnostics.
    pub references: Vec<RefDiagnostic>,
    /// All unreachable IDs, if requested.
    pub unreachable: Vec<ObjectId>,
    /// Parentless commits, if requested.
    pub roots: Vec<ObjectId>,
    /// Tag ID, target kind, target ID and tag name, if requested.
    pub tags: Vec<(ObjectId, ObjectType, ObjectId, Vec<u8>)>,
}

impl Report {
    /// Whether the repository is intact (no missing or malformed objects).
    /// Dangling objects are not failures — they are merely reported.
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
            && !self.diagnostics.iter().any(|d| d.error)
            && !self.references.iter().any(|d| d.error)
    }
}

/// Checks the integrity of `repo`'s object graph. See the module docs.
pub fn fsck(repo: &Repository) -> Result<Report> {
    fsck_with(repo, &Options::default())
}

/// Check object formatting and connectivity using Git's per-message
/// severity settings. Maintenance always uses an independent, unfiltered
/// reachability walk and never consults the skip list.
pub fn fsck_with(repo: &Repository, options: &Options) -> Result<Report> {
    let checks = Checks::new(repo, options)?;
    let mut blobs = Vec::new();
    let roots = if options.heads.is_empty() {
        repo.roots_for_check(
            !options.no_reflogs,
            !options.no_cache,
            options.connectivity_only.then_some(&mut blobs),
        )?
    } else {
        options.heads.clone()
    };
    let mut promises = Promises::new(repo)?;
    let mut report = walk(repo, &roots, Some(&checks), &blobs, &mut promises)?;
    // Only tips are dangling, but inspect all local objects, including
    // unreachable ones. Keep parsed links even if a diagnostic is ignored.
    let mut referenced = BTreeSet::new();
    let unreachable = core::mem::take(&mut report.dangling);
    for &id in &unreachable {
        match repo.objects().read(&id) {
            Ok((ty, data)) => {
                if !options.connectivity_only
                    && crate::hash::hash_object(repo.algo(), ty, &data) != id
                {
                    report.problems.push(Problem {
                        id,
                        referenced_by: None,
                        message: "object hash mismatch".into(),
                    });
                }
                let marked = promises.members.contains(&id);
                checks.inspect(id, ty, &data, &mut report, |target, _| {
                    if marked {
                        promises.links.insert(target);
                    }
                    referenced.insert(target);
                });
            }
            Err(e) => report.problems.push(malformed(id, None, "object", e)),
        }
    }
    report.dangling = unreachable
        .iter()
        .copied()
        .filter(|id| !referenced.contains(id))
        .collect();
    if options.unreachable {
        report.unreachable = unreachable;
    }
    promises.finish(&mut report);
    checks.check_files(repo, &mut report, &promises.links);
    if !options.no_references {
        references::verify(repo, &checks, &mut report)?;
    }
    report.diagnostics.sort_by_key(|d| d.id);
    Ok(report)
}

/// Track direct references separately from pack membership. A promised
/// tree fetched or created locally does not on its own promise its children.
#[derive(Default)]
struct Promises {
    members: BTreeSet<ObjectId>,
    links: BTreeSet<ObjectId>,
}

impl Promises {
    fn new(repo: &Repository) -> Result<Self> {
        let mut promises = Self::default();
        if repo.config()?.is_partial_clone() {
            promises.members = repo.objects().promisor_object_ids();
        }
        Ok(promises)
    }

    fn finish(&self, report: &mut Report) {
        // A missing object can be encountered first through the index,
        // a local tree, or a ref. Resolve promises after inspecting every
        // edge, without overlooking a corrupt local copy.
        report
            .problems
            .retain(|p| !p.is_missing() || !self.links.contains(&p.id));
    }
}

/// Strict reachability check for maintenance. All unused IDs are returned.
pub(crate) fn check_from(repo: &Repository, roots: &[ObjectId]) -> Result<Report> {
    let mut promises = Promises::new(repo)?;
    let mut report = walk(repo, roots, None, &[], &mut promises)?;
    promises.finish(&mut report);
    Ok(report)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Object,
    Parent,
    Blob,
}

fn walk(
    repo: &Repository,
    roots: &[ObjectId],
    checks: Option<&Checks<'_>>,
    blobs: &[ObjectId],
    promises: &mut Promises,
) -> Result<Report> {
    let odb = repo.objects();
    let mut report = Report::default();
    // Where a shallow clone ends, parents are missing on purpose.
    let shallow = repo.shallow()?;

    let mut seen = BTreeSet::new();
    let mut problems = Vec::new();
    let mut checked = 0usize;

    let connectivity = checks.is_some_and(|c| c.options.connectivity_only);
    let mut queue: VecDeque<_> = roots.iter().map(|id| (*id, None, Edge::Object)).collect();
    queue.extend(blobs.iter().map(|&id| (id, None, Edge::Blob)));
    if checks.is_none() {
        // Never prune a local dependency of a protected promisor pack.
        queue.extend(promises.members.iter().map(|&id| (id, None, Edge::Object)));
    }
    while let Some((id, parent, edge)) = queue.pop_front() {
        if !seen.insert(id) {
            continue;
        }
        // Blob entries have no outgoing edges. A connectivity walk can
        // establish presence directly in a pack index or the loose store.
        if connectivity && edge == Edge::Blob {
            if odb.contains_packed(&id) || odb.contains(&id) {
                checked += 1;
            } else {
                problems.push(Problem {
                    id,
                    referenced_by: parent,
                    message: MISSING.into(),
                });
            }
            continue;
        }
        let (ty, payload) = match odb.read(&id) {
            Ok(v) => v,
            Err(Error::NotFound(_)) => {
                problems.push(Problem {
                    id,
                    referenced_by: parent,
                    message: MISSING.into(),
                });
                continue;
            }
            Err(e) => {
                problems.push(Problem {
                    id,
                    referenced_by: parent,
                    message: alloc::format!("unreadable object: {e}"),
                });
                continue;
            }
        };
        if !connectivity && crate::hash::hash_object(odb.algo(), ty, &payload) != id {
            problems.push(Problem {
                id,
                referenced_by: parent,
                message: "object hash mismatch".into(),
            });
        }
        checked += 1;

        let marked = ty != ObjectType::Blob && promises.members.contains(&id);
        let mut enqueue = |target, edge| {
            if marked {
                promises.links.insert(target);
            }
            if edge != Edge::Parent || !shallow.contains(&id) {
                queue.push_back((target, Some(id), edge));
            }
        };
        if let Some(checks) = checks {
            checks.inspect(id, ty, &payload, &mut report, enqueue);
            continue;
        }

        // Parse the object and enqueue what it references. A parse failure is a
        // recorded problem, not a hard error.
        match ty {
            ObjectType::Commit => match Commit::parse(odb.algo(), &payload) {
                Ok(c) => {
                    enqueue(c.tree, Edge::Object);
                    for p in c.parents {
                        enqueue(p, Edge::Parent);
                    }
                }
                Err(e) => problems.push(malformed(id, parent, "commit", e)),
            },
            ObjectType::Tree => match Tree::parse(odb.algo(), &payload) {
                Ok(t) => {
                    for entry in t.entries {
                        // Gitlink entries name commits in another repository and
                        // are expected to be absent locally.
                        if entry.mode != FileMode::Gitlink {
                            enqueue(entry.id, Edge::Object);
                        }
                    }
                }
                Err(e) => problems.push(malformed(id, parent, "tree", e)),
            },
            ObjectType::Tag => match Tag::parse(odb.algo(), &payload) {
                Ok(t) => enqueue(t.object, Edge::Object),
                Err(e) => problems.push(malformed(id, parent, "tag", e)),
            },
            ObjectType::Blob => {}
        }
    }

    let mut local = repo.objects().packed_object_ids();
    local.extend(repo.loose_object_ids()?);
    let dangling = local.difference(&seen).copied().collect();

    report.checked = checked;
    report.problems.extend(problems);
    report.dangling = dangling;
    Ok(report)
}

fn malformed(id: ObjectId, referenced_by: Option<ObjectId>, kind: &str, e: Error) -> Problem {
    Problem {
        id,
        referenced_by,
        message: alloc::format!("malformed {kind}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{ObjectType, Signature};

    fn sig() -> Signature {
        Signature {
            name: b"T".to_vec(),
            email: b"t@e".to_vec(),
            time: 0,
            tz: b"+0000".to_vec(),
        }
    }

    #[test]
    fn clean_repo_passes_and_flags_dangling() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-fsck-{}", core::line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();

        std::fs::write(dir.join("a.txt"), b"hello\n").unwrap();
        repo.add_path("a.txt").unwrap();
        repo.commit(b"c\n", sig(), sig()).unwrap();

        // A committed, fully-connected repo is intact with nothing dangling.
        let r = fsck(&repo).unwrap();
        assert!(r.is_ok(), "unexpected problems: {:?}", r.problems);
        assert!(r.checked >= 3); // blob + tree + commit
        assert!(r.dangling.is_empty());

        // Writing a stray, unreferenced blob makes it dangling (but not an error).
        let stray = repo
            .write_object(ObjectType::Blob, b"nobody points here\n")
            .unwrap();
        let r = fsck(&repo).unwrap();
        assert!(r.is_ok());
        assert!(r.dangling.contains(&stray));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
