//! Client porcelain — fetch and clone over a [`Transport`].
//!
//! This drives the sans-IO [`crate::protocol`] negotiation against a concrete
//! [`Transport`] (HTTP, SSH, or the in-process local transport) and applies the
//! result to a local [`Repository`]: discover the remote's refs, ask for the
//! objects we lack, ingest the returned pack, and report what was advertised so
//! the caller can update refs.
//!
//! [`fetch`] is the single-round fetch (send all wants and our current haves,
//! then `done`) that a clone uses; [`fetch_negotiated`] runs the multi-round
//! `have` negotiation; [`fetch_update`] maps refs to `refs/remotes/<remote>/*`
//! and `refs/tags/*` (with optional pruning); [`clone`] composes `init` +
//! `fetch` + ref setup + checkout.

use alloc::vec::Vec;
use std::path::Path;

use crate::error::{Error, Result};
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::protocol::{AdvertisedRef, FetchRequest, pktline};
use crate::refs::Reference;
use crate::repository::Repository;
pub use crate::server::{LocalTransport, ReceiveHookFactory, ReceiveHooks, TransactionPhase};
use crate::transport::{Service, Transport};

/// Upper bound on the number of receiver-held objects offered as thin-pack
/// `REF_DELTA` bases when pushing. Bounds the delta search so a push against a
/// large remote stays cheap; a modified object usually deltas well against a
/// recent base, so a generous cap captures nearly all the benefit.
const MAX_THIN_PACK_BASES: usize = 2000;

/// What a [`fetch`] retrieved: the remote's advertised refs and how many objects
/// were ingested.
#[derive(Debug, Clone)]
pub struct FetchOutcome {
    /// Every ref the remote advertised (name → id), for the caller to map into
    /// local refs (e.g. remote-tracking branches, or a clone's refs).
    pub refs: Vec<AdvertisedRef>,
    /// The number of objects received and stored.
    pub received_objects: usize,
}

/// Fetches missing objects for the remote's advertised refs into `repo`.
///
/// Discovers the remote refs, requests every advertised id the local object
/// store lacks (bounded by the ids we already have), ingests the returned pack,
/// and returns the advertisement. Does **not** update any refs — the caller
/// decides how to map remote refs onto local ones (see [`clone`]).
pub fn fetch(repo: &mut Repository, transport: &mut dyn Transport) -> Result<FetchOutcome> {
    fetch_with_depth(repo, transport, None)
}

/// Like [`fetch`], but truncates history to `depth` commits per ref (a shallow
/// clone/fetch) when `depth` is `Some`.
///
/// The server's shallow boundary is recorded in `.git/shallow` so later history
/// walks stop there rather than erroring on the deliberately-absent parents. A
/// `depth` of `None` is an ordinary full fetch.
pub fn fetch_with_depth(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    depth: Option<u32>,
) -> Result<FetchOutcome> {
    do_fetch(repo, transport, depth, None)
}

/// Like [`fetch`], but requests an object `filter` (a partial clone, e.g.
/// `blob:none`): the server omits the filtered objects and the caller fetches
/// them lazily later via [`fetch_objects`]. `None` is an ordinary full fetch.
pub fn fetch_with_filter(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    filter: Option<String>,
) -> Result<FetchOutcome> {
    do_fetch(repo, transport, None, filter)
}

/// The shared fetch driver behind [`fetch`], [`fetch_with_depth`], and
/// [`fetch_with_filter`].
fn do_fetch(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    depth: Option<u32>,
    filter: Option<String>,
) -> Result<FetchOutcome> {
    let advert = transport.discover(Service::UploadPack)?;

    fetch_advertised(repo, transport, advert, depth, filter)
}

/// Fetch a selection from an advertisement already read on this connection.
/// Retain just the wanted refs before calling. This keeps fetch refspecs and
/// single-branch clones from downloading unrelated history.
pub fn fetch_advertised(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    advert: crate::protocol::RefAdvertisement,
    depth: Option<u32>,
    filter: Option<String>,
) -> Result<FetchOutcome> {
    fetch_advertised_with_tags(repo, transport, advert, depth, filter, false)
}

/// Fetch selected refs, optionally requesting `include-tag` from the server.
/// This adds tag objects for the history actually transferred. The caller
/// decides which of the advertised tag refs to create after ingestion.
pub fn fetch_advertised_with_tags(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    advert: crate::protocol::RefAdvertisement,
    depth: Option<u32>,
    filter: Option<String>,
    include_tags: bool,
) -> Result<FetchOutcome> {
    transport.check_fetch(repo)?;
    if advert.object_format != repo.algo() {
        return Err(Error::Protocol("mismatched object format".into()));
    }
    // Deepening an existing shallow repository re-requests the same tips it
    // already holds (to receive their now-missing ancestors), so a shallow
    // deepen wants every advertised ref even when present; an ordinary fetch
    // wants only the refs it lacks.
    let deepening = depth.is_some() && !repo.shallow()?.is_empty();
    let mut wants: Vec<ObjectId> = advert
        .refs
        .iter()
        .filter(|r| !r.id.is_zero() && (deepening || !repo.objects().contains(&r.id)))
        .map(|r| r.id)
        .collect();

    wants.sort_unstable();
    wants.dedup();
    if wants.is_empty() {
        return Ok(FetchOutcome {
            refs: advert.refs,
            received_objects: 0,
        });
    }

    let haves: Vec<ObjectId> = repo.refs().list()?.into_values().collect();

    let mut req = FetchRequest {
        wants,
        haves,
        deepen: depth,
        // When deepening an already-shallow repository, tell the server our
        // current boundary so it does not re-send what we have.
        shallows: repo.shallow()?,
        filter,
        ..Default::default()
    };
    // Request only capabilities the server actually advertised (the negotiated
    // intersection of our preferences with its offer), then echo our
    // object-format so a SHA-256 exchange is unambiguous.
    let partial = req.filter.is_some() || repo.config()?.is_partial_clone();
    let flags: &[&str] = if partial {
        &["ofs-delta", "multi_ack", "side-band-64k"]
    } else {
        &["ofs-delta", "multi_ack", "side-band-64k", "thin-pack"]
    };
    req.capabilities = advert.capabilities.negotiate_flags(flags);
    if include_tags && advert.capabilities.has("include-tag") {
        req.capabilities.add_flag("include-tag");
    }
    // A `filter` line is only legal once the `filter` capability is
    // negotiated; a server that does not offer it cannot filter, so (like
    // git) fall back to an unfiltered fetch rather than send it.
    if req.filter.is_some() {
        if advert.capabilities.has("filter") {
            req.capabilities.add_flag("filter");
        } else {
            req.filter = None;
        }
    }
    req.capabilities
        .add_value("object-format", repo.algo().name());

    let sideband = req.capabilities.has("side-band-64k");
    let request = req.encode()?;
    let received_objects = receive_pack(repo, transport, &request, sideband, depth.is_some())?;
    Ok(FetchOutcome {
        refs: advert.refs,
        received_objects,
    })
}

/// Fetches a specific set of objects by id and ingests them — the on-demand
/// backfill a partial (promisor) clone uses to obtain the objects its `filter`
/// omitted.
///
/// Objects already present are dropped from the request; the server sends an
/// explicitly-wanted object even when it is reachable from a `have` (so a blob a
/// filtered clone lacks is retrievable). Returns the number of objects received.
pub fn fetch_objects(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    wants: &[ObjectId],
) -> Result<usize> {
    let wanted: Vec<ObjectId> = wants
        .iter()
        .copied()
        .filter(|id| !repo.objects().contains(id))
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }

    let advert = transport.discover(Service::UploadPack)?;
    if advert.object_format != repo.algo() || wanted.iter().any(|id| id.algo() != repo.algo()) {
        return Err(Error::Protocol("mismatched object format".into()));
    }
    let haves: Vec<ObjectId> = repo.refs().list()?.into_values().collect();
    let mut req = FetchRequest {
        wants: wanted,
        haves,
        ..Default::default()
    };
    // A promisor clone can lack any tree or blob under the commit tips
    // it advertises. They are unsafe external delta bases for this request.
    req.capabilities = advert
        .capabilities
        .negotiate_flags(&["ofs-delta", "side-band-64k"]);
    req.capabilities
        .add_value("object-format", repo.algo().name());

    let sideband = req.capabilities.has("side-band-64k");
    receive_pack(repo, transport, &req.encode()?, sideband, false)
}

/// An upper bound on backfill rounds, so a server that keeps failing to deliver
/// a requested object cannot spin the promisor loop forever.
const MAX_BACKFILL_ROUNDS: usize = 64;

/// Backfills every object reachable from tree `tree_id` that the local
/// (partial/promisor) clone is missing, fetching them from `transport` in
/// batched rounds until the tree's closure is complete. Returns the total number
/// of objects received.
///
/// A `--filter` clone omits some objects (e.g. every blob under `blob:none`);
/// this walks the tree as far as the present objects allow, fetches the missing
/// ones ([`walk::missing_tree_objects`](crate::walk::missing_tree_objects) →
/// [`fetch_objects`]), and repeats — so a newly-arrived subtree's own children
/// are discovered on the next round. Each round transfers a whole batch, not one
/// object at a time. Used by [`checkout_tree`] to materialize a partial clone's
/// working tree.
pub fn backfill_tree(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    tree_id: &ObjectId,
) -> Result<usize> {
    let mut total = 0;
    for _ in 0..MAX_BACKFILL_ROUNDS {
        let missing = crate::walk::missing_tree_objects(repo.objects(), tree_id)?;
        if missing.is_empty() {
            return Ok(total);
        }
        let received = fetch_objects(repo, transport, &missing)?;
        if received == 0 {
            // The server delivered none of the requested objects — it cannot
            // satisfy the closure, so stop rather than loop forever.
            return Err(Error::Protocol(
                "promisor backfill: remote did not provide the missing objects".into(),
            ));
        }
        total += received;
    }
    Err(Error::Protocol(
        "promisor backfill: exceeded the round limit".into(),
    ))
}

/// Checks out tree `tree_id` into `dest`, transparently backfilling any object
/// the (partial/promisor) clone is missing from `transport` first — so a
/// `--filter`ed working tree materializes without an explicit backfill call.
///
/// Equivalent to [`backfill_tree`] followed by
/// [`worktree::checkout_tree`](crate::worktree::checkout_tree); on a complete
/// (non-partial) clone the backfill is a no-op and this is a plain checkout.
pub fn checkout_tree(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    tree_id: &ObjectId,
    dest: &Path,
) -> Result<()> {
    backfill_tree(repo, transport, tree_id)?;
    crate::worktree::checkout_tree(repo, tree_id, dest)
}

/// The number of `have` lines offered per multi-round negotiation round.
const NEGOTIATION_BATCH: usize = 16;

/// An upper bound on the commits enumerated as negotiation `have`s, so a client
/// with very deep history does not offer an unbounded list.
const NEGOTIATION_HAVE_CAP: usize = 256;

/// Fetches through an explicit multi-round `have` negotiation
/// (`multi_ack_detailed`): the client offers its local history as `have`
/// batches until the server signals `ready` — it has found enough common
/// objects to build the pack — or the history is exhausted, then requests the
/// pack with `done`. Ingests the pack and returns the advertisement and the
/// number of objects received.
///
/// The plain [`fetch`] sends every ref tip as a `have` plus `done` in a single
/// round, which is already optimal when the haves are just the tips. This
/// variant drives the incremental negotiation git uses over a persistent
/// connection, and interoperates with a server that reveals common objects only
/// round by round. Each round re-sends the accumulated haves (the stateless-RPC
/// shape), so it works over a request/response transport.
pub fn fetch_negotiated(
    repo: &mut Repository,
    transport: &mut dyn Transport,
) -> Result<FetchOutcome> {
    let advert = transport.discover(Service::UploadPack)?;
    let wants: Vec<ObjectId> = advert
        .refs
        .iter()
        .filter(|r| !r.id.is_zero() && !repo.objects().contains(&r.id))
        .map(|r| r.id)
        .collect();
    if wants.is_empty() {
        return Ok(FetchOutcome {
            refs: advert.refs,
            received_objects: 0,
        });
    }

    // The local history, most-recent first, offered as the negotiation `have`s.
    let tips: Vec<ObjectId> = repo.refs().list()?.into_values().collect();
    let haves = local_history(repo, &tips);

    let mut capabilities = advert.capabilities.negotiate_flags(&[
        "multi_ack_detailed",
        "multi_ack",
        "ofs-delta",
        "side-band-64k",
        "thin-pack",
    ]);
    capabilities.add_value("object-format", repo.algo().name());
    let sideband = capabilities.has("side-band-64k");

    // Negotiation rounds: grow the offered `have` set until the server is ready
    // (or we run out of history).
    let mut offered: Vec<ObjectId> = Vec::new();
    let mut idx = 0;
    while idx < haves.len() {
        let end = (idx + NEGOTIATION_BATCH).min(haves.len());
        offered.extend_from_slice(&haves[idx..end]);
        idx = end;
        let req = FetchRequest {
            wants: wants.clone(),
            haves: offered.clone(),
            capabilities: capabilities.clone(),
            ..Default::default()
        };
        let resp = transport.exchange(Service::UploadPack, &req.encode_negotiation()?)?;
        if response_signals_ready(&resp)? {
            break;
        }
    }

    // Final round: request the pack with `done`.
    let req = FetchRequest {
        wants,
        haves: offered,
        capabilities,
        done: true,
        ..Default::default()
    };
    let received_objects = receive_pack(repo, transport, &req.encode()?, sideband, false)?;
    Ok(FetchOutcome {
        refs: advert.refs,
        received_objects,
    })
}

fn receive_pack(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    request: &[u8],
    sideband: bool,
    shallow: bool,
) -> Result<usize> {
    let mut updates = (Vec::new(), Vec::new());
    let received = if let Some(stream) = transport.upload_pack_stream(request)? {
        use std::io::Read;
        let (limit, promisor) = repo.fetch_settings()?;
        let (inline, offloaded) = repo.prepare_pack_group(
            |out| {
                let info = stream_pack(stream, out, repo.algo(), sideband)?;
                updates = info.shallow;
                let mut remaining = crate::transport::stream::MAX_RESPONSE_BYTES;
                let mut packs = Vec::with_capacity(info.uris.len());
                for (expected, uri) in info.uris {
                    let mut body = transport.packfile_uri_stream(&uri)?.take(remaining + 1);
                    let pack = repo.prepare_pack(
                        |file| {
                            let size = std::io::copy(&mut body, file)?;
                            remaining = remaining.checked_sub(size).ok_or_else(|| {
                                Error::Protocol("offloaded packs exceeded size limit".into())
                            })?;
                            Ok(())
                        },
                        false,
                    )?;
                    // Indexing verified the pack trailer. Independently bind it
                    // to the hash announced by the original upload-pack server.
                    if pack.pack.hash != expected && pack.pack.file_digest()? != expected {
                        return Err(Error::Protocol(
                            "packfile-uris: announced hash mismatch".into(),
                        ));
                    }
                    packs.push(pack);
                }
                Ok(packs)
            },
            true,
        )?;
        let mut count = 0;
        for pack in offloaded.into_iter().chain([inline]) {
            count += repo.install_prepared(pack, limit, promisor)?.1.len();
        }
        count
    } else {
        // Buffered transports can also return concatenated independent packs.
        let response = transport.exchange(Service::UploadPack, request)?;
        if shallow {
            updates = parse_shallow_updates(repo.algo(), &response)?;
        }
        if sideband {
            repo.ingest_fetch(&demux_sideband_pack(&response)?)?.len()
        } else {
            repo.ingest_fetch(strip_to_pack(&response)?)?.len()
        }
    };
    if shallow {
        let (add, remove) = updates;
        let mut boundary: alloc::collections::BTreeSet<ObjectId> =
            repo.shallow()?.into_iter().collect();
        boundary.extend(add);
        for oid in &remove {
            boundary.remove(oid);
        }
        repo.write_shallow(&boundary.into_iter().collect::<Vec<_>>())?;
    }

    transport.check_received(repo)?;
    Ok(received)
}

#[derive(Debug, Default)]
struct StreamInfo {
    shallow: (Vec<ObjectId>, Vec<ObjectId>),
    uris: Vec<(ObjectId, String)>,
}

/// Drain a single v0/v1 or v2 stream. Retain only the current packet and shallow
/// boundaries. On an error after band 1 the receiver discards the staged file.
fn stream_pack(
    input: impl std::io::Read,
    out: &mut dyn std::io::Write,
    algo: crate::oid::HashAlgo,
    mut sideband: bool,
) -> Result<StreamInfo> {
    use crate::transport::stream::MAX_RESPONSE_BYTES;
    use std::io::{BufReader, Read};
    let mut input = BufReader::new(input).take(MAX_RESPONSE_BYTES + 1);
    let mut payload = Vec::new();
    let mut started = false;
    let mut info = StreamInfo::default();
    let mut in_uris = false;
    let mut prefix = [0u8; 4];
    let mut n = 0;
    loop {
        input.read_exact(&mut prefix)?;
        if &prefix == b"PACK" && !sideband {
            out.write_all(&prefix)?;
            std::io::copy(&mut input, out)?;
            if input.limit() == 0 {
                return Err(Error::Protocol("response exceeded size limit".into()));
            }
            return Ok(info);
        }
        if !started && n >= MAX_PREPACK_PKTLINES {
            return Err(Error::Protocol("too many pre-pack pkt-lines".into()));
        }
        n += 1;
        if input.limit() == 0 {
            return Err(Error::Protocol("response exceeded size limit".into()));
        }
        let len = pktline::parse_len_prefix(&prefix)? as usize;
        match len {
            0 if started => return Ok(info),
            0..=2 => {
                in_uris = false;
                continue;
            }
            4..=pktline::MAX_PKTLINE_LEN => {}
            _ => return Err(Error::Protocol("invalid upload-pack packet length".into())),
        }
        payload.resize(len - 4, 0);
        input.read_exact(&mut payload)?;
        if let Some(error) = payload.strip_prefix(b"ERR ") {
            return Err(Error::Protocol(format!(
                "remote error: {}",
                String::from_utf8_lossy(error).trim_end()
            )));
        }
        // A v2 fetch response is divided into named sections. Shallow
        // updates have the same wire format as v0, but the packfile section
        // always uses sidebands, even when none were requested.
        if in_uris {
            // Bound both directory handles and the memory for pending
            // indexes. A line contains only the hash and one URL.
            if info.uris.len() >= 256 || payload.len() > 8192 {
                return Err(Error::Protocol(
                    "packfile-uris section exceeds limits".into(),
                ));
            }
            let bad = || Error::Protocol("invalid packfile-uris entry".into());
            let (hash, uri) = core::str::from_utf8(payload.strip_suffix(b"\n").unwrap_or(&payload))
                .ok()
                .and_then(|s| s.split_once(' '))
                .ok_or_else(bad)?;
            if uri.is_empty() || uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(bad());
            }
            let id = ObjectId::from_hex(algo, hash).map_err(|_| bad())?;
            info.uris.push((id, uri.to_string()));
            continue;
        }
        if !started && payload.trim_ascii_end() == b"packfile-uris" {
            in_uris = true;
            continue;
        }
        if !started && payload.trim_ascii_end() == b"packfile" {
            sideband = true;
            continue;
        }
        match payload.first() {
            Some(1) if sideband => {
                started = true;
                out.write_all(&payload[1..])?;
            }
            Some(2) if sideband => {}
            Some(3) if sideband => {
                return Err(Error::Protocol(format!(
                    "upload-pack sideband error: {}",
                    String::from_utf8_lossy(&payload[1..])
                )));
            }
            _ if started => return Err(Error::Protocol("unexpected upload-pack sideband".into())),
            _ => {
                if let Some(rest) = payload.strip_prefix(b"shallow ") {
                    info.shallow.0.push(parse_oid_line(algo, rest)?);
                } else if let Some(rest) = payload.strip_prefix(b"unshallow ") {
                    info.shallow.1.push(parse_oid_line(algo, rest)?);
                }
            }
        }
    }
}

/// Enumerates the local commit history from `tips`, most-recent first, capped at
/// [`NEGOTIATION_HAVE_CAP`] — the `have` candidates for a multi-round fetch.
fn local_history(repo: &Repository, tips: &[ObjectId]) -> Vec<ObjectId> {
    let mut out = Vec::new();
    for step in crate::walk::RevWalk::new(repo.objects(), tips) {
        match step {
            Ok((id, _)) => out.push(id),
            Err(_) => break,
        }
        if out.len() >= NEGOTIATION_HAVE_CAP {
            break;
        }
    }
    out
}

/// Whether an upload-pack negotiation response acknowledges an object with the
/// `ready` flag (`ACK <oid> ready`) — the server's signal that it can build the
/// pack, so the client should stop offering `have`s and send `done`.
fn response_signals_ready(response: &[u8]) -> Result<bool> {
    use crate::protocol::pktline::Packet;
    let mut off = 0;
    while off < response.len() {
        match pktline::decode(&response[off..])? {
            Some((Packet::Data(d), n)) => {
                if n == 0 {
                    break;
                }
                let line = trim_ascii_end(&d);
                if line.starts_with(b"ACK ") && line.ends_with(b" ready") {
                    return Ok(true);
                }
                off += n;
            }
            Some((_, n)) => {
                if n == 0 {
                    break;
                }
                off += n;
            }
            None => break,
        }
    }
    Ok(false)
}

/// Trims trailing ASCII whitespace (a pkt-line's `\n`) from `line`.
fn trim_ascii_end(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && line[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &line[..end]
}

/// Scans the leading pkt-lines of an upload-pack response for the
/// `shallow <oid>` / `unshallow <oid>` boundary updates (which precede the
/// `NAK`/pack), returning `(added, removed)` and stopping at the pack.
fn parse_shallow_updates(
    algo: crate::oid::HashAlgo,
    response: &[u8],
) -> Result<(Vec<ObjectId>, Vec<ObjectId>)> {
    let (mut add, mut remove) = (Vec::new(), Vec::new());
    let mut off = 0;
    let mut scanned = 0usize;
    while off < response.len() && scanned < MAX_PREPACK_PKTLINES {
        if response[off..].starts_with(b"PACK") {
            break;
        }
        match pktline::decode(&response[off..])? {
            Some((pktline::Packet::Data(d), n)) => {
                if let Some(rest) = d.strip_prefix(b"shallow ") {
                    add.push(parse_oid_line(algo, rest)?);
                } else if let Some(rest) = d.strip_prefix(b"unshallow ") {
                    remove.push(parse_oid_line(algo, rest)?);
                }
                off += n;
            }
            Some((_, n)) => off += n,
            None => break,
        }
        scanned += 1;
    }
    Ok((add, remove))
}

/// Parses an object id from a `shallow`/`unshallow` line's trailing bytes.
fn parse_oid_line(algo: crate::oid::HashAlgo, rest: &[u8]) -> Result<ObjectId> {
    let text =
        core::str::from_utf8(rest).map_err(|_| Error::Protocol("shallow: non-utf8".into()))?;
    ObjectId::from_hex(algo, text.trim())
}

/// Fetches from a remote and updates its remote-tracking refs.
///
/// Discovers and fetches missing objects, then maps each advertised branch to
/// `refs/remotes/<remote>/*` (per the standard fetch refspec) and copies tags to
/// `refs/tags/*`. When `prune` is set, remote-tracking refs under
/// `refs/remotes/<remote>/` that the remote no longer advertises are deleted
/// (`git fetch --prune`). Returns the number of objects received.
pub fn fetch_update(
    repo: &mut Repository,
    transport: &mut dyn Transport,
    remote: &str,
    prune: bool,
) -> Result<usize> {
    let outcome = fetch(repo, transport)?;
    let refspec = crate::remote::Remote::default_fetch(remote);

    // The set of remote-tracking refs the advertisement justifies keeping.
    let mut wanted: alloc::collections::BTreeSet<alloc::string::String> =
        alloc::collections::BTreeSet::new();
    for r in &outcome.refs {
        if r.name == "HEAD" || r.id.is_zero() {
            continue;
        }
        if let Some(tracking) = refspec.dst_for(&r.name) {
            repo.refs().update(&tracking, &Reference::Direct(r.id))?;
            wanted.insert(tracking);
        } else if r.name.starts_with("refs/tags/") {
            repo.refs().update(&r.name, &Reference::Direct(r.id))?;
        }
    }

    if prune {
        let prefix = alloc::format!("refs/remotes/{remote}/");
        let stale: Vec<alloc::string::String> = repo
            .refs()
            .list()?
            .into_keys()
            .filter(|name| name.starts_with(&prefix) && !wanted.contains(name))
            .collect();
        for name in stale {
            repo.refs().delete(&name)?;
        }
    }

    Ok(outcome.received_objects)
}

/// Clones the remote into a new repository at `dest`.
///
/// Initializes `dest`, fetches all objects, maps the remote's branches to
/// remote-tracking refs (`refs/remotes/origin/*`) and copies its tags, points
/// `HEAD`/the default branch at the remote's `HEAD`, and checks out the working
/// tree.
pub fn clone(dest: impl AsRef<Path>, transport: &mut dyn Transport) -> Result<Repository> {
    clone_with_depth(dest, transport, None)
}

/// Like [`clone`], but performs a shallow clone truncated to `depth` commits when
/// `depth` is `Some` (the equivalent of `git clone --depth`).
pub fn clone_with_depth(
    dest: impl AsRef<Path>,
    transport: &mut dyn Transport,
    depth: Option<u32>,
) -> Result<Repository> {
    // Peek the advertisement to learn the remote's object format, so the clone
    // is initialized with the matching algorithm (a SHA-256 remote is cloned as
    // SHA-256). `fetch` re-discovers below; the extra round-trip is acceptable
    // for a one-time clone.
    let algo = transport.discover(Service::UploadPack)?.object_format;
    let mut repo = Repository::init_with(dest.as_ref(), algo)?;
    let outcome = fetch_with_depth(&mut repo, transport, depth)?;

    // Determine the remote HEAD's target id (the ref it points at), to set our
    // default branch. The minimal advertisement carries HEAD as a ref entry.
    let head_id = outcome.refs.iter().find(|r| r.name == "HEAD").map(|r| r.id);

    // Apply the standard fetch layout: branches → refs/remotes/origin/*, tags
    // copied under refs/tags/* (the local refs/heads/<default> is created below
    // for the checked-out branch only).
    let origin_fetch = crate::remote::Remote::default_fetch("origin");
    for r in &outcome.refs {
        if r.name == "HEAD" || r.id.is_zero() {
            continue;
        }
        if let Some(tracking) = origin_fetch.dst_for(&r.name) {
            repo.refs().update(&tracking, &Reference::Direct(r.id))?;
        } else if r.name.starts_with("refs/tags/") {
            repo.refs().update(&r.name, &Reference::Direct(r.id))?;
        }
    }

    // Point the checked-out branch at the remote HEAD commit and check it out.
    if let Some(id) = head_id {
        // Prefer the branch whose tip equals HEAD; else default to refs/heads/main.
        let branch = outcome
            .refs
            .iter()
            .find(|r| r.id == id && r.name.starts_with("refs/heads/"))
            .map(|r| r.name.clone())
            .unwrap_or_else(|| "refs/heads/main".into());

        repo.refs()
            .update("HEAD", &Reference::Symbolic(branch.clone()))?;
        repo.refs().update(&branch, &Reference::Direct(id))?;

        if let crate::object::Object::Commit(commit) = repo.read_object(&id)? {
            crate::worktree::checkout_and_index(&repo, &commit.tree)?;
        }
    }

    Ok(repo)
}

/// Pushes a local ref to the remote.
///
/// Discovers the remote's current refs, builds the ref-update command (creating
/// or fast-forwarding `remote_ref` to the tip of `local_ref`), packs every
/// object the remote lacks, sends the command list plus the pack, and returns
/// the parsed report-status.
///
/// A push that the remote refuses is not an error: the reason is in the report,
/// for the ref or for the pack as a whole, so look at
/// [`ReportStatus::is_ok`](crate::protocol::ReportStatus::is_ok). If the remote
/// does not say what became of the ref, the report has it as failed.
pub fn push(
    repo: &Repository,
    transport: &mut dyn Transport,
    local_ref: &str,
    remote_ref: &str,
) -> Result<crate::protocol::ReportStatus> {
    let new = repo.refs().resolve(local_ref)?;

    // The remote's current value for the target ref (zero ⇒ it doesn't exist).
    let advert = transport.discover(Service::ReceivePack)?;
    let old = advert
        .refs
        .iter()
        .find(|r| r.name == remote_ref)
        .map(|r| r.id)
        .unwrap_or_else(|| ObjectId::zero(repo.algo()));

    if old == new {
        // Already up to date — report success without sending a pack.
        return Ok(crate::protocol::ReportStatus {
            unpack: Ok(()),
            refs: alloc::vec![crate::protocol::RefStatus::new(remote_ref.into(), Ok(()))],
        });
    }

    let commands = alloc::vec![crate::protocol::RefUpdateCommand {
        old,
        new,
        name: remote_ref.into()
    }];
    push_updates(repo, transport, &advert, commands, false)
}

/// Send updates in one exchange, using the advertised old tips as leases.
/// The caller selects the updates and applies its fast-forward policy. Missing
/// acknowledgements are reported as failures, even on a partial success.
pub fn push_updates(
    repo: &Repository,
    transport: &mut dyn Transport,
    advert: &crate::protocol::RefAdvertisement,
    commands: Vec<crate::protocol::RefUpdateCommand>,
    atomic: bool,
) -> Result<crate::protocol::ReportStatus> {
    push_with_options(repo, transport, advert, commands, atomic, &[])
}

/// As [`push_updates`], forwarding opaque push options to receive-pack in order.
/// These are only sent when supported by the advertised capabilities.
pub fn push_with_options(
    repo: &Repository,
    transport: &mut dyn Transport,
    advert: &crate::protocol::RefAdvertisement,
    commands: Vec<crate::protocol::RefUpdateCommand>,
    atomic: bool,
    options: &[String],
) -> Result<crate::protocol::ReportStatus> {
    push_with_signing(repo, transport, advert, commands, atomic, options, None)
}

/// As [`push_with_options`], optionally signing a push certificate. With a
/// signer the remote must advertise push-cert and signing must succeed.
/// No unsigned fallback is performed by this function.
pub fn push_with_signing(
    repo: &Repository,
    transport: &mut dyn Transport,
    advert: &crate::protocol::RefAdvertisement,
    commands: Vec<crate::protocol::RefUpdateCommand>,
    atomic: bool,
    options: &[String],
    signing: Option<&crate::protocol::PushSigning<'_>>,
) -> Result<crate::protocol::ReportStatus> {
    if !options.is_empty() && !advert.capabilities.has("push-options") {
        return Err(Error::Protocol(
            "the receiving end does not support push options".into(),
        ));
    }
    use crate::protocol::{PushRequest, RefStatus};
    if commands.is_empty() || advert.object_format != repo.algo() {
        return Err(Error::Protocol(
            "invalid push or mismatched object format".into(),
        ));
    }
    if atomic && !advert.capabilities.has("atomic") {
        return Err(Error::Protocol(
            "the receiving end does not support --atomic push".into(),
        ));
    }
    let remote: alloc::collections::BTreeMap<_, _> =
        advert.refs.iter().map(|r| (&r.name, r.id)).collect();
    let mut seen = alloc::collections::BTreeSet::new();
    for update in &commands {
        if !crate::refs::is_valid_ref_name(&update.name)
            || !update.name.starts_with("refs/")
            || !seen.insert(&update.name)
            || remote
                .get(&update.name)
                .copied()
                .unwrap_or_else(|| ObjectId::zero(repo.algo()))
                != update.old
        {
            return Err(Error::Protocol(alloc::format!(
                "invalid or stale update for {}",
                update.name
            )));
        }
    }
    let wants: Vec<_> = commands
        .iter()
        .map(|u| u.new)
        .filter(|id| !id.is_zero())
        .collect();
    let mut request = PushRequest {
        commands,
        ..Default::default()
    };
    // Ask for report-status only if the server offered it, and prefer
    // report-status-v2 when available.
    request.capabilities =
        advert
            .capabilities
            .negotiate_flags(&["report-status-v2", "report-status", "ofs-delta"]);
    request
        .capabilities
        .add_value("object-format", repo.algo().name());

    if atomic {
        request.capabilities.add_flag("atomic");
    }
    if !options.is_empty() {
        request.capabilities.add_flag("push-options");
    }
    let shallow: alloc::collections::BTreeSet<_> = repo.shallow()?.into_iter().collect();
    let mut bytes = Vec::new();
    for id in &shallow {
        bytes.extend(pktline::encode_data(
            alloc::format!("shallow {id}\n").as_bytes(),
        )?);
    }
    if let Some(signer) = signing {
        if !advert.capabilities.has("push-cert") {
            return Err(Error::Protocol(
                "the receiving end does not support --signed push".into(),
            ));
        }
        let nonce = advert.capabilities.get("push-cert").unwrap_or("");
        bytes.extend(request.encode_signed(options, nonce, signer)?);
    } else {
        bytes.extend(request.encode_with_options(options)?);
    }
    let response = if !wants.is_empty() {
        // Traverse the remote history once for both exclusion and thin bases.
        let haves: Vec<_> = remote.into_values().filter(|id| !id.is_zero()).collect();
        let have = crate::walk::reachable_objects(repo.objects(), &haves)?;
        let to_send = crate::walk::reachable_until(repo.objects(), &wants, &have, &shallow)?;
        transport.push_pack(bytes, &mut |out| {
            crate::pack::stream_pack(
                repo.objects(),
                &to_send,
                have.iter().take(MAX_THIN_PACK_BASES),
                |chunk| Ok(out.write_all(chunk)?),
            )?;
            Ok(())
        })?
    } else {
        transport.exchange(Service::ReceivePack, &bytes)?
    };
    // The report-status comes from an untrusted server; cap the packet count so
    // a flood of tiny pkt-lines cannot force an unbounded allocation (B2).
    let packets = pktline::decode_all_bounded(&response, pktline::MAX_PACKETS)?;
    let mut report = parse_push_report(&packets, &request.commands[0].name)?;
    for update in &request.commands[1..] {
        if !report.refs.iter().any(|r| r.name == update.name) {
            report.refs.push(RefStatus::new(
                update.name.clone(),
                Err("remote failed to report status".into()),
            ));
        }
    }
    Ok(report)
}

/// Fails with the message of an `ERR` line, by which a server says that it will
/// not do what it was asked.
fn refuse_error_line(packet: &pktline::Packet) -> Result<()> {
    if let pktline::Packet::Data(line) = packet
        && let Some(message) = line.strip_prefix(b"ERR ")
    {
        return Err(Error::Protocol(alloc::format!(
            "remote error: {}",
            alloc::string::String::from_utf8_lossy(message).trim_end()
        )));
    }
    Ok(())
}

/// Parses the answer to a push of `remote_ref`, and makes sure that there is an
/// outcome for it: silence is not success.
fn parse_push_report(
    packets: &[pktline::Packet],
    remote_ref: &str,
) -> Result<crate::protocol::ReportStatus> {
    use crate::protocol::{RefStatus, ReportStatus};

    packets.first().map_or(Ok(()), refuse_error_line)?;
    // The format without options is a subset of the one with them.
    let mut report = ReportStatus::parse_v2(packets)?;
    if !report.refs.iter().any(|r| r.name == remote_ref) {
        let silence = Err("remote failed to report status".into());
        report.refs.push(RefStatus::new(remote_ref.into(), silence));
    }
    Ok(report)
}

/// The maximum number of pre-pack pkt-lines [`strip_to_pack`] will scan before
/// giving up. A legitimate upload-pack response precedes the packfile with only
/// a handful of `NAK`/`ACK` (and possibly a few sideband/progress) lines; a
/// hostile server can instead precede the pack with an enormous run of such
/// lines to waste our time (a DoS amplifier — finding B3). This cap, together
/// with the transport's total-response byte cap (finding B1), bounds the work.
const MAX_PREPACK_PKTLINES: usize = 65_536;

/// Skips the leading acknowledgment pkt-lines (`NAK`/`ACK …`) of an upload-pack
/// response and returns the raw packfile that follows (it starts with `PACK`).
///
/// At most [`MAX_PREPACK_PKTLINES`] pre-pack lines are scanned; a response that
/// buries the pack behind more than that is rejected rather than scanned
/// indefinitely.
fn strip_to_pack(response: &[u8]) -> Result<&[u8]> {
    let mut off = 0;
    let mut scanned = 0usize;
    loop {
        if response[off..].starts_with(b"PACK") {
            return Ok(&response[off..]);
        }
        if scanned >= MAX_PREPACK_PKTLINES {
            return Err(Error::Protocol(
                "upload-pack response: too many pre-pack pkt-lines".into(),
            ));
        }
        match pktline::decode(&response[off..])? {
            Some((packet, n)) => {
                refuse_error_line(&packet)?;
                off += n;
            }
            None => break,
        }
        scanned += 1;
        if off >= response.len() {
            break;
        }
    }
    Err(Error::Protocol(
        "upload-pack response contained no packfile".into(),
    ))
}

/// Demultiplexes a `side-band-64k` upload-pack response into the raw packfile.
///
/// The response is a sequence of pkt-lines: negotiation lines (`NAK`/`ACK`, which
/// never begin with a band byte) are skipped, then each remaining data packet
/// carries a leading band byte — `1` pack data, `2` progress (discarded), `3` a
/// fatal error (surfaced). The stream ends at the flush-pkt. The concatenated
/// band-1 payloads are the packfile.
fn demux_sideband_pack(response: &[u8]) -> Result<Vec<u8>> {
    use crate::protocol::pktline::Packet;
    let mut off = 0;
    let mut pack = Vec::new();
    while off < response.len() {
        let (packet, n) = match pktline::decode(&response[off..])? {
            Some(pair) => pair,
            None => break,
        };
        if n == 0 {
            break; // defensive: never spin on a zero-length advance
        }
        off += n;
        refuse_error_line(&packet)?;
        match packet {
            Packet::Data(payload) => match payload.first() {
                Some(1) => pack.extend_from_slice(&payload[1..]),
                Some(2) => {} // progress on channel 2 — nothing to display here
                Some(3) => {
                    return Err(Error::Protocol(alloc::format!(
                        "upload-pack sideband error: {}",
                        alloc::string::String::from_utf8_lossy(&payload[1..])
                    )));
                }
                // A pre-pack negotiation line (NAK/ACK) or an empty packet.
                _ => {}
            },
            // A flush terminates the stream — but an *early* flush is only a
            // section separator (e.g. after the `shallow` boundary), so ignore
            // it until pack data has begun.
            Packet::Flush if !pack.is_empty() => break,
            _ => {}
        }
    }
    if !pack.starts_with(b"PACK") {
        return Err(Error::Protocol(
            "upload-pack sideband response contained no packfile".into(),
        ));
    }
    Ok(pack)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_response_framing() {
        use crate::oid::HashAlgo;
        let algo = HashAlgo::Sha1;
        let id = ObjectId::zero(algo);
        let mut wire = pktline::encode_data(format!("shallow {id}\n").as_bytes()).unwrap();
        wire.extend_from_slice(b"00000008NAK\n");
        let mut raw = wire.clone();
        raw.extend_from_slice(b"PACKraw");
        let mut out = Vec::new();
        let (add, _) = stream_pack(&raw[..], &mut out, algo, false)
            .unwrap()
            .shallow;
        assert_eq!(out, b"PACKraw");
        assert_eq!(add, [id]);
        for part in [&b"\x01PA"[..], b"\x02progress", b"\x01CKdata"] {
            wire.extend(pktline::encode_data(part).unwrap());
        }
        let mut failure = wire.clone();
        failure.extend(pktline::encode_data(b"\x03transfer aborted").unwrap());
        assert!(
            stream_pack(&failure[..], &mut Vec::new(), algo, true)
                .unwrap_err()
                .to_string()
                .contains("transfer aborted")
        );
        assert!(stream_pack(&wire[..], &mut Vec::new(), algo, true).is_err());
        wire.extend_from_slice(b"0000");
        out.clear();
        let (add, _) = stream_pack(&wire[..], &mut out, algo, true)
            .unwrap()
            .shallow;
        assert_eq!(out, b"PACKdata");
        assert_eq!(add, [id]);
        let mut v2 = pktline::encode_data(b"shallow-info\n").unwrap();
        v2.extend(pktline::encode_data(format!("shallow {id}\n").as_bytes()).unwrap());
        v2.extend_from_slice(b"0001");
        v2.extend(pktline::encode_data(b"packfile\n").unwrap());
        v2.extend(pktline::encode_data(b"\x01PACKv2").unwrap());
        v2.extend_from_slice(b"0000");
        out.clear();
        let (add, _) = stream_pack(&v2[..], &mut out, algo, false).unwrap().shallow;
        assert_eq!(out, b"PACKv2");
        assert_eq!(add, [id]);
    }

    #[test]
    fn every_push_gets_an_outcome() {
        let report = |lines: &[&str]| {
            let packets: Vec<_> = (lines.iter())
                .map(|l| pktline::Packet::Data(l.as_bytes().to_vec()))
                .collect();
            parse_push_report(&packets, "refs/heads/x")
        };
        let ok = report(&["unpack ok\n", "ok refs/heads/x\n", "option forced-update\n"]).unwrap();
        assert!(ok.is_ok());
        assert_eq!(ok.refs[0].options.len(), 1);

        let refused = report(&["unpack ok\n", "ng refs/heads/x no way\n"]).unwrap();
        assert_eq!(refused.refs[0].result, Err("no way".into()));

        // Without a word about the ref, it must not pass for a success.
        for lines in [
            &["unpack ok\n"][..],
            &["unpack ok\n", "ok refs/heads/y\n"],
            &[],
        ] {
            let silent = report(lines).unwrap();
            assert!(!silent.is_ok(), "{lines:?}");
            assert!(
                silent
                    .refs
                    .iter()
                    .any(|r| r.name == "refs/heads/x" && r.result.is_err())
            );
        }
        assert!(report(&["ERR access denied\n"]).is_err());
    }

    #[test]
    fn strip_to_pack_finds_pack_after_acks() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&pktline::encode_data(b"NAK\n").unwrap());
        buf.extend_from_slice(b"PACKrest");
        let pack = strip_to_pack(&buf).unwrap();
        assert_eq!(pack, b"PACKrest");
    }

    #[test]
    fn strip_to_pack_stops_after_scan_limit() {
        // A response of many tiny pkt-lines and no PACK must be rejected once the
        // scan limit is reached, not scanned to exhaustion. Build a hair over the
        // limit's worth of minimal 4-byte "0004" empty-data lines.
        let mut buf = Vec::new();
        for _ in 0..(MAX_PREPACK_PKTLINES + 10) {
            // A 4-byte pkt-line with an empty payload ("0004").
            buf.extend_from_slice(&pktline::encode_data(b"").unwrap());
        }
        let err = strip_to_pack(&buf).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(alloc::format!("{err}").contains("too many pre-pack"));
    }
}
