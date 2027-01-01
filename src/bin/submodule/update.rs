//! Bring a submodule to the recorded commit or to its configured remote
//! branch. A first checkout always detaches, even with merge or rebase.
use super::*;
use puregit::refs::{RefChange, RefEdit};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Existing,
    Cloned,
    Reused,
}

pub(super) fn strategy<'a>(
    cfg: &'a Config,
    m: &Module,
    opts: &'a Options,
) -> Result<&'a str, Fail> {
    let how = opts
        .strategy
        .as_deref()
        .or_else(|| cfg.get("submodule", Some(&m.name), "update"))
        .unwrap_or("checkout");
    match how {
        "none" | "merge" | "rebase" | "checkout" => Ok(how),
        _ => Err(format!("invalid update mode for submodule '{}'", m.name).into()),
    }
}

fn target(
    parent: &Repository,
    child: &mut Repository,
    m: &Module,
    cfg: &Config,
    opts: &Options,
    state: State,
) -> Result<ObjectId, Fail> {
    if !opts.remote && child.objects().contains(&m.id) {
        return Ok(m.id);
    }
    let settings = child.effective_config()?;
    let remote = network::default_remote(child, &settings);
    if !opts.no_fetch && (state != State::Cloned || !opts.remote) {
        let url = network::url(&settings, &remote, false);
        transport_allowed(&url, &settings)?;
        network::connect(&url, child.algo(), &settings, &remote, |transport, _| {
            puregit::client::fetch_update(child, transport, &remote, false)?;
            Ok(())
        })?;
        if !opts.remote && !child.objects().contains(&m.id) {
            network::connect(&url, child.algo(), &settings, &remote, |transport, _| {
                puregit::client::fetch_objects(child, transport, &[m.id])?;
                Ok(())
            })?;
        }
    }
    if !opts.remote {
        return Ok(m.id);
    }
    let inherited = head_branch(parent);
    let branch = match cfg.get("submodule",Some(&m.name),"branch").or(m.branch.as_deref()) {
        Some(".") => inherited.as_deref().and_then(|s|s.strip_prefix("refs/heads/"))
            .ok_or_else(||format!("Submodule ({}) branch configured to inherit branch from superproject, but the superproject is not on any branch",m.name))?,
        Some(name) => name,
        None => "HEAD",
    };
    let reference = format!("refs/remotes/{remote}/{branch}");
    if !puregit::refs::is_valid_ref_name(&reference) {
        return Err("invalid remote-tracking branch".into());
    }
    child.refs().resolve(&reference).map_err(|_| {
        format!(
            "Unable to find refs/remotes/{remote}/{branch} revision in submodule path '{}'",
            m.path
        )
        .into()
    })
}

pub(super) fn apply(
    parent: &Repository,
    child: &mut Repository,
    m: &Module,
    cfg: &Config,
    opts: &Options,
    display: &str,
    state: State,
) -> CmdResult {
    let old = child.head_id().ok();
    let id = target(parent, child, m, cfg, opts, state)?;
    let fresh = state != State::Existing;
    if !fresh && old == Some(id) && !opts.force && child.git_path("index").is_file() {
        return Ok(());
    }
    let how = if fresh {
        "checkout"
    } else {
        strategy(cfg, m, opts)?
    };
    let description = match how {
        "merge" | "rebase" => {
            let mut args = Vec::new();
            if opts.quiet {
                args.push("--quiet".into());
            }
            args.push(id.to_hex());
            if how == "merge" {
                merge::merge_in(child, &args, None)?;
                "merged in"
            } else {
                rebase::rebase_in(child, &args, None)?;
                "rebased into"
            }
        }
        "checkout" => {
            let mode = if state == State::Reused {
                let work = WorkDir::open(&work_tree(child, "submodule")?)?;
                if work.list_root()?.iter().any(|(path, _)| path != b".git") {
                    return Err("submodule directory changed during update".into());
                }
                CheckoutMode::DiscardChanges
            } else if opts.force {
                CheckoutMode::Force
            } else {
                CheckoutMode::Safe
            };
            let lock = child.lock_index()?;
            let tx = child.refs().prepare(&[RefEdit {
                name: "HEAD".into(),
                expected: Expected::Value(child.head()?),
                change: RefChange::Set(Reference::Direct(id)),
            }])?;
            lock.apply_switch(child.plan_switch(old.as_ref(), &id, mode)?)?;
            tx.commit()?;
            if let Some(previous) = old
                && previous != id
            {
                child.write_reflog(
                    "HEAD",
                    &previous,
                    &id,
                    &format!("checkout: moving from {previous} to {id}"),
                );
            }
            "checked out"
        }
        _ => return Ok(()),
    };
    if !opts.quiet {
        println!("Submodule path '{display}': {description} '{id}'");
    }
    Ok(())
}
