//! Git LFS file locking API. The library returns one page per request.
use super::*;
use crate::lfs::json::{Json, escape};
use std::io::Read;

/// A server-side LFS file lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLock {
    /// Server-assigned identifier.
    pub id: String,
    /// Worktree-relative path.
    pub path: String,
    /// Display name of the user who created the lock.
    pub owner: Option<String>,
    /// RFC 3339 timestamp from the server.
    pub locked_at: String,
}

/// Parameters for one page of a lock listing.
#[derive(Clone, Copy, Debug, Default)]
pub struct LockQuery<'a> {
    /// Full ref name, normally the checked-out branch.
    pub reference: Option<&'a str>,
    /// Restrict ordinary listings to a path.
    pub path: Option<&'a str>,
    /// Restrict ordinary listings to a lock ID.
    pub id: Option<&'a str>,
    /// Continuation token from a previous page.
    pub cursor: Option<&'a str>,
    /// Maximum number of locks to request.
    pub limit: Option<usize>,
}

/// A page of locks, optionally classified by ownership.
#[derive(Clone, Debug, Default)]
pub struct LockPage {
    /// All locks in ordinary listings, or locks owned by the authenticated user in verified listings.
    pub locks: Vec<FileLock>,
    /// Locks owned by other users in verified listings.
    pub theirs: Vec<FileLock>,
    /// Opaque continuation token, if any.
    pub next_cursor: Option<String>,
}

fn invalid() -> Error {
    Error::Protocol("invalid Git LFS lock response".into())
}

fn field<'a>(value: &'a Json, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .ok_or_else(invalid)
}

impl FileLock {
    fn parse(value: &Json) -> Result<Self> {
        let path = field(value, "path")?;
        if !path
            .split('/')
            .all(|name| crate::object::tree::is_safe_path_component(name.as_bytes()))
        {
            return Err(invalid());
        }
        Ok(Self {
            id: field(value, "id")?.into(),
            path: path.into(),
            owner: match value.get("owner") {
                None | Some(Json::Null) => None,
                Some(o) => Some(field(o, "name")?.into()),
            },
            locked_at: field(value, "locked_at")?.into(),
        })
    }
}

fn encode(value: &str, query: bool) -> String {
    use core::fmt::Write;
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b' ' if query => out.push('+'),
            b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b if b.is_ascii_alphanumeric() => out.push(b as char),
            _ => write!(out, "%{b:02X}").unwrap(),
        }
    }
    out
}

fn reference_field(reference: Option<&str>) -> Option<String> {
    reference.map(|name| format!("\"ref\":{{\"name\":{}}}", escape(name)))
}

impl LfsClient {
    fn lock_request(&self, suffix: &str, body: Option<String>) -> Result<Json> {
        let url = format!("{}/locks{suffix}", self.endpoint.trim_end_matches('/'));
        let mut req = self
            .request(if body.is_some() { "POST" } else { "GET" }, &url)?
            .header("Accept", LFS_JSON)
            .header("Accept-Encoding", "identity");
        if let Some(body) = body {
            req = req.header("Content-Type", LFS_JSON).body(body.into_bytes());
        }
        let response = req.send_reader().map_err(map_err)?;
        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(Error::Protocol(format!("lfs locks: HTTP {status}")));
        }
        const LIMIT: u64 = 16 << 20;
        let mut text = String::new();
        response.take(LIMIT + 1).read_to_string(&mut text)?;
        if text.len() > LIMIT as usize {
            return Err(invalid());
        }
        Json::parse(&text)
    }

    /// Create a lock for a worktree-relative path on the given branch.
    pub fn lock(&self, path: &str, reference: Option<&str>) -> Result<FileLock> {
        if !path
            .split('/')
            .all(|name| crate::object::tree::is_safe_path_component(name.as_bytes()))
            || path.chars().any(char::is_control)
        {
            return Err(Error::Protocol("invalid LFS lock path".into()));
        }
        let mut fields = vec![format!("\"path\":{}", escape(path))];
        fields.extend(reference_field(reference));
        let reply = self.lock_request("", Some(format!("{{{}}}", fields.join(","))))?;
        let lock = FileLock::parse(reply.get("lock").ok_or_else(invalid)?)?;
        if lock.path != path {
            return Err(invalid());
        }
        Ok(lock)
    }

    /// Remove a lock by ID. Only request an ownership override when forced.
    pub fn unlock(&self, id: &str, reference: Option<&str>, force: bool) -> Result<FileLock> {
        if matches!(id, "" | "." | "..") || id.chars().any(char::is_control) {
            return Err(Error::Protocol("invalid LFS lock ID".into()));
        }
        let mut fields = vec![format!("\"force\":{force}")];
        fields.extend(reference_field(reference));
        let reply = self.lock_request(
            &format!("/{}/unlock", encode(id, false)),
            Some(format!("{{{}}}", fields.join(","))),
        )?;
        let lock = FileLock::parse(reply.get("lock").ok_or_else(invalid)?)?;
        if lock.id != id {
            return Err(invalid());
        }
        Ok(lock)
    }

    /// List file locks, or POST to the verification endpoint to distinguish
    /// locks owned by this user from those owned by other users.
    pub fn locks(&self, query: LockQuery<'_>, verify: bool) -> Result<LockPage> {
        let value = if verify {
            if query.id.is_some() || query.path.is_some() {
                return Err(Error::Protocol(
                    "verified lock lists cannot filter by path or ID".into(),
                ));
            }
            let mut fields = Vec::new();
            fields.extend(reference_field(query.reference));
            if let Some(cursor) = query.cursor {
                fields.push(format!("\"cursor\":{}", escape(cursor)));
            }
            if let Some(limit) = query.limit {
                fields.push(format!("\"limit\":{limit}"));
            }
            self.lock_request("/verify", Some(format!("{{{}}}", fields.join(","))))?
        } else {
            let limit = query.limit.map(|n| n.to_string());
            let mut suffix = String::new();
            for (key, value) in [
                ("cursor", query.cursor),
                ("id", query.id),
                ("limit", limit.as_deref()),
                ("path", query.path),
                ("refspec", query.reference),
            ] {
                if let Some(value) = value {
                    suffix.push(if suffix.is_empty() { '?' } else { '&' });
                    suffix.push_str(key);
                    suffix.push('=');
                    suffix.push_str(&encode(value, true));
                }
            }
            self.lock_request(&suffix, None)?
        };
        let parse = |field| -> Result<Vec<FileLock>> {
            match value.get(field) {
                Some(Json::Arr(values)) => values.iter().map(FileLock::parse).collect(),
                Some(Json::Null) => Ok(Vec::new()),
                _ => Err(invalid()),
            }
        };
        Ok(LockPage {
            locks: parse(if verify { "ours" } else { "locks" })?,
            theirs: if verify { parse("theirs")? } else { Vec::new() },
            next_cursor: match value.get("next_cursor") {
                None | Some(Json::Null) => None,
                Some(Json::Str(s)) if s.is_empty() => None,
                Some(Json::Str(s)) if s.len() <= 4096 => Some(s.clone()),
                _ => return Err(invalid()),
            },
        })
    }
}
