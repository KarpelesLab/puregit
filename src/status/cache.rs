//! Optional, worktree-local directory listings for reporting status.
//! Cache raw names before applying ignore rules. A cached directory is still
//! opened through its parent, and its children are checked independently.
use super::*;
use crate::hash::hash_bytes;
use crate::worktree_fs::WorkDir;
use std::io::Read;
use toctou::oscall::fs::FileType;

const FILE: &[u8] = b"puregit-untracked";
const MAGIC: &[u8] = b"PGUC\x01";
const LIMIT: usize = 16 << 20;

type Listing = Vec<(Vec<u8>, FileType)>;
type Stamp = [i64; 6];

#[cfg(unix)]
fn stamp(dir: &toctou::Dir) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let handle = toctou::oscall::io::duplicate(dir).ok()?;
    let m = crate::worktree_fs::to_std_file(handle).metadata().ok()?;
    Some([
        m.dev() as i64,
        m.ino() as i64,
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ])
}

#[cfg(not(unix))]
fn stamp(_: &toctou::Dir) -> Option<Stamp> {
    None
}

struct Record {
    stamp: Stamp,
    entries: Listing,
}

pub(super) struct Cache {
    git: WorkDir,
    id: ObjectId,
    records: BTreeMap<Vec<u8>, Record>,
    changed: bool,
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (chunk, rest) = data.split_at_checked(n)?;
    *data = rest;
    Some(chunk)
}

fn name<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = data.iter().position(|b| *b == 0)?;
    Some(&take(data, len + 1)?[..len])
}

impl Cache {
    pub(super) fn open(repo: &Repository, id: Option<ObjectId>) -> Option<Self> {
        if !cfg!(unix) {
            return None;
        }
        let id = id?;
        let git = WorkDir::open(repo.git_dir()).ok()?;
        let records = Self::load(&git, id).unwrap_or_default();
        Some(Self {
            git,
            id,
            records,
            changed: false,
        })
    }

    fn load(git: &WorkDir, id: ObjectId) -> Option<BTreeMap<Vec<u8>, Record>> {
        let file = git.open_file(FILE).ok()?;
        let written = file
            .metadata()
            .ok()?
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > LIMIT {
            return None;
        }
        let (body, checksum) = bytes.split_at(bytes.len().checked_sub(id.algo().raw_len())?);
        let mut data = body.strip_prefix(MAGIC)?.strip_prefix(id.as_bytes())?;
        if hash_bytes(id.algo(), body) != checksum {
            return None;
        }
        let mut records = BTreeMap::new();
        let mut count = 0usize;
        while !data.is_empty() {
            let path = name(&mut data)?;
            let mut stamp = [0i64; 6];
            for n in &mut stamp {
                *n = i64::from_be_bytes(take(&mut data, 8)?.try_into().ok()?);
            }
            let mut entries = Listing::new();
            loop {
                let ty = match take(&mut data, 1)?[0] {
                    0 => break,
                    1 => FileType::Directory,
                    2 => FileType::File,
                    3 => FileType::Symlink,
                    _ => return None,
                };
                let name = name(&mut data)?;
                count += 1;
                if count > 500_000
                    || matches!(name, b"" | b"." | b".." | b".git")
                    || name.contains(&b'/')
                {
                    return None;
                }
                entries.push((name.to_vec(), ty));
            }
            // Same timestamp as the cache write can conceal another edit.
            let safe = |s, ns| {
                s < written.as_secs() as i64
                    || (s == written.as_secs() as i64
                        && ns > 0
                        && ns < i64::from(written.subsec_nanos()))
            };
            if safe(stamp[2], stamp[3]) && safe(stamp[4], stamp[5]) {
                records.insert(path.to_vec(), Record { stamp, entries });
            }
        }
        Some(records)
    }

    pub(super) fn save(&self) {
        if !self.changed || !optional_locks() {
            return;
        }
        let mut data = [MAGIC, self.id.as_bytes()].concat();
        for (path, record) in &self.records {
            data.extend(path);
            data.push(0);
            for n in record.stamp {
                data.extend(n.to_be_bytes());
            }
            for (name, ty) in &record.entries {
                data.push(match ty {
                    FileType::Directory => 1,
                    FileType::File => 2,
                    FileType::Symlink => 3,
                    _ => return,
                });
                data.extend(name);
                data.push(0);
                if data.len() > LIMIT {
                    return;
                }
            }
            data.push(0);
            if data.len() > LIMIT {
                return;
            }
        }
        data.extend(hash_bytes(self.id.algo(), &data));
        let _ = self.git.write_atomic(FILE, &data, 0o600);
    }
}

/// Re-read a directory if the index, identity or either timestamp changed.
/// Skip tracked files here, since they are compared directly from the index.
pub(super) fn entries(
    dir: &toctou::Dir,
    path: &[u8],
    tracked: Option<&BTreeSet<Vec<u8>>>,
    cache: &mut Option<Cache>,
) -> Result<Listing> {
    let before = cache.as_ref().and_then(|_| stamp(dir));
    if let Some(record) = cache.as_ref().and_then(|c| c.records.get(path))
        && Some(record.stamp) == before
    {
        return Ok(record.entries.clone());
    }
    let mut entries = Vec::new();
    let mut prefix = path.to_vec();
    if !prefix.is_empty() {
        prefix.push(b'/');
    }
    let base = prefix.len();
    let mut list = dir.list().map_err(crate::worktree_fs::fs_err)?;
    let mut complete = true;
    while let Some(entry) = list
        .next()
        .map_err(|e| crate::worktree_fs::fs_err(e.into()))?
    {
        let name = entry.name();
        if name == b".git" {
            continue;
        }
        let ty = match entry.file_type() {
            Some(t) if t != FileType::Unknown => t,
            _ => match dir.symlink_metadata(name) {
                Ok(m) => m.file_type(),
                Err(_) => {
                    complete = false;
                    continue;
                }
            },
        };
        if ty != FileType::Directory {
            if !matches!(ty, FileType::Symlink | FileType::File) {
                continue;
            }
            let Some(tracked) = tracked else {
                continue;
            };
            prefix.truncate(base);
            prefix.extend(name);
            if tracked.contains(&prefix) {
                continue;
            }
        }
        entries.push((name.to_vec(), ty));
    }
    if let (Some(cache), Some(before)) = (cache, before)
        && complete
        && stamp(dir) == Some(before)
    {
        cache.records.insert(
            path.to_vec(),
            Record {
                stamp: before,
                entries: entries.clone(),
            },
        );
        cache.changed = true;
    }
    Ok(entries)
}

pub(super) fn optional_locks() -> bool {
    !std::env::var("GIT_OPTIONAL_LOCKS").is_ok_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}
