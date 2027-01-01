//! What happens to a push: the decisions, and carrying them out.
//!
//! [`receive`] is behind every `receive_pack*` function of the parent module,
//! and goes about it in this order:
//!
//! 1. the pack is decoded into memory, a [`Quarantine`]. Nothing of a push that
//!    is refused is written to the repository;
//! 2. every update is vetted: the name, the settings ([`Policy`]), the value the
//!    ref has now, whether everything the new value leads to is there. An
//!    `atomic` push ends here if any is refused;
//! 3. hooks inspect the proposed objects in a thread-local quarantine;
//! 4. only objects needed by the remaining updates are stored;
//! 5. the refs are written.
//!
//! In the last step, each ref is locked the way git does, and then checked again
//! for still having the value the client knows of, so that of two pushes at the
//! same time one is refused. In a [`Repository`], [`Surroundings`] sees to moving
//! the work tree along, if so configured, and to the reflog. With only a
//! [`RefStore`] there is no access to these; see
//! [`receive_pack_over`](super::receive_pack_over).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use std::path::Path;

use super::access::HiddenRefs;
use super::{PostReceiveHook, ReceiveHooks, TransactionPhase, UpdateHook, split_at_flush};
use crate::checkout::CheckoutMode;
use crate::config::Config;
use crate::discovery::same_path;
use crate::error::{Error, Result};
use crate::object::ObjectType;
use crate::odb::ObjectDatabase;
use crate::oid::{HashAlgo, ObjectId};
use crate::protocol::pktline::{self, Packet};
use crate::protocol::{PushRequest, RefStatus, RefUpdateCommand, ReportStatus};
use crate::refs::{RefStore, Reference, is_per_worktree_ref, is_valid_ref_name};
use crate::repository::Repository;
use crate::vfs::{StdFs, Vfs};
use crate::worktrees::Worktree;

/// The outcome for one ref: the reason, if it was refused.
type Outcome = core::result::Result<(), String>;

/// What is reported for the good updates of an atomic push with a bad one.
const ATOMIC_FAILURE: &str = "atomic push failure";

// ---- settings --------------------------------------------------------------

/// What to do about a push that git would by default rather not accept
/// (`receive.denyCurrentBranch`, `receive.denyDeleteCurrent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Deny {
    /// Refuse it.
    Refuse,
    /// Accept it, with a warning, if the client has a side band to send it on.
    Warn,
    /// Accept it.
    Accept,
    /// Update the work tree along with the branch, if it is clean.
    UpdateInstead,
}

/// Which refs get a reflog when they do not have one yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewLogs {
    None,
    /// Branches, remote-tracking branches and notes.
    Usual,
    All,
}

/// The settings that apply to a push. The default is what holds without any.
#[derive(Debug, Clone)]
pub(super) struct Policy {
    current_branch: Deny,
    delete_current: Deny,
    deletes: bool,
    /// Unlike in git, set unless configured otherwise.
    non_fast_forwards: bool,
    fsck: bool,
    max_input: Option<u64>,
    unpack_limit: usize,
    advertise_atomic: bool,
    pub(super) push_options: bool,
    shallow_update: bool,
    hidden: HiddenRefs,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            current_branch: Deny::Refuse,
            delete_current: Deny::Refuse,
            deletes: false,
            non_fast_forwards: true,
            fsck: false,
            max_input: None,
            unpack_limit: 100,
            advertise_atomic: true,
            push_options: false,
            shallow_update: false,
            hidden: HiddenRefs::default(),
        }
    }
}

impl Policy {
    /// The settings of `repo`. A value that makes no sense is an error, as it is
    /// for git: it may have been meant to forbid something.
    pub(super) fn of(repo: &Repository) -> Result<Policy> {
        Policy::from_config(&repo.effective_config()?)
    }

    fn from_config(config: &Config) -> Result<Policy> {
        let default = Policy::default();
        let receive = |name: &str| config.get("receive", None, name);
        let flag = |name: &str, default: bool| match receive(name) {
            Some(v) => parse_bool(v).ok_or_else(|| bad_setting("receive", name, v)),
            None => Ok(default),
        };
        let deny = |name: &str| match receive(name) {
            None => Ok(Deny::Refuse),
            Some(v) => match (v.to_ascii_lowercase().as_str(), parse_bool(v)) {
                ("refuse", _) | (_, Some(true)) => Ok(Deny::Refuse),
                ("warn", _) => Ok(Deny::Warn),
                ("ignore", _) | (_, Some(false)) => Ok(Deny::Accept),
                ("updateinstead", _) => Ok(Deny::UpdateInstead),
                _ => Err(bad_setting("receive", name, v)),
            },
        };
        let fsck = match (
            receive("fsckObjects"),
            config.get("transfer", None, "fsckObjects"),
        ) {
            (None, Some(v)) => {
                parse_bool(v).ok_or_else(|| bad_setting("transfer", "fsckObjects", v))?
            }
            _ => flag("fsckObjects", default.fsck)?,
        };
        let max_input = match receive("maxInputSize") {
            Some(v) => {
                let size = crate::config::parse_size(v)
                    .ok_or_else(|| bad_setting("receive", "maxInputSize", v));
                Some(size?).filter(|&n| n != 0)
            }
            None => None,
        };
        Ok(Policy {
            current_branch: deny("denyCurrentBranch")?,
            delete_current: deny("denyDeleteCurrent")?,
            deletes: flag("denyDeletes", default.deletes)?,
            non_fast_forwards: flag("denyNonFastForwards", default.non_fast_forwards)?,
            fsck,
            max_input,
            unpack_limit: receive("unpackLimit")
                .or_else(|| config.get("transfer", None, "unpackLimit"))
                .map(|v| {
                    v.parse()
                        .map_err(|_| bad_setting("receive", "unpackLimit", v))
                })
                .transpose()?
                .unwrap_or(default.unpack_limit),
            shallow_update: flag("shallowUpdate", false)?,
            push_options: flag("advertisePushOptions", false)?,
            advertise_atomic: flag("advertiseAtomic", default.advertise_atomic)?,
            hidden: HiddenRefs::from_config(config, "receive"),
        })
    }

    /// Whether to tell clients that they can ask for an atomic push.
    pub(super) fn advertises_atomic(&self) -> bool {
        self.advertise_atomic
    }

    /// Whether `receive.hideRefs` or `transfer.hideRefs` hides the ref `name`.
    pub(super) fn hides(&self, name: &str) -> bool {
        self.hidden.hides(name)
    }
}

pub(super) fn bad_setting(section: &str, name: &str, value: &str) -> Error {
    Error::Config(alloc::format!("bad value '{value}' for '{section}.{name}'"))
}

/// A boolean as git reads one; `None` if it is not one.
pub(super) fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" | "" => Some(false),
        v => v.parse::<i64>().ok().map(|n| n != 0),
    }
}

// ---- the received objects --------------------------------------------------

/// The objects of a push on top of those that were there before, so that both
/// can be read while it is not decided yet whether to keep the former.
struct Quarantine<'a, D> {
    base: &'a D,
    received: crate::odb::Incoming,
    ids: Vec<ObjectId>,
    indexed: Option<Vec<u8>>,
    pending: RefCell<Option<crate::repository::incoming::PendingPack>>,
}

impl<'a, D: ObjectDatabase> Quarantine<'a, D> {
    /// Decodes `pack`, which may be empty. The error is for the client to read.
    fn unpack(base: &'a D, pack: &[u8], policy: &Policy) -> core::result::Result<Self, String> {
        let mut quarantine = Quarantine {
            base,
            received: Default::default(),
            ids: Vec::new(),
            indexed: None,
            pending: RefCell::new(None),
        };
        if pack.is_empty() {
            return Ok(quarantine);
        }
        if policy.max_input.is_some_and(|max| pack.len() as u64 > max) {
            return Err("pack exceeds maximum allowed size".to_string());
        }
        let algo = base.algo();
        let resolver = |id: &ObjectId| base.read(id);
        (quarantine.received, quarantine.ids, quarantine.indexed) =
            crate::odb::Incoming::unpack(pack, algo, policy.unpack_limit, &resolver).map_err(
                |e| match e {
                    Error::Pack(msg) => one_line(&msg),
                    _ => one_line(&e.to_string()),
                },
            )?;
        if policy.fsck {
            quarantine.fsck()?;
        }
        Ok(quarantine)
    }

    fn stream(
        base: &'a D,
        repo: &Repository,
        input: &mut dyn std::io::Read,
        policy: &Policy,
        body: Option<(Option<u64>, u64)>,
    ) -> core::result::Result<Self, String> {
        let limit = policy
            .max_input
            .unwrap_or(u64::MAX)
            .min(2 * 1024 * 1024 * 1024);
        let prepared = repo.prepare_pack(
            |out| {
                if let Some((expected, maximum)) = body {
                    use std::io::Read;
                    let limit = limit.min(maximum);
                    let n = std::io::copy(&mut input.take(limit + 1), out)?;
                    if n > limit {
                        return Err(Error::Pack("pack exceeds maximum allowed size".into()));
                    }
                    if expected.is_some_and(|size| n != size) {
                        return Err(Error::Pack("truncated request body".into()));
                    }
                    Ok(())
                } else {
                    crate::pack::copy_stream(input, out, base.algo(), limit)
                }
            },
            true,
        );
        Self::from_prepared(base, policy, prepared)
    }

    fn from_prepared(
        base: &'a D,
        policy: &Policy,
        prepared: Result<crate::repository::incoming::Prepared>,
    ) -> core::result::Result<Self, String> {
        let prepared = prepared.map_err(|e| match e {
            Error::Pack(msg) => one_line(&msg),
            _ => one_line(&e.to_string()),
        })?;
        let keep = prepared.ids.len() >= policy.unpack_limit;
        let quarantine = Self {
            base,
            ids: prepared.ids,
            received: crate::odb::Incoming::from_file(prepared.pack, prepared.index),
            indexed: None,
            pending: RefCell::new(keep.then_some(prepared.pending)),
        };
        if policy.fsck {
            quarantine.fsck()?;
        }
        Ok(quarantine)
    }

    /// `receive.fsckObjects`: checks the form of every object received.
    fn fsck(&self) -> core::result::Result<(), String> {
        let mut modules = BTreeSet::new();
        for id in &self.ids {
            let (ty, payload) = self.read(id).map_err(|e| one_line(&e.to_string()))?;
            check_object(self.algo(), ty, &payload, &mut modules)
                .map_err(|e| alloc::format!("object {id}: {e}"))?;
        }
        for id in modules {
            // If it is not there at all, that is found soon enough.
            if let Ok((ObjectType::Blob, payload)) = self.read(&id) {
                check_gitmodules(&payload).map_err(|e| alloc::format!("object {id}: {e}"))?;
            }
        }
        Ok(())
    }

    /// Stores those of the received objects that are among `wanted`.
    fn keep(&self, wanted: &BTreeSet<ObjectId>, repo: Option<&Repository>) -> Result<()> {
        if wanted.is_empty() {
            return Ok(());
        }
        let indexed = self.indexed.is_some() || self.pending.borrow().is_some();
        if let Some(repo) = repo
            && indexed
        {
            if self.ids.iter().all(|id| wanted.contains(id)) {
                if let Some(idx) = &self.indexed {
                    return self.received.install(repo.objects(), idx);
                }
                let pending = self.pending.take().expect("file-backed pack");
                pending.publish(false)?;
                self.received.attach(repo.objects());
                return Ok(());
            }
            // There can be extra objects, or more than one command and only
            // some accepted. A delta may depend on a refused object's bytes.
            let ids: BTreeSet<_> = self
                .ids
                .iter()
                .filter(|id| wanted.contains(id))
                .copied()
                .collect();
            if !ids.is_empty() {
                let prepared =
                    repo.prepare_pack(
                        |out| {
                            crate::pack::stream_pack(self, &ids, [], |chunk| {
                                Ok(out.write_all(chunk)?)
                            })?;
                            Ok(())
                        },
                        false,
                    )?;
                prepared.pending.publish(false)?;
                repo.objects().attach_file(prepared.pack, prepared.index);
            }
            return Ok(());
        }
        for id in &self.ids {
            if wanted.contains(id) {
                let (ty, payload) = self.read(id)?;
                self.base.write(ty, &payload)?;
            }
        }
        Ok(())
    }
}

impl<D: ObjectDatabase> ObjectDatabase for Quarantine<'_, D> {
    fn algo(&self) -> HashAlgo {
        self.base.algo()
    }

    fn contains(&self, id: &ObjectId) -> bool {
        self.received.contains_key(id) || self.base.contains(id)
    }

    fn read(&self, id: &ObjectId) -> Result<(ObjectType, Vec<u8>)> {
        match self.received.get(id) {
            Some(object) => object,
            None => self.base.read(id),
        }
    }

    fn write(&self, _: ObjectType, _: &[u8]) -> Result<ObjectId> {
        Err(Error::Unsupported("a quarantine is read-only".into()))
    }
}

/// A message made fit for one line of the report.
fn one_line(message: &str) -> String {
    message.replace(['\n', '\r'], " ")
}

/// Checks that an object is what git would have written, as far as `git fsck`
/// takes a departure from that for an error. Files called `.gitmodules` are
/// added to `modules`.
fn check_object(
    algo: HashAlgo,
    ty: ObjectType,
    payload: &[u8],
    modules: &mut BTreeSet<ObjectId>,
) -> core::result::Result<(), &'static str> {
    match ty {
        ObjectType::Blob => Ok(()),
        ObjectType::Tree => check_tree(algo, payload, modules),
        ObjectType::Commit => {
            if payload.contains(&0) {
                return Err("NUL byte in a commit");
            }
            let mut lines = Lines(payload);
            lines.id(algo, b"tree ").ok_or("invalid 'tree' line")?;
            while lines.starts_with(b"parent ") {
                lines.id(algo, b"parent ").ok_or("invalid 'parent' line")?;
            }
            check_ident(lines.field(b"author ").ok_or("missing 'author' line")?)?;
            if lines.starts_with(b"author ") {
                return Err("multiple 'author' lines");
            }
            check_ident(
                lines
                    .field(b"committer ")
                    .ok_or("missing 'committer' line")?,
            )
        }
        ObjectType::Tag => {
            let mut lines = Lines(payload);
            lines.id(algo, b"object ").ok_or("invalid 'object' line")?;
            let kind = lines.field(b"type ").ok_or("missing 'type' line")?;
            core::str::from_utf8(kind)
                .ok()
                .and_then(|kind| ObjectType::from_str(kind).ok())
                .ok_or("invalid 'type' line")?;
            lines.field(b"tag ").ok_or("missing 'tag' line")?;
            // The oldest tags do not say who made them.
            match lines.field(b"tagger ") {
                Some(tagger) => check_ident(tagger),
                None => Ok(()),
            }
        }
    }
}

/// The header lines of a commit or tag.
struct Lines<'a>(&'a [u8]);

impl<'a> Lines<'a> {
    fn starts_with(&self, key: &[u8]) -> bool {
        self.0.starts_with(key)
    }

    /// Takes the next line, if it begins with `key`, and returns the rest of it.
    fn field(&mut self, key: &[u8]) -> Option<&'a [u8]> {
        let rest = self.0.strip_prefix(key)?;
        let end = rest.iter().position(|&b| b == b'\n')?;
        self.0 = &rest[end + 1..];
        Some(&rest[..end]).filter(|line| !line.contains(&0))
    }

    /// The same for a line with an object id.
    fn id(&mut self, algo: HashAlgo, key: &[u8]) -> Option<ObjectId> {
        let hex = core::str::from_utf8(self.field(key)?).ok()?;
        ObjectId::from_hex(algo, hex).ok()
    }
}

/// Checks a line of the form `Name <email> 1700000000 +0000`.
fn check_ident(line: &[u8]) -> core::result::Result<(), &'static str> {
    let special = |s: &[u8]| s.iter().position(|b| matches!(b, b'<' | b'>'));
    let open = special(line).ok_or("missing email in an identity")?;
    if line[open] != b'<' {
        return Err("bad name in an identity");
    }
    if open == 0 || line[open - 1] != b' ' {
        return Err("missing space before the email in an identity");
    }
    let rest = &line[open + 1..];
    let close = special(rest).ok_or("bad email in an identity")?;
    if rest[close] != b'>' {
        return Err("bad email in an identity");
    }
    let rest = (rest[close + 1..].strip_prefix(b" ")).ok_or("missing space before a date")?;
    let space = (rest.iter().position(|&b| b == b' ')).ok_or("bad date")?;
    let (date, zone) = (&rest[..space], &rest[space + 1..]);
    if date.is_empty() || !date.iter().all(u8::is_ascii_digit) {
        return Err("bad date");
    }
    if date.len() > 1 && date[0] == b'0' {
        return Err("zero-padded date");
    }
    if core::str::from_utf8(date).is_ok_and(|d| d.parse::<i64>().is_err()) {
        return Err("date causes integer overflow");
    }
    match zone {
        [b'+' | b'-', digits @ ..]
            if digits.len() == 4 && digits.iter().all(u8::is_ascii_digit) =>
        {
            Ok(())
        }
        _ => Err("bad time zone"),
    }
}

fn check_tree(
    algo: HashAlgo,
    payload: &[u8],
    modules: &mut BTreeSet<ObjectId>,
) -> core::result::Result<(), &'static str> {
    const MALFORMED: &str = "cannot be parsed as a tree";
    let mut rest = payload;
    let mut names: BTreeSet<&[u8]> = BTreeSet::new();
    use crate::object::tree::{FileMode, cmp_names};
    let mut previous = None;
    while !rest.is_empty() {
        let space = (rest.iter().position(|&b| b == b' ')).ok_or(MALFORMED)?;
        let mode = &rest[..space];
        rest = &rest[space + 1..];
        let nul = (rest.iter().position(|&b| b == 0)).ok_or(MALFORMED)?;
        let name = &rest[..nul];
        let (id, after) = (rest[nul + 1..].split_at_checked(algo.raw_len())).ok_or(MALFORMED)?;
        rest = after;

        if mode.starts_with(b"0") {
            return Err("contains zero-padded file modes");
        }
        let mode = core::str::from_utf8(mode)
            .ok()
            .and_then(|m| u32::from_str_radix(m, 8).ok())
            .ok_or(MALFORMED)?;
        let id = ObjectId::from_bytes(algo, id).map_err(|_| MALFORMED)?;
        if id.is_zero() {
            return Err("contains entries pointing to null sha1");
        }
        if name.contains(&b'/') {
            return Err("contains full pathnames");
        }
        // Off Unix, that includes any name with a `:` or `\`.
        if !crate::object::tree::is_safe_path_component(name) {
            return Err("contains a name that is empty, '.', '..' or like '.git'");
        }
        if crate::fsck::special::is_dot_gitmodules(name) {
            match mode & 0o170000 {
                0o120000 => return Err(".gitmodules is a symbolic link"),
                0o100000 => {
                    modules.insert(id);
                }
                _ => {}
            }
        }
        if !names.insert(name) {
            return Err("contains duplicate file entries");
        }
        // A directory is sorted as if its name ended in a slash.
        let kind = if mode & 0o170000 == 0o040000 {
            FileMode::Tree
        } else {
            FileMode::Regular
        };
        if previous.is_some_and(|(prev, mode)| cmp_names(prev, mode, name, kind).is_ge()) {
            return Err("not properly sorted");
        }
        previous = Some((name, kind));
    }
    Ok(())
}

fn check_gitmodules(payload: &[u8]) -> core::result::Result<(), &'static str> {
    match crate::fsck::special::gitmodules_issue(payload) {
        None | Some(("gitmodulesParse", _)) => Ok(()),
        Some((_, reason)) => Err(reason),
    }
}

// ---- vetting ---------------------------------------------------------------

/// What is to happen to one ref.
#[derive(Debug, Clone)]
struct Update {
    /// The commands asking for it, by their position in the push. There are
    /// several only if a symbolic ref and its target are both pushed.
    commands: Vec<usize>,
    /// The ref to write: the one named or, if that is a symbolic ref, the one it
    /// leads to.
    target: String,
    /// The value it must have now; zero if it must not exist, or, for a
    /// deletion, if that does not matter.
    old: ObjectId,
    /// The value it is to get; zero to delete it.
    new: ObjectId,
}

impl Update {
    /// Whether `current` is what the client expects. If not, it did not know of
    /// what somebody else did in the meantime.
    fn check_old(&self, current: &Current) -> Outcome {
        let err = |reason: &str| Err(reason.to_string());
        if self.new.is_zero() && self.old.is_zero() {
            return Ok(()); // delete it, whatever it is
        }
        match current {
            Current::Broken => err("ref is broken"),
            Current::Is(id) if *id == self.old => Ok(()),
            Current::Is(_) if self.old.is_zero() => err("ref already exists"),
            Current::Missing if self.old.is_zero() => Ok(()),
            Current::Missing if self.new.is_zero() => err("ref does not exist"),
            _ => err("stale info"),
        }
    }
}

/// What a ref that is not symbolic holds.
enum Current {
    Is(ObjectId),
    Missing,
    /// Something, but nobody can tell what.
    Broken,
}

impl Current {
    fn of<V: Vfs>(refs: &RefStore<V>, name: &str) -> Current {
        match refs.lookup(name) {
            Ok(Reference::Direct(id)) => Current::Is(id),
            Err(Error::NotFound(_)) => Current::Missing,
            Ok(Reference::Symbolic(_)) | Err(_) => Current::Broken,
        }
    }
}

/// Whether a push may write a ref called `name`: something with at least two
/// parts below `refs/`, and not one that belongs to a single worktree. To delete
/// one, less will do.
fn is_pushable(name: &str, delete: bool) -> bool {
    let Some(rest) = name.strip_prefix("refs/") else {
        return false;
    };
    is_valid_ref_name(name) && !is_per_worktree_ref(name) && (delete || rest.contains('/'))
}

/// Where the outcome of each command is noted down.
struct Outcomes(Vec<Option<Outcome>>);

impl Outcomes {
    fn set(&mut self, update: &Update, outcome: &Outcome) {
        for &i in &update.commands {
            self.0[i].get_or_insert_with(|| outcome.clone());
        }
    }

    fn refuse(&mut self, command: usize, reason: &str) {
        self.0[command].get_or_insert_with(|| Err(reason.to_string()));
    }

    fn any_refused(&self) -> bool {
        self.0.iter().flatten().any(|o| o.is_err())
    }
}

/// A push in progress.
struct Push<'a, D, V: Vfs> {
    objects: &'a Quarantine<'a, D>,
    refs: &'a RefStore<V>,
    policy: &'a Policy,
    around: Option<Surroundings<'a>>,
    hook: &'a UpdateHook<'a>,
    callbacks: Option<&'a dyn ReceiveHooks>,
    commands: &'a [RefUpdateCommand],
    /// Where the history of the repository ends.
    shallow: BTreeSet<ObjectId>,
    /// Whether the client says that its own history is cut short.
    client_is_shallow: bool,
    /// New boundaries eligible for publication if the accepted tips need them.
    new_shallow: BTreeSet<ObjectId>,
    atomic: bool,
    /// What to tell the client about updates that were made regardless.
    warnings: RefCell<Vec<&'static str>>,
}

struct CappedWriter<'a> {
    out: &'a mut dyn std::io::Write,
    left: u64,
}

impl std::io::Write for CappedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.left {
            return Err(std::io::Error::other("pack exceeds maximum allowed size"));
        }
        let n = self.out.write(bytes)?;
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

pub(super) enum Request<'a> {
    Buffered(&'a [u8]),
    Generated(&'a [u8], &'a mut crate::transport::PackSender<'a>),
    Stream(&'a [u8], &'a mut dyn std::io::Read),
    Body(&'a [u8], &'a mut dyn std::io::Read, Option<u64>, u64),
}

/// Read exactly through the option flush. Keep the remainder available for
/// the pack decoder and bound both the byte count and environment entries.
fn read_options(mut input: impl std::io::Read) -> Result<(Vec<Vec<u8>>, usize)> {
    let mut options = Vec::new();
    let mut size = 0;
    loop {
        let (packet, raw) = super::daemon::read_pktline(&mut input)?;
        size += raw.len();
        if size > 1024 * 1024 {
            return Err(Error::Protocol("push options too large".into()));
        }
        match packet {
            Packet::Flush => return Ok((options, size)),
            Packet::Data(option)
                if options.len() < 1024 && !option.contains(&0) && !option.contains(&b'\n') =>
            {
                options.push(option)
            }
            _ => return Err(Error::Protocol("invalid push options".into())),
        }
    }
}

/// Handles a push: see the [module docs](self). `repo` is the repository that
/// `odb` and `refs` are part of, if there is one.
pub(super) fn receive<D, V>(
    odb: &D,
    refs: &RefStore<V>,
    repo: Option<&Repository>,
    policy: &Policy,
    request: Request<'_>,
    hook: &UpdateHook<'_>,
    post: &PostReceiveHook<'_>,
) -> Result<Vec<u8>>
where
    D: ObjectDatabase,
    V: Vfs,
{
    // The commands are pkt-lines up to the first flush; then comes the pack,
    // unless there is nothing but deletions.
    let mut generate = None;
    let (request, mut stream, mut body) = match request {
        Request::Generated(commands, sender) => {
            generate = Some(sender);
            (commands, None, None)
        }
        Request::Buffered(bytes) => (bytes, None, None),
        Request::Stream(commands, input) => (commands, Some(input), None),
        Request::Body(commands, input, expected, maximum) => {
            (commands, Some(input), Some((expected, maximum)))
        }
    };
    let (command_bytes, mut pack_start) = split_at_flush(request)?;
    let packets = pktline::decode_all(command_bytes)?;
    let (req, certificate) = PushRequest::parse_certified(odb.algo(), &packets)?;
    let mut offered = BTreeSet::new();
    for p in &packets {
        let Packet::Data(line) = p else {
            break;
        };
        let Some(hex) = line.strip_prefix(b"shallow ") else {
            break;
        };
        let text = core::str::from_utf8(hex.trim_ascii_end())
            .map_err(|_| Error::Protocol("invalid shallow declaration".into()))?;
        offered.insert(ObjectId::from_hex(odb.algo(), text)?);
    }
    let options = if req.capabilities.has("push-options") {
        if !policy.push_options {
            return Err(Error::Protocol("push options are disabled".into()));
        }
        let options = if let Some(input) = stream.as_mut() {
            let (options, size) = read_options(input)?;
            if let Some((expected, max)) = &mut body {
                let subtract = |value: &mut u64| -> Result<()> {
                    *value = value
                        .checked_sub(size as u64)
                        .ok_or_else(|| Error::Protocol("push options exceed body length".into()))?;
                    Ok(())
                };
                subtract(max)?;
                if let Some(expected) = expected {
                    subtract(expected)?;
                }
            }
            options
        } else {
            let (options, size) = read_options(&request[pack_start..])?;
            pack_start += size;
            options
        };
        Some(options)
    } else {
        None
    };
    if let Some(cert) = &certificate {
        let repo = repo
            .filter(|r| r.receive_hooks.is_some())
            .ok_or_else(|| Error::Protocol("push certificates not enabled".into()))?;
        super::certificate::check(repo, cert, options.as_deref())?;
    }
    let quarantine = match (repo, stream) {
        (Some(repo), None) if generate.is_some() => {
            // The sender writes directly to the receiver's staging file. A
            // local push needs neither a second buffer nor a helper thread.
            let send = generate.unwrap();
            let prepared = repo.prepare_pack(
                |out| {
                    let mut capped = CappedWriter {
                        out,
                        left: policy.max_input.unwrap_or(u64::MAX),
                    };
                    send(&mut capped)
                },
                true,
            );
            Quarantine::from_prepared(odb, policy, prepared)
        }
        (Some(repo), Some(input)) if req.commands.iter().any(|c| !c.new.is_zero()) => {
            Quarantine::stream(odb, repo, input, policy, body)
        }
        (_, Some(input)) if body.is_some() => {
            if body.unwrap().0.is_some_and(|n| n != 0) || input.read(&mut [0; 1])? != 0 {
                return Err(Error::Protocol(
                    "unexpected body for deletion-only push".into(),
                ));
            }
            Quarantine::unpack(odb, &[], policy)
        }
        _ => Quarantine::unpack(odb, &request[pack_start..], policy),
    };

    let mut outcomes = Outcomes(alloc::vec![None; req.commands.len()]);
    let mut warnings = Vec::new();
    let callbacks = repo
        .and_then(|repo| repo.receive_hooks.map(|make| make(repo)))
        .transpose()?;
    let unpack = match quarantine {
        Err(reason) => {
            for i in 0..req.commands.len() {
                outcomes.refuse(i, "unpacker error");
            }
            Err(reason)
        }
        Ok(objects) => {
            let mut shallow: BTreeSet<_> = match repo {
                Some(repo) => repo.shallow()?.into_iter().collect(),
                None => BTreeSet::new(),
            };
            let mut new_shallow = BTreeSet::new();
            if policy.shallow_update && repo.is_some() {
                // Never truncate existing history because the client has a
                // shorter view. Only a newly supplied commit with an absent
                // parent can introduce a boundary.
                for id in &offered {
                    if !objects.received.contains_key(id) || odb.contains(id) {
                        continue;
                    }
                    if let Ok(crate::object::Object::Commit(commit)) = objects.read_object(id)
                        && commit
                            .parents
                            .iter()
                            .any(|parent| !objects.contains(parent))
                        && shallow.insert(*id)
                    {
                        new_shallow.insert(*id);
                    }
                }
            }
            let push = Push {
                objects: &objects,
                refs,
                policy,
                around: repo.map(|repo| Surroundings { repo, policy }),
                hook,
                callbacks: callbacks.as_deref(),
                commands: &req.commands,
                shallow,
                new_shallow,
                client_is_shallow: !offered.is_empty(),
                atomic: req.capabilities.has("atomic"),
                warnings: RefCell::new(Vec::new()),
            };
            let veto = match (repo, &callbacks) {
                (Some(repo), Some(callbacks)) if !req.commands.is_empty() => {
                    if req.commands.iter().any(|cmd| !is_valid_ref_name(&cmd.name)) {
                        Some("invalid ref name".into())
                    } else {
                        repo.objects()
                            .during_hook(objects.received.clone(), || {
                                if let Some(cert) = &certificate {
                                    callbacks.verify_certificate(cert)?;
                                }
                                callbacks.pre_receive(
                                    &req.commands,
                                    &objects.ids,
                                    options.as_deref(),
                                )
                            })
                            .err()
                    }
                }
                _ => None,
            };
            if let Some(reason) = veto {
                for i in 0..req.commands.len() {
                    outcomes.refuse(i, &one_line(&reason));
                }
            } else {
                push.run(&mut outcomes)?;
            }
            warnings = push.warnings.take();
            Ok(())
        }
    };

    let results: Vec<(String, Outcome)> = (req.commands.iter().zip(outcomes.0))
        .map(|(c, outcome)| {
            let missed = || Err("not processed".to_string());
            (c.name.clone(), outcome.unwrap_or_else(missed))
        })
        .collect();
    if unpack.is_ok() {
        if let Some(hooks) = callbacks {
            let successful: Vec<_> = req
                .commands
                .iter()
                .zip(&results)
                .filter_map(|(c, (_, result))| result.is_ok().then_some(c))
                .collect();
            if !successful.is_empty() {
                hooks.post_receive(&successful, options.as_deref());
            }
        }
        post(&results);
    }
    let report = ReportStatus {
        unpack,
        refs: (results.into_iter())
            .map(|(name, result)| RefStatus::new(name, result))
            .collect(),
    }
    .encode()?;
    if !req.capabilities.has("side-band-64k") {
        return Ok(report);
    }
    // The report goes through the side band as it is, its flush included; what
    // is on the second channel, the client shows to the user.
    let mut out = Vec::new();
    for warning in warnings {
        let line = alloc::format!("\x02warning: {warning}\n");
        out.extend_from_slice(&pktline::encode_data(line.as_bytes())?);
    }
    super::upload::encode_pack_stream(&mut out, &req.capabilities, &report)?;
    Ok(out)
}

impl<D: ObjectDatabase, V: Vfs> Push<'_, D, V> {
    fn run(&self, outcomes: &mut Outcomes) -> Result<()> {
        let updates = self.sort_out(outcomes);
        if self.atomic {
            return self.process(&updates, outcomes);
        }
        // Deletions first: they may make room for a new ref, `a` for `a/b`.
        let (deletions, others): (Vec<Update>, Vec<Update>) =
            updates.into_iter().partition(|u| u.new.is_zero());
        self.process(&deletions, outcomes)?;
        self.process(&others, outcomes)
    }

    /// Finds out which refs the commands are about, and turns down those that
    /// are not fit for a push or contradict each other.
    fn sort_out(&self, outcomes: &mut Outcomes) -> Vec<Update> {
        let mut names = BTreeSet::new();
        if !self.commands.iter().all(|c| names.insert(&c.name)) {
            // Git turns down the whole push as well: it is not clear at all
            // what was meant.
            for i in 0..self.commands.len() {
                outcomes.refuse(i, "multiple updates for one ref");
            }
            return Vec::new();
        }
        let mut updates: BTreeMap<String, Update> = BTreeMap::new();
        for (i, command) in self.commands.iter().enumerate() {
            let delete = command.new.is_zero();
            let refused = |name: &str| {
                if !is_pushable(name, delete) {
                    Some("funny refname")
                } else if self.policy.hides(name) {
                    Some(match delete {
                        true => "deny deleting a hidden ref",
                        false => "deny updating a hidden ref",
                    })
                } else {
                    None
                }
            };
            if let Some(reason) = refused(&command.name) {
                outcomes.refuse(i, reason);
                continue;
            }
            let Ok(target) = self.refs.follow(&command.name) else {
                outcomes.refuse(i, "symbolic ref leads nowhere");
                continue;
            };
            if let Some(reason) = refused(&target) {
                outcomes.refuse(i, reason);
                continue;
            }
            match updates.get_mut(&target) {
                None => {
                    let update = Update {
                        commands: alloc::vec![i],
                        target: target.clone(),
                        old: command.old,
                        new: command.new,
                    };
                    updates.insert(target, update);
                }
                Some(other) => {
                    other.commands.push(i);
                    if (other.old, other.new) != (command.old, command.new) {
                        let reason = "inconsistent aliased update".to_string();
                        outcomes.set(other, &Err(reason));
                    }
                }
            }
        }
        // The rest in the order of the push.
        let mut updates: Vec<Update> = (updates.into_values())
            .filter(|u| u.commands.iter().all(|&i| outcomes.0[i].is_none()))
            .collect();
        updates.sort_by_key(|u| u.commands[0]);
        updates
    }

    /// Vets `updates` and carries out what remains.
    fn process(&self, updates: &[Update], outcomes: &mut Outcomes) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let existing = self.refs.list()?;
        let mut names: BTreeSet<&str> = existing.keys().map(String::as_str).collect();
        // As it will be; without `atomic`, deletions have been carried out.
        for update in updates.iter().filter(|u| u.new.is_zero()) {
            names.remove(&update.target[..]);
        }
        let mut good: Vec<&Update> = Vec::new();
        for update in updates {
            let outcome = self.vet(update).and_then(|()| {
                if update.new.is_zero() {
                    return Ok(());
                }
                check_conflict(&names, &update.target)?;
                names.insert(&update.target);
                Ok(())
            });
            match outcome {
                Ok(()) => good.push(update),
                Err(_) => outcomes.set(update, &outcome),
            }
        }

        // The objects, for all at once if possible: they mostly share them.
        let tips: Vec<ObjectId> = existing.into_values().collect();
        let mut wanted = BTreeSet::new();
        let news: Vec<ObjectId> = (good.iter().map(|u| u.new))
            .filter(|id| !id.is_zero())
            .collect();
        if !news.is_empty() {
            match self.reach(&news, &tips) {
                Ok(objects) => wanted = objects,
                Err(_) => good.retain(|update| {
                    if update.new.is_zero() {
                        return true;
                    }
                    match self.reach(&[update.new], &tips) {
                        Ok(objects) => {
                            wanted.extend(objects);
                            true
                        }
                        Err(reason) => {
                            outcomes.set(update, &Err(reason));
                            false
                        }
                    }
                }),
            }
        }
        // Only now is it certain that the history can be read.
        let connected = good.len();
        good.retain(|update| match self.check_fast_forward(update) {
            Ok(()) => true,
            refused => {
                outcomes.set(update, &refused);
                false
            }
        });
        if self.give_up(&good, outcomes) {
            return Ok(());
        }
        let repo = self.around.as_ref().map(|a| a.repo);
        good.retain(|update| {
            let hook = || {
                update.commands.iter().try_for_each(|&i| {
                    let cmd = &self.commands[i];
                    (self.hook)(cmd)?;
                    if let Some(callbacks) = self.callbacks {
                        callbacks.update(cmd).map_err(|s| one_line(&s))?;
                    }
                    Ok::<_, String>(())
                })
            };
            let verdict = match repo {
                Some(repo) => repo
                    .objects()
                    .during_hook(self.objects.received.clone(), hook),
                None => hook(),
            };
            if verdict.is_err() {
                outcomes.set(update, &verdict);
            }
            verdict.is_ok()
        });
        if self.give_up(&good, outcomes) || good.is_empty() {
            return Ok(());
        }
        if good.len() < connected {
            let news: Vec<_> = good
                .iter()
                .map(|u| u.new)
                .filter(|id| !id.is_zero())
                .collect();
            wanted = self.reach(&news, &tips).map_err(Error::Pack)?;
        }
        // Leave the objects in quarantine until the first transaction
        // passes the hook and expected-old checks. A veto of every update
        // must leave the receiver's permanent object store untouched.
        let stored = std::cell::OnceCell::new();
        let store = |group: &[&Update]| -> Outcome {
            let additions = if self.new_shallow.is_empty() {
                Vec::new()
            } else if group.len() == good.len() {
                self.new_shallow.intersection(&wanted).copied().collect()
            } else {
                let news: Vec<_> = group
                    .iter()
                    .filter_map(|u| (!u.new.is_zero()).then_some(u.new))
                    .collect();
                let needed = self.reach(&news, &tips)?;
                self.new_shallow.intersection(&needed).copied().collect()
            };
            let install = || {
                if *stored.get_or_init(|| self.objects.keep(&wanted, repo).is_ok()) {
                    Ok(())
                } else {
                    Err("failed to store the objects".to_string())
                }
            };
            if additions.is_empty() {
                install()
            } else {
                extend_shallow(
                    repo.expect("shallow updates require a repository"),
                    &additions,
                    install,
                )
            }
        };
        let groups = if self.atomic { good.len().max(1) } else { 1 };
        for group in good.chunks(groups) {
            for (update, outcome) in group.iter().zip(self.write(group, &store)) {
                outcomes.set(update, &outcome);
            }
        }
        Ok(())
    }

    /// Whether an atomic push has failed. The updates left are refused then.
    fn give_up(&self, good: &[&Update], outcomes: &mut Outcomes) -> bool {
        let failed = self.atomic && outcomes.any_refused();
        if failed {
            for update in good {
                outcomes.set(update, &Err(ATOMIC_FAILURE.to_string()));
            }
        }
        failed
    }

    /// Checks everything that takes no look at the objects.
    fn vet(&self, update: &Update) -> Outcome {
        update.check_old(&Current::of(self.refs, &update.target))?;
        if update.new.is_zero() && self.policy.deletes && update.target.starts_with("refs/heads/") {
            return Err("deletion prohibited".to_string());
        }
        match &self.around {
            Some(around) => around.checked_out(update).map(|_| ()),
            // Nothing tells whether it is checked out, but it will be in a
            // clone.
            None if update.new.is_zero()
                && self.policy.delete_current != Deny::Accept
                && (self.refs.follow("HEAD")).is_ok_and(|head| head == update.target) =>
            {
                Err(DELETES_CURRENT.to_string())
            }
            None => Ok(()),
        }
    }

    /// Checks that everything `news` lead to is there, and returns it.
    fn reach(
        &self,
        news: &[ObjectId],
        existing: &[ObjectId],
    ) -> core::result::Result<BTreeSet<ObjectId>, String> {
        let is_new = |id: &ObjectId| self.objects.received.contains_key(id);
        crate::walk::check_connected(self.objects, news, existing, &self.shallow, &is_new).map_err(
            |e| {
                let reason = match e {
                    Error::NotFound(_) if self.client_is_shallow => "shallow update not allowed",
                    Error::NotFound(_) => "missing necessary objects",
                    _ => "bad objects",
                };
                reason.to_string()
            },
        )
    }

    /// Checks that a branch gets a commit, and that it is a descendant of the
    /// one it had, unless `receive.denyNonFastForwards` is off.
    fn check_fast_forward(&self, update: &Update) -> Outcome {
        if update.new.is_zero() || !update.target.starts_with("refs/heads/") {
            return Ok(());
        }
        if !matches!(self.objects.read(&update.new), Ok((ObjectType::Commit, _))) {
            return Err("a branch must point to a commit".to_string());
        }
        if update.old.is_zero() || !self.policy.non_fast_forwards {
            return Ok(());
        }
        match crate::walk::is_ancestor(self.objects, &update.old, &update.new) {
            Ok(true) => Ok(()),
            Ok(false) => Err("non-fast-forward".to_string()),
            Err(_) => Err("bad objects".to_string()),
        }
    }

    /// Carries out all of `group`, or nothing if one of the refs has changed or
    /// cannot be locked, or a work tree is in the way.
    fn write(&self, group: &[&Update], store: &impl Fn(&[&Update]) -> Outcome) -> Vec<Outcome> {
        let fail = |at, reason| all_failed(group.len(), at, reason);
        let transaction = |phase| -> Outcome {
            if let Some(hooks) = self.callbacks {
                let commands: Vec<_> = group
                    .iter()
                    .flat_map(|u| u.commands.iter().map(|&i| &self.commands[i]))
                    .collect();
                let check = || {
                    hooks
                        .transaction(phase, &commands)
                        .map_err(|s| one_line(&s))
                };
                if let Some(around) = &self.around
                    && phase != TransactionPhase::Committed
                {
                    around
                        .repo
                        .objects()
                        .during_hook(self.objects.received.clone(), check)?;
                } else {
                    check()?;
                }
            }
            Ok(())
        };
        if let Err(reason) = transaction(TransactionPhase::Preparing) {
            let _ = transaction(TransactionPhase::Aborted);
            return fail(0, reason);
        }
        // Until the locks are released, nobody who keeps to the protocol
        // changes these refs.
        let mut locks = Vec::new();
        let mut table = None;
        if self.refs.is_reftable() {
            use crate::refs::{Expected, RefChange, RefEdit};
            let edits: Vec<_> = group
                .iter()
                .map(|u| RefEdit {
                    name: u.target.clone(),
                    expected: if !u.old.is_zero() {
                        Expected::from(u.old)
                    } else if u.new.is_zero() {
                        Expected::Any
                    } else {
                        Expected::Missing
                    },
                    change: if u.new.is_zero() {
                        RefChange::Delete
                    } else {
                        RefChange::Set(Reference::Direct(u.new))
                    },
                })
                .collect();
            match self.refs.prepare(&edits) {
                Ok(tx) => table = Some(tx),
                Err(_) => {
                    let _ = transaction(TransactionPhase::Aborted);
                    return fail(0, "failed to lock ref".to_string());
                }
            }
        } else {
            for (i, update) in group.iter().enumerate() {
                let value = Reference::Direct(update.new);
                let value = (!update.new.is_zero()).then_some(&value);
                let Ok(lock) = self.refs.lock(&update.target, value) else {
                    drop(locks);
                    let _ = transaction(TransactionPhase::Aborted);
                    return fail(i, "failed to lock ref".to_string());
                };
                if let Err(reason) = update.check_old(&Current::of(self.refs, &update.target)) {
                    drop(lock);
                    drop(locks);
                    let _ = transaction(TransactionPhase::Aborted);
                    return fail(i, reason);
                }
                locks.push(Some(lock));
            }
        }
        if let Err(reason) = transaction(TransactionPhase::Prepared) {
            drop(locks);
            drop(table);
            let _ = transaction(TransactionPhase::Aborted);
            return fail(0, reason);
        }
        if let Err(reason) = store(group) {
            drop(locks);
            drop(table);
            let _ = transaction(TransactionPhase::Aborted);
            return fail(0, reason);
        }
        let mut moved: Vec<(Vec<Moved>, Option<&str>)> = Vec::new();
        for (i, update) in group.iter().enumerate() {
            let mut here = Vec::new();
            // This asks again: a branch may have been checked out since.
            let outcome = match &self.around {
                Some(around) => around.checked_out(update).and_then(|found| {
                    for worktree in &found.to_move {
                        here.push(around.move_work_tree(worktree, update)?);
                    }
                    Ok(found.warning)
                }),
                None => Ok(None),
            };
            moved.push((here, outcome.as_ref().ok().copied().flatten()));
            if let Err(reason) = outcome {
                moved.iter().flat_map(|m| &m.0).for_each(Moved::undo);
                drop(locks);
                drop(table);
                let _ = transaction(TransactionPhase::Aborted);
                return fail(i, reason);
            }
        }
        if let Some(tx) = table {
            if tx.commit().is_err() {
                moved.iter().flat_map(|m| &m.0).for_each(Moved::undo);
                let _ = transaction(TransactionPhase::Aborted);
                return fail(0, "failed to update ref".to_string());
            }
            for (u, (_, warning)) in group.iter().zip(&moved) {
                if !u.new.is_zero()
                    && let Some(around) = &self.around
                {
                    around.log(u, self.commands);
                }
                self.warnings.borrow_mut().extend(*warning);
            }
            let _ = transaction(TransactionPhase::Committed);
            return alloc::vec![Ok(());group.len()];
        }
        let mut written = alloc::vec![Ok(()); group.len()];
        for (i, update) in deletions_first(group) {
            let Some(lock) = locks[i].take() else {
                continue;
            };
            let delete = update.new.is_zero();
            if let Some(around) = self.around.as_ref().filter(|_| !delete) {
                around.log(update, self.commands);
            }
            let result = match delete {
                true => lock.delete(),
                false => lock.commit(),
            };
            let (work_trees, warning) = &moved[i];
            match (&result, &self.around) {
                (Err(_), _) => work_trees.iter().for_each(Moved::undo),
                (Ok(()), Some(around)) if delete => around.delete_logs(update, self.commands),
                _ => {}
            }
            if result.is_ok() {
                self.warnings.borrow_mut().extend(*warning);
            }
            written[i] = result.map_err(|_| "failed to update ref".to_string());
        }
        let _ = transaction(if written.iter().all(|result| result.is_ok()) {
            TransactionPhase::Committed
        } else {
            TransactionPhase::Aborted
        });
        written
    }
}

/// Serialize boundary extensions between receivers. Read after locking,
/// install objects before the boundary, then publish the new refs.
fn extend_shallow(
    repo: &Repository,
    ids: &[ObjectId],
    install: impl FnOnce() -> Outcome,
) -> Outcome {
    let fs = StdFs::new(repo.common_dir());
    fs.create_new("shallow.lock", b"")
        .map_err(|_| "failed to lock shallow file".to_string())?;
    let result = (|| {
        let mut boundary: BTreeSet<_> = repo
            .shallow()
            .map_err(|_| "cannot read shallow file".to_string())?
            .into_iter()
            .collect();
        boundary.extend(ids);
        install()?;
        repo.write_shallow(&boundary.into_iter().collect::<Vec<_>>())
            .map_err(|_| "shallow update failed".to_string())
    })();
    let _ = fs.remove_file("shallow.lock");
    result
}

/// Refuses a ref `a/b` if there is a ref `a`, or the other way round: they
/// cannot both be files.
fn check_conflict(names: &BTreeSet<&str>, name: &str) -> Outcome {
    let above = (name.match_indices('/')).any(|(at, _)| names.contains(&name[..at]));
    let prefix = alloc::format!("{name}/");
    let below = (names.range(prefix.as_str()..).next()).is_some_and(|n| n.starts_with(&prefix));
    match above || below {
        true => Err("refname conflict".to_string()),
        false => Ok(()),
    }
}

/// `group` with its positions, in the order to write it in.
fn deletions_first<'a>(group: &'a [&'a Update]) -> impl Iterator<Item = (usize, &'a Update)> {
    let of = move |delete: bool| {
        (group.iter().enumerate())
            .filter(move |(_, u)| u.new.is_zero() == delete)
            .map(|(i, u)| (i, *u))
    };
    of(true).chain(of(false))
}

/// The outcomes for a group of `len` in which that at `at` spoiled it for all.
fn all_failed(len: usize, at: usize, reason: String) -> Vec<Outcome> {
    let mut out = alloc::vec![Err(ATOMIC_FAILURE.to_string()); len];
    out[at] = Err(reason);
    out
}

// ---- the rest of the repository --------------------------------------------

const DELETES_CURRENT: &str = "deletion of the current branch prohibited";

/// What an update has to do with besides the ref: the worktrees and reflogs.
struct Surroundings<'a> {
    repo: &'a Repository,
    policy: &'a Policy,
}

/// What [`Surroundings::checked_out`] has found.
#[derive(Default)]
struct CheckedOut {
    /// The worktrees whose files are to be updated with the branch.
    to_move: Vec<Worktree>,
    /// Something to tell the client.
    warning: Option<&'static str>,
}

/// A work tree that was moved along with its branch.
struct Moved {
    repo: Repository,
    from: Option<ObjectId>,
    to: ObjectId,
}

impl Moved {
    /// Puts it back, as well as that works: it was clean before.
    fn undo(&self) {
        if let Some(from) = &self.from
            && let Ok(plan) =
                (self.repo).plan_switch(Some(&self.to), from, CheckoutMode::DiscardChanges)
        {
            let _ = plan.apply(&self.repo);
        }
    }
}

impl Surroundings<'_> {
    /// Checks whether `update` may be made in view of what is checked out.
    fn checked_out(&self, update: &Update) -> core::result::Result<CheckedOut, String> {
        let target = update.target.as_str();
        let unreadable = |_| "cannot tell whether the branch is checked out".to_string();
        let config = self.repo.effective_config().map_err(unreadable)?;
        // Where `MAIN` and `main` are the same file, they are the same branch.
        let fold = config.get_bool("core", None, "ignorecase") == Some(true);
        let is_target = |name: &str| {
            (self.repo.refs().follow(name)).is_ok_and(|name| match fold {
                true => name.eq_ignore_ascii_case(target),
                false => name == target,
            })
        };
        let users: Vec<Worktree> = (self.repo.worktree_list().map_err(unreadable)?.into_iter())
            .filter(|w| !w.bare)
            .filter(|w| {
                let mut names = [&w.branch, &w.pending].into_iter().flatten();
                names.any(|name| is_target(name))
            })
            .collect();
        let mut found = CheckedOut::default();
        if !users.is_empty() {
            match self.policy.current_branch {
                Deny::Refuse => return Err("branch is currently checked out".to_string()),
                Deny::Warn => found.warning = Some("updating the current branch"),
                Deny::Accept => {}
                Deny::UpdateInstead if update.new.is_zero() => {
                    return Err(DELETES_CURRENT.to_string());
                }
                Deny::UpdateInstead => found.to_move = users.clone(),
            }
        }
        // For a bare repository, `HEAD` says which branch to check out in a
        // clone.
        if update.new.is_zero()
            && (!users.is_empty() || is_target("HEAD") || is_target("main-worktree/HEAD"))
        {
            match self.policy.delete_current {
                Deny::Accept => {}
                Deny::Warn => found.warning = Some("deleting the current branch"),
                _ => return Err(DELETES_CURRENT.to_string()),
            }
        }
        Ok(found)
    }

    /// `receive.denyCurrentBranch=updateInstead`: updates the files and index of
    /// a worktree, which must not have any local changes.
    fn move_work_tree(
        &self,
        worktree: &Worktree,
        update: &Update,
    ) -> core::result::Result<Moved, String> {
        let failed = |_| "could not update the working tree".to_string();
        if worktree.pending.is_some() {
            return Err("branch is in use by an operation in progress".to_string());
        }
        let repo = Repository::open(&worktree.path).map_err(failed)?;
        if repo.work_tree().is_none() || !same_path(repo.git_dir(), &worktree.git_dir) {
            return Err("could not find the working tree".to_string());
        }
        if repo.merge_state().map_err(failed)?.is_some() {
            return Err("working directory has a merge in progress".to_string());
        }
        if !repo.local_changes().map_err(failed)?.is_empty() {
            return Err("working directory has local changes".to_string());
        }
        let from = Some(update.old).filter(|id| !id.is_zero());
        let plan = repo
            .plan_switch(from.as_ref(), &update.new, CheckoutMode::Safe)
            .map_err(|e| match e {
                Error::WouldOverwrite(_) => {
                    "untracked files in the working tree would be overwritten".to_string()
                }
                e => failed(e),
            })?;
        let result = plan.apply(&repo);
        let moved = Moved {
            repo,
            from,
            to: update.new,
        };
        match result {
            Ok(()) => Ok(moved),
            Err(e) => {
                moved.undo();
                Err(failed(e))
            }
        }
    }

    /// Deletes the reflogs of a ref that is gone.
    fn delete_logs(&self, update: &Update, commands: &[RefUpdateCommand]) {
        let common = StdFs::new(self.repo.common_dir());
        for log in log_names(update, commands) {
            let _ = std::fs::remove_file(self.repo.reflog_path(log));
            crate::refs::prune_empty_parents(&common, &alloc::format!("logs/{log}"));
        }
    }

    /// Writes the reflogs that `core.logAllRefUpdates` asks for, and those that
    /// exist. As elsewhere, failing to do so does not stop the update.
    fn log(&self, update: &Update, commands: &[RefUpdateCommand]) {
        let config = self.repo.effective_config().unwrap_or_default();
        let wanted = match config.get("core", None, "logAllRefUpdates") {
            Some(v) if v.eq_ignore_ascii_case("always") => NewLogs::All,
            Some(v) if parse_bool(v) == Some(true) => NewLogs::Usual,
            Some(_) => NewLogs::None,
            None if self.repo.is_bare() => NewLogs::None,
            None => NewLogs::Usual,
        };
        let mut line = alloc::format!("{} {} ", update.old, update.new).into_bytes();
        (self.repo.reflog_identity())
            .unwrap_or_else(|_| self.repo.signature_now())
            .write_to(&mut line);
        line.extend_from_slice(b"\tpush\n");

        let mut names = log_names(update, commands);
        if let Ok(Reference::Symbolic(head)) = self.repo.head()
            && names.contains(&head.as_str())
        {
            names.insert("HEAD");
        }
        for name in names {
            let usual = ["refs/heads/", "refs/remotes/", "refs/notes/"];
            let create = match wanted {
                NewLogs::None => false,
                NewLogs::Usual => name == "HEAD" || usual.iter().any(|u| name.starts_with(u)),
                NewLogs::All => true,
            };
            if self.repo.refs().is_reftable() {
                if create
                    || self
                        .repo
                        .refs()
                        .table_logs()
                        .is_ok_and(|logs| logs.contains_key(name))
                {
                    let _ = self.repo.refs().append_table_log(name, &line);
                }
                continue;
            }
            if create {
                // Left over from the logs of `name/…`.
                let common = StdFs::new(self.repo.common_dir());
                crate::refs::remove_empty_dirs(&common, &alloc::format!("logs/{name}"));
            }
            let _ = append(&self.repo.reflog_path(name), &line, create);
        }
    }
}

/// The refs to keep a log for: the one written, and the symbolic ones it was
/// reached by.
fn log_names<'a>(update: &'a Update, commands: &'a [RefUpdateCommand]) -> BTreeSet<&'a str> {
    let given = update.commands.iter().map(|&i| commands[i].name.as_str());
    given.chain([update.target.as_str()]).collect()
}

/// Appends `line` to `file`, creating it only if so told.
fn append(file: &Path, line: &[u8], create: bool) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = file.parent().filter(|_| create) {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    let mut file = options.append(true).create(create).open(file)?;
    file.write_all(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{Commit, Signature};
    use crate::odb::MemoryOdb;
    use std::path::PathBuf;

    fn policy(text: &str) -> Result<Policy> {
        Policy::from_config(&Config::parse(text).unwrap())
    }

    #[test]
    fn settings() {
        let p = policy("").unwrap();
        assert_eq!(
            (p.current_branch, p.delete_current),
            (Deny::Refuse, Deny::Refuse)
        );
        // Stricter than git.
        assert!(p.non_fast_forwards);
        let p = policy("[receive]\n\tdenyNonFastForwards = false").unwrap();
        assert!(!p.non_fast_forwards);

        for (value, deny) in [
            ("refuse", Deny::Refuse),
            ("true", Deny::Refuse),
            ("Warn", Deny::Warn),
            ("ignore", Deny::Accept),
            ("no", Deny::Accept),
            ("updateInstead", Deny::UpdateInstead),
        ] {
            let p = policy(&alloc::format!("[receive]\n\tdenyCurrentBranch = {value}")).unwrap();
            assert_eq!(p.current_branch, deny, "{value}");
        }
        // Something was to be forbidden, but what?
        for text in [
            "denyCurrentBranch = maybe",
            "denyDeletes = x",
            "maxInputSize = -1",
        ] {
            assert!(
                policy(&alloc::format!("[receive]\n\t{text}")).is_err(),
                "{text}"
            );
        }

        for (value, size) in [("0", None), ("50", Some(50)), ("2k", Some(2048))] {
            let p = policy(&alloc::format!("[receive]\n\tmaxInputSize = {value}")).unwrap();
            assert_eq!(p.max_input, size);
        }
        assert!(policy("[transfer]\n\tfsckObjects").unwrap().fsck);
        let both = "[receive]\n\tfsckObjects = false\n[transfer]\n\tfsckObjects = true";
        assert!(!policy(both).unwrap().fsck);
    }

    #[test]
    fn hidden_refs() {
        let p = policy(
            "[receive]\n\thideRefs = refs/hid/\n\thideRefs = !refs/hid/x\n\
             [transfer]\n\thideRefs = ^refs/tags\n",
        )
        .unwrap();
        for hidden in ["refs/hid/y", "refs/hid", "refs/tags/v1"] {
            assert!(p.hides(hidden), "{hidden}");
        }
        for visible in [
            "refs/hid/x",
            "refs/hid/x/y",
            "refs/hidden/y",
            "refs/heads/tags",
        ] {
            assert!(!p.hides(visible), "{visible}");
        }
        // The later one counts, whichever section it is in.
        let show = "[receive]\n\thideRefs = !refs/x\n";
        let hide = "[transfer]\n\thideRefs = refs/x\n";
        assert!(
            policy(&alloc::format!("{show}{hide}"))
                .unwrap()
                .hides("refs/x/y")
        );
        assert!(
            !policy(&alloc::format!("{hide}{show}"))
                .unwrap()
                .hides("refs/x/y")
        );
    }

    #[test]
    fn names_and_conflicts() {
        for good in ["refs/heads/a", "refs/tags/a/b", "refs/foo/bar"] {
            assert!(is_pushable(good, false), "{good}");
        }
        for bad in [
            "HEAD",
            "FETCH_HEAD",
            "heads/a",
            "refs/a",
            "refs/heads",
            "refs/heads/",
            "refs/heads/a..b",
            "refs/heads/a.lock",
            "refs/heads/../../config",
            "refs/bisect/bad",
            "refs/worktree/x",
            "main-worktree/HEAD",
        ] {
            assert!(!is_pushable(bad, false), "{bad}");
        }
        assert!(is_pushable("refs/stash", true) && !is_pushable("HEAD", true));

        let names = ["refs/heads/a", "refs/heads/b/c", "refs/heads/b-c"].into();
        for clash in ["refs/heads/a/x", "refs/heads/b"] {
            assert!(check_conflict(&names, clash).is_err(), "{clash}");
        }
        for fine in ["refs/heads/ab", "refs/heads/b/d", "refs/heads/a"] {
            assert!(check_conflict(&names, fine).is_ok(), "{fine}");
        }
    }

    #[test]
    fn fsck_of_commits_and_trees() {
        let algo = HashAlgo::Sha1;
        let check = |ty, payload: &[u8]| check_object(algo, ty, payload, &mut BTreeSet::new());
        let tree = "1".repeat(40);
        let commit = |author: &str| {
            let good = "A <a@e> 1 +0000";
            alloc::format!("tree {tree}\nauthor {author}\ncommitter {good}\n\nm\n").into_bytes()
        };
        assert!(
            check(
                ObjectType::Commit,
                &commit("A U Thor <a@e> 1700000000 -0130")
            )
            .is_ok()
        );
        for bad in [
            "A 1 +0000",
            "A<a@e> 1 +0000",
            "<a@e> 1 +0000",
            "A <a>e> 1 +0000",
            "A <a@e>1 +0000",
            "A <a@e> x +0000",
            "A <a@e> 01 +0000",
            "A <a@e> 1 +000",
            "A <a@e> 99999999999999999999 +0000",
            "A\0 <a@e> 1 +0000",
        ] {
            assert!(check(ObjectType::Commit, &commit(bad)).is_err(), "{bad:?}");
        }

        let entry = |mode: &str, name: &str| {
            let mut out = alloc::format!("{mode} {name}\0").into_bytes();
            out.extend_from_slice(&[1; 20]);
            out
        };
        let good = [
            entry("100644", "a.b"),
            entry("40000", "a"),
            entry("100664", "b"),
        ]
        .concat();
        assert!(check(ObjectType::Tree, &good).is_ok());
        for bad in [
            entry("0100644", "a"),
            entry("100644", ""),
            entry("40000", ".."),
            entry("40000", ".GIT"),
            entry("100644", "a/b"),
            entry("120000", ".gitmodules"),
            [entry("100644", "a"), entry("100644", "a")].concat(),
            [entry("100644", "b"), entry("100644", "a")].concat(),
            b"100644 a\0short".to_vec(),
        ] {
            assert!(check(ObjectType::Tree, &bad).is_err(), "{bad:?}");
        }
    }

    /// A new commit without a parent, and its tree.
    fn new_commit(odb: &impl ObjectDatabase, message: &str) -> ObjectId {
        let who = Signature {
            name: b"T".to_vec(),
            email: b"t@e".to_vec(),
            time: 1,
            tz: b"+0000".to_vec(),
        };
        let commit = Commit {
            tree: odb.write(ObjectType::Tree, b"").unwrap(),
            parents: Vec::new(),
            author: who.clone(),
            committer: who,
            extra_headers: Vec::new(),
            message: message.as_bytes().to_vec(),
        };
        odb.write(ObjectType::Commit, &commit.serialize()).unwrap()
    }

    /// A push of `commands`, with a pack of everything in `odb`.
    fn request(odb: &MemoryOdb, commands: &[(ObjectId, ObjectId, &str)]) -> Vec<u8> {
        let mut request = PushRequest::default();
        request.capabilities.add_flag("report-status");
        let mut writer = crate::pack::PackWriter::new(odb.algo());
        for (old, new, name) in commands {
            request.commands.push(RefUpdateCommand {
                old: *old,
                new: *new,
                name: name.to_string(),
            });
            for id in crate::walk::reachable_objects(odb, &[*new]).unwrap() {
                if let Ok((ty, payload)) = odb.read(&id) {
                    writer.add(ty, &payload);
                }
            }
        }
        let mut out = request.encode().unwrap();
        out.extend_from_slice(&writer.finish().unwrap().pack);
        out
    }

    fn report(response: &[u8]) -> ReportStatus {
        ReportStatus::parse(&pktline::decode_all(response).unwrap()).unwrap()
    }

    fn scratch(name: &str) -> PathBuf {
        let name = alloc::format!("puregit-receive-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn of_simultaneous_pushes_one_wins() {
        let dir = scratch("race");
        let zero = ObjectId::zero(HashAlgo::Sha1);
        Repository::init_at(&dir, None, HashAlgo::Sha1).unwrap();
        for round in 0..10 {
            let name = alloc::format!("refs/heads/race/{round}");
            let start = std::sync::Barrier::new(8);
            let wins: Vec<ObjectId> = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..8)
                    .map(|n| {
                        let (dir, name, start) = (&dir, &name, &start);
                        scope.spawn(move || {
                            let odb = MemoryOdb::new(HashAlgo::Sha1);
                            let id = new_commit(&odb, &alloc::format!("{round}.{n}\n"));
                            let request = request(&odb, &[(zero, id, name)]);
                            let repo = Repository::open(dir).unwrap();
                            start.wait();
                            let response = crate::server::receive_pack(&repo, &request).unwrap();
                            report(&response).is_ok().then_some(id)
                        })
                    })
                    .collect();
                threads
                    .into_iter()
                    .filter_map(|t| t.join().unwrap())
                    .collect()
            });
            assert_eq!(wins.len(), 1, "round {round}");
            let repo = Repository::open(&dir).unwrap();
            assert_eq!(repo.refs().resolve(&name).unwrap(), wins[0]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_repository_the_same_defaults_hold() {
        let dir = scratch("over");
        std::fs::create_dir_all(&dir).unwrap();
        let algo = HashAlgo::Sha1;
        let (server, client) = (MemoryOdb::new(algo), MemoryOdb::new(algo));
        let refs = RefStore::new(StdFs::new(&dir), algo);
        refs.update("HEAD", &Reference::Symbolic("refs/heads/main".into()))
            .unwrap();
        let zero = ObjectId::zero(algo);
        let (a, b) = (new_commit(&client, "a\n"), new_commit(&client, "b\n"));
        let push = |commands: &[(ObjectId, ObjectId, &str)]| {
            let request = request(&client, commands);
            let response =
                crate::server::receive_pack_over(&server, &refs, &request, &|_| Ok(()), &|_| {});
            report(&response.unwrap())
        };
        assert!(push(&[(zero, a, "refs/heads/main")]).is_ok());
        let before = server.len();
        for (old, new, name) in [
            (a, b, "refs/heads/main"),    // not a fast-forward
            (zero, b, "refs/heads/main"), // exists
            (a, zero, "refs/heads/main"), // HEAD
            (zero, b, "refs/heads/main/x"),
            (zero, b, "refs/x"),
            (zero, b, "HEAD"),
        ] {
            assert!(!push(&[(old, new, name)]).is_ok(), "{name}");
            assert_eq!(server.len(), before, "{name}: left an object behind");
        }
        assert_eq!(refs.resolve("refs/heads/main").unwrap(), a);
        // An object that is not there and does not come along either.
        let elsewhere = ObjectId::from_bytes(algo, &[9; 20]).unwrap();
        assert!(!push(&[(zero, elsewhere, "refs/heads/y")]).is_ok());
        assert!(push(&[(zero, b, "refs/heads/y")]).is_ok());
        assert!(push(&[(b, zero, "refs/heads/y")]).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
