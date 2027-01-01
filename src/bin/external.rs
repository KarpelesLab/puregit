//! Run a configured program with an exact byte stream on stdin. Drain
//! stdout concurrently so either side can exceed the pipe capacity.
use super::*;
use oscall::{
    AsHandle,
    process::{Command, Stdio},
};
use std::ffi::OsString;

pub(super) fn run(
    repo: &Repository,
    program: &str,
    args: &[OsString],
    input: &[u8],
) -> Result<(bool, Vec<u8>), Fail> {
    capture(repo, program, args, input, false)
}

pub(super) fn capture(
    repo: &Repository,
    program: &str,
    args: &[OsString],
    input: &[u8],
    quiet: bool,
) -> Result<(bool, Vec<u8>), Fail> {
    let (status, out) = run_env(repo, program, args, input, quiet, &[])?;
    Ok((status == 0, out))
}

pub(super) fn run_env(
    repo: &Repository,
    program: &str,
    args: &[OsString],
    input: &[u8],
    quiet: bool,
    extra: &[(&str, OsString)],
) -> Result<(i32, Vec<u8>), Fail> {
    let exe = global::program(Some(repo), program)?;
    let (stdin, writer) = oscall::io::pipe().map_err(|e| e.to_string())?;
    let (reader, stdout) = oscall::io::pipe().map_err(|e| e.to_string())?;
    let command = Command::new(exe.as_path())
        .arg0(program)
        .args(args)
        .current_dir(repo.work_tree().unwrap_or(repo.git_dir()))
        .stdin(Stdio::Handle(stdin.as_handle()))
        .stdout(Stdio::Handle(stdout.as_handle()))
        .stderr(if quiet { Stdio::Null } else { Stdio::Inherit });
    let env;
    let command = if extra.is_empty() {
        command
    } else {
        let mut vars: BTreeMap<_, _> = std::env::vars_os().collect();
        for (key, value) in extra {
            vars.insert((*key).into(), value.clone());
        }
        env = global::environment(vars);
        command.env(&env)
    };
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    drop((stdin, stdout));
    let mut output = Vec::new();
    let transfer = std::thread::scope(|scope| -> CmdResult {
        // Drivers that receive filenames need only EOF. Avoid a writer
        // thread for every converted blob in a history walk.
        let send = if input.is_empty() {
            drop(writer);
            None
        } else {
            Some(scope.spawn(move || -> CmdResult {
                let mut data = input;
                while !data.is_empty() {
                    match oscall::io::write(&writer, data) {
                        Ok(0) => return Err("short write to child process".into()),
                        Ok(n) => data = &data[n..],
                        Err(e) if e.kind() == oscall::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e.to_string().into()),
                    }
                }
                Ok(())
            }))
        };
        let mut buf = [0; 16384];
        loop {
            match oscall::io::read(&reader, &mut buf) {
                Ok(0) => break,
                Ok(n) => output.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == oscall::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = child.kill();
                    return Err(e.to_string().into());
                }
            }
        }
        if let Some(send) = send {
            send.join()
                .map_err(|_| "failed to write to child process")??;
        }
        Ok(())
    });
    let status = loop {
        match child.wait() {
            Err(e) if e.kind() == oscall::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string().into()),
            Ok(status) => break status.code().unwrap_or(-1),
        }
    };
    if status == 0 {
        transfer?;
    }
    Ok((status, output))
}

/// Private, exclusively created file in the repository's administrative
/// directory. Keep the directory handle for cleanup on all return paths.
pub(super) struct Scratch {
    root: WorkDir,
    name: String,
    pub path: PathBuf,
}

impl Scratch {
    pub fn read(&self) -> Result<Vec<u8>, Fail> {
        self.root
            .read_file(self.name.as_bytes())?
            .ok_or_else(|| "driver removed the output file".into())
    }

    pub fn new(repo: &Repository, data: &[u8]) -> Result<Self, Fail> {
        let mut nonce = [0; 16];
        oscall::rand::fill(&mut nonce).map_err(|e| e.to_string())?;
        let name = format!("puregit-tmp-{:032x}", u128::from_ne_bytes(nonce));
        let root = WorkDir::open(repo.git_dir())?;
        let mut file = root.create_private(name.as_bytes())?;
        let path = repo.git_dir().join(&name);
        let scratch = Self { root, name, path };
        file.write_all(data)?;
        Ok(scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.root.remove_file(self.name.as_bytes());
    }
}

/// Expand only explicit tool variables, after argument splitting.
pub(super) fn expand_args(args: &[String], vars: &[(&str, OsString)]) -> Vec<OsString> {
    args.iter()
        .map(|arg| {
            if let Some(name) = arg.strip_prefix('$') {
                let name = name
                    .strip_prefix('{')
                    .and_then(|n| n.strip_suffix('}'))
                    .unwrap_or(name);
                if let Some((_, value)) = vars.iter().find(|(k, _)| *k == name) {
                    return value.clone();
                }
            }
            arg.into()
        })
        .collect()
}
