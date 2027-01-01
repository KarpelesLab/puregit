//! Git low-level merge drivers. All three inputs are snapshots, and the
//! driver only edits its private copy of our file.
use super::*;
use external::Scratch;
use puregit::{diff::Merge3, merge::DriverInput};
use std::ffi::OsString;

pub(super) fn enable(repo: &mut Repository) {
    repo.set_merge_driver_handler(Some(std::sync::Arc::new(|repo, command, input| {
        run(repo, command, input).map_err(|err| match err {
            Fail::Fatal(s) | Fail::Usage(s) | Fail::Code(_, s) => puregit::Error::Io(s),
        })
    })));
}

fn run(repo: &Repository, command: &str, input: DriverInput<'_>) -> Result<Merge3, Fail> {
    let words = editor::words(command)?;
    let (program, args) = words.split_first().ok_or("empty merge driver")?;
    let [base, ours, theirs] = input.versions;
    let base = Scratch::new(repo, base)?;
    let ours = Scratch::new(repo, ours)?;
    let theirs = Scratch::new(repo, theirs)?;
    let size = input.marker_size.to_string();
    let replacements = [
        (b'O', path_bytes(&base.path)),
        (b'A', path_bytes(&ours.path)),
        (b'B', path_bytes(&theirs.path)),
        (b'L', size.into_bytes()),
        (b'P', input.path.to_vec()),
        (b'S', input.labels[0].to_vec()),
        (b'X', input.labels[1].to_vec()),
        (b'Y', input.labels[2].to_vec()),
        (b'%', vec![b'%']),
    ];
    let args: Vec<OsString> = args
        .iter()
        .map(|arg| {
            let mut out = Vec::new();
            let mut bytes = arg.bytes().peekable();
            while let Some(b) = bytes.next() {
                if b == b'%'
                    && let Some((_, value)) = replacements
                        .iter()
                        .find(|(key, _)| Some(key) == bytes.peek())
                {
                    bytes.next();
                    out.extend_from_slice(value);
                } else {
                    out.push(b);
                }
            }
            os_path(&out).into()
        })
        .collect();
    let (status, output) = external::run_env(repo, program, &args, &[], false, &[])?;
    emit_err(&output);
    if !(0..126).contains(&status) {
        return Err(format!("merge driver '{}' failed", input.name).into());
    }
    Ok(Merge3 {
        merged: ours.read()?,
        conflicted: status != 0,
        conflicts: status as usize,
    })
}
