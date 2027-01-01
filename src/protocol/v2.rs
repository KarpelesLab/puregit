//! Git wire protocol **version 2** (the command-oriented protocol).
//!
//! Where v0/v1 begins every connection with a full ref advertisement, v2 begins
//! with a *capability* advertisement and then runs discrete commands the client
//! names: `ls-refs` (enumerate refs) and `fetch` (negotiate and receive a pack).
//! This module implements both halves — the server framing a v2 client (real
//! `git` included) drives, and the client framing to drive a v2 server — as
//! sans-IO functions over decoded pkt-lines.
//!
//! A v2 request is a `command=<name>` pkt-line, then a delim-pkt (`0001`), then
//! argument pkt-lines, then a flush. Responses are pkt-line sections; the fetch
//! response's `packfile` section multiplexes the pack over sideband channel 1.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::oid::{HashAlgo, ObjectId};

use super::pktline::{self, Packet};

/// The largest pack payload carried in one `side-band-64k` pkt-line (max line
/// length less the 4-byte length prefix and the 1-byte band marker).
const SIDEBAND_MAX_PAYLOAD: usize = pktline::MAX_PKTLINE_LEN - 4 - 1;

/// A ref as `ls-refs` advertises it: its `(name, id, symref-target, peeled)` —
/// where `symref-target` is the target of a symbolic ref (e.g. `HEAD`) and
/// `peeled` is the commit an annotated tag dereferences to, each present only
/// when applicable.
pub type LsRef = (String, ObjectId, Option<String>, Option<ObjectId>);

/// The agent string this implementation advertises.
const AGENT: &str = concat!("puregit/", env!("CARGO_PKG_VERSION"));

/// Builds the v2 capability advertisement — the response to `GET
/// info/refs?service=git-upload-pack` when the client sent `Git-Protocol:
/// version=2`, and the greeting on a stateful v2 connection.
///
/// It announces protocol version 2 and the commands/capabilities this server
/// supports: `ls-refs` and `fetch` (with `shallow` and `filter`), plus the agent
/// and object-format.
pub fn capability_advertisement(algo: HashAlgo) -> Result<Vec<u8>> {
    capabilities(algo, false)
}

pub(crate) fn capabilities(algo: HashAlgo, bundles: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(&pktline::encode_data(b"version 2\n")?);
    out.extend_from_slice(&pktline::encode_data(
        alloc::format!("agent={AGENT}\n").as_bytes(),
    )?);
    out.extend_from_slice(&pktline::encode_data(b"ls-refs=unborn\n")?);
    out.extend_from_slice(&pktline::encode_data(
        b"fetch=shallow filter ref-in-want packfile-uris\n",
    )?);
    out.extend_from_slice(&pktline::encode_data(
        alloc::format!("object-format={}\n", algo.name()).as_bytes(),
    )?);
    if bundles {
        out.extend_from_slice(&pktline::encode_data(b"bundle-uri\n")?);
    }
    out.extend_from_slice(&pktline::encode_control(&Packet::Flush));
    Ok(out)
}

/// Encode the public bundle-list keys for a v2 `bundle-uri` response.
/// Never serialize unrelated repository settings.
pub fn encode_bundle_uris(config: &crate::config::Config) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for (section, id, name, value) in config.iter() {
        if section != "bundle" {
            continue;
        }
        let key = match id {
            None if matches!(name, "version" | "mode" | "heuristic") => {
                alloc::format!("bundle.{name}")
            }
            Some(id) if matches!(name, "uri" | "filter" | "creationtoken" | "location") => {
                if id.is_empty() || id.contains(['=', '\0', '\n', '\r']) {
                    return Err(Error::Config("invalid bundle id".into()));
                }
                alloc::format!("bundle.{id}.{name}")
            }
            _ => continue,
        };
        if value.contains(['\0', '\n', '\r']) {
            return Err(Error::Config("invalid bundle value".into()));
        }
        out.extend(pktline::encode_data(
            alloc::format!("{key}={value}").as_bytes(),
        )?);
    }
    out.extend(pktline::encode_control(&Packet::Flush));
    Ok(out)
}

/// Decode v2 bundle-list records into a standalone config. The result
/// must be treated as untrusted data, never merged into repository config.
pub fn parse_bundle_uris(packets: &[Packet]) -> Result<crate::config::Config> {
    use crate::config::Config;
    let bad = || Error::Protocol("invalid bundle-uri response".into());
    let packets = packets
        .strip_suffix(&[Packet::ResponseEnd])
        .unwrap_or(packets);
    let records = packets.strip_suffix(&[Packet::Flush]).ok_or_else(bad)?;
    if records.len() > 2048 {
        return Err(bad());
    }
    let mut config = Config::new();
    for packet in records {
        let Packet::Data(data) = packet else {
            return Err(bad());
        };
        let line = core::str::from_utf8(trim_newline(data)).map_err(|_| bad())?;
        if line.contains(['\0', '\r', '\n']) {
            return Err(bad());
        }
        let (key, value) = line.split_once('=').ok_or_else(bad)?;
        let (section, id, name) = Config::split_key(key).map_err(|_| bad())?;
        if !section.eq_ignore_ascii_case("bundle") || id == Some("") {
            return Err(bad());
        }
        config.add(section, id, name, value);
    }
    Ok(config)
}

/// A parsed v2 command request: the command name and its argument lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// The command name from the `command=<name>` line (e.g. `ls-refs`).
    pub name: String,
    /// The capability lines that preceded the delimiter (e.g. `object-format`,
    /// `agent`).
    pub capabilities: Vec<String>,
    /// The argument lines after the delimiter, trimmed of their trailing newline.
    pub args: Vec<String>,
}

impl Command {
    /// Parses a v2 request: `command=<name>` and capability lines, a delim-pkt,
    /// then argument lines, terminated by a flush.
    pub fn parse(packets: &[Packet]) -> Result<Self> {
        let mut name = None;
        let mut capabilities = Vec::new();
        let mut args = Vec::new();
        let mut after_delim = false;

        for packet in packets {
            match packet {
                Packet::Delim => after_delim = true,
                Packet::Flush => break,
                Packet::Data(d) => {
                    let line = trim_newline(d);
                    let text = String::from_utf8_lossy(line).to_string();
                    if after_delim {
                        args.push(text);
                    } else if let Some(cmd) = text.strip_prefix("command=") {
                        name = Some(cmd.to_string());
                    } else {
                        capabilities.push(text);
                    }
                }
                Packet::ResponseEnd => break,
            }
        }

        Ok(Command {
            name: name.ok_or_else(|| Error::Protocol("v2: request has no command".into()))?,
            capabilities,
            args,
        })
    }

    /// Whether an argument line equal to `arg` is present.
    pub fn has_arg(&self, arg: &str) -> bool {
        self.args.iter().any(|a| a == arg)
    }
}

/// Builds the `ls-refs` response: one `"<oid> <name>"` line per ref (with
/// `symref-target:` / `peeled:` attributes when requested), terminated by a
/// flush.
///
/// `refs` are `(name, id, symref_target, peeled)` tuples. `symref_target` is the
/// target a symbolic ref points at (only emitted when the client asked for
/// `symrefs`); `peeled` is the commit an annotated tag dereferences to (only
/// emitted when the client asked to `peel`). Only refs whose name starts with one
/// of the request's `ref-prefix` args are included (all, if none given).
pub fn encode_ls_refs_response(command: &Command, refs: &[LsRef]) -> Result<Vec<u8>> {
    let want_symrefs = command.has_arg("symrefs");
    let want_peel = command.has_arg("peel");
    let prefixes: Vec<&str> = command
        .args
        .iter()
        .filter_map(|a| a.strip_prefix("ref-prefix "))
        .collect();

    let mut out = Vec::new();
    for (name, id, symref, peeled) in refs {
        if !prefixes.is_empty() && !prefixes.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let mut line = alloc::format!("{} {name}", id.to_hex());
        if want_symrefs && let Some(target) = symref {
            line.push_str(&alloc::format!(" symref-target:{target}"));
        }
        if want_peel && let Some(p) = peeled {
            line.push_str(&alloc::format!(" peeled:{}", p.to_hex()));
        }
        line.push('\n');
        out.extend_from_slice(&pktline::encode_data(line.as_bytes())?);
    }
    out.extend_from_slice(&pktline::encode_control(&Packet::Flush));
    Ok(out)
}

/// The parsed arguments of a v2 `fetch` command.
#[derive(Debug, Clone, Default)]
pub struct FetchArgs {
    /// Object ids the client wants (`want <oid>` lines).
    pub wants: Vec<ObjectId>,
    /// Object ids the client already has (`have <oid>` lines).
    pub haves: Vec<ObjectId>,
    /// Whether the client sent `done` (negotiation is over; send the pack).
    pub done: bool,
    /// Whether the client offered `thin-pack`.
    pub thin_pack: bool,
    /// Whether the client asked for `no-progress`.
    pub no_progress: bool,
    /// A `deepen <n>` request (shallow fetch), if present.
    pub deepen: Option<u32>,
    /// The client's existing shallow boundary (`shallow <oid>` lines).
    pub shallows: Vec<ObjectId>,
    /// An object `filter` spec for a partial clone, if present.
    pub filter: Option<String>,
    /// Ref names the client wants by name (`want-ref <refname>`), the `ref-in-want`
    /// capability. The server resolves each to an id and echoes a `wanted-refs`
    /// section.
    pub want_refs: Vec<String>,
    /// A `deepen-since <timestamp>` request (`--shallow-since`), if present.
    pub deepen_since: Option<i64>,
    /// `deepen-not <ref>` requests (`--shallow-exclude`).
    pub deepen_not: Vec<String>,
    /// Whether `deepen` counts from the client's current shallow boundary
    /// (`deepen-relative`, i.e. `fetch --deepen`).
    pub deepen_relative: bool,
}

impl FetchArgs {
    /// Parses the argument lines of a `fetch` [`Command`].
    pub fn parse(algo: HashAlgo, command: &Command) -> Result<Self> {
        let mut args = FetchArgs::default();
        for line in &command.args {
            if let Some(oid) = line.strip_prefix("want ") {
                args.wants.push(ObjectId::from_hex(algo, oid.trim())?);
            } else if let Some(oid) = line.strip_prefix("have ") {
                args.haves.push(ObjectId::from_hex(algo, oid.trim())?);
            } else if let Some(oid) = line.strip_prefix("shallow ") {
                args.shallows.push(ObjectId::from_hex(algo, oid.trim())?);
            } else if let Some(since) = line.strip_prefix("deepen-since ") {
                args.deepen_since = Some(
                    since
                        .trim()
                        .parse()
                        .map_err(|_| Error::Protocol("v2 deepen-since: invalid time".into()))?,
                );
            } else if let Some(name) = line.strip_prefix("deepen-not ") {
                args.deepen_not.push(name.trim().to_string());
            } else if line == "deepen-relative" {
                args.deepen_relative = true;
            } else if let Some(depth) = line.strip_prefix("deepen ") {
                args.deepen = Some(
                    depth
                        .trim()
                        .parse()
                        .map_err(|_| Error::Protocol("v2 deepen: invalid depth".into()))?,
                );
            } else if let Some(spec) = line.strip_prefix("filter ") {
                args.filter = Some(spec.trim().to_string());
            } else if let Some(name) = line.strip_prefix("want-ref ") {
                args.want_refs.push(name.trim().to_string());
            } else if line == "done" {
                args.done = true;
            } else if line == "thin-pack" {
                args.thin_pack = true;
            } else if line == "no-progress" {
                args.no_progress = true;
            }
            // Unknown args (ofs-delta, include-tag, …) are accepted and ignored.
        }
        Ok(args)
    }
}

/// Wraps a built `pack` in the v2 `fetch` response: an `acknowledgments` section
/// is omitted (the client sent `done`), and the `packfile` section carries the
/// pack multiplexed over sideband channel 1, ended by a flush.
pub fn encode_fetch_response(pack: &[u8]) -> Result<Vec<u8>> {
    encode_fetch_response_with_shallow(&[], pack)
}

/// Like [`encode_fetch_response`], but precedes the `packfile` section with a
/// `shallow-info` section (`shallow <oid>` lines) when `shallow` is non-empty —
/// the v2 form of the shallow boundary announcement.
pub fn encode_fetch_response_with_shallow(shallow: &[ObjectId], pack: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    if !shallow.is_empty() {
        out.extend_from_slice(&pktline::encode_data(b"shallow-info\n")?);
        for oid in shallow {
            out.extend_from_slice(&pktline::encode_data(
                alloc::format!("shallow {}\n", oid.to_hex()).as_bytes(),
            )?);
        }
        // A delim-pkt separates one section from the next.
        out.extend_from_slice(&pktline::encode_control(&Packet::Delim));
    }
    // The packfile section header, then sideband-framed pack data (band 1).
    out.extend_from_slice(&pktline::encode_data(b"packfile\n")?);
    for chunk in pack.chunks(SIDEBAND_MAX_PAYLOAD) {
        let mut line = Vec::with_capacity(chunk.len() + 1);
        line.push(1); // sideband channel 1: pack data
        line.extend_from_slice(chunk);
        out.extend_from_slice(&pktline::encode_data(&line)?);
    }
    out.extend_from_slice(&pktline::encode_control(&Packet::Flush));
    Ok(out)
}

// ---- client side ----------------------------------------------------------

/// Parses a v2 capability advertisement (the discovery response), returning the
/// advertised capability lines. Errors if the greeting is not `version 2` — the
/// caller then falls back to the v0/v1 advertisement.
pub fn parse_capability_advertisement(packets: &[Packet]) -> Result<Vec<String>> {
    let mut caps = Vec::new();
    let mut saw_version = false;
    for packet in packets {
        match packet {
            Packet::Data(d) => {
                let line = String::from_utf8_lossy(trim_newline(d)).to_string();
                if !saw_version {
                    if line != "version 2" {
                        return Err(Error::Protocol("v2: advertisement is not version 2".into()));
                    }
                    saw_version = true;
                } else {
                    caps.push(line);
                }
            }
            Packet::Flush => break,
            _ => {}
        }
    }
    if !saw_version {
        return Err(Error::Protocol("v2: empty advertisement".into()));
    }
    Ok(caps)
}

/// Encodes a v2 command request: the `command=<name>` line, capability lines, a
/// delim-pkt, the argument lines, and a flush.
pub fn encode_command(name: &str, capabilities: &[String], args: &[String]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(&pktline::encode_data(
        alloc::format!("command={name}\n").as_bytes(),
    )?);
    for cap in capabilities {
        out.extend_from_slice(&pktline::encode_data(alloc::format!("{cap}\n").as_bytes())?);
    }
    out.extend_from_slice(&pktline::encode_control(&Packet::Delim));
    for arg in args {
        out.extend_from_slice(&pktline::encode_data(alloc::format!("{arg}\n").as_bytes())?);
    }
    out.extend_from_slice(&pktline::encode_control(&Packet::Flush));
    Ok(out)
}

/// Parses an `ls-refs` response (`"<oid> <name>[ symref-target:…][ peeled:…]"`
/// lines, flush-terminated) into `(name, id)` advertised refs. The `symref-target`
/// and `peeled` attributes are ignored here (the caller only needs name→id).
pub fn parse_ls_refs_response(
    algo: HashAlgo,
    packets: &[Packet],
) -> Result<Vec<super::AdvertisedRef>> {
    Ok(parse_ls_refs_advertisement(algo, packets)?.refs)
}

/// Parse the full v2 advertisement, preserving tag targets and HEAD's
/// symbolic target in the same form as a v0/v1 advertisement.
pub fn parse_ls_refs_advertisement(
    algo: HashAlgo,
    packets: &[Packet],
) -> Result<super::RefAdvertisement> {
    let mut peeled = alloc::collections::BTreeMap::new();
    let mut capabilities = super::Capabilities::new();
    let mut refs = Vec::new();
    for packet in packets {
        let line = match packet {
            Packet::Data(d) => trim_newline(d),
            Packet::Flush => break,
            _ => continue,
        };
        let text = core::str::from_utf8(line)
            .map_err(|_| Error::Protocol("v2 ls-refs: non-utf8 line".into()))?;
        let mut parts = text.split(' ');
        let (Some(oid), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if refs.len() >= super::MAX_ADVERTISED_REFS {
            return Err(Error::Protocol("v2 ls-refs: too many refs".into()));
        }
        for field in parts {
            if let Some(hex) = field.strip_prefix("peeled:")
                && name.starts_with("refs/tags/")
            {
                peeled.insert(name.to_string(), ObjectId::from_hex(algo, hex)?);
            }
            if let Some(target) = field.strip_prefix("symref-target:")
                && name == "HEAD"
            {
                capabilities.add_value("symref", &alloc::format!("HEAD:{target}"));
            }
        }
        if oid == "unborn" {
            continue;
        }
        refs.push(super::AdvertisedRef {
            name: name.to_string(),
            id: ObjectId::from_hex(algo, oid)?,
        });
    }
    Ok(super::RefAdvertisement {
        refs,
        peeled,
        capabilities,
        object_format: algo,
    })
}

/// Demultiplexes the `packfile` section of a v2 `fetch` response into the raw
/// pack. Any preceding `acknowledgments`/`shallow-info` section is skipped; after
/// the `packfile` header, sideband channel-1 data is the pack, channel 2 is
/// progress (discarded), and channel 3 is a fatal error (surfaced).
pub fn parse_fetch_response(packets: &[Packet]) -> Result<Vec<u8>> {
    Ok(parse_fetch_response_full(HashAlgo::Sha1, packets)?.1)
}

/// Like [`parse_fetch_response`], but also returns the `shallow <oid>` boundary
/// from any `shallow-info` section (empty for a non-shallow fetch). `algo` parses
/// the shallow ids.
pub fn parse_fetch_response_full(
    algo: HashAlgo,
    packets: &[Packet],
) -> Result<(Vec<ObjectId>, Vec<u8>)> {
    let (shallow, _uris, pack) = parse_fetch_response_uris(algo, packets)?;
    Ok((shallow, pack))
}

/// Like [`parse_fetch_response_full`], but also returns the `packfile-uris`
/// section — the `(hash, uri)` pairs of packs the server offloaded for the
/// client to download and ingest alongside the inline pack. Empty when the
/// server sent everything inline.
#[allow(clippy::type_complexity)]
pub fn parse_fetch_response_uris(
    algo: HashAlgo,
    packets: &[Packet],
) -> Result<(Vec<ObjectId>, Vec<(String, String)>, Vec<u8>)> {
    let r = parse_fetch_response_sections(algo, packets)?;
    Ok((r.shallow, r.packfile_uris, r.pack))
}

/// Every section of a v2 `fetch` response a client acts on.
#[derive(Debug, Clone, Default)]
pub struct FetchResponse {
    /// `shallow <oid>` lines of the `shallow-info` section: new boundary
    /// commits.
    pub shallow: Vec<ObjectId>,
    /// `unshallow <oid>` lines of the `shallow-info` section: commits that
    /// are no longer at the boundary (their parents are now sent).
    pub unshallow: Vec<ObjectId>,
    /// The `packfile-uris` section's `(hash, uri)` pairs.
    pub packfile_uris: Vec<(String, String)>,
    /// The inline packfile (sideband channel 1 of the `packfile` section).
    pub pack: Vec<u8>,
}

/// Parses a v2 `fetch` response into its [`FetchResponse`] sections. Errors on
/// a sideband error (channel 3) or a response without a `packfile` section.
pub fn parse_fetch_response_sections(algo: HashAlgo, packets: &[Packet]) -> Result<FetchResponse> {
    let mut in_packfile = false;
    let mut in_uris = false;
    let mut shallow = Vec::new();
    let mut unshallow = Vec::new();
    let mut uris: Vec<(String, String)> = Vec::new();
    let mut pack = Vec::new();
    for packet in packets {
        let data = match packet {
            // A delim (or flush) ends the current non-pack section.
            Packet::Delim => {
                in_uris = false;
                continue;
            }
            Packet::Data(d) => d,
            _ => continue,
        };
        if !in_packfile {
            let line = trim_newline(data);
            if line == b"packfile" {
                in_packfile = true;
            } else if line == b"packfile-uris" {
                in_uris = true;
            } else if in_uris {
                // A `<hash> <uri>` line: split on the first space.
                let text = core::str::from_utf8(line)
                    .map_err(|_| Error::Protocol("v2 packfile-uris: non-utf8".into()))?;
                if let Some((hash, uri)) = text.split_once(' ') {
                    uris.push((hash.trim().to_string(), uri.trim().to_string()));
                }
            } else if let Some(oid) = line.strip_prefix(b"shallow ") {
                let text = core::str::from_utf8(oid)
                    .map_err(|_| Error::Protocol("v2 shallow: non-utf8".into()))?;
                shallow.push(ObjectId::from_hex(algo, text.trim())?);
            } else if let Some(oid) = line.strip_prefix(b"unshallow ") {
                let text = core::str::from_utf8(oid)
                    .map_err(|_| Error::Protocol("v2 unshallow: non-utf8".into()))?;
                unshallow.push(ObjectId::from_hex(algo, text.trim())?);
            }
            continue;
        }
        match data.first() {
            Some(1) => pack.extend_from_slice(&data[1..]),
            Some(2) => {} // progress
            Some(3) => {
                return Err(Error::Protocol(alloc::format!(
                    "v2 fetch error: {}",
                    String::from_utf8_lossy(&data[1..])
                )));
            }
            _ => {}
        }
    }
    if !in_packfile {
        return Err(Error::Protocol(
            "v2 fetch: response had no packfile section".into(),
        ));
    }
    Ok(FetchResponse {
        shallow,
        unshallow,
        packfile_uris: uris,
        pack,
    })
}

/// Encodes a full v2 `fetch` response from its sections.
///
/// When `acknowledgments` is `Some`, an `acknowledgments` section is emitted
/// (an `ACK <oid>` per common object, or `NAK`, then `ready` — puregit completes
/// negotiation in one round, so it is always ready). A `shallow-info` section
/// follows when there is any `shallow`/`unshallow` boundary. The `packfile`
/// section (sideband) always comes last. Sections are delim-separated; the
/// response ends with a flush.
pub fn encode_fetch_sections(
    acknowledgments: Option<&[ObjectId]>,
    shallow: &[ObjectId],
    unshallow: &[ObjectId],
    wanted_refs: &[(ObjectId, String)],
    packfile_uris: &[(String, String)],
    pack: &[u8],
) -> Result<Vec<u8>> {
    let mut out = encode_fetch_header(
        acknowledgments,
        shallow,
        unshallow,
        wanted_refs,
        packfile_uris,
    )?;
    for chunk in pack.chunks(SIDEBAND_MAX_PAYLOAD) {
        let mut line = Vec::with_capacity(chunk.len() + 1);
        line.push(1);
        line.extend_from_slice(chunk);
        out.extend_from_slice(&pktline::encode_data(&line)?);
    }
    out.extend_from_slice(&pktline::encode_control(&Packet::Flush));
    Ok(out)
}

/// Encode all sections up to and including the packfile section header.
/// Follow it with sideband packets and a flush, as in [`encode_fetch_sections`].
pub fn encode_fetch_header(
    acknowledgments: Option<&[ObjectId]>,
    shallow: &[ObjectId],
    unshallow: &[ObjectId],
    wanted_refs: &[(ObjectId, String)],
    packfile_uris: &[(String, String)],
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    if let Some(common) = acknowledgments {
        out.extend_from_slice(&pktline::encode_data(b"acknowledgments\n")?);
        if common.is_empty() {
            out.extend_from_slice(&pktline::encode_data(b"NAK\n")?);
        } else {
            for oid in common {
                out.extend_from_slice(&pktline::encode_data(
                    alloc::format!("ACK {}\n", oid.to_hex()).as_bytes(),
                )?);
            }
        }
        out.extend_from_slice(&pktline::encode_data(b"ready\n")?);
        out.extend_from_slice(&pktline::encode_control(&Packet::Delim));
    }
    if !shallow.is_empty() || !unshallow.is_empty() {
        out.extend_from_slice(&pktline::encode_data(b"shallow-info\n")?);
        for oid in shallow {
            out.extend_from_slice(&pktline::encode_data(
                alloc::format!("shallow {}\n", oid.to_hex()).as_bytes(),
            )?);
        }
        for oid in unshallow {
            out.extend_from_slice(&pktline::encode_data(
                alloc::format!("unshallow {}\n", oid.to_hex()).as_bytes(),
            )?);
        }
        out.extend_from_slice(&pktline::encode_control(&Packet::Delim));
    }
    if !wanted_refs.is_empty() {
        // The `wanted-refs` section resolves each `want-ref` to `<oid> <name>`.
        out.extend_from_slice(&pktline::encode_data(b"wanted-refs\n")?);
        for (oid, name) in wanted_refs {
            out.extend_from_slice(&pktline::encode_data(
                alloc::format!("{} {name}\n", oid.to_hex()).as_bytes(),
            )?);
        }
        out.extend_from_slice(&pktline::encode_control(&Packet::Delim));
    }
    if !packfile_uris.is_empty() {
        // The `packfile-uris` section offloads some packs to URLs the client
        // downloads itself: one `<hash> <uri>` line each (the hash names the
        // downloaded pack so the client can verify it).
        out.extend_from_slice(&pktline::encode_data(b"packfile-uris\n")?);
        for (hash, uri) in packfile_uris {
            out.extend_from_slice(&pktline::encode_data(
                alloc::format!("{hash} {uri}\n").as_bytes(),
            )?);
        }
        out.extend_from_slice(&pktline::encode_control(&Packet::Delim));
    }
    out.extend_from_slice(&pktline::encode_data(b"packfile\n")?);
    Ok(out)
}

/// Strips a single trailing `\n` from a line, if present.
fn trim_newline(line: &[u8]) -> &[u8] {
    match line.strip_suffix(b"\n") {
        Some(rest) => rest,
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_advertisement_announces_v2_and_commands() {
        let bytes = capability_advertisement(HashAlgo::Sha1).unwrap();
        let packets = pktline::decode_all(&bytes).unwrap();
        let lines: Vec<String> = packets
            .iter()
            .filter_map(|p| match p {
                Packet::Data(d) => Some(String::from_utf8_lossy(trim_newline(d)).to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(lines[0], "version 2");
        assert!(lines.iter().any(|l| l == "ls-refs=unborn"));
        assert!(
            lines
                .iter()
                .any(|l| l == "fetch=shallow filter ref-in-want packfile-uris")
        );
        assert!(lines.iter().any(|l| l == "object-format=sha1"));
    }

    #[test]
    fn parses_a_command_with_caps_and_args() {
        let mut req = Vec::new();
        req.extend(pktline::encode_data(b"command=fetch\n").unwrap());
        req.extend(pktline::encode_data(b"object-format=sha1\n").unwrap());
        req.extend(pktline::encode_control(&Packet::Delim));
        req.extend(
            pktline::encode_data(b"want 1111111111111111111111111111111111111111\n").unwrap(),
        );
        req.extend(pktline::encode_data(b"done\n").unwrap());
        req.extend(pktline::encode_control(&Packet::Flush));

        let cmd = Command::parse(&pktline::decode_all(&req).unwrap()).unwrap();
        assert_eq!(cmd.name, "fetch");
        assert!(cmd.capabilities.iter().any(|c| c == "object-format=sha1"));
        assert!(cmd.has_arg("done"));

        let args = FetchArgs::parse(HashAlgo::Sha1, &cmd).unwrap();
        assert_eq!(args.wants.len(), 1);
        assert!(args.done);
    }

    #[test]
    fn ls_refs_filters_by_prefix_and_adds_attrs() {
        let mut req = Vec::new();
        req.extend(pktline::encode_data(b"command=ls-refs\n").unwrap());
        req.extend(pktline::encode_control(&Packet::Delim));
        req.extend(pktline::encode_data(b"symrefs\n").unwrap());
        req.extend(pktline::encode_data(b"ref-prefix refs/heads/\n").unwrap());
        req.extend(pktline::encode_control(&Packet::Flush));
        let cmd = Command::parse(&pktline::decode_all(&req).unwrap()).unwrap();

        let id = ObjectId::from_hex(HashAlgo::Sha1, &"a".repeat(40)).unwrap();
        let refs = alloc::vec![
            (
                "HEAD".to_string(),
                id,
                Some("refs/heads/main".to_string()),
                None
            ),
            ("refs/heads/main".to_string(), id, None, None),
            ("refs/tags/v1".to_string(), id, None, None),
        ];
        let resp = encode_ls_refs_response(&cmd, &refs).unwrap();
        let text = String::from_utf8_lossy(&resp);
        // HEAD is filtered out (doesn't match refs/heads/ prefix); main is kept;
        // the tag is filtered out.
        assert!(text.contains("refs/heads/main"));
        assert!(!text.contains("refs/tags/v1"));
        assert!(!text.contains("HEAD"));
    }

    #[test]
    fn client_parses_server_capability_advertisement() {
        let bytes = capability_advertisement(HashAlgo::Sha1).unwrap();
        let caps = parse_capability_advertisement(&pktline::decode_all(&bytes).unwrap()).unwrap();
        assert!(caps.iter().any(|c| c == "ls-refs=unborn"));
        assert!(
            caps.iter()
                .any(|c| c == "fetch=shallow filter ref-in-want packfile-uris")
        );
        // A v0/v1 advertisement (no `version 2`) is rejected so the caller falls
        // back.
        let v1 = pktline::encode_data(b"deadbeef refs/heads/main\n").unwrap();
        assert!(parse_capability_advertisement(&pktline::decode_all(&v1).unwrap()).is_err());
    }

    #[test]
    fn ls_refs_encode_then_parse_round_trips() {
        // Client encodes an ls-refs command; server parses it and answers; client
        // parses the answer back into refs.
        let caps = alloc::vec!["object-format=sha1".to_string()];
        let args = alloc::vec!["symrefs".to_string(), "ref-prefix refs/".to_string()];
        let request = encode_command("ls-refs", &caps, &args).unwrap();
        let cmd = Command::parse(&pktline::decode_all(&request).unwrap()).unwrap();
        assert_eq!(cmd.name, "ls-refs");

        let id = ObjectId::from_hex(HashAlgo::Sha1, &"b".repeat(40)).unwrap();
        let refs = alloc::vec![
            ("refs/heads/main".to_string(), id, None, None),
            ("refs/tags/v1".to_string(), id, None, None),
        ];
        let response = encode_ls_refs_response(&cmd, &refs).unwrap();
        let parsed =
            parse_ls_refs_response(HashAlgo::Sha1, &pktline::decode_all(&response).unwrap())
                .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "refs/heads/main");
        assert_eq!(parsed[0].id, id);
    }

    #[test]
    fn client_demuxes_the_fetch_packfile_section() {
        let response = encode_fetch_response(b"PACKcontents").unwrap();
        let pack = parse_fetch_response(&pktline::decode_all(&response).unwrap()).unwrap();
        assert_eq!(pack, b"PACKcontents");

        // A response with no packfile section is an error.
        let empty = pktline::encode_control(&Packet::Flush);
        assert!(parse_fetch_response(&pktline::decode_all(&empty).unwrap()).is_err());
    }

    #[test]
    fn packfile_uris_section_round_trips() {
        let uris = alloc::vec![
            (
                "aaaa".to_string(),
                "https://cdn.example/pack-aaaa.pack".to_string()
            ),
            (
                "bbbb".to_string(),
                "https://cdn.example/pack-bbbb.pack".to_string()
            ),
        ];
        let resp = encode_fetch_sections(None, &[], &[], &[], &uris, b"PACKmain").unwrap();
        let (_shallow, parsed_uris, pack) =
            parse_fetch_response_uris(HashAlgo::Sha1, &pktline::decode_all(&resp).unwrap())
                .unwrap();
        assert_eq!(pack, b"PACKmain");
        assert_eq!(parsed_uris, uris);

        // With no offloaded packs the section is absent and the list is empty.
        let plain = encode_fetch_sections(None, &[], &[], &[], &[], b"PACKx").unwrap();
        let (_s, no_uris, _p) =
            parse_fetch_response_uris(HashAlgo::Sha1, &pktline::decode_all(&plain).unwrap())
                .unwrap();
        assert!(no_uris.is_empty());
    }

    #[test]
    fn fetch_response_wraps_pack_in_sideband() {
        let resp = encode_fetch_response(b"PACKDATA").unwrap();
        let packets = pktline::decode_all(&resp).unwrap();
        // First a "packfile" header line, then a band-1 data line carrying it.
        assert_eq!(packets[0], Packet::Data(b"packfile\n".to_vec()));
        match &packets[1] {
            Packet::Data(d) => {
                assert_eq!(d[0], 1);
                assert_eq!(&d[1..], b"PACKDATA");
            }
            other => panic!("expected sideband data, got {other:?}"),
        }
        assert_eq!(packets.last(), Some(&Packet::Flush));
    }

    #[test]
    fn fetch_response_sections_include_unshallow() {
        let (a, b) = (
            ObjectId::from_hex(HashAlgo::Sha1, &"a".repeat(40)).unwrap(),
            ObjectId::from_hex(HashAlgo::Sha1, &"b".repeat(40)).unwrap(),
        );
        let bytes = encode_fetch_sections(None, &[a], &[b], &[], &[], b"PACKdata").unwrap();
        let resp =
            parse_fetch_response_sections(HashAlgo::Sha1, &pktline::decode_all(&bytes).unwrap())
                .unwrap();
        assert_eq!(resp.shallow, [a]);
        assert_eq!(resp.unshallow, [b]);
        assert_eq!(resp.pack, b"PACKdata");
    }
}
