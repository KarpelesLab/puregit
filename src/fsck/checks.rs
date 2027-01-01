//! Object diagnostics are separate from normal object parsing. In particular,
//! a historical identity error must not prevent following the parent links.
use super::*;
use crate::oid::HashAlgo;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::ToString;

/// A Git-compatible object diagnostic, including the configuration key.
#[derive(Debug, Clone)]
pub struct Diagnostic {
    /// Object containing the finding.
    pub id: ObjectId,
    /// Kind of object containing the finding.
    pub kind: ObjectType,
    /// Name following `fsck.` in configuration.
    pub check: &'static str,
    /// Description without the severity or object prefix.
    pub message: String,
    /// Whether the selected severity is an error.
    pub error: bool,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Level {
    Fatal,
    Error,
    Warn,
    Info,
    Ignore,
}

// Only Warn is promoted by --strict. Info diagnostics remain warnings.
const LEVELS: &[(Level, &[&str])] = &[
    (Level::Fatal, &["nulInHeader", "unterminatedHeader"]),
    (
        Level::Error,
        &[
            "badDate",
            "badDateOverflow",
            "badEmail",
            "badGpgsig",
            "badHeadTarget",
            "badHeaderContinuation",
            "badName",
            "badObjectSha1",
            "badPackedRefEntry",
            "badPackedRefHeader",
            "badParentSha1",
            "badRefContent",
            "badRefFiletype",
            "badRefName",
            "badRefOid",
            "badReferentName",
            "badTimezone",
            "badTree",
            "badTreeSha1",
            "badType",
            "duplicateEntries",
            "gitattributesBlob",
            "gitattributesLarge",
            "gitattributesLineLength",
            "gitattributesMissing",
            "gitmodulesBlob",
            "gitmodulesLarge",
            "gitmodulesMissing",
            "gitmodulesName",
            "gitmodulesPath",
            "gitmodulesSymlink",
            "gitmodulesUpdate",
            "gitmodulesUrl",
            "missingAuthor",
            "missingCommitter",
            "missingEmail",
            "missingNameBeforeEmail",
            "missingObject",
            "missingSpaceBeforeDate",
            "missingSpaceBeforeEmail",
            "missingTag",
            "missingTagEntry",
            "missingTree",
            "missingType",
            "missingTypeEntry",
            "multipleAuthors",
            "packedRefEntryNotTerminated",
            "packedRefUnsorted",
            "treeNotSorted",
            "unknownType",
            "zeroPaddedDate",
        ],
    ),
    (
        Level::Warn,
        &[
            "badReftableTableName",
            "emptyName",
            "fullPathname",
            "hasDot",
            "hasDotdot",
            "hasDotgit",
            "largePathname",
            "nulInCommit",
            "nullSha1",
            "zeroPaddedFilemode",
        ],
    ),
    (
        Level::Info,
        &[
            "badFilemode",
            "badTagName",
            "emptyPackedRefsFile",
            "gitattributesSymlink",
            "gitignoreSymlink",
            "gitmodulesParse",
            "mailmapSymlink",
            "missingTaggerEntry",
            "refMissingNewline",
            "symlinkRef",
            "symrefTargetIsNotARef",
            "trailingRefContent",
        ],
    ),
    (Level::Ignore, &["extraHeaderEntry"]),
];

fn default_level(key: &str) -> Result<Level> {
    LEVELS
        .iter()
        .find(|(_, names)| names.iter().any(|n| n.eq_ignore_ascii_case(key)))
        .map(|(level, _)| *level)
        .ok_or_else(|| Error::Config(format!("Unhandled message id: {key}")))
}

pub(super) struct Checks<'a> {
    pub(super) options: &'a Options,
    algo: HashAlgo,
    levels: BTreeMap<String, Level>,
    skip: BTreeSet<ObjectId>,
    max_name: usize,
    files: core::cell::RefCell<BTreeSet<(ObjectId, Metadata)>>,
}

impl<'a> Checks<'a> {
    pub(super) fn new(repo: &Repository, options: &'a Options) -> Result<Self> {
        let mut checks = Self {
            options,
            algo: repo.algo(),
            levels: BTreeMap::new(),
            skip: BTreeSet::new(),
            max_name: 4096,
            files: Default::default(),
        };
        let config = repo.effective_config()?;
        for (section, sub, name, value) in config.iter() {
            if section != "fsck" || sub.is_some() {
                continue;
            }
            if name == "skiplist" {
                checks.skip_list(repo, value)?;
                continue;
            }
            let default = default_level(name)?;
            let mut severity = value;
            if name == "largepathname"
                && let Some((level, limit)) = value.split_once(':')
            {
                checks.max_name = limit.parse().map_err(|_| {
                    Error::Config(format!("unable to parse max tree entry len: {limit}"))
                })?;
                severity = level;
            }
            let level = match severity {
                "ignore" => Level::Ignore,
                "warn" => Level::Warn,
                "error" => Level::Error,
                _ => {
                    return Err(Error::Config(format!(
                        "Unknown fsck message type: '{severity}'"
                    )));
                }
            };
            if default == Level::Fatal && level != Level::Error {
                return Err(Error::Config(format!("Cannot demote {name} to {severity}")));
            }
            checks.levels.insert(name.to_ascii_lowercase(), level);
        }
        Ok(checks)
    }

    fn skip_list(&mut self, repo: &Repository, path: &str) -> Result<()> {
        use crate::worktree_fs::WorkDir;
        use std::path::{Path, PathBuf};
        let file = match path
            .strip_prefix("~/")
            .and_then(|s| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(s)))
        {
            Some(p) => p,
            None => repo.work_tree().unwrap_or(repo.git_dir()).join(path),
        };
        let invalid = || Error::Config(format!("could not open object name list: {path}"));
        let parent = file.parent().unwrap_or(Path::new("."));
        let name = file
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?;
        let data = WorkDir::open(parent)
            .and_then(|dir| dir.read_file(name.as_bytes()))
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        for line in data.split(|&b| b == b'\n') {
            let line = line.split(|&b| b == b'#').next().unwrap().trim_ascii();
            if line.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(line);
            let id = ObjectId::from_hex(self.algo, &text)
                .map_err(|_| Error::Config(format!("invalid object name: {text}")))?;
            self.skip.insert(id);
        }
        Ok(())
    }

    pub(super) fn severity(&self, key: &str, quiet: bool) -> Option<bool> {
        let default = default_level(key).expect("declared fsck diagnostic");
        if quiet && default != Level::Fatal {
            return None;
        }
        let level = self
            .levels
            .get(&key.to_ascii_lowercase())
            .copied()
            .unwrap_or_else(|| {
                if self.options.strict && default == Level::Warn {
                    Level::Error
                } else {
                    default
                }
            });
        (level != Level::Ignore).then_some(matches!(level, Level::Fatal | Level::Error))
    }

    pub(super) fn inspect(
        &self,
        id: ObjectId,
        kind: ObjectType,
        data: &[u8],
        report: &mut Report,
        mut link: impl FnMut(ObjectId, Edge),
    ) {
        let quiet = self.options.connectivity_only || self.skip.contains(&id);
        let mut check = ObjectCheck {
            settings: self,
            id,
            kind,
            quiet,
            report,
        };
        match kind {
            ObjectType::Blob => (),
            ObjectType::Tree => check.tree(data, link),
            ObjectType::Commit => check.commit(data, link),
            ObjectType::Tag => check.tag(data, &mut link),
        }
    }
}

struct ObjectCheck<'a, 'b> {
    settings: &'a Checks<'b>,
    id: ObjectId,
    kind: ObjectType,
    quiet: bool,
    report: &'a mut Report,
}

impl ObjectCheck<'_, '_> {
    fn issue(&mut self, key: &'static str, message: &str) {
        let Some(error) = self.settings.severity(key, self.quiet) else {
            return;
        };
        let findings = &mut self.report.diagnostics;
        if findings
            .iter()
            .rev()
            .take_while(|d| d.id == self.id)
            .any(|d| d.check == key)
        {
            return;
        }
        findings.push(Diagnostic {
            id: self.id,
            kind: self.kind,
            check: key,
            message: message.to_string(),
            error,
        });
    }

    fn oid(&self, hex: &[u8]) -> Option<ObjectId> {
        ObjectId::from_hex(self.settings.algo, core::str::from_utf8(hex).ok()?).ok()
    }

    fn header<'a>(&mut self, data: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        let (header, body) = match data.windows(2).position(|p| p == b"\n\n") {
            Some(n) => (&data[..n], &data[n + 2..]),
            None => {
                if !data.ends_with(b"\n") {
                    self.issue("unterminatedHeader", "unterminated header");
                }
                (data, &[][..])
            }
        };
        if header.contains(&0) {
            self.issue("nulInHeader", "NUL byte in the header");
        }
        (header, body)
    }

    fn commit(&mut self, data: &[u8], mut link: impl FnMut(ObjectId, Edge)) {
        let (header, body) = self.header(data);
        let mut lines = header.split(|&b| b == b'\n').peekable();
        let Some(tree) = lines.next().and_then(|l| l.strip_prefix(b"tree ")) else {
            self.issue("missingTree", "invalid format - expected 'tree' line");
            return;
        };
        if let Some(id) = self.oid(tree) {
            link(id, Edge::Object);
        } else {
            self.issue("badTreeSha1", "invalid 'tree' line format - bad sha1");
        }
        let mut root = true;
        while let Some(line) = lines.next_if(|l| l.starts_with(b"parent ")) {
            root = false;
            if let Some(id) = self.oid(&line[7..]) {
                link(id, Edge::Parent);
            } else {
                self.issue("badParentSha1", "invalid 'parent' line format - bad sha1");
            }
        }
        if root && self.settings.options.root && !self.settings.options.connectivity_only {
            self.report.roots.push(self.id);
        }
        if self.quiet {
            return;
        }
        let mut authors = 0;
        while let Some(line) = lines.next_if(|l| l.starts_with(b"author ")) {
            self.identity(&line[7..]);
            authors += 1;
        }
        if authors == 0 {
            self.issue("missingAuthor", "invalid format - expected 'author' line");
        } else if authors > 1 {
            self.issue(
                "multipleAuthors",
                "invalid format - multiple 'author' lines",
            );
        }
        if let Some(committer) = lines.next().and_then(|l| l.strip_prefix(b"committer ")) {
            self.identity(committer);
        } else {
            self.issue(
                "missingCommitter",
                "invalid format - expected 'committer' line",
            );
        }
        if body.contains(&0) {
            self.issue("nulInCommit", "NUL byte in the commit object body");
        }
    }

    fn identity(&mut self, raw: &[u8]) {
        if let Some((key, reason)) = identity_error(raw) {
            self.issue(key, &format!("invalid author/committer line - {reason}"));
        }
    }

    fn tag(&mut self, data: &[u8], link: &mut impl FnMut(ObjectId, Edge)) {
        let (header, _) = self.header(data);
        let mut lines = header.split(|&b| b == b'\n');
        let Some(target) = lines.next().and_then(|l| l.strip_prefix(b"object ")) else {
            self.issue("missingObject", "invalid format - expected 'object' line");
            return;
        };
        let Some(target) = self.oid(target) else {
            self.issue("badObjectSha1", "invalid 'object' line format - bad sha1");
            return;
        };
        link(target, Edge::Object);
        if self.quiet {
            return;
        }
        let Some(kind) = lines.next().and_then(|l| l.strip_prefix(b"type ")) else {
            self.issue("missingTypeEntry", "invalid format - expected 'type' line");
            return;
        };
        let Some(kind) = core::str::from_utf8(kind)
            .ok()
            .and_then(|s| ObjectType::from_str(s).ok())
        else {
            self.issue("badType", "invalid 'type' value");
            return;
        };
        let Some(name) = lines.next().and_then(|l| l.strip_prefix(b"tag ")) else {
            self.issue("missingTagEntry", "invalid format - expected 'tag' line");
            return;
        };
        let label = String::from_utf8_lossy(name);
        if !crate::refs::is_valid_ref_name(&format!("refs/tags/{label}")) {
            self.issue("badTagName", &format!("invalid 'tag' name: {label}"));
        }
        if self.settings.options.tags {
            self.report
                .tags
                .push((self.id, kind, target, name.to_vec()));
        }
        if let Some(tagger) = lines.next().and_then(|l| l.strip_prefix(b"tagger ")) {
            self.identity(tagger);
        } else {
            self.issue(
                "missingTaggerEntry",
                "invalid format - expected 'tagger' line",
            );
        }
        if lines.any(|l| !l.is_empty()) {
            self.issue("extraHeaderEntry", "extra header(s) after 'tagger'");
        }
    }
}

fn identity_error(line: &[u8]) -> Option<(&'static str, &'static str)> {
    let Some(left) = line.iter().position(|&b| b == b'<') else {
        return Some(("missingEmail", "missing email"));
    };
    if left == 0 {
        return Some(("missingNameBeforeEmail", "missing space before email"));
    }
    if line[left - 1] != b' ' {
        return Some(("missingSpaceBeforeEmail", "missing space before email"));
    }
    if line[..left].contains(&b'>') {
        return Some(("badName", "bad name"));
    }
    let Some(right) = line[left + 1..]
        .iter()
        .position(|&b| b == b'>')
        .map(|n| left + 1 + n)
    else {
        return Some(("badEmail", "bad email"));
    };
    if line[left + 1..right].contains(&b'<') {
        return Some(("badEmail", "bad email"));
    }
    let Some(time) = line[right + 1..].strip_prefix(b" ") else {
        return Some(("missingSpaceBeforeDate", "missing space before date"));
    };
    let Some(space) = time.iter().position(|&b| b == b' ') else {
        return Some(("badDate", "bad date"));
    };
    let date = &time[..space];
    if date.len() > 1 && date[0] == b'0' {
        return Some(("zeroPaddedDate", "zero-padded date"));
    }
    if date.is_empty() || !date.iter().all(u8::is_ascii_digit) {
        return Some(("badDate", "bad date"));
    }
    if core::str::from_utf8(date).ok()?.parse::<i64>().is_err() {
        return Some(("badDateOverflow", "date causes integer overflow"));
    }
    let zone = &time[space + 1..];
    if zone.len() != 5
        || !matches!(zone[0], b'+' | b'-')
        || !zone[1..].iter().all(u8::is_ascii_digit)
    {
        return Some(("badTimezone", "bad time zone"));
    }
    None
}

impl ObjectCheck<'_, '_> {
    fn tree(&mut self, mut data: &[u8], mut link: impl FnMut(ObjectId, Edge)) {
        use crate::object::tree::cmp_names;
        let mut previous: Option<(&[u8], FileMode)> = None;
        let mut files = BTreeSet::new();
        while !data.is_empty() {
            let Some((mode, raw, name, id, rest)) = tree_entry(self.settings.algo, data) else {
                self.report.problems.push(Problem {
                    id: self.id,
                    referenced_by: None,
                    message: "badTree: cannot be parsed as a tree".into(),
                });
                return;
            };
            data = rest;
            if mode != 0o160000 {
                link(
                    id,
                    if mode == 0o040000 {
                        Edge::Object
                    } else {
                        Edge::Blob
                    },
                );
            }
            if self.quiet {
                continue;
            }
            if id.is_zero() {
                self.issue("nullSha1", "contains entries pointing to null sha1");
            }
            if raw.starts_with(b"0") {
                self.issue("zeroPaddedFilemode", "contains zero-padded file modes");
            }
            if !matches!(mode, 0o100644 | 0o100755 | 0o120000 | 0o160000 | 0o040000)
                && (mode != 0o100664 || self.settings.options.strict)
            {
                self.issue("badFilemode", "contains bad file modes");
            }
            let kind = FileMode::from_mode_bits(mode).unwrap_or(FileMode::Regular);
            match name {
                b"" => self.issue("emptyName", "contains empty pathname"),
                b"." => self.issue("hasDot", "contains '.'"),
                b".." => self.issue("hasDotdot", "contains '..'"),
                _ if name.contains(&b'/') => self.issue("fullPathname", "contains full pathnames"),
                _ if crate::object::tree::is_ntfs_dot_git(name)
                    || crate::object::tree::is_hfs_dot_git(name) =>
                {
                    self.issue("hasDotgit", "contains '.git'")
                }
                _ => (),
            }
            let modules = special::is_dot_gitmodules(name);
            if kind != FileMode::Symlink {
                if modules {
                    self.settings
                        .files
                        .borrow_mut()
                        .insert((id, Metadata::Modules));
                } else if name == b".gitattributes" {
                    self.settings
                        .files
                        .borrow_mut()
                        .insert((id, Metadata::Attributes));
                }
            } else {
                match name {
                    _ if modules => {
                        self.issue("gitmodulesSymlink", ".gitmodules is a symbolic link")
                    }
                    b".gitattributes" => {
                        self.issue("gitattributesSymlink", ".gitattributes is a symlink")
                    }
                    b".gitignore" => self.issue("gitignoreSymlink", ".gitignore is a symlink"),
                    b".mailmap" => self.issue("mailmapSymlink", ".mailmap is a symlink"),
                    _ => (),
                }
            }
            if name.len() > self.settings.max_name {
                self.issue("largePathname", "contains excessively large pathname");
            }
            // A file and a tree of the same name need not be adjacent:
            // "dir.txt" sorts between "dir" and "dir/".
            if !files.insert(name) {
                self.issue("duplicateEntries", "contains duplicate file entries");
            } else if let Some((prev, mode)) = previous
                && cmp_names(prev, mode, name, kind).is_gt()
            {
                self.issue("treeNotSorted", "not properly sorted");
            }
            previous = Some((name, kind));
        }
    }
}

type TreeEntry<'a> = (u32, &'a [u8], &'a [u8], ObjectId, &'a [u8]);

fn tree_entry(algo: HashAlgo, data: &[u8]) -> Option<TreeEntry<'_>> {
    let space = data.iter().position(|&b| b == b' ')?;
    let raw = &data[..space];
    let mode = u32::from_str_radix(core::str::from_utf8(raw).ok()?, 8).ok()?;
    let name = &data[space + 1..];
    let nul = name.iter().position(|&b| b == 0)?;
    let (id, rest) = name[nul + 1..].split_at_checked(algo.raw_len())?;
    Some((
        mode,
        raw,
        &name[..nul],
        ObjectId::from_bytes(algo, id).ok()?,
        rest,
    ))
}

#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
enum Metadata {
    Attributes,
    Modules,
}

impl Checks<'_> {
    /// A blob may have been visited through the index or an unrelated
    /// entry before discovering its special role in a tree.
    pub(super) fn check_files(
        &self,
        repo: &Repository,
        report: &mut Report,
        promised: &BTreeSet<ObjectId>,
    ) {
        for &(id, role) in self.files.borrow().iter() {
            if self.skip.contains(&id) {
                continue;
            }
            let mut check = ObjectCheck {
                settings: self,
                id,
                kind: ObjectType::Blob,
                quiet: false,
                report,
            };
            let (kind, data) = match repo.objects().read(&id) {
                Ok(pair) => pair,
                Err(Error::NotFound(_)) if promised.contains(&id) => continue,
                Err(_) => {
                    match role {
                        Metadata::Modules => {
                            check.issue("gitmodulesMissing", "unable to read .gitmodules blob")
                        }
                        Metadata::Attributes => check
                            .issue("gitattributesMissing", "unable to read .gitattributes blob"),
                    }
                    continue;
                }
            };
            check.kind = kind;
            if kind != ObjectType::Blob {
                match role {
                    Metadata::Modules => {
                        check.issue("gitmodulesBlob", "non-blob found at .gitmodules")
                    }
                    Metadata::Attributes => {
                        check.issue("gitattributesBlob", "non-blob found at .gitattributes")
                    }
                }
                continue;
            }
            match role {
                Metadata::Modules => {
                    if data.len() > i32::MAX as usize {
                        check.issue("gitmodulesLarge", ".gitmodules too large to parse");
                    } else if let Some((key, message)) = special::gitmodules_issue(&data) {
                        check.issue(key, message);
                    }
                }
                Metadata::Attributes => {
                    if data.len() >= 100 * 1024 * 1024 {
                        check.issue("gitattributesLarge", ".gitattributes too large to parse");
                    } else if data.split(|&b| b == b'\n').any(|line| line.len() >= 2048) {
                        check.issue(
                            "gitattributesLineLength",
                            ".gitattributes has too long lines to parse",
                        );
                    }
                }
            }
        }
    }
}
