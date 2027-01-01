//! Tree objects — git's directory representation.
//!
//! A tree is a sorted list of entries, each pairing a filename with a mode and
//! the object id of its contents. The on-disk encoding of one entry is:
//!
//! ```text
//! <mode-octal-ascii> SP <name> NUL <raw-oid>
//! ```
//!
//! where the mode has no leading zero (`40000` for a subtree, `100644` for a
//! regular file) and the id is in fixed-width binary form (20 bytes for SHA-1,
//! 32 for SHA-256). Entries are sorted by name, with subtree names compared as
//! though they ended in `/` — [`Tree::serialize`] re-applies that ordering.

use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::oid::{HashAlgo, ObjectId};

/// A file mode in a tree entry. Git uses a small fixed set of values rather
/// than full POSIX modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMode {
    /// `40000` — a subdirectory (the entry's id names another tree).
    Tree,
    /// `100644` — a regular, non-executable file.
    Regular,
    /// `100755` — a regular, executable file.
    Executable,
    /// `120000` — a symbolic link (the blob holds the link target).
    Symlink,
    /// `160000` — a gitlink / submodule (the id is a commit in another repo).
    Gitlink,
}

impl FileMode {
    /// The octal-ASCII form written on the wire (no leading zero).
    pub const fn as_octal(self) -> &'static str {
        match self {
            FileMode::Tree => "40000",
            FileMode::Regular => "100644",
            FileMode::Executable => "100755",
            FileMode::Symlink => "120000",
            FileMode::Gitlink => "160000",
        }
    }

    /// Parses an octal-ASCII mode from a tree entry.
    pub fn from_octal(s: &[u8]) -> Result<Self> {
        Ok(match s {
            b"40000" | b"040000" => FileMode::Tree,
            b"100644" => FileMode::Regular,
            b"100755" => FileMode::Executable,
            b"120000" => FileMode::Symlink,
            b"160000" => FileMode::Gitlink,
            other => {
                use alloc::format;
                return Err(Error::Parse(format!(
                    "tree: unknown file mode {:?}",
                    core::str::from_utf8(other).unwrap_or("<non-utf8>")
                )));
            }
        })
    }

    /// Whether this entry names a subtree (affects sort ordering).
    pub fn is_tree(self) -> bool {
        matches!(self, FileMode::Tree)
    }

    /// Maps a raw index/stat mode (e.g. `0o100644`) to a tree [`FileMode`].
    /// Any regular-file mode without the executable bit is treated as
    /// [`FileMode::Regular`], matching git's normalization.
    pub fn from_mode_bits(mode: u32) -> Result<Self> {
        Ok(match mode & 0o170000 {
            0o040000 => FileMode::Tree,
            0o120000 => FileMode::Symlink,
            0o160000 => FileMode::Gitlink,
            0o100000 => {
                if mode & 0o111 != 0 {
                    FileMode::Executable
                } else {
                    FileMode::Regular
                }
            }
            _ => {
                use alloc::format;
                return Err(Error::Parse(format!("tree: unrepresentable mode {mode:o}")));
            }
        })
    }
}

/// One entry in a [`Tree`]: a mode, a name, and the id of the named object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// The file mode.
    pub mode: FileMode,
    /// The entry name (a single path component; never contains `/` or NUL).
    /// Stored as raw bytes because git filenames are not required to be UTF-8.
    pub name: Vec<u8>,
    /// The id of the blob, subtree, or (for gitlinks) commit.
    pub id: ObjectId,
}

/// A parsed tree object: its entries in git's canonical order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    /// The entries. Kept sorted by [`Tree::serialize`]; callers may push in any
    /// order and rely on serialization to canonicalize.
    pub entries: Vec<TreeEntry>,
}

impl Tree {
    /// Parses a tree payload under the repository's hash algorithm.
    pub fn parse(algo: HashAlgo, mut payload: &[u8]) -> Result<Self> {
        let id_len = algo.raw_len();
        let mut entries = Vec::new();

        while !payload.is_empty() {
            let space = payload
                .iter()
                .position(|&b| b == b' ')
                .ok_or_else(|| Error::Parse("tree: entry missing mode separator".into()))?;
            let mode = FileMode::from_octal(&payload[..space])?;

            let rest = &payload[space + 1..];
            let nul = rest
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| Error::Parse("tree: entry missing name terminator".into()))?;
            let name = rest[..nul].to_vec();

            // The doc comment on `TreeEntry::name` promises a single path
            // component with no `/` or NUL; enforce that invariant here so the
            // guarantee holds at the parse boundary rather than only being
            // re-checked at the checkout sink (D1). The NUL cannot appear (it
            // terminates the name), but an empty name or an embedded `/` can,
            // and both are illegal in a git tree.
            if name.is_empty() || name.contains(&b'/') || name.contains(&0) {
                return Err(Error::Parse(
                    "tree: entry name is not a single path component".into(),
                ));
            }

            let after_name = &rest[nul + 1..];
            if after_name.len() < id_len {
                return Err(Error::Parse("tree: truncated entry id".into()));
            }
            let id = ObjectId::from_bytes(algo, &after_name[..id_len])?;

            entries.push(TreeEntry { mode, name, id });
            payload = &after_name[id_len..];
        }
        Ok(Tree { entries })
    }

    /// Serializes the tree to its canonical bytes, sorting entries the way git
    /// does (by name, treating subtree names as if suffixed with `/`).
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut emit = |e: &TreeEntry| append_entry(&mut out, e.mode, &e.name, &e.id);
        if self
            .entries
            .is_sorted_by(|a, b| cmp_entry_names(a, b).is_le())
        {
            for e in &self.entries {
                emit(e);
            }
        } else {
            let mut sorted: Vec<&TreeEntry> = self.entries.iter().collect();
            sorted.sort_by(|a, b| cmp_entry_names(a, b));
            for e in sorted {
                emit(e);
            }
        }
        out
    }

    /// Finds an entry by exact name.
    pub fn get(&self, name: &[u8]) -> Option<&TreeEntry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

/// Validates that `name` is a single, safe path component fit to be joined
/// onto a working-tree (or `.git`-relative) path derived from **untrusted**
/// input — a malicious tree, index, or ref can carry names crafted to escape
/// the directory or clobber the git metadata directory.
///
/// A name is rejected when it is empty, `.` or `..`, contains a `/` or a NUL
/// byte, or could reach the `.git` directory on some filesystem. As with git's
/// default `core.protectNTFS`, that last part does not depend on the system
/// this runs on, since a work tree may live on a foreign filesystem:
///
/// - a plain `.git`, in any case (`.GIT`);
/// - the forms NTFS and FAT take for `.git`: with trailing dots or spaces
///   (`.git. .`), its short name `GIT~1` (again with trailing dots or spaces),
///   and either of these followed by `:` and the name of an alternate data
///   stream (`.git::$INDEX_ALLOCATION`);
/// - any of the above as a part of a name containing `\`, which separates
///   directories on Windows (`a\.git\config`);
/// - the forms HFS+ takes for `.git`: with invisible code points it ignores in
///   between (`.g<U+200C>it`). git looks for these only on macOS by default;
///   here they are refused everywhere, nobody having an honest use for one.
///
/// Apart from that, `\` and `:` are ordinary filename characters on Unix, so
/// `a\b` and `a:b` are accepted there, as they are by git. Everywhere else a
/// name containing either is rejected: `\` separates directories on Windows,
/// and `:` introduces a drive or an alternate data stream.
///
/// This is the shared guard behind checkout (D1/D2), the [`Tree::parse`]
/// invariant, and index-path validation (D4, see [`crate::index`]).
pub fn is_safe_path_component(name: &[u8]) -> bool {
    is_safe_component_on(name, cfg!(unix))
}

/// [`is_safe_path_component`] for a system where `\` and `:` are (`unix`) or
/// are not ordinary filename characters.
fn is_safe_component_on(name: &[u8], unix: bool) -> bool {
    if name.is_empty() || name == b"." || name == b".." {
        return false;
    }
    if name.iter().any(|&b| b == b'/' || b == 0) {
        return false;
    }
    if !unix && name.iter().any(|&b| b == b'\\' || b == b':') {
        return false;
    }
    !is_ntfs_dot_git(name) && !is_hfs_dot_git(name)
}

/// Whether NTFS or FAT could take `name`, or a part of it after a `\`, for the
/// `.git` directory: `.git` or its short name `git~1` in any case, trailing
/// dots and spaces being dropped, and anything after a `:` naming a stream of
/// that directory.
///
/// A name with a single leading backslash (`\.git`) passes, as it does in git:
/// it is only a name where a backslash is an ordinary character, and refused
/// along with every other backslash where it is not.
pub(crate) fn is_ntfs_dot_git(name: &[u8]) -> bool {
    let mut parts = name.split(|&b| b == b'\\').enumerate();
    parts.any(|(i, part)| {
        if i == 1 && name[0] == b'\\' {
            return false;
        }
        let rest = [&b".git"[..], b"git~1"].into_iter().find_map(|git| {
            let (head, rest) = part.split_at_checked(git.len())?;
            head.eq_ignore_ascii_case(git).then_some(rest)
        });
        rest.is_some_and(|rest| {
            let end = rest.iter().find(|&&b| b != b'.' && b != b' ');
            matches!(end, None | Some(b':'))
        })
    })
}

/// Whether HFS+ could take `name` for `.git`: it ignores some invisible code
/// points when comparing names (joiners, direction marks and overrides, the
/// byte order mark). Like git, this reads a name up to the first byte that is
/// not valid UTF-8, where such a filesystem cannot store the rest.
pub(crate) fn is_hfs_dot_git(name: &[u8]) -> bool {
    let text = match core::str::from_utf8(name) {
        Ok(text) => text,
        Err(e) => core::str::from_utf8(&name[..e.valid_up_to()]).unwrap_or_default(),
    };
    text.chars()
        // Not characters either, which `from_utf8` does not mind.
        .take_while(|c| !matches!(c, '\u{fffe}' | '\u{ffff}'))
        .filter(|c| {
            !matches!(c,
                '\u{200c}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{206a}'..='\u{206f}'
                | '\u{feff}')
        })
        .map(|c| c.to_ascii_lowercase())
        .eq(".git".chars())
}

/// Compares two entries' names using git's tree-sort rule: a subtree sorts as
/// though its name had a trailing `/`, so `foo` (file) sorts before `foo/`
/// (subtree) when another entry named `foo.txt` exists between them.
fn cmp_entry_names(a: &TreeEntry, b: &TreeEntry) -> core::cmp::Ordering {
    cmp_names(&a.name, a.mode, &b.name, b.mode)
}

/// Compare the common bytes first and inspect the virtual trailing slash
/// only when one name is a prefix of the other.
pub(crate) fn cmp_names(a: &[u8], ma: FileMode, b: &[u8], mb: FileMode) -> core::cmp::Ordering {
    let n = a.len().min(b.len());
    a[..n].cmp(&b[..n]).then_with(|| {
        let next = |s: &[u8], m: FileMode| s.get(n).copied().or(m.is_tree().then_some(b'/'));
        next(a, ma).cmp(&next(b, mb)).then(a.len().cmp(&b.len()))
    })
}

pub(crate) fn append_entry(out: &mut Vec<u8>, mode: FileMode, name: &[u8], id: &ObjectId) {
    out.extend_from_slice(mode.as_octal().as_bytes());
    out.push(b' ');
    out.extend_from_slice(name);
    out.push(0);
    out.extend_from_slice(id.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(byte: u8) -> ObjectId {
        ObjectId::from_bytes(HashAlgo::Sha1, &[byte; 20]).unwrap()
    }

    #[test]
    fn roundtrip() {
        let tree = Tree {
            entries: alloc::vec![
                TreeEntry {
                    mode: FileMode::Regular,
                    name: b"a.txt".to_vec(),
                    id: oid(1)
                },
                TreeEntry {
                    mode: FileMode::Tree,
                    name: b"sub".to_vec(),
                    id: oid(2)
                },
            ],
        };
        let bytes = tree.serialize();
        let back = Tree::parse(HashAlgo::Sha1, &bytes).unwrap();
        assert_eq!(back.entries.len(), 2);
        assert_eq!(back.get(b"a.txt").unwrap().mode, FileMode::Regular);
        assert_eq!(back.get(b"sub").unwrap().mode, FileMode::Tree);
    }

    #[test]
    fn sort_treats_subtree_with_slash() {
        // `foo` (file), `foo.txt`, `foo` (tree) must serialize as foo, foo.txt? No:
        // file "foo" < "foo.txt" < tree "foo/" — verify the tree sorts last here.
        let tree = Tree {
            entries: alloc::vec![
                TreeEntry {
                    mode: FileMode::Tree,
                    name: b"foo".to_vec(),
                    id: oid(3)
                },
                TreeEntry {
                    mode: FileMode::Regular,
                    name: b"foo.txt".to_vec(),
                    id: oid(1)
                },
                TreeEntry {
                    mode: FileMode::Regular,
                    name: b"foo".to_vec(),
                    id: oid(2)
                },
            ],
        };
        let back = Tree::parse(HashAlgo::Sha1, &tree.serialize()).unwrap();
        let names: Vec<&[u8]> = back.entries.iter().map(|e| e.name.as_slice()).collect();
        assert_eq!(
            names,
            alloc::vec![&b"foo"[..], &b"foo.txt"[..], &b"foo"[..]]
        );
    }

    /// Names that could reach `.git` on some filesystem: refused everywhere.
    #[test]
    fn dot_git_look_alikes_are_refused_on_every_system() {
        let names: &[&[u8]] = &[
            // Plain, in any case.
            b".git",
            b".GIT",
            b".GiT",
            // Trailing dots and spaces, which NTFS drops.
            b".git.",
            b".git ",
            b".git. .",
            b".git...  ..",
            // The short name.
            b"git~1",
            b"GIT~1",
            b"git~1.",
            b"git~1 ",
            b"git~1 .",
            // Alternate data streams.
            b".git:",
            b".git:x",
            b".git::$INDEX_ALLOCATION",
            b".GIT::$index_allocation",
            b".git :x",
            b".git.:x",
            b"git~1:x",
            b"git~1::$INDEX_ALLOCATION",
            // Behind or before a backslash.
            b".git\\",
            b".git\\config",
            b".git \\config",
            b"git~1\\config",
            b"a\\.git",
            b"a\\.git\\config",
            b"a\\.git ",
            b"a\\.GIT:x",
            b"a\\git~1",
            b"a\\git~1\\x",
            b"a\\\\.git",
            b"\\\\.git",
            b"\\a\\.git",
            b"..\\.git\\config",
            b".\\.git",
            // Code points HFS+ ignores.
            b".g\xe2\x80\x8cit",
            b".G\xe2\x80\x8dIT",
            b"\xe2\x80\x8e.git",
            b".git\xe2\x80\x8f",
            b".g\xe2\x80\xaait",
            b".g\xe2\x80\xaeit",
            b".g\xe2\x81\xaait",
            b".g\xe2\x81\xafit",
            b"\xef\xbb\xbf.g\xe2\x80\x8ci\xe2\x80\x8ct",
            b".git\xff",
            b".git\xe2\x80\x8c\xffx",
        ];
        for name in names {
            for unix in [true, false] {
                let shown = alloc::string::String::from_utf8_lossy(name);
                assert!(!is_safe_component_on(name, unix), "{shown:?}, unix: {unix}");
            }
        }
        for name in [&b""[..], b".", b"..", b"a/b", b"/", b"a\0b"] {
            assert!(!is_safe_component_on(name, true), "{name:?}");
            assert!(!is_safe_component_on(name, false), "{name:?}");
        }
    }

    /// `\` and `:` are ordinary characters on Unix only.
    #[test]
    fn backslash_and_colon_are_unix_names() {
        for name in [
            &b"a\\b"[..],
            b"a:b",
            b"C:",
            b"C:x",
            b":",
            b"\\",
            b"..\\a",
            b"a\\..\\b",
            b"\\.git",
            b"a:.git",
            b"x\\ .git",
        ] {
            let shown = alloc::string::String::from_utf8_lossy(name);
            assert!(is_safe_component_on(name, true), "{shown:?}");
            assert!(!is_safe_component_on(name, false), "{shown:?}");
        }
        assert_eq!(is_safe_path_component(b"a\\b"), cfg!(unix));
    }

    /// Names that merely resemble `.git` are fine.
    #[test]
    fn other_dotted_names_are_accepted() {
        for name in [
            &b".gitx"[..],
            b".gitignore",
            b".gi",
            b"git",
            b"git~2",
            b"git~11",
            b".git~1",
            b".git..x",
            b".git x",
            b"...",
            b"a ",
            b".g\xe2\x80\x8bit",
            b".g\xe2\x80\x90it",
            b".g\xffit",
            b"\xff",
        ] {
            let shown = alloc::string::String::from_utf8_lossy(name);
            assert!(is_safe_component_on(name, true), "{shown:?}");
            assert!(is_safe_component_on(name, false), "{shown:?}");
        }
    }
}
