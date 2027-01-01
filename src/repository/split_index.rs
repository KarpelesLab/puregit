//! Keep the shared base immutable and publish the small primary index last.
use super::*;
use crate::worktree_fs::WorkDir;
use alloc::vec::Vec;
use std::io::Read;

pub(crate) fn read_shared(dir: &WorkDir, id: ObjectId) -> Result<Vec<u8>> {
    let name = alloc::format!("sharedindex.{id}");
    let mut file = dir
        .open_file(name.as_bytes())
        .map_err(|e| Error::Io(alloc::format!("cannot open {name}: {e}")))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // Git may expire old shared indexes. Keep an active base fresh,
    // even when it is only referenced by another GIT_INDEX_FILE.
    let _ = file.set_modified(std::time::SystemTime::now());
    Ok(bytes)
}

impl Repository {
    pub(super) fn index_bytes(&self, index: &Index, split: Option<bool>) -> Result<Vec<u8>> {
        let config = self.effective_config()?;
        let enabled = split
            .or_else(|| config.get_bool("core", None, "splitIndex"))
            .unwrap_or_else(|| index.shared_id().is_some());
        if !enabled {
            return Ok(index.serialize());
        }
        if index.is_sparse() {
            return Err(Error::Unsupported(
                "cannot combine sparse and split index".into(),
            ));
        }
        let dir = WorkDir::open(self.git_dir())?;
        let max = config
            .get("splitIndex", None, "maxPercentChange")
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&n| n <= 100)
            .unwrap_or(20);
        if split != Some(true)
            && let Some(id) = index.shared_id()
        {
            let bytes = read_shared(&dir, id)?;
            if let Some(delta) = index.split_delta(id, &bytes, max)? {
                return Ok(delta);
            }
        }
        let bytes = index.serialize();
        let id = ObjectId::from_bytes(self.algo(), &bytes[bytes.len() - self.algo().raw_len()..])?;
        let link = index.shared_link(id)?;
        let name = alloc::format!("sharedindex.{id}");
        if dir.kind(name.as_bytes())?.is_none() {
            dir.write_atomic(name.as_bytes(), &bytes, 0o666)?;
        } else if read_shared(&dir, id)? != bytes {
            return Err(Error::Parse(
                "existing shared index has different contents".into(),
            ));
        }
        Ok(link)
    }
}
