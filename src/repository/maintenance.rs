//! Repository maintenance. Take the inventory before graph traversal, and
//! publish and verify the new pack before retiring any of the input files.
use super::*;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Inventory {
    loose: Vec<ObjectId>,
    // Local packs that may be superseded, and the objects that belong to them.
    packs: Vec<String>,
    ids: BTreeSet<ObjectId>,
    // Exempt packs can have references to otherwise unreachable objects.
    protected: BTreeSet<ObjectId>,
    recent: BTreeSet<ObjectId>,
}

fn newer(path: &Path, cutoff: SystemTime) -> Result<bool> {
    Ok(std::fs::metadata(path)?.modified()? > cutoff)
}

impl Repository {
    fn inventory(&self, cutoff: Option<SystemTime>) -> Result<Inventory> {
        let loose = self.loose_object_ids()?;
        let mut ids: BTreeSet<_> = loose.iter().copied().collect();
        let mut recent = BTreeSet::new();
        if let Some(time) = cutoff {
            for &id in &loose {
                if newer(&self.loose_path(&id), time)? {
                    recent.insert(id);
                }
            }
        }
        let mut protected = BTreeSet::new();
        let mut packs = Vec::new();
        let dir = self.git_path("objects/pack");
        let fs = StdFs::new(&dir);
        if fs.exists("") {
            for entry in fs.read_dir("")? {
                let Some(stem) = entry.name.strip_suffix(".idx") else {
                    continue;
                };
                let pack = alloc::format!("{stem}.pack");
                if !fs.exists(&pack) {
                    continue;
                }
                let index = fs.read(&entry.name)?;
                let idx = crate::pack::PackIndex::parse(self.algo(), &index)?;
                // Never retire a pack based on an incomplete or mismatched
                // inventory, including when a protected pack shadows a loose id.
                let n = self.algo.raw_len();
                let bytes = fs.read(&pack)?;
                if bytes.len() < 12 + n
                    || &bytes[..4] != b"PACK"
                    || u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize != idx.len()
                    || crate::hash::hash_bytes(self.algo, &index[..index.len() - n])
                        != index[index.len() - n..]
                    || index[index.len() - 2 * n..index.len() - n] != bytes[bytes.len() - n..]
                    || crate::hash::hash_bytes(self.algo, &bytes[..bytes.len() - n])
                        != bytes[bytes.len() - n..]
                {
                    return Err(Error::Pack(alloc::format!(
                        "cannot repack damaged pack or index {stem}"
                    )));
                }
                let members = (0..idx.len()).filter_map(|i| idx.id_at(i));
                if exempt(&fs, stem)
                    || !stem
                        .strip_prefix("pack-")
                        .is_some_and(|s| ObjectId::from_hex(self.algo(), s).is_ok())
                {
                    protected.extend(members);
                    continue;
                }
                if let Some(time) = cutoff
                    && newer(&dir.join(&pack), time)?
                {
                    recent.extend(members.clone());
                }
                ids.extend(members);
                packs.push(stem.into());
            }
        }
        ids.retain(|id| !protected.contains(id));
        Ok(Inventory {
            loose,
            packs,
            ids,
            protected,
            recent,
        })
    }

    /// Combine loose and previously packed objects, including unreachable
    /// objects. A `.keep`, `.promisor` or cruft pack is never retired.
    pub fn repack_all(&mut self, delete: bool) -> Result<usize> {
        let inventory = self.inventory(None)?;
        self.consolidate(inventory, delete)
    }

    fn consolidate(&mut self, inventory: Inventory, delete: bool) -> Result<usize> {
        let mut writer = crate::pack::PackWriter::new(self.algo);
        for id in &inventory.ids {
            let (kind, bytes) = self.objects().read(id)?;
            if writer.add_owned(kind, bytes) != *id {
                return Err(Error::Pack(alloc::format!("corrupt object {id}")));
            }
        }
        let new = if writer.is_empty() {
            None
        } else {
            let pack = writer.finish()?;
            let stem = alloc::format!("pack-{}", pack.hash);
            let dir = StdFs::new(self.git_path("objects/pack"));
            if exempt(&dir, &stem) {
                return Err(Error::Pack("new pack is protected".into()));
            }
            self.write_pack(&pack)?;
            Some(stem)
        };
        drop(writer);
        self.reload_odb()?;
        if !delete {
            return Ok(inventory.ids.len());
        }
        let fs = StdFs::new(self.git_path("objects/pack"));
        if let Some(stem) = &new {
            // Verify what made it to disk before discarding the only other
            // copies. Do not allow external bases in the resulting pack.
            let data = fs.read(&alloc::format!("{stem}.pack"))?;
            let idx = fs.read(&alloc::format!("{stem}.idx"))?;
            let report = crate::pack::verify_pack(&data, &idx, self.algo, &|_| {
                Err(Error::Pack("unexpected thin pack".into()))
            })?;
            if !report.is_ok() || report.objects != inventory.ids.len() {
                return Err(Error::Pack("failed to verify new pack".into()));
            }
        }
        if !inventory.packs.is_empty() {
            // A multi-pack-index may still point into the superseded packs.
            // A split MIDX is left alone along with its input packs.
            if fs.exists("multi-pack-index.d") {
                return Ok(inventory.ids.len());
            }
            if fs.exists("multi-pack-index") {
                fs.remove_file("multi-pack-index")?;
            }
            for stem in inventory.packs {
                if Some(&stem) == new.as_ref() || exempt(&fs, &stem) {
                    continue;
                }
                for ext in ["idx", "pack", "bitmap", "rev"] {
                    let name = alloc::format!("{stem}.{ext}");
                    if fs.exists(&name) {
                        fs.remove_file(&name)?;
                    }
                }
            }
        }
        for id in inventory.loose {
            let path = self.loose_path(&id);
            if path.is_file() {
                std::fs::remove_file(path)?;
            }
        }
        self.reload_odb()?;
        Ok(inventory.ids.len())
    }

    /// Git-style housekeeping with a two-week default grace period. `expire`
    /// overrides gc.pruneExpire, accepting "now", "never" or a relative age.
    /// With `auto`, skip repositories below the configured thresholds.
    pub fn gc(&mut self, auto: bool, expire: Option<&str>) -> Result<usize> {
        let cfg = self.effective_config()?;
        let value = |name| cfg.get("gc", None, name);
        if auto {
            let threshold = |key, default| -> Result<usize> {
                value(key)
                    .map(|s| {
                        s.parse::<usize>()
                            .map_err(|_| Error::Config(alloc::format!("invalid gc.{key}")))
                    })
                    .unwrap_or(Ok(default))
            };
            let n = threshold("auto", 6700)?;
            let packs = threshold("autoPackLimit", 50)?;
            if n == 0
                || ((packs == 0 || self.objects().pack_count() <= packs)
                    && self.loose_object_ids()?.len() <= n)
            {
                return Ok(0);
            }
        }
        let now = SystemTime::now();
        let cutoff = cutoff_time(
            now,
            expire
                .or_else(|| value("pruneExpire"))
                .unwrap_or("2.weeks.ago"),
        )?;
        let logs = cutoff_time(now, value("reflogExpire").unwrap_or("90.days.ago"))?;
        let unreachable_logs = cutoff_time(
            now,
            value("reflogExpireUnreachable").unwrap_or("30.days.ago"),
        )?;
        let dir = StdFs::new(self.common_dir());
        dir.create_new(
            "gc.pid",
            alloc::format!("{} puregit", std::process::id()).as_bytes(),
        )?;
        let result = (|| {
            let mut inventory = self.inventory(cutoff)?;
            let check = |repo: &Repository, extra: &BTreeSet<ObjectId>| -> Result<Vec<ObjectId>> {
                let mut roots = repo.roots()?;
                roots.extend(repo.recent_roots()?);
                roots.extend(extra.iter().copied());
                let report = crate::fsck::check_from(repo, &roots)?;
                if let Some(problem) = report.problems.first() {
                    return Err(Error::Pack(alloc::format!(
                        "gc: {} {}",
                        problem.message,
                        problem.id
                    )));
                }
                Ok(report.dangling)
            };
            let mut extra = inventory.protected.clone();
            extra.append(&mut inventory.recent);
            let mut unreachable = check(self, &extra)?;
            if (logs.is_some() || unreachable_logs.is_some())
                && self.expire_logs(&cfg, logs, unreachable_logs)?
            {
                unreachable = check(self, &extra)?;
            }
            if cutoff.is_some() {
                for id in unreachable {
                    inventory.ids.remove(&id);
                }
            }
            if cfg.get_bool("gc", None, "packRefs") != Some(false)
                && !(value("packRefs") == Some("notbare") && self.is_bare())
            {
                self.refs.pack_refs(self.objects(), true, true)?;
            }
            self.consolidate(inventory, true)
        })();
        let _ = dir.remove_file("gc.pid");
        result
    }

    fn expire_logs(
        &self,
        cfg: &Config,
        before: Option<SystemTime>,
        unreachable: Option<SystemTime>,
    ) -> Result<bool> {
        let mut changed = false;
        let patterns = cfg.subsections("gc");
        let mut tips: Vec<_> = self.refs.list()?.into_values().collect();
        tips.extend(self.worktree_list()?.into_iter().filter_map(|w| w.head));
        let reachable = crate::walk::reachable_objects(self.objects(), &tips)?;
        for dir in self.git_dirs()? {
            let fs = StdFs::new(&dir);
            if !fs.exists("logs") {
                continue;
            }
            let mut pending = alloc::vec![String::from("logs")];
            while let Some(dir) = pending.pop() {
                for entry in fs.read_dir(&dir)? {
                    let path = alloc::format!("{dir}/{}", entry.name);
                    if entry.file_type == crate::vfs::FileType::Dir {
                        pending.push(path);
                        continue;
                    }
                    let name = &path["logs/".len()..];
                    if entry.file_type != crate::vfs::FileType::File
                        || !crate::refs::is_valid_ref_name(name)
                    {
                        continue;
                    }
                    // Stash entries have no expiry by default. Leave custom
                    // retention policies alone when gc has per-ref overrides.
                    if name == "refs/stash"
                        || patterns.iter().any(|p| {
                            crate::pathspec::Pathspec::parse(b"", [p.as_bytes()])
                                .is_ok_and(|spec| spec.matches(name.as_bytes()))
                        })
                    {
                        continue;
                    }
                    let lock = alloc::format!("{name}.lock");
                    if fs.create_new(&lock, b"").is_err() {
                        continue;
                    }
                    let update = || -> Result<bool> {
                        let bytes = fs.read(&path)?;
                        let mut keep = Vec::with_capacity(bytes.len());
                        for line in bytes.split_inclusive(|&b| b == b'\n') {
                            let first = line.split(|&b| b == b'\t').next().unwrap_or_default();
                            let timestamp = first
                                .rsplit(|&b| b == b' ')
                                .nth(1)
                                .and_then(|s| core::str::from_utf8(s).ok())
                                .and_then(|s| s.parse::<u64>().ok())
                                .and_then(|t| UNIX_EPOCH.checked_add(Duration::from_secs(t)));
                            let hidden = first
                                .split(|&c| c == b' ')
                                .take(2)
                                .filter_map(|hex| {
                                    ObjectId::from_hex(self.algo, core::str::from_utf8(hex).ok()?)
                                        .ok()
                                })
                                .any(|id| !id.is_zero() && !reachable.contains(&id));
                            let expired = timestamp.is_some_and(|t| {
                                before.is_some_and(|b| t < b)
                                    || (hidden && unreachable.is_some_and(|b| t < b))
                            });
                            if !expired {
                                keep.extend_from_slice(line);
                            }
                        }
                        if keep.len() == bytes.len() {
                            return Ok(false);
                        }
                        fs.write(&path, &keep)?;
                        Ok(true)
                    };
                    let result = update();
                    let _ = fs.remove_file(&lock);
                    changed |= result?;
                }
            }
        }
        Ok(changed)
    }
}

fn exempt(fs: &StdFs, stem: &str) -> bool {
    ["keep", "promisor", "mtimes"]
        .iter()
        .any(|ext| fs.exists(&alloc::format!("{stem}.{ext}")))
}

fn cutoff_time(now: SystemTime, s: &str) -> Result<Option<SystemTime>> {
    let invalid = || Error::Config(alloc::format!("invalid expiration date: {s}"));
    match s {
        "never" | "false" | "0" => Ok(None),
        "now" | "all" | "true" => Ok(Some(now)),
        _ => {
            let mut parts = s.split(['.', ' ']).filter(|s| !s.is_empty());
            let n = parts
                .next()
                .and_then(|v| v.trim_start_matches('@').parse::<u64>().ok())
                .ok_or_else(invalid)?;
            let Some(unit) = parts.next() else {
                return UNIX_EPOCH
                    .checked_add(Duration::from_secs(n))
                    .map(Some)
                    .ok_or_else(invalid);
            };
            let scale = match unit.trim_end_matches('s') {
                "second" => 1,
                "minute" => 60,
                "hour" => 3600,
                "day" => 86400,
                "week" => 604800,
                "month" => 2592000,
                "year" => 31536000,
                _ => return Err(invalid()),
            };
            if !matches!(parts.next(), None | Some("ago")) || parts.next().is_some() {
                return Err(invalid());
            }
            now.checked_sub(Duration::from_secs(
                n.checked_mul(scale).ok_or_else(invalid)?,
            ))
            .map(Some)
            .ok_or_else(invalid)
        }
    }
}
