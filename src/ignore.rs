//! Gitignore matching.
//!
//! [`Ignore`] compiles an ordered set of exclude patterns — from
//! `core.excludesFile`, `.git/info/exclude`, and every `.gitignore` in the work
//! tree — and decides whether a repository-relative path is ignored. It follows
//! git's semantics (`gitignore(5)`):
//!
//! - blank lines and `#` comments are skipped; a trailing run of unescaped
//!   spaces is trimmed (`\ ` keeps one), and `\#` / `\!` escape a literal
//!   leading `#` / `!`;
//! - a leading `!` negates (re-includes) — the **last** matching pattern wins;
//! - a trailing `/` restricts the pattern to directories;
//! - a leading `/` — or any interior `/` — anchors the pattern to the directory
//!   of the file it came from; an otherwise slash-free pattern floats and matches
//!   a basename at any depth below that directory;
//! - `*` and `?` match within a single path component, `[...]` is a character
//!   class (`[a-z]`, `[!x]`, `[[:space:]]`), and `**` spans whole components
//!   (`**/foo`, `a/**/b`, `foo/**`). A malformed pattern (an unterminated `[`,
//!   an unknown `[:class:]`, a trailing `\`) matches nothing.
//!
//! **Case.** Matching is case-sensitive unless [`Ignore::set_ignore_case`] says
//! otherwise, which is what `core.ignoreCase` stands for. As in git only ASCII
//! letters are folded.
//!
//! The compiled form of one pattern, `PathPattern`, is shared with
//! [`crate::lfs::attributes`]: `gitattributes(5)` patterns are the same
//! language, minus negation and the ancestor-directory rule.
//!
//! **Per-directory files.** Patterns added with [`Ignore::add_bytes_in`] are
//! scoped to that directory: they only apply to paths beneath it and anchor
//! there, exactly like a nested `.gitignore`. Because the last match wins, add
//! sources lowest-precedence first — `core.excludesFile`, then
//! `info/exclude`, then the root `.gitignore`, then deeper `.gitignore` files
//! (a parent before its children); the std loader `crate::status::load_ignore`
//! does this.
//!
//! **Excluded directories.** As in git, a path is ignored when *any* of its
//! ancestor directories is ignored, and no `!` rule can re-include a file
//! inside an excluded directory (git never even descends into one). Query
//! files with [`Ignore::is_ignored`] and directories with
//! [`Ignore::is_ignored_dir`] — a `build/` rule matches the directory `build`
//! itself, but not a regular file named `build`.

use alloc::vec::Vec;

/// A compiled ordered set of gitignore patterns.
#[derive(Debug, Clone, Default)]
pub struct Ignore {
    patterns: Vec<Pattern>,
    case: Case,
}

/// Which comparisons disregard the case of ASCII letters.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Case {
    /// A pattern against a path: `core.ignoreCase`.
    pub(crate) fold_patterns: bool,
    /// The directory a file of patterns was found in against the leading
    /// directories of a path. Git has no rule for this: it opens the ignore
    /// file by way of the path asked about, so `Sub/.gitignore` applies to
    /// `sub/f` exactly if the *file system* takes the two for the same.
    pub(crate) fold_dirs: bool,
}

#[derive(Debug, Clone)]
struct Pattern {
    /// `!`-prefixed: a match re-includes rather than ignores.
    negated: bool,
    /// What it matches.
    path: PathPattern,
}

/// One compiled path pattern, as ignore files and `.gitattributes` share it:
/// everything but what a match *means* (and, for ignore rules, the `!`).
#[derive(Debug, Clone)]
pub(crate) struct PathPattern {
    /// Trailing `/`: matches directories only.
    dir_only: bool,
    /// Leading or interior `/`: anchored to `base`.
    anchored: bool,
    /// The components of the directory whose file held this pattern (empty for
    /// the work-tree root's file and for the ones outside the work tree, such
    /// as `info/exclude` and `core.excludesFile`).
    base: Vec<Vec<u8>>,
    /// The `/`-separated pattern tokens (a token may be `**`).
    toks: Vec<Vec<u8>>,
}

impl Ignore {
    /// An empty ignore set (ignores nothing).
    pub fn new() -> Self {
        Ignore {
            patterns: Vec::new(),
            case: Case::default(),
        }
    }

    /// Sets whether matching disregards the case of ASCII letters
    /// (`core.ignoreCase`), for the patterns already added and those to come.
    /// The directory names given to [`add_bytes_in`](Self::add_bytes_in) are
    /// then compared that way too.
    pub fn set_ignore_case(&mut self, ignore_case: bool) {
        self.set_case(Case {
            fold_patterns: ignore_case,
            fold_dirs: ignore_case,
        });
    }

    pub(crate) fn set_case(&mut self, case: Case) {
        self.case = case;
    }

    /// Appends every pattern of a root-level ignore file (the work-tree root
    /// `.gitignore`, `.git/info/exclude`, or `core.excludesFile`).
    pub fn add_bytes(&mut self, data: &[u8]) {
        self.add_bytes_in(b"", data);
    }

    /// Appends every pattern of the `.gitignore` found in directory `dir` (a
    /// repository-relative, `/`-separated path; empty for the root). Its
    /// patterns only apply to paths beneath `dir` and anchor there.
    pub fn add_bytes_in(&mut self, dir: &[u8], data: &[u8]) {
        let base: Vec<Vec<u8>> = components(dir).map(|c| c.to_vec()).collect();
        for line in data.split(|&b| b == b'\n') {
            self.add_line(&base, line);
        }
    }

    /// Compiles and appends a single pattern line (a no-op for blanks/comments).
    fn add_line(&mut self, base: &[Vec<u8>], raw: &[u8]) {
        let mut line = raw;
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        // Trim a trailing run of spaces, as git does — but a backslash-escaped
        // space (`\ `) is kept.
        while line.last() == Some(&b' ') && !ends_escaped(&line[..line.len() - 1]) {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() || line[0] == b'#' {
            return;
        }

        let mut negated = false;
        if line[0] == b'!' {
            negated = true;
            line = &line[1..];
        }
        if let Some(path) = PathPattern::compile(base, line) {
            self.patterns.push(Pattern { negated, path });
        }
    }

    /// Whether the set contains no patterns.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether the **file** at `path` (repository-relative, `/`-separated) is
    /// ignored — by a pattern matching it, or because one of its ancestor
    /// directories is ignored. Directory-only (`foo/`) patterns never match the
    /// file itself.
    pub fn is_ignored(&self, path: &[u8]) -> bool {
        self.is_path_ignored(path, false)
    }

    /// Whether the **directory** at `path` is ignored (so everything beneath it
    /// is too). Unlike [`is_ignored`](Self::is_ignored), directory-only
    /// patterns (`build/`) match the path itself.
    pub fn is_ignored_dir(&self, path: &[u8]) -> bool {
        self.is_path_ignored(path, true)
    }

    /// Whether `path` is ignored, given whether it names a directory.
    pub fn is_path_ignored(&self, path: &[u8], is_dir: bool) -> bool {
        let comps: Vec<&[u8]> = components(path).collect();
        if comps.is_empty() {
            return false;
        }
        // An excluded ancestor directory excludes everything inside it, and no
        // later `!` rule can bring a child back (git never descends into it).
        for k in 1..comps.len() {
            if self.decide(&comps[..k], true) {
                return true;
            }
        }
        self.decide(&comps, is_dir)
    }

    /// Sparse-checkout rules search from the leaf up, stopping at the
    /// first level for which any pattern (positive or negative) applies.
    pub(crate) fn sparse_match(&self, path: &[u8]) -> bool {
        let parts: Vec<_> = components(path).collect();
        for end in (1..=parts.len()).rev() {
            if let Some(p) = self
                .patterns
                .iter()
                .rev()
                .find(|p| p.path.matches(&parts[..end], end != parts.len(), self.case))
            {
                return !p.negated;
            }
        }
        false
    }

    /// The last-match-wins verdict for exactly `comps` (ancestors not consulted).
    fn decide(&self, comps: &[&[u8]], is_dir: bool) -> bool {
        self.patterns
            .iter()
            .rev()
            .find(|p| p.path.matches(comps, is_dir, self.case))
            .is_some_and(|p| !p.negated)
    }
}

/// The non-empty `/`-separated components of a path.
pub(crate) fn components(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.split(|&b| b == b'/').filter(|s| !s.is_empty())
}

/// Whether `s` ends in an odd run of backslashes (so the next byte is escaped).
fn ends_escaped(s: &[u8]) -> bool {
    s.iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
}

/// Splits a pattern into its `/`-separated tokens. A `/` inside a character
/// class does not separate (it can never match either: a class matches one
/// byte of one component), and `\/` is just a `/`. Empty tokens (`a//b`) are
/// kept: no path component is empty, so such a pattern matches nothing.
fn split_tokens(pat: &[u8]) -> Vec<Vec<u8>> {
    let mut toks = Vec::new();
    let mut tok = Vec::new();
    // Cleared at the first malformed class: the pattern cannot match any more,
    // and looking again at every later `[` would be quadratic.
    let mut classes = true;
    let mut i = 0;
    while i < pat.len() {
        let len = match pat[i] {
            b'\\' if pat.get(i + 1) == Some(&b'/') => {
                i += 1;
                continue;
            }
            b'/' => {
                toks.push(core::mem::take(&mut tok));
                i += 1;
                continue;
            }
            b'\\' if i + 1 < pat.len() => 2,
            b'[' if classes => match match_class(&pat[i..], 0, false) {
                Some((_, len)) => len,
                None => {
                    classes = false;
                    1
                }
            },
            _ => 1,
        };
        tok.extend_from_slice(&pat[i..i + len]);
        i += len;
    }
    toks.push(tok);
    toks
}

/// Whether a whole token is `**`; git takes a longer run of stars (`***`) for
/// the same thing.
fn is_double_star(tok: &[u8]) -> bool {
    tok.len() >= 2 && tok.iter().all(|&b| b == b'*')
}

/// Matches a whole path against a glob, always anchored: `*` stays within a
/// component and `**` spans them. This is the matching of config conditions
/// (`includeIf`), where the pattern's leading `/` means nothing.
#[cfg(feature = "std")]
pub(crate) fn glob_path(pattern: &[u8], path: &[u8], fold: bool) -> bool {
    let pattern = PathPattern {
        dir_only: false,
        anchored: true,
        base: Vec::new(),
        toks: split_tokens(pattern.strip_prefix(b"/").unwrap_or(pattern)),
    };
    pattern.match_anchored(&components(path).collect::<Vec<_>>(), fold)
}

/// Match a URL, preserving empty fields such as the one after `https:`.
#[cfg(feature = "std")]
pub(crate) fn glob_url(pattern: &[u8], url: &[u8]) -> bool {
    PathPattern {
        dir_only: false,
        anchored: true,
        base: Vec::new(),
        toks: split_tokens(pattern),
    }
    .match_anchored(&url.split(|&b| b == b'/').collect::<Vec<_>>(), false)
}

impl PathPattern {
    /// Compiles one pattern (already stripped of comments, surrounding blanks
    /// and any `!`) found in the file of directory `base`. `None` if nothing
    /// is left to match (`/`).
    pub(crate) fn compile(base: &[Vec<u8>], pattern: &[u8]) -> Option<PathPattern> {
        let mut line = pattern;
        let mut dir_only = false;
        if line.last() == Some(&b'/') {
            dir_only = true;
            line = &line[..line.len() - 1];
        }
        let leading_slash = line.first() == Some(&b'/');
        if leading_slash {
            line = &line[1..];
        }
        if line.is_empty() {
            return None;
        }
        Some(PathPattern {
            dir_only,
            anchored: leading_slash || line.contains(&b'/'),
            base: base.to_vec(),
            toks: split_tokens(line),
        })
    }

    /// Whether this pattern matches exactly the path `comps` (a directory when
    /// `is_dir`).
    pub(crate) fn matches(&self, comps: &[&[u8]], is_dir: bool, case: Case) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        // Scope to the ignore file's directory: the path must lie beneath it.
        let b = self.base.len();
        let same = |x: &[u8], y: &[u8]| x == y || (case.fold_dirs && x.eq_ignore_ascii_case(y));
        if comps.len() <= b || !self.base.iter().zip(comps).all(|(x, y)| same(x, y)) {
            return false;
        }
        let rel = &comps[b..];
        if self.anchored {
            self.match_anchored(rel, case.fold_patterns)
        } else {
            // A floating pattern is one token matched against the basename.
            glob_seg(&self.toks[0], rel[rel.len() - 1], case.fold_patterns)
        }
    }

    /// Anchored match of the tokens against all of `comps`. A small
    /// reachability DP keeps `**` (zero or more components) linear in
    /// `tokens × components` instead of exponential backtracking.
    fn match_anchored(&self, comps: &[&[u8]], fold: bool) -> bool {
        // A trailing `/**` matches everything *inside* — one or more further
        // components — but not the directory itself.
        let trailing = self.toks.len() > 1 && is_double_star(&self.toks[self.toks.len() - 1]);
        let toks = if trailing {
            &self.toks[..self.toks.len() - 1]
        } else {
            &self.toks[..]
        };
        let c = comps.len();
        if !toks.iter().any(|token| is_double_star(token)) {
            return (if trailing {
                toks.len() < c
            } else {
                toks.len() == c
            }) && toks
                .iter()
                .zip(comps)
                .all(|(token, part)| glob_seg(token, part, fold));
        }
        // One row suffices. Each ordinary token advances exactly one step,
        // so a reverse scan reads each previous state before replacing it.
        let mut reach = alloc::vec![false; c + 1];
        reach[0] = true;
        for token in toks {
            if is_double_star(token) {
                let Some(first) = reach.iter().position(|&r| r) else {
                    return false;
                };
                reach[first..].fill(true);
            } else {
                for j in (0..c).rev() {
                    reach[j + 1] = reach[j] && glob_seg(token, comps[j], fold);
                }
                reach[0] = false;
            }
        }
        if trailing {
            reach[..c].contains(&true)
        } else {
            reach[c]
        }
    }
}

/// Globs a single path component: `*` spans any run of bytes, `?` one byte,
/// `[...]` one byte from a class, and `\x` a literal `x` (components never
/// contain `/`, so nothing crosses a separator). A malformed class or a
/// trailing `\` makes the pattern match nothing, as in git. Iterative
/// backtracking, O(pattern × text).
///
/// With `fold`, the case of ASCII letters is disregarded in git's own way: the
/// text is lowercased, and so are the letters of the pattern — but not an
/// escaped one (`\A` matches neither `A` nor `a`), nor those in a class (see
/// `match_class`).
pub fn glob_seg(pat: &[u8], text: &[u8], fold: bool) -> bool {
    let lower = |c: u8| if fold { c.to_ascii_lowercase() } else { c };
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star_p, mut star_t): (Option<usize>, usize) = (None, 0);
    while t < text.len() {
        let step = if p < pat.len() {
            match pat[p] {
                b'*' => None,
                b'?' => Some(p + 1),
                b'[' => match match_class(&pat[p..], lower(text[t]), fold) {
                    Some((true, len)) => Some(p + len),
                    Some((false, _)) => Some(usize::MAX),
                    // Malformed: no text can match.
                    None => return false,
                },
                b'\\' => match pat.get(p + 1) {
                    Some(&c) if c == lower(text[t]) => Some(p + 2),
                    Some(_) => Some(usize::MAX),
                    None => return false,
                },
                c => {
                    if lower(c) == lower(text[t]) {
                        Some(p + 1)
                    } else {
                        Some(usize::MAX)
                    }
                }
            }
        } else {
            Some(usize::MAX)
        };
        match step {
            None => {
                star_p = Some(p);
                star_t = t;
                p += 1;
            }
            Some(next) if next != usize::MAX => {
                p = next;
                t += 1;
            }
            Some(_) => match star_p {
                Some(sp) => {
                    p = sp + 1;
                    star_t += 1;
                    t = star_t;
                }
                None => return false,
            },
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// Matches byte `c` against the character class starting at `pat[0] == b'['`.
/// Returns `(matched, class_len)`, or `None` if the class is malformed:
/// unterminated, or naming an unknown `[:class:]` (this does not depend on
/// `c`). Supports negation (`[!…]` / `[^…]`), ranges (`a-z`), a leading literal
/// `]`, `\` escapes, and the POSIX classes (`[[:space:]]`, which is how
/// `git lfs track` writes a space). The low end of a range always matches, even
/// if the range is reversed (`[z-a]` matches `z`) — git does the same.
///
/// With `fold`, `c` is expected in lowercase. A range, and `[:upper:]`, then
/// also match it if they hold its uppercase form; a single letter does not
/// (`[A]` matches neither `A` nor `a`), as git has it.
pub(crate) fn match_class(pat: &[u8], c: u8, fold: bool) -> Option<(bool, usize)> {
    let upper = if fold { c.to_ascii_uppercase() } else { c };
    let mut i = 1;
    let negate = matches!(pat.get(i), Some(b'!') | Some(b'^'));
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    loop {
        let mut lo = *pat.get(i)?;
        if lo == b']' && !first {
            return Some((matched != negate, i + 1));
        }
        first = false;
        if lo == b'[' && pat.get(i + 1) == Some(&b':') {
            // `[:name:]` — or, if the next `]` is not preceded by a `:`, a
            // literal `[` followed by more of the enclosing class.
            let start = i + 2;
            let end = start + pat[start..].iter().position(|&b| b == b']')?;
            if end > start && pat[end - 1] == b':' {
                let name = &pat[start..end - 1];
                matched |= posix_class(name, c)? || posix_class(name, upper)?;
                i = end + 1;
                continue;
            }
        }
        if lo == b'\\' {
            i += 1;
            lo = *pat.get(i)?;
        }
        i += 1;
        if pat.get(i) == Some(&b'-') && pat.get(i + 1).is_some_and(|&b| b != b']') {
            let mut hi = pat[i + 1];
            i += 2;
            if hi == b'\\' {
                hi = *pat.get(i)?;
                i += 1;
            }
            if lo == c || (lo <= c && c <= hi) || (lo <= upper && upper <= hi) {
                matched = true;
            }
        } else if lo == c {
            matched = true;
        }
    }
}

/// Whether `c` is in the POSIX character class `name` (ASCII only, as in git);
/// `None` for an unknown name. As git has it, `space` is space, tab, LF and CR
/// only.
fn posix_class(name: &[u8], c: u8) -> Option<bool> {
    Some(match name {
        b"alnum" => c.is_ascii_alphanumeric(),
        b"alpha" => c.is_ascii_alphabetic(),
        b"blank" => matches!(c, b' ' | b'\t'),
        b"cntrl" => c.is_ascii_control(),
        b"digit" => c.is_ascii_digit(),
        b"graph" => c.is_ascii_graphic(),
        b"lower" => c.is_ascii_lowercase(),
        b"print" => c == b' ' || c.is_ascii_graphic(),
        b"punct" => c.is_ascii_punctuation(),
        b"space" => matches!(c, b' ' | b'\t' | b'\n' | b'\r'),
        b"upper" => c.is_ascii_uppercase(),
        b"xdigit" => c.is_ascii_hexdigit(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ig(rules: &str) -> Ignore {
        let mut i = Ignore::new();
        i.add_bytes(rules.as_bytes());
        i
    }

    #[test]
    fn ignore_case_folds_as_git_does() {
        let mut i = ig("*.LOG\n/Dir/F\n[A-C]1\n[A]2\n\\A3\n[[:upper:]]4\n\u{c9}\n");
        i.add_bytes_in(b"Sub", b"nested\n");
        assert!(!i.is_ignored(b"a.log") && !i.is_ignored(b"sub/nested"));
        i.set_ignore_case(true);
        for path in [
            "a.log",
            "A.Log",
            "dir/f",
            "DIR/F",
            "b1",
            "B1",
            "a4",
            "sub/NESTED",
            "\u{c9}",
        ] {
            assert!(i.is_ignored(path.as_bytes()), "{path}");
        }
        for path in ["d1", "a2", "A2", "a3", "A3", "14", "\u{e9}"] {
            assert!(!i.is_ignored(path.as_bytes()), "{path}");
        }
    }

    #[test]
    fn floating_basename_and_extension() {
        let i = ig("*.o\nfoo\n");
        assert!(i.is_ignored(b"a.o"));
        assert!(i.is_ignored(b"sub/dir/a.o"));
        assert!(i.is_ignored(b"foo"));
        assert!(i.is_ignored(b"x/foo"));
        assert!(!i.is_ignored(b"a.c"));
        assert!(!i.is_ignored(b"foobar"));
    }

    #[test]
    fn anchored_and_directory_only() {
        let i = ig("/build\ntarget/\n");
        assert!(i.is_ignored(b"build")); // anchored file or dir
        assert!(i.is_ignored(b"build/out.bin"));
        assert!(!i.is_ignored(b"src/build")); // anchored to root only
        assert!(i.is_ignored(b"target/debug/app")); // dir-only ignores contents
        assert!(!i.is_ignored(b"target")); // ...but not a same-named file
    }

    #[test]
    fn double_star_and_interior_slash() {
        let i = ig("**/gen\na/**/z\n");
        assert!(i.is_ignored(b"gen"));
        assert!(i.is_ignored(b"x/y/gen"));
        assert!(i.is_ignored(b"a/z"));
        assert!(i.is_ignored(b"a/b/c/z"));
        // `a/**/z` matches the directory `a/z`, so its contents are ignored too.
        assert!(i.is_ignored(b"a/z/keep"));
        // ...but a path that never reaches a `z` component is not matched.
        assert!(!i.is_ignored(b"a/b/y"));
    }

    #[test]
    fn negation_reincludes() {
        let i = ig("*.log\n!keep.log\n");
        assert!(i.is_ignored(b"debug.log"));
        assert!(!i.is_ignored(b"keep.log"));
    }

    #[test]
    fn comments_and_blanks_skipped() {
        let i = ig("# a comment\n\n  \n*.tmp\n");
        assert!(i.is_ignored(b"x.tmp"));
        assert!(!i.is_ignored(b"x.txt"));
    }

    #[test]
    fn directory_only_matches_directory_itself() {
        let i = ig("target/\n/out/\n");
        assert!(i.is_ignored_dir(b"target"));
        assert!(i.is_ignored_dir(b"a/b/target"));
        assert!(i.is_ignored_dir(b"out"));
        assert!(!i.is_ignored_dir(b"src/out")); // anchored
        assert!(!i.is_ignored(b"target")); // a regular file named `target`
        assert!(!i.is_ignored_dir(b"src"));
    }

    #[test]
    fn excluded_directory_cannot_be_reincluded() {
        let i = ig("build/\n!build/keep.txt\n");
        assert!(i.is_ignored(b"build/keep.txt"));
        // ...but re-including inside an un-excluded directory works.
        let i = ig("build/*\n!build/keep.txt\n");
        assert!(!i.is_ignored(b"build/keep.txt"));
        assert!(i.is_ignored(b"build/other.txt"));
    }

    #[test]
    fn trailing_double_star_matches_contents_only() {
        let i = ig("vendor/**\n");
        assert!(i.is_ignored(b"vendor/a"));
        assert!(i.is_ignored(b"vendor/a/b"));
        assert!(!i.is_ignored_dir(b"vendor"));
    }

    #[test]
    fn nested_gitignore_is_scoped_to_its_directory() {
        let mut i = Ignore::new();
        i.add_bytes(b"*.log\n");
        i.add_bytes_in(b"sub", b"/local\ngen/\n!keep.log\n");
        assert!(i.is_ignored(b"sub/local"));
        assert!(!i.is_ignored(b"local")); // anchored to `sub/`
        assert!(!i.is_ignored(b"other/local"));
        assert!(i.is_ignored(b"sub/x/gen/f")); // floats below `sub/`
        assert!(!i.is_ignored(b"x/gen/f")); // ...but not elsewhere
        assert!(!i.is_ignored(b"sub/keep.log")); // deeper file overrides root
        assert!(i.is_ignored(b"keep.log"));
        assert!(i.is_ignored(b"sub/debug.log"));
    }

    #[test]
    fn character_classes_and_escapes() {
        let i = ig("*.[oa]\nfile[0-9]\n[!x]y\n\\#hash\n\\!bang\ntrail\\ \n");
        assert!(i.is_ignored(b"lib.a"));
        assert!(i.is_ignored(b"x.o"));
        assert!(!i.is_ignored(b"x.c"));
        assert!(i.is_ignored(b"file7"));
        assert!(!i.is_ignored(b"filex"));
        assert!(i.is_ignored(b"ay"));
        assert!(!i.is_ignored(b"xy"));
        assert!(i.is_ignored(b"#hash"));
        assert!(i.is_ignored(b"!bang"));
        assert!(i.is_ignored(b"trail "));
    }

    #[test]
    fn posix_classes_and_malformed_patterns() {
        // Every expectation here was checked with `git check-ignore`.
        let hit = |pat: &str, path: &str| ig(pat).is_ignored(path.as_bytes());
        assert!(hit("a[[:space:]]b", "a b"));
        assert!(hit("[[:alpha:][:digit:]]x", "1x"));
        assert!(!hit("[[:alpha:][:digit:]]x", "-x"));
        assert!(hit("[^[:upper:]]x", "ax"));
        assert!(!hit("[^[:upper:]]x", "Ax"));
        assert!(hit("[[:alpha]x", "[x")); // no closing `:]`: plain bytes
        assert!(!hit("[[:foo:]]x", "fx"));
        assert!(!hit("foo[", "foo["));
        assert!(!hit("foo\\", "foo\\"));
        assert!(!hit("a//b", "a/b"));
        assert!(!hit("foo//", "foo/x"));
        assert!(hit("a/***/b", "a/x/y/b"));
        assert!(hit("[z-a]x", "zx"));
        // An unterminated class is only looked for once.
        assert!(!hit(&"[".repeat(1 << 20), "x"));
    }
}
