//! A monolithic multi-pack-index or a chain of immutable layers. Publish a
//! new manifest only once all files it names have been written.
use super::*;
use crate::multi_pack_index::{MultiPackIndex, write_layer};
use crate::pack::PackIndex;
use std::collections::{BTreeMap, BTreeSet};

const SINGLE: &str = "multi-pack-index";
const CHAIN: &str = "multi-pack-index.d/multi-pack-index-chain";
const LOCK: &str = "multi-pack-index.lock";
const CHAIN_LOCK: &str = "multi-pack-index.d/multi-pack-index-chain.lock";

fn layer_name(hash: &ObjectId) -> String {
    format!("multi-pack-index.d/multi-pack-index-{hash}.midx")
}

#[derive(Default)]
struct Chain {
    hashes: Vec<ObjectId>,
    layers: Vec<MultiPackIndex>,
    packs: BTreeSet<String>,
}

impl Chain {
    fn load(fs: &impl Vfs, algo: HashAlgo) -> Result<Self> {
        let mut chain = Self::default();
        if fs.exists(SINGLE) {
            chain.add(algo, &fs.read(SINGLE)?, None)?;
        } else if fs.exists(CHAIN) {
            let bytes = fs.read(CHAIN)?;
            let lines = core::str::from_utf8(&bytes)
                .map_err(|_| Error::Pack("midx: invalid chain file".into()))?;
            let mut seen = BTreeSet::new();
            for line in lines.lines() {
                let hash = ObjectId::from_hex(algo, line)?;
                if !seen.insert(hash) {
                    return Err(Error::Pack("midx: repeated layer".into()));
                }
                chain.add(algo, &fs.read(&layer_name(&hash))?, Some(hash))?;
            }
            if chain.layers.is_empty() {
                return Err(Error::Pack("midx: empty chain".into()));
            }
        }
        Ok(chain)
    }

    fn add(&mut self, algo: HashAlgo, data: &[u8], expected: Option<ObjectId>) -> Result<()> {
        let layer = MultiPackIndex::parse(algo, data)?;
        let hash = ObjectId::from_bytes(algo, &data[data.len() - algo.raw_len()..])?;
        if expected.is_some_and(|h| h != hash) {
            return Err(Error::Pack("midx: chain checksum mismatch".into()));
        }
        for name in layer.pack_names() {
            if !self.packs.insert(name.clone()) {
                return Err(Error::Pack("midx: repeated pack".into()));
            }
        }
        self.layers.push(layer);
        self.hashes.push(hash);
        Ok(())
    }
}

fn read_index(fs: &StdFs, algo: HashAlgo, name: &str) -> Result<PackIndex> {
    let data = fs.read(name)?;
    let idx = PackIndex::parse(algo, &data)?;
    let n = data.len() - algo.raw_len();
    if crate::hash::hash_bytes(algo, &data[..n]) != data[n..] {
        return Err(Error::Pack(format!("midx: corrupt index {name}")));
    }
    Ok(idx)
}

/// Optional lookup accelerator. Indexes can be missing, stale or in the
/// process of being replaced. The individual pack indexes remain definitive.
pub(crate) struct Lookup {
    layers: Vec<MultiPackIndex>,
    slots: BTreeMap<String, usize>,
}

impl Lookup {
    pub(crate) fn open(fs: &impl Vfs, algo: HashAlgo, names: Vec<String>) -> Option<Self> {
        if names.len() < 2 {
            return None;
        }
        let chain = Chain::load(&fs.open_relative("pack").ok()?, algo).ok()?;
        if chain.layers.is_empty() {
            return None;
        }
        let slots = names
            .into_iter()
            .enumerate()
            .map(|(i, name)| (name, i))
            .collect();
        Some(Self {
            layers: chain.layers,
            slots,
        })
    }

    pub(crate) fn slot(&self, id: &ObjectId) -> Option<usize> {
        let (name, _) = self.layers.iter().find_map(|layer| layer.find(id))?;
        self.slots.get(name).copied()
    }
}

impl Repository {
    /// Read the active MIDX, oldest layer first. An absent index has no layers.
    pub fn multi_pack_indexes(&self) -> Result<Vec<MultiPackIndex>> {
        Ok(Chain::load(&StdFs::new(self.git_path("objects/pack")), self.algo())?.layers)
    }

    /// Check every MIDX record against the corresponding pack index. Returns
    /// the number of indexed objects and packs.
    pub fn verify_multi_pack_index(&self) -> Result<(usize, usize)> {
        let fs = StdFs::new(self.git_path("objects/pack"));
        let chain = Chain::load(&fs, self.algo())?;
        let mut count = 0;
        for (i, layer) in chain.layers.iter().enumerate() {
            let mut packs = BTreeMap::new();
            for name in layer.pack_names() {
                let stem = name.strip_suffix(".idx").unwrap();
                if !fs.exists(&format!("{stem}.pack")) {
                    return Err(Error::Pack(format!("midx: missing pack {stem}")));
                }
                let idx = read_index(&fs, self.algo(), name)?;
                for row in 0..idx.len() {
                    let id = idx.id_at(row).unwrap();
                    if !chain.layers[..=i].iter().any(|m| m.find(&id).is_some()) {
                        return Err(Error::Pack(format!("midx: missing object {id}")));
                    }
                }
                packs.insert(name.as_str(), idx);
            }
            for row in 0..layer.len() {
                let (id, name, offset) = layer.entry(row).unwrap();
                if packs[name].offset_of(&id).map(|v| v as u64) != Some(offset)
                    || chain.layers[..i].iter().any(|m| m.find(&id).is_some())
                {
                    return Err(Error::Pack(format!(
                        "midx: incorrect entry for {id} in {name}"
                    )));
                }
            }
            count += layer.len();
        }
        Ok((count, chain.packs.len()))
    }

    /// Write one multi-pack-index covering every local non-cruft pack.
    pub fn write_multi_pack_index(&self) -> Result<usize> {
        self.update_midx(false, false, &BTreeSet::new())
    }

    /// Append one incremental layer covering only new packs. A monolithic
    /// index, if present, becomes the immutable first layer.
    pub fn write_incremental_multi_pack_index(&self) -> Result<usize> {
        self.update_midx(true, true, &BTreeSet::new())
    }

    /// Refresh an existing index before retiring any of its input packs.
    pub(super) fn refresh_midx(&self, retired: &BTreeSet<String>) -> Result<()> {
        let dir = StdFs::new(self.git_path("objects/pack"));
        let split = dir.exists(CHAIN) && !dir.exists(SINGLE);
        if split || dir.exists(SINGLE) {
            self.update_midx(split, split && retired.is_empty(), retired)?;
        }
        Ok(())
    }

    fn update_midx(&self, split: bool, append: bool, retired: &BTreeSet<String>) -> Result<usize> {
        let dir = StdFs::new(self.git_path("objects/pack"));
        dir.create_new(LOCK, b"")?;
        let result = (|| {
            if split || dir.exists(CHAIN) {
                dir.create_new(CHAIN_LOCK, b"")?;
            } else {
                return self.build_midx(&dir, split, append, retired);
            }
            let result = self.build_midx(&dir, split, append, retired);
            let _ = dir.remove_file(CHAIN_LOCK);
            result
        })();
        let _ = dir.remove_file(LOCK);
        result
    }

    fn build_midx(
        &self,
        fs: &StdFs,
        split: bool,
        append: bool,
        retired: &BTreeSet<String>,
    ) -> Result<usize> {
        let algo = self.algo();
        let mut chain = if append {
            Chain::load(fs, algo)?
        } else {
            Chain::default()
        };
        let mut inputs = Vec::new();
        for item in fs.read_dir("")? {
            let Some(stem) = item.name.strip_suffix(".idx") else {
                continue;
            };
            if retired.contains(stem)
                || chain.packs.contains(&item.name)
                || !fs.exists(&format!("{stem}.pack"))
                || fs.exists(&format!("{stem}.mtimes"))
            {
                continue;
            }
            let index = read_index(fs, algo, &item.name)?;
            inputs.push((item.name, index));
        }
        let total = chain.packs.len() + inputs.len();
        if total == 0 {
            if fs.exists(SINGLE) {
                fs.remove_file(SINGLE)?;
            }
            if fs.exists(CHAIN) {
                fs.remove_file(CHAIN)?;
            }
            return Ok(0);
        }
        if split
            && let Some(hash) = chain.hashes.first()
            && fs.exists(SINGLE)
        {
            fs.write_object_metadata(&layer_name(hash), &fs.read(SINGLE)?)?;
        }
        if !inputs.is_empty() {
            let packs = inputs
                .iter()
                .map(|(name, idx)| (name.clone(), idx))
                .collect::<Vec<_>>();
            let bytes = write_layer(algo, &packs, &chain.layers)?;
            if split {
                let hash = ObjectId::from_bytes(algo, &bytes[bytes.len() - algo.raw_len()..])?;
                fs.write_object_metadata(&layer_name(&hash), &bytes)?;
                chain.hashes.push(hash);
            } else {
                fs.write_object_metadata(SINGLE, &bytes)?;
            }
        }
        if split {
            let mut manifest = String::new();
            for hash in &chain.hashes {
                manifest.push_str(&hash.to_hex());
                manifest.push('\n');
            }
            fs.write_object_metadata(CHAIN, manifest.as_bytes())?;
            if fs.exists(SINGLE) {
                fs.remove_file(SINGLE)?;
            }
        } else if fs.exists(CHAIN) {
            fs.remove_file(CHAIN)?;
        }
        Ok(total)
    }
}
