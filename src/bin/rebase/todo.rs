//! Interactive rebase plans. Parse the entire edit before moving HEAD.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Pick,
    Edit,
    Reword,
    Fixup,
    FixupEdit,
    FixupReplace,
    Squash,
    Drop,
    Break,
    Exec,
    Label,
    Reset,
    UpdateRef,
    Merge,
    MergeEdit,
    Noop,
}

impl Action {
    pub(super) fn is_merge(self) -> bool {
        matches!(self, Self::Merge | Self::MergeEdit)
    }

    pub(super) fn writes_commit(self) -> bool {
        self.is_merge() || self.meld() || matches!(self, Self::Pick | Self::Reword | Self::Edit)
    }

    pub(super) fn meld(self) -> bool {
        matches!(
            self,
            Self::Fixup | Self::FixupEdit | Self::FixupReplace | Self::Squash
        )
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Pick => "pick",
            Self::Edit => "edit",
            Self::Reword => "reword",
            Self::Fixup | Self::FixupEdit | Self::FixupReplace => "fixup",
            Self::Squash => "squash",
            Self::Drop => "drop",
            Self::Break => "break",
            Self::Exec => "exec",
            Self::Label => "label",
            Self::Reset => "reset",
            Self::UpdateRef => "update-ref",
            Self::Merge | Self::MergeEdit => "merge",
            Self::Noop => "noop",
        }
    }
}

#[derive(Clone)]
pub(super) struct Instruction {
    pub(super) action: Action,
    pub(super) id: ObjectId,
    pub(super) subject: String,
    pub(super) empty: bool,
}

impl Instruction {
    pub(super) fn command(repo: &Repository, action: Action, subject: String) -> Self {
        Self {
            action,
            subject,
            id: ObjectId::zero(repo.algo()),
            empty: false,
        }
    }

    pub(super) fn render(&self) -> String {
        self.line(&self.id.to_hex())
    }
    fn line(&self, id: &str) -> String {
        let name = self.action.name();
        let flag = match self.action {
            Action::Break | Action::Noop => return format!("{name}\n"),
            Action::Exec | Action::Label | Action::Reset | Action::UpdateRef => {
                return format!("{name} {}\n", self.subject);
            }
            Action::Merge | Action::MergeEdit => {
                if self.id.is_zero() {
                    return format!("merge {}\n", self.subject);
                }
                let flag = if self.action == Action::Merge {
                    "-C"
                } else {
                    "-c"
                };
                return format!("merge {flag} {id} {}\n", self.subject);
            }
            Action::FixupEdit => " -c",
            Action::FixupReplace => " -C",
            _ => "",
        };
        let suffix = if self.empty { " # empty" } else { "" };
        format!("{name}{flag} {id} # {}{suffix}\n", self.subject)
    }
}

/// Place each marked commit directly after its target. Repeated markers
/// are peeled for matching, so a fixup of a fixup joins the same series.
pub(super) fn autosquash(items: &mut Vec<Instruction>) {
    // Never move a fixup across a branch point or a merge.
    if items.iter().any(|i| i.action != Action::Pick) {
        let mut run = Vec::new();
        let mut original = std::mem::take(items);
        for item in original.drain(..) {
            if item.action == Action::Pick {
                run.push(item);
            } else {
                autosquash(&mut run);
                items.append(&mut run);
                items.push(item);
            }
        }
        autosquash(&mut run);
        items.append(&mut run);
        return;
    }
    let mut titles = BTreeMap::new();
    let mut by_id = BTreeMap::new();
    let mut following: BTreeMap<usize, Vec<Instruction>> = BTreeMap::new();
    let mut main = Vec::new();
    for mut item in items.drain(..) {
        let mut title = item.subject.as_str();
        let mut action = None;
        while let Some((prefix, rest)) = title.split_once("! ") {
            let kind = match prefix {
                "fixup" => Action::Fixup,
                "squash" => Action::Squash,
                "amend" => Action::FixupReplace,
                _ => break,
            };
            action.get_or_insert(kind);
            title = rest.trim_start();
        }
        if let Some(kind) = action
            && !title.is_empty()
        {
            let index = titles.get(title).copied().or_else(|| {
                if title.len() >= 4 && title.bytes().all(|b| b.is_ascii_hexdigit()) {
                    let mut found =
                        by_id
                            .range(title.to_ascii_lowercase()..)
                            .take_while(|(id, _)| {
                                String::as_str(id).starts_with(&title.to_ascii_lowercase())
                            });
                    if let Some((_, idx)) = found.next()
                        && found.next().is_none()
                    {
                        return Some(*idx);
                    }
                }
                titles
                    .range(title.to_owned()..)
                    .take_while(|(s, _)| String::as_str(s).starts_with(title))
                    .map(|(_, i)| *i)
                    .min()
            });
            if let Some(index) = index {
                item.action = kind;
                by_id.insert(item.id.to_hex(), index);
                following.entry(index).or_default().push(item);
                continue;
            }
        }
        titles.entry(item.subject.clone()).or_insert(main.len());
        by_id.insert(item.id.to_hex(), main.len());
        main.push(item);
    }
    for (i, item) in main.into_iter().enumerate() {
        items.push(item);
        if let Some(mut more) = following.remove(&i) {
            items.append(&mut more);
        }
    }
}

impl Rebase<'_> {
    pub(super) fn parse_todo(
        &self,
        bytes: &[u8],
        previous: bool,
    ) -> Result<Vec<Instruction>, Fail> {
        let mut todo = Vec::new();
        let mut can_meld = previous;
        for (i, line) in lossy(bytes).lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = || Fail::Code(1, format!("error: invalid line {}: {line}", i + 1));
            let mut fields = line.split_ascii_whitespace().peekable();
            let action = match fields.next().unwrap() {
                "pick" | "p" => Action::Pick,
                "edit" | "e" => Action::Edit,
                "reword" | "r" => Action::Reword,
                "squash" | "s" => Action::Squash,
                "fixup" | "f" => match fields.peek() {
                    Some(&"-C") => {
                        fields.next();
                        Action::FixupReplace
                    }
                    Some(&"-c") => {
                        fields.next();
                        Action::FixupEdit
                    }
                    _ => Action::Fixup,
                },
                "drop" | "d" => Action::Drop,
                "break" | "b" => Action::Break,
                "noop" => Action::Noop,
                "exec" | "x" => Action::Exec,
                "label" | "l" => Action::Label,
                "reset" | "t" => Action::Reset,
                "update-ref" | "u" => Action::UpdateRef,
                "merge" | "m" => {
                    if fields.peek() == Some(&"-c") {
                        Action::MergeEdit
                    } else {
                        Action::Merge
                    }
                }
                _ => return Err(bad()),
            };
            if action.meld() && !can_meld {
                return Err(bad());
            }
            let (id, subject) =
                if matches!(action, Action::Label | Action::Reset | Action::UpdateRef) {
                    let name = fields.next().ok_or_else(bad)?;
                    if fields.next().is_some_and(|s| !s.starts_with('#'))
                        || (action == Action::Label && !refs::valid_label(name))
                        || (action == Action::UpdateRef
                            && (!refs::valid_update(name) || name == self.branch))
                    {
                        return Err(bad());
                    }
                    if action == Action::Reset {
                        can_meld = false;
                    }
                    (ObjectId::zero(self.repo.algo()), name.into())
                } else if action.is_merge() {
                    let id = if matches!(fields.peek(), Some(&"-C" | &"-c")) {
                        fields.next();
                        resolve_commit(self.repo, fields.next().ok_or_else(bad)?)
                            .map_err(|_| bad())?
                    } else {
                        ObjectId::zero(self.repo.algo())
                    };
                    let label = fields.peek().ok_or_else(bad)?;
                    if label.starts_with(['#', '-']) {
                        return Err(bad());
                    }
                    can_meld = true;
                    (id, fields.collect::<Vec<_>>().join(" "))
                } else if action == Action::Exec {
                    let (_, command) = line.split_once(char::is_whitespace).ok_or_else(bad)?;
                    if command.contains('\0') {
                        return Err(bad());
                    }
                    (
                        ObjectId::zero(self.repo.algo()),
                        command.trim_start().to_owned(),
                    )
                } else if matches!(action, Action::Noop | Action::Break) {
                    if fields.next().is_some_and(|s| !s.starts_with('#')) {
                        return Err(bad());
                    }
                    (ObjectId::zero(self.repo.algo()), String::new())
                } else {
                    let name = fields.next().ok_or_else(bad)?;
                    let id = resolve_commit(self.repo, name).map_err(|_| bad())?;
                    let commit = read_commit(self.repo, &id)?;
                    if commit.parents.len() > 1 {
                        return Err(bad());
                    }
                    can_meld |= action != Action::Drop;
                    (id, subject_of(&commit.message))
                };
            todo.push(Instruction {
                action,
                id,
                subject,
                empty: line.ends_with(" # empty"),
            });
        }
        Ok(todo)
    }

    pub(super) fn edit_todo(
        &self,
        items: &[Instruction],
        initial: bool,
    ) -> Result<Vec<Instruction>, Fail> {
        let mut text: String = items
            .iter()
            .map(|s| s.line(&abbrev(self.repo, &s.id)))
            .collect();
        if items.is_empty() && initial {
            text.push_str("noop\n");
        }
        text.push_str(&format!(
            "\n# Rebase {} onto {}\n",
            abbrev(self.repo, &self.original),
            abbrev(self.repo, &self.onto)
        ));
        text.push_str("# p, pick = use commit\n# r, reword = edit the message\n# e, edit = stop to amend\n# s, squash = combine with the previous commit\n# f, fixup [-C | -c] = combine and keep one message\n# l, label <name> = remember HEAD\n# m, merge [-C | -c <commit>] <label> = recreate a merge\n# t, reset <label> = reset HEAD to a label\n# u, update-ref <ref> = update a ref at the end of the rebase\n# x, exec <command> = run a shell command from the worktree root\n# b, break = pause before the next instruction\n# d, drop = omit commit\n#\n# Reorder lines to reorder commits. Removing a line drops that commit.\n");
        self.write("git-rebase-todo", text)?;
        editor::sequence(
            self.repo,
            &self.repo.git_path("rebase-merge/git-rebase-todo"),
        )?;
        let data = self
            .read("git-rebase-todo")?
            .ok_or("missing git-rebase-todo")?;
        let updated = self.parse_todo(&data, !initial)?;
        if updated.is_empty() && initial {
            return Err(Fail::Code(1, "error: nothing to do".into()));
        }
        self.write(
            "git-rebase-todo",
            updated.iter().map(Instruction::render).collect::<String>(),
        )?;
        Ok(updated)
    }
}
