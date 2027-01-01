//! `.gitattributes` matching.
//!
//! Git LFS marks paths with a `.gitattributes` entry like
//! `*.psd filter=lfs diff=lfs merge=lfs -text`. [`Attributes`] compiles such
//! rules, from any number of files, and answers what an attribute — for LFS,
//! `filter` — is for a given path, following `gitattributes(5)`:
//!
//! - a line is a pattern followed by blank-separated attributes: `name` (set),
//!   `-name` (unset), `!name` (back to unspecified) and `name=value`. A pattern
//!   may be written as a C-style `"quoted string"`. Lines starting with `#` are
//!   comments;
//! - for each attribute, the **last** matching line that mentions it wins, and
//!   within a line its last mention. Add sources lowest precedence first:
//!   `core.attributesFile`, the root `.gitattributes`, deeper ones (a parent
//!   before its children), then `$GIT_DIR/info/attributes`;
//! - `[attr]name attributes...` defines a macro: a path on which `name` is set
//!   gets those attributes too. `binary` (`-diff -merge -text`) is built in.
//!   Macros are honoured only in the files that are not in a subdirectory.
//!
//! Patterns are those of `gitignore(5)` and share its matcher
//! ([`crate::ignore`]), with these differences: a `!pattern` is not allowed
//! (the line is ignored), and a pattern matching a directory says nothing about
//! the files in it — so `assets/` covers no file at all, and `assets/**` is how
//! to name everything below it.
//!
//! A line git rejects (an invalid attribute name, 2048 bytes or more) is
//! skipped whole. Matching is case-sensitive unless
//! [`Attributes::set_ignore_case`] says otherwise (`core.ignoreCase`); names and
//! values of attributes always are.
//!
//! This module is pure (`no_std`); `Repository::lfs_attributes` finds and reads
//! the files.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::ignore::{Case, PathPattern, components};

/// Lines this long or longer are ignored, as git does.
const MAX_LINE: usize = 2048;

/// What starts a macro definition line.
const MACRO_PREFIX: &[u8] = b"[attr]";

/// The state of one attribute for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributeValue {
    /// No rule mentions it, or the deciding one says `!name`.
    Unspecified,
    /// `name`: set.
    Set,
    /// `-name`: unset.
    Unset,
    /// `name=value`.
    Value(Vec<u8>),
}

/// `(name, state)`, in the order written.
type Assignments = Vec<(Vec<u8>, AttributeValue)>;

/// Compiled gitattributes rules.
#[derive(Debug, Clone, Default)]
pub struct Attributes {
    /// Pattern lines, lowest precedence first: a later match overrides an
    /// earlier one.
    rules: Vec<(PathPattern, Assignments)>,
    /// Macro definitions; the last definition of a name replaces the others,
    /// wherever it stands relative to the lines using it.
    macros: BTreeMap<Vec<u8>, Assignments>,
    case: Case,
    /// First mention of each attribute, for the order of check-attr --all.
    order: BTreeMap<Vec<u8>, usize>,
}

/// One meaningful line of an attributes file.
enum Line<'a> {
    /// `[attr]name attributes...`
    Macro(&'a [u8]),
    /// `pattern attributes...`
    Pattern(&'a [u8]),
}

impl Attributes {
    /// Parses the text of a root-level `.gitattributes`.
    pub fn parse(text: &str) -> Attributes {
        let mut attrs = Attributes::default();
        attrs.add_bytes(text.as_bytes());
        attrs
    }

    /// Sets whether patterns disregard the case of ASCII letters
    /// (`core.ignoreCase`), for the rules already added and those to come. See
    /// [`Ignore::set_ignore_case`](crate::ignore::Ignore::set_ignore_case).
    pub fn set_ignore_case(&mut self, ignore_case: bool) {
        self.set_case(Case {
            fold_patterns: ignore_case,
            fold_dirs: ignore_case,
        });
    }

    pub(crate) fn set_case(&mut self, case: Case) {
        self.case = case;
    }

    /// Appends the rules of a root-level attributes file: the work-tree root's
    /// `.gitattributes`, `core.attributesFile` or `info/attributes`. They take
    /// precedence over everything added before.
    pub fn add_bytes(&mut self, data: &[u8]) {
        self.add_bytes_in(b"", data);
    }

    /// Appends the rules of the `.gitattributes` found in directory `dir` (a
    /// repository-relative, `/`-separated path; empty for the root). They only
    /// apply to paths beneath `dir`, and anchor there. As in git, macro
    /// definitions are ignored unless `dir` is the root.
    pub fn add_bytes_in(&mut self, dir: &[u8], data: &[u8]) {
        let base: Vec<Vec<u8>> = components(dir).map(<[u8]>::to_vec).collect();
        let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
        for line in data.split(|&b| b == b'\n') {
            self.add_line(&base, line);
        }
    }

    /// Compiles and appends one line (a no-op for blanks, comments and lines
    /// git would reject).
    fn add_line(&mut self, base: &[Vec<u8>], raw: &[u8]) {
        // To git a line is a C string: it stops at a NUL.
        let line = raw.split(|&b| b == 0).next().unwrap_or_default();
        if line.len() >= MAX_LINE {
            return;
        }
        let line = skip_blanks(line);
        if line.is_empty() || line[0] == b'#' {
            return;
        }
        let unquoted;
        let (head, rest) = match unquote_c(line) {
            Some((name, rest)) => {
                unquoted = name;
                (&unquoted[..], rest)
            }
            // Not quoted, or not validly so: the first word, as is.
            None => next_word(line),
        };
        let kind = match head.strip_prefix(MACRO_PREFIX) {
            Some(name) if !name.is_empty() => Line::Macro(name),
            _ => Line::Pattern(head),
        };
        // One bad attribute name voids the whole line.
        let Some(assignments) = parse_assignments(rest) else {
            return;
        };
        match kind {
            Line::Macro(name) => {
                if base.is_empty() && is_valid_name(name) {
                    self.record(Some(name), &assignments);
                    self.macros.insert(name.to_vec(), assignments);
                }
            }
            Line::Pattern(pattern) => {
                if pattern.first() != Some(&b'!')
                    && let Some(pattern) = PathPattern::compile(base, pattern)
                {
                    self.record(None, &assignments);
                    self.rules.push((pattern, assignments));
                }
            }
        }
    }

    fn record(&mut self, name: Option<&[u8]>, assignments: &Assignments) {
        for key in name
            .into_iter()
            .chain(assignments.iter().map(|(key, _)| key.as_slice()))
        {
            if !self.order.contains_key(key)
                && !matches!(key, b"binary" | b"diff" | b"merge" | b"text")
            {
                self.order.insert(key.to_vec(), self.order.len());
            }
        }
    }

    /// Attribute names in Git's declaration order, including those of the
    /// built-in binary macro. For `check-attr --all`, skip names whose value
    /// is unspecified for the path.
    pub fn names(&self) -> Vec<&str> {
        let mut names = alloc::vec!["binary", "diff", "merge", "text"];
        names.resize(4 + self.order.len(), "");
        for (key, &i) in &self.order {
            names[4 + i] = core::str::from_utf8(key).expect("validated ASCII attribute name");
        }
        names
    }

    /// Look up an arbitrary number of attributes in a single rule traversal.
    /// Results follow the input order, including duplicate names.
    pub fn get_many(&self, path: &[u8], names: &[&str]) -> Vec<AttributeValue> {
        let decided = self.decide(path, names);
        names
            .iter()
            .map(|name| {
                decided
                    .get(name.as_bytes())
                    .map_or(AttributeValue::Unspecified, |v| (*v).clone())
            })
            .collect()
    }

    /// Whether no rule has any bearing on LFS (none mentions `filter`), so
    /// that [`is_lfs`](Self::is_lfs) is false for every path.
    pub fn is_empty(&self) -> bool {
        !self.mentions(&["filter"])
    }

    /// Whether any rule may decide one of the attributes `names`: if not, all of
    /// them are unspecified for every path.
    pub(crate) fn mentions(&self, names: &[&str]) -> bool {
        let is = |name: &[u8]| {
            // The built-in macro.
            let binary =
                name == b"binary" && ["text", "merge", "diff"].iter().any(|n| names.contains(n));
            binary || names.iter().any(|n| n.as_bytes() == name)
        };
        (self.rules.iter().map(|(_, a)| a))
            .chain(self.macros.values())
            .flatten()
            .any(|(name, _)| is(name))
    }

    /// Whether the file at `path` (relative, `/`-separated bytes) is
    /// LFS-tracked: whether its `filter` attribute is `lfs`.
    pub fn is_lfs(&self, path: &[u8]) -> bool {
        matches!(self.get(path, "filter"), AttributeValue::Value(v) if v == b"lfs")
    }

    /// The state of attribute `name` for the file at `path` (relative,
    /// `/`-separated bytes), as `git check-attr <name> -- <path>` reports it.
    pub fn get(&self, path: &[u8], name: &str) -> AttributeValue {
        let [value] = self.get_each(path, [name]);
        value
    }

    /// The states of several attributes (all different) for the file at `path`,
    /// found in one go.
    pub(crate) fn get_each<const N: usize>(
        &self,
        path: &[u8],
        names: [&str; N],
    ) -> [AttributeValue; N] {
        let decided = self.decide(path, &names);
        names.map(|name| match decided.get(name.as_bytes()) {
            Some(value) => (*value).clone(),
            None => AttributeValue::Unspecified,
        })
    }

    fn decide(&self, path: &[u8], names: &[&str]) -> BTreeMap<&[u8], &AttributeValue> {
        let comps: Vec<&[u8]> = components(path).collect();
        // From the highest precedence down, the first mention of an attribute
        // decides it. Attributes other than `names` matter too: whether a macro
        // is expanded depends on whether something already decided the macro's
        // own attribute (a later `-m` cancels an earlier `m`).
        let mut decided: BTreeMap<&[u8], &AttributeValue> = BTreeMap::new();
        let mut missing = names.len();
        'rules: for (pattern, assignments) in self.rules.iter().rev() {
            if !pattern.matches(&comps, false, self.case) {
                continue;
            }
            // Macros expand in place, depth first. The explicit stack is
            // bounded (each macro expands at most once per query), where
            // recursion would let a hostile file choose its depth.
            let mut stack = alloc::vec![assignments.iter().rev()];
            while let Some(top) = stack.last_mut() {
                let Some((attr, value)) = top.next() else {
                    stack.pop();
                    continue;
                };
                if decided.contains_key(&attr[..]) {
                    continue;
                }
                decided.insert(attr, value);
                missing -= usize::from(names.iter().any(|n| n.as_bytes() == attr));
                if *value == AttributeValue::Set {
                    if let Some(body) = self.macros.get(attr) {
                        stack.push(body.iter().rev());
                    } else if attr == b"binary" {
                        // The built-in macro, unless redefined.
                        for unset in ["text", "merge", "diff"] {
                            if !decided.contains_key(unset.as_bytes()) {
                                decided.insert(unset.as_bytes(), &AttributeValue::Unset);
                                missing -= usize::from(names.contains(&unset));
                            }
                        }
                    }
                }
                if missing == 0 {
                    break 'rules;
                }
            }
        }
        decided
    }
}

/// The bytes that separate words on a line (the CR of a CRLF file included).
fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r')
}

fn skip_blanks(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&b| is_blank(b)).count();
    &s[n..]
}

/// Splits `s` after its first word.
fn next_word(s: &[u8]) -> (&[u8], &[u8]) {
    s.split_at(s.iter().position(|&b| is_blank(b)).unwrap_or(s.len()))
}

/// Parses the attribute list of a line; `None` if a name in it is invalid.
fn parse_assignments(mut rest: &[u8]) -> Option<Assignments> {
    let mut out = Vec::new();
    loop {
        rest = skip_blanks(rest);
        if rest.is_empty() {
            return Some(out);
        }
        let (word, tail) = next_word(rest);
        rest = tail;
        let (prefix, word) = match word[0] {
            c @ (b'-' | b'!') => (Some(c), &word[1..]),
            _ => (None, word),
        };
        let (name, value) = match word.iter().position(|&b| b == b'=') {
            Some(at) => (&word[..at], Some(&word[at + 1..])),
            None => (word, None),
        };
        if !is_valid_name(name) {
            return None;
        }
        // With a prefix, a value is accepted and ignored.
        let value = match (prefix, value) {
            (Some(b'-'), _) => AttributeValue::Unset,
            (Some(_), _) => AttributeValue::Unspecified,
            (None, Some(v)) => AttributeValue::Value(v.to_vec()),
            (None, None) => AttributeValue::Set,
        };
        out.push((name.to_vec(), value));
    }
}

/// Whether `name` may name an attribute: letters, digits, `-`, `.` and `_`, not
/// starting with `-`, and outside git's reserved `builtin_` namespace.
pub fn is_valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name[0] != b'-'
        && !name.starts_with(b"builtin_")
        && name
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

/// Decodes the C-style quoted string `s` starts with, returning it and what
/// follows the closing quote. `None` if `s` does not start with a well-formed
/// one (an unknown escape, no closing quote).
pub fn unquote_c(s: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut out = Vec::new();
    let mut i = 1;
    if s.first() != Some(&b'"') {
        return None;
    }
    loop {
        let c = *s.get(i)?;
        i += 1;
        if c == b'"' {
            return Some((out, &s[i..]));
        }
        if c != b'\\' {
            out.push(c);
            continue;
        }
        let e = *s.get(i)?;
        i += 1;
        out.push(match e {
            b'a' => 0x07,
            b'b' => 0x08,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 0x0b,
            b'f' => 0x0c,
            b'r' => b'\r',
            b'"' | b'\\' => e,
            // Exactly three octal digits, up to `\377`.
            b'0'..=b'3' => {
                let mut v = e - b'0';
                for _ in 0..2 {
                    let d = *s.get(i)?;
                    if !(b'0'..=b'7').contains(&d) {
                        return None;
                    }
                    v = v * 8 + (d - b'0');
                    i += 1;
                }
                v
            }
            _ => return None,
        });
    }
}

/// Writes `pattern` the way `git lfs track` puts it in `.gitattributes`: a
/// space becomes `[[:space:]]`, and `#` and `\` are escaped with a backslash;
/// glob characters stay active. A leading `./` is dropped.
///
/// Two inputs `git lfs track` writes unusably are escaped here as well: a tab
/// or newline (also `[[:space:]]`), and a leading `"`, which would otherwise
/// read as a quoted pattern.
#[cfg(any(feature = "std", test))]
pub(crate) fn escape_tracked_pattern(pattern: &[u8]) -> Vec<u8> {
    let pattern = pattern.strip_prefix(b"./").unwrap_or(pattern);
    let mut out = Vec::with_capacity(pattern.len());
    for (i, &b) in pattern.iter().enumerate() {
        match b {
            b' ' | b'\t' | b'\n' | b'\r' => out.extend_from_slice(b"[[:space:]]"),
            b'#' | b'\\' => out.extend_from_slice(&[b'\\', b]),
            b'"' if i == 0 => out.extend_from_slice(b"\\\""),
            _ => out.push(b),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_pattern() {
        let a = Attributes::parse("*.bin filter=lfs diff=lfs merge=lfs -text\n");
        assert!(a.is_lfs(b"a.bin"));
        assert!(a.is_lfs(b"sub/dir/big.bin"));
        assert!(!a.is_lfs(b"a.txt"));
        assert_eq!(a.get(b"a.bin", "text"), AttributeValue::Unset);
        assert_eq!(a.get(b"a.bin", "other"), AttributeValue::Unspecified);
    }

    #[test]
    fn anchored_and_negation() {
        let a = Attributes::parse("assets/** filter=lfs\nassets/small.txt -filter\n# comment\n");
        assert!(a.is_lfs(b"assets/img/photo.png"));
        assert!(!a.is_lfs(b"assets/small.txt")); // negated by the later rule
        assert!(!a.is_lfs(b"src/main.rs"));
    }

    #[test]
    fn stars_stay_within_a_component_and_directories_do_not_propagate() {
        let a = Attributes::parse("a/*.x filter=lfs\ndir filter=lfs\nsub/ filter=lfs\n");
        assert!(a.is_lfs(b"a/f.x"));
        assert!(!a.is_lfs(b"a/b/f.x"));
        assert!(a.is_lfs(b"dir"));
        assert!(!a.is_lfs(b"dir/f"));
        assert!(!a.is_lfs(b"sub/f"));
    }

    #[test]
    fn nested_files_scope_and_override() {
        let mut a = Attributes::default();
        a.add_bytes(b"*.x filter=lfs\n");
        a.add_bytes_in(b"sub", b"/a.x -filter\n[attr]m filter=lfs\n*.y m\n");
        assert!(a.is_lfs(b"a.x"));
        assert!(!a.is_lfs(b"sub/a.x"));
        assert!(a.is_lfs(b"sub/deep/a.x"));
        assert!(!a.is_lfs(b"sub/a.y")); // no macros in a subdirectory
    }

    #[test]
    fn every_form_of_filter_overrides() {
        for other in ["-filter", "!filter", "filter=other", "filter=", "filter"] {
            let a = Attributes::parse(&alloc::format!("* filter=lfs\n*.t {other}\n"));
            assert!(a.is_lfs(b"a"));
            assert!(!a.is_lfs(b"a.t"), "{other}");
            let a = Attributes::parse(&alloc::format!("*.t {other}\n* filter=lfs\n"));
            assert!(a.is_lfs(b"a.t"), "{other}");
        }
    }

    #[test]
    fn macros() {
        let lfs = |text: &str| Attributes::parse(text).is_lfs(b"a.x");
        // Defined after use, and the last definition wins.
        assert!(lfs("*.x m\n[attr]m filter=q\n[attr]m filter=lfs\n"));
        assert!(lfs("[attr]m n\n[attr]n filter=lfs\n*.x m\n"));
        // Only a macro that ends up *set* expands.
        for off in ["-m", "!m", "m=1"] {
            assert!(!lfs(&alloc::format!(
                "[attr]m filter=lfs\n*.x m\n*.x {off}\n"
            )));
        }
        // Within a line, the later mention wins, expansion included.
        assert!(!lfs("[attr]m filter=lfs\n*.x m -filter\n"));
        assert!(lfs("[attr]m filter=lfs\n*.x -filter m\n"));
        // Self-reference terminates.
        assert!(lfs("[attr]m n\n[attr]n m filter=lfs\n*.x m\n"));
        let a = Attributes::parse("*.x binary\n*.y diff binary\n*.z binary diff\n");
        assert_eq!(a.get(b"a.x", "diff"), AttributeValue::Unset);
        assert_eq!(a.get(b"a.y", "diff"), AttributeValue::Unset);
        assert_eq!(a.get(b"a.z", "diff"), AttributeValue::Set);
        assert_eq!(a.get(b"a.z", "filter"), AttributeValue::Unspecified);
    }

    #[test]
    fn a_long_macro_chain_does_not_overflow_the_stack() {
        let mut text = alloc::string::String::from("*.x m0\n[attr]m200000 filter=lfs\n");
        for i in 0..200_000 {
            text.push_str(&alloc::format!("[attr]m{i} m{}\n", i + 1));
        }
        assert!(Attributes::parse(&text).is_lfs(b"a.x"));
    }

    #[test]
    fn quoting_and_rejected_lines() {
        let a = Attributes::parse("\"a \\303\\251\\t\" filter=lfs\n");
        assert!(a.is_lfs("a \u{e9}\t".as_bytes()));
        assert!(Attributes::parse("\"a filter=lfs\n").is_lfs(b"\"a"));
        for bad in [
            "!a filter=lfs",
            "\"!a\" filter=lfs",
            "* filter=lfs b@d",
            "* filter=lfs builtin_x",
            "* filter=lfs --x",
            "#a filter=lfs",
            &alloc::format!("* filter=lfs {}", "a".repeat(MAX_LINE)),
        ] {
            assert!(!Attributes::parse(bad).is_lfs(b"a"), "{bad}");
        }
        assert!(Attributes::parse("\u{feff}  *.x\tfilter=lfs\r\n").is_lfs(b"a.x"));
        assert!(Attributes::parse("\\!a filter=lfs").is_lfs(b"!a"));
    }

    #[test]
    fn is_empty_is_about_filter_rules() {
        assert!(Attributes::default().is_empty());
        assert!(Attributes::parse("*.txt text\n[attr]m -diff\n").is_empty());
        assert!(!Attributes::parse("* -filter\n").is_empty());
        assert!(!Attributes::parse("[attr]m filter=lfs\n* m\n").is_empty());
    }

    #[test]
    fn tracked_patterns_are_escaped_and_match() {
        let esc = |p: &str| {
            alloc::string::String::from_utf8(escape_tracked_pattern(p.as_bytes())).unwrap()
        };
        assert_eq!(esc("*.psd"), "*.psd");
        assert_eq!(esc("./a b.bin"), "a[[:space:]]b.bin");
        assert_eq!(esc("#x"), "\\#x");
        assert_eq!(esc("a\\b"), "a\\\\b");
        for name in ["a b.bin", "#x", "a\\b", "\"q\"", "tab\there", "nl\nhere"] {
            let a = Attributes::parse(&alloc::format!("{} filter=lfs", esc(name)));
            assert!(a.is_lfs(name.as_bytes()), "{name:?}");
        }
    }
}
