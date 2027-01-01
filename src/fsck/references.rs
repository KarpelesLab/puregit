//! Diagnostics for loose and packed refs. Never resolve a path obtained by
//! parsing the checked file. Reachability is handled by the reference store.
use super::*;
use crate::worktree_fs::WorkDir;
use alloc::format;
use alloc::string::ToString;
use oscall::fs::FileType;

/// One reference storage diagnostic.
#[derive(Debug, Clone)]
pub struct RefDiagnostic {
    /// Name of the reference or location in packed-refs.
    pub location: String,
    /// Name of the check for use in configuration.
    pub check: &'static str,
    /// Description of the problem.
    pub message: String,
    /// Whether the selected severity is an error.
    pub error: bool,
}

struct RefCheck<'a, 'b> {
    width: usize,
    settings: &'a Checks<'b>,
    out: &'a mut Vec<RefDiagnostic>,
}

pub(super) fn verify(repo: &Repository, settings: &Checks<'_>, report: &mut Report) -> Result<()> {
    let mut check = RefCheck {
        width: repo.algo().hex_len(),
        settings,
        out: &mut report.references,
    };
    for path in repo.git_dirs()? {
        let dir = WorkDir::open(&path)?;
        if path == repo.common_dir()
            && let Some(data) = dir.read_file(b"packed-refs")?
        {
            check.packed(&data);
        }
        if let Some(kind) = dir.kind(b"HEAD")? {
            check.loose(&dir, b"HEAD", kind)?;
        }
        let mut dirs = alloc::vec![b"refs".to_vec()];
        while let Some(parent) = dirs.pop() {
            let mut children = dir.list_dir(&parent)?;
            children.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, kind) in children {
                if name.ends_with(b".lock") || name.starts_with(b".") {
                    continue;
                }
                let path = [parent.as_slice(), b"/", &name].concat();
                if kind == FileType::Directory {
                    dirs.push(path);
                } else {
                    check.loose(&dir, &path, kind)?;
                }
            }
        }
    }
    Ok(())
}

impl RefCheck<'_, '_> {
    fn issue(&mut self, location: &str, check: &'static str, message: &str) {
        let Some(error) = self.settings.severity(check, false) else {
            return;
        };
        self.out.push(RefDiagnostic {
            location: location.to_string(),
            check,
            message: message.to_string(),
            error,
        });
    }

    fn loose(&mut self, dir: &WorkDir, path: &[u8], kind: FileType) -> Result<()> {
        let name = String::from_utf8_lossy(path);
        if !crate::refs::is_valid_ref_name(&name) {
            self.issue(&name, "badRefName", "invalid refname");
            return Ok(());
        }
        if kind == FileType::Symlink {
            self.issue(
                &name,
                "symlinkRef",
                "use deprecated symbolic link for symref",
            );
            return Ok(());
        }
        if kind != FileType::File {
            self.issue(&name, "badRefFiletype", "unexpected file type");
            return Ok(());
        }
        let Some(data) = dir.read_file(path)? else {
            return Ok(());
        };
        let rest = if let Some(target) = data.strip_prefix(b"ref:") {
            let target = target.trim_ascii_start();
            let value = target.trim_ascii_end();
            let referent = String::from_utf8_lossy(value);
            if !crate::refs::is_valid_ref_name(&referent) {
                self.issue(
                    &name,
                    "badReferentName",
                    &format!("invalid referent name '{referent}'"),
                );
            } else if name == "HEAD" && !value.starts_with(b"refs/heads/") {
                self.issue(
                    &name,
                    "badHeadTarget",
                    &format!("HEAD points to non-branch '{referent}'"),
                );
            } else if !value.starts_with(b"refs/")
                && !value.iter().all(|b| b.is_ascii_uppercase() || *b == b'_')
            {
                self.issue(
                    &name,
                    "symrefTargetIsNotARef",
                    &format!("symref target '{referent}' is not a reference"),
                );
            }
            &target[value.len()..]
        } else if let Some((hex, tail)) = data.split_at_checked(self.width)
            && hex.iter().all(u8::is_ascii_hexdigit)
        {
            tail
        } else {
            self.issue(&name, "badRefContent", "invalid ref content");
            return Ok(());
        };
        if rest.is_empty() || data.starts_with(b"ref:") && !data.ends_with(b"\n") {
            self.issue(&name, "refMissingNewline", "misses LF at the end");
        } else if rest != b"\n" {
            self.issue(
                &name,
                "trailingRefContent",
                &format!("has trailing garbage: '{}'", String::from_utf8_lossy(rest)),
            );
        }
        Ok(())
    }

    fn packed(&mut self, data: &[u8]) {
        if data.is_empty() {
            self.issue("packed-refs", "emptyPackedRefsFile", "file is empty");
            return;
        }
        let mut sorted = false;
        let mut previous = None;
        for (i, line) in data.split_inclusive(|&b| b == b'\n').enumerate() {
            let loc = || format!("packed-refs line {}", i + 1);
            let Some(line) = line.strip_suffix(b"\n") else {
                self.issue(
                    &loc(),
                    "packedRefEntryNotTerminated",
                    &format!(
                        "'{}' is not terminated with a newline",
                        String::from_utf8_lossy(line)
                    ),
                );
                break;
            };
            if i == 0 && line.starts_with(b"# pack-refs with:") {
                sorted = line.split(u8::is_ascii_whitespace).any(|s| s == b"sorted");
                continue;
            }
            if let Some(peeled) = line.strip_prefix(b"^") {
                if peeled.len() != self.width
                    || !peeled.iter().all(u8::is_ascii_hexdigit)
                    || previous.is_none()
                {
                    self.issue(&loc(), "badPackedRefEntry", "invalid peeled object ID");
                }
                continue;
            }
            let Some((oid, tail)) = line.split_at_checked(self.width) else {
                self.issue(&loc(), "badPackedRefEntry", "invalid packed reference");
                continue;
            };
            if !oid.iter().all(u8::is_ascii_hexdigit) || !tail.starts_with(b" ") {
                self.issue(&loc(), "badPackedRefEntry", "invalid packed reference");
                continue;
            }
            let name = String::from_utf8_lossy(&tail[1..]);
            if !crate::refs::is_valid_ref_name(&name) {
                self.issue(&loc(), "badRefName", &format!("invalid refname '{name}'"));
            }
            if sorted
                && let Some(prev) = previous
                && name < prev
            {
                self.issue(
                    &loc(),
                    "packedRefUnsorted",
                    &format!("refname '{name}' is less than previous refname '{prev}'"),
                );
            }
            previous = Some(name);
        }
    }
}
