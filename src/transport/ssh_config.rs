//! User `~/.ssh/config` resolution.
//!
//! Before connecting, OpenSSH resolves a host *alias* through `~/.ssh/config`:
//! `Host` blocks whose pattern matches the alias contribute settings —
//! `HostName`, `User`, `Port`, `IdentityFile` — and, as in real ssh, the **first**
//! value obtained for each key wins. This lets `git clone myserver:repo.git` work
//! when `myserver` is only an alias for a real host, user, and port.
//!
//! Resolve global defaults and conditional sections in order. The transport
//! also reads user configuration includes. No shell command is evaluated.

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
    /// A private-key file (`IdentityFile`).
    pub identity_file: Option<String>,
}

/// Resolves `alias` against the text of an `ssh_config`, applying every matching
/// `Host` block in order with first-value-wins semantics. This text-only
/// entry point skips includes. User and port default to git and 22 for
/// conditions and substitutions, and are left unset in the result.
pub fn resolve(config: &str, alias: &str) -> HostConfig {
    Resolver::new(alias, None, None, None).resolve(config)
}

/// Evaluate the connection settings against the explicit URL fields.
/// File includes are enabled only when a home directory is supplied.
pub(super) struct Resolver<'a> {
    alias: &'a str,
    home: Option<&'a Path>,
    local: String,
    settings: HostConfig,
    jump: Option<String>,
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
        }
    }

    fn expand(&self, text: &str, hostname: bool) -> Option<String> {
        let mut chars = text.chars();
        let mut out = String::new();
        while let Some(c) = chars.next() {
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
                'd' if !hostname => out.push_str(self.home?.to_str()?),
                _ => return None,
            }
        }
        Some(out)
    }

    fn matches(&self, fields: &[String]) -> bool {
        if fields.len() == 1 && fields[0].eq_ignore_ascii_case("all") {
            return true;
        }
        let mut args = fields.iter();
        while let Some(test) = args.next() {
            let negate = test.starts_with('!');
            let key = test.trim_start_matches('!').to_ascii_lowercase();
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
            if patterns(pattern.split(','), value, fold) == negate {
                return false;
            }
        }
        !fields.is_empty()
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
                active = patterns(fields.iter().flat_map(|s| s.split(',')), self.alias, true);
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
            let [value] = fields.as_slice() else { continue };
            match key.as_str() {
                "hostname" if self.settings.hostname.is_none() => {
                    self.settings.hostname = self.expand(value, true)
                }
                "user" if self.settings.user.is_none() => self.settings.user = Some(value.clone()),
                "port" if self.settings.port.is_none() => {
                    self.settings.port = value.parse().ok().filter(|&n| n != 0)
                }
                "proxyjump" if self.jump.is_none() => self.jump = Some(value.clone()),
                "identityfile" if self.settings.identity_file.is_none() => {
                    self.settings.identity_file = Some(value.clone())
                }
                _ => (),
            }
        }
    }

    pub fn resolve(self, text: &str) -> HostConfig {
        self.resolve_route(text).0
    }

    pub fn resolve_route(mut self, text: &str) -> (HostConfig, Option<String>) {
        self.parse(text, 0);
        self.settings.identity_file = self
            .settings
            .identity_file
            .as_deref()
            .filter(|v| !v.eq_ignore_ascii_case("none"))
            .and_then(|v| self.expand(v, false));
        (
            self.settings,
            self.jump.filter(|s| !s.eq_ignore_ascii_case("none")),
        )
    }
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

/// Whether any of `patterns` matches `alias`, honouring `!` negation (a matched
/// negated pattern excludes the alias outright).
fn patterns<'a>(patterns: impl Iterator<Item = &'a str>, value: &str, fold: bool) -> bool {
    let mut matched = false;
    for item in patterns {
        let name = item.strip_prefix('!').unwrap_or(item);
        if glob_match(name, value, fold) {
            if item.starts_with('!') {
                return false;
            }
            matched = true;
        }
    }
    matched
}

/// Matches an ssh-config host pattern (`*` any run, `?` one char) against `text`.
fn glob_match(pattern: &str, text: &str, fold: bool) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    // Iterative backtracking wildcard match.
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len()
            && (p[pi] == b'?' || p[pi] == t[ti] || (fold && p[pi].eq_ignore_ascii_case(&t[ti])))
        {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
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
