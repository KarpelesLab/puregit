//! Pathspecs: how commands are told which paths to act on.
//!
//! A pathspec is what git commands take after `--`: a path (which stands for
//! everything beneath it if it is a directory), a wildcard pattern, or either
//! with *magic* in front. This module implements the language described under
//! "pathspec" in `gitglossary(7)`:
//!
//! - `*`, `?`, `[...]` and `\x` are wildcards. By default `*`, `?` and classes
//!   match `/` too, so `*.c` selects C files at any depth;
//! - `:(top)` or `:/` — from the work-tree root, not the current directory;
//! - `:(exclude)`, `:!` or `:^` — paths to leave out of what the others select;
//! - `:(literal)` — no wildcards;
//! - `:(glob)` — `*` and `?` do not match `/`, and `**` spans directories;
//! - `:(icase)` — ASCII case is ignored;
//! - `:` alone — the current directory.
//!
//! The long forms combine: `:(top,icase)readme*`. `:(attr:...)` is not
//! supported and is refused.
//!
//! Whether or not a pathspec has wildcards, it first of all names the path it
//! spells: `[z]` matches a file named `[z]` as well as one named `z`.
//!
//! # Use
//!
//! A command that takes paths relative to a directory (`prefix`, empty at the
//! work-tree root, or else ending in `/`) parses them all at once and then asks
//! about each repository path it comes across:
//!
//! ```
//! use puregit::pathspec::Pathspec;
//!
//! let spec = Pathspec::parse(b"src/", [&b"*.rs"[..], b":!bin", b":/README.md"]).unwrap();
//! assert!(spec.matches(b"src/lib.rs"));
//! assert!(spec.matches(b"src/object/tree.rs"));
//! assert!(spec.matches(b"README.md"));
//! assert!(!spec.matches(b"src/bin/git.rs"));
//! assert!(!spec.matches(b"tests/all.rs"));
//!
//! // No pathspec at all selects everything.
//! assert!(Pathspec::default().matches(b"any/path"));
//! ```
//!
//! [`Pathspec::items`] gives access to the single elements, for telling the
//! user which of them matched nothing. A caller that resolves paths in its own
//! way (to accept absolute ones, say) builds the elements itself with
//! [`Magic::split`] and [`PathspecItem::new`].

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::ignore::match_class;

/// Why an argument is not a valid pathspec. Displayed in git's words. Every
/// variant holds the argument as given.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathspecError {
    /// An empty argument.
    Empty,
    /// `:(...` without the closing parenthesis.
    Unterminated(Vec<u8>),
    /// An unknown word in `:(...)`.
    InvalidMagic {
        /// The word.
        magic: Vec<u8>,
        /// The whole argument.
        arg: Vec<u8>,
    },
    /// A punctuation character after `:` that is reserved, but has no meaning.
    UnimplementedMagic {
        /// The character.
        magic: char,
        /// The whole argument.
        arg: Vec<u8>,
    },
    /// Magic git has and this module does not (`attr`).
    UnsupportedMagic {
        /// The word.
        magic: Vec<u8>,
        /// The whole argument.
        arg: Vec<u8>,
    },
    /// Both `literal` and `glob`.
    Incompatible(Vec<u8>),
    /// A path that leads out of the work tree.
    Outside(Vec<u8>),
}

impl fmt::Display for PathspecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        match self {
            PathspecError::Empty => f.write_str(
                "empty string is not a valid pathspec. please use . instead if you meant \
                 to match all paths",
            ),
            PathspecError::Unterminated(arg) => write!(
                f,
                "Missing ')' at the end of pathspec magic in '{}'",
                s(arg)
            ),
            PathspecError::InvalidMagic { magic, arg } => {
                write!(f, "Invalid pathspec magic '{}' in '{}'", s(magic), s(arg))
            }
            PathspecError::UnimplementedMagic { magic, arg } => {
                write!(f, "Unimplemented pathspec magic '{magic}' in '{}'", s(arg))
            }
            PathspecError::UnsupportedMagic { magic, arg } => {
                write!(
                    f,
                    "Unsupported pathspec magic '{}' in '{}'",
                    s(magic),
                    s(arg)
                )
            }
            PathspecError::Incompatible(arg) => {
                write!(f, "{}: 'literal' and 'glob' are incompatible", s(arg))
            }
            PathspecError::Outside(arg) => write!(f, "'{}' is outside repository", s(arg)),
        }
    }
}

impl core::error::Error for PathspecError {}

/// The magic an element starts with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Magic {
    /// `:(top)`, `:/`: relative to the work-tree root.
    pub top: bool,
    /// `:(exclude)`, `:!`, `:^`: what it matches is left out.
    pub exclude: bool,
    /// `:(literal)`: wildcards are ordinary characters.
    pub literal: bool,
    /// `:(glob)`: wildcards do not match `/`, except `**`.
    pub glob: bool,
    /// `:(icase)`: ASCII case is ignored.
    pub icase: bool,
}

impl Magic {
    /// Takes the magic off an argument: returns it with the path that follows.
    ///
    /// An argument without magic is all path. The path may be empty, as in
    /// `:/` or a lone `:`: it is then the directory the element is relative to.
    pub fn split(arg: &[u8]) -> Result<(Magic, &[u8]), PathspecError> {
        let mut magic = Magic::default();
        if arg.is_empty() {
            return Err(PathspecError::Empty);
        }
        let Some(mut rest) = arg.strip_prefix(b":") else {
            return Ok((magic, arg));
        };
        if let Some(list) = rest.strip_prefix(b"(") {
            let end = list.iter().position(|&b| b == b')');
            for word in list[..end.unwrap_or(list.len())].split(|&b| b == b',') {
                match word {
                    b"" => {}
                    b"top" => magic.top = true,
                    b"exclude" => magic.exclude = true,
                    b"literal" => magic.literal = true,
                    b"glob" => magic.glob = true,
                    b"icase" => magic.icase = true,
                    word => {
                        let (magic, arg) = (word.to_vec(), arg.to_vec());
                        return Err(if word.starts_with(b"attr:") {
                            PathspecError::UnsupportedMagic { magic, arg }
                        } else {
                            PathspecError::InvalidMagic { magic, arg }
                        });
                    }
                }
            }
            let end = end.ok_or_else(|| PathspecError::Unterminated(arg.to_vec()))?;
            if magic.literal && magic.glob {
                return Err(PathspecError::Incompatible(arg.to_vec()));
            }
            return Ok((magic, &list[end + 1..]));
        }
        // The short form: any number of mnemonics, ended by a `:` or by the
        // first character that could not be one.
        while let Some((&c, after)) = rest.split_first() {
            match c {
                b'/' => magic.top = true,
                b'!' | b'^' => magic.exclude = true,
                b':' => return Ok((magic, after)),
                b'"' | b'#' | b'%' | b'&' | b'\'' | b',' | b'-' | b';' | b'<' | b'=' | b'>'
                | b'@' | b'_' | b'`' | b'~' => {
                    return Err(PathspecError::UnimplementedMagic {
                        magic: c as char,
                        arg: arg.to_vec(),
                    });
                }
                _ => break,
            }
            rest = after;
        }
        Ok((magic, rest))
    }
}

/// Resolves `path`, relative to the directory `prefix` (empty for the root), to
/// a repository path: without `.`, `..` or empty components, but keeping a
/// trailing `/` (or adding one after a final `.` or `..`), which says that the
/// path must be a directory. The work-tree root is the empty path.
///
/// Also returns how many leading bytes of the result come from `prefix` rather
/// than from `path`; [`PathspecItem::new`] wants to know. `None` if the path
/// leads out of the work tree. `..` is resolved textually, so the result never
/// depends on what a symbolic link along the way points at.
pub fn normalize(prefix: &[u8], path: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut comps: Vec<&[u8]> = prefix
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .collect();
    let mut kept = comps.len();
    for c in path.split(|&b| b == b'/') {
        match c {
            b"" | b"." => {}
            b".." => {
                comps.pop()?;
                kept = kept.min(comps.len());
            }
            c => comps.push(c),
        }
    }
    let kept: usize = comps[..kept].iter().map(|c| c.len() + 1).sum();
    let mut out = comps.join(&b'/');
    let last = path.rsplit(|&b| b == b'/').next().unwrap_or(b"");
    if !out.is_empty() && matches!(last, b"" | b"." | b"..") {
        out.push(b'/');
    }
    let kept = kept.min(out.len());
    Some((out, kept))
}

/// How an element matches a path, from the loosest to the closest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MatchKind {
    /// The element names a directory the path lies in.
    Beneath,
    /// The path fits the element's wildcards.
    Wildcard,
    /// The element is the very name of the path.
    Exact,
}

/// One element of a [`Pathspec`].
#[derive(Debug, Clone)]
pub struct PathspecItem {
    original: Vec<u8>,
    magic: Magic,
    /// The repository path (or pattern) it stands for.
    path: Vec<u8>,
    /// How much of `path` is the directory the element was relative to. That
    /// part is always taken literally, whatever the magic.
    fixed: usize,
    /// The compiled `path[fixed..]`, if it has wildcards.
    pattern: Option<Pattern>,
}

impl PathspecItem {
    /// Makes an element of its parts: the argument as the user gave it, its
    /// `magic` (see [`Magic::split`]), and the repository path that the rest of
    /// it stands for, of which the first `fixed` bytes were not in the argument
    /// but come from the current directory (see [`normalize`]).
    ///
    /// The path is taken as it is. git does not resolve `..` and the like in
    /// one with `top` magic, so such a path simply matches nothing.
    pub fn new(original: &[u8], magic: Magic, path: Vec<u8>, fixed: usize) -> PathspecItem {
        let fixed = fixed.min(path.len());
        let wild = !magic.literal && path[fixed..].iter().any(|&b| is_wildcard(b));
        PathspecItem {
            original: original.to_vec(),
            magic,
            pattern: wild.then(|| Pattern::compile(&path[fixed..], magic)),
            path,
            fixed,
        }
    }

    /// The argument as the user gave it, for messages.
    pub fn original(&self) -> &[u8] {
        &self.original
    }

    /// The magic it has.
    pub fn magic(&self) -> Magic {
        self.magic
    }

    /// The repository path or pattern it stands for. A trailing `/` says that
    /// it must be a directory; the work-tree root is the empty path.
    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// Whether this names exactly one path (and what is beneath it): it has no
    /// wildcards, and does not ignore case.
    pub fn is_plain(&self) -> bool {
        self.pattern.is_none() && !self.magic.icase
    }

    /// How this element, taken for itself, matches a repository path. Whether
    /// it is an `exclude` one makes no difference here.
    ///
    /// A directory may be asked about with a trailing `/`. That is not what a
    /// file of the same name is asked about with: `dir/` never matches a file.
    pub fn matches(&self, path: &[u8]) -> Option<MatchKind> {
        let (fixed, spec) = self.path.split_at(self.fixed);
        let text = path.strip_prefix(fixed)?;
        if spec.is_empty() {
            return Some(MatchKind::Beneath);
        }
        if let Some((head, rest)) = text.split_at_checked(spec.len())
            && same(head, spec, self.magic.icase)
        {
            if rest.is_empty() {
                return Some(MatchKind::Exact);
            }
            if spec.ends_with(b"/") || rest[0] == b'/' {
                return Some(MatchKind::Beneath);
            }
        }
        let pattern = self.pattern.as_ref()?;
        pattern.matches(text).then_some(MatchKind::Wildcard)
    }

    /// Whether a path beneath the directory `dir` could match, going by what
    /// comes before the first wildcard. See [`Pathspec::may_match_beneath`].
    fn may_match_beneath(&self, dir: &[u8]) -> bool {
        let stem = match &self.pattern {
            Some(_) => {
                let wild = self.path[self.fixed..].iter().position(|&b| is_wildcard(b));
                &self.path[..self.fixed + wild.unwrap_or(0)]
            }
            None => &self.path[..],
        };
        let stem = stem.strip_suffix(b"/").unwrap_or(stem);
        let n = stem.len().min(dir.len());
        same(&stem[..n], &dir[..n], self.magic.icase)
    }
}

/// A list of pathspec elements: a path is selected if one of them matches it
/// and no `exclude` one does. See the [module docs](self).
///
/// Without any element, everything is selected. With `exclude` ones only,
/// everything else is; a command may restrict that to a directory with
/// [`or_beneath`](Pathspec::or_beneath).
#[derive(Debug, Clone, Default)]
pub struct Pathspec {
    items: Vec<PathspecItem>,
    /// Where to look if no element says what to include.
    default_dir: Vec<u8>,
}

impl Pathspec {
    /// Parses the arguments `args`, relative to the directory `prefix` (empty
    /// for the work-tree root).
    pub fn parse<'a, I>(prefix: &[u8], args: I) -> Result<Pathspec, PathspecError>
    where
        I: IntoIterator<Item = &'a [u8]>,
    {
        let mut items = Vec::new();
        for arg in args {
            let (magic, path) = Magic::split(arg)?;
            let (path, fixed) = if magic.top {
                (path.to_vec(), 0)
            } else {
                normalize(prefix, path).ok_or_else(|| PathspecError::Outside(arg.to_vec()))?
            };
            items.push(PathspecItem::new(arg, magic, path, fixed));
        }
        Ok(Pathspec::from_items(items))
    }

    /// Makes a pathspec of elements already parsed.
    pub fn from_items(items: Vec<PathspecItem>) -> Pathspec {
        Pathspec {
            items,
            default_dir: Vec::new(),
        }
    }

    /// Selects only what is beneath the directory `dir` when no element says
    /// what to include: `git ls-files` does that with the current directory,
    /// where most commands act on the whole work tree.
    pub fn or_beneath(mut self, dir: &[u8]) -> Pathspec {
        self.default_dir = dir.to_vec();
        if !self.default_dir.is_empty() && !self.default_dir.ends_with(b"/") {
            self.default_dir.push(b'/');
        }
        self
    }

    /// Whether there are no elements.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The elements, in order.
    pub fn items(&self) -> &[PathspecItem] {
        &self.items
    }

    /// The elements that select paths, as opposed to the `exclude` ones.
    pub fn included(&self) -> impl Iterator<Item = &PathspecItem> {
        self.items.iter().filter(|i| !i.magic.exclude)
    }

    /// Whether `path` (repository-relative; a directory may end in `/`) is
    /// selected.
    pub fn matches(&self, path: &[u8]) -> bool {
        let mut any = false;
        let mut included = false;
        for item in self.included() {
            any = true;
            included |= item.matches(path).is_some();
        }
        if !any {
            included = path.starts_with(&self.default_dir);
        }
        included && !self.excludes(path)
    }

    /// Whether an `exclude` element matches `path`.
    pub fn excludes(&self, path: &[u8]) -> bool {
        let mut excluded = self.items.iter().filter(|i| i.magic.exclude);
        excluded.any(|i| i.matches(path).is_some())
    }

    /// Whether anything beneath the directory `dir` (without a trailing `/`)
    /// could be selected, for skipping whole directories when walking a tree.
    /// This may say yes in vain, but if it says no there is nothing.
    pub fn may_match_beneath(&self, dir: &[u8]) -> bool {
        let mut included = self.included().peekable();
        if included.peek().is_none() {
            let n = self.default_dir.len().min(dir.len());
            return self.default_dir[..n] == dir[..n];
        }
        included.any(|i| i.may_match_beneath(dir))
    }
}

/// Whether a byte makes a pathspec one with wildcards.
fn is_wildcard(b: u8) -> bool {
    matches!(b, b'*' | b'?' | b'[' | b'\\')
}

/// Whether two byte strings are the same, ASCII case aside if `icase`.
fn same(a: &[u8], b: &[u8], icase: bool) -> bool {
    if icase {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// A compiled wildcard pattern.
///
/// The segment matcher of [`crate::ignore`] is for one component at a time.
/// Pathspecs need wildcards that cross `/`, so a
/// pattern is matched here against the whole path; only the language of the
/// `[...]` classes is shared.
#[derive(Debug, Clone)]
struct Pattern {
    /// `None` for a malformed pattern, which matches nothing.
    tokens: Option<Vec<Token>>,
    icase: bool,
    /// Whether `?` and classes match a `/`.
    any_slash: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// This very byte.
    Byte(u8),
    /// `?`.
    One,
    /// `[...]`, with the brackets.
    Class(Vec<u8>),
    /// Any run of bytes, `/` among them if `slash`.
    Run { slash: bool },
    /// `**/`: any number of whole directories, none included.
    Dirs,
}

impl Pattern {
    fn compile(pat: &[u8], magic: Magic) -> Pattern {
        Pattern {
            tokens: Pattern::tokens(pat, magic.glob),
            icase: magic.icase,
            any_slash: !magic.glob,
        }
    }

    fn tokens(pat: &[u8], glob: bool) -> Option<Vec<Token>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < pat.len() {
            match pat[i] {
                b'*' => {
                    let start = i;
                    while pat.get(i) == Some(&b'*') {
                        i += 1;
                    }
                    // `**` is special only as a whole component.
                    let whole = i - start >= 2
                        && (start == 0 || pat[start - 1] == b'/')
                        && matches!(pat.get(i), None | Some(b'/'));
                    if glob && whole && i < pat.len() {
                        i += 1;
                        out.push(Token::Dirs);
                    } else {
                        let slash = !glob || whole;
                        out.push(Token::Run { slash });
                    }
                    continue;
                }
                b'?' => out.push(Token::One),
                b'[' => {
                    // Whether a class is well-formed does not depend on the
                    // byte it is tried on.
                    let (_, len) = match_class(&pat[i..], 0, false)?;
                    out.push(Token::Class(pat[i..i + len].to_vec()));
                    i += len;
                    continue;
                }
                b'\\' => {
                    i += 1;
                    out.push(Token::Byte(*pat.get(i)?));
                }
                b => out.push(Token::Byte(b)),
            }
            i += 1;
        }
        Some(out)
    }

    /// Matches all of `text`. This follows every way the pattern could match at
    /// once, so it takes time proportional to pattern × text at worst, however
    /// many `*` there are.
    fn matches(&self, text: &[u8]) -> bool {
        let Some(tokens) = &self.tokens else {
            return false;
        };
        /// Marks the token `i` as the next to match, and those after it too as
        /// long as they can match nothing at all.
        fn enter(tokens: &[Token], state: &mut [bool], mut i: usize) {
            while !core::mem::replace(&mut state[i], true)
                && matches!(tokens.get(i), Some(Token::Run { .. } | Token::Dirs))
            {
                i += 1;
            }
        }
        let mut now = alloc::vec![false; tokens.len() + 1];
        let mut next = now.clone();
        enter(tokens, &mut now, 0);
        for &c in text {
            next.fill(false);
            for (i, token) in tokens.iter().enumerate().filter(|(i, _)| now[*i]) {
                match token {
                    Token::Run { slash } if *slash || c != b'/' => enter(tokens, &mut next, i),
                    Token::Run { .. } => {}
                    // Within a directory's name the rest cannot begin yet.
                    Token::Dirs if c == b'/' => enter(tokens, &mut next, i),
                    Token::Dirs => next[i] = true,
                    token if self.matches_byte(token, c) => enter(tokens, &mut next, i + 1),
                    _ => {}
                }
            }
            core::mem::swap(&mut now, &mut next);
        }
        now[tokens.len()]
    }

    /// Whether a token that takes exactly one byte takes `c`.
    fn matches_byte(&self, token: &Token, c: u8) -> bool {
        match token {
            Token::Byte(b) => same(&[*b], &[c], self.icase),
            _ if c == b'/' && !self.any_slash => false,
            Token::Class(class) => {
                let c = if self.icase {
                    c.to_ascii_lowercase()
                } else {
                    c
                };
                match_class(class, c, self.icase).is_some_and(|(yes, _)| yes)
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    /// The paths of a small repository.
    const PATHS: &[&str] = &[
        ":c",
        "D.C",
        "Dir/F",
        "[q",
        "[z]",
        "a.c",
        "b.c",
        "d/a.c",
        "d/s/a.txt",
        "d/s/b.c",
        "d[s]/k",
        "e/f",
        "w*/k",
        "wx",
        "x*y",
        "xzy",
        "z",
    ];

    fn spec(prefix: &str, args: &[&str]) -> Pathspec {
        Pathspec::parse(prefix.as_bytes(), args.iter().map(|a| a.as_bytes())).unwrap()
    }

    /// What `args` select, from the directory `prefix`.
    fn select(prefix: &str, args: &[&str]) -> Vec<&'static str> {
        let spec = spec(prefix, args);
        let paths = PATHS.iter().filter(|p| spec.matches(p.as_bytes()));
        for p in paths.clone() {
            for (i, _) in p.match_indices('/') {
                assert!(spec.may_match_beneath(&p.as_bytes()[..i]), "{args:?} {p}");
            }
        }
        paths.copied().collect()
    }

    fn message(arg: &str) -> String {
        let args = [arg.as_bytes()];
        Pathspec::parse(b"d/", args).unwrap_err().to_string()
    }

    #[test]
    fn plain_paths_and_directories() {
        assert_eq!(select("", &[]), PATHS);
        assert_eq!(select("", &["a.c", "e"]), ["a.c", "e/f"]);
        assert_eq!(select("", &["a.c/"]), [""; 0]);
        assert_eq!(select("d/", &["."]), ["d/a.c", "d/s/a.txt", "d/s/b.c"]);
        assert_eq!(select("d/", &[":"]), select("d/", &["."]));
        assert_eq!(
            select("d/", &["../a.c", "s/"]),
            ["a.c", "d/s/a.txt", "d/s/b.c"]
        );
        assert_eq!(select("d/s/", &["../..//./e/"]), ["e/f"]);
        assert_eq!(select("", &["d/"]), select("", &["d"]));
    }

    #[test]
    fn default_wildcards_cross_directories() {
        assert_eq!(select("", &["*.c"]), ["a.c", "b.c", "d/a.c", "d/s/b.c"]);
        assert_eq!(select("d/", &["*.c"]), ["d/a.c", "d/s/b.c"]);
        assert_eq!(select("", &["d?s?b.c"]), ["d/s/b.c"]);
        assert_eq!(select("", &["d[/]a.c"]), ["d/a.c"]);
        assert_eq!(select("", &["d[!x]a.c"]), ["d/a.c"]);
        // A pattern must match the whole path, not just its directory.
        assert_eq!(select("", &["d/[s]"]), [""; 0]);
        assert_eq!(select("", &["e?"]), [""; 0]);
        // What it spells literally counts as well.
        assert_eq!(select("", &["[z]"]), ["[z]", "z"]);
        assert_eq!(select("", &["[q"]), ["[q"]);
        assert_eq!(select("", &["d[s]"]), ["d[s]/k"]);
        assert_eq!(select("", &["w*"]), ["w*/k", "wx"]);
        assert_eq!(select("", &["w*/"]), ["w*/k"]);
        // Escapes, and a pattern ending in one.
        assert_eq!(select("", &["x\\*y"]), ["x*y"]);
        assert_eq!(select("", &["\\a.c"]), ["a.c"]);
        assert_eq!(select("", &["a.c\\"]), [""; 0]);
    }

    #[test]
    fn literal_magic() {
        assert_eq!(select("", &[":(literal)w*"]), ["w*/k"]);
        assert_eq!(select("", &[":(literal)*.c"]), [""; 0]);
        // The current directory never is a pattern.
        assert_eq!(select("w*/", &["k"]), ["w*/k"]);
        assert_eq!(select("d[s]/", &["*"]), ["d[s]/k"]);
    }

    #[test]
    fn glob_magic() {
        assert_eq!(select("", &[":(glob)*.c"]), ["a.c", "b.c"]);
        assert_eq!(select("", &[":(glob)**/*.c"]), select("", &["*.c"]));
        assert_eq!(select("", &[":(glob)d/**"]), select("", &["d"]));
        assert_eq!(select("", &[":(glob)d/***"]), select("", &["d"]));
        assert_eq!(select("", &[":(glob)d/**/b.c"]), ["d/s/b.c"]);
        assert_eq!(select("", &[":(glob)d/**/a.c"]), ["d/a.c"]);
        assert_eq!(select("", &[":(glob)**"]), PATHS);
        // Not a whole component: like a single star.
        assert_eq!(select("", &[":(glob)**b.c"]), ["b.c"]);
        assert_eq!(select("", &[":(glob)d/**b.c"]), [""; 0]);
        assert_eq!(select("", &[":(glob)d?a.c", ":(glob)d[/]a.c"]), [""; 0]);
        assert_eq!(select("d/", &[":(glob)*"]), ["d/a.c"]);
        assert_eq!(select("d/", &[":(glob)**/b.c"]), ["d/s/b.c"]);
        // `**/` takes whole directory names only.
        let any = spec("", &[":(glob)**/b"]);
        assert!(any.matches(b"b") && any.matches(b"x/y/b"));
        assert!(!any.matches(b"xb") && !any.matches(b"x/yb"));
    }

    #[test]
    fn icase_magic() {
        assert_eq!(select("", &[":(icase)DIR"]), ["Dir/F"]);
        assert_eq!(select("", &[":(icase)D/A.C"]), ["d/a.c"]);
        assert_eq!(select("", &[":(icase,glob)*.C"]), ["D.C", "a.c", "b.c"]);
        assert_eq!(select("", &[":(icase)[[:upper:]]"]), ["z"]);
        assert_eq!(select("", &[":(icase)[X-Z]"]), ["z"]);
        // git's own way with classes: a single capital letter in one matches
        // nothing, so this excludes nothing either.
        assert_eq!(select("", &[":(icase)[D]*"]), [""; 0]);
        assert_eq!(select("", &[":(icase)[!D]*"]), PATHS);
        // Not for the current directory.
        assert_eq!(select("D/", &[":(icase)A.C"]), [""; 0]);
        assert_eq!(select("d/", &[":(icase)A.C"]), ["d/a.c"]);
        assert_eq!(select("D/", &[":(icase)../D/A.C"]), ["d/a.c"]);
    }

    #[test]
    fn exclusion() {
        assert_eq!(select("", &["d", ":!d/s"]), ["d/a.c"]);
        assert_eq!(select("", &[":^d/s", "d"]), ["d/a.c"]);
        assert_eq!(select("", &["d", ":(exclude)*.c"]), ["d/s/a.txt"]);
        assert_eq!(select("", &[":!d", "d"]), [""; 0]);
        assert_eq!(select("", &[":!"]), [""; 0]);
        // Only exclusions: from the whole tree, or a directory of it.
        let only = [":!d*", ":!*[xqz]*", ":(exclude,icase)D*"];
        assert_eq!(select("", &only), [":c", "a.c", "b.c", "e/f", "w*/k"]);
        let below = spec("d/", &[":!s"]).or_beneath(b"d");
        assert!(below.matches(b"d/a.c"));
        assert!(!below.matches(b"d/s/b.c") && !below.matches(b"a.c"));
        assert!(below.may_match_beneath(b"d") && !below.may_match_beneath(b"e"));
        assert!(spec("d/", &[":!s"]).matches(b"a.c"));
    }

    #[test]
    fn top_magic() {
        assert_eq!(select("d/", &[":/a.c"]), ["a.c"]);
        assert_eq!(select("d/", &[":/:a.c"]), ["a.c"]);
        assert_eq!(select("d/", &[":(top)a.c"]), ["a.c"]);
        assert_eq!(select("d/", &[":/"]), PATHS);
        assert_eq!(select("d/", &[".", ":/!d/s"]), ["d/a.c"]);
        assert_eq!(select("d/", &[".", ":!/d/s"]), ["d/a.c"]);
        // Such a path is not tidied up.
        for arg in [":/..", ":/./a.c", ":/d//a.c", ":(top)/a.c"] {
            assert_eq!(select("d/", &[arg]), [""; 0], "{arg}");
        }
    }

    #[test]
    fn magic_syntax() {
        assert_eq!(select("", &[":()a.c"]), ["a.c"]);
        assert_eq!(select("", &[":(top,,icase)A.C"]), ["a.c"]);
        // `:c` is `c`; the file `:c` needs a way around.
        assert_eq!(select("", &[":c"]), [""; 0]);
        for arg in ["./:c", "\\:c", "::c", ":(literal):c"] {
            let want = if arg == "::c" { &[][..] } else { &[":c"][..] };
            assert_eq!(select("", &[arg]), want, "{arg}");
        }
        assert_eq!(
            message(":(foo)x"),
            "Invalid pathspec magic 'foo' in ':(foo)x'"
        );
        assert_eq!(message(":(TOP"), "Invalid pathspec magic 'TOP' in ':(TOP'");
        assert_eq!(
            message(":(top"),
            "Missing ')' at the end of pathspec magic in ':(top'"
        );
        assert_eq!(message(":@x"), "Unimplemented pathspec magic '@' in ':@x'");
        assert_eq!(
            message(":(glob,literal)x"),
            ":(glob,literal)x: 'literal' and 'glob' are incompatible"
        );
        assert!(message(":(attr:x)a").starts_with("Unsupported"));
        assert!(message("").starts_with("empty string is not a valid pathspec"));
        assert!(message("../../x").ends_with("is outside repository"));
    }

    #[test]
    fn kinds_of_match() {
        let kind = |arg: &str, path: &str| spec("", &[arg]).items()[0].matches(path.as_bytes());
        assert_eq!(kind("d", "d/a"), Some(MatchKind::Beneath));
        assert_eq!(kind(".", "d"), Some(MatchKind::Beneath));
        assert_eq!(kind("d*", "d/a"), Some(MatchKind::Wildcard));
        assert_eq!(kind("d*", "d*/a"), Some(MatchKind::Beneath));
        assert_eq!(kind("d*", "d*"), Some(MatchKind::Exact));
        assert_eq!(kind("d/", "d/"), Some(MatchKind::Exact));
        assert_eq!(kind("d/", "d"), None);
        assert_eq!(kind("d", "dx"), None);
        assert_eq!(kind(":!d", "d"), Some(MatchKind::Exact));
    }

    #[test]
    fn walks_can_skip_directories() {
        let s = spec("", &["src/obj*", ":(icase)DOC/x"]);
        for (dir, may) in [
            ("src", true),
            ("src/object", true),
            ("src/bin", false),
            ("doc", true),
            ("tests", false),
        ] {
            assert_eq!(s.may_match_beneath(dir.as_bytes()), may, "{dir}");
        }
    }

    #[test]
    fn many_stars_take_no_time() {
        let pat = "*a".repeat(200) + "b";
        let text = "a".repeat(5000);
        assert!(!spec("", &[&pat]).matches(text.as_bytes()));
        let globs = String::from(":(glob)") + &"**/a*/".repeat(50) + "b";
        assert!(!spec("", &[&globs]).matches("a/".repeat(500).as_bytes()));
    }
}
