use super::*;

/// Handles `git help [--man] [<command>]`.
///
/// `--man` writes a roff-formatted `git.1` man page to stdout (pipe it to a file
/// under a `man1/` directory to install it); `git help <command>` prints that
/// command's usage line from [`USAGE`]; bare `git help` prints the full usage.
pub(super) fn cmd_help(args: &[String]) -> ExitCode {
    match args.first().map(|s| s.as_str()) {
        Some("--man") => {
            print!("{}", manpage());
            ExitCode::SUCCESS
        }
        Some(topic) => {
            // Print the usage line(s) whose command column names this topic.
            let mut printed = false;
            for line in USAGE.lines() {
                // `split_whitespace` already skips the leading indentation.
                if line.split_whitespace().next().is_some_and(|w| w == topic) {
                    println!("{}", line.trim_start());
                    printed = true;
                }
            }
            if !printed {
                eprintln!("No manual entry for git{topic}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
        None => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
    }
}

/// Renders the `git.1` man page as roff.
///
/// Pure-Rust and dependency-free: the command table is derived from [`USAGE`], so
/// the page stays in sync with the implemented subcommands, and the EXIT STATUS
/// section documents the git-compatible codes `main` returns.
pub(super) fn manpage() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let mut out = String::new();
    // Header: title, manual section 1, and the source/version footer.
    out.push_str(&format!(
        ".TH PUREGIT 1 \"\" \"puregit {version}\" \"puregit Manual\"\n"
    ));
    out.push_str(".SH NAME\n");
    out.push_str("puregit \\- pure-Rust git command-line front end\n");
    out.push_str(".SH SYNOPSIS\n");
    out.push_str(".B puregit\n");
    out.push_str(".I command\n");
    out.push_str("[\\fIargs\\fR]\n");
    out.push_str(".SH DESCRIPTION\n");
    out.push_str(
        "A minimal git command-line interface over the pure-Rust puregit library. \
It maintains repositories and clones, fetches, and pushes over HTTP and SSH \
without any C toolchain.\n",
    );
    out.push_str(".SH COMMANDS\n");
    // Each usage line becomes a tagged paragraph: the command column is the tag,
    // the rest is the description.
    for line in USAGE.lines() {
        let trimmed = line.trim_start();
        // Skip the header, the "commands:" label, and blank lines.
        if trimmed.is_empty() || trimmed.starts_with("usage:") || trimmed == "commands:" {
            continue;
        }
        // A continuation line (a wrapped synopsis) has no command column.
        if !line.starts_with("    ") || line.starts_with("     ") {
            continue;
        }
        // Split the synopsis (the command column) from its description at the
        // first run of two or more spaces, so only the synopsis is bold.
        let (synopsis, description) = match trimmed.find("  ") {
            Some(i) => (trimmed[..i].trim_end(), trimmed[i..].trim_start()),
            None => (trimmed, ""),
        };
        out.push_str(".TP\n.B ");
        out.push_str(&roff_escape(synopsis));
        out.push('\n');
        if !description.is_empty() {
            out.push_str(&roff_escape(description));
            out.push('\n');
        }
    }
    out.push_str(".SH EXIT STATUS\n");
    out.push_str(".TP\n.B 0\nSuccess.\n");
    out.push_str(
        ".TP\n.B 1\nA controlled negative result \\(em \
\\fBdiff \\-\\-exit\\-code\\fR found changes, or \
\\fBmerge\\-base \\-\\-is\\-ancestor\\fR was false \\(em or an unknown command.\n",
    );
    out.push_str(".TP\n.B 128\nA fatal error (the operation could not be performed).\n");
    out.push_str(".TP\n.B 129\nA usage error (invalid arguments).\n");
    out.push_str(".SH SEE ALSO\n");
    out.push_str(".BR git (1)\n");
    out
}

/// Escapes a string for a roff line: backslashes (roff's escape introducer) are
/// doubled and a leading control character (`.`/`'`) is neutralised so the text
/// is never taken for a request.
pub(super) fn roff_escape(s: &str) -> String {
    let mut out = s.replace('\\', "\\\\");
    if out.starts_with('.') || out.starts_with('\'') {
        out.insert_str(0, "\\&");
    }
    out
}
