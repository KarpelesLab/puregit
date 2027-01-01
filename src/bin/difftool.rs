//! Invoke explicit diff tools with two independent snapshots. Never hand a
//! viewer a writable path to the original worktree file.
use super::*;
use puregit::config::Config;
use std::ffi::OsString;

#[derive(Clone)]
pub(super) struct Tool {
    command: String,
    literal: bool,
    append_paths: bool,
    trust: bool,
    prompt: bool,
    pub(super) directory: bool,
}

impl Tool {
    pub fn parse(cfg: &Config, args: &[String]) -> Result<(Self, Vec<String>), Fail> {
        const SYN: &str = "[-y] [-d] [-t <tool> | -x <command>] [<commit>...] [--] [<path>...]";
        let mut prompt = cfg.get_bool("difftool", None, "prompt").unwrap_or(true);
        let mut trust = cfg
            .get_bool("difftool", None, "trustExitCode")
            .unwrap_or(false);
        let mut gui = cfg
            .get_bool("difftool", None, "guiDefault")
            .unwrap_or(false);
        let (mut tool, mut ext) = (None, None);
        let mut directory = false;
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
                "-d" | "--dir-diff" => directory = true,
                "--no-dir-diff" => directory = false,
                "--no-symlinks" => (),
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
        let (command, append_paths, literal) = if let Some(cmd) = ext {
            (cmd, true, false)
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
                (cmd, false, false)
            } else {
                (
                    cfg.get("difftool", Some(name), "path").unwrap_or(name),
                    true,
                    true,
                )
            }
        };
        if command.trim().is_empty() {
            return Err("empty diff tool command".into());
        }
        Ok((
            Self {
                command: command.into(),
                literal,
                append_paths,
                trust,
                prompt: prompt && !directory,
                directory,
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
                self.command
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
        let mut args = Vec::new();
        if self.append_paths {
            args.extend([local.clone(), remote.clone()]);
        }
        let (status, out) = if self.literal {
            external::run_env(repo, &self.command, &args, &[], false, &env)?
        } else {
            external::configured(repo, &self.command, &args, &env)?
        };
        if self.directory && status != 0 {
            return Err(Fail::Code(
                status.try_into().unwrap_or(1),
                format!("warning: failed: {status}"),
            ));
        }
        if status != 0 && (self.trust || !(0..126).contains(&status)) {
            return Err(format!("external diff died, stopping at {}", lossy(path)).into());
        }
        Ok(out)
    }
}

/// Two isolated directory trees containing only the selected changes.
/// Use regular files for link targets as Git does with --no-symlinks.
struct Snapshots {
    root: WorkDir,
    name: String,
}

impl Drop for Snapshots {
    fn drop(&mut self) {
        let _ = self.root.remove_dir_all(self.name.as_bytes());
    }
}

impl Tool {
    pub(super) fn show_directories(&self, differ: &Differ<'_>, changes: &[Change]) -> CmdResult {
        if !changes.iter().any(|c| !c.unmerged) {
            return Ok(());
        }
        differ.prefetch_changes(changes)?;
        let repo = differ.repo;
        let root = WorkDir::open(repo.git_dir())?;
        let mut nonce = [0; 16];
        oscall::rand::fill(&mut nonce).map_err(|e| e.to_string())?;
        let name = format!("puregit-tmp-{:032x}", u128::from_ne_bytes(nonce));
        root.create_private_dir(name.as_bytes())?;
        let scratch = Snapshots { root, name };
        let dirs = scratch.root.subdir(scratch.name.as_bytes())?;
        dirs.create_dir(b"left")?;
        dirs.create_dir(b"right")?;
        let left = dirs.subdir(b"left")?;
        let right = dirs.subdir(b"right")?;
        for c in changes.iter().filter(|c| !c.unmerged) {
            let (old, new) = differ.contents(c)?;
            for (dir, path, side, mut bytes) in [
                (&left, c.old_path(), c.old, old),
                (&right, c.path.as_slice(), c.new, new),
            ] {
                let Some((mode, _)) = side else { continue };
                if !puregit::index::is_safe_index_path(path) {
                    return Err("unsafe path in directory comparison".into());
                }
                if mode == 0o120000 {
                    bytes.push(b'\n');
                }
                dir.write_file(path, &bytes, mode == 0o100755)?;
            }
        }
        let base = repo.git_dir().join(&scratch.name);
        let env = [
            ("GIT_DIFF_PATH_COUNTER", "1".into()),
            ("GIT_DIFF_PATH_TOTAL", "1".into()),
        ];
        let result = self.show(
            repo,
            b"",
            &base.join("left").into(),
            &base.join("right").into(),
            &env,
        )?;
        emit(&result);
        Ok(())
    }
}
