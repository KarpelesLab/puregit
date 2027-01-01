//! Git fsmonitor protocol v2 for read-only status reports. Query before
//! inspecting the worktree so edits racing a scan are in the next interval.
use super::*;
use crate::hash::hash_bytes;
use crate::index::{FsMonitor, Index};
use crate::worktree_fs::WorkDir;
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

const FILE: &[u8] = b"puregit-fsmonitor";
const LIMIT: usize = 16 << 20;

/// An explicitly selected Git v2 file monitor. The caller supplies a stable
/// identity for the monitor and its configuration, and a callback which
/// accepts the previous token and returns the raw NUL-delimited response.
/// Returning `None` requests an ordinary scan.
pub struct Monitor<'a> {
    /// Changing this value discards puregit's previous token.
    pub identity: &'a [u8],
    /// Run the hook with arguments `2` and the supplied token.
    pub query: &'a dyn Fn(&[u8]) -> Option<Vec<u8>>,
}

pub(super) struct State {
    git: WorkDir,
    key: Vec<u8>,
    token: Vec<u8>,
    dirty: Vec<bool>,
}

fn load(git: &WorkDir, key: &[u8], index: &Index) -> Option<FsMonitor> {
    let mut bytes = Vec::new();
    git.open_file(FILE)
        .ok()?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > LIMIT {
        return None;
    }
    let (data, check) = bytes.split_at(bytes.len().checked_sub(index.algo.raw_len())?);
    let payload = data.strip_prefix(key)?;
    if hash_bytes(index.algo, data) != check {
        return None;
    }
    FsMonitor::decode(payload, index.entries.len())
}

impl State {
    pub(super) fn start(repo: &Repository, index: &Index, monitor: &Monitor<'_>) -> Option<Self> {
        // Dirty positions refer to disk order. Do not use them across index
        // expansion, unmerged stages or a case-insensitive path mapping.
        if index.shared_id().is_some()
            || index.is_sparse()
            || index.entries.iter().any(|e| e.stage != 0)
            || !index.entries.is_sorted_by(|a, b| a.path < b.path)
            || repo
                .effective_config()
                .ok()?
                .get_bool("core", None, "ignorecase")
                == Some(true)
        {
            return None;
        }
        let git = WorkDir::open(repo.git_dir()).ok()?;
        let root = crate::discovery::real_path(repo.work_tree()?).ok()?;
        let key = hash_bytes(
            index.algo,
            &[
                b"PGFM\x01".as_slice(),
                index.source_checksum?.as_bytes(),
                root.as_os_str().as_encoded_bytes(),
                b"\0",
                monitor.identity,
            ]
            .concat(),
        );
        let old = load(&git, &key, index).or_else(|| index.fsmonitor());
        let initial = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos()
            .to_string();
        let prior = old
            .as_ref()
            .map_or(initial.as_bytes(), |s| s.token.as_slice());
        let reply = (monitor.query)(prior)?;
        if reply.len() > LIMIT || !reply.ends_with(&[0]) {
            return None;
        }
        let mut fields = reply[..reply.len() - 1].split(|b| *b == 0);
        let token = fields.next()?;
        if token.is_empty() || token.len() > 4096 {
            return None;
        }
        let mut dirty = vec![old.is_none(); index.entries.len()];
        if let Some(old) = old {
            for pos in old.dirty {
                dirty[pos] = true;
            }
            for path in fields {
                if path == b"/" {
                    dirty.fill(true);
                    break;
                }
                let path = path.strip_suffix(b"/").unwrap_or(path);
                if !crate::index::is_safe_index_path(path) {
                    return None;
                }
                // A file may have replaced a directory or vice versa.
                let start = index
                    .entries
                    .partition_point(|entry| entry.path.as_slice() < path);
                if index
                    .entries
                    .get(start)
                    .is_some_and(|entry| entry.path == path)
                {
                    dirty[start] = true;
                }
                let prefix = [path, b"/"].concat();
                let start = index.entries.partition_point(|entry| entry.path < prefix);
                let len =
                    index.entries[start..].partition_point(|entry| entry.path.starts_with(&prefix));
                dirty[start..start + len].fill(true);
                for (at, _) in path.iter().enumerate().filter(|(_, b)| **b == b'/') {
                    if let Ok(pos) = index
                        .entries
                        .binary_search_by(|e| e.path.as_slice().cmp(&path[..at]))
                    {
                        dirty[pos] = true;
                    }
                }
            }
        }
        Some(Self {
            git,
            key,
            token: token.to_vec(),
            dirty,
        })
    }

    pub(super) fn unchanged(&self, i: usize) -> bool {
        !self.dirty[i]
    }

    pub(super) fn clean(&mut self, i: usize) {
        self.dirty[i] = false;
    }

    pub(super) fn save(self, index: &Index) {
        if !super::cache::optional_locks() {
            return;
        }
        let dirty = self
            .dirty
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.then_some(i))
            .collect();
        let state = FsMonitor {
            token: self.token,
            dirty,
        };
        if let Ok(payload) = state.encode(index.entries.len()) {
            let mut bytes = self.key;
            bytes.extend(payload);
            bytes.extend(hash_bytes(index.algo, &bytes));
            if bytes.len() <= LIMIT {
                let _ = self.git.write_atomic(FILE, &bytes, 0o600);
            }
        }
    }
}
