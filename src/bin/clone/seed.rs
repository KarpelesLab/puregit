//! Populate refs/bundles before negotiating with the authoritative remote.
use super::*;
use puregit::bundle::Header;
use puregit::object_filter::{ObjectFilter, from_spec};
use puregit::refs::{Expected, RefChange, RefEdit};
use std::io::{BufReader, Read};

type Input = BufReader<Box<dyn Read>>;

fn web(uri: &str) -> bool {
    uri.starts_with("https://") || uri.starts_with("http://")
}

fn open(repo: &Repository, config: &Config, uri: &str) -> Result<Input, Fail> {
    if web(uri) {
        #[cfg(feature = "http")]
        {
            let mut client = puregit::transport::http::HttpTransport::new(uri, repo.algo())
                .with_config(config, None)?;
            return Ok(BufReader::new(client.open_bundle(uri)?));
        }
        #[cfg(not(feature = "http"))]
        {
            let _ = (repo, config);
            return Err("HTTP disabled".into());
        }
    }
    if uri.contains("://") && !uri.starts_with("file://") {
        return Err("unsupported bundle URI".into());
    }
    Ok(BufReader::new(Box::new(bundle::input(&file_path(uri))?)))
}

// A list may name siblings. Downloaded lists cannot select a local file,
// change the origin or send an HTTP request to a different authority.
fn resolve(base: &str, item: &str) -> Option<String> {
    if item.is_empty() || item.contains('\\') || item.chars().any(char::is_control) {
        return None;
    }
    if web(base) {
        let (scheme, rest) = base.split_once("://")?;
        let host = rest.split(['/', '?', '#']).next()?;
        let origin = format!("{scheme}://{host}/");
        if item.starts_with(&origin) {
            return Some(item.into());
        }
        if item.contains(':') || item.starts_with("//") {
            return None;
        }
        if let Some(abs) = item.strip_prefix('/') {
            return Some(format!("{origin}{abs}"));
        }
        let url = base.split(['?', '#']).next()?;
        let prefix = if url.len() < origin.len() {
            &origin
        } else {
            url.rsplit_once('/')?.0
        };
        return Some(format!("{}/{item}", prefix.trim_end_matches('/')));
    }
    if item.contains("://")
        || Path::new(item).components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return None;
    }
    Some(file_path(base).parent()?.join(item).to_str()?.into())
}

fn install(repo: &Repository, header: &Header, reader: Input, filter: ObjectFilter) -> CmdResult {
    let mut edits = Vec::new();
    for r in &header.refs {
        let Some(tail) = r.name.strip_prefix("refs/") else {
            continue;
        };
        let name = format!("refs/bundles/{tail}");
        let expected = match repo.refs().lookup(&name) {
            Ok(Reference::Direct(id)) => Expected::from(id),
            Ok(Reference::Symbolic(_)) => return Err("unexpected symbolic bundle ref".into()),
            Err(puregit::Error::NotFound(_)) => Expected::Missing,
            Err(e) => return Err(e.into()),
        };
        edits.push(RefEdit {
            name,
            expected,
            change: RefChange::Set(Reference::Direct(r.id)),
        });
    }
    if filter.is_active() {
        header.install_filtered(repo, reader, filter)?;
    } else {
        header.install(repo, reader)?;
    }
    if !edits.is_empty() {
        repo.refs().prepare(&edits)?.commit()?;
    }
    Ok(())
}

// One budget for the entire tree of lists, including retries. Defer
// incremental bundles by their prerequisites across list boundaries.
struct Loader<'a> {
    repo: &'a Repository,
    cfg: &'a Config,
    filter: ObjectFilter,
    active: BTreeSet<String>,
    deferred: Vec<(Vec<ObjectId>, String)>,
    requests: usize,
    list_bytes: usize,
    installed: bool,
}

impl Loader<'_> {
    fn visit(&mut self, uri: &str, depth: usize) -> CmdResult {
        if depth > 8 || self.requests >= 512 || !self.active.insert(uri.into()) {
            return Err("excessive or recursive bundle requests".into());
        }
        self.requests += 1;
        let result = self.read(uri, depth);
        self.active.remove(uri);
        result
    }

    fn read(&mut self, uri: &str, depth: usize) -> CmdResult {
        let mut input = open(self.repo, self.cfg, uri)?;
        let mut prefix = [0u8; 16];
        input.read_exact(&mut prefix)?;
        let mut root: Input = BufReader::new(Box::new(std::io::Cursor::new(prefix).chain(input)));
        if matches!(&prefix, b"# v2 git bundle\n" | b"# v3 git bundle\n") {
            let header = Header::read(&mut root)?;
            if header.algo != self.repo.algo() || !self.matches(header.filter.as_deref()) {
                return Err("incompatible bundle".into());
            }
            let missing = header.missing(self.repo)?;
            if !missing.is_empty() {
                if missing.len() <= 4096
                    && self.deferred.iter().map(|(v, _)| v.len()).sum::<usize>() + missing.len()
                        <= 16384
                {
                    self.deferred.push((missing, uri.to_owned()));
                }
                return Err("bundle prerequisites unavailable".into());
            }
            install(self.repo, &header, root, self.filter)?;
            self.installed = true;
            return Ok(());
        }
        let mut text = String::new();
        root.take(1_048_577).read_to_string(&mut text)?;
        self.list_bytes += text.len();
        if text.len() > 1_048_576 || self.list_bytes > 8 * 1_048_576 {
            return Err("bundle list too large".into());
        }
        self.list(uri, depth, &Config::parse(&text)?)
    }

    fn matches(&self, spec: Option<&str>) -> bool {
        spec.is_some() == self.filter.is_active() && from_spec(spec) == self.filter
    }

    fn list(&mut self, uri: &str, depth: usize, list: &Config) -> CmdResult {
        let value = |key| list.get("bundle", None, key);
        let any = match (value("version"), value("mode")) {
            (Some("1"), Some("all")) => false,
            (Some("1"), Some("any")) => true,
            _ => return Err("invalid bundle list".into()),
        };
        let ids = list.subsections("bundle");
        if ids.len() > 256 {
            return Err("too many bundles".into());
        }
        let mut pending: Vec<_> = ids
            .into_iter()
            .filter_map(|id| {
                let value = |key| list.get("bundle", Some(id), key);
                if value("filter").is_some() && !self.matches(value("filter")) {
                    return None;
                }
                let token = value("creationtoken")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or_default();
                let url = resolve(uri, value("uri")?)?;
                Some((token, url))
            })
            .collect();
        if !any {
            pending.sort_by_key(|entry| entry.0)
        }
        let mark = self.deferred.len();
        let mut success = false;
        for (_, url) in pending {
            if self.visit(&url, depth + 1).is_ok() {
                if any {
                    self.deferred.truncate(mark);
                    return Ok(());
                }
                success = true;
            }
        }
        if success {
            Ok(())
        } else {
            Err("no usable bundle".into())
        }
    }

    fn finish(mut self) -> CmdResult {
        // Reopen only the bundles whose prerequisites are now present.
        // Recheck the header before installing in case the file changed.
        while self.requests < 512 {
            let mut ready = Vec::new();
            self.deferred.retain(|(missing, url)| {
                if missing.iter().all(|id| self.repo.objects().contains(id)) {
                    ready.push(url.clone());
                    false
                } else {
                    true
                }
            });
            if ready.is_empty() {
                break;
            }
            for url in ready {
                let _ = self.visit(&url, 0);
            }
        }
        if self.installed {
            Ok(())
        } else {
            Err("no usable bundle".into())
        }
    }
}

pub(super) fn load(
    repo: &Repository,
    cfg: &Config,
    uri: &str,
    filter: Option<&str>,
    advertised: Option<&Config>,
) -> CmdResult {
    let mut loader = Loader {
        repo,
        cfg,
        filter: from_spec(filter),
        active: BTreeSet::new(),
        deferred: Vec::new(),
        requests: 0,
        list_bytes: 0,
        installed: false,
    };
    if let Some(list) = advertised {
        if !web(uri) {
            return Err("expected HTTP origin for advertised bundles".into());
        }
        let base = format!("{}/", uri.trim_end_matches('/'));
        loader.list(&base, 0, list)?;
    } else {
        loader.visit(uri, 0)?;
    }
    loader.finish()
}
