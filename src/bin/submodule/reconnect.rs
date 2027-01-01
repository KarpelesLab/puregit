//! A deinitialized checkout keeps its objects, refs and index below
//! modules/. Reconnect only that exact repository to an empty directory.
use super::*;

pub(super) fn existing(
    repo: &Repository,
    wd: &WorkDir,
    m: &Module,
) -> Result<Option<Repository>, Fail> {
    let admin = WorkDir::open(repo.git_dir())?;
    let rel = format!("modules/{}", m.name);
    if admin.kind(rel.as_bytes())?.is_none() {
        return Ok(None);
    }
    for parent in parents(rel.as_bytes()) {
        if admin.kind(&[parent, b"/HEAD"].concat())?.is_some() {
            return Err("submodule git directory overlaps another repository".into());
        }
    }
    let store = admin.subdir(rel.as_bytes())?;
    if store.kind(b"HEAD")? != Some(FileType::File)
        || store.kind(b"config")? != Some(FileType::File)
        || store.kind(b"objects")? != Some(FileType::Directory)
        || store.kind(b"commondir")?.is_some()
    {
        return Err(format!("invalid submodule git directory for '{}'", m.name).into());
    }
    let path = m.path.as_bytes();
    wd.create_dir_all(path)?;
    let work = wd.subdir(path)?;
    let git = discovery::real_path(repo.git_dir())?.join(&rel);
    let dest = discovery::real_path(work_tree(repo, "submodule")?)?.join(&m.path);
    if !work.list_root()?.is_empty()
        || discovery::real_path(&dest)? != dest
        || discovery::real_path(&git)? != git
    {
        return Err(format!(
            "cannot reconnect submodule '{}' to a nonempty or redirected path",
            m.path
        )
        .into());
    }
    let mut environment = Environment::default();
    environment.git_dir = Some(git.clone());
    environment.work_tree = Some(dest.clone());
    let location =
        Location::from_environment(&dest, &environment)?.ok_or("missing submodule repository")?;
    if location.git_dir() != git
        || location.common_dir() != git
        || location.work_tree() != Some(&dest)
    {
        return Err("invalid stored submodule location".into());
    }
    check_owner(&location, &git)?;
    let child = Repository::open_at(location)?;
    let before = child.config()?;
    if before.get_bool("core", None, "bare") == Some(true)
        || before
            .get("core", None, "worktree")
            .is_some_and(|p| discovery::real_path(git.join(p)).ok().as_ref() != Some(&dest))
    {
        return Err("stored submodule belongs to another checkout".into());
    }
    if store.kind(b"index")?.is_some() {
        let head = read_commit(&child, &child.head_id()?)?;
        if puregit::tree_builder::write_tree_from_index(child.objects(), &child.index()?)?
            != head.tree
        {
            return Err("stored submodule has staged changes".into());
        }
    }
    let mut after = before.clone();
    after.set("core", None, "worktree", &relative(&git, &dest)?);
    let link = format!("gitdir: {}\n", relative(&dest, &git)?);
    work.create_new(b".git", link.as_bytes(), false)?;
    if let Err(error) = config::save(&child, &before, &after) {
        if work.read_file(b".git")?.as_deref() == Some(link.as_bytes()) {
            work.remove_file(b".git")?;
        }
        return Err(error);
    }
    Ok(Some(child))
}
