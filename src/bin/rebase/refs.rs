//! Worktree-local rebase labels and deferred branch updates. The update-refs
//! file uses Git's triples of ref name, expected old value and proposed tip.
use super::*;

pub(super) type Updates = BTreeMap<String, (ObjectId, ObjectId)>;

pub(super) fn valid_update(name: &str) -> bool {
    name.starts_with("refs/")
        && !name.starts_with("refs/rewritten/")
        && puregit::refs::is_valid_ref_name(name)
}

pub(super) fn valid_label(name: &str) -> bool {
    name != "#" && puregit::refs::is_valid_ref_name(&format!("refs/rewritten/{name}"))
}

pub(super) fn insert(repo: &Repository, branch: &str, items: &mut Vec<Instruction>) -> CmdResult {
    let used = repo.worktree_list()?;
    let mut by_id = BTreeMap::<_, Vec<_>>::new();
    for (name, id) in repo.refs().list()? {
        if name.starts_with("refs/heads/") && name != branch && !used.iter().any(|w| w.uses(&name))
        {
            by_id.entry(id).or_default().push(name);
        }
    }
    let mut original = std::mem::take(items).into_iter().peekable();
    let mut following = Vec::new();
    while let Some(item) = original.next() {
        if item.action.writes_commit()
            && let Some(names) = by_id.remove(&item.id)
        {
            following.extend(names);
        }
        items.push(item);
        if !original.peek().is_some_and(|next| next.action.meld()) {
            items.extend(
                following
                    .drain(..)
                    .map(|name| Instruction::command(repo, Action::UpdateRef, name)),
            );
        }
    }
    Ok(())
}

fn labels(dir: &WorkDir) -> Result<Vec<String>, Fail> {
    let data = dir
        .read_file(b"rebase-merge/refs-to-delete")?
        .unwrap_or_default();
    lossy(&data)
        .lines()
        .map(|name| {
            if !name.starts_with("refs/rewritten/") || !puregit::refs::is_valid_ref_name(name) {
                return Err("invalid rebase label".into());
            }
            Ok(name.to_owned())
        })
        .collect()
}

pub(super) fn cleanup(repo: &Repository, dir: &WorkDir) -> CmdResult {
    for name in labels(dir)? {
        if let Ok(Reference::Direct(id)) = repo.refs().lookup(&name) {
            repo.refs().delete_if(&name, &id.into())?;
        }
    }
    Ok(())
}

impl Rebase<'_> {
    pub(super) fn label(&self, name: &str) -> Result<Progress, Fail> {
        let name = format!("refs/rewritten/{name}");
        let mut refs = labels(&self.dir)?;
        let head = self.repo.head_id()?;
        let owned = refs.contains(&name);
        let expected = if owned {
            self.repo.refs().resolve(&name)?.into()
        } else {
            Expected::Missing
        };
        let tx = self.repo.refs().prepare(&[RefEdit {
            name: name.clone(),
            expected,
            change: RefChange::Set(Reference::Direct(head)),
        }])?;
        if !owned {
            refs.push(name);
            self.write("refs-to-delete", format!("{}\n", refs.join("\n")))?;
        }
        tx.commit()?;
        Ok(Progress::Next)
    }

    pub(super) fn target(&self, name: &str) -> Result<ObjectId, Fail> {
        if valid_label(name)
            && let Ok(id) = self.repo.refs().resolve(&format!("refs/rewritten/{name}"))
        {
            return Ok(id);
        }
        resolve_commit(self.repo, name)
    }

    pub(super) fn reset(&self, name: &str) -> Result<Progress, Fail> {
        let id = self.target(name)?;
        let head = self.repo.head_id()?;
        if head == id {
            return Ok(Progress::Next);
        }
        let lock = self.repo.lock_index()?;
        let tx = self.repo.refs().prepare(&[RefEdit {
            name: "HEAD".into(),
            expected: head.into(),
            change: RefChange::Set(Reference::Direct(id)),
        }])?;
        lock.apply_switch(plan_switch(self.repo, &id, CheckoutMode::Safe)?)?;
        tx.commit()?;
        self.repo.write_reflog(
            "HEAD",
            &head,
            &id,
            &format!("{} (reset): '{name}'", self.action()),
        );
        Ok(Progress::Next)
    }

    pub(super) fn updates(&self) -> Result<Updates, Fail> {
        let data = self.read("update-refs")?.unwrap_or_default();
        let text = std::str::from_utf8(&data).map_err(|_| "invalid update-refs file")?;
        let mut lines = text.lines();
        let mut refs = Updates::new();
        let parse = |s: Option<&str>| -> Result<_, Fail> {
            Ok(ObjectId::from_hex(
                self.repo.algo(),
                s.ok_or("incomplete update-refs file")?,
            )?)
        };
        while let Some(name) = lines.next() {
            if !valid_update(name) || name == self.branch || refs.contains_key(name) {
                return Err(format!("invalid rebase update-ref: {name}").into());
            }
            refs.insert(name.into(), (parse(lines.next())?, parse(lines.next())?));
        }
        Ok(refs)
    }

    fn save_updates(&self, refs: &Updates) -> CmdResult {
        let mut data = Vec::new();
        for (name, (old, new)) in refs {
            writeln!(data, "{name}\n{old}\n{new}")?;
        }
        self.write("update-refs", data)
    }

    pub(super) fn prepare_updates(&self, todo: &[Instruction]) -> CmdResult {
        let mut refs = self.updates()?;
        let before = refs.len();
        let names: BTreeSet<_> = todo
            .iter()
            .filter(|i| i.action == Action::UpdateRef)
            .map(|i| i.subject.as_str())
            .collect();
        refs.retain(|name, (_, id)| !id.is_zero() || names.contains(name.as_str()));
        for name in names {
            if !valid_update(name) || name == self.branch {
                return Err(format!("invalid rebase update-ref: {name}").into());
            }
            if refs.contains_key(name) {
                continue;
            }
            let zero = ObjectId::zero(self.repo.algo());
            let id = match self.repo.refs().lookup(name) {
                Ok(Reference::Direct(id)) => id,
                Err(puregit::Error::NotFound(_)) => zero,
                Ok(Reference::Symbolic(_)) => {
                    return Err(format!("cannot update symbolic ref {name}").into());
                }
                Err(e) => return Err(e.into()),
            };
            refs.insert(name.into(), (id, zero));
        }
        if before != 0 || !refs.is_empty() {
            self.save_updates(&refs)?;
        }
        Ok(())
    }

    pub(super) fn record_update(&self, name: &str) -> Result<Progress, Fail> {
        let mut refs = self.updates()?;
        refs.get_mut(name).ok_or("missing rebase update-ref")?.1 = self.repo.head_id()?;
        self.save_updates(&refs)?;
        Ok(Progress::Next)
    }
}
