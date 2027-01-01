//! Version 2 and 3 Git bundles. Headers are read separately from pack data,
//! which can be streamed to the ordinary indexer or fetch machinery.
use crate::Repository;
use crate::error::{Error, Result};
use crate::oid::{HashAlgo, ObjectId};
use crate::protocol::{AdvertisedRef, Capabilities, RefAdvertisement};
use crate::transport::{Service, Transport};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::io::{BufRead, BufReader, Read, Write};

/// References exported by a bundle and the history the recipient must have.
#[derive(Clone, Debug)]
pub struct Header {
    /// Bundle version, either 2 or 3.
    pub version: u8,
    /// Object hash algorithm. Version 2 only permits SHA-1.
    pub algo: HashAlgo,
    /// Boundary commits omitted from the accompanying pack, with summaries.
    pub prerequisites: Vec<(ObjectId, Vec<u8>)>,
    /// Named tips, in header order.
    pub refs: Vec<AdvertisedRef>,
    /// Optional v3 object filter.
    pub filter: Option<String>,
}

fn bad() -> Error {
    Error::Protocol("invalid bundle header".into())
}
fn valid(name: &str) -> bool {
    name == "HEAD" || name.starts_with("refs/") && crate::refs::is_valid_ref_name(name)
}
impl Header {
    /// Consume the header only. Leaves the reader at the first pack byte.
    pub fn read(input: &mut impl BufRead) -> Result<Self> {
        let mut line = Vec::new();
        let mut reader = input.take(16 << 20);
        reader.read_until(b'\n', &mut line)?;
        let version = match line.as_slice() {
            b"# v2 git bundle\n" => 2,
            b"# v3 git bundle\n" => 3,
            _ => return Err(bad()),
        };
        let mut algo = HashAlgo::Sha1;
        let mut filter = None;
        let mut prerequisites = Vec::new();
        let mut refs = Vec::new();
        let mut names = BTreeSet::new();
        let mut format_seen = false;
        loop {
            line.clear();
            reader.read_until(b'\n', &mut line)?;
            let data = line.strip_suffix(b"\n").ok_or_else(bad)?;
            if data.is_empty() {
                break;
            }
            if data.contains(&0) || data.contains(&b'\r') {
                return Err(bad());
            }
            if let Some(cap) = data.strip_prefix(b"@") {
                if version != 3 || !refs.is_empty() || !prerequisites.is_empty() {
                    return Err(bad());
                }
                if let Some(value) = cap.strip_prefix(b"object-format=") {
                    if format_seen {
                        return Err(bad());
                    }
                    format_seen = true;
                    algo = match value {
                        b"sha1" => HashAlgo::Sha1,
                        b"sha256" => HashAlgo::Sha256,
                        _ => return Err(bad()),
                    };
                } else if let Some(value) = cap.strip_prefix(b"filter=") {
                    if filter.is_some() {
                        return Err(bad());
                    }
                    filter = Some(core::str::from_utf8(value).map_err(|_| bad())?.to_string());
                } else {
                    return Err(Error::Unsupported("unknown bundle capability".into()));
                }
                continue;
            }
            let negative = data.starts_with(b"-");
            let data = &data[usize::from(negative)..];
            let hex = data.get(..algo.hex_len()).ok_or_else(bad)?;
            let id = ObjectId::from_hex(algo, core::str::from_utf8(hex).map_err(|_| bad())?)?;
            if id.is_zero() {
                return Err(bad());
            }
            let rest = &data[hex.len()..];
            if negative {
                if !refs.is_empty() {
                    return Err(bad());
                }
                let subject = if rest.is_empty() {
                    rest
                } else {
                    rest.strip_prefix(b" ").ok_or_else(bad)?
                };
                prerequisites.push((id, subject.to_vec()));
            } else {
                let name = core::str::from_utf8(rest.strip_prefix(b" ").ok_or_else(bad)?)
                    .map_err(|_| bad())?;
                if !valid(name) || !names.insert(name.to_string()) {
                    return Err(bad());
                }
                refs.push(AdvertisedRef {
                    name: name.into(),
                    id,
                });
            }
        }
        if refs.is_empty() {
            return Err(bad());
        }
        Ok(Self {
            version,
            algo,
            prerequisites,
            refs,
            filter,
        })
    }

    /// List missing prerequisite commits in header order.
    pub fn missing(&self, repo: &Repository) -> Result<Vec<ObjectId>> {
        if repo.algo() != self.algo {
            return Err(Error::Protocol("mismatched object format".into()));
        }
        Ok(self
            .prerequisites
            .iter()
            .filter_map(|(id, _)| {
                (!matches!(repo.read_object(id), Ok(crate::object::Object::Commit(_))))
                    .then_some(*id)
            })
            .collect())
    }

    /// Stream the pack following this header, verify connectivity in a
    /// private view, then publish the pack and its index. Does not edit
    /// refs. The stream must be positioned just after [`Self::read`].
    pub fn install(&self, repo: &Repository, input: impl Read) -> Result<()> {
        self.install_pack(repo, input, crate::object_filter::ObjectFilter::None)
    }

    /// Install a matching v3 bundle in a partial clone. The repository
    /// must already have a promisor remote. Only the requested kinds of
    /// content may be absent and the pack is marked as a promisor pack.
    pub fn install_filtered(
        &self,
        repo: &Repository,
        input: impl Read,
        expected: crate::object_filter::ObjectFilter,
    ) -> Result<()> {
        if !expected.is_active() || !repo.config()?.is_partial_clone() {
            return Err(Error::Protocol(
                "filtered bundle requires a promisor remote".into(),
            ));
        }
        self.install_pack(repo, input, expected)
    }

    fn install_pack(
        &self,
        repo: &Repository,
        mut input: impl Read,
        filter: crate::object_filter::ObjectFilter,
    ) -> Result<()> {
        if self.filter.is_some() != filter.is_active()
            || crate::object_filter::from_spec(self.filter.as_deref()) != filter
            || self.refs.is_empty()
            || !self.missing(repo)?.is_empty()
        {
            return Err(Error::Protocol(
                "bundle is incomplete or has a different filter".into(),
            ));
        }
        let prepared = repo.prepare_pack(
            |out| {
                std::io::copy(&mut input, out)?;
                Ok(())
            },
            true,
        )?;
        let incoming = crate::odb::Incoming::from_file(prepared.pack, prepared.index);
        let tips: Vec<_> = self.refs.iter().map(|r| r.id).collect();
        let boundary: Vec<_> = self.prerequisites.iter().map(|p| p.0).collect();
        repo.objects().during_hook(incoming.clone(), || {
            crate::walk::check_connected_filtered(
                repo.objects(),
                &tips,
                &boundary,
                &BTreeSet::new(),
                &|_| true,
                filter,
            )
        })?;
        prepared.pending.publish(filter.is_active())?;
        incoming.attach(repo.objects());
        Ok(())
    }

    /// Write the header followed by a pack containing the selected history.
    /// This writes a complete pack relative to the given prerequisites.
    pub fn write(&self, repo: &Repository, output: &mut impl Write) -> Result<()> {
        if self.refs.is_empty()
            || self.algo != repo.algo()
            || self.filter.is_some()
            || !matches!(self.version, 2 | 3)
            || self.version == 2 && self.algo != HashAlgo::Sha1
            || self
                .refs
                .iter()
                .any(|r| !valid(&r.name) || r.id.algo() != self.algo || r.id.is_zero())
            || self.prerequisites.iter().any(|(id, s)| {
                id.algo() != self.algo || s.iter().any(|b| matches!(b, 0 | b'\n' | b'\r'))
            })
        {
            return Err(bad());
        }
        let wants = self.refs.iter().map(|r| r.id).collect::<Vec<_>>();
        let haves = self
            .prerequisites
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        let objects = crate::walk::objects_to_send(repo.objects(), &wants, &haves)?;
        writeln!(output, "# v{} git bundle", self.version)?;
        if self.version == 3 {
            writeln!(output, "@object-format={}", self.algo.name())?;
        }
        for (id, subject) in &self.prerequisites {
            write!(output, "-{id} ")?;
            output.write_all(subject)?;
            writeln!(output)?;
        }
        for r in &self.refs {
            writeln!(output, "{} {}", r.id, r.name)?;
        }
        writeln!(output)?;
        crate::pack::stream_pack(repo.objects(), &objects, core::iter::empty(), |bytes| {
            Ok(output.write_all(bytes)?)
        })?;
        Ok(())
    }
}

/// Single-use fetch transport for a bundle. The client indexes the original
/// pack stream with the same checks as a smart fetch.
pub struct BundleTransport<R: Read> {
    header: Header,
    pack: Option<BufReader<R>>,
}

impl<R: Read> BundleTransport<R> {
    /// Parse a bundle without reading its pack into memory.
    pub fn new(input: R) -> Result<Self> {
        let mut input = BufReader::new(input);
        let header = Header::read(&mut input)?;
        Ok(Self {
            header,
            pack: Some(input),
        })
    }
}

impl<R: Read + 'static> Transport for BundleTransport<R> {
    fn discover(&mut self, service: Service) -> Result<RefAdvertisement> {
        if service != Service::UploadPack {
            return Err(Error::Unsupported("cannot push to a bundle".into()));
        }
        let mut capabilities = Capabilities::new();
        capabilities.add_value("object-format", self.header.algo.name());
        Ok(RefAdvertisement {
            refs: self.header.refs.clone(),
            peeled: BTreeMap::new(),
            capabilities,
            object_format: self.header.algo,
        })
    }
    fn check_fetch(&self, repo: &Repository) -> Result<()> {
        if self.header.filter.is_some() {
            return Err(Error::Unsupported(
                "filtered bundle requires a promisor remote".into(),
            ));
        }
        if !self.header.missing(repo)?.is_empty() {
            return Err(Error::Protocol(
                "repository lacks bundle prerequisites".into(),
            ));
        }
        Ok(())
    }
    fn check_received(&self, repo: &Repository) -> Result<()> {
        let tips: Vec<_> = self.header.refs.iter().map(|r| r.id).collect();
        let boundary: Vec<_> = self.header.prerequisites.iter().map(|p| p.0).collect();
        crate::walk::check_connected(repo.objects(), &tips, &boundary, &BTreeSet::new(), &|_| {
            true
        })?;
        Ok(())
    }
    fn exchange(&mut self, service: Service, _request: &[u8]) -> Result<Vec<u8>> {
        if service != Service::UploadPack {
            return Err(Error::Unsupported("cannot push to a bundle".into()));
        }
        let mut bytes = Vec::new();
        self.pack.take().ok_or_else(bad)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    fn upload_pack_stream(&mut self, _request: &[u8]) -> Result<Option<Box<dyn Read>>> {
        Ok(Some(Box::new(self.pack.take().ok_or_else(bad)?)))
    }
}
