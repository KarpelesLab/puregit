//! What a client may fetch from a [`Repository`].
//!
//! The refs hidden by `transfer.hideRefs` or `uploadpack.hideRefs` are left out
//! of everything a client is told. What else it may *ask* for, by its id, is
//! decided by [`Access::refused`]:
//!
//! | | Protocol v0 and v1 | v0 and v1, stateless | v2 |
//! |---|---|---|---|
//! | what an advertised ref points at | yes | yes | yes |
//! | what a hidden ref points at | `allowTipSHA1InWant` | `allowTipSHA1InWant` | yes |
//! | a commit further down | `allowReachableSHA1InWant` | yes | yes |
//! | a tree or blob further down | yes (see below) | yes | yes |
//! | any other object | `allowAnySHA1InWant` | `allowAnySHA1InWant` | yes |
//!
//! *Further down* means reachable from an advertised ref, or, with either of the
//! first two settings, a hidden one. `allowReachableSHA1InWant` permits asking
//! for hidden refs as well.
//!
//! This is what `git upload-pack` does, with two exceptions for trees and blobs:
//!
//! - it refuses them where it refuses commits, which leaves a partial clone
//!   unable to get what the filter left out, unless the setting is changed. That
//!   an object can be reached from an advertised ref means that anyone can fetch
//!   it anyway, so they are allowed here unless `allowReachableSHA1InWant` is
//!   explicitly `false`;
//! - where it allows them, it does not check that they can be reached.
//!
//! In protocol v2, git gives out any object there is to whoever knows its id. So
//! hiding refs does not keep anything secret, as `git-config(1)` says too: what
//! must not be read belongs in another repository.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::receive::{bad_setting, parse_bool};
use super::upload::RefView;
use crate::config::Config;
use crate::error::Result;
use crate::object::ObjectType;
use crate::odb::ObjectDatabase;
use crate::oid::ObjectId;
use crate::repository::Repository;

/// The patterns of `transfer.hideRefs` and the same setting of one service.
#[derive(Debug, Clone, Default)]
pub(super) struct HiddenRefs(Vec<String>);

impl HiddenRefs {
    /// Those that count for the service with the settings `section.*`, in the
    /// order they come in, which matters where one takes back what another says.
    pub(super) fn from_config(config: &Config, section: &str) -> Self {
        let mut out = Vec::new();
        // A `Config` tells the order within one key only, but its text form keeps
        // that of the sections; a line break in a value is escaped there.
        let text = config.serialize();
        let mut starts: Vec<usize> = text.match_indices("\n[").map(|(at, _)| at + 1).collect();
        starts.insert(0, 0);
        starts.push(text.len());
        for part in starts.windows(2) {
            let Ok(part) = Config::parse(&text[part[0]..part[1]]) else {
                continue;
            };
            for section in ["transfer", section] {
                let values = part.get_all(section, None, "hideRefs");
                out.extend(values.into_iter().map(str::to_string));
            }
        }
        HiddenRefs(out)
    }

    /// Whether the ref `name` is hidden: the last pattern that fits decides.
    pub(super) fn hides(&self, name: &str) -> bool {
        for pattern in self.0.iter().rev() {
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

/// How a client talks to the server, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Conversation {
    /// v0 or v1 in one go: the refs are still those that were advertised.
    Stateful,
    /// v0 or v1 over HTTP: the refs may have moved since they were advertised.
    Stateless,
    /// Protocol v2.
    V2,
}

/// What clients may see and fetch of a repository, as of when this was made.
pub(super) struct Access<'a> {
    repo: &'a Repository,
    /// The refs to advertise, and what `HEAD` leads to, unless hidden.
    pub(super) refs: BTreeMap<String, ObjectId>,
    pub(super) head: Option<ObjectId>,
    /// What the hidden refs point at.
    hidden: Vec<ObjectId>,
    allow_tip: bool,
    allow_reachable: Option<bool>,
    allow_any: bool,
}

impl<'a> Access<'a> {
    pub(super) fn of(repo: &'a Repository) -> Result<Self> {
        let config = repo.effective_config()?;
        let patterns = HiddenRefs::from_config(&config, "uploadpack");
        let allow = |name: &str| match config.get("uploadpack", None, name) {
            Some(v) => match parse_bool(v) {
                None => Err(bad_setting("uploadpack", name, v)),
                allow => Ok(allow),
            },
            None => Ok(None),
        };
        let (hidden, refs): (BTreeMap<_, _>, BTreeMap<_, _>) = (repo.refs().list()?)
            .into_iter()
            .partition(|(name, _)| patterns.hides(name));
        Ok(Access {
            repo,
            refs,
            head: match patterns.hides("HEAD") {
                true => None,
                false => repo.head_id().ok(),
            },
            hidden: hidden.into_values().collect(),
            allow_tip: allow("allowTipSHA1InWant")? == Some(true),
            allow_reachable: allow("allowReachableSHA1InWant")?,
            allow_any: allow("allowAnySHA1InWant")? == Some(true),
        })
    }

    /// Whether to tell clients about `capability`, if the server has it.
    pub(super) fn offers(&self, capability: &str) -> bool {
        match capability {
            "allow-tip-sha1-in-want" => self.allow_any || self.allow_tip,
            // Without it, git's client does not even ask for the objects that
            // are missing in a partial clone.
            "allow-reachable-sha1-in-want" => self.allow_any || self.allow_reachable != Some(false),
            _ => true,
        }
    }

    /// The value of the ref `name`, a full name or `HEAD`, for a client asking
    /// for it by name.
    pub(super) fn lookup(&self, name: &str) -> Option<ObjectId> {
        match name {
            "HEAD" => self.head,
            _ => self.refs.get(name).copied(),
        }
    }

    /// The first of `wants` that the client may not have, or that there is not.
    pub(super) fn refused(
        &self,
        wants: &[ObjectId],
        how: Conversation,
    ) -> Result<Option<ObjectId>> {
        let odb = self.repo.objects();
        if let Some(missing) = wants.iter().find(|id| !odb.contains(id)) {
            return Ok(Some(*missing));
        }
        if self.allow_any || how == Conversation::V2 {
            return Ok(None);
        }
        let mut tips: BTreeSet<ObjectId> = self.refs.values().chain(&self.head).copied().collect();
        if self.allow_tip || self.allow_reachable == Some(true) {
            tips.extend(&self.hidden);
        }
        let others = wants.iter().filter(|id| !tips.contains(id));
        // Rarely are there any, so there is no need for this to be fast.
        let mut reachable: Option<BTreeSet<ObjectId>> = None;
        for id in others {
            let is_content = matches!(odb.read(id)?.0, ObjectType::Tree | ObjectType::Blob);
            let allowed = how == Conversation::Stateless
                || match self.allow_reachable {
                    Some(allowed) => allowed,
                    None => is_content,
                };
            if !allowed {
                return Ok(Some(*id));
            }
            if reachable.is_none() {
                let tips: Vec<ObjectId> = tips.iter().copied().collect();
                reachable = Some(crate::walk::reachable_objects(odb, &tips)?);
            }
            if !reachable.as_ref().is_some_and(|r| r.contains(id)) {
                return Ok(Some(*id));
            }
        }
        Ok(None)
    }
}

impl RefView for Access<'_> {
    /// Resolves a ref name the way `git upload-pack` does for `deepen-not`:
    /// the exact name, else `refs/<name>`, `refs/tags/<name>`,
    /// `refs/heads/<name>`. Hidden refs count, as they do there.
    fn resolve(&self, name: &str) -> Option<ObjectId> {
        [
            name.to_string(),
            alloc::format!("refs/{name}"),
            alloc::format!("refs/tags/{name}"),
            alloc::format!("refs/heads/{name}"),
        ]
        .iter()
        .find_map(|n| self.repo.refs().resolve(n).ok())
    }

    fn tags(&self) -> Vec<ObjectId> {
        (self.refs.iter())
            .filter(|(name, _)| name.starts_with("refs/tags/"))
            .map(|(_, id)| *id)
            .collect()
    }

    fn refused(&self, wants: &[ObjectId], stateless: bool) -> Result<Option<ObjectId>> {
        Access::refused(
            self,
            wants,
            match stateless {
                true => Conversation::Stateless,
                false => Conversation::Stateful,
            },
        )
    }
}
