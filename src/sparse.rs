//! Sparse-checkout pattern files. Cone mode includes entire selected directories
//! and the immediate files in each ancestor directory, including the root.
use crate::ignore::Ignore;
use alloc::{collections::BTreeSet, vec::Vec};

#[derive(Debug, Clone, Default)]
struct Cone {
    dirs: BTreeSet<Vec<u8>>,
    parents: BTreeSet<Vec<u8>>,
}

fn ancestors(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .map(|(i, _)| &path[..i])
}

impl Cone {
    fn new(dirs: impl IntoIterator<Item = Vec<u8>>) -> Self {
        let mut cone = Self::default();
        let sorted: BTreeSet<_> = dirs.into_iter().filter(|p| !p.is_empty()).collect();
        for path in sorted {
            if ancestors(&path).any(|p| cone.dirs.contains(p)) {
                continue;
            }
            cone.parents.extend(ancestors(&path).map(<[u8]>::to_vec));
            cone.dirs.insert(path);
        }
        cone
    }
    fn includes(&self, path: &[u8]) -> bool {
        let mut parent = None;
        for p in ancestors(path) {
            if self.dirs.contains(p) {
                return true;
            }
            parent = Some(p);
        }
        parent.is_none_or(|p| self.parents.contains(p))
    }
    fn patterns(&self) -> Vec<u8> {
        let mut out = b"/*\n!/*/\n".to_vec();
        for (dirs, parent) in [(&self.parents, true), (&self.dirs, false)] {
            for path in dirs {
                let start = out.len();
                out.push(b'/');
                for &b in path {
                    if b"*?[\\".contains(&b) {
                        out.push(b'\\');
                    }
                    out.push(b);
                }
                out.push(b'/');
                let end = out.len();
                out.push(b'\n');
                if parent {
                    out.push(b'!');
                    out.extend_from_within(start..end);
                    out.extend(b"*/\n");
                }
            }
        }
        out
    }
}

/// Compiled sparse-checkout definition, independent of the index format.
#[derive(Debug, Clone)]
pub struct Sparse {
    rules: Rules,
    fold: bool,
}

#[derive(Debug, Clone)]
enum Rules {
    Cone(Cone),
    Patterns(Ignore),
}

impl Sparse {
    /// Build a cone from normalized repository-relative directories with no
    /// trailing slash. Redundant descendant paths are removed.
    pub fn cone(dirs: impl IntoIterator<Item = Vec<u8>>, ignore_case: bool) -> Self {
        let cone = Cone::new(dirs.into_iter().map(|mut dir| {
            if ignore_case {
                dir.make_ascii_lowercase();
            }
            dir
        }));
        Self {
            rules: Rules::Cone(cone),
            fold: ignore_case,
        }
    }

    /// Load an info/sparse-checkout file. A non-canonical or hand-edited
    /// pattern file falls back to matching the original ordered patterns.
    pub fn parse(data: &[u8], cone: bool, ignore_case: bool) -> Self {
        if cone {
            let mut dirs = Vec::new();
            let mut lines = data.split(|&b| b == b'\n').peekable();
            while let Some(line) = lines.next() {
                if line == b"/*" || lines.peek().is_some_and(|next| next.starts_with(b"!")) {
                    continue;
                }
                if let Some(dir) = line.strip_prefix(b"/").and_then(|v| v.strip_suffix(b"/")) {
                    let mut raw = Vec::new();
                    let mut chars = dir.iter().copied();
                    while let Some(b) = chars.next() {
                        raw.push(if b == b'\\' {
                            chars.next().unwrap_or(b)
                        } else {
                            b
                        });
                    }
                    dirs.push(raw);
                }
            }
            let set = Cone::new(dirs);
            if set.patterns() == data {
                return if ignore_case {
                    Self::cone(set.dirs, true)
                } else {
                    Self {
                        rules: Rules::Cone(set),
                        fold: false,
                    }
                };
            }
        }
        let mut ignore = Ignore::new();
        ignore.set_ignore_case(ignore_case);
        ignore.add_bytes(data);
        Self {
            rules: Rules::Patterns(ignore),
            fold: false,
        }
    }

    /// Emit Git's canonical pattern file for a cone.
    pub fn cone_patterns(&self) -> Option<Vec<u8>> {
        match &self.rules {
            Rules::Cone(set) => Some(set.patterns()),
            _ => None,
        }
    }
    /// The recursively included directories of a cone, in byte order.
    pub fn directories(&self) -> Option<&BTreeSet<Vec<u8>>> {
        match &self.rules {
            Rules::Cone(set) => Some(&set.dirs),
            _ => None,
        }
    }
    /// Whether the named file belongs in the checkout.
    pub fn includes(&self, path: &[u8]) -> bool {
        match &self.rules {
            Rules::Patterns(patterns) => patterns.sparse_match(path),
            Rules::Cone(set) if self.fold => set.includes(&path.to_ascii_lowercase()),
            Rules::Cone(set) => set.includes(path),
        }
    }
}

#[cfg(feature = "std")]
impl crate::Repository {
    /// Read the worktree-specific checkout definition when enabled.
    pub fn sparse_checkout(&self) -> crate::Result<Option<Sparse>> {
        let config = self.effective_config()?;
        if config.get_bool("core", None, "sparsecheckout") != Some(true) {
            return Ok(None);
        }
        let dir = crate::worktree_fs::WorkDir::open(self.git_dir())?;
        let data = dir.read_file(b"info/sparse-checkout")?;
        Ok(data.map(|data| {
            Sparse::parse(
                &data,
                config.get_bool("core", None, "sparsecheckoutcone") == Some(true),
                config.get_bool("core", None, "ignorecase") == Some(true),
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cone_and_patterns() {
        let rules = Sparse::cone(
            [b"a/b".to_vec(), b"a/b/sub".to_vec(), b"q/a*".to_vec()],
            false,
        );
        let bytes = rules.cone_patterns().unwrap();
        assert_eq!(
            bytes,
            b"/*\n!/*/\n/a/\n!/a/*/\n/q/\n!/q/*/\n/a/b/\n/q/a\\*/\n"
        );
        for cone in [false, true] {
            let parsed = Sparse::parse(&bytes, cone, false);
            assert_eq!(parsed.directories().is_some(), cone);
            for path in [b"root".as_slice(), b"a/parent", b"a/b/sub/f", b"q/a*/x"] {
                assert!(parsed.includes(path));
            }
            for path in [b"other/file".as_slice(), b"a/excluded/f", b"q/aa/file"] {
                assert!(!parsed.includes(path));
            }
        }
    }
}
