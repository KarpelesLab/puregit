//! What git does to the content of a file between the work tree and the object
//! database, other than running filters: line endings, `$Id$` keywords and
//! character encodings.
//!
//! [`ConvertSettings`] are the relevant settings of `git-config(1)`.
//! [`Conversion`] combines them with the attributes of one path
//! (`gitattributes(5)`: `text`, `eol`, `crlf`, `ident` and
//! `working-tree-encoding`) and converts content in both directions:
//!
//! - [`Conversion::to_repository`] (what `git add` stores): decode to UTF-8,
//!   then turn CRLF into LF, then collapse `$Id: ...$` to `$Id$`. A `filter`
//!   driver, such as Git LFS, runs before all this.
//! - [`Conversion::to_work_tree`] (what a checkout writes): the same steps
//!   undone in the reverse order. A `filter` driver runs after them.
//!
//! # Which files are text
//!
//! A path with the `text` attribute is converted whatever is in it, and one with
//! `-text` never is. In between there is `text=auto`, or no attribute at all
//! with `core.autocrlf` set: then the content decides. Such a file is left alone
//!
//! - if it looks binary: it has a NUL, a CR that is not followed by LF, or more
//!   than one control character per 128 printable ones (tab, backspace, escape
//!   and form feed are fine, and so is a Ctrl-Z at the very end);
//! - on the way into the repository, if the version in the index has CRLF line
//!   endings already: whoever committed it like that would otherwise find every
//!   line of the file changed;
//! - on the way out, if it has any CRLF.
//!
//! # Reporting
//!
//! This module prints nothing. What git would warn about is handed, as a
//! [`ConversionNotice`], to a function the caller supplies, and what git dies of
//! is a [`ConversionError`]. `Repository::set_notice_handler` is the place to
//! listen when working with a repository.
//!
//! The module is pure (`no_std`); the std-only half, which finds the settings
//! and attributes and applies the filters, is in `repository`.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::lfs::attributes::{AttributeValue, Attributes};

/// The attributes that matter here, in the order [`Conversion::new`] asks for
/// them.
const ATTRIBUTES: [&str; 5] = ["text", "crlf", "eol", "ident", "working-tree-encoding"];

/// A line ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eol {
    /// A line feed, as in the repository.
    Lf,
    /// A carriage return and a line feed.
    Crlf,
}

impl Eol {
    /// What git takes for the native line ending of the platform this was
    /// compiled for: CRLF on Windows, LF everywhere else.
    pub const NATIVE: Eol = if cfg!(windows) { Eol::Crlf } else { Eol::Lf };
}

/// `core.autocrlf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoCrlf {
    /// Only files with attributes saying so are converted.
    #[default]
    False,
    /// Text files have LF in the repository and CRLF in the work tree.
    True,
    /// Text files get LF in the repository, and are checked out as they are.
    Input,
}

/// `core.safecrlf`: what to do when a file staged now would not come back the
/// same from a checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SafeCrlf {
    /// Nothing.
    Off,
    /// Report it ([`ConversionNotice::LineEndings`]) and go ahead.
    #[default]
    Warn,
    /// Refuse ([`ConversionError::LineEndings`]).
    Fail,
}

/// The settings that govern conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConvertSettings {
    /// `core.autocrlf`.
    pub auto_crlf: AutoCrlf,
    /// The line ending of text files in the work tree, as far as neither
    /// `core.autocrlf` nor the `eol` attribute decides it: `core.eol`, or the
    /// platform's.
    pub eol: Eol,
    /// `core.safecrlf`.
    pub safe_crlf: SafeCrlf,
}

impl ConvertSettings {
    /// Reads the settings from `config`. `native` is the line ending that
    /// `core.eol=native`, the default, stands for: [`Eol::NATIVE`], unless to see
    /// what another platform would do.
    ///
    /// Like git, this takes an unknown `core.eol` for the default, but fails on an
    /// invalid value of the other two.
    pub fn from_config(config: &Config, native: Eol) -> Result<Self> {
        let get = |key| config.get("core", None, key);
        let is = |value: &str, word: &str| value.eq_ignore_ascii_case(word);
        let auto_crlf = match get("autocrlf") {
            None => AutoCrlf::False,
            Some(v) if is(v, "input") => AutoCrlf::Input,
            Some(v) => match boolean("core.autocrlf", v)? {
                true => AutoCrlf::True,
                false => AutoCrlf::False,
            },
        };
        let safe_crlf = match get("safecrlf") {
            None => SafeCrlf::default(),
            Some(v) if is(v, "warn") => SafeCrlf::Warn,
            Some(v) => match boolean("core.safecrlf", v)? {
                true => SafeCrlf::Fail,
                false => SafeCrlf::Off,
            },
        };
        let eol = match get("eol") {
            Some(v) if is(v, "lf") => Eol::Lf,
            Some(v) if is(v, "crlf") => Eol::Crlf,
            _ => native,
        };
        Ok(ConvertSettings {
            auto_crlf,
            eol,
            safe_crlf,
        })
    }

    /// Whether, going by these settings and `attributes`, there may be a path
    /// whose content is converted. Where not, asking about each is a waste of
    /// time.
    pub fn may_convert(&self, attributes: &Attributes) -> bool {
        self.auto_crlf != AutoCrlf::False || attributes.mentions(&ATTRIBUTES)
    }

    /// The line ending of a file that is text, but has no `eol` attribute.
    fn text_eol(&self) -> Eol {
        match self.auto_crlf {
            AutoCrlf::True => Eol::Crlf,
            AutoCrlf::Input => Eol::Lf,
            AutoCrlf::False => self.eol,
        }
    }
}

/// A boolean setting as git reads it: a word, or a number.
fn boolean(key: &str, value: &str) -> Result<bool> {
    let is = |words: &[&str]| words.iter().any(|w| value.eq_ignore_ascii_case(w));
    if is(&["true", "yes", "on"]) {
        return Ok(true);
    }
    if is(&["false", "no", "off", ""]) {
        return Ok(false);
    }
    match value.parse::<i32>() {
        Ok(n) => Ok(n != 0),
        Err(_) => Err(Error::Config(alloc::format!(
            "bad boolean config value '{value}' for '{key}'"
        ))),
    }
}

/// Which of the two changes to line endings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EolChange {
    /// CRLF becomes LF.
    CrlfToLf,
    /// LF becomes CRLF.
    LfToCrlf,
}

impl EolChange {
    /// The line ending before and after.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            EolChange::CrlfToLf => ("CRLF", "LF"),
            EolChange::LfToCrlf => ("LF", "CRLF"),
        }
    }
}

/// Something about a conversion that the user should know, while it goes ahead.
/// `Display` gives git's wording, without the `warning: ` (for
/// [`LineEndings`](Self::LineEndings)) or `error: ` that git puts before it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConversionNotice {
    /// The line endings of the file at this path are not what checking it out
    /// again would give it (`core.safecrlf=warn`).
    LineEndings {
        /// The file.
        path: Vec<u8>,
        /// What will happen to it.
        change: EolChange,
    },
    /// The character encoding of a file could not be converted. It was compared,
    /// or written to the work tree, without that.
    Encoding(EncodingProblem),
}

impl core::fmt::Display for ConversionNotice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ConversionNotice::LineEndings { path, change } => {
                let (from, to) = change.names();
                let path = String::from_utf8_lossy(path);
                write!(
                    f,
                    "in the working copy of '{path}', {from} will be replaced by {to} \
                     the next time Git touches it"
                )
            }
            ConversionNotice::Encoding(problem) => problem.fmt(f),
        }
    }
}

/// Why content could not be converted. `Display` gives git's wording.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConversionError {
    /// Checking the file out again would not restore its line endings, and
    /// `core.safecrlf=true` asks not to store such files.
    LineEndings {
        /// The file.
        path: Vec<u8>,
        /// What would happen to it.
        change: EolChange,
    },
    /// The file is not in the encoding that its `working-tree-encoding`
    /// attribute names, or that encoding is not known.
    Encoding(EncodingProblem),
    /// The `working-tree-encoding` attribute is set without a value.
    NoEncodingName,
    /// The `filter` attribute names a driver that the configuration declares as
    /// required (`filter.<driver>.required`), and that is not available: puregit
    /// runs no external filters.
    Filter {
        /// The file.
        path: Vec<u8>,
        /// The name of the driver.
        driver: Vec<u8>,
        /// Whether the file was being checked out, rather than staged or
        /// compared.
        checkout: bool,
    },
}

impl ConversionError {
    /// Advice that git gives ahead of the message, without the `hint: `. It is
    /// a single line.
    pub fn hint(&self) -> Option<String> {
        match self {
            ConversionError::Encoding(problem) => problem.hint(),
            _ => None,
        }
    }
}

impl core::fmt::Display for ConversionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ConversionError::LineEndings { path, change } => {
                let (from, to) = change.names();
                let path = String::from_utf8_lossy(path);
                write!(f, "{from} would be replaced by {to} in {path}")
            }
            ConversionError::Encoding(problem) => problem.fmt(f),
            ConversionError::NoEncodingName => {
                f.write_str("true/false are no valid working-tree-encodings")
            }
            ConversionError::Filter {
                path,
                driver,
                checkout,
            } => {
                let path = String::from_utf8_lossy(path);
                let driver = String::from_utf8_lossy(driver);
                match checkout {
                    true => write!(f, "{path}: smudge filter {driver} failed"),
                    false => write!(f, "{path}: clean filter '{driver}' failed"),
                }
            }
        }
    }
}

impl From<ConversionError> for Error {
    fn from(e: ConversionError) -> Error {
        Error::Conversion(Box::new(e))
    }
}

/// A file whose character encoding could not be converted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodingProblem {
    /// The file.
    pub path: Vec<u8>,
    /// The encoding, as the attribute spells it.
    pub encoding: Vec<u8>,
    /// What is wrong.
    pub kind: EncodingProblemKind,
}

/// What an [`EncodingProblem`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodingProblemKind {
    /// The file does not begin with a byte order mark, as UTF-16 requires.
    MissingBom,
    /// The file begins with a byte order mark, but the encoding (UTF-16LE,
    /// UTF-16BE) determines the byte order itself.
    ProhibitedBom,
    /// The file's content is not valid in the encoding, or the encoding is not
    /// known.
    ToUtf8,
    /// The blob's content is not UTF-8, or the encoding is not known.
    FromUtf8,
    /// Re-encoding the decoded text would change the bytes on disk.
    Roundtrip,
}

impl EncodingProblem {
    /// Advice that git gives ahead of the message; see
    /// [`ConversionError::hint`].
    pub fn hint(&self) -> Option<String> {
        let path = String::from_utf8_lossy(&self.path);
        let utf = if is_utf32(&self.encoding) {
            "UTF-32"
        } else {
            "UTF-16"
        };
        match self.kind {
            EncodingProblemKind::MissingBom => Some(alloc::format!(
                "The file '{path}' is missing a byte order mark (BOM). Please use {utf}BE or \
                 {utf}LE (depending on the byte order) as working-tree-encoding."
            )),
            EncodingProblemKind::ProhibitedBom => Some(alloc::format!(
                "The file '{path}' contains a byte order mark (BOM). Please use {utf} as \
                 working-tree-encoding."
            )),
            _ => None,
        }
    }
}

impl core::fmt::Display for EncodingProblem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let path = String::from_utf8_lossy(&self.path);
        let name = String::from_utf8_lossy(&self.encoding);
        match self.kind {
            EncodingProblemKind::MissingBom => {
                write!(f, "BOM is required in '{path}' if encoded as {name}")
            }
            EncodingProblemKind::ProhibitedBom => {
                write!(f, "BOM is prohibited in '{path}' if encoded as {name}")
            }
            EncodingProblemKind::ToUtf8 => {
                write!(f, "failed to encode '{path}' from {name} to UTF-8")
            }
            EncodingProblemKind::Roundtrip => {
                write!(
                    f,
                    "encoding '{path}' from {name} to UTF-8 and back is not the same"
                )
            }
            EncodingProblemKind::FromUtf8 => {
                write!(f, "failed to encode '{path}' from UTF-8 to {name}")
            }
        }
    }
}

/// What happens to line endings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lines {
    /// Nothing.
    Keep,
    /// The file is text, with this line ending in the work tree.
    Text(Eol),
    /// The same if the content looks like text.
    Auto(Eol),
}

/// How the content of one path is converted.
///
/// Made with [`Conversion::new`]. The default converts nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversion {
    lines: Lines,
    ident: bool,
    /// The encoding in the work tree, unless it is UTF-8. As spelled in the
    /// attribute; it need not be one that is known.
    encoding: Option<Vec<u8>>,
}

impl Default for Conversion {
    fn default() -> Self {
        Conversion {
            lines: Lines::Keep,
            ident: false,
            encoding: None,
        }
    }
}

/// The circumstances of a conversion [to the repository's
/// form](Conversion::to_repository).
#[non_exhaustive]
pub struct Storing<'a> {
    /// The path, for messages.
    pub path: &'a [u8],
    /// Whether the result is to be stored. If the encoding is wrong, that is an
    /// error; when just comparing, the rest is done regardless.
    pub write: bool,
    /// What to do about line endings that will not survive.
    pub safe_crlf: SafeCrlf,
    /// Whether the version of the file in the index has CRLF line endings and
    /// is text (see [`has_crlf_lines`]). Only asked if that matters. `None`
    /// treats the file as a new one, as `git add --renormalize` does.
    pub crlf_in_index: Option<&'a dyn Fn() -> Result<bool>>,
    /// Comma or space separated names in `core.checkRoundtripEncoding`.
    /// The default is `SHIFT-JIS`. Only applied when writing.
    pub check_roundtrip_encoding: Option<&'a str>,
    /// Receives what the user should know.
    pub notice: &'a dyn Fn(ConversionNotice),
}

impl<'a> Storing<'a> {
    /// The conversion of the file at `path` for comparing it only: nothing about
    /// it is reported, nor refused.
    pub fn compare(path: &'a [u8]) -> Self {
        Storing {
            path,
            write: false,
            safe_crlf: SafeCrlf::Off,
            crlf_in_index: None,
            check_roundtrip_encoding: None,
            notice: &|_| {},
        }
    }
}

impl core::fmt::Debug for Storing<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Storing")
            .field("path", &String::from_utf8_lossy(self.path))
            .field("write", &self.write)
            .field("safe_crlf", &self.safe_crlf)
            .finish_non_exhaustive()
    }
}

impl Conversion {
    /// How to convert the file at `path` (repository-relative, `/`-separated).
    ///
    /// Fails if its `working-tree-encoding` attribute has no value, as any use of
    /// such a file does in git.
    pub fn new(settings: &ConvertSettings, attributes: &Attributes, path: &[u8]) -> Result<Self> {
        let [text, crlf, eol, ident, encoding] = attributes.get_each(path, ATTRIBUTES);
        // `crlf` is the old name of `text`, for when the latter says nothing.
        let known = |v: &AttributeValue| match v {
            AttributeValue::Unset => Some(Lines::Keep),
            AttributeValue::Set => Some(Lines::Text(settings.text_eol())),
            AttributeValue::Value(v) if v == b"auto" => Some(Lines::Auto(settings.text_eol())),
            AttributeValue::Value(v) if v == b"input" => Some(Lines::Text(Eol::Lf)),
            _ => None,
        };
        let text = known(&text).or_else(|| known(&crlf));
        let eol = match &eol {
            AttributeValue::Value(v) if v == b"lf" => Some(Eol::Lf),
            AttributeValue::Value(v) if v == b"crlf" => Some(Eol::Crlf),
            _ => None,
        };
        let lines = match (text, eol) {
            (Some(Lines::Keep), _) => Lines::Keep,
            (Some(Lines::Auto(_)), Some(eol)) => Lines::Auto(eol),
            // A file with a line ending of its own is text.
            (_, Some(eol)) => Lines::Text(eol),
            (Some(lines), None) => lines,
            (None, None) if settings.auto_crlf == AutoCrlf::False => Lines::Keep,
            (None, None) => Lines::Auto(settings.text_eol()),
        };
        let encoding = match encoding {
            AttributeValue::Set => return Err(ConversionError::NoEncodingName.into()),
            AttributeValue::Value(v) if !v.is_empty() && !is_utf8(&v) => Some(v),
            _ => None,
        };
        Ok(Conversion {
            lines,
            ident: ident == AttributeValue::Set,
            encoding,
        })
    }

    /// Whether this leaves any content as it is.
    pub fn is_noop(&self) -> bool {
        *self == Conversion::default()
    }

    /// Converts a file's content (after a clean filter, if there is one) to
    /// what goes into the repository.
    pub fn to_repository<'c>(
        &self,
        mut content: Cow<'c, [u8]>,
        how: &Storing<'_>,
    ) -> Result<Cow<'c, [u8]>> {
        if content.is_empty() {
            return Ok(content);
        }
        if let Some(name) = &self.encoding {
            let decoded = decode(name, &content).and_then(|text| {
                if how.write
                    && how
                        .check_roundtrip_encoding
                        .unwrap_or("SHIFT-JIS")
                        .split(|ch: char| ch == ',' || ch.is_ascii_whitespace())
                        .any(|label| name.eq_ignore_ascii_case(label.as_bytes()))
                    && encode(name, &text).as_deref() != Some(content.as_ref())
                {
                    return Err(EncodingProblemKind::Roundtrip);
                }
                Ok(text)
            });
            match decoded {
                Ok(Cow::Borrowed(_)) => (),
                Ok(Cow::Owned(text)) => content = Cow::Owned(text),
                Err(kind) => {
                    let problem = EncodingProblem {
                        path: how.path.to_vec(),
                        encoding: name.clone(),
                        kind,
                    };
                    if how.write {
                        return Err(ConversionError::Encoding(problem).into());
                    }
                    (how.notice)(ConversionNotice::Encoding(problem));
                }
            }
        }
        if self.normalizes(&content, how)? {
            content = Cow::Owned(without_crlf(&content));
        }
        if self.ident
            && let Some(collapsed) = collapse_ident(&content)
        {
            content = Cow::Owned(collapsed);
        }
        Ok(content)
    }

    /// The form content has in the repository, for content that is from there but
    /// may have been stored under other rules (`merge.renormalize`). The
    /// encoding is not touched, as blobs are not in the work tree's.
    pub fn renormalize<'c>(&self, path: &[u8], content: Cow<'c, [u8]>) -> Result<Cow<'c, [u8]>> {
        let plain = Conversion {
            encoding: None,
            ..self.clone()
        };
        plain.to_repository(content, &Storing::compare(path))
    }

    /// Whether the CRLF line endings of `content` are to become LF. Also sees to
    /// `core.safecrlf`.
    fn normalizes(&self, content: &[u8], how: &Storing<'_>) -> Result<bool> {
        if self.lines == Lines::Keep {
            return Ok(false);
        }
        let stats = Stats::of(content);
        let mut convert = stats.crlf > 0;
        if let Lines::Auto(_) = self.lines {
            if stats.is_binary() {
                return Ok(false);
            }
            if convert && let Some(in_index) = how.crlf_in_index {
                convert = !in_index()?;
            }
        }
        if how.safe_crlf != SafeCrlf::Off {
            // Take the file there and back, in terms of its line endings.
            let mut back = stats;
            if convert {
                back.lf += back.crlf;
                back.crlf = 0;
            }
            if self.adds_cr(&back) {
                back.crlf += back.lf;
                back.lf = 0;
            }
            let change = if stats.crlf > 0 && back.crlf == 0 {
                Some(EolChange::CrlfToLf)
            } else if stats.lf > 0 && back.lf == 0 {
                Some(EolChange::LfToCrlf)
            } else {
                None
            };
            if let Some(change) = change {
                let path = how.path.to_vec();
                if how.safe_crlf == SafeCrlf::Fail {
                    return Err(ConversionError::LineEndings { path, change }.into());
                }
                (how.notice)(ConversionNotice::LineEndings { path, change });
            }
        }
        Ok(convert)
    }

    /// Whether checking out content with these line endings gives it CRLF ones.
    fn adds_cr(&self, stats: &Stats) -> bool {
        match self.lines {
            Lines::Text(Eol::Crlf) => stats.lf > 0,
            // What is a mix already is not made uniform.
            Lines::Auto(Eol::Crlf) => {
                stats.lf > 0 && stats.crlf == 0 && stats.cr == 0 && !stats.is_binary()
            }
            _ => false,
        }
    }

    /// Converts a blob's content to what goes into the work tree (then to pass
    /// through a smudge filter, if there is one). `id` is the blob's id in hex.
    ///
    /// Content that cannot be brought into the encoding asked for is reported to
    /// `notice` and otherwise left as it is, like git does.
    pub fn to_work_tree<'c>(
        &self,
        path: &[u8],
        mut content: Cow<'c, [u8]>,
        id: &str,
        notice: &dyn Fn(ConversionNotice),
    ) -> Cow<'c, [u8]> {
        if content.is_empty() {
            return content;
        }
        if self.ident
            && let Some(expanded) = expand_ident(&content, id)
        {
            content = Cow::Owned(expanded);
        }
        if matches!(self.lines, Lines::Text(Eol::Crlf) | Lines::Auto(Eol::Crlf))
            && self.adds_cr(&Stats::of(&content))
        {
            content = Cow::Owned(with_crlf(&content));
        }
        if let Some(name) = &self.encoding {
            match encode(name, &content) {
                Some(Cow::Borrowed(_)) => (),
                Some(Cow::Owned(encoded)) => content = Cow::Owned(encoded),
                None => notice(ConversionNotice::Encoding(EncodingProblem {
                    path: path.to_vec(),
                    encoding: name.clone(),
                    kind: EncodingProblemKind::FromUtf8,
                })),
            }
        }
        content
    }
}

// ---- line endings ------------------------------------------------------------

/// What is in some content, as far as it matters for its line endings.
#[derive(Debug, Clone, Copy, Default)]
struct Stats {
    /// CRLF line endings.
    crlf: usize,
    /// LF not preceded by CR.
    lf: usize,
    /// CR not followed by LF.
    cr: usize,
    nul: usize,
    printable: usize,
    /// Control characters that text has no use for.
    control: usize,
}

impl Stats {
    fn of(content: &[u8]) -> Stats {
        let mut stats = Stats::default();
        let mut bytes = content.iter().copied().peekable();
        while let Some(b) = bytes.next() {
            match b {
                b'\r' if bytes.peek() == Some(&b'\n') => {
                    bytes.next();
                    stats.crlf += 1;
                }
                b'\r' => stats.cr += 1,
                b'\n' => stats.lf += 1,
                // Backspace, tab, form feed and escape.
                0x08 | b'\t' | 0x0c | 0x1b => stats.printable += 1,
                0 => {
                    stats.nul += 1;
                    stats.control += 1;
                }
                0x01..0x20 | 0x7f => stats.control += 1,
                _ => stats.printable += 1,
            }
        }
        // The end-of-file mark of DOS.
        if content.last() == Some(&0x1a) {
            stats.control -= 1;
        }
        stats
    }

    fn is_binary(&self) -> bool {
        self.cr > 0 || self.nul > 0 || self.printable / 128 < self.control
    }
}

/// Whether `content` is a text file with CRLF line endings, if only some: then
/// a new version of it keeps its own, unless attributes say that it is text.
pub fn has_crlf_lines(content: &[u8]) -> bool {
    if !content.contains(&b'\r') {
        return false;
    }
    let stats = Stats::of(content);
    stats.crlf > 0 && !stats.is_binary()
}

/// `content` with every CRLF turned into LF. Any other CR stays.
pub(crate) fn without_crlf(content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len());
    for (at, &b) in content.iter().enumerate() {
        if b != b'\r' || content.get(at + 1) != Some(&b'\n') {
            out.push(b);
        }
    }
    out
}

/// `content` with every line ending in CRLF.
fn with_crlf(content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + content.len() / 16);
    let mut last = 0;
    for &b in content {
        if b == b'\n' && last != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        last = b;
    }
    out
}

// ---- $Id$ --------------------------------------------------------------------

/// Goes over the `$Id$` and `$Id: ...$` keywords in `content`, which end on the
/// line they begin on. `replace` is given what is between `$Id` and the closing
/// `$`, and returns what to put there instead, if anything. `None` if `content`
/// stays as it is.
fn map_ident<'r>(
    content: &[u8],
    replace: impl Fn(&[u8]) -> Option<Cow<'r, [u8]>>,
) -> Option<Vec<u8>> {
    const KEYWORD: &[u8] = b"$Id";
    let mut out = Vec::new();
    // Up to where `content` has been copied, and looked at.
    let (mut copied, mut at) = (0, 0);
    while let Some(dollar) = content[at..].iter().position(|&b| b == b'$') {
        at += dollar;
        if !content[at..].starts_with(KEYWORD) {
            at += 1;
            continue;
        }
        let start = at + KEYWORD.len();
        let rest = &content[start..];
        let end = match rest.first() {
            Some(b'$') => 0,
            Some(b':') => match rest.iter().position(|b| matches!(b, b'$' | b'\n')) {
                Some(end) if rest[end] == b'$' => end,
                _ => {
                    at = start;
                    continue;
                }
            },
            _ => {
                at = start;
                continue;
            }
        };
        if let Some(new) = replace(&rest[..end]) {
            out.extend_from_slice(&content[copied..start]);
            out.extend_from_slice(&new);
            copied = start + end;
        }
        at = start + end + 1;
    }
    if copied == 0 {
        return None;
    }
    out.extend_from_slice(&content[copied..]);
    Some(out)
}

/// Turns `$Id: ...$` into `$Id$`.
fn collapse_ident(content: &[u8]) -> Option<Vec<u8>> {
    map_ident(content, |text| {
        (!text.is_empty()).then_some(Cow::Borrowed(&[][..]))
    })
}

/// Puts the blob id into the `$Id$` keywords.
///
/// One with something else in it is updated too, but not if there are several
/// words: that would be the keyword of another version control system.
fn expand_ident(content: &[u8], id: &str) -> Option<Vec<u8>> {
    map_ident(content, |text| {
        let foreign = text
            .strip_prefix(b": ")
            .and_then(|words| Some((words.iter().position(|&b| b == b' ')?, words.len())))
            .is_some_and(|(space, len)| space + 1 < len);
        (!foreign).then(|| Cow::Owned(alloc::format!(": {id} ").into_bytes()))
    })
}

// ---- encodings -----------------------------------------------------------------

const BOM_LE: [u8; 2] = [0xff, 0xfe];
const BOM_BE: [u8; 2] = [0xfe, 0xff];

/// The encodings known besides UTF-8.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
    /// Either byte order, which a mark at the beginning tells.
    Utf16,
    /// This byte order (whether it is little-endian), and no mark.
    Utf16Without(bool),
    /// This byte order, and a mark.
    Utf16With(bool),
}

fn is_utf8(name: &[u8]) -> bool {
    [&b"UTF-8"[..], b"UTF8"]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
}

impl Encoding {
    fn by_name(name: &[u8]) -> Option<Encoding> {
        let known: [(&[u8], Encoding); 8] = [
            (b"UTF-16", Encoding::Utf16),
            (b"UTF16", Encoding::Utf16),
            (b"UTF-16LE", Encoding::Utf16Without(true)),
            (b"UTF16LE", Encoding::Utf16Without(true)),
            (b"UTF-16BE", Encoding::Utf16Without(false)),
            (b"UTF16BE", Encoding::Utf16Without(false)),
            (b"UTF-16LE-BOM", Encoding::Utf16With(true)),
            (b"UTF-16BE-BOM", Encoding::Utf16With(false)),
        ];
        known
            .iter()
            .find(|(n, _)| name.eq_ignore_ascii_case(n))
            .map(|(_, e)| *e)
    }
}

fn is_utf32(name: &[u8]) -> bool {
    name.get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"UTF-32"))
        || name
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"UTF32"))
}

fn utf32_bom(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"UTF-32") || name.eq_ignore_ascii_case(b"UTF32")
}

/// Look up an exact label. Browser aliases such as Latin-1 for Windows-1252
/// would silently change data. Keep the UTF-16 encoder above because the
/// web's output encoding for UTF-16 is UTF-8.
fn charset(name: &[u8]) -> Option<&'static charcode::Encoding> {
    let enc = if name.eq_ignore_ascii_case(b"latin-1") {
        charcode::ISO_8859_1
    } else {
        charcode::Encoding::for_label_no_replacement(name).or_else(|| {
            let digits = [b"cp".as_slice(), b"windows-"].iter().find_map(|prefix| {
                let (head, tail) = name.split_at_checked(prefix.len())?;
                head.eq_ignore_ascii_case(prefix).then_some(tail)
            })?;
            let page = core::str::from_utf8(digits).ok()?.parse().ok()?;
            charcode::Encoding::for_windows_code_page_no_replacement(page)
        })?
    };
    (enc == enc.output_encoding()).then_some(enc)
}

// The web maps unused C1 positions in Windows code pages to control
// characters. Git's iconv rejects those positions in either direction.
fn valid_controls(enc: &charcode::Encoding, text: &str) -> bool {
    !enc.is_single_byte()
        || !enc.name().starts_with("windows-")
        || !text.chars().any(|c| ('\u{80}'..='\u{9f}').contains(&c))
}

/// Decode an explicitly named charset without replacing malformed input.
/// A borrowed result always denotes the complete original buffer.
pub fn decode_text<'a>(name: &[u8], content: &'a [u8]) -> Option<Cow<'a, str>> {
    use charcode::{Bom, DecodeOptions, Malformed};
    let enc = charset(name)?;
    let options = DecodeOptions::new()
        .bom(Bom::Ignore)
        .malformed(Malformed::Fail);
    let (text, _, _) = enc.try_decode(content, options).ok()?;
    valid_controls(enc, &text).then_some(text)
}

fn decode<'a>(
    name: &[u8],
    content: &'a [u8],
) -> core::result::Result<Cow<'a, [u8]>, EncodingProblemKind> {
    use EncodingProblemKind::*;
    let Some(encoding) = Encoding::by_name(name) else {
        let (name, bytes) = if is_utf32(name) {
            let marked = match content {
                [0xff, 0xfe, 0, 0, ..] => Some(&b"UTF-32LE"[..]),
                [0, 0, 0xfe, 0xff, ..] => Some(&b"UTF-32BE"[..]),
                _ => None,
            };
            match (utf32_bom(name), marked) {
                (true, None) => return Err(MissingBom),
                (true, Some(label)) => (label, &content[4..]),
                (false, Some(_)) => return Err(ProhibitedBom),
                _ => (name, content),
            }
        } else {
            (name, content)
        };
        return match decode_text(name, bytes).ok_or(ToUtf8)? {
            Cow::Borrowed(_) if bytes.len() == content.len() => Ok(Cow::Borrowed(content)),
            text => Ok(Cow::Owned(text.into_owned().into_bytes())),
        };
    };
    let mark = match content {
        [0xff, 0xfe, ..] => Some(true),
        [0xfe, 0xff, ..] => Some(false),
        _ => None,
    };
    let little = match (encoding, mark) {
        (Encoding::Utf16, None) => return Err(EncodingProblemKind::MissingBom),
        (Encoding::Utf16Without(_), Some(_)) => return Err(EncodingProblemKind::ProhibitedBom),
        (_, Some(little)) => little,
        (Encoding::Utf16Without(little) | Encoding::Utf16With(little), None) => little,
    };
    let text = if mark.is_some() {
        &content[2..]
    } else {
        content
    };
    if text.len() % 2 != 0 {
        return Err(EncodingProblemKind::ToUtf8);
    }
    let units = text.as_chunks().0.iter().map(|unit| match little {
        true => u16::from_le_bytes(*unit),
        false => u16::from_be_bytes(*unit),
    });
    char::decode_utf16(units)
        .collect::<core::result::Result<String, _>>()
        .map(|s| Cow::Owned(s.into_bytes()))
        .map_err(|_| EncodingProblemKind::ToUtf8)
}

/// Converts `content` from UTF-8 to the encoding `name`. `None` if that is not
/// possible.
fn encode<'a>(name: &[u8], content: &'a [u8]) -> Option<Cow<'a, [u8]>> {
    let text = core::str::from_utf8(content).ok()?;
    let Some(encoding) = Encoding::by_name(name) else {
        if utf32_bom(name) {
            let mut out = Vec::with_capacity(4 + 4 * text.len());
            out.extend_from_slice(&0xfeff_u32.to_ne_bytes());
            for ch in text.chars() {
                out.extend_from_slice(&(ch as u32).to_ne_bytes());
            }
            return Some(Cow::Owned(out));
        }
        let enc = charset(name)?;
        if !valid_controls(enc, text) {
            return None;
        }
        let (bytes, _, _) = enc.encode(text).ok()?;
        return Some(bytes);
    };
    let mut out = Vec::with_capacity(2 * content.len() + 2);
    let little = match encoding {
        // git leaves the choice to `iconv`, which in the GNU C library takes the
        // order of the processor. Almost all are little-endian.
        Encoding::Utf16 => true,
        Encoding::Utf16Without(little) | Encoding::Utf16With(little) => little,
    };
    if !matches!(encoding, Encoding::Utf16Without(_)) {
        out.extend_from_slice(if little { &BOM_LE } else { &BOM_BE });
    }
    for unit in text.encode_utf16() {
        out.extend_from_slice(&match little {
            true => unit.to_le_bytes(),
            false => unit.to_be_bytes(),
        });
    }
    Some(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;

    fn settings(config: &str, native: Eol) -> ConvertSettings {
        let config = Config::parse(&alloc::format!("[core]\n{config}\n")).unwrap();
        ConvertSettings::from_config(&config, native).unwrap()
    }

    fn conversion(config: &str, native: Eol, attributes: &str) -> Conversion {
        let attributes = Attributes::parse(&alloc::format!("* {attributes}\n"));
        Conversion::new(&settings(config, native), &attributes, b"f").unwrap()
    }

    fn stored(c: &Conversion, content: &[u8]) -> Vec<u8> {
        c.to_repository(content.into(), &Storing::compare(b"f"))
            .unwrap()
            .into_owned()
    }

    fn written(c: &Conversion, content: &[u8]) -> Vec<u8> {
        c.to_work_tree(b"f", content.into(), "ID", &|_| {})
            .into_owned()
    }

    #[test]
    fn the_platform_decides_unless_something_else_does() {
        use Eol::{Crlf, Lf};
        // config, attributes, and the work tree's line ending on a platform with
        // LF, and one with CRLF; `None`: not converted.
        for (config, attributes, unix, windows) in [
            ("", "x", None, None),
            ("", "text", Some(Lf), Some(Crlf)),
            ("", "text=auto", Some(Lf), Some(Crlf)),
            ("", "crlf", Some(Lf), Some(Crlf)),
            ("eol=native", "text", Some(Lf), Some(Crlf)),
            ("eol=bogus", "text", Some(Lf), Some(Crlf)),
            ("eol=LF", "text", Some(Lf), Some(Lf)),
            ("eol=crlf", "text", Some(Crlf), Some(Crlf)),
            ("eol=crlf", "x", None, None),
            ("autocrlf=true", "x", Some(Crlf), Some(Crlf)),
            ("autocrlf=true\neol=lf", "text", Some(Crlf), Some(Crlf)),
            ("autocrlf=input\neol=crlf", "text", Some(Lf), Some(Lf)),
            ("autocrlf=true", "-text", None, None),
            ("autocrlf=true", "binary", None, None),
            ("autocrlf=true", "-crlf", None, None),
            ("autocrlf=true", "crlf=input", Some(Lf), Some(Lf)),
            ("autocrlf=true", "eol=lf", Some(Lf), Some(Lf)),
            ("", "eol=crlf", Some(Crlf), Some(Crlf)),
            ("", "-text eol=crlf", None, None),
            ("", "text=auto eol=crlf", Some(Crlf), Some(Crlf)),
            // `text` wins over its old name, if it is any known value.
            ("", "text -crlf", Some(Lf), Some(Crlf)),
            ("", "text=what -crlf", None, None),
        ] {
            for (native, expected) in [(Lf, unix), (Crlf, windows)] {
                let c = conversion(config, native, attributes);
                let what = alloc::format!("{config:?} {attributes:?} {native:?}");
                assert_eq!(c.is_noop(), expected.is_none(), "{what}");
                let normalized: &[u8] = match expected {
                    None => b"a\r\n",
                    Some(_) => b"a\n",
                };
                assert_eq!(stored(&c, b"a\r\n"), normalized, "{what}");
                let out: &[u8] = match expected {
                    Some(Crlf) => b"a\r\n",
                    _ => b"a\n",
                };
                assert_eq!(written(&c, b"a\n"), out, "{what}");
            }
        }
        for bad in ["autocrlf=maybe", "safecrlf=maybe"] {
            let config = Config::parse(&alloc::format!("[core]\n{bad}\n")).unwrap();
            assert!(ConvertSettings::from_config(&config, Lf).is_err(), "{bad}");
        }
    }

    #[test]
    fn content_decides_about_auto() {
        let auto = conversion("", Eol::Crlf, "text=auto");
        let text = conversion("", Eol::Crlf, "text");
        let mut few = b"\x01".repeat(2);
        few.extend_from_slice(&b"x".repeat(256));
        few.extend_from_slice(b"\r\n");
        let mut many = b"\x01".repeat(3);
        many.extend_from_slice(&few[2..]);
        for (content, is_text) in [
            (&b"a\r\n"[..], true),
            (b"a\0\r\n", false),
            (b"a\r\n\x1a", true),
            (b"a\x1a\r\n", false),
            (b"a\r\n\r", false),
            (b"\t\x08\x0c\x1b\r\n", true),
            (b"\x7f\r\n", false),
            (b"\xff\xfe\r\n", true),
            (&few, true),
            (&many, false),
        ] {
            let lf = without_crlf(content);
            let expected = if is_text { &lf[..] } else { content };
            assert_eq!(stored(&auto, content), expected, "{content:?}");
            assert_eq!(stored(&text, content), lf, "{content:?}");
            let expected = if is_text { content } else { &lf[..] };
            assert_eq!(written(&auto, &lf), expected, "{content:?}");
            assert_eq!(written(&text, &lf), content, "{content:?}");
        }
        // A mix is made uniform only if it is known to be text.
        assert_eq!(written(&auto, b"a\r\nb\n"), b"a\r\nb\n");
        assert_eq!(written(&text, b"a\r\nb\n"), b"a\r\nb\r\n");
        assert_eq!(stored(&text, b"a\r\r\nb\rc"), b"a\r\nb\rc");
    }

    #[test]
    fn crlf_in_the_index_is_kept() {
        for (attributes, kept) in [("text=auto", true), ("text", false)] {
            let c = conversion("", Eol::Lf, attributes);
            for in_index in [false, true] {
                let answer = || Ok(in_index);
                let how = Storing {
                    crlf_in_index: Some(&answer),
                    ..Storing::compare(b"f")
                };
                let out = c.to_repository(b"a\r\n"[..].into(), &how).unwrap();
                assert_eq!(out.len() == 3, kept && in_index, "{attributes}");
            }
        }
        assert!(has_crlf_lines(b"a\r\nb\n"));
        assert!(!has_crlf_lines(b"a\n"));
        assert!(!has_crlf_lines(b"a\r\n\0"));
    }

    #[test]
    fn line_endings_that_do_not_survive_are_reported() {
        use EolChange::{CrlfToLf, LfToCrlf};
        for (config, content, expected) in [
            ("autocrlf=true", &b"a\n"[..], Some(LfToCrlf)),
            ("autocrlf=true", b"a\r\n", None),
            ("autocrlf=true", b"a\r\nb\n", Some(LfToCrlf)),
            ("autocrlf=true", b"a\0\n", None),
            ("autocrlf=true", b"a", None),
            ("autocrlf=input", b"a\n", None),
            ("autocrlf=input", b"a\r\n", Some(CrlfToLf)),
            ("autocrlf=input", b"a\r\nb\n", Some(CrlfToLf)),
        ] {
            let c = conversion(config, Eol::Lf, "x");
            for safe_crlf in [SafeCrlf::Off, SafeCrlf::Warn, SafeCrlf::Fail] {
                let seen = RefCell::new(Vec::new());
                let notice = |n| seen.borrow_mut().push(n);
                let how = Storing {
                    safe_crlf,
                    notice: &notice,
                    ..Storing::compare(b"f")
                };
                let result = c.to_repository(content.into(), &how);
                let what = alloc::format!("{config} {content:?} {safe_crlf:?}");
                let (path, seen) = (b"f".to_vec(), seen.take());
                match expected {
                    Some(change) if safe_crlf == SafeCrlf::Fail => {
                        let error = ConversionError::LineEndings { path, change };
                        assert_eq!(result, Err(error.into()), "{what}");
                    }
                    Some(change) if safe_crlf == SafeCrlf::Warn => {
                        let warning = ConversionNotice::LineEndings { path, change };
                        assert_eq!(seen, [warning], "{what}");
                    }
                    _ => assert!(result.is_ok() && seen.is_empty(), "{what}"),
                }
            }
        }
    }

    #[test]
    fn ident_keywords() {
        let c = conversion("", Eol::Lf, "ident");
        // blob, checked out, and staged
        for (blob, out, back) in [
            ("$Id$", "$Id: ID $", "$Id$"),
            ("x $Id$ $Id$$Id$", "x $Id: ID $ $Id: ID $$Id: ID $", "="),
            ("$Id: a $", "$Id: ID $", "$Id$"),
            ("$Id:a b c$", "$Id: ID $", "$Id$"),
            ("$Id: a b $", "$Id: a b $", "$Id$"),
            ("$Id:   $", "$Id:   $", "$Id$"),
            ("$Id: x\n$ $Id$", "$Id: x\n$ $Id: ID $", "="),
            ("$Id: $Id$ $", "$Id: ID $Id$ $", "$Id$Id$ $"),
            ("$id$ $Idx$ $Id", "=", "="),
        ] {
            let same = |s: &'static str| if s == "=" { blob } else { s };
            assert_eq!(written(&c, blob.as_bytes()), same(out).as_bytes(), "{blob}");
            assert_eq!(stored(&c, blob.as_bytes()), same(back).as_bytes(), "{blob}");
        }
        assert!(conversion("", Eol::Lf, "ident=x").is_noop());
    }

    #[test]
    fn encodings() {
        let text = "h\u{e9}\u{1f600}\n".as_bytes();
        for (name, start) in [
            ("UTF-16", &b"\xff\xfeh\0"[..]),
            ("utf-16le", b"h\0"),
            ("UTF-16BE", b"\0h"),
            ("UTF-16LE-BOM", b"\xff\xfeh\0"),
            ("UTF-16BE-BOM", b"\xfe\xff\0h"),
        ] {
            let c = conversion("", Eol::Lf, &alloc::format!("working-tree-encoding={name}"));
            let out = written(&c, text);
            assert!(out.starts_with(start), "{name}: {out:?}");
            assert_eq!(stored(&c, &out), text, "{name}");
            assert_eq!(written(&c, b""), b"", "{name}");
        }
        assert!(conversion("", Eol::Lf, "working-tree-encoding=utf8").is_noop());

        // What cannot be converted is an error only if it is to be stored.
        use EncodingProblemKind::*;
        for (name, content, kind) in [
            ("UTF-16", &b"a\0"[..], MissingBom),
            ("UTF-16LE", b"\xff\xfea\0", ProhibitedBom),
            ("UTF-16", b"\xff\xfea", ToUtf8),
            ("UTF-16BE", b"\xd8\0\0a", ToUtf8),
            ("UNKNOWN-CHARSET", b"a", ToUtf8),
        ] {
            let c = conversion("", Eol::Lf, &alloc::format!("working-tree-encoding={name}"));
            assert_eq!(stored(&c, content), content);
            let how = Storing {
                write: true,
                ..Storing::compare(b"f")
            };
            match c.to_repository(content.into(), &how) {
                Err(Error::Conversion(e)) => match *e {
                    ConversionError::Encoding(p) => assert_eq!(p.kind, kind, "{name}"),
                    e => panic!("{e}"),
                },
                other => panic!("{name}: {other:?}"),
            }
        }
        let attributes = Attributes::parse("* working-tree-encoding\n");
        assert!(Conversion::new(&settings("", Eol::Lf), &attributes, b"f").is_err());
    }
}
