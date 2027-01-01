//! Transfers between two open repositories. No URL resolution or subprocesses.
use super::*;
use crate::client::{self, LocalTransport};
use crate::refs::{Expected, RefChange, RefEdit, Reference, is_valid_ref_name};
use crate::transport::{Service, Transport};

/// Fetch branches from `remote` to `refs/remotes/<name>/*` in `repo`.
/// No pruning, tags or local branches are updated.
///
/// # Safety
/// Pass distinct live handles with exclusive access to `repo` and a valid
/// NUL-terminated name.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_remote_fetch_local(
    repo: *mut Repository,
    remote: *const Repository,
    name: *const c_char,
) -> c_int {
    operations::operation(|| {
        if ptr::eq(repo, remote) {
            return Ok(fail(GIT_EINVALID, "expected distinct repositories"));
        }
        let (Some(repo), Some(remote), Some(name)) = (
            unsafe { repo.as_mut() },
            unsafe { remote.as_ref() },
            unsafe { cstr(name) },
        ) else {
            return Ok(fail(GIT_EINVALID, "expected repositories and remote name"));
        };
        if !is_valid_ref_name(name) || name.starts_with('-') || repo.algo() != remote.algo() {
            return Ok(fail(
                GIT_EINVALID,
                "invalid remote name or different object formats",
            ));
        }
        let mut transport = LocalTransport::new(remote);
        let mut advert = transport.discover(Service::UploadPack)?;
        advert
            .refs
            .retain(|r| r.name.starts_with("refs/heads/") && !r.id.is_zero());
        let mut edits = Vec::new();
        for r in &advert.refs {
            let branch = &r.name["refs/heads/".len()..];
            let tracking = format!("refs/remotes/{name}/{branch}");
            if !is_valid_ref_name(&tracking) || branch == "HEAD" {
                return Ok(fail(GIT_EINVALID, "invalid tracking ref"));
            }
            let expected = match repo.refs().lookup(&tracking) {
                Ok(Reference::Direct(id)) if id == r.id => continue,
                Ok(Reference::Direct(id)) => Expected::from(id),
                Ok(Reference::Symbolic(_)) => return Ok(fail(GIT_ERROR, "symbolic tracking ref")),
                Err(crate::Error::NotFound(_)) => Expected::Missing,
                Err(e) => return Err(e),
            };
            edits.push(RefEdit {
                name: tracking,
                expected,
                change: RefChange::Set(Reference::Direct(r.id)),
            });
        }
        client::fetch_advertised(repo, &mut transport, advert, None, None)?;
        if !edits.is_empty() {
            repo.refs().prepare(&edits)?.commit()?;
        }
        Ok(GIT_OK)
    })
}

/// Create or fast-forward one branch in a bare repository. Both ref names
/// are fully qualified (refs/heads/...). Rejections return an error.
///
/// # Safety
/// Pass distinct live handles with exclusive access to `remote`. Both names
/// must be valid NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn git_remote_push_local(
    repo: *const Repository,
    remote: *mut Repository,
    src: *const c_char,
    dst: *const c_char,
) -> c_int {
    operations::operation(|| {
        if ptr::eq(repo, remote) {
            return Ok(fail(GIT_EINVALID, "expected distinct repositories"));
        }
        let (Some(repo), Some(remote), Some(src), Some(dst)) = (
            unsafe { repo.as_ref() },
            unsafe { remote.as_mut() },
            unsafe { cstr(src) },
            unsafe { cstr(dst) },
        ) else {
            return Ok(fail(GIT_EINVALID, "expected repositories and branch names"));
        };
        if !remote.is_bare()
            || repo.algo() != remote.algo()
            || [src, dst]
                .iter()
                .any(|name| !is_valid_ref_name(name) || !name.starts_with("refs/heads/"))
        {
            return Ok(fail(
                GIT_EINVALID,
                "expected branch names and bare destination of same object format",
            ));
        }
        let new = repo.refs().resolve(src)?;
        repo.objects().read_typed(&new, ObjectType::Commit)?;
        let mut transport = LocalTransport::new(remote);
        let advert = transport.discover(Service::ReceivePack)?;
        let old = advert
            .refs
            .iter()
            .find(|r| r.name == dst)
            .map_or(ObjectId::zero(repo.algo()), |r| r.id);
        if old == new {
            return Ok(GIT_OK);
        }
        if !old.is_zero() && !crate::walk::is_ancestor(repo.objects(), &old, &new)? {
            return Ok(fail(GIT_ERROR, "non-fast-forward push"));
        }
        let update = crate::protocol::RefUpdateCommand {
            old,
            new,
            name: dst.into(),
        };
        let report = client::push_updates(repo, &mut transport, &advert, vec![update], false)?;
        report.unpack.map_err(crate::Error::Protocol)?;
        for status in report.refs {
            status.result.map_err(crate::Error::Reference)?;
        }
        remote.reload_odb()?;
        Ok(GIT_OK)
    })
}
