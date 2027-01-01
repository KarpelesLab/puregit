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
    cert: Option<String>,
    key: Option<String>,
    cert_der: bool,
    key_der: bool,
    pinned: Option<String>,
    ciphers: Option<String>,
    tls_min: Option<rsurl::tls::ProtocolVersion>,
    proxy_ca: Option<String>,
    proxy_cert: Option<String>,
    proxy_key: Option<String>,
    version: HttpVersionPref,
    headers: Vec<(String, String)>,
    pub(super) low_speed: Option<super::speed::Limit>,
    cookies: Option<super::cookies::Cookies>,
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
        let (settings, follow) = Settings::for_url(&self.base_url, cfg, remote)?;
        self.settings = settings;
        if let Some(follow) = follow {
            self.follow_redirects = follow;
        }
        Ok(self)
    }
}

impl Settings {
    pub(crate) fn for_url(
        base_url: &str,
        cfg: &Config,
        remote: Option<&str>,
    ) -> Result<(Self, Option<bool>)> {
        validate_base_url(base_url)?;
        let target = Url::parse(base_url).map_err(map_rsurl_err)?;
        let mut follow = None;
        let mut rate = 0;
        let mut seconds = 0;
        let mut cookie_file = None;
        let mut save_cookies = false;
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
                "lowspeedlimit" => rate = speed(value, "http.lowSpeedLimit")?,
                "lowspeedtime" => seconds = speed(value, "http.lowSpeedTime")?,
                "cookiefile" => cookie_file = nonempty(value),
                "savecookies" => {
                    save_cookies = matches!(
                        value.to_ascii_lowercase().as_str(),
                        "yes" | "true" | "on" | "1"
                    )
                }
                "postbuffer" => {
                    let size = crate::config::parse_size(value)
                        .ok_or_else(|| Error::Config("invalid http.postBuffer".into()))?;
                    settings.post_buffer = Some(size.max(pktline::MAX_PKTLINE_LEN as u64));
                }
                "proxy" => settings.proxy = Some(value.into()),
                "useragent" => settings.agent = Some(value.into()),
                "sslcainfo" => settings.ca_info = Some(value.into()),
                "sslcapath" => settings.ca_path = Some(value.into()),
                "sslcert" => settings.cert = nonempty(value),
                "sslkey" => settings.key = nonempty(value),
                "sslcerttype" => settings.cert_der = der(value)?,
                "sslkeytype" => settings.key_der = der(value)?,
                "pinnedpubkey" => settings.pinned = nonempty(value),
                "sslcipherlist" => settings.ciphers = nonempty(value),
                "sslversion" => {
                    use rsurl::tls::ProtocolVersion::*;
                    settings.tls_min = match value.to_ascii_lowercase().as_str() {
                        "" | "default" | "tlsv1" | "tlsv1.0" | "tlsv1.1" => None,
                        "tlsv1.2" => Some(TLSv1_2),
                        "tlsv1.3" => Some(TLSv1_3),
                        _ => return Err(Error::Config("unsupported http.sslVersion".into())),
                    }
                }
                "proxysslcainfo" => settings.proxy_ca = nonempty(value),
                "proxysslcert" => settings.proxy_cert = nonempty(value),
                "proxysslkey" => settings.proxy_key = nonempty(value),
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
                    follow = Some(
                        settings.initial_only
                            || matches!(
                                value.to_ascii_lowercase().as_str(),
                                "true" | "yes" | "on" | "1"
                            ),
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
        if let Ok(value) = std::env::var("GIT_HTTP_LOW_SPEED_LIMIT") {
            rate = speed(&value, "GIT_HTTP_LOW_SPEED_LIMIT")?;
        }
        if let Ok(value) = std::env::var("GIT_HTTP_LOW_SPEED_TIME") {
            seconds = speed(&value, "GIT_HTTP_LOW_SPEED_TIME")?;
        }
        if rate != 0 && seconds != 0 {
            settings.low_speed = Some(super::speed::Limit {
                bytes_per_second: rate,
                window: std::time::Duration::from_secs(seconds),
            });
        }
        if let Some(path) = cookie_file {
            settings.cookies = Some(super::cookies::Cookies::open(&path, save_cookies)?);
        }
        Ok((settings, follow))
    }
}

fn speed(value: &str, key: &str) -> Result<u64> {
    crate::config::parse_size(value)
        .filter(|&v| v <= i32::MAX as u64)
        .ok_or_else(|| Error::Config(format!("invalid {key}")))
}

fn nonempty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.into())
}

fn der(value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "der" => Ok(true),
        "" | "pem" => Ok(false),
        _ => Err(Error::Config(
            "expected PEM or DER for HTTP client identity".into(),
        )),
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
        if let Some(limit) = self.low_speed {
            req = req.read_timeout(Some(limit.window));
        }
        if let Some(proxy) = self.proxy.as_deref().filter(|p| !p.is_empty()) {
            // Configure the HTTPS proxy independently of the origin.
            if let Some(path) = &self.proxy_ca {
                req = req.proxy_ca_bundle(path);
            }
            if let Some(path) = &self.proxy_cert {
                req = req.proxy_client_cert(path);
            }
            if let Some(path) = &self.proxy_key {
                req = req.proxy_client_key(path);
            }
            req = req
                .proxy(proxy)
                .map_err(|_| Error::Protocol("invalid HTTP proxy".into()))?;
        }
        if origin {
            if let Some(path) = &self.ca_info {
                req = req.ca_bundle(path);
            }
            if let Some(path) = &self.ca_path {
                req = req.ca_path(path);
            }
            if let Some(path) = &self.cert {
                req = req.client_cert(path).cert_type_der(self.cert_der);
            }
            if let Some(path) = &self.key {
                req = req.client_key(path).key_type_der(self.key_der);
            }
            if let Some(pin) = &self.pinned {
                req = req.pinned_pubkey(pin);
            }
            if let Some(ciphers) = &self.ciphers {
                req = req.ciphers(ciphers);
            }
            if let Some(version) = self.tls_min {
                req = req.tls_min_version(version);
            }
            for (name, value) in &self.headers {
                req = req.header(name, value);
            }
        }
        if origin
            && let Some(jar) = &self.cookies
            && !self
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            && let Some(header) = jar.header(req.url())?
        {
            req = req.header("Cookie", &header);
        }
        // Follow redirects ourselves when a request carries an identity,
        // custom trust settings, pins or potentially sensitive headers.
        Ok(req
            .http_version(self.version)
            .follow_redirects(redirects && (!origin || !self.origin_bound()))
            .header("User-Agent", self.agent.as_deref().unwrap_or(USER_AGENT)))
    }

    pub(crate) fn record_cookies(
        &self,
        base: &str,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<()> {
        if let Some(jar) = &self.cookies
            && same_origin(base, url)
        {
            jar.record(url, headers)?;
        }
        Ok(())
    }

    pub(super) fn origin_bound(&self) -> bool {
        !self.headers.is_empty()
            || self.cookies.is_some()
            || self.cert.is_some()
            || self.key.is_some()
            || self.ca_info.is_some()
            || self.ca_path.is_some()
            || self.pinned.is_some()
            || self.ciphers.is_some()
            || self.tls_min.is_some()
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

    #[test]
    fn client_identity_is_scoped_to_the_origin() {
        let mut cfg = Config::default();
        let origin = "https://git.example.org";
        for (key, value) in [
            ("sslCert", "client.crt"),
            ("sslKey", "private.key"),
            ("sslCertType", "DER"),
            ("sslVersion", "tlsv1.3"),
            ("proxySSLCAInfo", "proxy.pem"),
        ] {
            cfg.set("http", Some(origin), key, value);
        }
        let transport = HttpTransport::new(origin, HashAlgo::Sha1)
            .with_config(&cfg, None)
            .unwrap();
        assert!(!format!("{transport:?}").contains("private.key"));
        let s = transport.settings;
        assert_eq!(s.tls_min, Some(rsurl::tls::ProtocolVersion::TLSv1_3));
        assert!(s.cert_der && !s.key_der);
        assert_eq!(s.proxy_ca.as_deref(), Some("proxy.pem"));
        assert!(s.origin_bound());
        let req = Request::new("GET", "https://other.example.org/pack").unwrap();
        let offloaded = s.apply(req, false, false).unwrap();
        let debug = format!("{offloaded:?}");
        assert!(!debug.contains("private.key") && !debug.contains("client.crt"));
        cfg.set("http", Some(origin), "sslKeyType", "unknown");
        assert!(
            HttpTransport::new(origin, HashAlgo::Sha1)
                .with_config(&cfg, None)
                .is_err()
        );
    }
}
