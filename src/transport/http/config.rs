//! URL-scoped Git HTTP options. Keep headers, proxy addresses and CA paths
//! out of debug output and never forward extra headers to a packfile host.
use super::*;
use crate::config::Config;
use rsurl::{HttpVersionPref, Request, Url};

#[derive(Clone, Default)]
pub(crate) struct Settings {
    proxy: Option<String>,
    agent: Option<String>,
    ca_info: Option<String>,
    ca_path: Option<String>,
    version: HttpVersionPref,
    headers: Vec<(String, String)>,
    pub(super) initial_only: bool,
    pub(super) post_buffer: Option<u64>,
}

fn matches(scope: &Url, target: &Url) -> bool {
    let host = scope.host.split('.');
    let actual = target.host.split('.');
    let path = scope.path.trim_end_matches('/');
    scope.scheme == target.scheme
        && scope.port == target.port
        && host.clone().count() == actual.clone().count()
        && host
            .zip(actual)
            .all(|(a, b)| a == "*" || a.eq_ignore_ascii_case(b))
        && scope.userinfo.as_deref().is_none_or(|user| {
            target
                .userinfo
                .as_deref()
                .is_some_and(|info| info.split(':').next() == Some(user))
        })
        && target
            .path
            .strip_prefix(path)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
}

pub(crate) fn same_origin(base: &str, url: &str) -> bool {
    let (Ok(a), Ok(b)) = (Url::parse(base), Url::parse(url)) else {
        return false;
    };
    a.scheme == b.scheme && a.host.eq_ignore_ascii_case(&b.host) && a.port == b.port
}

impl HttpTransport {
    /// Apply Git HTTP configuration for this URL and optional remote name.
    /// URL-specific sections match whole host components and path prefixes.
    /// A remote's own proxy setting overrides the HTTP default.
    pub fn with_config(mut self, cfg: &Config, remote: Option<&str>) -> Result<Self> {
        validate_base_url(&self.base_url)?;
        let target = Url::parse(&self.base_url).map_err(map_rsurl_err)?;
        let mut settings = Settings {
            initial_only: true,
            ..Default::default()
        };
        let mut entries = Vec::new();
        for (section, sub, key, value) in cfg.iter() {
            if section != "http" {
                continue;
            }
            let priority = if let Some(scope) = sub {
                let Ok(scope) = Url::parse(scope) else {
                    continue;
                };
                if !matches(&scope, &target) {
                    continue;
                }
                (scope.host.len(), scope.path.len(), scope.userinfo.is_some())
            } else {
                (0, 0, false)
            };
            entries.push((priority, key, value));
        }
        entries.sort_by_key(|e| e.0);
        for (_, key, value) in entries {
            match key {
                "postbuffer" => {
                    let size = crate::config::parse_size(value)
                        .ok_or_else(|| Error::Config("invalid http.postBuffer".into()))?;
                    settings.post_buffer = Some(size.max(pktline::MAX_PKTLINE_LEN as u64));
                }
                "proxy" => settings.proxy = Some(value.into()),
                "useragent" => settings.agent = Some(value.into()),
                "sslcainfo" => settings.ca_info = Some(value.into()),
                "sslcapath" => settings.ca_path = Some(value.into()),
                "extraheader" => settings.header(value)?,
                "version" => {
                    settings.version = match value {
                        "HTTP/1.1" => HttpVersionPref::Http11Only,
                        // Git permits falling back to HTTP/1.1 during ALPN.
                        _ => HttpVersionPref::Auto,
                    }
                }
                "followredirects" => {
                    settings.initial_only = value.eq_ignore_ascii_case("initial");
                    self.follow_redirects = settings.initial_only
                        || matches!(
                            value.to_ascii_lowercase().as_str(),
                            "true" | "yes" | "on" | "1"
                        );
                }
                _ => (),
            }
        }
        if let Some(proxy) = remote.and_then(|name| cfg.get("remote", Some(name), "proxy")) {
            settings.proxy = Some(proxy.into());
        }
        if settings
            .agent
            .as_deref()
            .is_some_and(|a| a.chars().any(char::is_control))
        {
            return Err(Error::Protocol("invalid http.userAgent".into()));
        }
        self.settings = settings;
        Ok(self)
    }
}

impl Settings {
    fn header(&mut self, value: &str) -> Result<()> {
        if value.is_empty() {
            self.headers.clear();
            return Ok(());
        }
        let bad = || Error::Protocol("invalid http.extraHeader".into());
        let (name, v) = value.split_once(':').ok_or_else(bad)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_|`~".contains(&b))
            || v.bytes().any(|b| b.is_ascii_control() && b != b'\t')
            || matches!(
                name.to_ascii_lowercase().as_str(),
                "content-length" | "transfer-encoding" | "host" | "connection"
            )
        {
            return Err(bad());
        }
        self.headers.push((name.into(), v.trim().into()));
        Ok(())
    }

    pub(crate) fn apply(&self, mut req: Request, origin: bool, redirects: bool) -> Result<Request> {
        if let Some(proxy) = self.proxy.as_deref().filter(|p| !p.is_empty()) {
            req = req
                .proxy(proxy)
                .map_err(|_| Error::Protocol("invalid HTTP proxy".into()))?;
        }
        if let Some(path) = &self.ca_info {
            req = req.ca_bundle(path);
        }
        if let Some(path) = &self.ca_path {
            req = req.ca_path(path);
        }
        if origin {
            for (name, value) in &self.headers {
                req = req.header(name, value);
            }
        }
        // A custom header can carry credentials under an arbitrary name.
        // Delegate redirects only when there are no such headers to forward.
        Ok(req
            .http_version(self.version)
            .follow_redirects(redirects && (!origin || self.headers.is_empty()))
            .header("User-Agent", self.agent.as_deref().unwrap_or(USER_AGENT)))
    }

    pub(super) fn custom_headers(&self) -> bool {
        !self.headers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_options_and_reset() {
        let mut cfg = Config::default();
        cfg.set("http", None, "proxy", "http://proxy:8888");
        cfg.add("http", None, "extraHeader", "X-Global: one");
        cfg.add(
            "http",
            Some("https://*.example.org/team"),
            "extraHeader",
            "",
        );
        cfg.add(
            "http",
            Some("https://git.example.org/team"),
            "extraHeader",
            "X-Scoped: two",
        );
        cfg.add(
            "http",
            Some("https://git.example.org/team/sub"),
            "extraHeader",
            "X-More: three",
        );
        cfg.set("remote", Some("origin"), "proxy", "");
        let instance = |url: &str| {
            HttpTransport::new(url, HashAlgo::Sha1)
                .with_config(&cfg, Some("origin"))
                .unwrap()
                .settings
        };
        let scoped = instance("https://git.example.org/team/sub/repo.git");
        assert_eq!(scoped.proxy.as_deref(), Some(""));
        assert_eq!(
            scoped.headers,
            [
                ("X-Scoped".into(), "two".into()),
                ("X-More".into(), "three".into())
            ]
        );
        for url in [
            "https://git.example.org/team2",
            "http://git.example.org/team",
            "https://git.example.org:8443/team",
            "https://x.git.example.org/team",
        ] {
            assert_eq!(instance(url).headers, [("X-Global".into(), "one".into())]);
        }
        cfg.add("http", None, "extraHeader", "bad: x\r\nHidden: value");
        assert!(
            HttpTransport::new("https://host", HashAlgo::Sha1)
                .with_config(&cfg, None)
                .is_err()
        );
    }
}
