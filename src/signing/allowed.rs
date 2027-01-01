//! OpenSSH allowed signers for keys and user certificates in the git namespace.
use super::{GIT_NAMESPACE, SshSigner};
use crate::ssh_patterns::patterns;
use crate::tz::{Zone, days_from_civil};

/// A parsed OpenSSH key revocation list. Reuse it for all signatures
/// checked against the same revocation file.
#[cfg(feature = "ssh")]
#[derive(Debug)]
pub struct SshRevocationList(puressh::known_hosts::RevokedHostKeys);

#[cfg(feature = "ssh")]
impl SshRevocationList {
    /// Accept a binary KRL or a text file of OpenSSH public keys.
    /// Treat an unreadable or invalid revocation file as a verification error.
    pub fn parse(bytes: &[u8]) -> crate::Result<Self> {
        puressh::known_hosts::RevokedHostKeys::parse(bytes)
            .map(Self)
            .map_err(|_| crate::Error::Protocol("invalid SSH revocation file".into()))
    }

    /// Check a verified key, including the subject, issuer, serial number
    /// and key ID of a certificate. Reject malformed certificates.
    pub fn is_revoked(&self, signer: &SshSigner) -> bool {
        let blob = super::ssh_key_blob(&signer.key_type, &signer.public_key);
        if signer.key_type.ends_with("-cert-v01@openssh.com") {
            return match puressh::cert::Certificate::parse(&blob) {
                Ok(cert) => self.0.is_revoked_cert(&cert),
                Err(_) => true,
            };
        }
        self.0.is_revoked_key(&blob)
    }
}

impl SshSigner {
    /// Apply both the allowed signers and revocation files for a Git signature.
    #[cfg(feature = "ssh")]
    pub fn is_allowed_with_revocations(
        &self,
        allowed: &str,
        principal: &str,
        timestamp: i64,
        revoked: &SshRevocationList,
    ) -> bool {
        !revoked.is_revoked(self) && self.is_allowed(allowed, principal, timestamp)
    }

    /// Check this verified signer against the text of an OpenSSH allowed
    /// signers file for `principal` at the supplied Unix timestamp.
    ///
    /// Supports plain keys, principal and namespace pattern lists, and
    /// `valid-after` / `valid-before` dates. Dates without a UTC suffix use
    /// the local zone. With the `ssh` feature, user certificates require a
    /// trusted `cert-authority`, a valid time window and the named principal.
    /// Use `is_allowed_with_revocations` to enforce a revocation file too.
    /// Use the result of [`super::verify_ssh`] and the signed object's time.
    pub fn is_allowed(&self, allowed: &str, principal: &str, timestamp: i64) -> bool {
        if principal.is_empty() || principal.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
            return false;
        }
        let ca = self.key_type.ends_with("-cert-v01@openssh.com");
        let line = if ca {
            #[cfg(not(feature = "ssh"))]
            return false;
            #[cfg(feature = "ssh")]
            {
                let Ok(cert) = super::ssh::certificate(&self.key_type, &self.public_key) else {
                    return false;
                };
                let Ok(now) = timestamp.try_into() else {
                    return false;
                };
                if !cert.critical_options.is_empty()
                    || cert.check_validity(now).is_err()
                    || cert.check_principal(principal).is_err()
                {
                    return false;
                }
                let mut reader = super::SshReader::new(&cert.signature_key_blob);
                let Ok(kind) = reader.string() else {
                    return false;
                };
                let Ok(kind) = core::str::from_utf8(kind) else {
                    return false;
                };
                format!(
                    "{} {}",
                    kind,
                    super::base64_encode(&cert.signature_key_blob)
                )
            }
        } else {
            self.openssh_line()
        };
        let Some((kind, key)) = line.split_once(' ') else {
            return false;
        };
        allowed.lines().any(|line| {
            let line = line.trim_start();
            if line.starts_with('#') || line.contains('\0') {
                return false;
            }
            let mut fields = line.split_ascii_whitespace();
            let Some(names) = fields.next() else {
                return false;
            };
            if !patterns(names.split(','), principal, false) {
                return false;
            }
            let Some(token) = fields.next() else {
                return false;
            };
            let options = if token == kind {
                None
            } else if fields.next() == Some(kind) {
                Some(token)
            } else {
                return false;
            };
            fields.next() == Some(key)
                && options.map_or(!ca, |s| options_allow(s, timestamp, ca) == Some(true))
        })
    }
}

fn options_allow(mut input: &str, timestamp: i64, ca: bool) -> Option<bool> {
    let mut authority = false;
    let (mut after, mut before, mut namespaces) = (None, None, None);
    loop {
        let (token, tail) = input.split_once(',').unwrap_or((input, ""));
        if token.eq_ignore_ascii_case("cert-authority") {
            if authority {
                return None;
            }
            authority = true;
            if token == input {
                break;
            }
            input = tail;
            continue;
        }
        let (name, rest) = input.split_once("=\"")?;
        let (value, rest) = rest.split_once('"')?;
        match name.to_ascii_lowercase().as_str() {
            "namespaces" if namespaces.is_none() => namespaces = Some(value),
            "valid-after" if after.is_none() => after = Some(parse_date(value)?),
            "valid-before" if before.is_none() => before = Some(parse_date(value)?),
            _ => return None,
        }
        if rest.is_empty() {
            break;
        }
        input = rest.strip_prefix(',')?;
    }
    Some(
        ca == authority
            && after.is_none_or(|a| timestamp >= a)
            && before.is_none_or(|b| timestamp <= b)
            && namespaces.is_none_or(|list| patterns(list.split(','), GIT_NAMESPACE, false)),
    )
}

fn parse_date(text: &str) -> Option<i64> {
    let utc = text.strip_suffix('Z').or_else(|| text.strip_suffix("UTC"));
    let digits = utc.unwrap_or(text);
    if !matches!(digits.len(), 8 | 12 | 14) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = digits[..4].parse::<i64>().ok()?;
    let pair = |i| digits.get(i..i + 2).unwrap_or("00").parse::<i64>().ok();
    let (month, day, hour, minute, second) = (pair(4)?, pair(6)?, pair(8)?, pair(10)?, pair(12)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days >= days_from_civil(year + month / 12, month % 12 + 1, 1) {
        return None;
    }
    let time = days * 86400 + hour * 3600 + minute * 60 + second;
    Some(if utc.is_some() {
        time
    } else {
        Zone::local().moment(time)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_namespace_and_time_constraints() {
        let signer = SshSigner {
            key_type: "ssh-ed25519".into(),
            public_key: vec![5; 32],
        };
        let key = signer.openssh_line();
        let allowed = format!(
            "# ignored\nother {key}\n*@example.org,!bad@* namespaces=\"file,g?t\",valid-after=\"20240101Z\",valid-before=\"20240101000100UTC\" {key} some comment\r\n"
        );
        let start = 1_704_067_200;
        assert!(signer.is_allowed(&allowed, "a@example.org", start));
        assert!(signer.is_allowed(&allowed, "a@example.org", start + 60));
        assert!(!signer.is_allowed(&allowed, "a@example.org", start - 1));
        assert!(!signer.is_allowed(&allowed, "a@example.org", start + 61));
        assert!(!signer.is_allowed(&allowed, "bad@example.org", start));
        assert!(!signer.is_allowed(&allowed, "a@example.com", start));
        assert!(signer.is_allowed(&allowed, "other", start));
        for option in [
            "cert-authority",
            "unknown=\"git\"",
            "namespaces=\"*,!git\"",
            "namespaces=\"file\"",
            "namespaces=\"git\",namespaces=\"git\"",
            "valid-before=\"20240230Z\"",
            "valid-after=\"20230229Z\"",
            "valid-before=\"20240101Z\",",
            "valid-after=\"202401010060Z\"",
        ] {
            assert!(
                !signer.is_allowed(&format!("* {option} {key}"), "test", start),
                "{option}"
            );
        }
        assert_eq!(parse_date("20240229Z"), Some(start + 59 * 86400));
    }
}
