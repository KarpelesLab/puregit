//! SSH transport over [`puressh`].
//!
//! Over SSH, git runs the pack program on the remote and speaks the pkt-line
//! protocol over the channel's stdio. Unlike HTTP (two stateless requests),
//! the whole conversation — ref advertisement *and* negotiation — happens on a
//! single `exec` channel, so this transport opens that channel in
//! [`discover`](Transport::discover) and keeps it open for the following
//! [`exchange`](Transport::exchange).
//!
//! The channel is an owned `puressh::shared::OwnedChannelStream` (a `Read +
//! Write`) obtained from a `puressh::shared::SharedClient`, so the transport can
//! hold the connection and the stream together without a self-referential
//! borrow.
//!
//! Authentication: password ([`SshTransport::with_password`]), public-key
//! ([`SshTransport::with_key`], or the default `~/.ssh/id_*`), and **ssh-agent**
//! (identities from `$SSH_AUTH_SOCK`, signed without the key ever leaving the
//! agent). Host keys are checked against `~/.ssh/known_hosts`, and
//! [`SshTransport::from_url`] resolves the host alias through `~/.ssh/config`
//! (`HostName`/`User`/`Port`/`IdentityFile`).

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::io::Write;
use std::sync::{Arc, Mutex};

use puressh::client::{Client, Config};
use puressh::key::PrivateKey;
use puressh::known_hosts::KnownHosts;
use puressh::shared::{OwnedChannelStream, SharedClient};

use super::stream;
use crate::error::{Error, Result};
use crate::oid::HashAlgo;
use crate::protocol::RefAdvertisement;

use super::{Service, Transport};

/// An SSH transport: connection coordinates plus the repository's hash algorithm.
pub struct SshTransport {
    host: String,
    port: u16,
    user: String,
    path: String,
    algo: HashAlgo,
    password: Option<String>,
    // Each hop has its own user, identity, and host-key policy. Explicit
    // credentials supplied to the destination never go to these hosts.
    jumps: Vec<SshTransport>,
    /// An explicit private-key file (OpenSSH PEM) and optional passphrase.
    key: Option<(std::path::PathBuf, Option<String>)>,
    /// Configured identities in order. An empty list means IdentityFile none.
    identities: Option<Vec<std::path::PathBuf>>,
    identities_only: bool,
    /// The live connection, opened lazily on the first `discover`.
    shared: Option<SharedClient>,
    /// The exec channel for the in-flight conversation.
    stream: Option<OwnedChannelStream>,
    /// Which service the open channel is running.
    service: Option<Service>,
}

impl SshTransport {
    /// Creates an SSH transport for `user@host:port` serving repository `path`.
    pub fn new(
        user: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        path: impl Into<String>,
        algo: HashAlgo,
    ) -> Self {
        SshTransport {
            host: host.into(),
            port,
            user: user.into(),
            path: path.into(),
            algo,
            password: None,
            jumps: Vec::new(),
            key: None,
            identities: None,
            identities_only: false,
            shared: None,
            stream: None,
            service: None,
        }
    }

    /// Parses an `ssh://[user@]host[:port]/path` or scp-style
    /// `[user@]host:path` URL into a transport. The default user is `git` and
    /// the default port 22.
    pub fn from_url(url: &str, algo: HashAlgo) -> Result<Self> {
        let (user, host, port, path) = parse_ssh_url(url)?;
        let mut transport = SshTransport::new(user, host, port, path, algo);
        // Resolve the host alias through `~/.ssh/config`, as ssh/git do.
        if let Some(text) = read_ssh_config() {
            transport.apply_config(&text, url)?;
        }
        Ok(transport)
    }

    /// Applies `~/.ssh/config` settings for this transport's host alias, given
    /// the raw `url` (used to tell which fields the URL set explicitly — those
    /// take precedence over the config).
    ///
    /// `HostName` rewrites the host after validation. `User` and `Port`
    /// fill in only what the URL left at its default; `IdentityFile` supplies a
    /// key when none was set explicitly.
    fn apply_config(&mut self, config_text: &str, url: &str) -> Result<()> {
        let jump = self.resolve_host(
            config_text,
            url_has_explicit_user(url),
            url_has_explicit_port(url),
        )?;
        if let Some(route) = jump {
            self.add_jumps(config_text, &route, 0)?;
        }
        Ok(())
    }

    fn resolve_host(
        &mut self,
        text: &str,
        explicit_user: bool,
        explicit_port: bool,
    ) -> Result<Option<String>> {
        let home = ssh_home();
        let route = super::ssh_config::Resolver::new(
            &self.host,
            home.as_deref(),
            explicit_user.then_some(self.user.as_str()),
            explicit_port.then_some(self.port),
        )
        .resolve_route(text)?;
        let cfg = route.config;
        if let Some(hostname) = cfg.hostname {
            validate_host(&hostname)?;
            self.host = hostname;
        }
        if let Some(user) = cfg.user {
            validate_user(&user)?;
            self.user = user;
        }
        if let Some(port) = cfg.port {
            self.port = port;
        }
        self.identities = route
            .identities
            .map(|v| v.iter().map(|p| expand_tilde(p)).collect());
        self.identities_only = route.identities_only;
        Ok(route.jump)
    }

    fn add_jumps(&mut self, text: &str, route: &str, depth: usize) -> Result<()> {
        for (n, spec) in route.split(',').enumerate() {
            if depth + self.jumps.len() >= 16 {
                return Err(Error::Protocol("ssh: excessive ProxyJump chain".into()));
            }
            let authority = spec.strip_prefix("ssh://").unwrap_or(spec);
            let (user, hostport) = authority
                .split_once('@')
                .map_or((None, authority), |(u, h)| (Some(u), h));
            let (host, port) = split_host_port(hostport)?;
            validate_host(host)?;
            let local = std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_else(|_| "git".into());
            let mut hop = Self::new(
                user.unwrap_or(&local),
                host,
                port.unwrap_or(22),
                "",
                self.algo,
            );
            validate_user(&hop.user)?;
            let via = hop.resolve_host(text, user.is_some(), port.is_some())?;
            // In a comma-separated chain the preceding hops explicitly
            // choose the route to each subsequent host.
            if n == 0
                && let Some(via) = via
            {
                self.add_jumps(text, &via, depth + 1)?;
            }
            if self.jumps.len() >= 16 {
                return Err(Error::Protocol("ssh: excessive ProxyJump chain".into()));
            }
            if (hop.host == self.host && hop.port == self.port)
                || self
                    .jumps
                    .iter()
                    .any(|j| j.host == hop.host && j.port == hop.port)
            {
                return Err(Error::Protocol("ssh: recursive ProxyJump".into()));
            }
            self.jumps.push(hop);
        }
        Ok(())
    }

    /// Sets a password for password authentication.
    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    /// Sets an explicit private-key file (OpenSSH PEM) and optional passphrase
    /// for public-key authentication.
    pub fn with_key(
        mut self,
        path: impl Into<std::path::PathBuf>,
        passphrase: Option<String>,
    ) -> Self {
        self.key = Some((path.into(), passphrase));
        self
    }

    /// The command run on the remote for a service, e.g.
    /// `git-upload-pack 'group/repo.git'`.
    ///
    /// The remote runs this through its login shell, so `self.path` (which comes
    /// verbatim from the clone URL and is therefore *untrusted*) is wrapped in
    /// POSIX single quotes with any embedded single quote correctly escaped by
    /// [`shell_single_quote`]. Without that escaping a path such as
    /// `foo';id;'` would break out of the quotes and inject an arbitrary command
    /// on the remote. `service.name()` is a compile-time constant and needs no
    /// escaping. A leading `-` is neutralized inside the quotes (it is data, not
    /// an option) and rejected earlier by [`parse_ssh_url`].
    fn exec_command(&self, service: Service) -> String {
        alloc::format!("{} {}", service.name(), shell_single_quote(&self.path))
    }

    /// Builds the SSH client config with strict host-key verification against
    /// the user's `~/.ssh/known_hosts` (an absent file yields an empty store, so
    /// an unknown host is rejected rather than blindly trusted).
    fn ssh_config(&self) -> Config {
        let known = ssh_home()
            .map(|home| home.join(".ssh/known_hosts"))
            .and_then(|path| KnownHosts::load(path).ok())
            .unwrap_or_default();
        Config::with_known_hosts(Arc::new(Mutex::new(known)))
    }

    /// Connects and authenticates if not already connected.
    fn ensure_connected(&mut self) -> Result<()> {
        if self.shared.is_some() {
            return Ok(());
        }
        let mut previous = None;
        for hop in &self.jumps {
            previous = Some(hop.connect(previous.as_ref())?);
        }
        self.shared = Some(self.connect(previous.as_ref())?);
        Ok(())
    }

    fn connect(&self, previous: Option<&SharedClient>) -> Result<SharedClient> {
        let mut client = if let Some(jump) = previous {
            let channel = jump
                .open_direct_tcpip(&self.host, self.port, "127.0.0.1", 0)
                .map_err(map_ssh_err)?;
            Client::connect_via(Box::new(channel), &self.host, self.port, self.ssh_config())
        } else {
            Client::connect_to_host(&self.host, self.port, self.ssh_config())
        }
        .map_err(map_ssh_err)?;

        // Auth order: an explicit password, else the ssh-agent's identities
        // (git's default preference), then an explicit or default key file.
        if let Some(pw) = &self.password {
            client
                .authenticate_password(&self.user, pw)
                .map_err(map_ssh_err)?;
        } else {
            let mut creds = if self.identities_only
                && (self.key.is_some() || self.identities.as_ref().is_some_and(Vec::is_empty))
            {
                Vec::new()
            } else {
                agent_credentials()
            };
            self.add_file_keys(&mut creds)?;
            if creds.is_empty() {
                return Err(Error::Unsupported(
                    "SSH transport: no usable credential — set a password (with_password), a key \
                     (with_key), place an unencrypted OpenSSH key at ~/.ssh/id_ed25519, or run an \
                     ssh-agent holding your key"
                        .into(),
                ));
            }
            client
                .authenticate(&self.user, creds)
                .map_err(map_ssh_err)?;
        }

        Ok(SharedClient::from(client))
    }

    /// Explicit library keys report read and parse errors. In a config
    /// list, missing and encrypted keys must not hide a later usable key.
    fn add_file_keys(&self, creds: &mut Vec<puressh::auth::ClientCredential>) -> Result<()> {
        use puressh::auth::ClientCredential::PublicKey;
        if let Some((path, passphrase)) = &self.key {
            if self.identities_only {
                creds.clear();
            }
            let pem = super::ssh_config::read(path)
                .ok_or_else(|| Error::Io(alloc::format!("reading ssh key {}", path.display())))?;
            let key = PrivateKey::parse_openssh_pem(&pem, passphrase.as_deref().map(str::as_bytes))
                .map_err(map_ssh_err)?;
            creds.push(PublicKey(key.into_host_key().map_err(map_ssh_err)?));
            return Ok(());
        }
        // Prefer agent keys corresponding to named identities in config
        // order. Compare public wire blobs, never agent-provided comments.
        let mut agent = std::mem::take(creds);
        let mut seen = alloc::collections::BTreeSet::new();
        let mut files = Vec::new();
        let mut add = |path: &std::path::Path| {
            let pem = super::ssh_config::read(path);
            if !agent.is_empty()
                && let Some(blob) = identity_blob(path, pem.as_deref())
            {
                if seen.contains(&blob) {
                    return;
                }
                if let Some(i) = agent
                    .iter()
                    .position(|c| matches!(c, PublicKey(key) if key.public_blob() == blob))
                {
                    seen.insert(blob);
                    creds.push(agent.remove(i));
                    return;
                }
            }
            if let Some(pem) = pem
                && let Ok(key) = PrivateKey::parse_openssh_pem(&pem, None)
                && let Ok(hk) = key.into_host_key()
                && seen.insert(hk.public_blob())
            {
                files.push(PublicKey(hk));
            }
        };
        if let Some(paths) = &self.identities {
            for path in paths {
                add(path);
            }
        } else if let Some(home) = ssh_home() {
            for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
                add(&home.join(".ssh").join(name));
            }
        }
        if !self.identities_only {
            for credential in agent {
                if let PublicKey(key) = &credential
                    && seen.insert(key.public_blob())
                {
                    creds.push(credential);
                }
            }
        }
        creds.extend(files);
        Ok(())
    }

    /// Read the greeting once, keeping the channel open for negotiation.
    fn open_service(&mut self, service: Service) -> Result<RefAdvertisement> {
        self.ensure_connected()?;
        let cmd = self.exec_command(service);
        let shared = self.shared.as_ref().expect("connected");
        let stream = shared.exec_stream(&cmd).map_err(map_ssh_err)?;
        self.stream = Some(stream);
        self.service = Some(service);
        // The server writes the advertisement immediately; read up to its flush.
        stream::advertisement(self.stream.as_mut().unwrap(), self.algo)
    }
}

impl Transport for SshTransport {
    fn discover(&mut self, service: Service) -> Result<RefAdvertisement> {
        self.open_service(service)
    }

    fn exchange(&mut self, service: Service, request: &[u8]) -> Result<Vec<u8>> {
        stream::response(self.send(service, request)?)
    }

    fn push_pack(
        &mut self,
        commands: Vec<u8>,
        send: &mut super::PackSender<'_>,
    ) -> Result<Vec<u8>> {
        stream::push(self.send(Service::ReceivePack, &commands)?, send)
    }

    fn upload_pack_stream(&mut self, request: &[u8]) -> Result<Option<Box<dyn std::io::Read>>> {
        Ok(Some(Box::new(self.send(Service::UploadPack, request)?)))
    }
}

impl SshTransport {
    fn send(&mut self, service: Service, request: &[u8]) -> Result<OwnedChannelStream> {
        // The channel opened in discover() is reused for the negotiation.
        if self.service != Some(service) || self.stream.is_none() {
            self.open_service(service)?;
        }
        let mut stream = self
            .stream
            .take()
            .ok_or_else(|| Error::Protocol("ssh: no open channel".into()))?;
        stream
            .write_all(request)
            .map_err(|e| Error::Io(e.to_string()))?;
        stream.flush().map_err(|e| Error::Io(e.to_string()))?;

        Ok(stream)
    }
}

/// Wraps `s` in POSIX single quotes, escaping any embedded single quote as
/// `'\''` (close-quote, escaped literal quote, reopen-quote). The result is a
/// single shell word that reproduces `s` verbatim, so no metacharacter it
/// contains can be interpreted by the remote shell.
///
/// This is the standard argument-injection defense for building a command line
/// out of untrusted data (finding B4): even `foo';id;'` becomes the harmless
/// literal word `'foo'\''id;'\'''`.
fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Validates a host token parsed from an SSH URL (finding B5).
///
/// The host is passed to `Client::connect_to_host`, so it must be a plausible
/// hostname or IP literal: non-empty, no leading `-` (which some resolvers or
/// downstream tools could treat as an option), and free of whitespace, control
/// characters, and NUL. This is deliberately conservative rather than a full
/// RFC 1123 / IP-literal grammar.
pub(super) fn validate_host(host: &str) -> Result<()> {
    if host.is_empty() {
        return Err(Error::Protocol("ssh url: empty host".into()));
    }
    if host.starts_with('-') {
        return Err(Error::Protocol("ssh url: host starts with '-'".into()));
    }
    if host
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '*' | '?'))
    {
        return Err(Error::Protocol(
            "ssh url: host contains invalid characters".into(),
        ));
    }
    Ok(())
}

/// Validates a user token parsed from an SSH URL (finding B5). The user is used
/// for authentication only, but a leading `-`, whitespace, control character,
/// NUL, or `@`/`:` (which would indicate a mis-parse) is rejected as
/// implausible.
fn validate_user(user: &str) -> Result<()> {
    if user.is_empty() {
        return Err(Error::Protocol("ssh url: empty user".into()));
    }
    if user.starts_with('-') {
        return Err(Error::Protocol("ssh url: user starts with '-'".into()));
    }
    if user.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '/' | '\\' | '*' | '?')
            || c == '@'
            || c == ':'
    }) {
        return Err(Error::Protocol(
            "ssh url: user contains invalid characters".into(),
        ));
    }
    Ok(())
}

/// Validates the repository path parsed from an SSH URL. The path is escaped
/// before it reaches the remote shell (see [`shell_single_quote`]), so command
/// injection is already prevented; here we additionally reject control
/// characters and NUL (which have no place in a path and can confuse the remote
/// git), and a leading `-` so the path can never be mistaken for an option.
fn validate_path(path: &str) -> Result<()> {
    if path.chars().any(|c| c.is_control() || c == '\0') {
        return Err(Error::Protocol(
            "ssh url: path contains control characters".into(),
        ));
    }
    // A path starting with '-' could be read as an option by the remote git;
    // legitimate repository paths do not start with a dash (ssh:// paths begin
    // with '/', scp-style paths are repository names).
    if path.starts_with('-') {
        return Err(Error::Protocol("ssh url: path starts with '-'".into()));
    }
    Ok(())
}

/// An IdentityFile can name a public key, a private key (even when
/// encrypted), or the stem of a standalone .pub file.
fn identity_blob(path: &std::path::Path, text: Option<&str>) -> Option<Vec<u8>> {
    use puressh::key::PublicKey;
    let public = |s: &str| PublicKey::parse_authorized_keys_line(s).ok();
    if let Some(s) = text {
        return public(s)
            .or_else(|| PrivateKey::public_key_from_pem(s).ok())
            .map(|key| key.wire_blob());
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".pub");
    public(&super::ssh_config::read(name.as_ref())?).map(|key| key.wire_blob())
}

/// Collects public-key credentials from the running ssh-agent (via
/// `$SSH_AUTH_SOCK`), one per identity it holds. Returns an empty vector when no
/// agent is reachable — the caller then falls back to key files.
///
/// Each credential signs through the agent (the private key never leaves it),
/// exactly as `ssh`/`git` do. ssh-agent uses a Unix-domain socket, so this is a
/// no-op on non-Unix platforms.
#[cfg(unix)]
fn agent_credentials() -> Vec<puressh::auth::ClientCredential> {
    use puressh::agent::{Agent, AgentHostKey};

    let agent = match Agent::connect_env() {
        Ok(Some(a)) => a,
        _ => return Vec::new(),
    };
    let agent = Arc::new(Mutex::new(agent));
    let identities = match agent.lock() {
        Ok(mut a) => a.identities().unwrap_or_default(),
        Err(_) => return Vec::new(),
    };
    identities
        .into_iter()
        .filter_map(|id| {
            AgentHostKey::from_identity(Arc::clone(&agent), id.key_blob)
                .ok()
                .map(|hk| puressh::auth::ClientCredential::PublicKey(alloc::boxed::Box::new(hk)))
        })
        .collect()
}

/// No ssh-agent on non-Unix platforms (it speaks over a Unix socket).
#[cfg(not(unix))]
fn agent_credentials() -> Vec<puressh::auth::ClientCredential> {
    Vec::new()
}

fn ssh_home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(Into::into)
}

/// Reads `~/.ssh/config` if available.
fn read_ssh_config() -> Option<String> {
    super::ssh_config::read(&ssh_home()?.join(".ssh/config"))
}

/// Expands a leading `~/` in a path to `$HOME`.
fn expand_tilde(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = ssh_home()
    {
        return home.join(rest);
    }
    std::path::PathBuf::from(path)
}

/// The authority component of an ssh URL (before the path).
fn url_authority(url: &str) -> &str {
    if let Some(rest) = url.strip_prefix("ssh://") {
        rest.split('/').next().unwrap_or(rest)
    } else {
        url.split_once(':').map(|(a, _)| a).unwrap_or(url)
    }
}

/// Whether the URL names a user explicitly (`user@…`), so `~/.ssh/config`'s
/// `User` must not override it.
fn url_has_explicit_user(url: &str) -> bool {
    url_authority(url).contains('@')
}

/// Whether the URL names a port explicitly (only possible in `ssh://…:port`),
/// so `~/.ssh/config`'s `Port` must not override it.
fn url_has_explicit_port(url: &str) -> bool {
    if !url.starts_with("ssh://") {
        return false; // scp-style has no port field
    }
    let authority = url_authority(url);
    let hostpart = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    split_host_port(hostpart).is_ok_and(|(_, p)| p.is_some())
}

fn split_host_port(authority: &str) -> Result<(&str, Option<u16>)> {
    let invalid = || Error::Protocol("ssh url: bad host or port".into());
    let (host, suffix) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, suffix) = rest.split_once(']').ok_or_else(invalid)?;
        host.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
        (host, suffix)
    } else {
        authority.split_at(authority.find(':').unwrap_or(authority.len()))
    };
    let port = if suffix.is_empty() {
        None
    } else {
        Some(
            suffix
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .filter(|&p| p != 0)
                .ok_or_else(invalid)?,
        )
    };
    Ok((host, port))
}

fn parse_ssh_url(url: &str) -> Result<(String, String, u16, String)> {
    let (user, host, port, path) = if let Some(rest) = url.strip_prefix("ssh://") {
        // ssh://[user@]host[:port]/path
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, alloc::format!("/{p}")),
            None => (rest, String::from("/")),
        };
        let (user, hostport) = match authority.split_once('@') {
            Some((u, h)) => (u.to_string(), h),
            None => ("git".to_string(), authority),
        };
        let (host, port) = split_host_port(hostport)?;
        (user, host.to_owned(), port.unwrap_or(22), path)
    } else if let Some((authority, path)) = url.split_once(':') {
        // scp-style [user@]host:path
        let (user, host) = match authority.split_once('@') {
            Some((u, h)) => (u.to_string(), h.to_string()),
            None => ("git".to_string(), authority.to_string()),
        };
        (user, host, 22, path.to_string())
    } else {
        return Err(Error::Protocol(alloc::format!("not an ssh url: {url}")));
    };

    validate_user(&user)?;
    validate_host(&host)?;
    validate_path(&path)?;
    Ok((user, host, port, path))
}

fn map_ssh_err(e: puressh::Error) -> Error {
    Error::Io(alloc::format!("ssh: {e:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_config_resolves_alias_and_respects_explicit_url_fields() {
        let cfg =
            "Host gh\n  HostName github.com\n  User git\n  Port 2222\n  IdentityFile /keys/id_gh\n";

        // A bare alias picks up HostName, User, Port, and IdentityFile.
        let mut t = SshTransport::new("git", "gh", 22, "/r.git", HashAlgo::Sha1);
        t.apply_config(cfg, "gh:/r.git").unwrap();
        assert_eq!(t.host, "github.com");
        assert_eq!(t.user, "git");
        assert_eq!(t.port, 2222);
        assert_eq!(
            t.identities.as_ref().map(|paths| paths[0].as_path()),
            Some("/keys/id_gh".as_ref())
        );

        // An explicit user and port in the URL are kept; only HostName applies.
        let mut t2 = SshTransport::new("alice", "gh", 2000, "/r.git", HashAlgo::Sha1);
        t2.apply_config(cfg, "ssh://alice@gh:2000/r.git").unwrap();
        assert_eq!(t2.host, "github.com");
        assert_eq!(t2.user, "alice");
        assert_eq!(t2.port, 2000);
    }

    #[cfg(unix)]
    #[test]
    fn configured_keys_skip_missing_entries_and_use_each_usable_file_once() {
        let tmp = std::env::temp_dir().join(format!("puregit-ssh-keys-{}", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        for name in ["one", "two"] {
            let Ok(status) = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(tmp.join(name))
                .status()
            else {
                std::fs::remove_dir_all(tmp).unwrap();
                return;
            };
            assert!(status.success());
        }
        let config = format!(
            "IdentitiesOnly yes\nIdentityFile \"{0}/missing\"\nIdentityFile \"{0}/one\"\nIdentityFile \"{0}/two\"\nIdentityFile \"{0}/one\"",
            tmp.display()
        );
        let mut t = SshTransport::new("git", "dest", 22, "/r", HashAlgo::Sha1);
        t.apply_config(&config, "dest:/r").unwrap();
        assert!(t.identities_only);
        let mut keys = Vec::new();
        t.add_file_keys(&mut keys).unwrap();
        assert_eq!(keys.len(), 2);
        // Treat these disposable keys as simulated agent responses. Only
        // the configured public key survives, with no private file present.
        let public = std::fs::read_to_string(tmp.join("one.pub")).unwrap();
        let expected = identity_blob(&tmp.join("one.pub"), Some(&public)).unwrap();
        std::fs::remove_file(tmp.join("one")).unwrap();
        for path in ["one.pub", "one"] {
            let mut supplied = Vec::new();
            t.identities = Some(vec![tmp.join("two")]);
            t.add_file_keys(&mut supplied).unwrap();
            supplied.append(&mut keys);
            t.identities = Some(vec![tmp.join(path)]);
            t.add_file_keys(&mut supplied).unwrap();
            assert_eq!(supplied.len(), 1);
            let puressh::auth::ClientCredential::PublicKey(key) = &supplied[0] else {
                panic!()
            };
            assert_eq!(key.public_blob(), expected);
            keys = supplied;
        }
        t.identities = Some(Vec::new());
        t.add_file_keys(&mut keys).unwrap();
        assert!(keys.is_empty());
        t.with_key(tmp.join("two"), None)
            .add_file_keys(&mut keys)
            .unwrap();
        assert_eq!(keys.len(), 1);
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn jump_chain_resolves_each_host_separately() {
        let cfg = "Host dest\nProxyJump gate,worker@[::1]:2000\nUser destination\nHost gate\nHostName gate.example.net\nUser first\nPort 2201\nIdentityFile /keys/first\n";
        let mut t = SshTransport::new("git", "dest", 22, "/r", HashAlgo::Sha1);
        t.apply_config(cfg, "dest:/r").unwrap();
        assert_eq!(t.user, "destination");
        assert!(t.identities.is_none());
        assert_eq!(t.jumps.len(), 2);
        let first = &t.jumps[0];
        assert_eq!(
            (&*first.host, &*first.user, first.port),
            ("gate.example.net", "first", 2201)
        );
        assert_eq!(
            first.identities.as_ref().unwrap()[0],
            std::path::Path::new("/keys/first")
        );
        let second = &t.jumps[1];
        assert_eq!(
            (&*second.host, &*second.user, second.port),
            ("::1", "worker", 2000)
        );
        assert!(second.identities.is_none());
        for route in ["dest", "a,,b", "a:0", "[::1]bad", "a,b,a"] {
            let mut t = SshTransport::new("git", "dest", 22, "/r", HashAlgo::Sha1);
            assert!(
                t.apply_config(&format!("Host dest\nProxyJump {route}"), "dest:/r")
                    .is_err()
            );
        }
        let mut t = SshTransport::new("git", "dest", 22, "/r", HashAlgo::Sha1);
        assert!(t.apply_config("ProxyJump loop", "dest:/r").is_err());
        t.apply_config("ProxyJump none\nProxyJump other", "dest:/r")
            .unwrap();
        assert!(t.jumps.is_empty());
    }

    #[test]
    fn parse_ssh_scheme_url() {
        let (u, h, p, path) = parse_ssh_url("ssh://git@example.com:2222/group/repo.git").unwrap();
        assert_eq!(u, "git");
        assert_eq!(h, "example.com");
        assert_eq!(p, 2222);
        assert_eq!(path, "/group/repo.git");
        let url = "ssh://user@[2001:db8::1]/repo";
        assert_eq!(parse_ssh_url(url).unwrap().1, "2001:db8::1");
        assert!(!url_has_explicit_port(url));
        assert!(url_has_explicit_port("ssh://[::1]:42/repo"));
    }

    #[test]
    fn parse_scp_style_url() {
        let (u, h, p, path) = parse_ssh_url("git@github.com:owner/repo.git").unwrap();
        assert_eq!(u, "git");
        assert_eq!(h, "github.com");
        assert_eq!(p, 22);
        assert_eq!(path, "owner/repo.git");
    }

    #[test]
    fn exec_command_quotes_path() {
        let t = SshTransport::new("git", "h", 22, "a/b.git", HashAlgo::Sha1);
        assert_eq!(
            t.exec_command(Service::UploadPack),
            "git-upload-pack 'a/b.git'"
        );
    }

    #[test]
    fn shell_single_quote_escapes_injection() {
        // A path attempting to break out of the single quotes is neutralized:
        // every embedded quote becomes '\'' and the whole thing stays one word.
        assert_eq!(shell_single_quote("a/b.git"), "'a/b.git'");
        assert_eq!(shell_single_quote("foo';id;'"), "'foo'\\'';id;'\\'''");
        // No unescaped single quote can appear inside the body.
        let q = shell_single_quote("x'y");
        assert_eq!(q, "'x'\\''y'");
    }

    #[test]
    fn parse_ssh_url_rejects_injection_path() {
        // Even though the path is escaped, an ssh:// path can never start with a
        // bare '-' after the leading '/', but a control char / NUL is rejected.
        assert!(parse_ssh_url("ssh://git@example.com/foo\0bar").is_err());
        // scp-style path is not forced to start with '/', so a leading '-' path
        // is rejected as a would-be option.
        assert!(parse_ssh_url("git@example.com:-oProxyCommand=x").is_err());
    }

    #[test]
    fn parse_ssh_url_rejects_bad_host() {
        // Empty host.
        assert!(parse_ssh_url("ssh://git@/repo.git").is_err());
        // Host starting with '-'.
        assert!(parse_ssh_url("ssh://git@-h/repo.git").is_err());
        // Host with an embedded space (via scp-style, before the ':').
        assert!(parse_ssh_url("git@bad host:repo.git").is_err());
        // A legitimate URL still parses.
        assert!(parse_ssh_url("ssh://git@example.com:22/repo.git").is_ok());
    }
}
