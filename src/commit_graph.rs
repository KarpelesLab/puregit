//! The commit-graph file (`objects/info/commit-graph`).
//!
//! A commit-graph is a cache of commit metadata — each commit's root tree, its
//! parents (by position, not id), its committer date, and a **generation
//! number** — laid out for O(1) lookup so history queries (`log`, `merge-base`,
//! ancestry) avoid inflating every commit object. This module writes and reads
//! git's v1 format, so a graph puregit writes is verifiable by real git
//! (`git commit-graph verify`) and vice versa.
//!
//! Layout: an 8-byte header, a chunk lookup table, then the `OIDF` (256-entry
//! fanout), `OIDL` (sorted ids), `CDAT` (per-commit data) and — when an octopus
//! merge (more than two parents) is present — `EDGE` (the extra parents)
//! chunks, closed by a hash-checksum trailer. The optional generation data
//! chunks store corrected committer dates, including 64-bit overflow offsets.
//! Split graphs address parents in the concatenation of all layers.

mod bloom;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use bloom::Filters;

use crate::error::{Error, Result};
use crate::object::{Commit, ObjectType};
use crate::odb::ObjectDatabase;
use crate::oid::{HashAlgo, ObjectId};

const SIGNATURE: &[u8; 4] = b"CGPH";
const CHUNK_OIDF: u32 = 0x4f49_4446; // "OIDF"
const CHUNK_OIDL: u32 = 0x4f49_444c; // "OIDL"
const CHUNK_CDAT: u32 = 0x4344_4154; // "CDAT"
const CHUNK_GDA2: u32 = u32::from_be_bytes(*b"GDA2");
const CHUNK_GDO2: u32 = u32::from_be_bytes(*b"GDO2");
const CHUNK_BIDX: u32 = u32::from_be_bytes(*b"BIDX");
const CHUNK_BDAT: u32 = u32::from_be_bytes(*b"BDAT");
const CHUNK_BASE: u32 = u32::from_be_bytes(*b"BASE");
const CHUNK_EDGE: u32 = 0x4544_4745; // "EDGE"

/// A parent slot with no parent (`GRAPH_PARENT_NONE`).
const PARENT_NONE: u32 = 0x7000_0000;

/// In the second parent slot: "the rest are in `EDGE`, starting at the index
/// in the low bits". In an `EDGE` word: "this is the last parent".
const EDGE_LAST: u32 = 0x8000_0000;

/// Serializes a commit-graph for the given `commits` (which must be a
/// parent-closed set — every parent of an included commit must also be
/// included). Returns the file bytes, ready to write to
/// `objects/info/commit-graph`.
pub fn write_commit_graph<D: ObjectDatabase>(odb: &D, commits: &[ObjectId]) -> Result<Vec<u8>> {
    let mut records = BTreeMap::new();
    for &id in commits {
        let (ty, payload) = odb.read(&id)?;
        if ty != ObjectType::Commit {
            return Err(Error::Pack("commit-graph: non-commit id supplied".into()));
        }
        records.insert(id, Record::from(Commit::parse(odb.algo(), &payload)?));
    }
    write_layer(odb, records, None, true, None)
}

/// Only keep graph metadata during construction, even for large messages.
pub(crate) struct Record {
    tree: ObjectId,
    parents: Vec<ObjectId>,
    time: u64,
}

impl From<Commit> for Record {
    fn from(c: Commit) -> Self {
        Self {
            tree: c.tree,
            parents: c.parents,
            time: c.committer.time.max(0) as u64,
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Generation {
    level: u32,
    corrected: u64,
}

// An explicit DFS avoids both recursion on long chains and repeated scans
// over object-id order. Each edge is visited at most twice.
fn generations(
    rows: &[Record],
    parents: &[Vec<u32>],
    base: Option<&CommitGraph>,
) -> Result<Vec<Generation>> {
    let offset = base.map_or(0, CommitGraph::len);
    let mut out = alloc::vec![Generation::default();rows.len()];
    let mut stack = Vec::new();
    for start in 0..rows.len() {
        stack.push((start, false));
        while let Some((i, finish)) = stack.pop() {
            if finish {
                let mut g = Generation {
                    level: 1,
                    corrected: rows[i].time,
                };
                for &pos in &parents[i] {
                    let p = pos as usize;
                    let parent = if p < offset {
                        let graph = base.unwrap();
                        Generation {
                            level: graph.generation_at(p),
                            corrected: graph
                                .corrected_date_at(p)
                                .unwrap_or_else(|| graph.commit_time_at(p)),
                        }
                    } else {
                        out[p - offset]
                    };
                    g.level = g.level.max((parent.level + 1).min(0x3fff_ffff));
                    g.corrected = g.corrected.max(
                        parent
                            .corrected
                            .checked_add(1)
                            .ok_or_else(|| Error::Pack("commit-graph: date overflow".into()))?,
                    );
                }
                out[i] = g;
            } else if out[i].level == u32::MAX {
                return Err(Error::Pack("commit-graph: parent cycle".into()));
            } else if out[i].level == 0 {
                out[i].level = u32::MAX;
                stack.push((i, true));
                for &p in &parents[i] {
                    if p as usize >= offset {
                        stack.push((p as usize - offset, false));
                    }
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn write_layer<D: ObjectDatabase>(
    odb: &D,
    records: BTreeMap<ObjectId, Record>,
    base: Option<&CommitGraph>,
    generation_v2: bool,
    bloom_version: Option<u32>,
) -> Result<Vec<u8>> {
    let algo = odb.algo();
    let hlen = algo.raw_len();
    let offset = base.map_or(0, CommitGraph::len);
    let n = records.len();
    if n + offset >= PARENT_NONE as usize
        || base.is_some_and(|g| g.layers.len() >= 255 || g.algo != algo)
    {
        return Err(Error::Pack(
            "commit-graph: incompatible base or too many commits".into(),
        ));
    }
    let (ids, parsed): (Vec<_>, Vec<_>) = records.into_iter().unzip();
    let parents: Vec<Vec<u32>> = parsed
        .iter()
        .map(|c| {
            c.parents
                .iter()
                .map(|p| {
                    ids.binary_search(p)
                        .ok()
                        .map(|i| i + offset)
                        .or_else(|| base?.position_of(p))
                        .map(|i| i as u32)
                        .ok_or_else(|| Error::Pack("commit-graph: parent not in the set".into()))
                })
                .collect()
        })
        .collect::<Result<_>>()?;
    let gens = generations(&parsed, &parents, base)?;
    let mut gda = Vec::new();
    let mut gdo = Vec::new();
    if generation_v2 && base.is_none_or(|g| g.layers.iter().all(|l| !l.gda.is_empty())) {
        for (row, g) in parsed.iter().zip(&gens) {
            let diff = g.corrected - row.time;
            let value = if diff >= u64::from(EDGE_LAST) {
                let index = (gdo.len() / 8) as u32;
                gdo.extend_from_slice(&diff.to_be_bytes());
                EDGE_LAST | index
            } else {
                diff as u32
            };
            gda.extend_from_slice(&value.to_be_bytes());
        }
    }
    let mut filters = Filters::default();
    if let Some(version) = bloom_version {
        filters = Filters::new(version);
        for (c, ps) in parsed.iter().zip(&parents) {
            let old = ps.first().and_then(|&p| {
                if (p as usize) < offset {
                    base?.tree_at(p as usize)
                } else {
                    Some(parsed[p as usize - offset].tree)
                }
            });
            filters.push(odb, old, c.tree)?;
        }
    }
    let mut bases = Vec::new();
    if let Some(base) = base {
        for layer in &base.layers {
            bases.extend_from_slice(layer.hash.as_bytes());
        }
    }
    let mut counts = [0u32; 256];
    for id in &ids {
        counts[id.as_bytes()[0] as usize] += 1;
    }
    let mut oidf = Vec::with_capacity(1024);
    let mut acc = 0u32;
    for count in counts {
        acc += count;
        oidf.extend_from_slice(&acc.to_be_bytes());
    }

    // OIDL: the sorted ids.
    let mut oidl = Vec::with_capacity(n * hlen);
    for id in &ids {
        oidl.extend_from_slice(&id.as_bytes()[..hlen]);
    }

    // CDAT: per-commit record. EDGE: the 2nd..nth parents of octopus merges.
    let mut cdat = Vec::with_capacity(n * (hlen + 16));
    let mut edge: Vec<u8> = Vec::new();
    for (i, c) in parsed.iter().enumerate() {
        cdat.extend_from_slice(&c.tree.as_bytes()[..hlen]);
        let positions = &parents[i];
        let first = positions.first().copied().unwrap_or(PARENT_NONE);
        let second = match positions.len() {
            0 | 1 => PARENT_NONE,
            2 => positions[1],
            _ => {
                // Octopus: the second slot points into EDGE, which lists the
                // remaining parents with the last one flagged.
                let start = (edge.len() / 4) as u32;
                let rest = &positions[1..];
                for (k, pos) in rest.iter().enumerate() {
                    let v = if k + 1 == rest.len() {
                        pos | EDGE_LAST
                    } else {
                        *pos
                    };
                    edge.extend_from_slice(&v.to_be_bytes());
                }
                EDGE_LAST | start
            }
        };
        cdat.extend_from_slice(&first.to_be_bytes());
        cdat.extend_from_slice(&second.to_be_bytes());
        // 8 bytes: the 30-bit generation (topological level) in the *high*
        // bits of the first word, with bits 33–34 of the 34-bit date in its
        // two low bits; then the low 32 bits of the date.
        let date = c.time;
        let hi2 = ((date >> 32) & 0x3) as u32;
        let word0 = (gens[i].level << 2) | hi2;
        cdat.extend_from_slice(&word0.to_be_bytes());
        cdat.extend_from_slice(&((date & 0xffff_ffff) as u32).to_be_bytes());
    }

    // --- assemble: header + chunk table + chunks + trailer ---
    let mut chunks: Vec<(u32, &[u8])> = alloc::vec![
        (CHUNK_OIDF, oidf.as_slice()),
        (CHUNK_OIDL, oidl.as_slice()),
        (CHUNK_CDAT, cdat.as_slice()),
    ];
    if !gda.is_empty() {
        chunks.push((CHUNK_GDA2, &gda));
    }
    if !gdo.is_empty() {
        chunks.push((CHUNK_GDO2, &gdo));
    }
    if !filters.index.is_empty() {
        chunks.push((CHUNK_BIDX, &filters.index));
        chunks.push((CHUNK_BDAT, &filters.data));
    }
    if !bases.is_empty() {
        chunks.push((CHUNK_BASE, &bases));
    }
    if !edge.is_empty() {
        chunks.push((CHUNK_EDGE, edge.as_slice()));
    }
    let num_chunks = chunks.len() as u8;
    let header_len = 8;
    let table_len = (chunks.len() + 1) * 12;
    let mut offset = (header_len + table_len) as u64;

    let mut out = Vec::with_capacity(header_len + table_len + hlen);
    out.extend_from_slice(SIGNATURE);
    out.push(1); // version
    out.push(if algo == HashAlgo::Sha256 { 2 } else { 1 });
    out.push(num_chunks);
    out.push((bases.len() / hlen) as u8);
    for (id, data) in &chunks {
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&offset.to_be_bytes());
        offset += data.len() as u64;
    }
    // Terminating table entry: id 0, offset = end of the last chunk.
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&offset.to_be_bytes());
    for (_, data) in &chunks {
        out.extend_from_slice(data);
    }

    let checksum = crate::hash::hash_bytes(algo, &out);
    out.extend_from_slice(&checksum);
    Ok(out)
}

/// A parsed commit-graph, offering position/parent/generation lookups.
pub struct CommitGraph {
    algo: HashAlgo,
    layers: Vec<Layer>,
    count: usize,
}

struct Layer {
    start: usize,
    hash: ObjectId,
    filters: Filters,
    gda: Vec<u8>,
    gdo: Vec<u8>,
    /// Sorted object ids (raw), `count * hlen` bytes.
    oids: Vec<u8>,
    /// The `CDAT` chunk bytes.
    cdat: Vec<u8>,
    /// The `EDGE` chunk bytes (octopus parents; empty if absent).
    edge: Vec<u8>,
    count: usize,
}

impl CommitGraph {
    /// Parses a commit-graph file, validating its trailer checksum.
    pub fn parse(algo: HashAlgo, data: &[u8]) -> Result<Self> {
        let mut graph = Self {
            algo,
            layers: Vec::new(),
            count: 0,
        };
        graph.append(data)?;
        Ok(graph)
    }

    /// Append a validated layer to this graph. The file must name all
    /// existing layer checksums, in order, as its bases.
    pub fn append(&mut self, data: &[u8]) -> Result<()> {
        let algo = self.algo;
        let hlen = algo.raw_len();
        if data.len() < 8 + hlen || &data[..4] != SIGNATURE {
            return Err(Error::Pack("commit-graph: bad header".into()));
        }
        if data[4] != 1 {
            return Err(Error::Unsupported(
                "commit-graph: unsupported version".into(),
            ));
        }
        if data[5] != if algo == HashAlgo::Sha1 { 1 } else { 2 }
            || data[7] as usize != self.layers.len()
        {
            return Err(Error::Pack("commit-graph: wrong hash or base count".into()));
        }
        let body = &data[..data.len() - hlen];
        if crate::hash::hash_bytes(algo, body) != data[data.len() - hlen..] {
            return Err(Error::Pack("commit-graph: checksum mismatch".into()));
        }
        let num_chunks = data[6] as usize;

        // Chunk table: locate OIDL and CDAT and their extents from the offsets.
        let table = 8;
        let mut chunks: BTreeMap<u32, (usize, usize)> = BTreeMap::new();
        let mut entries: Vec<(u32, u64)> = Vec::with_capacity(num_chunks + 1);
        for i in 0..=num_chunks {
            let base = table + i * 12;
            if base + 12 > body.len() {
                return Err(Error::Pack("commit-graph: truncated chunk table".into()));
            }
            let id =
                u32::from_be_bytes([data[base], data[base + 1], data[base + 2], data[base + 3]]);
            let off = u64::from_be_bytes(data[base + 4..base + 12].try_into().expect("8 bytes"));
            entries.push((id, off));
        }
        if entries.last() != Some(&(0, body.len() as u64)) {
            return Err(Error::Pack("commit-graph: bad table terminator".into()));
        }
        for w in entries.windows(2) {
            let (id, start) = w[0];
            let (_, end) = w[1];
            if id == 0
                || chunks.contains_key(&id)
                || start < (8 + 12 * (num_chunks + 1)) as u64
                || end > body.len() as u64
                || end < start
            {
                return Err(Error::Pack("commit-graph: bad chunk offsets".into()));
            }
            chunks.insert(id, (start as usize, end as usize));
        }

        let (ol_start, ol_end) = *chunks
            .get(&CHUNK_OIDL)
            .ok_or_else(|| Error::Pack("commit-graph: no OIDL chunk".into()))?;
        let (cd_start, cd_end) = *chunks
            .get(&CHUNK_CDAT)
            .ok_or_else(|| Error::Pack("commit-graph: no CDAT chunk".into()))?;

        let oids = data[ol_start..ol_end].to_vec();
        let cdat = data[cd_start..cd_end].to_vec();
        let edge = chunks
            .get(&CHUNK_EDGE)
            .map(|&(s, e)| data[s..e].to_vec())
            .unwrap_or_default();
        let count = oids.len() / hlen;
        let chunk = |id| chunks.get(&id).map_or(&[][..], |&(s, e)| &data[s..e]);
        let base_ids = chunk(CHUNK_BASE);
        if base_ids.len() != self.layers.len() * hlen
            || base_ids
                .chunks_exact(hlen)
                .zip(&self.layers)
                .any(|(id, layer)| id != layer.hash.as_bytes())
        {
            return Err(Error::Pack("commit-graph: incorrect base list".into()));
        }
        let gda = chunk(CHUNK_GDA2);
        let gdo = chunk(CHUNK_GDO2);
        let fanout = chunk(CHUNK_OIDF);
        if !oids.len().is_multiple_of(hlen)
            || count.checked_mul(hlen + 16) != Some(cdat.len())
            || !edge.len().is_multiple_of(4)
            || fanout.len() != 1024
            || (!gda.is_empty() && gda.len() != 4 * count)
            || !gdo.len().is_multiple_of(8)
            || self.count + count >= PARENT_NONE as usize
        {
            return Err(Error::Pack("commit-graph: invalid chunk sizes".into()));
        }
        let mut i = 0;
        for b in 0..256 {
            while i < count && oids[i * hlen] as usize == b {
                if i > 0 && oids[(i - 1) * hlen..i * hlen] >= oids[i * hlen..(i + 1) * hlen] {
                    return Err(Error::Pack("commit-graph: unordered ids".into()));
                }
                i += 1;
            }
            if word(fanout, b * 4) != i as u32 {
                return Err(Error::Pack("commit-graph: bad fanout".into()));
            }
        }
        if i != count {
            return Err(Error::Pack("commit-graph: unordered ids".into()));
        }
        let layer = Layer {
            start: self.count,
            hash: ObjectId::from_bytes(algo, &data[body.len()..])?,
            oids,
            cdat,
            edge,
            count,
            filters: Filters::parse(chunk(CHUNK_BIDX), chunk(CHUNK_BDAT), count)?,
            gda: gda.to_vec(),
            gdo: gdo.to_vec(),
        };
        for row in 0..count {
            let record = &layer.cdat[row * (hlen + 16)..][hlen..];
            let first = word(record, 0);
            let second = word(record, 4);
            let valid = |p: u32| (p as usize) < self.count + count;
            if (first == PARENT_NONE && second != PARENT_NONE)
                || (first != PARENT_NONE && !valid(first))
                || (second != PARENT_NONE && second & EDGE_LAST == 0 && !valid(second))
            {
                return Err(Error::Pack("commit-graph: invalid parent".into()));
            }
            if second & EDGE_LAST != 0 {
                let index = (second & !EDGE_LAST) as usize;
                if index >= layer.edge.len() / 4
                    || (index > 0 && word(&layer.edge, (index - 1) * 4) & EDGE_LAST == 0)
                {
                    return Err(Error::Pack("commit-graph: invalid extra edges".into()));
                }
            }
            if !gda.is_empty() && layer.date_offset(row).is_none() {
                return Err(Error::Pack("commit-graph: bad date overflow offset".into()));
            }
        }
        if !layer.edge.is_empty()
            && (word(&layer.edge, layer.edge.len() - 4) & EDGE_LAST == 0
                || layer
                    .edge
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|v| (word(v, 0) & !EDGE_LAST) as usize >= self.count + count))
        {
            return Err(Error::Pack("commit-graph: invalid extra parent".into()));
        }
        self.count += count;
        self.layers.push(layer);
        Ok(())
    }

    /// Checksums of the files making up this graph, oldest first.
    pub fn checksums(&self) -> impl ExactSizeIterator<Item = ObjectId> + '_ {
        self.layers.iter().map(|layer| layer.hash)
    }

    fn layer(&self, pos: usize) -> &Layer {
        &self.layers[self.layers.partition_point(|l| l.start <= pos) - 1]
    }

    /// The number of commits in the graph.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the graph is empty.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The position (row index) of a commit id, or `None` if absent.
    pub fn position_of(&self, id: &ObjectId) -> Option<usize> {
        if id.algo() != self.algo {
            return None;
        }
        let hlen = self.algo.raw_len();
        let needle = &id.as_bytes()[..hlen];
        for layer in self.layers.iter().rev() {
            let (mut lo, mut hi) = (0, layer.count);
            while lo < hi {
                let mid = (lo + hi) / 2;
                match layer.oids[mid * hlen..mid * hlen + hlen].cmp(needle) {
                    core::cmp::Ordering::Less => lo = mid + 1,
                    core::cmp::Ordering::Greater => hi = mid,
                    core::cmp::Ordering::Equal => return Some(layer.start + mid),
                }
            }
        }
        None
    }

    /// The id at a row position.
    pub fn id_at(&self, pos: usize) -> Option<ObjectId> {
        if pos >= self.count {
            return None;
        }
        let layer = self.layer(pos);
        let hlen = self.algo.raw_len();
        let start = (pos - layer.start) * hlen;
        ObjectId::from_bytes(self.algo, &layer.oids[start..start + hlen]).ok()
    }

    fn record(&self, pos: usize) -> &[u8] {
        let layer = self.layer(pos);
        let size = self.algo.raw_len() + 16;
        let start = (pos - layer.start) * size;
        &layer.cdat[start..start + size]
    }

    /// Generation v2, the committer date raised to be strictly newer
    /// than every parent. Absent in graphs that only store levels.
    pub fn corrected_date_at(&self, pos: usize) -> Option<u64> {
        if pos >= self.count {
            return None;
        }
        let layer = self.layer(pos);
        self.commit_time_at(pos)
            .checked_add(layer.date_offset(pos - layer.start)?)
    }

    /// Whether a commit may have changed a literal relative path against
    /// its first parent. True also covers unavailable filters and unknown
    /// versions. A false result allows a history walk to skip the tree diff.
    pub fn may_change_path(&self, pos: usize, path: &[u8]) -> bool {
        if pos >= self.count {
            return true;
        }
        let layer = self.layer(pos);
        layer
            .filters
            .maybe(pos - layer.start, path.strip_suffix(b"/").unwrap_or(path))
    }

    /// Whether any layer has changed-path filters.
    pub fn has_changed_paths(&self) -> bool {
        self.layers.iter().any(|l| !l.filters.index.is_empty())
    }

    /// The root tree id of the commit at `pos`.
    pub fn tree_at(&self, pos: usize) -> Option<ObjectId> {
        let hlen = self.algo.raw_len();
        if pos >= self.count {
            return None;
        }
        ObjectId::from_bytes(self.algo, &self.record(pos)[..hlen]).ok()
    }

    /// Parent rows, in order, without allocating or searching by object id.
    pub fn parent_positions(&self, pos: usize) -> impl Iterator<Item = usize> + '_ {
        let hlen = self.algo.raw_len();
        let rec = self.record(pos);
        let first = word(rec, hlen);
        let second = word(rec, hlen + 4);
        let extra = if second & EDGE_LAST != 0 {
            let start = (second & !EDGE_LAST) as usize * 4;
            &self.layer(pos).edge[start..]
        } else {
            &[][..]
        };
        [first, second]
            .into_iter()
            .filter(|&p| p < PARENT_NONE)
            .chain(extra.as_chunks::<4>().0.iter().scan(false, |done, b| {
                if *done {
                    return None;
                }
                let p = u32::from_be_bytes(*b);
                *done = p & EDGE_LAST != 0;
                Some(p & !EDGE_LAST)
            }))
            .map(|p| p as usize)
    }

    /// The parent ids of the commit at this position, including octopus merges.
    pub fn parents_at(&self, pos: usize) -> Vec<ObjectId> {
        self.parent_positions(pos)
            .filter_map(|p| self.id_at(p))
            .collect()
    }

    /// Mark every row reachable from these tips. Return None when a tip is
    /// newer than the cache, so callers can fall back to walking objects.
    pub fn reachable(&self, tips: &[ObjectId], first_parent: bool) -> Option<Vec<bool>> {
        let mut stack = tips
            .iter()
            .map(|id| self.position_of(id))
            .collect::<Option<Vec<_>>>()?;
        let mut seen = alloc::vec![false; self.count];
        while let Some(pos) = stack.pop() {
            if core::mem::replace(&mut seen[pos], true) {
                continue;
            }
            stack.extend(self.parent_positions(pos).take(if first_parent {
                1
            } else {
                usize::MAX
            }));
        }
        Some(seen)
    }

    /// The generation number (topological level) of the commit at `pos`.
    pub fn generation_at(&self, pos: usize) -> u32 {
        self.date_words(pos).0 >> 2
    }

    /// The committer date (seconds since the epoch, 34 bits) of the commit at
    /// `pos`.
    pub fn commit_time_at(&self, pos: usize) -> u64 {
        let (word0, word1) = self.date_words(pos);
        (((word0 & 0x3) as u64) << 32) | word1 as u64
    }

    /// The two big-endian words of the generation/date field of a record.
    fn date_words(&self, pos: usize) -> (u32, u32) {
        let hlen = self.algo.raw_len();
        let rec = self.record(pos);
        let off = hlen + 8;
        let w = |o: usize| u32::from_be_bytes([rec[o], rec[o + 1], rec[o + 2], rec[o + 3]]);
        (w(off), w(off + 4))
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("validated chunk size"))
}

impl Layer {
    fn date_offset(&self, row: usize) -> Option<u64> {
        if self.gda.is_empty() {
            return None;
        }
        let value = word(&self.gda, row * 4);
        if value & EDGE_LAST == 0 {
            return Some(value as u64);
        }
        let index = (value & !EDGE_LAST) as usize;
        if index >= self.gdo.len() / 8 {
            return None;
        }
        Some(u64::from_be_bytes(
            self.gdo[index * 8..index * 8 + 8].try_into().ok()?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::Signature;
    use crate::odb::MemoryOdb;

    fn sig(t: i64) -> Signature {
        Signature {
            name: b"T".to_vec(),
            email: b"t@e".to_vec(),
            time: t,
            tz: b"+0000".to_vec(),
        }
    }

    #[test]
    fn write_parse_round_trip() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let tree = odb.write(ObjectType::Tree, b"").unwrap();
        let mk = |parents: Vec<ObjectId>, t: i64| {
            let c = Commit {
                tree,
                parents,
                author: sig(t),
                committer: sig(t),
                extra_headers: Vec::new(),
                message: b"m\n".to_vec(),
            };
            odb.write(ObjectType::Commit, &c.serialize()).unwrap()
        };
        let c1 = mk(alloc::vec![], 1000);
        let c2 = mk(alloc::vec![c1], 2000);
        let c3 = mk(alloc::vec![c2, c1], 3000); // a 2-parent merge

        let bytes = write_commit_graph(&odb, &[c1, c2, c3]).unwrap();
        let g = CommitGraph::parse(HashAlgo::Sha1, &bytes).unwrap();
        assert_eq!(g.len(), 3);

        // Generations: c1 root=1, c2=2, c3=3.
        let p3 = g.position_of(&c3).unwrap();
        assert_eq!(g.generation_at(p3), 3);
        assert_eq!(g.generation_at(g.position_of(&c1).unwrap()), 1);
        assert_eq!(g.generation_at(g.position_of(&c2).unwrap()), 2);

        // c3's parents round-trip (order-independent).
        let mut ps = g.parents_at(p3);
        ps.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        let mut want = alloc::vec![c1, c2];
        want.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        assert_eq!(ps, want);
        assert_eq!(g.tree_at(p3), Some(tree));

        // A tampered trailer is rejected.
        let mut bad = bytes.clone();
        *bad.last_mut().unwrap() ^= 0xff;
        assert!(CommitGraph::parse(HashAlgo::Sha1, &bad).is_err());
    }

    #[test]
    fn octopus_parents_round_trip_through_edge() {
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let tree = odb.write(ObjectType::Tree, b"").unwrap();
        let mk = |parents: Vec<ObjectId>, t: i64| {
            let c = Commit {
                tree,
                parents,
                author: sig(t),
                committer: sig(t),
                extra_headers: Vec::new(),
                message: alloc::format!("{t}\n").into_bytes(),
            };
            odb.write(ObjectType::Commit, &c.serialize()).unwrap()
        };
        let root = mk(alloc::vec![], 1);
        let a = mk(alloc::vec![root], 2);
        let b = mk(alloc::vec![root], 3);
        let c = mk(alloc::vec![root], 4);
        let octo = mk(alloc::vec![a, b, c], 5);
        let five = mk(alloc::vec![octo, a, b, c, root], 6);
        let all = [root, a, b, c, octo, five];
        let g =
            CommitGraph::parse(HashAlgo::Sha1, &write_commit_graph(&odb, &all).unwrap()).unwrap();
        // Parent order is preserved exactly, across the EDGE list.
        assert_eq!(
            g.parents_at(g.position_of(&octo).unwrap()),
            alloc::vec![a, b, c]
        );
        assert_eq!(
            g.parents_at(g.position_of(&five).unwrap()),
            alloc::vec![octo, a, b, c, root]
        );
        assert_eq!(g.parents_at(g.position_of(&a).unwrap()), alloc::vec![root]);
        assert!(g.parents_at(g.position_of(&root).unwrap()).is_empty());
        assert_eq!(g.generation_at(g.position_of(&five).unwrap()), 4);
    }

    #[test]
    fn generation_and_date_bit_layout_matches_git() {
        // git packs the level into the high 30 bits of the first word and the
        // date's bits 33–34 into its low 2 bits.
        let odb = MemoryOdb::new(HashAlgo::Sha1);
        let tree = odb.write(ObjectType::Tree, b"").unwrap();
        let far_future: i64 = (1 << 33) + 12345; // needs 34 bits
        let mk = |parents: Vec<ObjectId>, t: i64| {
            let c = Commit {
                tree,
                parents,
                author: sig(t),
                committer: sig(t),
                extra_headers: Vec::new(),
                message: b"m\n".to_vec(),
            };
            odb.write(ObjectType::Commit, &c.serialize()).unwrap()
        };
        let c1 = mk(alloc::vec![], 1_700_000_000);
        let c2 = mk(alloc::vec![c1], far_future);
        let bytes = write_commit_graph(&odb, &[c1, c2]).unwrap();
        let g = CommitGraph::parse(HashAlgo::Sha1, &bytes).unwrap();
        let p2 = g.position_of(&c2).unwrap();
        assert_eq!(g.generation_at(p2), 2);
        assert_eq!(g.commit_time_at(p2), far_future as u64);
        assert_eq!(g.commit_time_at(g.position_of(&c1).unwrap()), 1_700_000_000);
        // Raw layout: word0 = (2 << 2) | 2 for c2.
        let (w0, _) = g.date_words(p2);
        assert_eq!(w0, (2 << 2) | 2);
    }
}
