//! Canonical names and email addresses from Git mailmap rules.
//!
//! Keys are ASCII case-insensitive. A rule with a name and address on
//! the right applies only to that person, even if an address is shared.
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

#[derive(Clone, Debug, Default)]
struct Replacement {
    name: Option<Vec<u8>>,
    email: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default)]
struct Address {
    fallback: Replacement,
    names: BTreeMap<Vec<u8>, Replacement>,
}

/// A set of mailmap entries. Extend it in source order to apply overrides.
#[derive(Clone, Debug, Default)]
pub struct Mailmap {
    entries: BTreeMap<Vec<u8>, Address>,
}

/// Parse one `Name <email>` prefix, returning the remaining bytes as well.
fn identity(input: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let lt = input.iter().position(|&b| b == b'<')?;
    let rest = &input[lt + 1..];
    let gt = rest.iter().position(|&b| b == b'>')?;
    Some((input[..lt].trim_ascii(), &rest[..gt], &rest[gt + 1..]))
}

impl Mailmap {
    /// Add rules from a worktree file, a configured file or a blob. Ignore
    /// comments, blanks and unparseable lines as Git does.
    pub fn extend(&mut self, bytes: &[u8]) {
        for line in bytes.split(|&b| b == b'\n') {
            let line = line.trim_ascii();
            if line.starts_with(b"#") {
                continue;
            }
            let Some((proper_name, proper_email, rest)) = identity(line) else {
                continue;
            };
            let alias = identity(rest);
            let (name, email) =
                alias.map_or((&[][..], proper_email), |(name, email, _)| (name, email));
            if email.is_empty() {
                continue;
            }
            let address = self.entries.entry(email.to_ascii_lowercase()).or_default();
            let value = if name.is_empty() {
                &mut address.fallback
            } else {
                address.names.entry(name.to_ascii_lowercase()).or_default()
            };
            if !proper_name.is_empty() {
                value.name = Some(proper_name.to_vec());
            }
            if alias.is_some() && !proper_email.is_empty() {
                value.email = Some(proper_email.to_vec());
            }
        }
    }

    /// Resolve a signature without changing its recorded bytes. Unmapped
    /// fields borrow the caller's input.
    pub fn resolve<'a>(&'a self, name: &'a [u8], email: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        if self.entries.is_empty() {
            return (name, email);
        }
        let Some(address) = self.entries.get(&email.to_ascii_lowercase()) else {
            return (name, email);
        };
        let rule = if address.names.is_empty() {
            &address.fallback
        } else {
            address
                .names
                .get(&name.to_ascii_lowercase())
                .unwrap_or(&address.fallback)
        };
        (
            rule.name.as_deref().unwrap_or(name),
            rule.email.as_deref().unwrap_or(email),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn precedence_and_partial_rules() {
        let mut m = Mailmap::default();
        m.extend(b"# skip <me>\nProper <proper> <old>\nOnly <alias>\n<a@b> <legacy>\n");
        m.extend(b"Person <new> Someone <old>\ninvalid\n");
        assert_eq!(m.resolve(b"someone", b"OLD"), (&b"Person"[..], &b"new"[..]));
        assert_eq!(m.resolve(b"x", b"Old"), (&b"Proper"[..], &b"proper"[..]));
        assert_eq!(m.resolve(b"x", b"alias"), (&b"Only"[..], &b"alias"[..]));
        assert_eq!(m.resolve(b"x", b"legacy"), (&b"x"[..], &b"a@b"[..]));
        assert_eq!(m.resolve(b"x", b"me"), (&b"x"[..], &b"me"[..]));
    }
}
