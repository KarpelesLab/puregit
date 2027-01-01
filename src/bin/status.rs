use super::*;

/// How `status` prints a report: what is not part of the comparison itself.
pub(super) struct StatusView {
    /// The current directory within the work tree (`""` or `a/b/`), which
    /// paths are shown relative to; empty when they are not to be.
    prefix: Vec<u8>,
    /// `core.quotePath`: whether non-ASCII bytes are escaped.
    quote_high: bool,
    /// Whether to print the `(use "git ..." to ...)` lines.
    hints: bool,
    /// `status.aheadBehind`: whether to count the commits the branch and its
    /// upstream differ by.
    ahead_behind: bool,
    /// Whether this is what `commit` prints when there is nothing to commit,
    /// which words the unborn-branch line differently.
    pub(super) commit: bool,
    /// Whether this is for scripts, for which nothing new was added to the
    /// format: whatever changed about a submodule is an `M`.
    porcelain: bool,
    colors: color::Palette,
}

/// The configuration `status` reads: the system's, the user's and the
/// repository's, which wins.
pub(super) struct StatusConfig(pub(super) puregit::config::Config);

impl StatusConfig {
    pub(super) fn load(repo: &Repository) -> StatusConfig {
        // What makes this fail makes the comparison itself fail, with a
        // message: there is no need to report it here.
        StatusConfig(repo.effective_config().unwrap_or_default())
    }

    pub(super) fn get(&self, section: &str, sub: Option<&str>, name: &str) -> Option<&str> {
        self.0.get(section, sub, name)
    }

    /// A boolean setting; like git, a value that is not one is an error.
    pub(super) fn bool(&self, section: &str, name: &str) -> Result<Option<bool>, Fail> {
        let Some(v) = self.get(section, None, name) else {
            return Ok(None);
        };
        match status_bool(v) {
            Some(b) => Ok(Some(b)),
            None => Err(Fail::Fatal(format!(
                "bad boolean config value '{v}' for '{section}.{}'",
                name.to_ascii_lowercase()
            ))),
        }
    }

    /// The comparison settings from the configuration.
    pub(super) fn options(&self) -> Result<puregit::status::StatusOptions, Fail> {
        // `status.*` wins over `diff.*`, for either setting.
        let mut renames = true;
        for section in ["status", "diff"] {
            match self.get(section, None, "renames") {
                None => continue,
                // Copies are not detected; the renames among them are.
                Some("copies" | "copy") => {}
                Some(_) => renames = self.bool(section, "renames")? != Some(false),
            }
            break;
        }
        let mut detect = puregit::rename::RenameOptions::new();
        let limit = self
            .get("status", None, "renameLimit")
            .or_else(|| self.get("diff", None, "renameLimit"));
        // Zero and negative values lift the limit.
        if let Some(limit) = limit.and_then(|v| v.trim().parse::<i64>().ok()) {
            detect.limit = usize::try_from(limit).unwrap_or(0);
        }
        let mut options =
            puregit::status::StatusOptions::new().with_renames(renames.then_some(detect));
        if let Some(mode) = self.get("status", None, "showUntrackedFiles") {
            options.untracked = untracked_mode(mode)?;
        }
        if let Some(what) = self.get("diff", None, "ignoreSubmodules") {
            options.submodule_default = ignored_in_submodules(what)?;
        }
        Ok(options)
    }

    /// The presentation settings, for a command run in the current directory.
    pub(super) fn view(&self, repo: &Repository) -> Result<StatusView, Fail> {
        // `GIT_ADVICE=0` turns every hint off.
        let advice = std::env::var("GIT_ADVICE")
            .ok()
            .and_then(|v| status_bool(&v));
        Ok(StatusView {
            prefix: if self.bool("status", "relativePaths")? == Some(false) {
                Vec::new()
            } else {
                Cwd::of(repo)?.prefix
            },
            quote_high: self.bool("core", "quotePath")? != Some(false),
            hints: advice != Some(false) && self.bool("advice", "statusHints")? != Some(false),
            ahead_behind: self.bool("status", "aheadBehind")? != Some(false),
            commit: false,
            porcelain: false,
            colors: color::Palette::new(
                &self.0,
                "status",
                color::use_color(&self.0, "status")?,
                &[
                    ("added", "green"),
                    ("changed", "red"),
                    ("unmerged", "red"),
                    ("untracked", "red"),
                    ("localBranch", "green"),
                    ("remoteBranch", "red"),
                    ("branch", "normal"),
                    ("nobranch", "red"),
                ],
            )?,
        })
    }
}

/// git's reading of a boolean, `None` if `v` is not one.
pub(super) fn status_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" | "" => Some(false),
        n => n.parse::<i64>().ok().map(|n| n != 0),
    }
}

/// The value of `--untracked-files=` or `status.showUntrackedFiles`.
fn untracked_mode(v: &str) -> Result<puregit::status::UntrackedFiles, Fail> {
    use puregit::status::UntrackedFiles;
    match v {
        "all" => Ok(UntrackedFiles::All),
        "normal" => Ok(UntrackedFiles::Normal),
        "no" => Ok(UntrackedFiles::No),
        v => match status_bool(v) {
            Some(true) => Ok(UntrackedFiles::Normal),
            Some(false) => Ok(UntrackedFiles::No),
            None => Err(format!("Invalid untracked files mode '{v}'").into()),
        },
    }
}

/// The value of `--ignore-submodules=` or `diff.ignoreSubmodules`.
fn ignored_in_submodules(v: &str) -> Result<IgnoreSubmodules, Fail> {
    IgnoreSubmodules::from_name(v)
        .ok_or_else(|| format!("bad --ignore-submodules argument: {v}").into())
}

/// Reads the number of `-M<n>` the way git does: `<n>%` is a percentage, a
/// number with a decimal point is taken as it is (`-M0.5`, `-M1.0`), and bare
/// digits are what follows the decimal point (`-M5` and `-M50` are both 50%).
/// Nothing usable, or zero, means the default.
pub(super) fn rename_threshold(v: &str) -> Option<puregit::rename::Similarity> {
    use puregit::rename::Similarity;
    let (number, percent) = match v.strip_suffix('%') {
        Some(n) => (n, true),
        None => (v, false),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if !(whole.bytes().chain(fraction.bytes())).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits: String = format!("{whole}{fraction}").chars().take(15).collect();
    let whole_digits = if percent || number.contains('.') {
        whole.len()
    } else {
        0
    };
    let mut scale = 10u64.pow(digits.len().saturating_sub(whole_digits) as u32);
    if percent {
        scale *= 100;
    }
    let value = digits.parse::<u64>().ok()?;
    Some(Similarity::from_ratio(value, scale)).filter(|s| *s > Similarity::MIN)
}

impl StatusView {
    /// `path` relative to the current directory, quoted for the long format.
    fn path(&self, path: &[u8]) -> Vec<u8> {
        let path = Cwd::relative_to(path, &self.prefix);
        quote_path_bytes(&path, self.quote_high)
    }

    /// [`path`](Self::path) for the short format, which also quotes a path
    /// with a space in it.
    fn short_path(&self, path: &[u8]) -> Vec<u8> {
        let mut out = self.path(path);
        if out.contains(&b' ') && !out.starts_with(b"\"") {
            out.insert(0, b'"');
            out.push(b'"');
        }
        out
    }

    fn branch_header(&self, repo: &Repository, v2: bool, end: u8, out: &mut Vec<u8>) -> CmdResult {
        let head = repo.head_id().ok();
        let branch = head_branch(repo);
        let name = branch.as_deref().map(shorten_ref);
        let mut line = |s: &str| {
            out.extend_from_slice(s.as_bytes());
            out.push(end);
        };
        let name = name.map(|s| self.colors.paint("localBranch", &s));
        let mut short = if head.is_none() {
            format!("## No commits yet on {}", name.as_deref().unwrap_or("HEAD"))
        } else {
            format!("## {}", name.as_deref().unwrap_or("HEAD (no branch)"))
        };
        if v2 {
            line(&format!(
                "# branch.oid {}",
                head.map_or_else(|| "(initial)".to_owned(), |h| h.to_hex())
            ));
            line(&format!(
                "# branch.head {}",
                name.as_deref().unwrap_or("(detached)")
            ));
        }
        if let Some(upstream) = branch.as_deref().and_then(|b| upstream_ref(repo, b)) {
            let target = shorten_ref(&upstream);
            if v2 {
                line(&format!("# branch.upstream {target}"));
            } else {
                short.push_str(&format!(
                    "...{}",
                    self.colors.paint("remoteBranch", &target)
                ));
            }
            if let (Some(head), Ok(tip)) = (head, repo.refs().resolve(&upstream)) {
                if !self.ahead_behind && head != tip {
                    if v2 {
                        line("# branch.ab +? -?");
                    } else {
                        short.push_str(" [different]");
                    }
                } else {
                    let (ahead, behind) = if head == tip {
                        (0, 0)
                    } else {
                        ahead_behind(repo, head, tip)?
                    };
                    if v2 {
                        line(&format!("# branch.ab +{ahead} -{behind}"));
                    } else {
                        let mut changes = Vec::new();
                        if ahead > 0 {
                            changes.push(format!("ahead {ahead}"));
                        }
                        if behind > 0 {
                            changes.push(format!("behind {behind}"));
                        }
                        if !changes.is_empty() {
                            short.push_str(&format!(" [{}]", changes.join(", ")));
                        }
                    }
                }
            } else {
                short.push_str(" [gone]");
            }
        }
        if !v2 {
            line(&short);
        }
        Ok(())
    }

    fn short(
        &self,
        repo: &Repository,
        report: &puregit::status::StatusReport,
        branch: bool,
        nul: bool,
        v2: bool,
    ) -> Result<Vec<u8>, Fail> {
        use puregit::status::{ChangeKind, FileChange, UnmergedKind, UnmergedPath};
        let code = |kind: ChangeKind| match kind {
            ChangeKind::Added => b'A',
            ChangeKind::Deleted => b'D',
            ChangeKind::TypeChanged => b'T',
            ChangeKind::Renamed => b'R',
            _ => b'M',
        };
        #[derive(Default)]
        struct Row<'a> {
            index: Option<&'a FileChange>,
            work: Option<&'a FileChange>,
            unmerged: Option<&'a UnmergedPath>,
        }
        let mut rows: BTreeMap<&[u8], Row<'_>> = BTreeMap::new();
        for change in &report.staged {
            rows.entry(&change.path).or_default().index = Some(change);
        }
        for change in &report.unstaged {
            rows.entry(&change.path).or_default().work = Some(change);
        }
        for u in &report.unmerged {
            rows.entry(&u.path).or_default().unmerged = Some(u);
        }

        let mut out = Vec::new();
        let end = if nul { 0 } else { b'\n' };
        if branch {
            self.branch_header(repo, v2, end, &mut out)?;
        }
        let zero = ObjectId::zero(repo.algo());
        let path_name = |path: &[u8]| {
            if nul {
                path.to_vec()
            } else if v2 {
                self.path(path)
            } else {
                self.short_path(path)
            }
        };
        let work = if v2 && !report.unmerged.is_empty() {
            Some(open_work_dir(&Cwd::in_work_tree(repo)?.root)?)
        } else {
            None
        };
        let mut rows: Vec<_> = rows.into_iter().collect();
        // v2 emits conflict records after all ordinary and renamed entries.
        if v2 {
            rows.sort_by_key(|(_, r)| r.unmerged.is_some());
        }
        for (path, row) in rows {
            let xy = match row.unmerged.map(|u| u.kind) {
                Some(UnmergedKind::BothDeleted) => *b"DD",
                Some(UnmergedKind::AddedByUs) => *b"AU",
                Some(UnmergedKind::DeletedByThem) => *b"UD",
                Some(UnmergedKind::AddedByThem) => *b"UA",
                Some(UnmergedKind::DeletedByUs) => *b"DU",
                Some(UnmergedKind::BothAdded) => *b"AA",
                Some(UnmergedKind::BothModified) => *b"UU",
                None => [row.index, row.work].map(|c| match c {
                    None => {
                        if v2 {
                            b'.'
                        } else {
                            b' '
                        }
                    }
                    Some(c) => match c.submodule {
                        Some(sub) if !self.porcelain && !sub.new_commits => {
                            if sub.modified_content { b'm' } else { b'?' }
                        }
                        _ => code(c.kind),
                    },
                }),
            };
            let rename = row
                .index
                .filter(|c| c.old_path.is_some())
                .or_else(|| row.work.filter(|c| c.old_path.is_some()));
            let old = rename.and_then(|c| c.old_path.as_deref());
            if v2 {
                let kind = if row.unmerged.is_some() {
                    b'u'
                } else if old.is_some() {
                    b'2'
                } else {
                    b'1'
                };
                out.extend([kind, b' ', xy[0], xy[1], b' ']);
                let index = match row.index {
                    Some(c) => c.new,
                    None => row.work.and_then(|c| c.old),
                };
                let head = row.index.or(row.work).and_then(|c| c.old);
                let worktree = row.work.map_or(index, |c| c.new);
                let submodule = [head, index, worktree]
                    .into_iter()
                    .flatten()
                    .any(|e| e.0 == FileMode::Gitlink);
                let mut sub = if submodule { *b"S..." } else { *b"N..." };
                if let Some(change) = row.work.and_then(|c| c.submodule) {
                    if change.new_commits {
                        sub[1] = b'C';
                    }
                    if change.modified_content {
                        sub[2] = b'M';
                    }
                    if change.untracked_content {
                        sub[3] = b'U';
                    }
                }
                out.extend(sub);
                if let Some(u) = row.unmerged {
                    let stages = u.stages.map(|s| s.unwrap_or((0, zero)));
                    let mode = work
                        .as_ref()
                        .unwrap()
                        .read(path)?
                        .map_or(0, |e| mode_num(e.mode));
                    for (m, _) in stages {
                        write!(out, " {m:06o}")?;
                    }
                    write!(out, " {mode:06o}")?;
                    for (_, id) in stages {
                        write!(out, " {id}")?;
                    }
                } else {
                    for entry in [head, index, worktree] {
                        write!(out, " {:06o}", entry.map_or(0, |e| mode_num(e.0)))?;
                    }
                    for entry in [head, index] {
                        write!(out, " {}", entry.map_or(zero, |e| e.1))?;
                    }
                    if let Some(score) = rename.and_then(|c| c.similarity) {
                        write!(out, " R{}", score.percent())?;
                    }
                }
            } else if row.unmerged.is_some() {
                self.colors.write(&mut out, "unmerged", &xy)?;
            } else {
                for (status, slot) in xy.into_iter().zip(["added", "changed"]) {
                    if status == b' ' {
                        out.push(status);
                    } else {
                        self.colors.write(&mut out, slot, &[status])?;
                    }
                }
            }
            out.push(b' ');
            if !nul
                && !v2
                && let Some(old) = old
            {
                out.extend(path_name(old));
                out.extend_from_slice(b" -> ");
            }
            out.extend(path_name(path));
            if (nul || v2)
                && let Some(old) = old
            {
                out.push(if nul { 0 } else { b'\t' });
                out.extend(path_name(old));
            }
            out.push(end);
        }
        for path in &report.untracked {
            self.colors
                .write(&mut out, "untracked", if v2 { b"?" } else { b"??" })?;
            out.push(b' ');
            out.extend(path_name(path));
            out.push(end);
        }
        Ok(out)
    }

    /// The long format, which is also what `commit` prints when there is
    /// nothing to commit. `untracked` is the mode `report` was made with.
    pub(super) fn long(
        &self,
        repo: &Repository,
        report: &puregit::status::StatusReport,
        untracked: puregit::status::UntrackedFiles,
    ) -> Result<Vec<u8>, Fail> {
        use puregit::status::{ChangeKind, FileChange, UnmergedKind, UntrackedFiles};
        let mut out: Vec<u8> = Vec::new();
        let head = repo.head_id().ok();

        // Where HEAD is.
        let mut say = |line: &str| {
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
        };
        match (head_branch(repo), &head) {
            (Some(branch), _) => {
                let name = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
                say(&format!("On branch {}", self.colors.paint("branch", name)));
            }
            (None, Some(_))
                if repo.git_dir().join("rebase-merge").is_dir()
                    || repo.git_dir().join("rebase-apply/rebasing").exists() =>
            {
                for line in self.rebase_status(repo, !report.unmerged.is_empty())? {
                    say(&line);
                }
            }
            (None, Some(id)) => {
                let label = detached_label(repo, id);
                say(label.as_deref().unwrap_or("Not currently on any branch."));
            }
            (None, None) => say("Not currently on any branch."),
        }
        for line in self.tracking(repo, head)? {
            say(&line);
        }
        for line in self.in_progress(repo, !report.unmerged.is_empty()) {
            say(&line);
        }
        let cfg = repo.effective_config()?;
        if cfg.get_bool("core", None, "sparseCheckout") == Some(true) {
            let index = repo.sparse_index()?;
            let total = index.entries.len();
            if cfg.get_bool("index", None, "sparse") == Some(true)
                && cfg.get_bool("core", None, "sparseCheckoutCone") == Some(true)
            {
                say("You are in a sparse checkout.\n");
            } else if total > 0 {
                let visible = index
                    .entries
                    .iter()
                    .filter(|e| e.extended_flags & puregit::index::EXT_SKIP_WORKTREE == 0)
                    .count();
                let percent = (visible * 100).div_ceil(total);
                say(&format!(
                    "You are in a sparse checkout with {percent}% of tracked files present.\n"
                ));
            }
        }
        if head.is_none() {
            say(if self.commit {
                "\nInitial commit\n"
            } else {
                "\nNo commits yet\n"
            });
        }

        // The sections. Each is a title, hints, tab-indented entries and an
        // empty line.
        let section =
            |out: &mut Vec<u8>, slot: &str, title: &str, hints: &[&str], entries: Vec<Vec<u8>>| {
                if entries.is_empty() {
                    return;
                }
                out.extend_from_slice(format!("{title}:\n").as_bytes());
                for hint in hints.iter().filter(|_| self.hints) {
                    out.extend_from_slice(format!("  ({hint})\n").as_bytes());
                }
                for entry in entries {
                    out.push(b'\t');
                    self.colors
                        .write(out, slot, &entry)
                        .expect("writing to memory");
                    out.push(b'\n');
                }
                out.push(b'\n');
            };
        let changed = |changes: &[FileChange]| -> Vec<Vec<u8>> {
            changes
                .iter()
                .map(|c| {
                    let label = match c.kind {
                        ChangeKind::Added => "new file:   ",
                        ChangeKind::Deleted => "deleted:    ",
                        ChangeKind::TypeChanged => "typechange: ",
                        ChangeKind::Renamed => "renamed:    ",
                        _ => "modified:   ",
                    };
                    let mut entry = label.as_bytes().to_vec();
                    if let Some(old) = &c.old_path {
                        entry.extend_from_slice(&self.path(old));
                        entry.extend_from_slice(b" -> ");
                    }
                    entry.extend_from_slice(&self.path(&c.path));
                    if let Some(sub) = &c.submodule {
                        let what: Vec<&str> = [
                            (sub.new_commits, "new commits"),
                            (sub.modified_content, "modified content"),
                            (sub.untracked_content, "untracked content"),
                        ]
                        .into_iter()
                        .filter_map(|(is, what)| is.then_some(what))
                        .collect();
                        entry.extend_from_slice(format!(" ({})", what.join(", ")).as_bytes());
                    }
                    entry
                })
                .collect()
        };

        // While merging or cherry-picking git does not say how to unstage.
        let has = |name: &str| repo.git_dir().join(name).exists();
        let rebasing = has("rebase-merge") || has("rebase-apply");
        let merging = has("MERGE_HEAD") || (has("CHERRY_PICK_HEAD") && !rebasing);
        let unstage: &[&str] = match (merging, &head) {
            (true, _) => &[],
            (false, Some(_)) => &[r#"use "git restore --staged <file>..." to unstage"#],
            (false, None) => &[r#"use "git rm --cached <file>..." to unstage"#],
        };
        section(
            &mut out,
            "added",
            "Changes to be committed",
            unstage,
            changed(&report.staged),
        );

        let mut hints = unstage.to_vec();
        let deleted = report.unmerged.iter().filter(|u| {
            matches!(
                u.kind,
                UnmergedKind::BothDeleted | UnmergedKind::DeletedByUs | UnmergedKind::DeletedByThem
            )
        });
        let only_both_deleted = report
            .unmerged
            .iter()
            .all(|u| u.kind == UnmergedKind::BothDeleted);
        hints.push(if deleted.count() == 0 {
            r#"use "git add <file>..." to mark resolution"#
        } else if only_both_deleted {
            r#"use "git rm <file>..." to mark resolution"#
        } else {
            r#"use "git add/rm <file>..." as appropriate to mark resolution"#
        });
        let unmerged = report.unmerged.iter().map(|u| {
            let label = match u.kind {
                UnmergedKind::BothDeleted => "both deleted:    ",
                UnmergedKind::AddedByUs => "added by us:     ",
                UnmergedKind::DeletedByThem => "deleted by them: ",
                UnmergedKind::AddedByThem => "added by them:   ",
                UnmergedKind::DeletedByUs => "deleted by us:   ",
                UnmergedKind::BothAdded => "both added:      ",
                UnmergedKind::BothModified => "both modified:   ",
            };
            [label.as_bytes(), &self.path(&u.path)].concat()
        });
        section(
            &mut out,
            "unmerged",
            "Unmerged paths",
            &hints,
            unmerged.collect(),
        );

        let update = if report
            .unstaged
            .iter()
            .any(|c| c.kind == ChangeKind::Deleted)
        {
            r#"use "git add/rm <file>..." to update what will be committed"#
        } else {
            r#"use "git add <file>..." to update what will be committed"#
        };
        let mut hints = vec![
            update,
            r#"use "git restore <file>..." to discard changes in working directory"#,
        ];
        let dirty = |s: puregit::status::SubmoduleChange| s.modified_content || s.untracked_content;
        if (report.unstaged.iter()).any(|c| c.submodule.is_some_and(dirty)) {
            hints.push("commit or discard the untracked or modified content in submodules");
        }
        section(
            &mut out,
            "changed",
            "Changes not staged for commit",
            &hints,
            changed(&report.unstaged),
        );
        section(
            &mut out,
            "untracked",
            "Untracked files",
            &[r#"use "git add <file>..." to include in what will be committed"#],
            report.untracked.iter().map(|p| self.path(p)).collect(),
        );

        // The summary: why there is nothing to commit, if so.
        let hint = |text: &str, hint: &str| {
            if self.hints {
                format!("{text} ({hint})\n")
            } else {
                format!("{text}\n")
            }
        };
        // A resolved merge can be committed even if it changes nothing.
        let committable =
            !report.staged.is_empty() || (has("MERGE_HEAD") && report.unmerged.is_empty());
        let summary = if committable {
            if untracked == UntrackedFiles::No {
                hint(
                    "Untracked files not listed",
                    "use -u option to show untracked files",
                )
            } else {
                String::new()
            }
        } else if !report.unstaged.is_empty() || !report.unmerged.is_empty() {
            hint(
                "no changes added to commit",
                r#"use "git add" and/or "git commit -a""#,
            )
        } else if !report.untracked.is_empty() {
            hint(
                "nothing added to commit but untracked files present",
                r#"use "git add" to track"#,
            )
        } else if head.is_none() {
            hint(
                "nothing to commit",
                r#"create/copy files and use "git add" to track"#,
            )
        } else if untracked == UntrackedFiles::No {
            hint("nothing to commit", "use -u to show untracked files")
        } else {
            "nothing to commit, working tree clean\n".to_string()
        };
        out.extend_from_slice(summary.as_bytes());
        Ok(out)
    }

    /// How the current branch, at commit `head`, stands to its upstream: the
    /// lines to print, the last one empty. Nothing without an upstream, or on
    /// a branch without commits.
    fn tracking(&self, repo: &Repository, head: Option<ObjectId>) -> Result<Vec<String>, Fail> {
        let (Some(head), Some(branch)) = (head, head_branch(repo)) else {
            return Ok(Vec::new());
        };
        let Some(upstream) = upstream_ref(repo, &branch) else {
            return Ok(Vec::new());
        };
        let name = shorten_ref(&upstream);
        let commits = |n: usize| if n == 1 { "commit" } else { "commits" };
        let (mut lines, hint) = match repo.refs().resolve(&upstream) {
            Err(_) => (
                vec![format!(
                    "Your branch is based on '{name}', but the upstream is gone."
                )],
                r#"use "git branch --unset-upstream" to fixup"#,
            ),
            Ok(id) if id == head => (
                vec![format!("Your branch is up to date with '{name}'.")],
                "",
            ),
            Ok(_) if !self.ahead_behind => (
                vec![format!(
                    "Your branch and '{name}' refer to different commits."
                )],
                r#"use "git status --ahead-behind" for details"#,
            ),
            Ok(id) => match ahead_behind(repo, head, id)? {
                (ahead, 0) => (
                    vec![format!(
                        "Your branch is ahead of '{name}' by {ahead} {}.",
                        commits(ahead)
                    )],
                    r#"use "git push" to publish your local commits"#,
                ),
                (0, behind) => (
                    vec![format!(
                        "Your branch is behind '{name}' by {behind} {}, and can be fast-forwarded.",
                        commits(behind)
                    )],
                    r#"use "git pull" to update your local branch"#,
                ),
                (ahead, behind) => (
                    vec![
                        format!("Your branch and '{name}' have diverged,"),
                        format!(
                            "and have {ahead} and {behind} different commits each, respectively."
                        ),
                    ],
                    r#"use "git pull" if you want to integrate the remote branch with yours"#,
                ),
            },
        };
        if self.hints && !hint.is_empty() {
            lines.push(format!("  ({hint})"));
        }
        lines.push(String::new());
        Ok(lines)
    }

    /// Show progress and the next action for either Git rebase backend.
    fn rebase_status(&self, repo: &Repository, conflicts: bool) -> Result<Vec<String>, Fail> {
        let dir = WorkDir::open(repo.git_dir())?;
        let prefix = if dir.kind(b"rebase-merge")? == Some(FileType::Directory) {
            "rebase-merge"
        } else {
            "rebase-apply"
        };
        let read = |name: &str| -> Result<Option<String>, Fail> {
            Ok(dir
                .read_file(format!("{prefix}/{name}").as_bytes())?
                .map(|s| lossy(&s).trim().to_owned()))
        };
        let short = |s: &str| {
            ObjectId::from_hex(repo.algo(), s)
                .map_or_else(|_| s.to_string(), |id| abbrev(repo, &id))
        };
        let onto = short(&read("onto")?.unwrap_or_default());
        let branch = read("head-name")?.unwrap_or_default();
        let branch = branch.strip_prefix("refs/heads/");
        let interactive = read("interactive")?.is_some();
        let mut lines = Vec::new();
        let kind = if interactive { "interactive " } else { "" };
        lines.push(format!("{kind}rebase in progress; onto {onto}"));
        if interactive {
            for (file, done) in [("done", true), ("git-rebase-todo", false)] {
                let text = read(file)?.unwrap_or_default();
                let steps: Vec<_> = text
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with('#'))
                    .collect();
                let n = steps.len();
                if n == 0 {
                    lines.push(
                        if done {
                            "No commands done."
                        } else {
                            "No commands remaining."
                        }
                        .into(),
                    );
                    continue;
                }
                let plural = if n == 1 { "" } else { "s" };
                if done {
                    lines.push(format!(
                        "Last command{plural} done ({n} command{plural} done):"
                    ));
                    if n > 2 && self.hints {
                        lines.push(format!("  (see more in file .git/{prefix}/done)"));
                    }
                } else {
                    lines.push(format!(
                        "Next command{plural} to do ({n} remaining command{plural}):"
                    ));
                }
                let skip = if done { n.saturating_sub(2) } else { 0 };
                for line in steps.into_iter().skip(skip).take(2) {
                    let mut fields = line.split_ascii_whitespace();
                    let mut text = String::new();
                    if let Some(cmd) = fields.next() {
                        text.push_str(cmd);
                        for field in fields {
                            text.push(' ');
                            if ObjectId::from_hex(repo.algo(), field).is_ok() {
                                text.push_str(&short(field));
                                text.push_str(line.split_once(field).unwrap().1);
                                break;
                            }
                            text.push_str(field);
                        }
                    }
                    lines.push(format!("   {text}"));
                }
                if !done && self.hints {
                    lines.push(r#"  (use "git rebase --edit-todo" to view and edit)"#.into());
                }
            }
        }
        let editing = !conflicts && interactive && dir.kind(b"MERGE_MSG")?.is_none();
        lines.push(match (branch, editing) {
            (Some(name), false) => {
                format!("You are currently rebasing branch '{name}' on '{onto}'.")
            }
            (None, false) => "You are currently rebasing.".into(),
            (Some(name), true) => format!(
                "You are currently editing a commit while rebasing branch '{name}' on '{onto}'."
            ),
            (None, true) => "You are currently editing a commit during a rebase.".into(),
        });
        if self.hints {
            let hints: &[&str] = if editing {
                &[
                    r#"use "git commit --amend" to amend the current commit"#,
                    r#"use "git rebase --continue" once you are satisfied with your changes"#,
                ]
            } else if conflicts {
                &[
                    r#"fix conflicts and then run "git rebase --continue""#,
                    r#"use "git rebase --skip" to skip this patch"#,
                    r#"use "git rebase --abort" to check out the original branch"#,
                ]
            } else {
                &[r#"all conflicts fixed: run "git rebase --continue""#]
            };
            lines.extend(hints.iter().map(|hint| format!("  ({hint})")));
        }
        lines.push(String::new());
        Ok(lines)
    }

    fn in_progress(&self, repo: &Repository, conflicts: bool) -> Vec<String> {
        let read = |name: &str| std::fs::read_to_string(repo.git_dir().join(name)).ok();
        let has = |name: &str| repo.git_dir().join(name).exists();
        // An id read from one of the state files, abbreviated.
        let short = |text: &str| {
            ObjectId::from_hex(repo.algo(), text.trim())
                .map(|id| abbrev(repo, &id))
                .ok()
        };
        let mut lines = Vec::new();
        let mut state = |title: String, hints: &[&str]| {
            lines.push(title);
            for hint in hints.iter().filter(|_| self.hints) {
                lines.push(format!("  ({hint})"));
            }
            lines.push(String::new());
        };

        if has("MERGE_HEAD") {
            if conflicts {
                state(
                    "You have unmerged paths.".into(),
                    &[
                        r#"fix conflicts and run "git commit""#,
                        r#"use "git merge --abort" to abort the merge"#,
                    ],
                );
            } else {
                state(
                    "All conflicts fixed but you are still merging.".into(),
                    &[r#"use "git commit" to conclude merge"#],
                );
            }
        } else if !has("rebase-merge") && !has("rebase-apply") {
            for (file, doing, command) in [
                ("CHERRY_PICK_HEAD", "cherry-picking", "cherry-pick"),
                ("REVERT_HEAD", "reverting", "revert"),
            ] {
                let Some(id) = read(file).and_then(|t| short(&t)) else {
                    continue;
                };
                let next = if conflicts {
                    "fix conflicts and run"
                } else {
                    "all conflicts fixed: run"
                };
                state(
                    format!("You are currently {doing} commit {id}."),
                    &[
                        &format!(r#"{next} "git {command} --continue""#),
                        &format!(r#"use "git {command} --skip" to skip this patch"#),
                        &format!(
                            r#"use "git {command} --abort" to cancel the {command} operation"#
                        ),
                    ],
                );
                break;
            }
        }
        if has("BISECT_LOG") {
            // Holds the branch name, or the id of a detached HEAD.
            let title = match read("BISECT_START") {
                Some(start) => {
                    let start = start.trim();
                    let from = short(start).unwrap_or_else(|| shorten_ref(start));
                    format!("You are currently bisecting, started from branch '{from}'.")
                }
                None => "You are currently bisecting.".into(),
            };
            state(
                title,
                &[r#"use "git bisect reset" to get back to the original branch"#],
            );
        }
        lines
    }
}

/// The full name of the ref `branch` (a full name itself) tracks, following
/// `branch.<name>.remote` and `.merge` through the remote's fetch refspecs. The
/// ref need not exist. `None` without an upstream, or if the remote does not
/// fetch it.
pub(super) fn upstream_ref(repo: &Repository, branch: &str) -> Option<String> {
    let config = repo.effective_config().ok()?;
    let name = branch.strip_prefix("refs/heads/")?;
    let remote = config.get("branch", Some(name), "remote")?;
    let merge = config.get("branch", Some(name), "merge")?;
    if remote == "." {
        return Some(merge.to_string());
    }
    for spec in config.get_all("remote", Some(remote), "fetch") {
        let spec = spec.strip_prefix('+').unwrap_or(spec);
        let Some((src, dst)) = spec.split_once(':') else {
            continue;
        };
        match (src.split_once('*'), dst.split_once('*')) {
            (Some((before, after)), Some((to_before, to_after))) => {
                if let Some(middle) = merge
                    .strip_prefix(before)
                    .and_then(|m| m.strip_suffix(after))
                {
                    return Some(format!("{to_before}{middle}{to_after}"));
                }
            }
            (None, None) if src == merge => return Some(dst.to_string()),
            _ => {}
        }
    }
    None
}

/// How many commits are reachable from `ours` but not from `theirs`, and the
/// other way round.
///
/// Both histories are walked together, newest commit first, marking each commit
/// with the sides that reach it. Once everything still queued is known to both
/// sides, only older, common history is left and the walk ends: the cost is
/// that of the part that differs, not of the whole history. The marks of a
/// commit can still grow after its visit when dates are out of order; it is
/// then visited again, and the walk goes on as long as something queued is not
/// older than every commit counted.
fn ahead_behind(
    repo: &Repository,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<(usize, usize), Fail> {
    const BOTH: u8 = 0b11;
    // At a shallow boundary the parents are recorded but not there.
    let shallow: BTreeSet<ObjectId> = repo.shallow()?.into_iter().collect();
    let mut commits: BTreeMap<ObjectId, (u8, i64, Vec<ObjectId>)> = BTreeMap::new();
    let mut queue: BTreeSet<(i64, ObjectId)> = BTreeSet::new();
    let mut pending = vec![(ours, 0b01), (theirs, 0b10)];
    loop {
        for (id, marks) in pending.drain(..) {
            let entry = match commits.entry(id) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let c = read_commit(repo, &id)?;
                    let parents = if shallow.contains(&id) {
                        Vec::new()
                    } else {
                        c.parents
                    };
                    e.insert((0, c.committer.time, parents))
                }
            };
            if entry.0 | marks != entry.0 {
                entry.0 |= marks;
                queue.insert((entry.1, id));
            }
        }
        let one_sided = |id: &ObjectId| commits[id].0 != BOTH;
        if !queue.iter().any(|(_, id)| one_sided(id)) {
            let oldest = commits.values().filter(|c| c.0 != BOTH).map(|c| c.1).min();
            if queue.last().map(|q| q.0) < oldest || oldest.is_none() {
                break;
            }
        }
        let Some((_, id)) = queue.pop_last() else {
            break;
        };
        let (marks, _, parents) = &commits[&id];
        pending.extend(parents.iter().map(|p| (*p, *marks)));
    }
    let count = |side: u8| commits.values().filter(|c| c.0 == side).count();
    Ok((count(0b01), count(0b10)))
}

fn report(
    repo: &Repository,
    config: &StatusConfig,
    options: &puregit::status::StatusOptions,
) -> puregit::Result<puregit::status::StatusReport> {
    use puregit::status::{Monitor, status_with, status_with_monitor};
    let Some(name) = config
        .get("core", None, "fsmonitor")
        .filter(|v| status_bool(v).is_none())
        .filter(|_| {
            matches!(
                config.get("core", None, "fsmonitorhookversion"),
                None | Some("2")
            )
        })
    else {
        return status_with(repo, options);
    };
    let Some(path) = hooks::Hooks::new(repo)
        .ok()
        .and_then(|h| h.monitor_path(name))
    else {
        return status_with(repo, options);
    };
    let identity = [
        path.as_os_str().as_encoded_bytes(),
        b"\0",
        config.0.serialize().as_bytes(),
    ]
    .concat();
    let monitor = Monitor {
        identity: &identity,
        query: &|token| external::monitor(repo, &path, token),
    };
    status_with_monitor(repo, options, Some(&monitor))
}

/// The part of a status report that the pathspecs in `spec` select.
///
/// A rename counts as one only if both of its ends are selected; with one of
/// them out of sight, it is an addition or a deletion. Untracked directories
/// are looked into: one is a single entry only if the pathspecs select it as
/// such (`dir`, `dir/*`), while `dir/*.c` names files in it.
fn status_of(
    repo: &Repository,
    config: &StatusConfig,
    options: &puregit::status::StatusOptions,
    spec: &Pathspec,
) -> Result<puregit::status::StatusReport, Fail> {
    use puregit::status::{ChangeKind, UntrackedFiles};
    let mut options = options.clone();
    let collapse = options.untracked == UntrackedFiles::Normal;
    if collapse {
        options.untracked = UntrackedFiles::All;
    }
    let mut report = report(repo, config, &options)?;
    for list in [&mut report.staged, &mut report.unstaged] {
        list.retain_mut(|change| {
            if let Some(old) = change.old_path.take_if(|old| !spec.matches(old)) {
                // The old path is out of the picture: a new file.
                drop(old);
                change.kind = ChangeKind::Added;
                change.old = None;
                change.similarity = None;
            }
            if spec.matches(&change.path) {
                return true;
            }
            let Some(old) = change.old_path.take() else {
                return false;
            };
            // Only the old path is left: a deleted file.
            change.path = old;
            change.kind = ChangeKind::Deleted;
            change.new = None;
            change.similarity = None;
            true
        });
        list.sort_by(|a, b| a.path.cmp(&b.path));
    }
    report.unmerged.retain(|u| spec.matches(&u.path));
    report.untracked.retain(|p| spec.matches(p));
    if collapse && !report.untracked.is_empty() {
        let index = repo.index()?;
        let tracked: BTreeSet<&[u8]> = index.entries.iter().map(|e| &e.path[..]).collect();
        let tracked_dirs: BTreeSet<&[u8]> = tracked.iter().flat_map(|p| parents(p)).collect();
        let mut shown = BTreeSet::new();
        for path in &report.untracked {
            let dir = parents(path)
                .filter(|d| !tracked_dirs.contains(d))
                .find(|d| spec.matches(&[d, &b"/"[..]].concat()));
            match dir {
                // In the place of a tracked file, which is reported deleted.
                Some(dir) if tracked.contains(dir) => {}
                Some(dir) => {
                    shown.insert([dir, b"/"].concat());
                }
                None => {
                    shown.insert(path.clone());
                }
            }
        }
        report.untracked = shown.into_iter().collect();
    }
    Ok(report)
}

pub(super) fn cmd_status(args: &[Vec<u8>]) -> CmdResult {
    use puregit::status::UntrackedFiles;
    const SYN: &str = "status [<options>] [--] [<pathspec>...]";
    #[derive(Clone, Copy, PartialEq)]
    enum Format {
        Long,
        Short,
        Porcelain,
        V2,
    }
    let mut format = None;
    let mut untracked = None;
    let mut ahead_behind = None;
    let mut ignore_submodules = None;
    // `Some(None)` is `-M` without a number.
    let mut find_renames = None;
    let mut no_renames = false;
    let mut only_paths = false;
    let mut paths = Vec::new();
    let mut branch = None;
    let mut nul = false;
    let args = split_flags(args, "sbz");
    for a in &args {
        match &lossy(a)[..] {
            _ if only_paths => paths.push(&a[..]),
            "--" => only_paths = true,
            "-z" | "--null" => nul = true,
            "-b" | "--branch" => branch = Some(true),
            "--no-branch" => branch = Some(false),
            "--porcelain=v2" | "--porcelain=2" => format = Some(Format::V2),
            "--porcelain" | "--porcelain=v1" | "--porcelain=1" => format = Some(Format::Porcelain),
            "-s" | "--short" => format = Some(Format::Short),
            "--long" | "--no-short" => format = Some(Format::Long),
            "-u" | "-uall" | "--untracked-files" => untracked = Some(UntrackedFiles::All),
            s if s.starts_with("-u") => untracked = Some(untracked_mode(&s[2..])?),
            s if s.starts_with("--untracked-files=") => {
                untracked = Some(untracked_mode(&s[18..])?);
            }
            "--ignore-submodules" => ignore_submodules = Some(IgnoreSubmodules::All),
            s if s.starts_with("--ignore-submodules=") => {
                ignore_submodules = Some(ignored_in_submodules(&s[20..])?);
            }
            "--ahead-behind" => ahead_behind = Some(true),
            "--no-ahead-behind" => ahead_behind = Some(false),
            "--renames" => no_renames = false,
            "--no-renames" => no_renames = true,
            "-M" | "--find-renames" => find_renames = Some(None),
            s if s.starts_with("-M") => find_renames = Some(rename_threshold(&s[2..])),
            s if s.starts_with("--find-renames=") => {
                find_renames = Some(rename_threshold(&s[15..]));
            }
            s if s.starts_with('-') => return Err(unknown_option("status", s, SYN)),
            _ => paths.push(&a[..]),
        }
    }
    let repo = open_here()?;
    let spec = Cwd::in_work_tree(&repo)?.pathspec(&paths)?;
    let config = StatusConfig::load(&repo);
    let mut options = config.options()?;
    options.trust_stat = true;
    options.untracked_cache = config.0.get_bool("core", None, "untrackedcache") == Some(true);
    // Unchanged files may never need a converter. Still diagnose bad settings.
    puregit::convert::ConvertSettings::from_config(&config.0, puregit::convert::Eol::NATIVE)?;
    if let Some(mode) = untracked {
        options.untracked = mode;
    }
    options.ignore_submodules = ignore_submodules;
    // `-M` turns detection on, even against `--no-renames`.
    if let Some(threshold) = find_renames {
        let mut detect = options.renames.take().unwrap_or_default();
        if let Some(threshold) = threshold {
            detect.min_similarity = threshold;
        }
        options.renames = Some(detect);
    } else if no_renames {
        options.renames = None;
    } else if args.iter().any(|a| a == b"--renames") && options.renames.is_none() {
        options.renames = Some(Default::default());
    }
    let format = match format {
        Some(Format::Long) if nul => {
            return Err("options '--long' and '-z' cannot be used together".into());
        }
        Some(f) => f,
        None if nul => Format::Porcelain,
        None if config.bool("status", "short")? == Some(true) => Format::Short,
        None => Format::Long,
    };

    let report = if spec.is_empty() {
        // Without the prefix for errors in settings, which git does not have.
        report(&repo, &config, &options).map_err(|e| match e {
            puregit::Error::Config(message) => Fail::Fatal(message),
            e => e.into(),
        })?
    } else {
        status_of(&repo, &config, &options, &spec)?
    };
    let mut view = config.view(&repo)?;
    if let Some(on) = ahead_behind {
        view.ahead_behind = on;
    }
    if nul || matches!(format, Format::Porcelain | Format::V2) {
        view.colors = color::Palette::default();
    }
    let out = match format {
        Format::Long => view.long(&repo, &report, options.untracked)?,
        _ => {
            if format == Format::Porcelain || nul {
                view.prefix.clear();
                view.porcelain = true;
            }
            let branch = branch.unwrap_or(
                format == Format::Short && config.bool("status", "branch")? == Some(true),
            );
            view.short(&repo, &report, branch, nul, format == Format::V2)?
        }
    };
    emit(&out);
    Ok(())
}
