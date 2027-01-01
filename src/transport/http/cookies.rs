//! Optional Netscape cookie file for a single configured HTTP origin.
//! Share changes between discovery and RPCs, including streamed responses.
//! rsurl handles Set-Cookie, expiry and path matching.
use super::*;
use crate::worktree_fs::WorkDir;
use rsurl::{CookieJar, Url};
use std::{path::PathBuf, sync::Mutex};

#[derive(Clone)]
pub(super) struct Cookies(Arc<Mutex<State>>);

struct State {
    jar: CookieJar,
    file: Option<Destination>,
}

struct Destination {
    dir: WorkDir,
    name: Vec<u8>,
    previous: Option<Vec<u8>>,
}

fn invalid() -> Error {
    Error::Config("cannot access HTTP cookie file".into())
}

fn read_snapshot(dir: &WorkDir, name: &[u8]) -> Result<Option<Vec<u8>>> {
    match dir.kind(name)? {
        None => Ok(None),
        Some(toctou::oscall::fs::FileType::File) => {
            dir.read_file(name)?.map(Some).ok_or_else(invalid)
        }
        Some(_) => Err(invalid()),
    }
}

// Parse the bytes from the held directory. CookieJar::load_netscape would
// reopen the path, which can have changed since the snapshot was taken.
fn parse_line(line: &str) -> Option<rsurl::Cookie> {
    let body = line.strip_prefix("#HttpOnly_").unwrap_or(line);
    let mut fields = body.split('\t');
    let domain = fields.next()?.trim_start_matches('.').to_ascii_lowercase();
    let flag = |v: &str| match v.to_ascii_uppercase().as_str() {
        "TRUE" => Some(true),
        "FALSE" => Some(false),
        _ => None,
    };
    let host_only = !flag(fields.next()?)?
        || domain.contains(':')
        || domain.parse::<std::net::Ipv4Addr>().is_ok();
    let path = fields.next()?;
    let secure = flag(fields.next()?)?;
    let expires = fields.next()?.parse::<u64>().ok()?;
    let name = fields.next()?;
    let value = fields.next().unwrap_or("");
    if fields.next().is_some()
        || name.is_empty()
        || domain.is_empty()
        || !path.starts_with('/')
        || [&domain, path, name, value]
            .iter()
            .any(|v| v.chars().any(char::is_control))
        || (!host_only
            && !psl2::lookup(domain.trim_end_matches('.')).is_some_and(|d| !d.is_public_suffix()))
    {
        return None;
    }
    Some(rsurl::Cookie {
        domain,
        host_only,
        secure,
        path: path.into(),
        name: name.into(),
        value: value.into(),
        expires: (expires != 0).then_some(expires),
        http_only: body != line,
        same_site: rsurl::SameSite::Unspecified,
        partitioned: false,
        partition_key: None,
    })
}

impl Cookies {
    pub fn open(value: &str, save: bool) -> Result<Self> {
        let path = if let Some(name) = value.strip_prefix("~/") {
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .ok_or_else(invalid)?;
            PathBuf::from(home).join(name)
        } else {
            std::env::current_dir()?.join(value)
        };
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?
            .as_bytes()
            .to_vec();
        let dir = WorkDir::open(path.parent().ok_or_else(invalid)?)?;
        let previous = read_snapshot(&dir, &name)?;
        let mut jar = CookieJar::new();
        if let Some(bytes) = &previous {
            let mut recognized = bytes.trim_ascii().is_empty();
            for line in std::str::from_utf8(bytes).map_err(|_| invalid())?.lines() {
                if line.starts_with("# Netscape HTTP Cookie File")
                    || line.starts_with("# HTTP Cookie File")
                {
                    recognized = true;
                }
                if line.trim().is_empty()
                    || (line.starts_with('#') && !line.starts_with("#HttpOnly_"))
                {
                    continue;
                }
                if let Some(cookie) = parse_line(line) {
                    jar.insert(cookie);
                    recognized = true;
                } else if save {
                    return Err(Error::Config(
                        "refusing to rewrite a malformed cookie file".into(),
                    ));
                }
            }
            if save && !recognized {
                return Err(Error::Config(
                    "refusing to overwrite a non-cookie file".into(),
                ));
            }
            jar.purge_expired();
        }
        Ok(Self(Arc::new(Mutex::new(State {
            jar,
            file: save.then_some(Destination {
                dir,
                name,
                previous,
            }),
        }))))
    }

    pub fn header(&self, url: &Url) -> Result<Option<String>> {
        Ok(self.0.lock().map_err(|_| invalid())?.jar.cookie_header(url))
    }

    pub fn record(&self, url: &str, headers: &[(String, String)]) -> Result<()> {
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
        {
            return Ok(());
        }
        let url = Url::parse(url).map_err(map_rsurl_err)?;
        let mut state = self.0.lock().map_err(|_| invalid())?;
        let State { jar, file } = &mut *state;
        jar.ingest_response(&url, headers);
        jar.purge_expired();
        if let Some(file) = file {
            file.save(jar)?;
        }
        Ok(())
    }
}

impl Destination {
    fn save(&mut self, jar: &CookieJar) -> Result<()> {
        use std::io::Write;
        let mut data = b"# Netscape HTTP Cookie File\n# Generated by puregit\n\n".to_vec();
        let flag = |b| if b { "TRUE" } else { "FALSE" };
        for c in jar.iter() {
            if [&c.domain, &c.path, &c.name, &c.value]
                .iter()
                .any(|s| s.contains(['\r', '\n', '\t', '\0']))
            {
                return Err(Error::Protocol("invalid HTTP cookie field".into()));
            }
            let prefix = if c.http_only { "#HttpOnly_" } else { "" };
            let dot = if c.host_only { "" } else { "." };
            writeln!(
                data,
                "{prefix}{dot}{}\t{}\t{}\t{}\t{}\t{}\t{}",
                c.domain,
                flag(!c.host_only),
                c.path,
                flag(c.secure),
                c.expires.unwrap_or(0),
                c.name,
                c.value
            )?;
        }
        self.dir.write_atomic_checked(&self.name, 0o600, |out| {
            out.write_all(&data)?;
            if read_snapshot(&self.dir, &self.name)? != self.previous {
                return Err(Error::Io("HTTP cookie file changed during transfer".into()));
            }
            Ok(Some(()))
        })?;
        self.previous = Some(data);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_scope_and_flags() {
        let mut jar = CookieJar::new();
        jar.insert(parse_line("#HttpOnly_.example.org\tTRUE\t/team\tTRUE\t0\tsid\tdemo").unwrap());
        assert!(jar.cookies()[0].http_only);
        let header = |url| jar.cookie_header(&Url::parse(url).unwrap());
        assert_eq!(
            header("https://git.example.org/team/info").as_deref(),
            Some("sid=demo")
        );
        assert_eq!(header("http://git.example.org/team/info"), None);
        assert_eq!(header("https://example.org/teams"), None);
        assert_eq!(header("https://badexample.org/team"), None);
        assert!(parse_line(".co.uk\tTRUE\t/\tTRUE\t0\tsid\tdemo").is_none());
    }

    #[test]
    fn refuse_to_replace_concurrent_or_unrelated_files() {
        let root = std::env::temp_dir().join(format!("puregit-cookies-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("jar");
        let path = file.to_str().unwrap();
        let write = |jar: &Cookies| {
            jar.record(
                "https://example.org/project",
                &[("Set-Cookie".into(), "demo=value; Path=/".into())],
            )
        };
        let jar = Cookies::open(path, true).unwrap();
        write(&jar).unwrap();
        let url = Url::parse("https://example.org/").unwrap();
        assert_eq!(
            Cookies::open(path, false)
                .unwrap()
                .header(&url)
                .unwrap()
                .as_deref(),
            Some("demo=value")
        );
        std::fs::write(&file, b"concurrent edit").unwrap();
        assert!(write(&jar).is_err());
        assert!(Cookies::open(path, true).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"concurrent edit");
        assert!(!root.join("jar.lock").exists());
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(Cookies::open(link.to_str().unwrap(), true).is_err());
            assert!(link.is_symlink());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
