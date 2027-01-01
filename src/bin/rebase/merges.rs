//! Turn a topologically sorted history into a sequence of checkouts,
//! picks and merges. Keep names only for tips that the plan needs again.
use super::*;
use puregit::merge::{FastForward, MergeOptions, MergeStatus};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Preserve,
    Cousins,
}

pub(super) fn mode(value: &str) -> Result<Mode, Fail> {
    match value {
        "no-rebase-cousins" => Ok(Mode::Preserve),
        "rebase-cousins" => Ok(Mode::Cousins),
        _ => Err(format!("Unknown rebase-merges mode: {value}").into()),
    }
}

fn name(subject: &str) -> String {
    let branch = subject
        .strip_prefix("Merge branch '")
        .and_then(|s| s.split_once('\''))
        .map_or(subject, |(name, _)| name);
    let mut text = String::new();
    for c in branch.chars() {
        if c.is_alphanumeric() || c == '_' {
            text.push(c);
        } else if !text.is_empty() && !text.ends_with('-') {
            text.push('-');
        }
        if text.len() >= 100 {
            break;
        }
    }
    text.truncate(text.trim_end_matches('-').len());
    if text.is_empty() {
        "branch".into()
    } else {
        text
    }
}

pub(super) fn layout(
    repo: &Repository,
    items: &mut Vec<Instruction>,
    history: &[(ObjectId, Commit)],
    base: ObjectId,
    original: ObjectId,
    mode: Mode,
) -> CmdResult {
    let bases = puregit::walk::merge_bases(repo.history(), &base, &original)?;
    let selected: BTreeSet<_> = items.iter().map(|i| i.id).collect();
    // Resolve omitted empty commits and equivalent patches once in parent
    // order. A cousin starts at an older ancestor of the upstream.
    let mut redirects = BTreeMap::new();
    let mut parents = BTreeMap::new();
    let mut names = BTreeMap::new();
    // Visit side branches first so the first-parent tip is already
    // checked out when its merge is replayed. Use a stack for deep histories.
    let commits: BTreeMap<_, _> = history.iter().map(|(id, c)| (*id, c)).collect();
    let mut seen = BTreeSet::new();
    let mut stack = vec![(original, false)];
    let mut order = Vec::new();
    let mut prev = None;
    while let Some((next, finish)) = stack.pop() {
        let id = &next;
        let Some(c) = commits.get(id) else { continue };
        if !finish {
            if seen.insert(next) {
                stack.push((next, true));
                stack.extend(c.parents.iter().map(|&p| (p, false)));
            }
            continue;
        }
        let mut edges: Vec<_> = c
            .parents
            .iter()
            .map(|&p| {
                redirects.get(&p).copied().unwrap_or_else(|| {
                    if mode == Mode::Cousins || bases.contains(&p) {
                        None
                    } else {
                        Some(p)
                    }
                })
            })
            .collect();
        if edges.is_empty() {
            edges.push(None);
        }
        if !selected.contains(id) {
            redirects.insert(*id, edges[0]);
            continue;
        }
        redirects.insert(*id, Some(*id));
        for (index, &parent) in edges.iter().enumerate() {
            if let Some(p) = parent
                && selected.contains(&p)
                && (index > 0 || prev != parent)
            {
                let label = if index > 0 && edges.len() == 2 {
                    name(&subject_of(&c.message))
                } else {
                    "branch-point".to_owned()
                };
                names.entry(p).or_insert(label);
            }
        }
        prev = Some(*id);
        parents.insert(*id, edges);
        order.push(*id);
    }
    let mut used = BTreeSet::from(["onto".to_string()]);
    for label in names.values_mut() {
        let base = label.clone();
        let mut n = 2;
        while !used.insert(label.clone()) {
            *label = format!("{base}-{n}");
            n += 1;
        }
    }
    let reference = |p: Option<ObjectId>| {
        p.map_or_else(
            || "onto".into(),
            |p| names.get(&p).cloned().unwrap_or_else(|| abbrev(repo, &p)),
        )
    };
    let mut previous = None;
    let mut plan = vec![Instruction::command(repo, Action::Label, "onto".into())];
    let mut by_id: BTreeMap<_, _> = items.drain(..).map(|i| (i.id, i)).collect();
    for id in order {
        let mut item = by_id.remove(&id).ok_or("invalid rebase order")?;
        let edges = &parents[&item.id];
        if previous.is_none() || previous != edges[0] {
            plan.push(Instruction::command(
                repo,
                Action::Reset,
                reference(edges[0]),
            ));
        }
        if item.action == Action::Merge {
            let labels = edges[1..]
                .iter()
                .copied()
                .map(reference)
                .collect::<Vec<_>>()
                .join(" ");
            item.subject = format!("{labels} # {}", item.subject);
        }
        previous = Some(item.id);
        let label = names.get(&item.id);
        plan.push(item);
        if let Some(label) = label {
            plan.push(Instruction::command(repo, Action::Label, label.clone()));
        }
    }
    *items = plan;
    Ok(())
}

impl Rebase<'_> {
    fn merged_commit(
        &self,
        author: Signature,
        head: ObjectId,
        tips: Vec<ObjectId>,
        message: Vec<u8>,
    ) -> Result<Commit, Fail> {
        let mut parents = vec![head];
        parents.extend(tips);
        Ok(Commit {
            tree: puregit::tree_builder::write_tree_from_index(
                self.repo.objects(),
                &self.repo.index()?,
            )?,
            parents,
            author,
            committer: self.repo.identity(Role::Committer)?.signature,
            message,
            extra_headers: vec![],
        })
    }

    pub(super) fn continue_merge(
        &self,
        head: ObjectId,
        state: puregit::merge::MergeState,
    ) -> CmdResult {
        let done = self.read("done")?.ok_or("missing rebase commands")?;
        let text = lossy(&done);
        let line = text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
            .ok_or("missing rebase merge")?;
        let items = self.parse_todo(line.as_bytes(), true)?;
        let item = items
            .first()
            .filter(|i| i.action.is_merge())
            .ok_or("unexpected merge during rebase")?;
        let message = self.edit_message(&state.message)?;
        let author = if item.id.is_zero() {
            self.repo.identity(Role::Author)?.signature
        } else {
            read_commit(self.repo, &item.id)?.author
        };
        let commit = self.merged_commit(author, head, state.heads, message)?;
        self.publish(head, commit, "continue", false)?;
        Ok(())
    }

    pub(super) fn merge(&self, item: &Instruction) -> Result<Progress, Fail> {
        let repo = self.repo;
        let head = repo.head_id()?;
        let (labels, comment) = item.subject.split_once('#').unwrap_or((&item.subject, ""));
        let mut tips = Vec::new();
        let mut names = Vec::new();
        for label in labels.split_ascii_whitespace() {
            let id = self.target(label)?;
            if id != head && !tips.contains(&id) {
                tips.push(id);
                let reference = format!("refs/rewritten/{label}");
                names.push(if repo.refs().resolve(&reference).is_ok() {
                    reference
                } else {
                    label.to_string()
                });
            }
        }
        if tips.is_empty() {
            return Ok(Progress::Next);
        }
        let (author, mut message) = if item.id.is_zero() {
            let message = if comment.trim().is_empty() {
                format!("Merge branch '{}'\n", labels.trim()).into_bytes()
            } else {
                format!("{}\n", comment.trim()).into_bytes()
            };
            (repo.identity(Role::Author)?.signature, message)
        } else {
            let original = read_commit(repo, &item.id)?;
            if !self.opts.force
                && !self.opts.signoff
                && item.action == Action::Merge
                && original.parents.first() == Some(&head)
                && original.parents[1..] == tips
            {
                self.fast_forward(head, item.id)?;
                return Ok(Progress::Next);
            }
            (original.author, original.message)
        };
        let committer = repo.identity(Role::Committer)?.signature;
        if self.opts.signoff {
            commit::signoff(&mut message, &committer);
        }
        let mut options = MergeOptions::new(names[0].as_bytes())
            .with_fast_forward(FastForward::Never)
            .with_commit(false);
        options.favor = self.opts.favor;
        options.preserve_orig_head = true;
        options.allow_unrelated = true;
        self.write_author(&author)?;
        let result = if tips.len() == 1 {
            repo.start_merge(&tips[0], author.clone(), committer, &message, &options)?
        } else {
            let tips: Vec<_> = tips
                .iter()
                .zip(&names)
                .map(|(&id, n)| (id, n.as_bytes()))
                .collect();
            repo.start_octopus(&tips, author.clone(), committer, &message, &options)?
        };
        if matches!(
            result.status,
            MergeStatus::Conflicted | MergeStatus::Uncommitted
        ) && (result.status == MergeStatus::Conflicted
            || item.action == Action::MergeEdit
            || item.id.is_zero())
        {
            self.write("message", &message)?;
            self.write("patch", b"")?;
            if !item.id.is_zero() {
                self.write("stopped-sha", format!("{}\n", item.id))?;
                self.dir.write_atomic(
                    b"REBASE_HEAD",
                    format!("{}\n", item.id).as_bytes(),
                    0o666,
                )?;
            }
        }
        match result.status {
            MergeStatus::AlreadyUpToDate => {
                self.remove("author-script")?;
                return Ok(Progress::Next);
            }
            MergeStatus::Conflicted => {
                rerere::record(repo, self.opts.rerere)?;
                for line in result.messages {
                    emit(&line);
                    emit(b"\n");
                }
                self.dir.write_atomic(b"MERGE_MSG", &message, 0o666)?;
                eprintln!(
                    "Could not apply {}... {}",
                    abbrev(repo, &item.id),
                    item.subject
                );
                return Ok(Progress::Conflict);
            }
            MergeStatus::Uncommitted => (),
            _ => return Err("could not recreate merge".into()),
        }
        if item.action == Action::MergeEdit || item.id.is_zero() {
            message = self.edit_message(&message)?;
        }
        let commit = self.merged_commit(author, head, tips, message)?;
        self.publish(head, commit, "merge", false)?;
        self.clear_step(true)?;
        Ok(Progress::Next)
    }
}
