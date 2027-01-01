use super::*;

/// `fsck` — verify object connectivity and integrity. Prints each missing or
/// malformed object and each dangling loose object (`dangling <type> <id>`,
/// as git does), and exits non-zero if any integrity problem (not merely
/// dangling) was found.
pub(super) fn cmd_fsck(args: &[String]) -> CmdResult {
    let mut dangling = true;
    for arg in args {
        match arg.as_str() {
            "--no-dangling" => dangling = false,
            "--dangling" => dangling = true,
            "--no-progress" | "--full" => {}
            s => return Err(unknown_option("fsck", s, "[--no-dangling]")),
        }
    }
    let repo = open_here()?;
    let report = puregit::fsck::fsck(&repo)?;

    let mut out = String::new();
    for p in &report.problems {
        match &p.referenced_by {
            Some(parent) => out.push_str(&format!(
                "{} ({}, referenced by {parent})\n",
                p.message, p.id
            )),
            None => out.push_str(&format!("{} ({})\n", p.message, p.id)),
        }
    }
    for id in report.dangling.iter().filter(|_| dangling) {
        let ty = repo
            .objects()
            .read(id)
            .map(|(t, _)| t.as_str())
            .unwrap_or("object");
        out.push_str(&format!("dangling {ty} {id}\n"));
    }
    emit(out.as_bytes());
    if report.is_ok() {
        Ok(())
    } else {
        Err(Fail::Code(
            2,
            format!(
                "error: {} integrity problem(s) found",
                report.problems.len()
            ),
        ))
    }
}
