//! User `~/.ssh/config` resolution.
//!
//! Before connecting, OpenSSH resolves a host *alias* through `~/.ssh/config`:
//! `Host` blocks whose pattern matches the alias contribute settings —
//! `HostName`, `User`, `Port`, `IdentityFile` — and, as in real ssh, the **first**
//! value obtained for each scalar wins. Identity files accumulate in order. This lets `git clone myserver:repo.git` work
//! when `myserver` is only an alias for a real host, user, and port.
//!
//! Resolve global defaults and conditional sections in order. The transport
//! also reads user configuration includes. No shell command is evaluated.

use crate::error::{Error, Result};
use crate::ssh_patterns::{glob_match, patterns};
use crate::vfs::{StdFs, Vfs};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::path::{Path, PathBuf};

/// The settings resolved for a host alias (each `None` if unset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostConfig {
    /// The real host to connect to (`HostName`).
    pub hostname: Option<String>,
    /// The login user (`User`).
    pub user: Option<String>,
    /// The port (`Port`).
    pub port: Option<u16>,
    /// The first private-key file (`IdentityFile`).
    pub identity_file: Option<String>,
}

/// Resolves `alias` against the text of an `ssh_config`, applying every matching
/// `Host` block in order with first-value-wins semantics. This text-only
/// entry point skips includes. User and port default to git and 22 for
/// conditions and substitutions, and are left unset in the result.
pub fn resolve(config: &str, alias: &str) -> HostConfig {
    Resolver::new(alias, None, None, None).resolve(config)
}

/// Connection options that also affect how the transport authenticates.
pub(super) struct Route {
    pub config: HostConfig,
    pub jump: Option<String>,
    /// None selects the conventional defaults. An empty list disables them.
    pub identities: Option<Vec<String>>,
    pub identities_only: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Canonicalize {
    No,
    Direct,
    Always,
}

/// Evaluate the connection settings against the explicit URL fields.
/// File includes are enabled only when a home directory is supplied.
pub(super) struct Resolver<'a> {
    alias: &'a str,
    home: Option<&'a Path>,
    local: String,
    settings: HostConfig,
    jump: Option<String>,
    identities: Vec<String>,
    identities_only: Option<bool>,
    canonical: Option<Canonicalize>,
    domains: Option<Vec<String>>,
    max_dots: Option<usize>,
    fallback: Option<bool>,
    wants_final: bool,
    final_pass: bool,
    remaining: usize,
}

impl<'a> Resolver<'a> {
    pub fn new(
        alias: &'a str,
        home: Option<&'a Path>,
        user: Option<&str>,
        port: Option<u16>,
    ) -> Self {
        Self {
            alias,
            home,
            local: std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_default(),
            settings: HostConfig {
                user: user.map(str::to_owned),
                port,
                ..Default::default()
            },
            remaining: 256,
            jump: None,
            identities: Vec::new(),
            identities_only: None,
            canonical: None,
            domains: None,
            max_dots: None,
            fallback: None,
            wants_final: false,
            final_pass: false,
        }
    }

    fn expand(&self, text: &str, hostname: bool) -> Option<String> {
        let mut chars = text.chars().peekable();
        let mut out = String::new();
        while let Some(c) = chars.next() {
            if !hostname && c == '$' && chars.next_if_eq(&'{').is_some() {
                let mut name = String::new();
                loop {
                    match chars.next()? {
                        '}' => break,
                        c => name.push(c),
                    }
                }
                if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    return None;
                }
                out.push_str(&std::env::var(name).ok()?);
                continue;
            }
            if c != '%' {
                out.push(c);
                continue;
            }
            match chars.next()? {
                '%' => out.push('%'),
                'h' => out.push_str(if hostname {
                    self.alias
                } else {
                    self.settings.hostname.as_deref().unwrap_or(self.alias)
                }),
                'n' if !hostname => out.push_str(self.alias),
                'p' if !hostname => out.push_str(&self.settings.port.unwrap_or(22).to_string()),
                'r' if !hostname => out.push_str(self.settings.user.as_deref().unwrap_or("git")),
                'u' if !hostname => out.push_str(&self.local),
                #[cfg(unix)]
                'i' if !hostname => {
                    out.push_str(&toctou::oscall::process::unix::accounts::user_id().to_string())
                }
                'j' if !hostname => out.push_str(
                    self.jump
                        .as_deref()
                        .filter(|v| !v.eq_ignore_ascii_case("none"))
                        .unwrap_or(""),
                ),
                'k' if !hostname => out.push_str(self.alias),
                token @ ('L' | 'l' | 'C') if !hostname => {
                    let local = local_host()?;
                    if token == 'C' {
                        let input = self.expand("%h%p%r%j", false)?;
                        let hash = crate::hash::hash_bytes(
                            crate::HashAlgo::Sha1,
                            format!("{local}{input}").as_bytes(),
                        );
                        out.push_str(
                            &crate::ObjectId::from_bytes(crate::HashAlgo::Sha1, &hash)
                                .ok()?
                                .to_hex(),
                        );
                    } else if token == 'L' {
                        out.push_str(local.split('.').next()?);
                    } else {
                        out.push_str(&local);
                    }
                }
                'd' if !hostname => out.push_str(self.home?.to_str()?),
                _ => return None,
            }
        }
        Some(out)
    }

    fn matches(&mut self, fields: &[String]) -> bool {
        let mut active = !fields.is_empty();
        let mut args = fields.iter();
        while let Some(test) = args.next() {
            let negate = test.starts_with('!');
            let key = test.trim_start_matches('!').to_ascii_lowercase();
            if matches!(key.as_str(), "final" | "canonical") {
                self.wants_final |= key == "final";
                active &= self.final_pass != negate;
                continue;
            }
            if key == "all" {
                return active && !negate && args.next().is_none();
            }
            let (value, fold) = match key.as_str() {
                "originalhost" => (self.alias, true),
                "host" => (
                    self.settings.hostname.as_deref().unwrap_or(self.alias),
                    true,
                ),
                "user" => (self.settings.user.as_deref().unwrap_or("git"), false),
                "localuser" => (self.local.as_str(), false),
                // Never execute a Match command, even under negation.
                _ => return false,
            };
            let Some(pattern) = args.next() else {
                return false;
            };
            active &= patterns(pattern.split(','), value, fold) != negate;
        }
        active
    }

    fn include(&mut self, item: &str, depth: u8) {
        let Some(home) = self.home else { return };
        if depth >= 16 || self.remaining == 0 {
            return;
        }
        let Some(item) = self.expand(item, false) else {
            return;
        };
        let path = if let Some(rest) = item.strip_prefix("~/") {
            home.join(rest)
        } else {
            home.join(".ssh").join(item)
        };
        for file in expand_files(&path) {
            if self.remaining == 0 {
                break;
            }
            self.remaining -= 1;
            if let Some(text) = read(&file) {
                self.parse(&text, depth + 1);
            }
        }
    }

    fn parse(&mut self, config: &str, depth: u8) {
        let mut active = true;
        for raw in config.lines() {
            let line = raw.trim_start();
            if line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = split_kv(line) else {
                continue;
            };
            let Some(fields) = words(value) else { continue };
            let key = key.to_ascii_lowercase();
            if key == "host" {
                let host = if self.final_pass {
                    self.settings.hostname.as_deref().unwrap_or(self.alias)
                } else {
                    self.alias
                };
                active = patterns(fields.iter().flat_map(|s| s.split(',')), host, true);
                continue;
            }
            if key == "match" {
                active = self.matches(&fields);
                continue;
            }
            if !active {
                continue;
            }
            if key == "include" {
                for item in fields {
                    self.include(&item, depth)
                }
                continue;
            }
            if key == "canonicaldomains" && self.domains.is_none() && !fields.is_empty() {
                self.domains = Some(fields);
                continue;
            }
            let [value] = fields.as_slice() else { continue };
            match key.as_str() {
                "hostname" if !self.final_pass && self.settings.hostname.is_none() => {
                    self.settings.hostname = self.expand(value, true)
                }
                "user" if self.settings.user.is_none() => self.settings.user = Some(value.clone()),
                "port" if self.settings.port.is_none() => {
                    self.settings.port = value.parse().ok().filter(|&n| n != 0)
                }
                "proxyjump" if self.jump.is_none() => self.jump = Some(value.clone()),
                "identityfile"
                    if self.identities.len() < 100 && !self.identities.contains(value) =>
                {
                    self.identities.push(value.clone())
                }
                "identitiesonly" if self.identities_only.is_none() => {
                    self.identities_only = yes_no(value)
                }
                "canonicalizehostname" if self.canonical.is_none() => {
                    self.canonical = if value.eq_ignore_ascii_case("always") {
                        Some(Canonicalize::Always)
                    } else {
                        yes_no(value).map(|yes| {
                            if yes {
                                Canonicalize::Direct
                            } else {
                                Canonicalize::No
                            }
                        })
                    }
                }
                "canonicalizemaxdots" if self.max_dots.is_none() => {
                    self.max_dots = value.parse().ok()
                }
                "canonicalizefallbacklocal" if self.fallback.is_none() => {
                    self.fallback = yes_no(value)
                }
                _ => (),
            }
        }
    }

    // The public text parser must not perform DNS or depend on connectivity.
    pub fn resolve(mut self, text: &str) -> HostConfig {
        self.parse(text, 0);
        self.finish(text).config
    }

    pub fn resolve_route(self, text: &str) -> Result<Route> {
        self.resolve_with(text, |name, port| {
            oscall::net::resolve_vec(name, port, oscall::net::IpVersion::Any)
                .is_ok_and(|addresses| !addresses.is_empty())
        })
    }

    fn resolve_with(
        mut self,
        text: &str,
        mut lookup: impl FnMut(&str, u16) -> bool,
    ) -> Result<Route> {
        self.parse(text, 0);
        let indirect = self
            .jump
            .as_deref()
            .is_some_and(|j| !j.eq_ignore_ascii_case("none"));
        if self.canonical == Some(Canonicalize::Always)
            || self.canonical == Some(Canonicalize::Direct) && !indirect
        {
            self.canonicalize(&mut lookup)?;
        }
        Ok(self.finish(text))
    }

    fn canonicalize(&mut self, lookup: &mut impl FnMut(&str, u16) -> bool) -> Result<()> {
        let host = self.settings.hostname.as_deref().unwrap_or(self.alias);
        super::ssh::validate_host(host)?;
        if host.parse::<std::net::IpAddr>().is_ok()
            || host.contains(':')
            || host.bytes().filter(|&b| b == b'.').count() > self.max_dots.unwrap_or(1)
        {
            return Ok(());
        }
        // An absolute query must not pick up another local search suffix.
        // Keep the unqualified final dot out of Match and known_hosts.
        let port = self.settings.port.unwrap_or(22);
        if let Some(absolute) = host.strip_suffix('.') {
            if !absolute.is_empty() && lookup(host, port) {
                self.settings.hostname = Some(absolute.to_ascii_lowercase());
                return Ok(());
            }
        } else {
            for suffix in self.domains.iter().flatten() {
                if suffix.eq_ignore_ascii_case("none") {
                    break;
                }
                let suffix = suffix.strip_suffix('.').unwrap_or(suffix);
                if suffix.split('.').any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }) {
                    return Err(Error::Config("invalid SSH CanonicalDomains suffix".into()));
                }
                let candidate = format!("{host}.{suffix}").to_ascii_lowercase();
                if candidate.len() <= 253 && lookup(&format!("{candidate}."), port) {
                    self.settings.hostname = Some(candidate);
                    return Ok(());
                }
            }
        }
        if self.fallback == Some(false) {
            return Err(Error::Protocol(format!(
                "ssh: could not resolve host \"{host}\""
            )));
        }
        Ok(())
    }

    fn finish(mut self, text: &str) -> Route {
        // OpenSSH re-reads the config with the resolved name. Values
        // obtained on the first pass, including URL overrides, still win.
        if self.wants_final
            || matches!(
                self.canonical,
                Some(Canonicalize::Direct | Canonicalize::Always)
            )
        {
            self.final_pass = true;
            self.remaining = 256;
            self.parse(text, 0);
        }
        let identities = (!self.identities.is_empty()).then(|| {
            let mut paths = Vec::new();
            for value in &self.identities {
                if !value.eq_ignore_ascii_case("none")
                    && let Some(path) = self.expand(value, false)
                    && !paths.contains(&path)
                {
                    paths.push(path);
                }
            }
            paths
        });
        self.settings.identity_file = identities.as_ref().and_then(|v| v.first().cloned());
        Route {
            config: self.settings,
            jump: self.jump.filter(|s| !s.eq_ignore_ascii_case("none")),
            identities,
            identities_only: self.identities_only.unwrap_or(false),
        }
    }
}

fn yes_no(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "yes" | "true" => Some(true),
        "no" | "false" => Some(false),
        _ => None,
    }
}

fn local_host() -> Option<String> {
    #[cfg(unix)]
    for file in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Some(host) = read(Path::new(file))
            && let Some(line) = host.lines().next()
            && !line.trim().is_empty()
        {
            return Some(line.trim().into());
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
}

pub(super) fn read(path: &Path) -> Option<String> {
    // User dotfiles are often symlinks. Resolve them once and open the
    // resolved regular file through the same VFS as the include walk.
    let path = path.canonicalize().ok()?;
    let fs = StdFs::new(path.parent()?);
    let name = path.file_name()?.to_str()?;
    if fs.metadata(name).ok()? != crate::vfs::FileType::File {
        return None;
    }
    String::from_utf8(fs.read(name).ok()?).ok()
}

fn expand_files(pattern: &Path) -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::new()];
    for component in pattern.components() {
        let part = component.as_os_str();
        if let Some(mask) = part.to_str().filter(|s| s.contains(['*', '?'])) {
            let mut next = Vec::new();
            for root in paths {
                let Ok(entries) = StdFs::new(&root).read_dir("") else {
                    continue;
                };
                for e in entries {
                    if e.name.starts_with('.') && !mask.starts_with('.') {
                        continue;
                    }
                    if glob_match(mask, &e.name, false) {
                        next.push(root.join(e.name));
                        if next.len() > 4096 {
                            return Vec::new();
                        }
                    }
                }
            }
            paths = next;
        } else {
            for path in &mut paths {
                path.push(part)
            }
        }
    }
    paths.sort();
    paths
}

fn words(input: &str) -> Option<Vec<String>> {
    let mut values = Vec::new();
    let mut arg = String::new();
    let mut quote = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if Some(c) == quote {
            quote = None;
            continue;
        }
        if quote.is_none() {
            match c {
                '"' | '\'' => {
                    quote = Some(c);
                    continue;
                }
                '#' if arg.is_empty() => break,
                c if c.is_whitespace() => {
                    if !arg.is_empty() {
                        values.push(core::mem::take(&mut arg));
                    }
                    continue;
                }
                _ => (),
            }
        }
        if c == '\\'
            && chars
                .peek()
                .is_some_and(|c| matches!(c, '"' | '\'' | '\\' | ' ' | '#'))
        {
            arg.push(chars.next()?);
        } else {
            arg.push(c)
        }
    }
    if !arg.is_empty() {
        values.push(arg)
    }
    quote.is_none().then_some(values)
}

/// Splits an ssh-config line into `(key, value)`. The separator is whitespace or
/// an `=` (both are allowed by ssh); the value is the trimmed remainder.
fn split_kv(line: &str) -> Option<(&str, &str)> {
    let sep = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = line[..sep].trim();
    let value = line[sep..].trim_start_matches(['=', ' ', '\t']).trim();
    if key.is_empty() || value.is_empty() {
        return None;
    }
    Some((key, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "\
# a comment
Host gh github
    HostName github.com
    User git
    Port 2222
    IdentityFile ~/.ssh/id_gh

Host *.internal
    User deploy

Host *
    User fallback
    Port 22
";

    #[test]
    fn resolves_an_exact_alias() {
        let c = resolve(CONFIG, "gh");
        assert_eq!(c.hostname.as_deref(), Some("github.com"));
        assert_eq!(c.user.as_deref(), Some("git"));
        assert_eq!(c.port, Some(2222));
        assert_eq!(c.identity_file.as_deref(), Some("~/.ssh/id_gh"));
    }

    #[test]
    fn second_alias_on_the_same_host_line() {
        assert_eq!(resolve(CONFIG, "github").user.as_deref(), Some("git"));
    }

    #[test]
    fn first_value_wins_across_blocks() {
        // `box.internal` matches `*.internal` (User deploy) then `*` (User
        // fallback); the first wins.
        let c = resolve(CONFIG, "box.internal");
        assert_eq!(c.user.as_deref(), Some("deploy"));
        // Port only comes from the `*` block.
        assert_eq!(c.port, Some(22));
    }

    #[test]
    fn wildcard_only_match() {
        let c = resolve(CONFIG, "random");
        assert_eq!(c.user.as_deref(), Some("fallback"));
        assert!(c.hostname.is_none());
    }

    #[test]
    fn glob_and_negation() {
        assert!(glob_match("*.example.com", "a.example.com", false));
        assert!(glob_match("h?st", "host", false));
        assert!(!glob_match("h?st", "haste", false));
        // A negated pattern excludes the alias.
        let cfg = "Host *,!secret\n    User general\n";
        assert_eq!(resolve(cfg, "public").user.as_deref(), Some("general"));
        assert!(resolve(cfg, "secret").user.is_none());
    }

    #[test]
    fn includes_use_home_directory_in_order_and_restore_the_outer_condition() {
        let home = std::env::temp_dir().join(format!("puregit-ssh-config-{}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        let ssh = home.join(".ssh");
        let parts = ssh.join("config parts");
        std::fs::create_dir_all(&parts).unwrap();
        std::fs::write(parts.join("20.conf"), "User second\nHost elsewhere\n").unwrap();
        std::fs::write(parts.join("10.conf"), "Include nested\nUser first\n").unwrap();
        std::fs::write(ssh.join("nested"), "HostName %h.example.org\n").unwrap();
        std::fs::write(ssh.join("inactive"), "Host *\nUser wrong\n").unwrap();
        std::fs::write(ssh.join("loop"), "Include loop\nPort 2022\n").unwrap();
        let text = "Host elsewhere\nInclude inactive\nHost BUILD\nInclude \"config parts/*.conf\" loop\nIdentityFile \"%d/key %h-%r-%p\"\n";
        let c = Resolver::new("build", Some(&home), None, None).resolve(text);
        assert_eq!(c.user.as_deref(), Some("first"));
        assert_eq!(c.hostname.as_deref(), Some("build.example.org"));
        assert_eq!(c.port, Some(2022));
        assert_eq!(
            c.identity_file,
            Some(format!(
                "{}/key build.example.org-first-2022",
                home.display()
            ))
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("nested", ssh.join("config")).unwrap();
            assert_eq!(
                read(&ssh.join("config")).as_deref(),
                Some("HostName %h.example.org\n")
            );
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn final_pass_matches_resolved_host_and_preserves_precedence() {
        let text = "Host build\n HostName %h.example.org\n IdentityFile /one\nHost build.example.org\n Port 33\n IdentityFile /two\nMatch final originalhost build host build.example.org\n User last\n IdentityFile /last-%r-%p\n IdentityFile /one\n";
        let route = Resolver::new("build", None, None, None)
            .resolve_route(text)
            .unwrap();
        assert_eq!(route.config.port, Some(33));
        assert_eq!(route.config.user.as_deref(), Some("last"));
        assert_eq!(route.identities.unwrap(), ["/one", "/two", "/last-last-33"]);
        assert_eq!(resolve("Match canonical\nPort 2222", "build").port, None);
        assert_eq!(
            resolve(
                "CanonicalizeHostname yes\nMatch canonical\nPort 2222",
                "build"
            )
            .port,
            Some(2222)
        );
        assert_eq!(
            resolve(
                "Match canonical\nPort 2222\nMatch final all\nPort 3030",
                "build"
            )
            .port,
            Some(2222)
        );
        assert_eq!(
            resolve("Match final all\nPort 2222\nMatch all\nPort 3333", "build").port,
            Some(3333)
        );
    }

    #[test]
    fn canonical_search_precedes_final_matching_and_identity_expansion() {
        let text = "CanonicalizeHostname yes
CanonicalDomains missing.example WORK.example
CanonicalDomains ignored.example
IdentityFile /keys/%n/%h
Host build.work.example
 User release
Match canonical host build.work.example originalhost build
 Port 4200";
        let mut queries = Vec::new();
        let route = Resolver::new("build", None, None, None)
            .resolve_with(text, |name, port| {
                queries.push((name.to_owned(), port));
                name == "build.work.example."
            })
            .unwrap();
        assert_eq!(
            queries,
            [
                ("build.missing.example.".into(), 22),
                ("build.work.example.".into(), 22)
            ]
        );
        assert_eq!(route.config.hostname.as_deref(), Some("build.work.example"));
        assert_eq!(route.config.user.as_deref(), Some("release"));
        assert_eq!(route.config.port, Some(4200));
        assert_eq!(
            route.config.identity_file.as_deref(),
            Some("/keys/build/build.work.example")
        );
        assert!(resolve(text, "build").hostname.is_none());
    }

    #[test]
    fn canonicalization_respects_jumps_literals_dot_limits_and_fallback() {
        let run = |host, mode, extra, expect_query| {
            let text =
                format!("CanonicalizeHostname {mode}\nCanonicalDomains example.org\n{extra}");
            let mut queried = false;
            let result = Resolver::new(host, None, None, None).resolve_with(&text, |_, _| {
                queried = true;
                false
            });
            assert_eq!(queried, expect_query, "{host} {mode} {extra}");
            result
        };
        let strict = "CanonicalizeFallbackLocal no";
        for host in ["127.0.0.1", "::1", "host.sub.domain"] {
            assert!(run(host, "yes", strict, false).is_ok());
        }
        assert!(run("host.net", "yes", "CanonicalizeMaxDots 0", false).is_ok());
        assert!(run("host", "yes", strict, true).is_err());
        assert!(run("host", "no", strict, false).is_ok());
        assert!(run("host", "yes", "ProxyJump gate", false).is_ok());
        assert!(run("host", "always", "ProxyJump gate", true).is_ok());
        assert!(run("host", "yes", "ProxyJump none", true).is_ok());
        assert!(run("host", "yes", "HostName bad/host", false).is_err());
        let route = Resolver::new("HOST.", None, None, Some(2200))
            .resolve_with("CanonicalizeHostname yes", |name, port| {
                (name, port) == ("HOST.", 2200)
            })
            .unwrap();
        assert_eq!(route.config.hostname.as_deref(), Some("host"));
    }

    #[test]
    fn explicit_identity_lists_disable_defaults() {
        let route = |s| {
            Resolver::new("alias", None, None, None)
                .resolve_route(s)
                .unwrap()
        };
        assert_eq!(route("").identities, None);
        let none = route("IdentityFile none\nIdentitiesOnly yes\nIdentitiesOnly no");
        assert!(none.identities_only);
        assert_eq!(none.identities, Some(Vec::new()));
        let several = route(
            "IdentityFile none\nIdentityFile /%k-%j\nProxyJump gateway\nIdentityFile /%k-%j\nIdentityFile /%n",
        );
        assert_eq!(several.identities.unwrap(), ["/alias-gateway", "/alias"]);
        assert!(
            route("IdentityFile ${UNFINISHED")
                .identities
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn match_and_identity_expansion_include_explicit_url_options() {
        let text = r#"HostName=%h.example.net
Port 22
User default
Match originalhost BUILD host *.example.net,!prod.example.net user alice !localuser service
    IdentityFile "keys/%u # %r@%h-%p %n %%" # comment
Match all
    IdentityFile fallback
"#;
        let mut resolver = Resolver::new("build", None, Some("alice"), Some(2222));
        resolver.local = "developer".into();
        let c = resolver.resolve(text);
        assert_eq!(
            c.identity_file.as_deref(),
            Some("keys/developer # alice@build.example.net-2222 build %")
        );
        assert_eq!(
            resolve(text, "build").identity_file.as_deref(),
            Some("fallback")
        );
        assert_eq!(
            resolve("Match !exec \"false\"\nPort 2222\nMatch all\nPort 22", "x").port,
            Some(22)
        );
    }

    #[test]
    #[cfg(unix)]
    fn compare_conditional_config_with_openssh() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let text = "Host build\n    HostName %h.example.net\nMatch host *.example.net originalhost build user alice\n    Port 2200\nMatch all\n    Port 22\n";
        if !Command::new("ssh")
            .arg("-V")
            .output()
            .is_ok_and(|o| o.stderr.starts_with(b"OpenSSH_"))
        {
            return;
        }
        let Ok(mut child) = Command::new("ssh")
            .args(["-G", "-F", "/dev/stdin", "alice@build"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let output = String::from_utf8(result.stdout).unwrap();
        let config = Resolver::new("build", None, Some("alice"), None).resolve(text);
        for expected in [
            format!("hostname {}", config.hostname.unwrap()),
            format!("user {}", config.user.unwrap()),
            format!("port {}", config.port.unwrap()),
        ] {
            assert!(output.lines().any(|line| line == expected), "{expected}");
        }
    }
}
