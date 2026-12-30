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
//!   class (`[a-z]`, `[!x]`), and `**` spans whole components (`**/foo`,
//!   `a/**/b`, `foo/**`).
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
}

#[derive(Debug, Clone)]
struct Pattern {
    /// `!`-prefixed: a match re-includes rather than ignores.
    negated: bool,
    /// Trailing `/`: matches directories only.
    dir_only: bool,
    /// Leading or interior `/`: anchored to `base`.
    anchored: bool,
    /// The components of the directory whose ignore file held this pattern
    /// (empty for the root `.gitignore`, `info/exclude` and `core.excludesFile`).
    base: Vec<Vec<u8>>,
    /// The `/`-separated pattern tokens (a token may be `**`).
    toks: Vec<Vec<u8>>,
}

impl Ignore {
    /// An empty ignore set (ignores nothing).
    pub fn new() -> Self {
        Ignore {
            patterns: Vec::new(),
        }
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
        let mut dir_only = false;
        if line.last() == Some(&b'/') {
            dir_only = true;
            line = &line[..line.len() - 1];
        }
        let leading_slash = line.first() == Some(&b'/');
        if leading_slash {
            line = &line[1..];
        }
        let anchored = leading_slash || line.contains(&b'/');

        let toks: Vec<Vec<u8>> = components(line).map(|s| s.to_vec()).collect();
        if toks.is_empty() {
            return;
        }
        self.patterns.push(Pattern {
            negated,
            dir_only,
            anchored,
            base: base.to_vec(),
            toks,
        });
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

    /// The last-match-wins verdict for exactly `comps` (ancestors not consulted).
    fn decide(&self, comps: &[&[u8]], is_dir: bool) -> bool {
        self.patterns
            .iter()
            .rev()
            .find(|p| p.matches(comps, is_dir))
            .is_some_and(|p| !p.negated)
    }
}

/// The non-empty `/`-separated components of a path or pattern.
fn components(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.split(|&b| b == b'/').filter(|s| !s.is_empty())
}

/// Whether `s` ends in an odd run of backslashes (so the next byte is escaped).
fn ends_escaped(s: &[u8]) -> bool {
    s.iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
}

impl Pattern {
    /// Whether this pattern matches exactly the path `comps` (a directory when
    /// `is_dir`).
    fn matches(&self, comps: &[&[u8]], is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        // Scope to the ignore file's directory: the path must lie beneath it.
        let b = self.base.len();
        if comps.len() <= b || self.base.iter().zip(comps).any(|(x, y)| x[..] != y[..]) {
            return false;
        }
        let rel = &comps[b..];
        if self.anchored {
            self.match_anchored(rel)
        } else {
            // A floating pattern is one token matched against the basename.
            glob_seg(&self.toks[0], rel[rel.len() - 1])
        }
    }

    /// Anchored match of the tokens against all of `comps`. A small
    /// reachability DP keeps `**` (zero or more components) linear in
    /// `tokens × components` instead of exponential backtracking.
    fn match_anchored(&self, comps: &[&[u8]]) -> bool {
        // A trailing `/**` matches everything *inside* — one or more further
        // components — but not the directory itself.
        let trailing = self.toks.len() > 1 && self.toks[self.toks.len() - 1] == b"**";
        let toks = if trailing {
            &self.toks[..self.toks.len() - 1]
        } else {
            &self.toks[..]
        };
        let t = toks.len();
        let c = comps.len();
        let width = c + 1;
        let mut reach = alloc::vec![false; (t + 1) * width];
        reach[0] = true; // reach[0][0]
        for i in 0..t {
            for j in 0..=c {
                if !reach[i * width + j] {
                    continue;
                }
                if toks[i] == b"**" {
                    // `**` matches zero components, or keeps consuming.
                    for k in j..=c {
                        reach[(i + 1) * width + k] = true;
                    }
                } else if j < c && glob_seg(&toks[i], comps[j]) {
                    reach[(i + 1) * width + (j + 1)] = true;
                }
            }
        }
        if trailing {
            (0..c).any(|j| reach[t * width + j])
        } else {
            reach[t * width + c]
        }
    }
}

/// Globs a single path component: `*` spans any run of bytes, `?` one byte,
/// `[...]` one byte from a class, and `\x` a literal `x` (components never
/// contain `/`, so nothing crosses a separator). Iterative backtracking,
/// O(pattern × text).
fn glob_seg(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star_p, mut star_t): (Option<usize>, usize) = (None, 0);
    while t < text.len() {
        let step = if p < pat.len() {
            match pat[p] {
                b'*' => None,
                b'?' => Some(p + 1),
                b'[' => match match_class(&pat[p..], text[t]) {
                    Some((true, len)) => Some(p + len),
                    Some((false, _)) => Some(usize::MAX),
                    // An unterminated `[` is a literal bracket.
                    None => (text[t] == b'[').then_some(p + 1).or(Some(usize::MAX)),
                },
                b'\\' if p + 1 < pat.len() => {
                    if pat[p + 1] == text[t] {
                        Some(p + 2)
                    } else {
                        Some(usize::MAX)
                    }
                }
                c => {
                    if c == text[t] {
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
/// Returns `(matched, class_len)`, or `None` if the class is unterminated.
/// Supports negation (`[!…]` / `[^…]`), ranges (`a-z`), a leading literal `]`,
/// and `\` escapes.
fn match_class(pat: &[u8], c: u8) -> Option<(bool, usize)> {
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
            if lo <= c && c <= hi {
                matched = true;
            }
        } else if lo == c {
            matched = true;
        }
    }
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
}
