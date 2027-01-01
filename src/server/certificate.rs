//! Issue a per-advertisement challenge. On a stateful connection accept only
//! the last challenge and consume it once. A stateless receiver may opt in
//! to a bounded time window with receive.certNonceSlop.
use super::*;
use crate::error::Error;
use purecrypto::hash::HmacSha256;
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| Error::Protocol("invalid server clock".into()))
}

fn authenticator(repo: &Repository, seed: &str, challenge: &str) -> Result<HmacSha256> {
    let root = crate::discovery::real_path(repo.common_dir())?;
    Ok(HmacSha256::new(seed.as_bytes())
        .chain(root.as_os_str().as_encoded_bytes())
        .chain(b"\0")
        .chain(challenge.as_bytes()))
}

pub(super) fn advertise(repo: &Repository) -> Result<Option<String>> {
    if repo.receive_hooks.is_none() {
        return Ok(None);
    }
    let config = repo.effective_config()?;
    let Some(seed) = config
        .get("receive", None, "certNonceSeed")
        .filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    let mut random = [0; 16];
    toctou::oscall::rand::fill(&mut random).map_err(|e| Error::Io(e.to_string()))?;
    let challenge = format!("{}-{:032x}", now()?, u128::from_ne_bytes(random));
    let mac = authenticator(repo, seed, &challenge)?.finalize();
    let tag = ObjectId::from_bytes(HashAlgo::Sha256, &mac)?;
    let nonce = format!("{challenge}-{tag}");
    *repo
        .push_challenge
        .lock()
        .map_err(|_| Error::Protocol("cannot store push nonce".into()))? = Some(nonce.clone());
    Ok(Some(format!("push-cert={nonce}")))
}

pub(super) fn check(
    repo: &Repository,
    cert: &crate::protocol::PushCertificate,
    options: Option<&[Vec<u8>]>,
) -> Result<()> {
    if cert.options.as_slice() != options.unwrap_or_default() {
        return Err(Error::Protocol("signed push options do not match".into()));
    }
    let invalid = || Error::Protocol("missing, stale or invalid push nonce".into());
    let nonce = cert.nonce.as_deref().ok_or_else(invalid)?;
    let config = repo.effective_config()?;
    let seed = config
        .get("receive", None, "certNonceSeed")
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?;
    let (challenge, value) = nonce.rsplit_once('-').ok_or_else(invalid)?;
    let mac = ObjectId::from_hex(HashAlgo::Sha256, value).map_err(|_| invalid())?;
    if !bool::from(authenticator(repo, seed, challenge)?.verify(mac.as_bytes())) {
        return Err(invalid());
    }
    let mut issued = repo.push_challenge.lock().map_err(|_| invalid())?;
    if let Some(expected) = issued.as_mut() {
        if expected != nonce {
            return Err(invalid());
        }
        expected.clear();
        return Ok(());
    }
    let window = config
        .get("receive", None, "certNonceSlop")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .ok_or_else(invalid)?;
    let time = challenge
        .split_once('-')
        .and_then(|(time, _)| time.parse::<u64>().ok())
        .ok_or_else(invalid)?;
    if now()?.abs_diff(time) > window {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PushCertificate;
    struct Hooks;
    impl ReceiveHooks for Hooks {}

    #[test]
    fn challenges_bind_the_repository_and_options_and_expire_after_use() {
        let root =
            std::env::temp_dir().join(format!("puregit-push-challenge-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let new = |label: &str| {
            let mut repo = Repository::init(root.join(label)).unwrap();
            let mut config = repo.config().unwrap();
            config.set("receive", None, "certNonceSeed", "fixture");
            repo.write_config(&config).unwrap();
            repo.set_receive_hooks(Some(|_| Ok(Box::new(Hooks))));
            repo
        };
        let repo = new("a");
        let other = new("b");
        let challenge = advertise(&repo).unwrap().unwrap();
        let signed = PushCertificate {
            nonce: Some(challenge.strip_prefix("push-cert=").unwrap().into()),
            payload: Vec::new(),
            signature: Vec::new(),
            options: vec![b"first".to_vec()],
        };
        assert!(check(&repo, &signed, None).is_err());
        assert!(check(&repo, &signed, Some(&[b"different".to_vec()])).is_err());
        let opts = Some(signed.options.as_slice());
        check(&repo, &signed, opts).unwrap();
        assert!(check(&repo, &signed, opts).is_err());
        assert_ne!(advertise(&repo).unwrap().unwrap(), challenge);
        assert!(check(&repo, &signed, opts).is_err());

        let reopened = Repository::open(root.join("a")).unwrap();
        assert!(check(&reopened, &signed, opts).is_err());
        for r in [&reopened, &other] {
            let mut config = r.config().unwrap();
            config.set("receive", None, "certNonceSlop", "60");
            r.write_config(&config).unwrap();
        }
        check(&reopened, &signed, opts).unwrap();
        assert!(check(&other, &signed, opts).is_err());
        drop((repo, other, reopened));
        std::fs::remove_dir_all(root).unwrap();
    }
}
