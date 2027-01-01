//! Publish each immutable graph layer before updating the chain.
use super::*;
use crate::commit_graph::{CommitGraph, Record, write_layer};
use std::collections::{BTreeMap, BTreeSet};

const FILE: &str = "commit-graph";
const CHAIN: &str = "commit-graphs/commit-graph-chain";
const LOCK: &str = "commit-graph.lock";
const CHAIN_LOCK: &str = "commit-graphs/commit-graph-chain.lock";
fn layer(id: ObjectId) -> String {
    format!("commit-graphs/graph-{id}.graph")
}

fn read(fs: &StdFs, algo: HashAlgo) -> Result<Option<CommitGraph>> {
    if fs.exists(FILE) {
        return Ok(Some(CommitGraph::parse(algo, &fs.read(FILE)?)?));
    }
    if !fs.exists(CHAIN) {
        return Ok(None);
    }
    let manifest = fs.read(CHAIN)?;
    let lines = core::str::from_utf8(&manifest)
        .map_err(|_| Error::Pack("commit-graph: invalid chain".into()))?;
    let mut graph: Option<CommitGraph> = None;
    for name in lines.lines() {
        let id = ObjectId::from_hex(algo, name)?;
        let bytes = fs.read(&layer(id))?;
        if !bytes.ends_with(id.as_bytes()) {
            return Err(Error::Pack("commit-graph: chain checksum mismatch".into()));
        }
        if let Some(graph) = &mut graph {
            graph.append(&bytes)?;
        } else {
            graph = Some(CommitGraph::parse(algo, &bytes)?);
        }
    }
    if graph.is_none() {
        return Err(Error::Pack("commit-graph: empty chain".into()));
    }
    Ok(graph)
}

/// How to publish the commit-graph cache.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum GraphLayout {
    /// One file containing all commits.
    #[default]
    Single,
    /// Add a layer for new commits only.
    Split,
    /// Replace a chain by one layer.
    Replace,
}

/// Selection and storage options for writing commit graphs.
#[derive(Default)]
pub struct GraphOptions {
    /// The default is a single file.
    pub layout: GraphLayout,
    /// Include previous graph contents even if no longer reachable.
    pub append: bool,
    /// Compute changed-path filters. By default preserve the current setting.
    pub changed_paths: Option<bool>,
    /// Explicit starting points. Default to all refs and worktree heads.
    pub tips: Option<Vec<ObjectId>>,
}

impl Repository {
    /// Open the optional commit-graph for history queries. Replacement objects,
    /// grafts and shallow boundaries take precedence over cached metadata.
    pub fn commit_graph(&self) -> Result<Option<CommitGraph>> {
        if self.odb.modified()
            || !self.shallow()?.is_empty()
            || self
                .effective_config()?
                .get_bool("core", None, "commitgraph")
                == Some(false)
        {
            return Ok(None);
        }
        read(&StdFs::new(self.git_path("objects/info")), self.algo())
    }

    /// Check graph metadata and parent links against the underlying commits.
    pub fn verify_commit_graph(&self) -> Result<()> {
        let Some(graph) = read(&StdFs::new(self.git_path("objects/info")), self.algo())? else {
            return Ok(());
        };
        for i in 0..graph.len() {
            let id = graph.id_at(i).unwrap();
            let (ty, data) = self.objects().read(&id)?;
            let bad = || Error::Pack(format!("commit-graph: inconsistent data for {id}"));
            if ty != ObjectType::Commit {
                return Err(bad());
            }
            let c = crate::object::Commit::parse(self.algo(), &data)?;
            if graph.position_of(&id) != Some(i)
                || graph.tree_at(i) != Some(c.tree)
                || graph.parents_at(i) != c.parents
                || graph.commit_time_at(i) != c.committer.time.max(0) as u64
            {
                return Err(bad());
            }
            let mut level = 1;
            let mut date = graph.commit_time_at(i);
            for parent in c.parents {
                let p = graph.position_of(&parent).ok_or_else(bad)?;
                level = level.max((graph.generation_at(p) + 1).min(0x3fff_ffff));
                if let Some(t) = graph.corrected_date_at(p) {
                    date = date.max(t.checked_add(1).ok_or_else(bad)?);
                }
            }
            if graph.generation_at(i) != level
                || graph.corrected_date_at(i).is_some_and(|t| t != date)
            {
                return Err(bad());
            }
        }
        Ok(())
    }

    /// Write a graph for all commits reachable from refs and worktree heads.
    pub fn write_commit_graph(&self) -> Result<usize> {
        self.write_commit_graph_with(&GraphOptions::default())
    }

    /// Write a full or incremental graph and return the total number of rows.
    pub fn write_commit_graph_with(&self, options: &GraphOptions) -> Result<usize> {
        if self.odb.modified() || !self.shallow()?.is_empty() {
            return Ok(0);
        }
        let objects = StdFs::new(self.git_path("objects"));
        objects.create_dir_all("info")?;
        let fs = objects.open_relative("info")?;
        fs.create_new(LOCK, b"")?;
        let result = (|| {
            if options.layout != GraphLayout::Single || fs.exists(CHAIN) {
                fs.create_dir_all("commit-graphs")?;
                fs.create_new(CHAIN_LOCK, b"")?;
                let result = self.build_graph(&fs, options);
                let _ = fs.remove_file(CHAIN_LOCK);
                result
            } else {
                self.build_graph(&fs, options)
            }
        })();
        let _ = fs.remove_file(LOCK);
        result
    }

    fn build_graph(&self, fs: &StdFs, options: &GraphOptions) -> Result<usize> {
        let algo = self.algo();
        let mut roots = if let Some(tips) = &options.tips {
            tips.clone()
        } else {
            let mut roots = Vec::new();
            roots.extend(self.head_id().ok());
            roots.extend(self.worktree_list()?.into_iter().filter_map(|w| w.head));
            roots.extend(self.refs.list()?.into_values());
            roots
        };
        let incremental = options.layout == GraphLayout::Split || options.append;
        let existing = if incremental {
            read(fs, algo)?
        } else if options.changed_paths.is_none() {
            read(fs, algo).ok().flatten()
        } else {
            None
        };
        let changed_paths = options.changed_paths.unwrap_or_else(|| {
            existing
                .as_ref()
                .is_some_and(CommitGraph::has_changed_paths)
        });
        let mut base = existing.filter(|_| incremental);
        if let Some(graph) = &base
            && (options.layout != GraphLayout::Split || graph.checksums().len() >= 255)
        {
            roots.extend((0..graph.len()).filter_map(|i| graph.id_at(i)));
            base = None;
        }
        let mut records = BTreeMap::new();
        let mut seen = BTreeSet::new();
        while let Some(id) = roots.pop() {
            if !seen.insert(id) || base.as_ref().is_some_and(|g| g.position_of(&id).is_some()) {
                continue;
            }
            match self.read_object(&id)? {
                Object::Commit(c) => {
                    roots.extend(c.parents.iter().copied());
                    records.insert(id, Record::from(c));
                }
                Object::Tag(tag) => roots.push(tag.object),
                _ => (),
            }
        }
        let total = records.len() + base.as_ref().map_or(0, CommitGraph::len);
        if total == 0 {
            return Ok(0);
        }
        let generation_v2 = self
            .effective_config()?
            .get("commitgraph", None, "generationversion")
            != Some("1");
        let mut hashes: Vec<_> = base.iter().flat_map(CommitGraph::checksums).collect();
        if fs.exists(FILE)
            && let Some(&hash) = hashes.first()
        {
            fs.write_object_metadata(&layer(hash), &fs.read(FILE)?)?;
        }
        if !records.is_empty() {
            let version =
                match self
                    .effective_config()?
                    .get("commitgraph", None, "changedpathsversion")
                {
                    Some("2") => 2,
                    _ => 1,
                };
            let bytes = write_layer(
                &self.odb,
                records,
                base.as_ref(),
                generation_v2,
                changed_paths.then_some(version),
            )?;
            if options.layout == GraphLayout::Single {
                fs.write_object_metadata(FILE, &bytes)?;
                if fs.exists(CHAIN) {
                    fs.remove_file(CHAIN)?;
                }
                return Ok(total);
            }
            let id = ObjectId::from_bytes(algo, &bytes[bytes.len() - algo.raw_len()..])?;
            fs.write_object_metadata(&layer(id), &bytes)?;
            hashes.push(id);
        }
        let manifest: String = hashes.iter().map(|id| format!("{id}\n")).collect();
        fs.write_object_metadata(CHAIN, manifest.as_bytes())?;
        if fs.exists(FILE) {
            fs.remove_file(FILE)?;
        }
        Ok(total)
    }
}
