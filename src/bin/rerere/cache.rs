//! rr-cache is shared between worktrees. MERGE_RR and its lock belong
//! to the current worktree. Keep pathnames as bytes throughout.
use super::*;

const STATE: &[u8] = b"MERGE_RR";
const LOCK: &[u8] = b"MERGE_RR.lock";

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) struct Key {
    pub id: ObjectId,
    pub variant: u32,
}

impl Key {
    fn parse(algo: HashAlgo, raw: &[u8]) -> Option<Self> {
        let raw = std::str::from_utf8(raw).ok()?;
        let (hex, variant) = match raw.split_once('.') {
            Some((hex, number)) => (hex, number.parse().ok()?),
            None => (raw, 0),
        };
        let id = ObjectId::from_hex(algo, hex).ok()?;
        Some(Self { id, variant })
    }

    fn suffix(self) -> String {
        match self.variant {
            0 => String::new(),
            n => format!(".{n}"),
        }
    }

    pub fn file(self, kind: &str) -> Vec<u8> {
        format!("{}/{kind}{}", self.id, self.suffix()).into_bytes()
    }

    pub fn remove(self, dir: &WorkDir) -> CmdResult {
        for file in ["thisimage", "postimage", "preimage"] {
            dir.remove_file(&self.file(file))?;
        }
        dir.remove_empty_dir(self.id.to_hex().as_bytes())?;
        Ok(())
    }
}

pub(super) type Pending = BTreeMap<Vec<u8>, Key>;

pub(super) struct Cache<'a> {
    pub repo: &'a Repository,
    pub dir: WorkDir,
    pub admin: WorkDir,
    pub auto: bool,
}

impl<'a> Cache<'a> {
    pub fn open(repo: &'a Repository, auto: Option<bool>) -> Result<Option<Self>, Fail> {
        let config = StatusConfig(repo.effective_config()?);
        let common = WorkDir::open(repo.common_dir())?;
        let exists = common.kind(b"rr-cache")? == Some(FileType::Directory);
        if !config.bool("rerere", "enabled")?.unwrap_or(exists) {
            return Ok(None);
        }
        if !exists {
            common.create_dir_all(b"rr-cache")?;
        }
        Ok(Some(Self {
            repo,
            dir: common.subdir(b"rr-cache")?,
            admin: WorkDir::open(repo.git_dir())?,
            auto: auto
                .or(config.bool("rerere", "autoUpdate")?)
                .unwrap_or(false),
        }))
    }

    pub fn pending(&self) -> Result<Pending, Fail> {
        let mut pending = Pending::new();
        let raw = self.admin.read_file(STATE)?.unwrap_or_default();
        for record in raw.split_inclusive(|&c| c == 0) {
            let invalid = "corrupt MERGE_RR";
            let fields = record.strip_suffix(b"\0").ok_or(invalid)?;
            let tab = fields.iter().position(|&c| c == b'\t').ok_or(invalid)?;
            let key = Key::parse(self.repo.algo(), &fields[..tab]).ok_or(invalid)?;
            let path = &fields[tab + 1..];
            if !puregit::index::is_safe_index_path(path)
                || pending.insert(path.to_vec(), key).is_some()
            {
                return Err(invalid.into());
            }
        }
        Ok(pending)
    }

    pub fn edit(&self, clear: bool, action: impl FnOnce(&mut Pending) -> CmdResult) -> CmdResult {
        let mut file = self.admin.create_new(LOCK, b"", false)?;
        let result = (|| {
            let mut pending = self.pending()?;
            action(&mut pending)?;
            if clear {
                self.admin.remove_file(STATE)?;
            } else {
                for (path, key) in pending {
                    write!(file, "{}{}\t", key.id, key.suffix())?;
                    file.write_all(&path)?;
                    file.write_all(&[0])?;
                }
            }
            Ok(())
        })();
        drop(file);
        if !clear && result.is_ok() {
            if let Err(err) = self.admin.rename(LOCK, STATE) {
                let _ = self.admin.remove_file(LOCK);
                return Err(err.into());
            }
        } else {
            self.admin.remove_file(LOCK)?;
        }
        result
    }

    pub fn variants(&self, id: ObjectId) -> Result<BTreeSet<u32>, Fail> {
        let mut variants = BTreeSet::new();
        for (name, kind) in self.dir.list_dir(id.to_hex().as_bytes())? {
            if kind != FileType::File {
                continue;
            }
            let name = lossy(&name);
            if let Some(suffix) = name
                .strip_prefix("preimage")
                .or_else(|| name.strip_prefix("postimage"))
            {
                if suffix.is_empty() {
                    variants.insert(0);
                } else if let Some(n) = suffix.strip_prefix('.').and_then(|n| n.parse::<u32>().ok())
                    && suffix == format!(".{n}")
                    && n > 0
                {
                    variants.insert(n);
                }
            }
        }
        Ok(variants)
    }

    pub fn clear(&self) -> CmdResult {
        self.edit(true, |pending| {
            for key in pending.values() {
                if self.dir.kind(&key.file("postimage"))?.is_none() {
                    key.remove(&self.dir)?;
                }
            }
            Ok(())
        })
    }

    pub fn gc(&self) -> CmdResult {
        let cfg = self.repo.effective_config()?;
        let age = |name, days| -> Result<_, Fail> {
            let n = match cfg.get("gc", None, name) {
                Some(s) => s
                    .parse::<u64>()
                    .map_err(|_| format!("bad numeric config value '{s}' for 'gc.{name}'"))?,
                None => days,
            };
            Ok(std::time::Duration::from_secs(n.saturating_mul(86400)))
        };
        let resolved = age("rerereResolved", 60)?;
        let unresolved = age("rerereUnresolved", 15)?;
        let now = std::time::SystemTime::now();
        for (name, kind) in self.dir.list_root()? {
            if kind != FileType::Directory {
                continue;
            }
            let Ok(id) = ObjectId::from_hex(self.repo.algo(), &lossy(&name)) else {
                continue;
            };
            if id.to_hex().as_bytes() != name {
                continue;
            }
            for variant in self.variants(id)? {
                let key = Key { id, variant };
                let (meta, limit) =
                    if let Some(meta) = self.dir.file_metadata(&key.file("postimage"))? {
                        (meta, resolved)
                    } else if let Some(meta) = self.dir.file_metadata(&key.file("preimage"))? {
                        (meta, unresolved)
                    } else {
                        continue;
                    };
                if now
                    .duration_since(meta.modified()?)
                    .is_ok_and(|age| age.as_secs() > limit.as_secs())
                {
                    key.remove(&self.dir)?;
                }
            }
        }
        Ok(())
    }
}
