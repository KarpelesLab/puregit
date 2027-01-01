//! Shared transport and ref advertisement handling.
use super::*;
use puregit::config::Config;
use puregit::protocol::RefAdvertisement;
use puregit::transport::{Service, Transport};

pub(super) fn connect<T>(
    url: &str,
    algo: HashAlgo,
    cfg: &Config,
    remote: &str,
    run: impl FnOnce(&mut dyn Transport, Option<&Repository>) -> Result<T, Fail>,
) -> Result<T, Fail> {
    if let Some(path) = clone::local_clone_source(url) {
        let location = Location::at(&path)?.ok_or("not a repository")?;
        check_owner(&location, location.git_dir())?;
        let source = hooks::receiving(Repository::open_at(location)?);
        return run(
            &mut puregit::client::LocalTransport::new(&source),
            Some(&source),
        );
    }
    if !url.contains("://") && Path::new(url).is_file() {
        let file = bundle::input(Path::new(url))?;
        return run(&mut puregit::bundle::BundleTransport::new(file)?, None);
    }
    let _ = (algo, cfg, remote);
    if url.starts_with("git://") {
        return run(
            &mut puregit::transport::git::GitTransport::from_url(url, algo)?,
            None,
        );
    }
    if url.starts_with("https://") || url.starts_with("http://") {
        #[cfg(feature = "http")]
        {
            let transport = puregit::transport::http::HttpTransport::new(url.to_owned(), algo)
                .with_config(cfg, Some(remote))?;
            let mut transport = credential::http(transport, url, cfg)?;
            return run(&mut transport, None);
        }
        #[cfg(not(feature = "http"))]
        return Err("this build lacks the http feature".into());
    }
    if url.starts_with("ssh://") || (!url.contains("://") && clone::is_scp_like(url)) {
        #[cfg(feature = "ssh")]
        {
            let mut transport = puregit::transport::ssh::SshTransport::from_url(url, algo)?;
            if let Ok(password) = std::env::var("GIT_SSH_PASSWORD") {
                transport = transport.with_password(password);
            } else if let Ok(key) = std::env::var("GIT_SSH_KEY") {
                transport = transport.with_key(key, std::env::var("GIT_SSH_KEY_PASSPHRASE").ok());
            }
            return run(&mut transport, None);
        }
        #[cfg(not(feature = "ssh"))]
        return Err("this build lacks the ssh feature".into());
    }
    Err(format!("'{url}' does not appear to be a git repository").into())
}

pub(super) fn advertisement(
    url: &str,
    algo: HashAlgo,
    cfg: &Config,
    remote: &str,
) -> Result<RefAdvertisement, Fail> {
    connect(url, algo, cfg, remote, |transport, _| {
        Ok(transport.discover(Service::UploadPack)?)
    })
}

pub(super) fn default_remote(repo: &Repository, cfg: &Config) -> String {
    if let Some(branch) = head_branch(repo)
        && let Some(short) = branch.strip_prefix("refs/heads/")
        && let Some(remote) = cfg.get("branch", Some(short), "remote")
    {
        return remote.into();
    }
    match cfg.subsections("remote").as_slice() {
        [only] => (*only).into(),
        _ => "origin".into(),
    }
}

pub(super) fn urls(cfg: &Config, name: &str, push: bool) -> Vec<String> {
    let mut urls = if push {
        cfg.get_all("remote", Some(name), "pushurl")
    } else {
        Vec::new()
    };
    let implicit = urls.is_empty();
    if implicit {
        urls = cfg.get_all("remote", Some(name), "url");
    }
    urls.into_iter()
        .map(|url| puregit::remote::rewrite_url(cfg, url, push && implicit))
        .collect()
}

pub(super) fn url(cfg: &Config, name: &str, push: bool) -> String {
    urls(cfg, name, push)
        .into_iter()
        .next()
        .unwrap_or_else(|| puregit::remote::rewrite_url(cfg, name, push))
}

/// Strip URL user information from progress, failures and FETCH_HEAD.
pub(super) fn display_url(url: &str) -> String {
    let url = url.replace('\n', "\\n").replace('\r', "\\r");
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split('/').next().unwrap_or(rest);
        if let Some(at) = authority.rfind('@') {
            return format!("{scheme}://{}", &rest[at + 1..]);
        }
    }
    url
}

pub(super) fn abbreviation(cfg: &Config, algo: HashAlgo) -> usize {
    match cfg.get("core", None, "abbrev") {
        Some("no") | Some("false") => algo.raw_len() * 2,
        Some(v) => v.parse::<usize>().unwrap_or(7).clamp(4, algo.raw_len() * 2),
        _ => 7,
    }
}

pub(super) fn ls_remote(args: &[String]) -> CmdResult {
    const SYN: &str = "[--heads] [--tags] [--refs] [--symref] [<repository> [<patterns>...]]";
    let (mut heads, mut tags, mut refs_only, mut symref, mut exit_code, mut get_url) =
        (false, false, false, false, false, false);
    let mut quiet = false;
    let mut positional = Vec::new();
    let mut after = false;
    for arg in args {
        match arg.as_str() {
            _ if after => positional.push(arg),
            "--" => after = true,
            "--heads" | "--branches" | "-h" | "-b" => heads = true,
            "--tags" | "-t" => tags = true,
            "--refs" => refs_only = true,
            "--symref" => symref = true,
            "--exit-code" => exit_code = true,
            "--get-url" => get_url = true,
            "--quiet" | "-q" => quiet = true,
            s if s.starts_with('-') => return Err(unknown_option("ls-remote", s, SYN)),
            _ => positional.push(arg),
        }
    }
    let repo =
        if Location::from_environment(&std::env::current_dir()?, &Environment::from_process())?
            .is_some()
        {
            Some(open_here()?)
        } else {
            None
        };
    let cfg = match &repo {
        Some(repo) => repo.effective_config()?,
        None => Config::of_user()?,
    };
    let name = positional
        .first()
        .map(|p| (*p).clone())
        .or_else(|| repo.as_ref().map(|r| default_remote(r, &cfg)))
        .ok_or("No remote configured to list refs from.")?;
    let url = url(&cfg, &name, false);
    if get_url {
        println!("{url}");
        return Ok(());
    }
    let patterns: Vec<_> = positional.iter().skip(1).collect();
    let matches = |name: &str| {
        patterns.is_empty()
            || patterns.iter().any(|p| {
                std::iter::once(name)
                    .chain(name.match_indices('/').map(|(i, _)| &name[i + 1..]))
                    .any(|tail| puregit::ignore::glob_seg(p.as_bytes(), tail.as_bytes(), false))
            })
    };
    connect(
        &url,
        repo.as_ref().map_or(HashAlgo::Sha1, Repository::algo),
        &cfg,
        &name,
        |transport, local| {
            let advert = transport.discover(Service::UploadPack)?;
            if positional.is_empty() && !quiet {
                eprintln!("From {}", display_url(&url));
            }
            let mut found = false;
            for r in advert.refs {
                if r.id.is_zero() || refs_only && !r.name.starts_with("refs/") {
                    continue;
                }
                let tag = r.name.starts_with("refs/tags/");
                if (heads || tags) && !(heads && r.name.starts_with("refs/heads/") || tags && tag) {
                    continue;
                }
                if matches(&r.name) {
                    if symref
                        && r.name == "HEAD"
                        && let Some(dest) = advert
                            .capabilities
                            .get("symref")
                            .and_then(|s| s.strip_prefix("HEAD:"))
                    {
                        println!("ref: {dest}\tHEAD");
                    }
                    println!("{}\t{}", r.id, r.name);
                    found = true;
                }
                if tag
                    && !refs_only
                    && let Some(peeled) = advert
                        .peeled
                        .get(&r.name)
                        .copied()
                        .or_else(|| local.and_then(|src| peel_tags(src, r.id).ok()))
                    && peeled != r.id
                {
                    let name = format!("{}^{{}}", r.name);
                    if matches(&name) {
                        println!("{peeled}\t{name}");
                        found = true;
                    }
                }
            }
            if !found && exit_code {
                return Err(Fail::Code(2, String::new()));
            }
            Ok(())
        },
    )
}

/// A tag outside the explicit refspec, with its final (peeled) target.
pub(super) type TagCandidates = BTreeMap<String, (ObjectId, ObjectId)>;

/// Inspect the objects actually transferred before following tags. Ask for
/// missing tag objects together in a second round only if the server did
/// not include them. Never install a ref based solely on a peeling hint.
pub(super) fn follow_tags(
    repo: &mut Repository,
    url: &str,
    mut tags: TagCandidates,
    cfg: &Config,
    remote: &str,
) -> Result<Vec<puregit::protocol::AdvertisedRef>, Fail> {
    tags.retain(|name, (_, target)| {
        puregit::refs::is_valid_ref_name(name) && repo.objects().contains(target)
    });
    let missing = tags
        .iter()
        .filter(|(_, (id, _))| !repo.objects().contains(id))
        .map(|(name, (id, _))| (name.as_str(), *id))
        .collect::<BTreeMap<_, _>>();
    if !missing.is_empty() {
        connect(url, repo.algo(), cfg, remote, |transport, _| {
            let mut ad = transport.discover(Service::UploadPack)?;
            ad.refs
                .retain(|r| missing.get(r.name.as_str()) == Some(&r.id));
            puregit::client::fetch_advertised(repo, transport, ad, None, None)?;
            Ok(())
        })?;
    }
    let mut refs = Vec::new();
    for (name, (id, target)) in tags {
        if id == target || peel_tags(repo, id).ok() == Some(target) {
            refs.push(puregit::protocol::AdvertisedRef { name, id });
        }
    }
    Ok(refs)
}

/// Only enable network reads after ownership checks. The callback gets an
/// isolated repository view so negotiation cannot trigger another lazy fetch.
pub(super) fn enable_promisors(repo: &mut Repository) -> CmdResult {
    if std::env::var("GIT_NO_LAZY_FETCH").is_ok_and(|s| !is_false(&s)) {
        return Ok(());
    }
    let cfg = repo.effective_config()?;
    let sources: Vec<_> = cfg
        .promisor_remotes()
        .into_iter()
        .filter_map(|name| {
            let url = urls(&cfg, name, false).into_iter().next()?;
            Some((name.to_owned(), url))
        })
        .collect();
    if sources.is_empty() {
        return Ok(());
    }
    repo.set_promisor_handler(Some(std::sync::Arc::new(move |view, wants| {
        for (name, url) in &sources {
            let result = connect(url, view.algo(), &cfg, name, |transport, _| {
                puregit::client::fetch_objects(view, transport, wants)?;
                Ok(())
            });
            if result.is_ok() && wants.iter().all(|id| view.objects().contains(id)) {
                return Ok(());
            }
        }
        Err(puregit::Error::Protocol(format!(
            "could not fetch {} from promisor remote",
            wants[0]
        )))
    })));
    Ok(())
}
