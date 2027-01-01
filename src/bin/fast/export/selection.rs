//! Map revisions to the ref names used in the export. The first name
//! reaching a commit owns it, with additional refs reset after the walk.
use super::*;
const SYN: &str = "[<rev-list-opts>]";

#[derive(Default)]
pub(super) struct Selection {
    refs: Vec<(String, ObjectId)>,
    exclude: Vec<ObjectId>,
}

impl Selection {
    fn rev(&mut self, repo: &Repository, name: &str, negative: bool) -> CmdResult {
        let name = if name.is_empty() { "HEAD" } else { name };
        if negative {
            self.exclude.push(resolve_commit(repo, name)?);
        } else {
            let id = resolve_object(repo, name)?;
            let full = if name == "HEAD" {
                head_branch(repo)
            } else {
                dwim_ref_name(repo, name)
            };
            self.refs
                .push((full.unwrap_or_else(|| name.to_owned()), id));
        }
        Ok(())
    }

    fn refs(
        &mut self,
        repo: &Repository,
        key: &str,
        pattern: Option<&str>,
        negative: bool,
    ) -> CmdResult {
        let prefix = match key {
            "--branches" => "refs/heads/",
            "--tags" => "refs/tags/",
            "--remotes" => "refs/remotes/",
            _ => "refs/",
        };
        let pattern = pattern.map(|p| {
            let p = p.strip_prefix("refs/").unwrap_or(p);
            if p.contains(['*', '?', '[']) {
                p.to_owned()
            } else {
                format!("{}/*", p.trim_end_matches('/'))
            }
        });
        for (name, id) in repo.refs().list()? {
            let Some(short) = name.strip_prefix(prefix) else {
                continue;
            };
            if pattern
                .as_ref()
                .is_some_and(|p| !puregit::ignore::glob_seg(p.as_bytes(), short.as_bytes(), false))
            {
                continue;
            }
            if negative {
                self.exclude.push(resolve_commit(repo, &name)?);
            } else {
                self.refs.push((name, id));
            }
        }
        if key == "--all" && head_branch(repo).is_none() && repo.head_id().is_ok() {
            self.rev(repo, "HEAD", negative)?;
        }
        Ok(())
    }
}

pub(super) fn parse<'a>(
    repo: &'a Repository,
    args: &[String],
) -> Result<
    (
        Export<'a, BufWriter<std::io::StdoutLock<'static>>>,
        Selection,
    ),
    Fail,
> {
    let mut opts = Options {
        data: true,
        ..Default::default()
    };
    let mut selection = Selection::default();
    let mut diff = DiffOpts::plumbing(repo)?;
    let mut marks = Marks::new();
    let mut rest = args.iter().map(String::as_str);
    let mut negative = false;
    let bad = || usage("fast-export", SYN);
    while let Some(arg) = rest.next() {
        let (key, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(s, v)| (s, Some(v)));
        let mut value = || attached.or_else(|| rest.next()).ok_or_else(bad);
        match key {
            "--" => {
                opts.spec = Cwd::of(repo)?.pathspec(&rest.collect::<Vec<_>>())?;
                break;
            }
            "--use-done-feature" => opts.done = true,
            "--no-use-done-feature" => opts.done = false,
            "--show-original-ids" => opts.original = true,
            "--no-show-original-ids" => opts.original = false,
            "--no-data" => opts.data = false,
            "--data" => opts.data = true,
            "--mark-tags" => opts.mark_tags = true,
            "--no-mark-tags" => opts.mark_tags = false,
            "--fake-missing-tagger" => opts.fake_tagger = true,
            "--full-tree" => opts.full = true,
            "--no-full-tree" => opts.full = false,
            "--first-parent" => opts.first_parent = true,
            "--reference-excluded-parents" => opts.reference = true,
            "--no-reference-excluded-parents" => opts.reference = false,
            "--signed-tags" => opts.signed_tags = value()?.to_owned(),
            "--signed-commits" => opts.signed_commits = value()?.to_owned(),
            "--tag-of-filtered-object" => opts.filtered_tags = value()?.to_owned(),
            "--progress" => opts.progress = value()?.parse().map_err(|_| bad())?,
            "--no-progress" => opts.progress = 0,
            "--max-count" | "-n" => opts.max = Some(value()?.parse().map_err(|_| bad())?),
            "--refspec" => opts.mappings.push(Refspec::parse(value()?)?),
            "--export-marks" => opts.export = Some(value()?.to_owned()),
            "--import-marks" | "--import-marks-if-exists" => {
                marks.extend(read_marks(repo, value()?, key.ends_with("-if-exists"))?)
            }
            "--all" | "--branches" | "--tags" | "--remotes" | "--glob" => {
                selection.refs(repo, key, attached, negative)?
            }
            "--not" => negative = !negative,
            "--topo-order" => (),
            _ if arg.len() > 1
                && arg.starts_with('-')
                && arg[1..].bytes().all(|b| b.is_ascii_digit()) =>
            {
                opts.max = Some(arg[1..].parse().map_err(|_| bad())?)
            }
            _ if arg.starts_with("-M")
                || arg.starts_with("-C")
                || matches!(
                    key,
                    "--find-renames" | "--find-copies" | "--find-copies-harder" | "--no-renames"
                ) =>
            {
                if !diff.take(arg)? {
                    return Err(bad());
                }
            }
            _ if arg.starts_with('-') => return Err(unknown_option("fast-export", arg, SYN)),
            _ => {
                let neg = negative ^ arg.starts_with('^');
                let raw = arg.strip_prefix('^').unwrap_or(arg);
                if let Some((a, b)) = raw.split_once("...") {
                    let (a, b) = (
                        if a.is_empty() { "HEAD" } else { a },
                        if b.is_empty() { "HEAD" } else { b },
                    );
                    selection.rev(repo, a, neg)?;
                    selection.rev(repo, b, neg)?;
                    selection.exclude.extend(puregit::walk::merge_bases(
                        repo.history(),
                        &resolve_commit(repo, a)?,
                        &resolve_commit(repo, b)?,
                    )?);
                } else if let Some((a, b)) = raw.split_once("..") {
                    selection.rev(repo, a, !neg)?;
                    selection.rev(repo, b, neg)?;
                } else {
                    selection.rev(repo, raw, neg)?;
                }
            }
        }
    }
    if args.is_empty() {
        return Err(bad());
    }
    let mut commits = Marks::new();
    let mut by_id = BTreeMap::new();
    for (&n, &id) in &marks {
        if repo.objects().read(&id)?.0 == ObjectType::Commit {
            selection.exclude.push(id);
            commits.insert(n, id);
            by_id.insert(id, n);
        }
    }
    Ok((
        Export {
            repo,
            opts,
            differ: Differ::new(repo, diff),
            out: BufWriter::new(std::io::stdout().lock()),
            marks: by_id,
            commits,
            next: marks.keys().next_back().copied().unwrap_or(0),
            count: 0,
        },
        selection,
    ))
}

impl<W: Write> Export<'_, W> {
    pub(super) fn write(&mut self, selection: Selection) -> CmdResult {
        let mut owners = BTreeMap::new();
        let mut tips = Vec::new();
        let mut refs = Vec::new();
        let mut tags = Vec::new();
        let mut unique = BTreeSet::new();
        for (name, id) in selection.refs {
            let name = self
                .opts
                .mappings
                .iter()
                .find_map(|m| m.dst_for(&name))
                .unwrap_or(name);
            if name.contains(['\n', '\r']) {
                return Err("invalid ref name".into());
            }
            if !unique.insert(name.clone()) {
                continue;
            }
            let mut target = id;
            let mut is_tag = false;
            while let Object::Tag(tag) = self.repo.read_object(&target)? {
                let next = tag.object;
                let label = if is_tag {
                    format!("refs/tags/{}", text(&tag.name)?)
                } else {
                    name.clone()
                };
                tags.push((label, target, tag));
                target = next;
                is_tag = true;
            }
            match self.repo.objects().read(&target)?.0 {
                ObjectType::Commit => {
                    if !self.marks.contains_key(&target) && !owners.contains_key(&target) {
                        tips.push(target);
                        owners.insert(target, name.clone());
                    }
                    if !is_tag {
                        refs.push((name, target));
                    }
                }
                ObjectType::Blob => {
                    self.blob(target)?;
                    if !is_tag {
                        refs.push((name, target));
                    }
                }
                _ => return Err(format!("cannot export {name} pointing at a tree").into()),
            }
        }
        // Source names propagate in discovery order, before the walk
        // is sorted into parents-first order for publication.
        let mut ordered = log::topo_commits(
            self.repo,
            &tips,
            &selection.exclude,
            self.opts.first_parent,
            |id, c| {
                if let Some(owner) = owners.get(&id).cloned() {
                    for p in &c.parents {
                        owners.entry(*p).or_insert_with(|| owner.clone());
                    }
                }
            },
        )?;
        if let Some(max) = self.opts.max {
            ordered.drain(..ordered.len().saturating_sub(max));
        }
        let mut trees = BTreeMap::new();
        let mut rewritten = BTreeMap::<ObjectId, Option<ObjectId>>::new();
        let mut written = BTreeMap::new();
        for (id, c) in ordered {
            let name = &owners[&id];
            let parent_tree = |p: &ObjectId| -> Result<ObjectId, Fail> {
                if let Some(t) = trees.get(p) {
                    Ok(*t)
                } else {
                    Ok(read_commit(self.repo, p)?.tree)
                }
            };
            let mut parents = Vec::new();
            for p in &c.parents {
                if let Some(mapped) = rewritten.get(p).copied().unwrap_or(Some(*p))
                    && (self.marks.contains_key(&mapped) || self.opts.reference)
                    && !parents.contains(&mapped)
                {
                    parents.push(mapped);
                }
            }
            if !self.opts.spec.is_empty() {
                let mut same = None;
                for p in &c.parents {
                    if tree_changes(
                        self.repo,
                        Some(parent_tree(p)?),
                        Some(c.tree),
                        &self.opts.spec,
                        Depth::First,
                    )?
                    .is_empty()
                    {
                        same = Some(*p);
                        break;
                    }
                }
                if let Some(p) = same {
                    rewritten.insert(
                        id,
                        rewritten
                            .get(&p)
                            .copied()
                            .unwrap_or_else(|| self.marks.contains_key(&p).then_some(p)),
                    );
                    trees.insert(id, c.tree);
                    continue;
                }
            }
            let base = if self.opts.full {
                None
            } else {
                parents.first().map(parent_tree).transpose()?
            };
            let changes = self.differ.trees(base, Some(c.tree), &self.opts.spec)?;
            if !self.opts.spec.is_empty() && changes.is_empty() && parents.len() <= 1 {
                rewritten.insert(id, parents.first().copied());
            } else {
                let reset =
                    c.parents.is_empty() || (!self.opts.spec.is_empty() && parents.is_empty());
                self.commit(name, id, &c, &parents, reset, changes)?;
                written.insert(name.clone(), id);
            }
            trees.insert(id, c.tree);
        }
        refs.sort_by_key(|(name, _)| name != "HEAD");
        for (name, id) in refs.into_iter().rev() {
            let target = rewritten.get(&id).copied().unwrap_or(Some(id));
            if target.is_some() && written.get(&name) == target.as_ref() {
                continue;
            }
            if target.is_none() || target.is_some_and(|t| self.marks.contains_key(&t)) {
                self.reset(&name, target)?;
            }
        }
        let mut sent = BTreeSet::new();
        for (name, id, tag) in tags.into_iter().rev() {
            if !sent.insert(name.clone()) {
                continue;
            }
            let mut target = tag.object;
            if !self.marks.contains_key(&target) && tag.object_type != ObjectType::Blob {
                match self.opts.filtered_tags.as_str() {
                    "drop" => continue,
                    "rewrite" => match rewritten.get(&target) {
                        Some(Some(t)) => target = *t,
                        _ => continue,
                    },
                    _ => {
                        let hint = "use --tag-of-filtered-object=<mode> to handle it";
                        return Err(format!("tag {id} tags unexported object; {hint}").into());
                    }
                }
            }
            self.tag(&name, id, &tag, target)?;
        }
        let deletions: Vec<_> = self
            .opts
            .mappings
            .iter()
            .filter(|r| r.src.is_empty())
            .map(|r| r.dst.clone())
            .collect();
        for name in deletions {
            self.reset(&name, None)?;
        }
        Ok(())
    }
}
