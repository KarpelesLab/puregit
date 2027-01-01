//! OpenSSH allowed signers for ordinary public keys in the git namespace.
use super::{GIT_NAMESPACE, SshSigner};
use crate::ssh_patterns::patterns;
use crate::tz::{Zone, days_from_civil};

impl SshSigner {
    /// Check this verified signer against the text of an OpenSSH allowed
    /// signers file for `principal` at the supplied Unix timestamp.
    ///
    /// Supports plain keys, principal and namespace pattern lists, and
    /// `valid-after` / `valid-before` dates. Dates without a UTC suffix use
    /// the local zone. Unknown options, certificates and CA entries never
    /// authorize a key. Callers are responsible for any revocation policy.
    /// Use the result of [`super::verify_ssh`] and the signed object's time.
    pub fn is_allowed(&self, allowed: &str, principal: &str, timestamp: i64) -> bool {
        if principal.is_empty() || principal.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
            return false;
        }
        let line = self.openssh_line();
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
                && options.is_none_or(|s| options_allow(s, timestamp) == Some(true))
        })
    }
}

fn options_allow(mut input: &str, timestamp: i64) -> Option<bool> {
    let (mut after, mut before, mut namespaces) = (None, None, None);
    loop {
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
        after.is_none_or(|a| timestamp >= a)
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
