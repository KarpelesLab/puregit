//! Record and replay conflict resolutions using Git's rr-cache format.
use super::*;
use puregit::diff::{HunkOptions, Merge3Options, merge3_with};
use puregit::index::ResolveUndo;
use puregit::lfs::attributes::{AttributeValue, Attributes};
use puregit::repository::Stage;
use puregit::rerere::{Image, Preimage, normalize};
mod cache;
use cache::{Cache, Key, Pending};

const SYN: &str = "[clear | forget <pathspec>... | diff | status | remaining | gc]";
type Slots = [Option<(u32, ObjectId)>; 3];

fn regular(stages: &Slots) -> bool {
    stages[1..]
        .iter()
        .all(|slot| slot.is_some_and(|(mode, _)| mode & 0o170000 == 0o100000))
}

fn width(attrs: &Attributes, path: &[u8]) -> usize {
    if let AttributeValue::Value(v) = attrs.get(path, "conflict-marker-size")
        && let Ok(n @ 1..=1000) = lossy(&v).parse()
    {
        return n;
    }
    7
}

pub(super) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let mut auto = None;
    let mut positional = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--rerere-autoupdate" => auto = Some(true),
            "--no-rerere-autoupdate" => auto = Some(false),
            "--" => {
                positional.extend(args);
                break;
            }
            s if s.starts_with('-') => return Err(unknown_option("rerere", s, SYN)),
            _ => positional.push(arg),
        }
    }
    match positional.as_slice() {
        [] => record(&repo, auto),
        ["clear"] => clear(&repo),
        ["gc" | "diff" | "remaining" | "status"] | ["forget", ..] => {
            let Some(cache) = Cache::open(&repo, auto)? else {
                return Ok(());
            };
            match positional[0] {
                "gc" => cache.gc(),
                "forget" => cache.forget(&positional[1..]),
                action => cache.show(action),
            }
        }
        _ => Err(usage("rerere", SYN)),
    }
}

/// Hold MERGE_RR.lock while committing. Committing clears MERGE_RR,
/// so read it before moving HEAD and learn only after publication.
pub(super) fn commit<T>(
    repo: &Repository,
    publish: impl FnOnce() -> Result<T, Fail>,
) -> Result<T, Fail> {
    if WorkDir::open(repo.git_dir())?
        .file_metadata(b"MERGE_RR")?
        .is_none_or(|meta| meta.len() == 0)
    {
        return publish();
    }
    let Some(cache) = Cache::open(repo, Some(false))? else {
        return publish();
    };
    let mut value = None;
    let outcome = cache.edit(false, |pending| {
        value = Some(publish()?);
        cache.update(pending)
    });
    match value {
        Some(value) => {
            if let Err(Fail::Fatal(why) | Fail::Usage(why) | Fail::Code(_, why)) = outcome {
                eprintln!("warning: unable to record resolution: {why}");
            }
            Ok(value)
        }
        None => Err(outcome.unwrap_err()),
    }
}

pub(super) fn clear(repo: &Repository) -> CmdResult {
    if let Some(cache) = Cache::open(repo, None)? {
        cache.clear()?;
    }
    Ok(())
}

pub(super) fn record(repo: &Repository, auto: Option<bool>) -> CmdResult {
    let Some(cache) = Cache::open(repo, auto)? else {
        return Ok(());
    };
    cache.edit(false, |pending| cache.update(pending))
}

impl Cache<'_> {
    fn show(&self, action: &str) -> CmdResult {
        let pending = self.pending()?;
        if action == "diff" {
            let wd = WorkDir::open(&work_tree(self.repo, "rerere")?)?;
            for (path, key) in pending {
                if let Some(before) = self.dir.read_file(&key.file("preimage"))?
                    && let Some(now) = wd.read_file(&path)?
                {
                    emit(&[b"--- a/", &path[..], b"\n+++ b/", &path, b"\n"].concat());
                    emit(&puregit::diff::hunks(
                        &before,
                        &now,
                        &HunkOptions::default(),
                    ));
                }
            }
        } else if action == "remaining" {
            for (path, slots) in self.repo.index()?.conflict_stages(|_| true) {
                if pending.contains_key(&path) || !regular(&slots) {
                    emit(&[&path[..], b"\n"].concat());
                }
            }
        } else {
            for path in pending.keys() {
                emit(&[&path[..], b"\n"].concat());
            }
        }
        Ok(())
    }

    fn update(&self, pending: &mut Pending) -> CmdResult {
        let lock = self.auto.then(|| self.repo.lock_index()).transpose()?;
        let mut index = self.repo.index()?;
        let conflicts = index.conflict_stages(|_| true);
        let paths: BTreeSet<_> = conflicts
            .iter()
            .filter(|(_, slots)| regular(slots))
            .map(|(p, _)| p)
            .chain(pending.keys())
            .cloned()
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        let wd = WorkDir::open(&work_tree(self.repo, "rerere")?)?;
        let attrs = self.repo.attributes_for(paths.iter().map(Vec::as_slice))?;
        let mut staged = BTreeMap::new();
        for path in paths {
            let Some(entry) = wd.read(&path)?.filter(|e| e.mode != FileMode::Symlink) else {
                continue;
            };
            let name = lossy(&path);
            let old = pending.get(&path).copied();
            let current = match normalize(self.repo.algo(), &entry.content, width(&attrs, &path)) {
                Image::Incomplete => continue,
                Image::Resolved => {
                    if let Some(key) = old {
                        if self.dir.kind(&key.file("preimage"))? == Some(FileType::File) {
                            self.dir
                                .write_atomic(&key.file("postimage"), &entry.content, 0o666)?;
                            eprintln!("Recorded resolution for '{name}'.");
                        }
                        pending.remove(&path);
                    }
                    continue;
                }
                Image::Conflicted(image) => image,
            };
            // Only a current index conflict may trigger a worktree edit.
            // A staged path can still have a record awaiting resolution.
            let variants = self.variants(current.id)?;
            if conflicts.get(&path).is_some_and(regular)
                && let Some((key, resolution)) = self.find(&current, &variants)?
            {
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    entry.metadata.permissions().mode()
                };
                #[cfg(not(unix))]
                let mode = 0o666;
                if wd.read_file(&path)?.as_deref() != Some(entry.content.as_slice()) {
                    return Err(format!("'{name}' changed while applying a resolution").into());
                }
                wd.write_atomic(&path, &resolution, mode)?;
                let _ = self
                    .dir
                    .open_file(&key.file("postimage"))?
                    .set_modified(std::time::SystemTime::now());
                pending.remove(&path);
                if self.auto {
                    staged.insert(path, Stage::File);
                } else {
                    eprintln!("Resolved '{name}' using previous resolution.");
                }
                continue;
            }
            if let Some(key) = old
                && key.id != current.id
            {
                // Do not teach a partial resolution as a new conflict.
                continue;
            }
            let key = if let Some(key) = old {
                key
            } else {
                let variant = (0..=u32::MAX)
                    .find(|i| !variants.contains(i))
                    .ok_or("no available conflict variant")?;
                Key {
                    id: current.id,
                    variant,
                }
            };
            self.dir.create_dir_all(key.id.to_hex().as_bytes())?;
            if self.dir.kind(&key.file("postimage"))?.is_none() {
                self.dir
                    .write_atomic(&key.file("preimage"), &current.data, 0o666)?;
                eprintln!("Recorded preimage for '{name}'");
                pending.insert(path, key);
            }
        }
        if let Some(mut lock) = lock
            && !staged.is_empty()
        {
            self.repo.stage_paths(&mut index, &staged)?;
            lock.prepare(&index)?;
            lock.publish()?;
            for path in staged.keys() {
                eprintln!("Staged '{}' using previous resolution.", lossy(path));
            }
        }
        Ok(())
    }

    fn find(
        &self,
        current: &Preimage,
        variants: &BTreeSet<u32>,
    ) -> Result<Option<(Key, Vec<u8>)>, Fail> {
        for &variant in variants {
            let key = Key {
                id: current.id,
                variant,
            };
            if let Some(post) = self.dir.read_file(&key.file("postimage"))?
                && let Some(pre) = self.dir.read_file(&key.file("preimage"))?
            {
                self.dir
                    .write_atomic(&key.file("thisimage"), &current.data, 0o666)?;
                if let Some(bytes) = current.replay(&pre, &post) {
                    return Ok(Some((key, bytes)));
                }
            }
        }
        Ok(None)
    }

    fn forget(&self, paths: &[&str]) -> CmdResult {
        if paths.is_empty() {
            eprintln!("warning: 'git rerere forget' without paths is deprecated");
        }
        let spec = Cwd::of(self.repo)?.pathspec(paths)?;
        let index = self.repo.index()?;
        let mut conflicts: ResolveUndo = index.resolve_undo()?;
        conflicts.retain(|p, _| spec.matches(p));
        conflicts.extend(index.conflict_stages(|p| spec.matches(p)));
        let attrs = self
            .repo
            .attributes_for(conflicts.keys().map(Vec::as_slice))?;
        self.edit(false, |pending| {
            for (path, slots) in conflicts {
                if !regular(&slots) {
                    continue;
                }
                let blob = |i: usize| -> Result<Vec<u8>, Fail> {
                    let Some((_, id)) = slots[i] else {
                        return Ok(Vec::new());
                    };
                    Ok(self.repo.history().read_typed(&id, ObjectType::Blob)?)
                };
                let width = width(&attrs, &path);
                let merge = merge3_with(
                    &blob(0)?,
                    &blob(1)?,
                    &blob(2)?,
                    &Merge3Options::new().with_marker_size(width),
                );
                let name = lossy(&path);
                if let Image::Conflicted(image) = normalize(self.repo.algo(), &merge.merged, width)
                    && let Some((key, _)) = self.find(&image, &self.variants(image.id)?)?
                {
                    self.dir
                        .write_atomic(&key.file("preimage"), &image.data, 0o666)?;
                    self.dir.remove_file(&key.file("postimage"))?;
                    eprintln!("Updated preimage for '{name}'");
                    eprintln!("Forgot resolution for '{name}'");
                    pending.insert(path, key);
                } else {
                    eprintln!("error: no remembered resolution for '{name}'");
                }
            }
            Ok(())
        })
    }
}
