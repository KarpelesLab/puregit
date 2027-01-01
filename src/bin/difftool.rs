//! Invoke explicit diff tools with two independent snapshots. Never hand a
//! viewer a writable path to the original worktree file.
use super::*;
use puregit::config::Config;
use std::ffi::OsString;

#[derive(Clone)]
pub(super) struct Tool {
    program: String,
    args: Vec<String>,
    append_paths: bool,
    trust: bool,
    prompt: bool,
}

impl Tool {
    pub fn parse(cfg: &Config, args: &[String]) -> Result<(Self, Vec<String>), Fail> {
        const SYN: &str = "[-y] [-t <tool> | -x <command>] [<commit>...] [--] [<path>...]";
        let mut prompt = cfg.get_bool("difftool", None, "prompt").unwrap_or(true);
        let mut trust = cfg
            .get_bool("difftool", None, "trustExitCode")
            .unwrap_or(false);
        let mut gui = cfg
            .get_bool("difftool", None, "guiDefault")
            .unwrap_or(false);
        let (mut tool, mut ext) = (None, None);
        let mut diff = Vec::new();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let mut next = || {
                iter.next()
                    .map(String::as_str)
                    .ok_or_else(|| usage("difftool", SYN))
            };
            match arg.as_str() {
                "--" => {
                    diff.push(arg.clone());
                    diff.extend(iter.cloned());
                    break;
                }
                "--no-prompt" | "-y" => prompt = false,
                "--prompt" => prompt = true,
                "--trust-exit-code" => trust = true,
                "--no-trust-exit-code" => trust = false,
                "-g" | "--gui" => gui = true,
                "--no-gui" => gui = false,
                "-x" | "--extcmd" => ext = Some(next()?),
                "-t" | "--tool" => tool = Some(next()?),
                s if s.starts_with("--extcmd=") => ext = Some(&s[9..]),
                s if s.starts_with("--tool=") => tool = Some(&s[7..]),
                _ => diff.push(arg.clone()),
            }
        }
        if ext.is_some() && tool.is_some() {
            return Err(usage("difftool", SYN));
        }
        let (command, append_paths) = if let Some(cmd) = ext {
            (cmd, true)
        } else {
            let name = tool
                .or_else(|| {
                    if gui {
                        cfg.get("diff", None, "guitool")
                    } else {
                        None
                    }
                })
                .or_else(|| cfg.get("diff", None, "tool"))
                .or_else(|| cfg.get("merge", None, "tool"))
                .ok_or("no diff tool configured, use -t <tool> or -x <command>")?;
            if let Some(cmd) = cfg
                .get("difftool", Some(name), "cmd")
                .or_else(|| cfg.get("mergetool", Some(name), "cmd"))
            {
                (cmd, false)
            } else {
                (
                    cfg.get("difftool", Some(name), "path").unwrap_or(name),
                    true,
                )
            }
        };
        let mut words = editor::words(command)?;
        if words.is_empty() {
            return Err("empty diff tool command".into());
        }
        let program = words.remove(0);
        Ok((
            Self {
                program,
                args: words,
                append_paths,
                trust,
                prompt,
            },
            diff,
        ))
    }

    pub fn show(
        &self,
        repo: &Repository,
        path: &[u8],
        local: &OsString,
        remote: &OsString,
        vars: &[(&str, OsString)],
    ) -> Result<Vec<u8>, Fail> {
        if self.prompt {
            eprint!(
                "Viewing ({}/{}): '{}'\nLaunch '{}' [Y/n]? ",
                vars[0].1.to_string_lossy(),
                vars[1].1.to_string_lossy(),
                lossy(path),
                self.program
            );
            std::io::stderr().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if answer.trim().starts_with(['n', 'N']) {
                return Ok(Vec::new());
            }
        }
        let mut env = vars.to_vec();
        env.extend([
            ("LOCAL", local.clone()),
            ("REMOTE", remote.clone()),
            ("MERGED", os_path(path).into()),
            ("BASE", os_path(path).into()),
        ]);
        let mut args = external::expand_args(&self.args, &env);
        if self.append_paths {
            args.extend([local.clone(), remote.clone()]);
        }
        let (status, out) = external::run_env(repo, &self.program, &args, &[], false, &env)?;
        if status != 0 && (self.trust || !(0..126).contains(&status)) {
            return Err(format!("external diff died, stopping at {}", lossy(path)).into());
        }
        Ok(out)
    }
}
