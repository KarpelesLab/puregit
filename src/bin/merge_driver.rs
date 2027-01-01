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
    let [base, ours, theirs] = input.versions;
    let base = Scratch::new(repo, base)?;
    let ours = Scratch::new(repo, ours)?;
    let theirs = Scratch::new(repo, theirs)?;
    let vars: [(&str, OsString); 8] = [
        ("GIT_MERGE_O", base.path.clone().into()),
        ("GIT_MERGE_A", ours.path.clone().into()),
        ("GIT_MERGE_B", theirs.path.clone().into()),
        ("GIT_MERGE_L", input.marker_size.to_string().into()),
        ("GIT_MERGE_P", os_path(input.path).into()),
        ("GIT_MERGE_S", os_path(input.labels[0]).into()),
        ("GIT_MERGE_X", os_path(input.labels[1]).into()),
        ("GIT_MERGE_Y", os_path(input.labels[2]).into()),
    ];
    let (status, output) = external::configured(repo, &expand(command), &[], &vars)?;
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

/// A placeholder stands for one value even when it contains spaces or
/// shell punctuation. Keep labels and paths out of the script itself.
fn expand(command: &str) -> String {
    let mut script = String::new();
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if quote != Some('\'') => {
                script.push(ch);
                if let Some(c) = chars.next() {
                    script.push(c);
                }
            }
            '\'' | '"' if quote.is_none() || quote == Some(ch) => {
                quote = if quote.is_some() { None } else { Some(ch) };
                script.push(ch);
            }
            '%' if chars.next_if_eq(&'%').is_some() => script.push('%'),
            '%' if chars.peek().is_some_and(|&c| "OABLPSXY".contains(c)) => {
                let key = chars.next().unwrap();
                let wrap = match quote {
                    Some('\'') => "'\"",
                    Some('"') => "",
                    _ => "\"",
                };
                script.push_str(wrap);
                script.push_str(&format!("${{GIT_MERGE_{key}}}"));
                script.extend(wrap.chars().rev());
            }
            _ => script.push(ch),
        }
    }
    script
}
