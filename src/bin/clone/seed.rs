//! Populate refs/bundles before negotiating with the authoritative remote.
use super::*;
use puregit::bundle::Header;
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

fn install(repo: &Repository, header: &Header, reader: Input) -> CmdResult {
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
    header.install(repo, reader)?;
    if !edits.is_empty() {
        repo.refs().prepare(&edits)?.commit()?;
    }
    Ok(())
}

pub(super) fn load(repo: &Repository, cfg: &Config, uri: &str) -> CmdResult {
    let mut input = open(repo, cfg, uri)?;
    let mut prefix = [0u8; 16];
    input.read_exact(&mut prefix)?;
    let mut root: Input = BufReader::new(Box::new(std::io::Cursor::new(prefix).chain(input)));
    if matches!(&prefix, b"# v2 git bundle\n" | b"# v3 git bundle\n") {
        let header = Header::read(&mut root)?;
        return install(repo, &header, root);
    }
    let mut text = String::new();
    root.take(1_048_577).read_to_string(&mut text)?;
    if text.len() > 1_048_576 {
        return Err("bundle list too large".into());
    }
    let list = Config::parse(&text)?;
    let value = |key| list.get("bundle", None, key);
    let any = match (value("version"), value("mode")) {
        (Some("1"), Some("all")) => false,
        (Some("1"), Some("any")) => true,
        _ => return Err("invalid bundle list".into()),
    };
    let mut pending: Vec<_> = list
        .subsections("bundle")
        .into_iter()
        .filter_map(|id| {
            let token = list
                .get("bundle", Some(id), "creationtoken")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or_default();
            let url = resolve(uri, list.get("bundle", Some(id), "uri")?)?;
            Some((token, url))
        })
        .collect();
    if pending.len() > 256 {
        return Err("too many bundles".into());
    }
    if !any {
        pending.sort_by_key(|entry| entry.0)
    }
    let mut installed = false;
    // A list can give an incremental bundle before its base. Re-open its
    // header once prerequisites become available, keeping no bodies in RAM.
    let mut deferred = Vec::new();
    let mut attempts = 0;
    loop {
        for (_, url) in pending.drain(..) {
            attempts += 1;
            if attempts > 512 {
                return Err("too many bundle requests".into());
            }
            let Ok(mut reader) = open(repo, cfg, &url) else {
                continue;
            };
            let Ok(header) = Header::read(&mut reader) else {
                continue;
            };
            if header.algo != repo.algo() || header.filter.is_some() {
                continue;
            }
            let missing = header.missing(repo)?;
            if !missing.is_empty() {
                if missing.len() <= 4096 {
                    deferred.push((missing, url));
                }
                continue;
            }
            if install(repo, &header, reader).is_ok() {
                installed = true;
                if any {
                    return Ok(());
                }
            }
        }
        deferred.retain(|(missing, url)| {
            if missing.iter().all(|id| repo.objects().contains(id)) {
                pending.push((0, url.clone()));
                false
            } else {
                true
            }
        });
        if pending.is_empty() {
            break;
        }
    }
    if !installed {
        return Err("no usable bundle".into());
    }
    Ok(())
}
