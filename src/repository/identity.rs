//! Who makes a commit, tag or reflog entry, and when.
//!
//! The name and the address are looked for, each on its own, where git looks
//! (`git-commit(1)`, "COMMIT INFORMATION"), and the first one found counts:
//!
//! 1. `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL` or `GIT_COMMITTER_NAME`,
//!    `GIT_COMMITTER_EMAIL`, whichever the [`Role`];
//! 2. the settings `author.name`, `author.email` or `committer.name`,
//!    `committer.email`;
//! 3. the settings `user.name` and `user.email`;
//! 4. unless `user.useConfigOnly` forbids guessing: the variable `EMAIL` for
//!    the address, and else the user account and the name of the host.
//!
//! An address made up from a host name without a domain is no good. That, or
//! having no name, makes [`Repository::identity`] fail with an
//! [`IdentityError`]: a commit is not to be signed by "nobody". Reflog entries
//! are, if need be ([`Repository::reflog_identity`]).
//!
//! The host's domain is taken from `/etc/hosts`; git asks the name servers,
//! too. Where there is no such information without calling the C library (the
//! host name on macOS, the full name of a Windows user), it counts as unknown.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::config::Config;
use crate::error::Error;
use crate::object::Signature;
use crate::repository::Repository;
use crate::tz::{self, Zone};

/// Which part an identity plays: see [`Repository::identity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Role {
    /// Who wrote the change.
    Author,
    /// Who records it. Tags and reflog entries are signed by this one, too.
    Committer,
}

/// An identity, with the time it is used at.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Identity {
    /// What is to be recorded.
    pub signature: Signature,
    /// Whether the user has set the address (on Windows: and the name),
    /// rather than it being derived from the account and host.
    pub explicit: bool,
}

/// Why there is no usable identity. Displays as git's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityError {
    message: String,
    /// Whose identity the user should set, if that would help.
    unknown: Option<Role>,
}

impl IdentityError {
    /// git's explanation of how to set an identity, to be shown before the
    /// message, if that is what it takes. Ends in an empty line.
    pub fn advice(&self) -> Option<String> {
        let who = match self.unknown? {
            Role::Author => "Author",
            Role::Committer => "Committer",
        };
        Some(alloc::format!(
            "{who} identity unknown\n\
             \n\
             *** Please tell me who you are.\n\
             \n\
             Run\n\
             \n  \
               git config --global user.email \"you@example.com\"\n  \
               git config --global user.name \"Your Name\"\n\
             \n\
             to set your account's default identity.\n\
             Omit --global to set the identity only in this repository.\n\n"
        ))
    }
}

impl core::fmt::Display for IdentityError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for IdentityError {}

impl From<IdentityError> for Error {
    fn from(e: IdentityError) -> Self {
        Error::Config(e.message)
    }
}

/// Resolve an identity using system, global and command settings without
/// requiring a repository, as for `git var` run outside a checkout.
pub fn user_identity(role: Role) -> core::result::Result<Identity, IdentityError> {
    find(&Config::of_user(), &Surroundings::current(), role, true)
}

impl Repository {
    /// The author or committer for something to be recorded now, from the
    /// environment, the configuration, and failing that the user account: see
    /// [`identity`](crate::repository::identity) for the order.
    ///
    /// The time is that of `GIT_AUTHOR_DATE` or `GIT_COMMITTER_DATE` if set,
    /// with the offset of the local time zone. The names are cleaned of
    /// characters that would break the format.
    ///
    /// Fails if there is no name or no usable address, or if the date is not
    /// understood. Nothing should have been written by then.
    pub fn identity(&self, role: Role) -> core::result::Result<Identity, IdentityError> {
        find(
            &self.effective_config(),
            &Surroundings::current(),
            role,
            true,
        )
    }

    /// The committer identity for a reflog entry. Like git's, it makes do with
    /// what there is (`user@host.(none)`), and only fails if
    /// `GIT_COMMITTER_DATE` is not understood.
    pub fn reflog_identity(&self) -> core::result::Result<Signature, IdentityError> {
        self.lax_identity(&Surroundings::current())
    }

    fn lax_identity(
        &self,
        around: &Surroundings,
    ) -> core::result::Result<Signature, IdentityError> {
        // What is wrong with the configuration is for others to report.
        let config = Ok(self.effective_config().unwrap_or_default());
        find(&config, around, Role::Committer, false).map(|i| i.signature)
    }

    /// The committer identity, stamped with the current time. It never fails:
    /// without a configured identity it is made up from the user account and
    /// host, fit for a reflog entry at most. To make commits, use
    /// [`identity`](Self::identity).
    pub fn signature_now(&self) -> Signature {
        let mut around = Surroundings::current();
        let var = around.var;
        around.var = Box::new(move |name| match name {
            "GIT_COMMITTER_DATE" => None,
            name => var(name),
        });
        let (time, tz) = around.now();
        self.lax_identity(&around).unwrap_or(Signature {
            name: Vec::new(),
            email: Vec::new(),
            time,
            tz,
        })
    }
}

/// A user account, as far as it is of interest here.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    login: Vec<u8>,
    /// The person's name, possibly empty.
    name: Vec<u8>,
}

/// Looks up environment variables.
type Variables = Box<dyn Fn(&str) -> Option<Vec<u8>>>;

/// Everything outside the repository that an identity depends on.
struct Surroundings {
    var: Variables,
    /// The account this process runs under, if it is known.
    account: fn() -> Option<Account>,
    /// The part of the address after the `@`, if it is a good one.
    mail_host: fn() -> core::result::Result<Vec<u8>, Vec<u8>>,
    zone: Zone,
}

impl Surroundings {
    /// Those of this process. As for the configuration, this crate's unit tests
    /// have none of their own: they must not depend on the machine.
    fn current() -> Surroundings {
        if cfg!(test) {
            return Surroundings {
                var: Box::new(|_| None),
                account: || None,
                mail_host: || Err(b"localhost.(none)".to_vec()),
                zone: Zone::utc(),
            };
        }
        Surroundings {
            var: Box::new(|name| std::env::var_os(name).map(os_bytes)),
            account,
            mail_host,
            zone: Zone::local(),
        }
    }

    /// The current time and the local offset.
    fn now(&self) -> (i64, Vec<u8>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        (now, self.zone.at(now).text())
    }
}

/// The bytes of a value from the environment.
fn os_bytes(value: std::ffi::OsString) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        value.into_vec()
    }
    #[cfg(not(unix))]
    {
        value.to_string_lossy().into_owned().into_bytes()
    }
}

/// Finds the identity for `role`. If it is not to be `strict`, only a bad date
/// is an error.
fn find(
    config: &crate::error::Result<Config>,
    around: &Surroundings,
    role: Role,
    strict: bool,
) -> core::result::Result<Identity, IdentityError> {
    let fail = |message: String, advise: bool| IdentityError {
        message,
        unknown: advise.then_some(role),
    };
    let config = match config {
        Ok(config) => config,
        Err(e) => return Err(fail(alloc::format!("{e}"), false)),
    };
    let (variable, section) = match role {
        Role::Author => ("GIT_AUTHOR", "author"),
        Role::Committer => ("GIT_COMMITTER", "committer"),
    };
    let var = |what: &str| (around.var)(&alloc::format!("{variable}_{what}"));
    let get = |section: &str, key: &str| config.get(section, None, key);
    // git has it that once any of the three sections has a name, no name is
    // guessed, not even for the role that is left without one; and the same
    // for the address.
    let configured = |key: &str| {
        ["user", "author", "committer"]
            .iter()
            .any(|s| get(s, key).is_some())
    };
    let own = |key: &str| get(section, key).filter(|v| !v.is_empty());
    let user = |key: &str| get("user", key).unwrap_or("").as_bytes().to_vec();
    let config_only = config.get_bool("user", None, "useconfigonly") == Some(true);
    let forbidden = |what: &str| {
        let message = alloc::format!("no {what} was given and auto-detection is disabled");
        fail(message, true)
    };
    // Looked up once, and only if needed.
    let account = core::cell::LazyCell::new(around.account);
    let login = || match &*account {
        Some(a) => a.login.clone(),
        None => b"unknown".to_vec(),
    };

    let given = var("EMAIL").or_else(|| own("email").map(|v| v.as_bytes().to_vec()));
    let mut explicit = given.is_some();
    let email = match given {
        Some(email) => email,
        None if strict && config_only && !configured("email") => return Err(forbidden("email")),
        None if configured("email") => {
            explicit = get("user", "email").is_some();
            user("email")
        }
        None => match (around.var)("EMAIL").filter(|v| !v.is_empty()) {
            Some(email) => {
                explicit = true;
                email
            }
            None => {
                let (host, good) = match (around.mail_host)() {
                    Ok(host) => (host, true),
                    Err(host) => (host, false),
                };
                let email = [&login()[..], b"@", &host].concat();
                if strict && !(good && account.is_some()) {
                    let email = String::from_utf8_lossy(&email);
                    return Err(fail(
                        alloc::format!("unable to auto-detect email address (got '{email}')"),
                        true,
                    ));
                }
                email
            }
        },
    };

    let given = var("NAME").or_else(|| own("name").map(|v| v.as_bytes().to_vec()));
    let mut named = given.is_some();
    let guessed = given.is_none();
    let mut name = match given {
        Some(name) => name,
        None if strict && config_only && !configured("name") => return Err(forbidden("name")),
        None if configured("name") => {
            named = get("user", "name").is_some();
            user("name")
        }
        None => match &*account {
            Some(a) => a.name.trim_ascii().to_vec(),
            None if strict => {
                let message = "unable to auto-detect name (got 'Unknown')";
                return Err(fail(message.into(), true));
            }
            None => b"Unknown".to_vec(),
        },
    };
    if name.is_empty() {
        if strict {
            let email = String::from_utf8_lossy(&email);
            let message = alloc::format!("empty ident name (for <{email}>) not allowed");
            return Err(fail(message, guessed));
        }
        name = login();
    }
    let clean = cleaned(&name);
    if strict && clean.is_empty() {
        let name = String::from_utf8_lossy(&name);
        let message = alloc::format!("name consists only of disallowed characters: {name}");
        return Err(fail(message, false));
    }

    let (time, tz) = match var("DATE").filter(|v| !v.is_empty()) {
        Some(date) => {
            let date = String::from_utf8_lossy(&date);
            parse_date(&date, &around.zone)
                .ok_or_else(|| fail(alloc::format!("invalid date format: {date}"), false))?
        }
        None => around.now(),
    };
    Ok(Identity {
        signature: Signature {
            name: clean,
            email: cleaned(&email),
            time,
            tz,
        },
        // As git: Windows addresses never look made up by themselves.
        explicit: explicit && (named || !cfg!(windows)),
    })
}

/// A name or address without what would break the `name <email> time` format
/// (`<`, `>`, line feeds), and without control characters, blanks and stray
/// punctuation at either end.
fn cleaned(text: &[u8]) -> Vec<u8> {
    let crud = |b: &u8| *b <= b' ' || b",:;<>\"\\'".contains(b);
    let start = text.iter().position(|b| !crud(b)).unwrap_or(text.len());
    let end = text.iter().rposition(|b| !crud(b)).map_or(start, |i| i + 1);
    text[start..end]
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'\n' | b'<' | b'>'))
        .collect()
}

/// Parse a raw Git timestamp, RFC 2822 or ISO 8601 date, defaulting to the local offset.
pub fn parse_git_date(text: &str) -> Option<(i64, Vec<u8>)> {
    parse_date(text, &Zone::local())
}

/// Reads the value of a `GIT_*_DATE` variable, giving the time and the offset
/// from UTC to record. Three formats are understood:
///
/// - git's own, `[@]<seconds> [<offset>]`. Without the `@` it takes a time from
///   March 1973 to 2099, so that it is not mistaken for something else;
/// - RFC 2822 dates with a numeric offset or UT/GMT;
/// - ISO 8601, `YYYY-MM-DD[T ]HH:MM[:SS] [<offset>]`, from 1970 to 2099.
///
/// The offset is `+hhmm`, `+hh:mm`, `+hh`, or `Z`. Without one, that of the
/// local time zone at that time applies.
fn parse_date(text: &str, zone: &Zone) -> Option<(i64, Vec<u8>)> {
    /// The end of 2099, as far as git takes numbers for a date.
    const END: i64 = 4_102_444_800;
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let text = text.trim();

    // Mail headers can omit the weekday and append a timezone comment.
    let mail = text.split_once(',').map_or(text, |(_, rest)| rest);
    let mut fields = mail.split_ascii_whitespace();
    if let (Some(day), Some(month), Some(year), Some(time), Some(offset)) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) && let Some(m) = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|s| month.eq_ignore_ascii_case(s))
        && time.contains(':')
        && year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
        && day.len() <= 2
        && day.bytes().all(|b| b.is_ascii_digit())
    {
        let offset = match offset {
            "UT" | "UTC" | "GMT" => "+0000",
            s => s,
        };
        parse_offset(offset)??;
        return parse_date(
            &alloc::format!("{year}-{}-{day} {time} {offset}", m + 1),
            zone,
        );
    }

    let marked = text.strip_prefix('@');
    let number = marked.unwrap_or(text);
    let len = digits(number);
    if marked.is_some() || len >= 9 {
        let (seconds, rest) = number.split_at(len);
        // Room is left to add an offset.
        let seconds = seconds.parse().ok().filter(|s| *s < i64::MAX / 2)?;
        let offset = parse_offset(rest.trim_start())?;
        if !(100_000_000..END).contains(&seconds) && !(marked.is_some() && offset.is_some()) {
            return None;
        }
        let tz = match offset {
            Some(minutes) => tz::minutes_text(minutes),
            // Not quite the offset at that time: git takes what the clocks
            // show in UTC for a local time, and looks up that one. It makes a
            // difference in the hours around a change of the clocks.
            None => tz::minutes_text((seconds - zone.moment(seconds)) / 60),
        };
        return Some((seconds, tz));
    }

    let (date, rest) = text.split_once(['T', 't', ' '])?;
    let rest = rest.trim_start();
    let clock = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || matches!(b, b':' | b'.'));
    let (clock, rest) = rest.split_at(clock.count());
    let clock = clock.split_once('.').map_or(clock, |(whole, _)| whole);
    let numbers = |text: &str, separator: char| -> Option<Vec<i64>> {
        text.split(separator)
            .map(|n| (digits(n) == n.len()).then(|| n.parse().ok()).flatten())
            .collect()
    };
    let [year, month, day] = numbers(date, '-')?[..] else {
        return None;
    };
    let (hour, minute, second) = match numbers(clock, ':')?[..] {
        [h, m] => (h, m, 0),
        [h, m, s] => (h, m, s),
        _ => return None,
    };
    let valid = (1970..2100).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour <= 24
        && minute < 60
        && second <= 60;
    if !valid {
        return None;
    }
    let local = tz::days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    let minutes = match parse_offset(rest.trim_start())? {
        Some(minutes) => minutes,
        None => (local - zone.moment(local)) / 60,
    };
    let time = local - minutes * 60;
    (time >= 0).then(|| (time, tz::minutes_text(minutes)))
}

/// Reads the offset at the end of a date, in minutes. `Some(None)` if there is
/// none or, as git has it, if it is a number that cannot be one; `None` if this
/// is something else.
fn parse_offset(text: &str) -> Option<Option<i64>> {
    if text.is_empty() {
        return Some(None);
    }
    if ["Z", "UTC", "GMT"]
        .iter()
        .any(|z| text.eq_ignore_ascii_case(z))
    {
        return Some(Some(0));
    }
    let sign = match text.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let number = &text[1..];
    let (hours, minutes) = match number.split_once(':') {
        Some(split) => split,
        None if number.len() == 4 && number.is_ascii() => number.split_at(2),
        None => (number, "00"),
    };
    if !(hours.bytes().chain(minutes.bytes())).all(|b| b.is_ascii_digit()) {
        return None;
    }
    if hours.len() != 2 || minutes.len() != 2 {
        return Some(None);
    }
    let (hours, minutes): (i64, i64) = (hours.parse().ok()?, minutes.parse().ok()?);
    Some((hours < 24 && minutes < 60).then_some(sign * (hours * 60 + minutes)))
}

/// The person's name in a GECOS field: what is before the first comma, where
/// `&` stands for the capitalized login name.
#[cfg_attr(not(unix), allow(dead_code))]
fn gecos_name(gecos: &[u8], login: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &b in gecos.iter().take_while(|b| **b != b',') {
        if b == b'&' {
            let at = out.len();
            out.extend_from_slice(login);
            if let Some(first) = out.get_mut(at) {
                first.make_ascii_uppercase();
            }
        } else {
            out.push(b);
        }
    }
    out
}

/// The account of the user running this process.
#[cfg(unix)]
fn account() -> Option<Account> {
    use toctou::oscall::{ErrorKind, process::unix::accounts};
    let mut buf = alloc::vec![0; 1024];
    loop {
        let len = buf.len();
        match accounts::user_by_id(accounts::user_id(), &mut buf) {
            Ok(user) => {
                return Some(Account {
                    login: user.name.to_vec(),
                    name: gecos_name(user.gecos, user.name),
                });
            }
            Err(e) if e.kind() == ErrorKind::BufferTooSmall && len < 1 << 20 => {
                buf.resize(len * 2, 0);
            }
            Err(_) => return None,
        }
    }
}

/// The account of the user running this process: Windows tells its name in the
/// environment.
#[cfg(not(unix))]
fn account() -> Option<Account> {
    let login = std::env::var_os("USERNAME").map(os_bytes)?;
    (!login.is_empty()).then(|| Account {
        name: login.clone(),
        login,
    })
}

/// The host for a made-up address: the one mail is sent from according to
/// `/etc/mailname`, else this host's full name. The error is a name that lacks
/// a domain, marked as such.
fn mail_host() -> core::result::Result<Vec<u8>, Vec<u8>> {
    let read = |path: &str| -> Option<Vec<u8>> {
        // These do not exist on Windows, where the path would mean another.
        (cfg!(unix)).then(|| std::fs::read(path).ok()).flatten()
    };
    let first_line = |data: Vec<u8>| -> Option<Vec<u8>> {
        let line = data.split(|&b| b == b'\n').next()?.trim_ascii();
        (!line.is_empty()).then(|| line.to_vec())
    };
    if let Some(name) = read("/etc/mailname").and_then(first_line) {
        return Ok(name);
    }
    let host = ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|path| read(path).and_then(first_line))
        .or_else(|| std::env::var_os("COMPUTERNAME").map(os_bytes))
        .unwrap_or_else(|| b"localhost".to_vec());
    full_host_name(&host, &read("/etc/hosts").unwrap_or_default())
}

/// `host` with its domain, going by the content of `/etc/hosts` if need be: the
/// name that comes first on the line of `host` is its proper one.
fn full_host_name(host: &[u8], hosts: &[u8]) -> core::result::Result<Vec<u8>, Vec<u8>> {
    if host.contains(&b'.') {
        return Ok(host.to_vec());
    }
    let canonical = hosts.split(|&b| b == b'\n').find_map(|line| {
        let line = line.split(|&b| b == b'#').next()?;
        let mut names = line
            .split(u8::is_ascii_whitespace)
            .filter(|w| !w.is_empty())
            .skip(1); // the address
        let first = names.next()?;
        core::iter::once(first)
            .chain(names)
            .any(|n| n.eq_ignore_ascii_case(host))
            .then_some(first)
    });
    match canonical {
        Some(name) if name.contains(&b'.') => Ok(name.to_vec()),
        _ => Err([host, b".(none)"].concat()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Surroundings with these variables, the account `root` (`Jo & Doe`) on
    /// `box.example.org`, in UTC-5.
    fn around(vars: &[(&'static str, &'static str)]) -> Surroundings {
        let vars = vars.to_vec();
        Surroundings {
            var: Box::new(move |name| {
                let found = vars.iter().find(|(n, _)| *n == name)?;
                Some(found.1.as_bytes().to_vec())
            }),
            account: || {
                Some(Account {
                    login: b"root".to_vec(),
                    name: gecos_name(b"Jo & Doe,room,1", b"root"),
                })
            },
            mail_host: || Ok(b"box.example.org".to_vec()),
            zone: Zone::parse_rule("EST5").unwrap(),
        }
    }

    fn who(
        config: &str,
        around: &Surroundings,
        role: Role,
        strict: bool,
    ) -> core::result::Result<String, String> {
        match find(&Config::parse(config), around, role, strict) {
            Ok(Identity { signature: s, .. }) => Ok(alloc::format!(
                "{} <{}>",
                String::from_utf8(s.name).unwrap(),
                String::from_utf8(s.email).unwrap()
            )),
            Err(e) => Err(alloc::format!(
                "{}{e}",
                if e.advice().is_some() { "?" } else { "" }
            )),
        }
    }

    /// The results of git in the same situations.
    #[test]
    fn precedence() {
        use Role::*;
        const ONLY: &str = "[user]\nuseConfigOnly = true\n";
        let ok = |vars: &[_], config: &str, role, expected: &str| {
            let got = who(config, &around(vars), role, true);
            assert_eq!(got.as_deref(), Ok(expected), "{vars:?} {config:?}");
        };
        ok(&[], "", Author, "Jo Root Doe <root@box.example.org>");
        ok(&[("EMAIL", "e@x")], "", Author, "Jo Root Doe <e@x>");
        let user = "[user]\nname = U\nemail = u@u\n";
        ok(&[("EMAIL", "e@x")], user, Author, "U <u@u>");
        let author = "[author]\nname = A\nemail = a@a\n[user]\nname = U\nemail = u@u\n";
        ok(&[], author, Author, "A <a@a>");
        ok(&[], author, Committer, "U <u@u>");
        ok(&[("GIT_AUTHOR_NAME", "E")], author, Author, "E <a@a>");
        ok(&[("GIT_AUTHOR_EMAIL", "")], author, Author, "A <>");
        ok(
            &[],
            "[author]\nname =\n[user]\nname = U\nemail = u",
            Author,
            "U <u>",
        );
        // The author's address keeps the committer's from being guessed.
        let lone = "[author]\nemail = z@z\n[user]\nname = n\n";
        ok(&[("EMAIL", "e@x")], lone, Committer, "n <>");

        let err = |vars: &[_], config: &str, role, expected: &str| {
            let got = who(config, &around(vars), role, true);
            assert_eq!(got.unwrap_err(), expected, "{vars:?} {config:?}");
        };
        let disabled = "?no email was given and auto-detection is disabled";
        err(&[("EMAIL", "e@x")], ONLY, Author, disabled);
        err(
            &[],
            "[user]\nuseConfigOnly\nemail = e",
            Author,
            "?no name was given and auto-detection is disabled",
        );
        err(
            &[("EMAIL", "e@x")],
            "[author]\nname = A",
            Committer,
            "?empty ident name (for <e@x>) not allowed",
        );
        err(
            &[("GIT_AUTHOR_NAME", ""), ("EMAIL", "a@b")],
            "",
            Author,
            "empty ident name (for <a@b>) not allowed",
        );
        err(
            &[("GIT_AUTHOR_NAME", "<>")],
            "",
            Author,
            "name consists only of disallowed characters: <>",
        );
        err(
            &[("GIT_AUTHOR_DATE", "foo")],
            "",
            Author,
            "invalid date format: foo",
        );
    }

    #[test]
    fn unknown_account_and_host() {
        let mut a = around(&[]);
        a.mail_host = || full_host_name(b"box", b"");
        assert_eq!(
            who("", &a, Role::Author, true).unwrap_err(),
            "?unable to auto-detect email address (got 'root@box.(none)')"
        );
        assert_eq!(
            who("", &a, Role::Committer, false).unwrap(),
            "Jo Root Doe <root@box.(none)>"
        );
        a.account = || None;
        assert_eq!(
            who("[user]\nemail = e", &a, Role::Author, true).unwrap_err(),
            "?unable to auto-detect name (got 'Unknown')"
        );
        assert_eq!(
            who("", &a, Role::Committer, false).unwrap(),
            "Unknown <unknown@box.(none)>"
        );
        // Nothing is an obstacle for a reflog entry.
        let mut a = around(&[("GIT_COMMITTER_NAME", "")]);
        a.mail_host = || Err(b"h".to_vec());
        assert_eq!(
            who("", &a, Role::Committer, false).unwrap(),
            "root <root@h>"
        );
        let a = around(&[("GIT_COMMITTER_NAME", "<>")]);
        assert_eq!(
            who("", &a, Role::Committer, false).unwrap(),
            " <root@box.example.org>"
        );
    }

    #[test]
    fn explicit_addresses() {
        let explicit = |vars: &[_], config: &str| {
            find(&Config::parse(config), &around(vars), Role::Committer, true)
                .unwrap()
                .explicit
        };
        assert!(!explicit(&[], ""));
        assert!(!explicit(&[], "[author]\nemail = z@z"));
        let named = "[user]\nname = n\n";
        assert!(explicit(&[("EMAIL", "e")], named));
        assert!(explicit(&[("GIT_COMMITTER_EMAIL", "e")], named));
        assert!(explicit(&[], "[user]\nname = n\nemail = e"));
    }

    #[test]
    fn hosts() {
        let full = |hosts: &str| full_host_name(b"box", hosts.as_bytes()).ok();
        let dotted = Some(b"box.dom.net".to_vec());
        assert_eq!(full("10.0.0.1 box.dom.net foo BOX #c"), dotted);
        assert_eq!(full("# x box\n::1\tbox.dom.net\tbox\n"), dotted);
        assert_eq!(
            full("127.0.0.1 localhost box\n1.1.1.1 box.dom.net box"),
            None
        );
        assert_eq!(full("10.0.0.1 foo box.dom.net box"), None);
        assert_eq!(full_host_name(b"a.b", b"").unwrap(), b"a.b");
    }

    #[test]
    fn crud() {
        let name = b".,:;<>\"\\'\x01  A <b> \n c\t d.,:;<>\"\\' ";
        assert_eq!(cleaned(name), b".,:;\"\\'\x01  A b  c\t d.");
        assert_eq!(cleaned(b"<m>e@x"), b"me@x");
        assert_eq!(cleaned(b" ,<> "), b"");
        assert_eq!(cleaned(b"\xe9 "), b"\xe9");
    }

    /// Dates as git 2.55 reads them in New York; `None` where it reports an
    /// error or puregit does.
    #[test]
    fn dates() {
        let zone = Zone::parse_rule("EST5EDT,M3.2.0,M11.1.0").unwrap();
        for (text, expected) in [
            ("1700000000", Some((1_700_000_000, "-0500"))),
            (" @1690000000 ", Some((1_690_000_000, "-0400"))),
            ("@1700000000 +0900", Some((1_700_000_000, "+0900"))),
            ("1700000000 -0330", Some((1_700_000_000, "-0330"))),
            ("1700000000+0900", Some((1_700_000_000, "+0900"))),
            ("1700000000 +09:00", Some((1_700_000_000, "+0900"))),
            ("1700000000 +12", Some((1_700_000_000, "+1200"))),
            ("1700000000 -0000", Some((1_700_000_000, "+0000"))),
            // Not an offset: as if it was not there.
            ("1700000000 +9", Some((1_700_000_000, "-0500"))),
            ("1700000000 +0060", Some((1_700_000_000, "-0500"))),
            ("@5 +0000", Some((5, "+0000"))),
            ("5 +0000", None),
            ("@5", None),
            ("-5", None),
            ("99999999", None),
            ("4102444800 +0000", None),
            ("@99999999999999 +0000", Some((99_999_999_999_999, "+0000"))),
            ("@9999999999999999999999 +0000", None),
            ("2005-04-07T22:13:13 +0200", Some((1_112_904_793, "+0200"))),
            ("2023-07-01T12:00:00", Some((1_688_227_200, "-0400"))),
            ("2023-12-01 12:00:00", Some((1_701_450_000, "-0500"))),
            ("2023-12-01 12:00", Some((1_701_450_000, "-0500"))),
            ("2023-12-01  12:00:00.123", Some((1_701_450_000, "-0500"))),
            ("2023-12-01T12:00:00Z", Some((1_701_432_000, "+0000"))),
            ("2023-12-01 12:00:00+02:00", Some((1_701_424_800, "+0200"))),
            ("2023-12-01 12:00:00 -0330", Some((1_701_444_600, "-0330"))),
            ("2023-02-30 12:00:00", Some((1_677_776_400, "-0500"))),
            ("2023-12-01 24:00:00", Some((1_701_493_200, "-0500"))),
            ("2023-7-1 1:2:3", Some((1_688_187_723, "-0400"))),
            ("2023-03-12 02:30:00", Some((1_678_606_200, "-0500"))),
            ("2023-11-05 01:30:00", Some((1_699_162_200, "-0400"))),
            ("1970-01-01 00:00:00", Some((18_000, "-0500"))),
            ("1970-01-01 00:00:00 +0100", None),
            ("1969-01-01 12:00:00", None),
            ("2100-01-01 12:00:00", None),
            ("2023-12-32 12:00:00", None),
            ("2023-00-01 12:00:00", None),
            ("2023-12-01 12:60:00", None),
            ("2023-12-01", None),
            ("foo", None),
            ("", None),
        ] {
            let got = parse_date(text, &zone);
            let got = got.map(|(t, tz)| (t, String::from_utf8(tz).unwrap()));
            assert_eq!(
                got.as_ref().map(|(t, tz)| (*t, &tz[..])),
                expected,
                "{text:?}"
            );
        }
        // Offsets with seconds are cut to minutes.
        let odd = Zone::parse_rule("XYZ-5:45:30").unwrap();
        assert_eq!(
            parse_date("2023-10-29 01:30:00", &odd),
            Some((1_698_522_300, b"+0545".to_vec()))
        );
    }
}
