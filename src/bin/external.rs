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
    run_in(Some(repo), program, args, input, quiet, extra)
}

pub(super) fn run_in(
    repo: Option<&Repository>,
    program: &str,
    args: &[OsString],
    input: &[u8],
    quiet: bool,
    extra: &[(&str, OsString)],
) -> Result<(i32, Vec<u8>), Fail> {
    let exe = global::program(repo, program)?;
    run_resolved(repo, &exe, program, args, input, quiet, extra)
}

// Run a hook after the same location and ownership checks as other Git hooks.
pub(super) fn monitor(repo: &Repository, path: &Path, token: &[u8]) -> Option<Vec<u8>> {
    let args = ["2".into(), os_path(token).into_os_string()];
    let (code, bytes) =
        run_resolved(Some(repo), path, path.to_str()?, &args, &[], true, &[]).ok()?;
    (code == 0).then_some(bytes)
}

fn run_resolved(
    repo: Option<&Repository>,
    exe: &Path,
    program: &str,
    args: &[OsString],
    input: &[u8],
    quiet: bool,
    extra: &[(&str, OsString)],
) -> Result<(i32, Vec<u8>), Fail> {
    let cwd = std::env::current_dir()?;
    let root = repo
        .map(|r| r.work_tree().unwrap_or(r.git_dir()))
        .unwrap_or(&cwd);
    let (stdin, writer) = oscall::io::pipe().map_err(|e| e.to_string())?;
    let (reader, stdout) = oscall::io::pipe().map_err(|e| e.to_string())?;
    let command = Command::new(exe)
        .arg0(program)
        .args(args)
        .current_dir(root)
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

/// Run a user-configured tool in a repository whose ownership has been
/// checked. Only configuration or explicit command text belongs in
/// `command`. Pass every worktree-derived value via argv or the environment.
pub(super) fn configured(
    repo: &Repository,
    command: &str,
    args: &[OsString],
    vars: &[(&str, OsString)],
) -> Result<(i32, Vec<u8>), Fail> {
    if command.trim().is_empty() {
        return Err("empty tool command".into());
    }
    if !needs_shell(command) {
        let mut words = command.split_ascii_whitespace();
        let program = words.next().ok_or("empty tool command")?;
        let mut all: Vec<_> = words.map(OsString::from).collect();
        all.extend_from_slice(args);
        return run_env(repo, program, &all, &[], false, vars);
    }
    let script = if args.is_empty() {
        command.to_owned()
    } else {
        format!(r#"{command} "$@""#)
    };
    let mut shell = vec!["-c".into(), script.into(), command.into()];
    shell.extend_from_slice(args);
    let mut env = vars.to_vec();
    if let Some(path) = shell_path(Some(repo))? {
        env.push(("PATH", path));
    }
    run_env(repo, "sh", &shell, &[], false, &env)
}

pub(super) fn shell_path(repo: Option<&Repository>) -> Result<Option<OsString>, Fail> {
    if let Some(root) = repo.and_then(Repository::work_tree)
        && let Some(path) = std::env::var_os("PATH")
    {
        // Do not add executables from the checkout to a shell's search path.
        let root = discovery::real_path(root)?;
        let dirs = std::env::split_paths(&path)
            .filter(|p| p.is_absolute())
            .filter_map(|p| discovery::real_path(p).ok())
            .filter(|p| !p.starts_with(&root));
        let safe_path = std::env::join_paths(dirs).map_err(|e| e.to_string())?;
        if safe_path.is_empty() {
            return Err("no program search path outside work tree".into());
        }
        return Ok(Some(safe_path));
    }
    Ok(None)
}

pub(super) fn needs_shell(command: &str) -> bool {
    command.contains([
        '|', '&', ';', '<', '>', '(', ')', '$', '`', '\\', '\n', '"', '\'', '*', '?', '[', ']',
        '#', '~', '=', '{', '}',
    ])
}
