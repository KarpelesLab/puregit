//! Git's line-oriented credential helper protocol. Helpers are selected
//! only by trusted configuration. Record values never enter shell code,
//! process arguments, command diagnostics, or debug output.
use super::*;
use puregit::config::Config;
use std::ffi::OsString;
use std::io::{BufRead, Read};

const LIMIT: u64 = 1 << 20;

pub(super) fn run(args: &[String]) -> CmdResult {
    let syntax = || Fail::Usage("usage: git credential (fill|approve|reject)".into());
    let [action] = args else { return Err(syntax()) };
    if action == "capability" {
        println!("version 0\ncapability authtype\ncapability state");
        return Ok(());
    }
    if !matches!(action.as_str(), "fill" | "approve" | "reject") {
        return Err(syntax());
    }
    let mut input = std::io::stdin().lock().take(LIMIT + 1);
    let mut record = String::new();
    loop {
        let start = record.len();
        if input
            .read_line(&mut record)
            .map_err(|_| "invalid credential input")?
            == 0
            || record[start..].trim_end_matches(['\r', '\n']).is_empty()
        {
            break;
        }
    }
    let mut value = Credential::default();
    value.read(&record, false)?;
    let repo = open_optional()?;
    let cfg = match &repo {
        Some(r) => r.effective_config()?,
        None => Config::of_user()?,
    };
    if action == "fill" && value.complete() && !value.expired() {
        emit(value.write().as_bytes());
        return Ok(());
    }
    let helpers = value.configure(&cfg)?;
    match action.as_str() {
        "fill" => {
            value.fill(repo.as_ref(), &helpers)?;
            emit(value.write().as_bytes());
        }
        "approve" if value.complete() && !value.expired() => {
            value.notify(repo.as_ref(), &helpers, "store")
        }
        "reject" => value.notify(repo.as_ref(), &helpers, "erase"),
        _ => {}
    }
    Ok(())
}

#[derive(Default, Clone)]
struct Credential {
    protocol: Option<String>,
    host: Option<String>,
    path: Option<String>,
    username: Option<String>,
    password: Option<String>,
    refresh: Option<String>,
    expires: Option<u64>,
    challenges: Vec<String>,
    state: Vec<String>,
    authtype: Option<String>,
    token: Option<String>,
    cap_auth: bool,
    cap_state: bool,
    ephemeral: bool,
    quit: bool,
}

fn checked(s: &str) -> Result<&str, Fail> {
    if s.contains(['\0', '\r', '\n']) {
        return Err("invalid credential field".into());
    }
    Ok(s)
}

fn decode(value: &str) -> Result<String, Fail> {
    let mut bytes = Vec::new();
    let mut iter = value.as_bytes().iter().copied();
    while let Some(b) = iter.next() {
        if b != b'%' {
            bytes.push(b);
        } else {
            let mut hex = || {
                iter.next()
                    .and_then(|b| (b as char).to_digit(16))
                    .ok_or("invalid credential URL")
            };
            bytes.push((hex()? * 16 + hex()?) as u8);
        }
    }
    let decoded = String::from_utf8(bytes).map_err(|_| "invalid credential URL")?;
    checked(&decoded)?;
    Ok(decoded)
}

impl Credential {
    fn url(url: &str) -> Result<Self, Fail> {
        let (scheme, rest) = url.split_once("://").ok_or("invalid credential URL")?;
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (login, host) = authority
            .rsplit_once('@')
            .map_or((None, authority), |(l, h)| (Some(l), h));
        let mut value = Self {
            protocol: Some(checked(scheme)?.to_owned()),
            host: Some(decode(host)?),
            ..Default::default()
        };
        if let Some(login) = login {
            let (user, password) = login
                .split_once(':')
                .map_or((login, None), |(u, p)| (u, Some(p)));
            value.username = Some(decode(user)?);
            value.password = password.map(decode).transpose()?;
        }
        let path = path.trim_matches('/');
        if !path.is_empty() {
            value.path = Some(decode(path)?);
        }
        Ok(value)
    }

    fn read(&mut self, input: &str, helper: bool) -> CmdResult {
        if input.len() as u64 > LIMIT {
            return Err("credential record too large".into());
        }
        let mut cap_auth = false;
        let mut cap_state = false;
        let mut next_state = Vec::new();
        for line in input.lines().take_while(|l| !l.is_empty()) {
            let (name, val) = checked(line)?
                .split_once('=')
                .ok_or("invalid credential line")?;
            match name {
                "url" if !helper => *self = Self::url(val)?,
                "protocol" if !helper => self.protocol = Some(val.into()),
                "host" if !helper => self.host = Some(val.into()),
                "path" if !helper => self.path = Some(val.into()),
                "username" => self.username = Some(val.into()),
                "password" => self.password = Some(val.into()),
                "password_expiry_utc" => self.expires = val.parse().ok(),
                "oauth_refresh_token" => self.refresh = Some(val.into()),
                "quit" => self.quit = status_bool(val).unwrap_or(false),
                "capability[]" if val == "authtype" => cap_auth = true,
                "capability[]" if val == "state" => cap_state = true,
                "authtype" => self.authtype = Some(val.into()),
                "credential" => self.token = Some(val.into()),
                "ephemeral" => self.ephemeral = status_bool(val).unwrap_or(false),
                "wwwauth[]" if !helper => self.challenges.push(val.into()),
                "state[]" => next_state.push(val.into()),
                _ => (),
            }
        }
        if !helper {
            self.cap_auth = cap_auth;
            self.cap_state = cap_state;
        } else if self.complete() {
            self.cap_auth &= cap_auth;
            self.cap_state &= cap_state;
        }
        self.state = next_state;
        Ok(())
    }

    fn write(&self) -> String {
        let mut out = String::new();
        let mut put = |key: &str, val: &str| {
            out.push_str(key);
            out.push('=');
            out.push_str(val);
            out.push('\n');
        };
        if self.cap_auth {
            put("capability[]", "authtype");
        }
        if self.cap_state {
            put("capability[]", "state");
        }
        if self.cap_auth {
            if let Some(v) = &self.authtype {
                put("authtype", v);
            }
            if let Some(v) = &self.token {
                put("credential", v);
            }
            if self.ephemeral {
                put("ephemeral", "1");
            }
        }
        for (key, val) in [
            ("protocol", &self.protocol),
            ("host", &self.host),
            ("path", &self.path),
            ("username", &self.username),
            ("password", &self.password),
            ("oauth_refresh_token", &self.refresh),
        ] {
            if let Some(v) = val {
                put(key, v);
            }
        }
        if let Some(v) = self.expires {
            put("password_expiry_utc", &v.to_string());
        }
        for v in &self.challenges {
            put("wwwauth[]", v);
        }
        if self.cap_state {
            for v in &self.state {
                put("state[]", v);
            }
        }
        out
    }

    fn complete(&self) -> bool {
        self.username.is_some() && self.password.is_some()
            || self.cap_auth && self.token.is_some() && self.authtype.is_some()
    }

    fn expired(&self) -> bool {
        self.expires.is_some_and(|when| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                >= when
        })
    }

    fn matches(&self, scope: &str) -> bool {
        let Ok(pattern) = Self::url(scope) else {
            return false;
        };
        let Some((host, wanted)) = self.host.as_deref().zip(pattern.host.as_deref()) else {
            return false;
        };
        pattern.protocol == self.protocol
            && host.split('.').count() == wanted.split('.').count()
            && host
                .split('.')
                .zip(wanted.split('.'))
                .all(|(a, b)| b == "*" || a.eq_ignore_ascii_case(b))
            && (pattern.username.is_none() || pattern.username == self.username)
            && pattern.path.is_none_or(|prefix| {
                self.path
                    .as_deref()
                    .and_then(|p| p.strip_prefix(&prefix))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
    }

    fn configure(&mut self, cfg: &Config) -> Result<Vec<String>, Fail> {
        let scheme = self
            .protocol
            .as_deref()
            .ok_or("refusing to work with credential missing protocol field")?;
        let host = self
            .host
            .as_deref()
            .ok_or("refusing to work with credential missing host field")?;
        if scheme.is_empty() || scheme.contains(['/', ':']) || host.contains(['/', '\\', '@']) {
            return Err("invalid credential context".into());
        }
        let mut helpers = Vec::new();
        let mut user = None;
        let mut use_path = false;
        for (section, scope, key, val) in cfg.iter() {
            if section != "credential" || scope.is_some_and(|s| !self.matches(s)) {
                continue;
            }
            match key {
                "helper" if val.is_empty() => helpers.clear(),
                "helper" => helpers.push(val.into()),
                "username" => user = Some(checked(val)?.to_owned()),
                "usehttppath" => use_path = status_bool(val).unwrap_or(false),
                _ => (),
            }
        }
        if self.username.is_none() {
            self.username = user;
        }
        if !use_path && matches!(scheme, "http" | "https") {
            self.path = None;
        }
        Ok(helpers)
    }

    fn fill(&mut self, repo: Option<&Repository>, helpers: &[String]) -> CmdResult {
        if self.expired() {
            self.password = None;
            self.expires = None;
            self.token = None;
            self.refresh = None;
        }
        for helper in helpers {
            let Ok((0, output)) = invoke(repo, helper, "get", &self.write()) else {
                continue;
            };
            let output =
                std::str::from_utf8(&output).map_err(|_| "invalid credential helper output")?;
            let mut next = self.clone();
            next.read(output, true)?;
            if next.expired() {
                next.password = None;
                next.token = None;
                next.expires = None;
                next.refresh = None;
            }
            *self = next;
            if self.complete() {
                self.challenges.clear();
                return Ok(());
            }
            if self.quit {
                return Err("credential helper requested termination".into());
            }
        }
        Err("could not read credentials from configured helpers".into())
    }

    fn notify(&self, repo: Option<&Repository>, helpers: &[String], action: &str) {
        if self.ephemeral && action == "store" {
            return;
        }
        let record = self.write();
        for helper in helpers {
            let _ = invoke(repo, helper, action, &record);
        }
    }
}

fn invoke(
    repo: Option<&Repository>,
    helper: &str,
    action: &str,
    record: &str,
) -> Result<(i32, Vec<u8>), Fail> {
    let input = record.as_bytes();
    if let Some(script) = helper.strip_prefix('!') {
        let args = [
            "-c".into(),
            format!(r#"{script} "$@""#).into(),
            "credential".into(),
            action.into(),
        ];
        let env = external::shell_path(repo)?
            .map(|path| ("PATH", path))
            .into_iter()
            .collect::<Vec<_>>();
        return external::run_in(repo, "sh", &args, input, false, &env);
    }
    let words = editor::words(helper)?;
    let (name, args) = words.split_first().ok_or("empty credential helper")?;
    let program = if Path::new(name).is_absolute() {
        name.clone()
    } else if name.contains(['/', '\\']) {
        return Err("expected a credential helper name or an absolute path".into());
    } else {
        format!("git-credential-{name}")
    };
    let mut args = args.iter().map(OsString::from).collect::<Vec<_>>();
    args.push(action.into());
    external::run_in(repo, &program, &args, input, false, &[])
}

/// Use the repository URL for credential matching. HTTP request paths
/// additionally contain the service name and may include a query string.
#[cfg(feature = "http")]
pub(super) fn http(
    transport: puregit::transport::http::HttpTransport,
    url: &str,
    cfg: &Config,
) -> Result<puregit::transport::http::HttpTransport, Fail> {
    use std::{cell::RefCell, rc::Rc};
    if !cfg
        .iter()
        .any(|(section, _, key, _)| section == "credential" && key == "helper")
    {
        return Ok(transport);
    }
    let mut initial = Credential::url(url)?;
    // An HTTP authority is already parsed by rsurl. Do not let percent
    // decoding select a different helper context from the actual origin.
    let parsed = rsurl::Url::parse(url).map_err(|_| "invalid HTTP credential URL")?;
    let authority = url
        .split_once("://")
        .unwrap()
        .1
        .split(['/', '?', '#'])
        .next()
        .unwrap();
    let host = authority.rsplit('@').next().unwrap();
    if host.is_empty()
        || host.contains('%')
        || initial.host.as_deref() != Some(host)
        || parsed.host.is_empty()
    {
        return Err("invalid HTTP credential host".into());
    }
    let helpers = initial.configure(cfg)?;
    if helpers.is_empty() {
        return Ok(transport);
    }
    let context = Rc::new((open_optional()?, helpers, RefCell::new(None)));
    let state = Rc::clone(&context);
    Ok(transport
        .with_credential_callback(move |challenge| {
            if !matches!(challenge.scheme.as_str(), "" | "basic") {
                return None;
            }
            let mut value = initial.clone();
            if challenge.scheme == "basic" {
                let realm = challenge.realm.as_deref().unwrap_or_default();
                checked(realm).ok()?;
                value.challenges.push(format!("Basic realm=\"{realm}\""));
            }
            if !value.complete() {
                value.fill(context.0.as_ref(), &context.1).ok()?;
            }
            let user = value.username.clone()?;
            if user.contains(':') {
                return None;
            }
            let password = value.password.clone()?;
            context.2.replace(Some(value));
            Some((user, password))
        })
        .with_credential_result(move |ok| {
            if let Some(value) = state.2.take() {
                value.notify(
                    state.0.as_ref(),
                    &state.1,
                    if ok { "store" } else { "erase" },
                );
            }
        }))
}
