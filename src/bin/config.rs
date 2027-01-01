use super::*;

/// Splits `section[.subsection].name` into its parts.
fn split_key(key: &str) -> Result<(String, Option<String>, String), Fail> {
    let first = key.find('.');
    let last = key.rfind('.');
    match (first, last) {
        (Some(f), Some(l)) if f > 0 && l + 1 < key.len() => {
            let section = key[..f].to_string();
            let name = key[l + 1..].to_string();
            let sub = if f == l {
                None
            } else {
                Some(key[f + 1..l].to_string())
            };
            Ok((section, sub, name))
        }
        _ => Err(Fail::Code(
            1,
            format!("error: key does not contain a section: {key}"),
        )),
    }
}

pub(super) fn cmd_config(args: &[String]) -> CmdResult {
    const SYN: &str = "config [<options>] <name> [<value>]";
    let mut action = "auto";
    let mut local = false;
    let mut positional = Vec::new();
    for a in args {
        match a.as_str() {
            "--get" => action = "get",
            "--get-all" => action = "get-all",
            "--unset" => action = "unset",
            "--add" => action = "add",
            "--local" => local = true,
            s if s.starts_with('-') => return Err(unknown_option("config", s, SYN)),
            s => positional.push(s.to_string()),
        }
    }
    let repo = open_here()?;
    let mut cfg = repo.config()?;
    let key = positional.first().ok_or_else(|| usage("config", SYN))?;
    let (section, sub, name) = split_key(key)?;
    let action = match (action, positional.len()) {
        ("auto", 1) => "get",
        ("auto", 2) => "set",
        (a, _) => a,
    };
    match action {
        "get" | "get-all" => {
            // Reading takes the user's and the system's files into account;
            // writing is always about the repository's.
            if !local {
                cfg = repo.effective_config()?;
            }
            let values = cfg.get_all(&section, sub.as_deref(), &name);
            if values.is_empty() {
                return Err(Fail::Code(1, String::new()));
            }
            let mut out = String::new();
            if action == "get" {
                out.push_str(values[values.len() - 1]);
                out.push('\n');
            } else {
                for v in values {
                    out.push_str(v);
                    out.push('\n');
                }
            }
            emit(out.as_bytes());
            Ok(())
        }
        "set" => {
            let value = positional.get(1).ok_or_else(|| usage("config", SYN))?;
            cfg.set(&section, sub.as_deref(), &name, value);
            repo.write_config(&cfg)?;
            Ok(())
        }
        "unset" => {
            if cfg.get(&section, sub.as_deref(), &name).is_none() {
                return Err(Fail::Code(5, String::new()));
            }
            // Rebuild without the key (Config has no removal API).
            let text = cfg.serialize();
            let mut kept = puregit::config::Config::new();
            for (s, ss, n, v) in config_entries(&text) {
                let same = s.eq_ignore_ascii_case(&section)
                    && ss.as_deref() == sub.as_deref()
                    && n.eq_ignore_ascii_case(&name);
                if !same {
                    kept_push(&mut kept, &s, ss.as_deref(), &n, &v);
                }
            }
            repo.write_config(&kept)?;
            Ok(())
        }
        _ => Err(usage("config", SYN)),
    }
}

/// Appends a value to a config without replacing existing ones.
fn kept_push(cfg: &mut puregit::config::Config, s: &str, ss: Option<&str>, n: &str, v: &str) {
    let existing: Vec<String> = cfg
        .get_all(s, ss, n)
        .into_iter()
        .map(String::from)
        .collect();
    if existing.is_empty() {
        cfg.set(s, ss, n, v);
    } else {
        // Multi-valued: re-set by serializing through text.
        let mut text = cfg.serialize();
        let header = match ss {
            Some(sub) => format!("[{s} \"{sub}\"]\n"),
            None => format!("[{s}]\n"),
        };
        text.push_str(&header);
        text.push_str(&format!("\t{n} = {v}\n"));
        if let Ok(c) = puregit::config::Config::parse(&text) {
            *cfg = c;
        }
    }
}

/// The `(section, subsection, name, value)` entries of serialized config text.
fn config_entries(text: &str) -> Vec<(String, Option<String>, String, String)> {
    let mut out = Vec::new();
    let mut cur: Option<(String, Option<String>)> = None;
    for line in text.lines() {
        let l = line.trim();
        if let Some(h) = l.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            cur = Some(match h.split_once(' ') {
                Some((s, ss)) => (s.to_string(), Some(ss.trim().trim_matches('"').to_string())),
                None => (h.to_string(), None),
            });
        } else if let (Some((s, ss)), Some((n, v))) = (&cur, l.split_once('=')) {
            out.push((
                s.clone(),
                ss.clone(),
                n.trim().to_string(),
                v.trim().to_string(),
            ));
        }
    }
    out
}
