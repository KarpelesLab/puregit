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
//! 3. the objects are stored, so that
//! 4. the caller's hook, which has the last word, can look at them;
//! 5. the refs are written.
//!
//! In a [`Repository`], the last step is that of [`RefWriter`]: it locks each
//! ref the way git does and then checks again that it still has the value the
//! client knows of, so that of two pushes at the same time one is refused. It
//! also moves the work tree along if so configured, and writes the reflog. With
//! only a [`RefStore`] there is no access to any of that; see
//! [`receive_pack_over`](super::receive_pack_over).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{PostReceiveHook, UpdateHook, split_at_flush};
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
    /// Accept it. Git's `warn` is the same here: there is no channel open to
    /// send the client a warning on.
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
    advertise_atomic: bool,
    hidden: Vec<String>,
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
            advertise_atomic: true,
            hidden: Vec::new(),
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
                ("warn" | "ignore", _) | (_, Some(false)) => Ok(Deny::Accept),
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
                let size = parse_size(v).ok_or_else(|| bad_setting("receive", "maxInputSize", v));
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
            advertise_atomic: flag("advertiseAtomic", default.advertise_atomic)?,
            hidden: hide_patterns(config),
        })
    }

    /// Whether to tell clients that they can ask for an atomic push.
    pub(super) fn advertises_atomic(&self) -> bool {
        self.advertise_atomic
    }

    /// The largest pack to accept, in bytes.
    pub(super) fn max_input(&self) -> Option<u64> {
        self.max_input
    }

    /// Whether `receive.hideRefs` or `transfer.hideRefs` hides the ref `name`:
    /// the last pattern that fits decides.
    pub(super) fn hides(&self, name: &str) -> bool {
        for pattern in self.hidden.iter().rev() {
            let (hide, pattern) = match pattern.strip_prefix('!') {
                Some(rest) => (false, rest),
                None => (true, pattern.as_str()),
            };
            // `^` stands for the name before a namespace is taken off, which is
            // the same without namespaces.
            let pattern = pattern.strip_prefix('^').unwrap_or(pattern);
            let pattern = pattern.trim_end_matches('/');
            if let Some(rest) = name.strip_prefix(pattern)
                && (rest.is_empty() || rest.starts_with('/'))
            {
                return hide;
            }
        }
        false
    }
}

fn bad_setting(section: &str, name: &str, value: &str) -> Error {
    Error::Config(alloc::format!("bad value '{value}' for '{section}.{name}'"))
}

/// A boolean as git reads one; `None` if it is not one.
fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" | "" => Some(false),
        v => v.parse::<i64>().ok().map(|n| n != 0),
    }
}

/// A size with an optional `k`, `m` or `g`.
fn parse_size(v: &str) -> Option<u64> {
    let v = v.trim();
    let (digits, unit) = match v.chars().last()?.to_ascii_lowercase() {
        'k' => (&v[..v.len() - 1], 1 << 10),
        'm' => (&v[..v.len() - 1], 1 << 20),
        'g' => (&v[..v.len() - 1], 1 << 30),
        _ => (v, 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

/// The values of `transfer.hideRefs` and `receive.hideRefs` in the order they
/// come in, which matters where one takes back what another says.
fn hide_patterns(config: &Config) -> Vec<String> {
    let mut out = Vec::new();
    // A `Config` tells the order within one key only, but its text form keeps
    // that of the sections; a line break in a value is escaped there.
    let text = config.serialize();
    let mut starts: Vec<usize> = (text.match_indices("\n[")).map(|(at, _)| at + 1).collect();
    starts.insert(0, 0);
    starts.push(text.len());
    for part in starts.windows(2) {
        let Ok(part) = Config::parse(&text[part[0]..part[1]]) else {
            continue;
        };
        for section in ["transfer", "receive"] {
            let values = part.get_all(section, None, "hideRefs");
            out.extend(values.into_iter().map(str::to_string));
        }
    }
    out
}

// ---- the received objects --------------------------------------------------

/// The objects of a push on top of those that were there before, so that both
/// can be read while it is not decided yet whether to keep the former.
struct Quarantine<'a, D> {
    base: &'a D,
    received: BTreeMap<ObjectId, (ObjectType, Vec<u8>)>,
}

impl<'a, D: ObjectDatabase> Quarantine<'a, D> {
    /// Decodes `pack`, which may be empty. The error is for the client to read.
    fn unpack(base: &'a D, pack: &[u8], policy: &Policy) -> core::result::Result<Self, String> {
        let mut quarantine = Quarantine {
            base,
            received: BTreeMap::new(),
        };
        if pack.is_empty() {
            return Ok(quarantine);
        }
        if policy.max_input.is_some_and(|max| pack.len() as u64 > max) {
            return Err("pack exceeds maximum allowed size".to_string());
        }
        let algo = base.algo();
        let resolver = |id: &ObjectId| base.read(id);
        let (objects, end) = crate::pack::explode_pack_prefix(pack, algo, &resolver)
            .map_err(|e| one_line(&e.to_string()))?;
        let (body, trailer) = pack[..end].split_at(end - algo.raw_len());
        if crate::hash::hash_bytes(algo, body) != trailer {
            return Err("pack is corrupt: checksum mismatch".to_string());
        }
        for (id, ty, payload) in objects {
            quarantine.received.insert(id, (ty, payload));
        }
        if policy.fsck {
            quarantine.fsck()?;
        }
        Ok(quarantine)
    }

    /// `receive.fsckObjects`: checks the form of every object received.
    fn fsck(&self) -> core::result::Result<(), String> {
        let mut modules = BTreeSet::new();
        for (id, (ty, payload)) in &self.received {
            check_object(self.algo(), *ty, payload, &mut modules)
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
    fn keep(&self, wanted: &BTreeSet<ObjectId>) -> Result<()> {
        for (id, (ty, payload)) in &self.received {
            if wanted.contains(id) {
                self.base.write(*ty, payload)?;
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
            Some(object) => Ok(object.clone()),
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
    let mut previous: Option<Vec<u8>> = None;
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
        if is_dot_gitmodules(name) {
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
        let mut key = name.to_vec();
        if mode & 0o170000 == 0o040000 {
            key.push(b'/');
        }
        if previous.is_some_and(|previous| previous >= key) {
            return Err("not properly sorted");
        }
        previous = Some(key);
    }
    Ok(())
}

/// Whether some file system could take `name` for `.gitmodules`: in any case,
/// with trailing dots or spaces, by its short name, or with code points in it
/// that HFS+ ignores.
fn is_dot_gitmodules(name: &[u8]) -> bool {
    let text = String::from_utf8_lossy(name);
    let text: String = (text.chars())
        .filter(|c| {
            !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{206a}'..='\u{206f}' | '\u{feff}')
        })
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let text = text.split(':').next().unwrap_or_default();
    let text = text.trim_end_matches(['.', ' ']);
    text == ".gitmodules" || matches!(text.strip_prefix("gitmod~"), Some("1" | "2" | "3" | "4"))
}

/// Checks a `.gitmodules` file for what has been used to attack those who clone
/// a repository with its submodules.
fn check_gitmodules(payload: &[u8]) -> core::result::Result<(), &'static str> {
    // Git only warns about one it cannot parse.
    let Some(config) = core::str::from_utf8(payload)
        .ok()
        .and_then(|text| Config::parse(text).ok())
    else {
        return Ok(());
    };
    for name in config.subsections("submodule") {
        if name.split(['/', '\\']).any(|part| part == "..") {
            return Err("disallowed submodule name");
        }
        let has = |key: &str, bad: fn(&str) -> bool| {
            (config.get_all("submodule", Some(name), key))
                .into_iter()
                .any(bad)
        };
        if has("url", |url| {
            url.starts_with('-') || url.contains('\n') || url.to_ascii_lowercase().contains("%0a")
        }) {
            return Err("disallowed submodule url");
        }
        if has("path", |path| path.starts_with('-')) {
            return Err("disallowed submodule path");
        }
        if has("update", |update| update.starts_with('!')) {
            return Err("disallowed submodule update setting");
        }
    }
    Ok(())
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

    /// The same in a repository, where a directory of that name, which refs
    /// `name/…` have left behind, can be told from a broken ref.
    fn in_repository(repo: &Repository, name: &str) -> Current {
        if !repo.common_dir().join(name).is_dir() {
            return Current::of(repo.refs(), name);
        }
        match repo.refs().packed() {
            Ok(packed) => (packed.iter().find(|r| r.name == name))
                .map_or(Current::Missing, |r| Current::Is(r.id)),
            Err(_) => Current::Broken,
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

/// The ref that `name` leads to: itself, unless it is a symbolic ref.
fn follow<V: Vfs>(refs: &RefStore<V>, name: &str) -> Option<String> {
    let mut name = name.to_string();
    for _ in 0..5 {
        match refs.lookup(&name) {
            Ok(Reference::Symbolic(next)) => name = next,
            _ => return Some(name),
        }
    }
    None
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
    writer: Option<RefWriter<'a>>,
    hook: &'a UpdateHook<'a>,
    commands: &'a [RefUpdateCommand],
    /// Where the history of the repository ends.
    shallow: BTreeSet<ObjectId>,
    /// Whether the client says that its own history is cut short.
    client_is_shallow: bool,
    atomic: bool,
}

/// Handles a push: see the [module docs](self). `repo` is the repository that
/// `odb` and `refs` are part of, if there is one.
pub(super) fn receive<D, V>(
    odb: &D,
    refs: &RefStore<V>,
    repo: Option<&Repository>,
    policy: &Policy,
    request: &[u8],
    hook: &UpdateHook<'_>,
    post: &PostReceiveHook<'_>,
) -> Result<Vec<u8>>
where
    D: ObjectDatabase,
    V: Vfs,
{
    // The commands are pkt-lines up to the first flush; then comes the pack,
    // unless there is nothing but deletions.
    let (command_bytes, pack_start) = split_at_flush(request)?;
    let packets = pktline::decode_all(command_bytes)?;
    let req = PushRequest::parse(odb.algo(), &packets)?;
    let quarantine = Quarantine::unpack(odb, &request[pack_start..], policy);

    let mut outcomes = Outcomes(alloc::vec![None; req.commands.len()]);
    let unpack = match quarantine {
        Err(reason) => {
            for i in 0..req.commands.len() {
                outcomes.refuse(i, "unpacker error");
            }
            Err(reason)
        }
        Ok(objects) => {
            let push = Push {
                objects: &objects,
                refs,
                policy,
                writer: repo.map(|repo| RefWriter { repo, policy }),
                hook,
                commands: &req.commands,
                shallow: match repo {
                    Some(repo) => repo.shallow()?.into_iter().collect(),
                    None => BTreeSet::new(),
                },
                client_is_shallow: packets
                    .iter()
                    .any(|p| matches!(p, Packet::Data(d) if d.starts_with(b"shallow "))),
                atomic: req.capabilities.has("atomic"),
            };
            push.run(&mut outcomes)?;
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
        post(&results);
    }
    ReportStatus {
        unpack,
        refs: (results.into_iter())
            .map(|(name, result)| RefStatus::new(name, result))
            .collect(),
    }
    .encode()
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
            let Some(target) = follow(self.refs, &command.name) else {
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
        if good.len() < connected {
            // Keep nothing that came for those just refused.
            let news: Vec<ObjectId> = (good.iter().map(|u| u.new))
                .filter(|id| !id.is_zero())
                .collect();
            wanted = self.reach(&news, &tips).unwrap_or_default();
        }

        if self.objects.keep(&wanted).is_err() {
            for update in &good {
                outcomes.set(update, &Err("failed to store the objects".to_string()));
            }
            return Ok(());
        }
        good.retain(|update| {
            let verdict =
                (update.commands.iter()).try_for_each(|&i| (self.hook)(&self.commands[i]));
            if verdict.is_err() {
                outcomes.set(update, &verdict);
            }
            verdict.is_ok()
        });
        if self.give_up(&good, outcomes) {
            return Ok(());
        }

        let groups = if self.atomic { good.len().max(1) } else { 1 };
        for group in good.chunks(groups) {
            let written = match &self.writer {
                Some(writer) => writer.write(group, self.commands),
                None => self.write_plainly(group),
            };
            for (update, outcome) in group.iter().zip(written) {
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
        update.check_old(&match &self.writer {
            Some(writer) => Current::in_repository(writer.repo, &update.target),
            None => Current::of(self.refs, &update.target),
        })?;
        if update.new.is_zero() && self.policy.deletes && update.target.starts_with("refs/heads/") {
            return Err("deletion prohibited".to_string());
        }
        match &self.writer {
            Some(writer) => writer.worktrees_to_move(update).map(|_| ()),
            // Nothing tells whether it is checked out, but it will be in a
            // clone.
            None if update.new.is_zero()
                && self.policy.delete_current != Deny::Accept
                && follow(self.refs, "HEAD").as_ref() == Some(&update.target) =>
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

    /// Writes refs with what a [`RefStore`] offers. Each is looked at again right
    /// before, but there is no way to keep others from writing it in between.
    fn write_plainly(&self, group: &[&Update]) -> Vec<Outcome> {
        let check = |u: &&Update| u.check_old(&Current::of(self.refs, &u.target));
        if let Some((at, reason)) = first_error(group.iter().map(check)) {
            return all_failed(group.len(), at, reason);
        }
        let mut written = alloc::vec![Ok(()); group.len()];
        for (i, update) in deletions_first(group) {
            let result = match update.new.is_zero() {
                true => self.refs.delete(&update.target),
                false => (self.refs).update(&update.target, &Reference::Direct(update.new)),
            };
            written[i] = result.map_err(|_| "failed to update ref".to_string());
        }
        written
    }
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

fn first_error(outcomes: impl Iterator<Item = Outcome>) -> Option<(usize, String)> {
    outcomes
        .enumerate()
        .find_map(|(i, o)| o.err().map(|reason| (i, reason)))
}

/// The outcomes for a group of `len` in which that at `at` spoiled it for all.
fn all_failed(len: usize, at: usize, reason: String) -> Vec<Outcome> {
    let mut out = alloc::vec![Err(ATOMIC_FAILURE.to_string()); len];
    out[at] = Err(reason);
    out
}

// ---- writing refs in a repository ------------------------------------------

const DELETES_CURRENT: &str = "deletion of the current branch prohibited";

/// How long to wait for another process that is writing the same ref, and for
/// one writing `packed-refs`. These are git's defaults.
const REF_LOCK_TIMEOUT: Duration = Duration::from_millis(100);
const PACKED_REFS_TIMEOUT: Duration = Duration::from_millis(1000);

/// Writes the refs of a repository.
struct RefWriter<'a> {
    repo: &'a Repository,
    policy: &'a Policy,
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

impl RefWriter<'_> {
    /// Carries out all of `group`, or nothing if one of the refs has changed or
    /// cannot be locked, or a work tree is in the way.
    fn write(&self, group: &[&Update], commands: &[RefUpdateCommand]) -> Vec<Outcome> {
        let fail = |at, reason| all_failed(group.len(), at, reason);
        // What the locks protect starts here: until they are released, nobody
        // who keeps to the protocol changes these refs.
        let mut locks = Vec::new();
        for (i, update) in group.iter().enumerate() {
            match self.lock(update) {
                Ok(lock) => locks.push(Some(lock)),
                Err(reason) => return fail(i, reason),
            }
        }
        let mut moved: Vec<Vec<Moved>> = Vec::new();
        for (i, update) in group.iter().enumerate() {
            let mut here = Vec::new();
            // This asks again: a branch may have been checked out since.
            let outcome = self.worktrees_to_move(update).and_then(|worktrees| {
                worktrees.iter().try_for_each(|w| {
                    here.push(self.move_work_tree(w, update)?);
                    Ok(())
                })
            });
            moved.push(here);
            if let Err(reason) = outcome {
                moved.iter().flatten().for_each(Moved::undo);
                return fail(i, reason);
            }
        }
        let mut written = alloc::vec![Ok(()); group.len()];
        for (i, update) in deletions_first(group) {
            let Some(lock) = locks[i].take() else {
                continue;
            };
            let result = match update.new.is_zero() {
                true => self.delete(update, commands, lock),
                false => {
                    self.log(update, commands);
                    lock.commit()
                }
            };
            if result.is_err() {
                moved[i].iter().for_each(Moved::undo);
            }
            written[i] = result.map_err(|_| "failed to update ref".to_string());
        }
        written
    }

    /// Locks the ref of `update` and checks that it has the value expected.
    fn lock(&self, update: &Update) -> core::result::Result<Lock, String> {
        let contents = Reference::Direct(update.new).to_file_contents();
        let common = self.repo.common_dir();
        let lock = Lock::take(common, &update.target, &contents, REF_LOCK_TIMEOUT)
            .map_err(|_| "failed to lock ref".to_string())?;
        update.check_old(&Current::in_repository(self.repo, &update.target))?;
        Ok(lock)
    }

    /// Checks whether `update` may be made in view of what is checked out, and
    /// returns the worktrees whose files are to be updated with it.
    fn worktrees_to_move(&self, update: &Update) -> core::result::Result<Vec<Worktree>, String> {
        let target = update.target.as_str();
        let unreadable = |_| "cannot tell whether the branch is checked out".to_string();
        let config = self.repo.effective_config().map_err(unreadable)?;
        // Where `MAIN` and `main` are the same file, they are the same branch.
        let fold = config.get_bool("core", None, "ignorecase") == Some(true);
        let is_target = |name: &str| {
            follow(self.repo.refs(), name).is_some_and(|name| match fold {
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
        let move_them = !users.is_empty() && self.policy.current_branch == Deny::UpdateInstead;
        if !users.is_empty() && self.policy.current_branch == Deny::Refuse {
            return Err("branch is currently checked out".to_string());
        }
        // For a bare repository, `HEAD` says which branch to check out in a
        // clone.
        if update.new.is_zero()
            && (move_them
                || self.policy.delete_current != Deny::Accept
                    && (!users.is_empty() || is_target("HEAD") || is_target("main-worktree/HEAD")))
        {
            return Err(DELETES_CURRENT.to_string());
        }
        Ok(if move_them { users } else { Vec::new() })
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

    /// Deletes a ref with its reflog.
    fn delete(&self, update: &Update, commands: &[RefUpdateCommand], lock: Lock) -> Result<()> {
        let common = self.repo.common_dir();
        let name = update.target.as_str();
        // From `packed-refs` first, or an old value would show up for a moment.
        // The lock on it is taken even if the ref is not in there: somebody may
        // be about to add it.
        let packed = Lock::take(common, "packed-refs", b"", PACKED_REFS_TIMEOUT)?;
        match std::fs::read(common.join("packed-refs")) {
            Ok(old) => {
                if let Some(new) = without_ref(&old, name) {
                    std::fs::write(&packed.file, new)?;
                    packed.commit()?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        match std::fs::remove_file(common.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        for log in log_names(update, commands) {
            let _ = std::fs::remove_file(self.repo.reflog_path(log));
            prune_empty_parents(&common.join("logs"), log);
        }
        drop(lock);
        Ok(())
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
    if create {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Left over from the logs of `name/…`.
        remove_empty_dirs(file);
    }
    let mut options = std::fs::OpenOptions::new();
    let mut file = options.append(true).create(create).open(file)?;
    file.write_all(line)
}

/// `packed`, the contents of a `packed-refs` file, without the ref `name`;
/// `None` if it is not in there.
fn without_ref(packed: &[u8], name: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(packed.len());
    let mut dropping = false;
    let mut found = false;
    for line in packed.split_inclusive(|&b| b == b'\n') {
        // A line with a peeled tag belongs to the one before.
        if !line.starts_with(b"^") {
            let text = line.trim_ascii_end();
            dropping = !text.starts_with(b"#")
                && (text.iter().position(|&b| b == b' '))
                    .is_some_and(|at| &text[at + 1..] == name.as_bytes());
            found |= dropping;
        }
        if !dropping {
            out.extend_from_slice(line);
        }
    }
    found.then_some(out)
}

/// A lock on a file `<name>`, in the form of a file `<name>.lock` with what is to
/// take its place. Unless [committed](Self::commit), it is removed again.
struct Lock {
    root: PathBuf,
    name: String,
    /// The lock file.
    file: PathBuf,
    held: bool,
}

impl Lock {
    /// Locks the file `name` in `root`, waiting for up to `timeout` for whoever
    /// has it locked.
    fn take(root: &Path, name: &str, contents: &[u8], timeout: Duration) -> Result<Lock> {
        let path = alloc::format!("{name}.lock");
        let start = Instant::now();
        let mut pause = Duration::from_millis(1);
        while let Err(e) = StdFs::new(root).create_new(&path, contents) {
            if start.elapsed() >= timeout {
                return Err(e);
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(50));
        }
        Ok(Lock {
            root: root.to_path_buf(),
            name: name.to_string(),
            file: root.join(path),
            held: true,
        })
    }

    /// Puts the lock file in the place of the one it locks.
    fn commit(mut self) -> Result<()> {
        let place = self.root.join(&self.name);
        remove_empty_dirs(&place);
        std::fs::rename(&self.file, place)?;
        self.held = false;
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if self.held {
            let _ = std::fs::remove_file(&self.file);
            prune_empty_parents(&self.root, &self.name);
        }
    }
}

/// Removes the directories that the ref `name` was in, below `root`, as long as
/// they are empty; but not `refs/heads` and its like.
fn prune_empty_parents(root: &Path, name: &str) {
    for (at, _) in name.rmatch_indices('/') {
        let dir = &name[..at];
        if !(dir.strip_prefix("refs/")).is_some_and(|rest| rest.contains('/'))
            || std::fs::remove_dir(root.join(dir)).is_err()
        {
            return;
        }
    }
}

/// Removes `dir` if it is a directory without any files in it, only further
/// directories: what refs `dir/…` leave behind.
fn remove_empty_dirs(dir: &Path) {
    // Not followed if it is a symbolic link.
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        remove_empty_dirs(&entry.path());
    }
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{Commit, Signature};
    use crate::odb::MemoryOdb;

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
            ("Warn", Deny::Accept),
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
    fn packed_refs_lines_are_removed_with_their_peeled_tag() {
        let packed = b"# pack-refs with: x \n1 refs/heads/a\n2 refs/tags/t\n^3\n4 refs/tags/tt\n";
        assert_eq!(
            without_ref(packed, "refs/tags/t").unwrap(),
            b"# pack-refs with: x \n1 refs/heads/a\n4 refs/tags/tt\n"
        );
        assert_eq!(without_ref(packed, "refs/tags"), None);
        assert_eq!(without_ref(packed, "pack-refs with: x"), None);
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
