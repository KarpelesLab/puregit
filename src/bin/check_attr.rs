use super::*;
use puregit::lfs::attributes::{AttributeValue, is_valid_name, unquote_c};
use std::io::BufRead;

const SYN: &str = "[--source <tree-ish>] [-a | --all | <attr>...] [--] <pathname>...";

pub(super) fn run(args: &[Vec<u8>]) -> CmdResult {
    let (mut all, mut stdin, mut cached, mut zero) = (false, false, false, false);
    let mut source = None;
    let mut before = Vec::new();
    let mut paths = Vec::new();
    let mut dash = false;
    let mut rest = args.iter();
    let usage = |msg: &str| Fail::Usage(format!("error: {msg}\nusage: git check-attr {SYN}"));
    while let Some(arg) = rest.next() {
        match arg.as_slice() {
            b"-a" | b"--all" => all = true,
            b"--no-all" => all = false,
            b"--cached" => cached = true,
            b"--no-cached" => cached = false,
            b"-z" => zero = true,
            b"--stdin" => stdin = true,
            b"--no-stdin" => stdin = false,
            b"--source" => {
                source = Some(
                    rest.next()
                        .ok_or_else(|| usage("option `source' requires a value"))?
                        .as_slice(),
                )
            }
            b"--" => {
                dash = true;
                paths.extend(rest.cloned());
                break;
            }
            s if s.starts_with(b"--source=") => source = Some(&s[9..]),
            s if s.starts_with(b"-") => return Err(unknown_option("check-attr", &lossy(s), SYN)),
            _ => before.push(arg),
        }
    }
    if !dash {
        let n = if all {
            0
        } else if stdin {
            before.len()
        } else {
            before.len().min(1)
        };
        paths.extend(before.drain(n..).cloned());
    }
    if stdin && !paths.is_empty() {
        return Err(usage("Can't specify files with --stdin"));
    }
    if all && !before.is_empty() {
        return Err(usage("Attributes and --all both specified"));
    }
    if !all && before.is_empty() {
        return Err(usage("No attribute specified"));
    }
    if !stdin && paths.is_empty() {
        return Err(usage("No file specified"));
    }
    let repo = open_here()?;
    let cwd = Cwd::of(&repo)?;
    let tree = if let Some(s) = source {
        let name = lossy(s);
        Some(
            resolve_tree(&repo, &name)
                .map_err(|_| Fail::Fatal(format!("{name}: not a valid tree-ish source")))?,
        )
    } else {
        None
    };
    let mut names = Vec::new();
    for name in before {
        if !is_valid_name(name) && !name.strip_prefix(b"builtin_").is_some_and(is_valid_name) {
            return Err(Fail::Code(
                255,
                format!("error: {}: not a valid attribute name", lossy(name)),
            ));
        }
        names.push(std::str::from_utf8(name).map_err(|_| "invalid attribute name")?);
    }
    if stdin {
        for line in std::io::stdin().lock().split(if zero { 0 } else { b'\n' }) {
            let path = line?;
            paths.push(if !zero && path.starts_with(b"\"") {
                unquote_c(&path).ok_or("line is badly quoted")?.0
            } else {
                path
            });
        }
    }
    let specs = paths
        .iter()
        .map(|path| cwd.spec(path))
        .collect::<Result<Vec<_>, _>>()?;
    let iter = specs.iter().map(Vec::as_slice);
    let attrs = if cached || tree.is_some() {
        repo.snapshot_attributes(if cached { None } else { tree.as_ref() }, iter)?
    } else {
        repo.attributes_for(iter)?
    };
    if all {
        names = attrs.names();
    }
    let quote_high = repo.effective_config()?.get_bool("core", None, "quotepath") != Some(false);
    let builtin = names.contains(&"builtin_objectmode");
    let index = (builtin && cached).then(|| repo.index()).transpose()?;
    let wd = if builtin && !cached && tree.is_none() {
        repo.work_tree().map(WorkDir::open).transpose()?
    } else {
        None
    };
    let mode = |path: &[u8]| -> Result<AttributeValue, Fail> {
        let mode = if let Some(index) = &index {
            index.get(path).map(|e| e.mode)
        } else if let Some(tree) = tree {
            std::str::from_utf8(path)
                .ok()
                .and_then(|p| tree_lookup(&repo, tree, p))
                .map(|(m, _)| mode_num(m))
        } else if let Some(wd) = &wd {
            match wd.kind(path)? {
                Some(FileType::Directory) => Some(0o040000),
                Some(FileType::Symlink) => Some(0o120000),
                Some(FileType::File) => {
                    let m = wd
                        .root()
                        .symlink_metadata(path)
                        .map_err(|e| e.to_string())?;
                    #[cfg(unix)]
                    let exec = m.permissions().mode() & 0o100 != 0;
                    #[cfg(not(unix))]
                    let exec = {
                        let _ = m;
                        false
                    };
                    Some(if exec { 0o100755 } else { 0o100644 })
                }
                _ => {
                    return Err(format!(
                        "unable to stat '{}': No such file or directory",
                        lossy(path)
                    )
                    .into());
                }
            }
        } else {
            None
        };
        Ok(mode.map_or(AttributeValue::Unspecified, |m| {
            AttributeValue::Value(format!("{m:06o}").into_bytes())
        }))
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let sep: &[u8] = if zero { b"\0" } else { b": " };
    for (path, spec) in paths.iter().zip(&specs) {
        let printed = if zero {
            path.clone()
        } else {
            quote_path_bytes(path, quote_high)
        };
        for (&name, mut value) in names.iter().zip(attrs.get_many(spec, &names)) {
            if name == "builtin_objectmode" {
                value = mode(spec)?;
            }
            let state: &[u8] = match &value {
                AttributeValue::Unspecified if all => continue,
                AttributeValue::Unspecified => b"unspecified",
                AttributeValue::Set => b"set",
                AttributeValue::Unset => b"unset",
                AttributeValue::Value(bytes) => bytes,
            };
            for part in [
                &printed[..],
                sep,
                name.as_bytes(),
                sep,
                state,
                if zero { b"\0" } else { b"\n" },
            ] {
                out.write_all(part)?;
            }
        }
    }
    out.flush()?;
    Ok(())
}
