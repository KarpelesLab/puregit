//! CLI signing is opt-in. Use the user's configured signing program for
//! private key operations and for trust policy, including SSH revocations.
use super::*;
use external::Scratch;
use puregit::config::Config;
use std::ffi::OsString;

#[derive(Default)]
pub(super) enum Request {
    #[default]
    Configured,
    Off,
    Sign(String),
}

impl Request {
    pub fn key(self, cfg: &Config, section: &str) -> Result<Option<String>, Fail> {
        let key = match self {
            Self::Off => return Ok(None),
            Self::Configured => {
                let Some(value) = cfg.get(section, None, "gpgSign") else {
                    return Ok(None);
                };
                if !status_bool(value).ok_or_else(|| {
                    format!("bad boolean config value '{value}' for '{section}.gpgsign'")
                })? {
                    return Ok(None);
                }
                String::new()
            }
            Self::Sign(key) => key,
        };
        Ok(Some(if key.is_empty() {
            cfg.get("user", None, "signingKey").unwrap_or("").into()
        } else {
            key
        }))
    }
}

fn file(value: &str) -> Result<OsString, Fail> {
    if let Some(rest) = value.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or("cannot find home directory")?;
        Ok(PathBuf::from(home).join(rest).into())
    } else {
        Ok(value.into())
    }
}

fn program<'a>(cfg: &'a Config, format: &str) -> Result<&'a str, Fail> {
    let default = match format {
        "ssh" => "ssh-keygen",
        "openpgp" => cfg.get("gpg", None, "program").unwrap_or("gpg"),
        "x509" => "gpgsm",
        _ => return Err(format!("unsupported value for gpg.format: {format}").into()),
    };
    Ok(cfg.get("gpg", Some(format), "program").unwrap_or(default))
}

fn ssh_key(repo: &Repository, cfg: &Config, key: &str) -> Result<String, Fail> {
    if !key.is_empty() {
        return Ok(key.to_owned());
    }
    let command = cfg
        .get("gpg", Some("ssh"), "defaultKeyCommand")
        .ok_or("either user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured")?;
    let words = editor::words(command)?;
    let (name, args) = words
        .split_first()
        .ok_or("empty default signing key command")?;
    let args: Vec<_> = args.iter().map(OsString::from).collect();
    let (ok, out) = external::run(repo, name, &args, &[])?;
    let out = String::from_utf8(out).map_err(|_| "invalid default signing key")?;
    out.lines()
        .next()
        .filter(|k| ok && (k.starts_with("key::") || k.starts_with("ssh-")))
        .map(str::to_owned)
        .ok_or_else(|| "invalid default signing key".into())
}

/// Git puts a key fingerprint in SSH push certificates. Resolve a default
/// key only once so the pusher field names the key that signs the request.
pub(super) fn push_identity(
    repo: &Repository,
    cfg: &Config,
    who: &Signature,
) -> Result<(String, String), Fail> {
    let mut key = cfg.get("user", None, "signingKey").unwrap_or("").to_owned();
    let id = if cfg.get("gpg", None, "format") == Some("ssh") {
        key = ssh_key(repo, cfg, &key)?;
        let temp;
        let path = if let Some(public) = key
            .strip_prefix("key::")
            .or_else(|| key.starts_with("ssh-").then_some(key.as_str()))
        {
            temp = Scratch::new(repo, public.as_bytes())?;
            temp.path.clone().into()
        } else {
            file(&key)?
        };
        let args = ["-l".into(), "-E".into(), "sha256".into(), "-f".into(), path];
        let (ok, out) = external::run(repo, program(cfg, "ssh")?, &args, &[])?;
        let out = String::from_utf8(out).map_err(|_| "invalid SSH key fingerprint")?;
        out.split_whitespace()
            .nth(1)
            .filter(|s| ok && s.starts_with("SHA256:"))
            .ok_or("cannot read SSH key fingerprint")?
            .to_owned()
    } else if key.is_empty() {
        format!("{} <{}>", lossy(&who.name), lossy(&who.email))
    } else {
        key.clone()
    };
    Ok((key, format!("{id} {} {}", who.time, lossy(&who.tz))))
}

pub(super) fn sign(
    repo: &Repository,
    cfg: &Config,
    key: &str,
    signer: &Signature,
    payload: &[u8],
) -> Result<Vec<u8>, Fail> {
    let format = cfg.get("gpg", None, "format").unwrap_or("openpgp");
    let exe = program(cfg, format)?;
    let temp;
    let args: Vec<OsString> = if format == "ssh" {
        let key = ssh_key(repo, cfg, key)?;
        let mut args: Vec<OsString> = ["-Y", "sign", "-n", "git"].map(Into::into).into();
        let path = if let Some(public) = key
            .strip_prefix("key::")
            .or_else(|| key.starts_with("ssh-").then_some(key.as_str()))
        {
            temp = Scratch::new(repo, public.as_bytes())?;
            args.push("-U".into());
            temp.path.clone().into()
        } else {
            file(&key)?
        };
        args.extend(["-f".into(), path]);
        args
    } else {
        let key = if key.is_empty() {
            format!("{} <{}>", lossy(&signer.name), lossy(&signer.email))
        } else {
            key.to_owned()
        };
        vec![
            "--armor".into(),
            "--detach-sign".into(),
            "--local-user".into(),
            key.into(),
        ]
    };
    let (ok, out) = external::run(repo, exe, &args, payload)?;
    let label = match format {
        "ssh" => "SSH SIGNATURE",
        "x509" => "SIGNED MESSAGE",
        _ => "PGP SIGNATURE",
    };
    if !ok
        || !out.starts_with(format!("-----BEGIN {label}-----").as_bytes())
        || !out
            .trim_ascii_end()
            .ends_with(format!("-----END {label}-----").as_bytes())
        || out.contains(&0)
    {
        return Err(format!("{exe} failed to sign the data").into());
    }
    Ok(out)
}

pub(super) struct Verified {
    pub signer: String,
    pub key: String,
}

fn verify_ssh(
    repo: &Repository,
    cfg: &Config,
    payload: &[u8],
    signature: &Scratch,
    time: i64,
) -> Result<Option<Verified>, Fail> {
    let Some(allowed) = cfg.get("gpg", Some("ssh"), "allowedSignersFile") else {
        eprintln!(
            "error: gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification"
        );
        return Ok(None);
    };
    let exe = program(cfg, "ssh")?;
    let (y, mo, d, h, m, s, _) = local_fields(time, b"+0000");
    let time = format!("verify-time={y:04}{mo:02}{d:02}{h:02}{m:02}{s:02}Z");
    let mut args: Vec<OsString> = vec![
        "-Y".into(),
        "find-principals".into(),
        "-f".into(),
        file(allowed)?,
        "-s".into(),
        signature.path.clone().into(),
        "-O".into(),
        time.into(),
    ];
    let (found, names) = external::run(repo, exe, &args, &[])?;
    let principals = std::str::from_utf8(&names).map_err(|_| "invalid SSH principal")?;
    if !found || principals.trim().is_empty() {
        eprintln!("No principal matched.");
        return Ok(None);
    }
    args[1] = "verify".into();
    args.extend(["-n".into(), "git".into()]);
    if let Some(revoked) = cfg.get("gpg", Some("ssh"), "revocationFile") {
        args.extend(["-r".into(), file(revoked)?]);
    }
    args.push("-I".into());
    for name in principals.lines().filter(|s| !s.is_empty()) {
        args.push(name.into());
        let (ok, result) = external::run(repo, exe, &args, payload)?;
        std::io::stderr().write_all(&result)?;
        if ok {
            let key = String::from_utf8_lossy(&result)
                .split_whitespace()
                .rev()
                .find(|word| word.starts_with("SHA256:"))
                .unwrap_or_default()
                .to_owned();
            return Ok(Some(Verified {
                signer: name.into(),
                key,
            }));
        }
        args.pop();
    }
    Ok(None)
}

pub(super) fn verify_signature(
    repo: &Repository,
    cfg: &Config,
    payload: &[u8],
    armor: &[u8],
    time: i64,
    raw: bool,
) -> Result<Option<Verified>, Fail> {
    // Several verifiers accept trailing garbage after the armor. A tag
    // signature must cover everything preceding it and end the object.
    let Some(label) = armor
        .split(|&b| b == b'\n')
        .next()
        .and_then(|line| line.strip_prefix(b"-----BEGIN "))
    else {
        return Ok(None);
    };
    let mut end = b"-----END ".to_vec();
    end.extend_from_slice(label.trim_ascii_end());
    if !armor.trim_ascii_end().ends_with(&end)
        || armor
            .split(|&b| b == b'\n')
            .skip(1)
            .any(|line| line.starts_with(b"-----BEGIN "))
    {
        return Ok(None);
    }
    let signature = Scratch::new(repo, armor)?;
    if armor.starts_with(b"-----BEGIN SSH SIGNATURE-----") {
        return verify_ssh(repo, cfg, payload, &signature, time);
    }
    let format = if armor.starts_with(b"-----BEGIN PGP SIGNATURE-----") {
        "openpgp"
    } else if armor.starts_with(b"-----BEGIN SIGNED MESSAGE-----") {
        "x509"
    } else {
        return Ok(None);
    };
    let exe = program(cfg, format)?;
    let args = [
        "--status-fd=1".into(),
        "--verify".into(),
        signature.path.clone().into(),
        "-".into(),
    ];
    let (ok, out) = external::capture(repo, exe, &args, payload, raw)?;
    if raw {
        std::io::stderr().write_all(&out)?;
    }
    let mut identity = None;
    let mut good = 0;
    let mut valid = false;
    let mut trust = "undefined";
    for line in out
        .split(|&b| b == b'\n')
        .filter_map(|line| line.strip_prefix(b"[GNUPG:] "))
    {
        match line.split(|&b| b == b' ').next().unwrap_or_default() {
            b"GOODSIG" => {
                good += 1;
                let details = String::from_utf8_lossy(line);
                let mut fields = details.splitn(3, ' ').skip(1);
                identity = Some(Verified {
                    key: fields.next().unwrap_or_default().into(),
                    signer: fields.next().unwrap_or_default().into(),
                });
            }
            b"VALIDSIG" => valid = true,
            b"BADSIG" | b"ERRSIG" | b"REVKEYSIG" | b"EXPSIG" | b"EXPKEYSIG" => return Ok(None),
            b"TRUST_NEVER" => trust = "never",
            b"TRUST_MARGINAL" => trust = "marginal",
            b"TRUST_FULLY" => trust = "fully",
            b"TRUST_ULTIMATE" => trust = "ultimate",
            _ => {}
        }
    }
    let levels = ["undefined", "never", "marginal", "fully", "ultimate"];
    let min = cfg.get("gpg", None, "minTrustLevel").unwrap_or("undefined");
    let threshold = levels
        .iter()
        .position(|level| level.eq_ignore_ascii_case(min))
        .ok_or("invalid gpg.minTrustLevel")?;
    Ok(identity.filter(|_| ok && good == 1 && valid && levels[threshold..].contains(&trust)))
}

pub(super) fn verify(command: &str, args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let cfg = repo.effective_config()?;
    let kind = if command == "verify-commit" {
        ObjectType::Commit
    } else {
        ObjectType::Tag
    };
    let mut verbose = command == "tag";
    let mut raw = false;
    let mut names = Vec::new();
    let mut options = true;
    for arg in args {
        match arg.as_str() {
            "--" if options => options = false,
            "--verbose" | "-v" if options => verbose = true,
            "--raw" if options => raw = true,
            s if options && s.starts_with('-') => {
                return Err(unknown_option(command, s, "[-v] [--raw] <object>..."));
            }
            _ => names.push(arg),
        }
    }
    if names.is_empty() {
        return Err(usage(command, "[-v] [--raw] <object>..."));
    }
    let mut failed = false;
    for name in names {
        let spec = if command == "tag" {
            format!("refs/tags/{name}")
        } else {
            name.clone()
        };
        let Ok(id) = resolve_object(&repo, &spec) else {
            eprintln!("error: {} '{name}' not found.", kind.as_str());
            failed = true;
            continue;
        };
        let (actual, bytes) = read_raw(&repo, &id)?;
        if actual != kind {
            eprintln!(
                "error: {name}: cannot verify a non-{} object of type {}.",
                kind.as_str(),
                actual.as_str()
            );
            failed = true;
            continue;
        }
        let (payload, armor, time) = if kind == ObjectType::Commit {
            let Some((payload, armor)) = Commit::signature_from_raw(repo.algo(), &bytes) else {
                failed = true;
                continue;
            };
            let time = Commit::parse(repo.algo(), &bytes)?.committer.time;
            (payload, armor, time)
        } else {
            let tag = Tag::parse(repo.algo(), &bytes)?;
            let Some(armor) = tag.signature() else {
                if verbose {
                    emit(&bytes);
                }
                eprintln!("error: no signature found");
                failed = true;
                continue;
            };
            let time = tag.tagger.map_or(0, |t| t.time);
            (bytes[..bytes.len() - armor.len()].to_vec(), armor, time)
        };
        if verbose {
            emit(&payload);
        }
        if verify_signature(&repo, &cfg, &payload, &armor, time, raw)?.is_none() {
            failed = true;
        }
    }
    if failed {
        Err(Fail::Code(1, String::new()))
    } else {
        Ok(())
    }
}
