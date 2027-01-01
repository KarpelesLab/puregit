//! Reconstruct the postimage from a patch's original blob. Only the index
//! holds conflict stages. Markers are for the worktree.
use super::*;
use puregit::diff::{ConflictStyle, Favor, Merge3Options, merge3_with};

pub(super) type Conflicts = BTreeMap<Vec<u8>, [Option<Image>; 3]>;

fn ancestor(repo: &Repository, file: &FilePatch) -> Option<Image> {
    let (prefix, _) = file.ids.as_ref()?;
    let name = std::str::from_utf8(prefix).ok()?;
    let id = if name.len() == repo.algo().hex_len() {
        ObjectId::from_hex(repo.algo(), name).ok()?
    } else {
        if name.len() < 4 {
            return None;
        }
        let matches = repo.objects().prefix_matches(name).ok()?;
        let [id] = matches[..] else { return None };
        id
    };
    let data = repo.history().read_typed(&id, ObjectType::Blob).ok()?;
    Some(Image {
        mode: file.old_mode.unwrap_or(FileMode::Regular),
        data,
    })
}

pub(super) fn apply(
    repo: &Repository,
    file: &mut FilePatch,
    ours: &Image,
    mode: FileMode,
    opts: &Options,
    state: &mut Prepared,
) -> Result<Vec<u8>, Fail> {
    let name = lossy(path(file)).into_owned();
    let add = file.old.is_none();
    let direct =
        |file: &mut FilePatch| transform(file, opts, &ours.data, repo.algo(), &mut Images::new());
    if opts.mail_base.is_some()
        && !add
        && let Ok(data) = direct(file)
    {
        return Ok(data);
    }
    let base = if add { None } else { ancestor(repo, file) };
    if !add && base.is_none() {
        if !opts.quiet {
            eprintln!(
                "error: repository lacks the necessary blob to perform 3-way merge.\nFalling back to direct application..."
            );
        }
        return direct(file);
    }
    let before = base.as_ref().map_or(&[][..], |im| im.data.as_slice());
    let after = match transform(file, opts, before, repo.algo(), &mut Images::new()) {
        Ok(data) => data,
        Err(_) if !add => return direct(file),
        Err(e) => return Err(e),
    };
    let (data, conflict) = if ours.data == before || ours.data == after {
        (None, false)
    } else if after == before {
        (Some(ours.data.clone()), false)
    } else if file.binary
        || mode == FileMode::Symlink
        || ours.mode == FileMode::Symlink
        || [before, &ours.data, &after].into_iter().any(is_binary)
    {
        match opts.favor {
            Some(Favor::Theirs) => (None, false),
            Some(Favor::Ours) => (Some(ours.data.clone()), false),
            None => (Some(ours.data.clone()), true),
        }
    } else {
        let mut merge = Merge3Options::new();
        merge.style = opts.style;
        merge.favor = opts.favor;
        merge.union = opts.union;
        if let Some(subject) = &opts.mail_subject {
            merge.labels = [b"HEAD", b"base", subject.as_bytes()];
        }
        let result = merge3_with(before, &ours.data, &after, &merge);
        (Some(result.merged), result.conflicted)
    };
    if !opts.quiet {
        if opts.mail_base.is_some() {
            if !state.mail_fallback {
                println!(
                    "Using index info to reconstruct a base tree...\nM\t{name}\nFalling back to patching base and 3-way merge..."
                );
                state.mail_fallback = true;
            }
            println!("Auto-merging {name}");
            if conflict {
                println!("CONFLICT (content): Merge conflict in {name}");
            }
        } else {
            let result = if conflict {
                "with conflicts"
            } else {
                "cleanly"
            };
            eprintln!("Applied patch to '{name}' {result}.");
        }
    }
    let Some(data) = data else {
        return Ok(after);
    };
    if conflict {
        state.conflicts.insert(
            path(file).to_vec(),
            [base, Some(ours.clone()), Some(Image { mode, data: after })],
        );
    }
    Ok(data)
}

pub(super) fn configure(repo: &Repository, opts: &mut Options) -> CmdResult {
    opts.style = match repo.effective_config()?.get("merge", None, "conflictstyle") {
        Some("diff3") => ConflictStyle::Diff3,
        Some("zdiff3") => ConflictStyle::ZDiff3,
        _ => ConflictStyle::Merge,
    };
    Ok(())
}
