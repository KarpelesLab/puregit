//! Repository maintenance. Take the inventory before graph traversal, and
//! publish and verify the new pack before retiring any of the input files.
use super::*;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloc::collections::BTreeMap;

#[derive(Default)]
struct Inventory {
    loose: Vec<ObjectId>,
    packs: Vec<String>,
    ids: BTreeSet<ObjectId>,
    // Exempt packs can have references to otherwise unreachable objects.
    protected: BTreeSet<ObjectId>,
    recent: BTreeSet<ObjectId>,
    times: BTreeMap<ObjectId, u32>,
    cruft: BTreeSet<ObjectId>,
    old_cruft: BTreeSet<String>,
}

fn timestamp(time: SystemTime) -> u32 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(u32::MAX as u64) as u32
}

impl Inventory {
    fn record(&mut self, id: ObjectId, time: SystemTime, cutoff: Option<SystemTime>, cruft: bool) {
        if cutoff.is_some_and(|limit| time > limit) {
            self.recent.insert(id);
        }
        if cruft {
            // A fresh loose copy can have renewed the life of a packed id.
            let t = timestamp(time);
            let slot = self.times.entry(id).or_default();
            *slot = (*slot).max(t);
        }
        self.ids.insert(id);
    }

    fn protected_pack(&self, fs: &StdFs, stem: &str) -> bool {
        ["keep", "promisor"]
            .iter()
            .any(|ext| fs.exists(&format!("{stem}.{ext}")))
            || (!self.old_cruft.contains(stem) && fs.exists(&format!("{stem}.mtimes")))
    }
}

impl Repository {
    fn inventory(&self, cutoff: Option<SystemTime>, cruft: bool) -> Result<Inventory> {
        use std::io::{Read, Seek, SeekFrom};
        let mut inventory = Inventory::default();
        let loose = self.loose_object_ids()?;
        for &id in &loose {
            let time = if cutoff.is_some() || cruft {
                std::fs::metadata(self.loose_path(&id))?.modified()?
            } else {
                UNIX_EPOCH
            };
            inventory.record(id, time, cutoff, cruft);
        }
        inventory.loose = loose;
        let fs = StdFs::new(self.git_path("objects/pack"));
        if fs.exists("") {
            for entry in fs.read_dir("")? {
                let Some(stem) = entry.name.strip_suffix(".idx") else {
                    continue;
                };
                let pack = format!("{stem}.pack");
                if !fs.exists(&pack) {
                    continue;
                }
                let index = fs.read(&entry.name)?;
                let idx = crate::pack::PackIndex::parse(self.algo(), &index)?;
                // Never retire a pack based on an incomplete or mismatched
                // inventory, even when it shadows a loose id.
                let n = self.algo.raw_len();
                let mut file = fs
                    .open_pack_file(&pack)?
                    .ok_or_else(|| Error::Pack("missing pack".into()))?;
                let meta = file.metadata()?;
                let mut header = [0u8; 12];
                file.read_exact(&mut header)?;
                let len = usize::try_from(meta.len())
                    .map_err(|_| Error::Pack("pack too large".into()))?;
                let damaged = || Error::Pack(format!("cannot repack damaged pack or index {stem}"));
                if len < 12 + n
                    || &header[..4] != b"PACK"
                    || u32::from_be_bytes(header[8..12].try_into().unwrap()) as usize != idx.len()
                    || crate::hash::hash_bytes(self.algo, &index[..index.len() - n])
                        != index[index.len() - n..]
                {
                    return Err(damaged());
                }
                file.seek(SeekFrom::End(-(n as i64)))?;
                let mut hash = [0; 32];
                file.read_exact(&mut hash[..n])?;
                let hash = ObjectId::from_bytes(self.algo, &hash[..n])?;
                file.rewind()?;
                if &index[index.len() - 2 * n..index.len() - n] != hash.as_bytes()
                    || crate::pack::checksum_file(&mut file, self.algo, len - n)? != hash
                {
                    return Err(damaged());
                }
                let times = format!("{stem}.mtimes");
                if cruft && fs.exists(&times) {
                    inventory.old_cruft.insert(stem.into());
                }
                if inventory.protected_pack(&fs, stem)
                    || !stem
                        .strip_prefix("pack-")
                        .is_some_and(|s| ObjectId::from_hex(self.algo(), s).is_ok())
                {
                    inventory
                        .protected
                        .extend((0..idx.len()).filter_map(|i| idx.id_at(i)));
                    continue;
                }
                let times = if inventory.old_cruft.contains(stem) {
                    Some(crate::pack::mtimes::parse(
                        &fs.read(&times)?,
                        hash,
                        idx.len(),
                    )?)
                } else {
                    None
                };
                let modified = meta.modified()?;
                for row in 0..idx.len() {
                    let id = idx.id_at(row).ok_or_else(damaged)?;
                    let time = times.as_ref().map_or(modified, |t| {
                        UNIX_EPOCH + Duration::from_secs(t[row] as u64)
                    });
                    inventory.record(id, time, cutoff, cruft);
                }
                inventory.packs.push(stem.into());
            }
        }
        inventory.ids.retain(|id| !inventory.protected.contains(id));
        Ok(inventory)
    }

    /// Combine loose and previously packed objects, including unreachable
    /// objects. A `.keep`, `.promisor` or cruft pack is never retired.
    pub fn repack_all(&mut self, delete: bool) -> Result<usize> {
        let inventory = self.inventory(None, false)?;
        self.consolidate(inventory, delete)
    }

    /// Pack unreachable objects separately. Without an expiration date,
    /// keep all of them, including old objects referenced by newer ones.
    pub fn repack_cruft(&mut self, delete: bool, expire: Option<&str>) -> Result<usize> {
        let cutoff = cutoff_time(SystemTime::now(), expire.unwrap_or("never"))?;
        let mut inventory = self.inventory(cutoff, true)?;
        self.classify(&mut inventory, cutoff, true)?;
        self.consolidate(inventory, delete)
    }

    fn unreachable_from(&self, extra: &BTreeSet<ObjectId>) -> Result<Vec<ObjectId>> {
        let mut roots = self.roots()?;
        roots.extend(self.recent_roots()?);
        roots.extend(extra.iter().copied());
        let report = crate::fsck::check_from(self, &roots)?;
        if let Some(problem) = report.problems.first() {
            return Err(Error::Pack(format!(
                "gc: {} {}",
                problem.message, problem.id
            )));
        }
        Ok(report.dangling)
    }

    fn classify(&self, inv: &mut Inventory, cutoff: Option<SystemTime>, cruft: bool) -> Result<()> {
        let dangling = self.unreachable_from(&inv.protected)?;
        if cutoff.is_some() {
            let mut roots = inv.protected.clone();
            roots.extend(dangling.iter().filter(|id| inv.recent.contains(id)));
            if roots.len() == inv.protected.len() {
                for id in &dangling {
                    inv.ids.remove(id);
                }
            } else {
                // Keep older dependencies of every recent unreachable object.
                for id in self.unreachable_from(&roots)? {
                    inv.ids.remove(&id);
                }
            }
        }
        if cruft {
            for id in dangling {
                if inv.ids.remove(&id) {
                    inv.cruft.insert(id);
                }
            }
        }
        Ok(())
    }

    fn consolidate(&mut self, inventory: Inventory, delete: bool) -> Result<usize> {
        let fs = StdFs::new(self.git_path("objects/pack"));
        let mut keep = BTreeSet::new();
        let total = inventory.ids.len() + inventory.cruft.len();
        for (ids, is_cruft) in [(&inventory.ids, false), (&inventory.cruft, true)] {
            if ids.is_empty() {
                continue;
            }
            let prepared = self.prepare_pack(
                |out| {
                    crate::pack::stream_pack(self.objects(), ids, [], |chunk| {
                        Ok(out.write_all(chunk)?)
                    })?;
                    Ok(())
                },
                false,
            )?;
            let hash = prepared.pack.hash;
            let stem = format!("pack-{hash}");
            if inventory.protected_pack(&fs, &stem) {
                return Err(Error::Pack("new pack is protected".into()));
            }
            prepared.pending.publish(false)?;
            let sidecar = format!("{stem}.mtimes");
            if is_cruft {
                let times =
                    crate::pack::mtimes::encode(hash, ids.iter().map(|id| inventory.times[id]));
                fs.write_object_metadata(&sidecar, &times)?;
                if fs.read(&sidecar)? != times {
                    return Err(Error::Pack("failed to verify new cruft times".into()));
                }
            } else if inventory.old_cruft.contains(&stem) {
                // Every object in the former cruft pack has become reachable.
                fs.remove_file(&sidecar)?;
            }
            if delete {
                let mut file = fs
                    .open_pack_file(&format!("{stem}.pack"))?
                    .ok_or_else(|| Error::Pack("new pack is missing".into()))?;
                let idx = fs.read(&format!("{stem}.idx"))?;
                let (verified, actual, _) =
                    crate::pack::index_pack_file(&mut file, self.algo, false, &|_| {
                        Err(Error::Pack("unexpected thin pack".into()))
                    })?;
                if verified != idx || !actual.iter().eq(ids) {
                    return Err(Error::Pack("failed to verify new pack".into()));
                }
            }
            keep.insert(stem);
        }
        self.reload_odb()?;
        if !delete {
            return Ok(total);
        }
        let retired: BTreeSet<_> = inventory
            .packs
            .iter()
            .filter(|stem| !keep.contains(*stem) && !inventory.protected_pack(&fs, stem))
            .cloned()
            .collect();
        self.refresh_midx(&retired)?;
        for stem in retired {
            if inventory.protected_pack(&fs, &stem) {
                continue;
            }
            for ext in ["idx", "pack", "bitmap", "rev", "mtimes"] {
                let name = alloc::format!("{stem}.{ext}");
                if fs.exists(&name) {
                    fs.remove_file(&name)?;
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
        Ok(total)
    }

    /// Git-style housekeeping with a two-week default grace period. `expire`
    /// overrides gc.pruneExpire, accepting "now", "never" or a relative age.
    /// With `auto`, skip repositories below the configured thresholds.
    pub fn gc(&mut self, auto: bool, expire: Option<&str>) -> Result<usize> {
        self.gc_with_cruft(auto, expire, None)
    }

    /// Override `gc.cruftPacks` for this run. The default is enabled.
    pub fn gc_with_cruft(
        &mut self,
        auto: bool,
        expire: Option<&str>,
        cruft: Option<bool>,
    ) -> Result<usize> {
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
        let logs = LogExpiry::read(&cfg, now)?;
        let dir = StdFs::new(self.common_dir());
        dir.create_new(
            "gc.pid",
            alloc::format!("{} puregit", std::process::id()).as_bytes(),
        )?;
        let result = (|| {
            let cruft = cruft
                .or_else(|| cfg.get_bool("gc", None, "cruftPacks"))
                .unwrap_or(true);
            let mut inventory = self.inventory(cutoff, cruft)?;
            self.classify(&mut inventory, cutoff, cruft)?;
            if logs.default != (None, None) && self.expire_logs(&logs, &[], false)? {
                // Expiring log entries can only remove roots. Previously
                // unreachable objects keep their original retention status.
                self.classify(&mut inventory, cutoff, cruft)?;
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

    /// Apply the configured reflog retention policies to fully qualified
    /// refs in this checkout. An empty selection means all logs, including
    /// other worktrees. Explicit cutoffs override the configuration.
    /// Returns whether any log was (or would be) changed.
    pub fn expire_reflogs(
        &self,
        refs: &[String],
        expire: Option<&str>,
        unreachable: Option<&str>,
        dry_run: bool,
    ) -> Result<bool> {
        let cfg = self.effective_config()?;
        let now = SystemTime::now();
        let mut policy = LogExpiry::read(&cfg, now)?;
        policy.explicit = (
            expire.map(|v| cutoff_time(now, v)).transpose()?,
            unreachable.map(|v| cutoff_time(now, v)).transpose()?,
        );
        self.expire_logs(&policy, refs, dry_run)
    }

    fn expire_logs(&self, policy: &LogExpiry<'_>, refs: &[String], dry_run: bool) -> Result<bool> {
        let mut changed = false;
        let mut tips: Vec<_> = self.refs.list()?.into_values().collect();
        tips.extend(self.worktree_list()?.into_iter().filter_map(|w| w.head));
        let mut heads = None;
        let selected = |name: &str, root: &Path| {
            if !refs.is_empty()
                && (!refs.iter().any(|r| r == name)
                    || (crate::refs::is_per_worktree_ref(name) && root != self.git_dir()))
            {
                return false;
            }
            let (before, unreachable) = policy.for_ref(name);
            before.is_some() || unreachable.is_some()
        };
        let mut keep_lines = |name: &str, bytes: &[u8]| -> Result<Vec<bool>> {
            let mut branch = None;
            let mut keep = Vec::new();
            let (before, unreachable) = policy.for_ref(name);
            for line in bytes.split_inclusive(|&b| b == b'\n') {
                let first = line.split(|&b| b == b'\t').next().unwrap_or_default();
                let timestamp = first
                    .rsplit(|&b| b == b' ')
                    .nth(1)
                    .and_then(|s| core::str::from_utf8(s).ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .and_then(|t| UNIX_EPOCH.checked_add(Duration::from_secs(t)));
                // Only traverse history when the entry is old
                // enough for the unreachable-only policy.
                let mut expired = timestamp.is_some_and(|t| before.is_some_and(|b| t < b));
                if !expired && timestamp.is_some_and(|t| unreachable.is_some_and(|b| t < b)) {
                    let reachable = if name == "HEAD" {
                        heads.get_or_insert_with(|| crate::walk::history_of(self.objects(), &tips))
                    } else {
                        let Ok(tip) = self.refs.resolve(name) else {
                            keep.push(true);
                            continue;
                        };
                        branch
                            .get_or_insert_with(|| crate::walk::history_of(self.objects(), &[tip]))
                    };
                    for hex in first.split(|&c| c == b' ').take(2) {
                        let Ok(id) = ObjectId::from_hex(
                            self.algo,
                            core::str::from_utf8(hex).unwrap_or_default(),
                        ) else {
                            continue;
                        };
                        if !id.is_zero()
                            && !reachable.contains(&id)
                            && matches!(self.objects().read(&id)?, (ObjectType::Commit, _))
                        {
                            expired = true;
                            break;
                        }
                    }
                }
                keep.push(!expired);
            }

            Ok(keep)
        };
        for root in self.git_dirs()? {
            let fs = StdFs::new(&root);
            if self.refs().is_reftable() {
                let store = RefStore::new(fs.clone(), self.algo);
                for (name, bytes) in store.table_logs()? {
                    if !selected(&name, &root) {
                        continue;
                    }
                    let keep = keep_lines(&name, &bytes)?;
                    if keep.iter().all(|&v| v) {
                        continue;
                    }
                    changed = true;
                    if !dry_run {
                        let entries: Vec<_> = bytes
                            .split_inclusive(|&b| b == b'\n')
                            .zip(keep)
                            .map(|(l, k)| k.then_some(l))
                            .collect();
                        store.edit_table_log(&name, &bytes, &entries, None)?;
                    }
                }
                continue;
            }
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
                    if !selected(name, &root) {
                        continue;
                    }
                    let lock = alloc::format!("{name}.lock");
                    if fs.create_new(&lock, b"").is_err() {
                        continue;
                    }
                    let mut update = || -> Result<bool> {
                        let bytes = fs.read(&path)?;
                        let keep = keep_lines(name, &bytes)?;
                        if keep.iter().all(|&v| v) {
                            return Ok(false);
                        }
                        if !dry_run {
                            let mut kept = Vec::with_capacity(bytes.len());
                            for (line, retain) in bytes.split_inclusive(|&b| b == b'\n').zip(keep) {
                                if retain {
                                    kept.extend_from_slice(line);
                                }
                            }
                            fs.write(&path, &kept)?;
                        }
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

type Expiration = (Option<SystemTime>, Option<SystemTime>);

struct LogExpiry<'a> {
    default: Expiration,
    explicit: (Option<Option<SystemTime>>, Option<Option<SystemTime>>),
    overrides: Vec<(&'a str, Expiration)>,
}

impl<'a> LogExpiry<'a> {
    // Validate all policies before rewriting even the first log. The first
    // matching glob takes precedence, and missing fields inherit the defaults.
    fn read(cfg: &'a Config, now: SystemTime) -> Result<Self> {
        let get = |sub, key| {
            cfg.get("gc", sub, key)
                .map(|s| cutoff_time(now, s))
                .transpose()
        };
        let default = (
            get(None, "reflogExpire")?.unwrap_or(cutoff_time(now, "90.days.ago")?),
            get(None, "reflogExpireUnreachable")?.unwrap_or(cutoff_time(now, "30.days.ago")?),
        );
        let mut overrides = Vec::new();
        for pattern in cfg.subsections("gc") {
            let all = get(Some(pattern), "reflogExpire")?;
            let lost = get(Some(pattern), "reflogExpireUnreachable")?;
            if all.is_some() || lost.is_some() {
                overrides.push((
                    pattern,
                    (all.unwrap_or(default.0), lost.unwrap_or(default.1)),
                ));
            }
        }
        Ok(Self {
            default,
            overrides,
            explicit: (None, None),
        })
    }

    fn for_ref(&self, name: &str) -> Expiration {
        let (all, lost) = self.configured(name);
        (
            self.explicit.0.unwrap_or(all),
            self.explicit.1.unwrap_or(lost),
        )
    }

    fn configured(&self, name: &str) -> Expiration {
        for (pattern, policy) in &self.overrides {
            if crate::ignore::glob_seg(pattern.as_bytes(), name.as_bytes(), false) {
                return *policy;
            }
        }
        if name == "refs/stash" {
            (None, None)
        } else {
            self.default
        }
    }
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
