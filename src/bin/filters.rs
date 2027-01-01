//! Configured one-shot filters and Git's process filter protocol v2.
//! The CLI installs this callback after repository discovery. A single
//! invocation can reuse a process for many paths in either direction.
use super::*;
use oscall::{
    AsHandle, OwnedHandle,
    process::{Child, Command, Stdio},
};
use puregit::{protocol::pktline, repository::FilterRequest};
use std::{
    ffi::OsString,
    io::Read,
    sync::{Arc, Mutex},
};

pub(super) fn enable(repo: &mut Repository) {
    let processes = Mutex::new(BTreeMap::<String, Process>::new());
    repo.set_filter_handler(Some(Arc::new(move |repo, request| {
        let result = if request.process {
            let mut pool = processes.lock().unwrap_or_else(|p| p.into_inner());
            persistent(repo, &request, &mut pool)
        } else {
            once(repo, &request)
        };
        match result {
            Ok(Some(out)) => Ok(Some(out)),
            Ok(None) => {
                eprintln!("error: external filter '{}' failed", request.command);
                Ok(None)
            }
            Err(Fail::Fatal(message) | Fail::Code(_, message) | Fail::Usage(message)) => {
                eprintln!(
                    "error: external filter '{}' failed: {message}",
                    request.command
                );
                Ok(None)
            }
        }
    })));
}

/// Substitute after splitting the argument vector. Even a filename
/// containing quotes, whitespace or shell operators stays one argument.
fn expand(arg: &str, path: &[u8]) -> OsString {
    let mut bytes = Vec::new();
    let mut chars = arg.bytes().peekable();
    while let Some(b) = chars.next() {
        match (b, chars.peek()) {
            (b'%', Some(b'f')) => {
                chars.next();
                bytes.extend_from_slice(path);
            }
            (b'%', Some(b'%')) => {
                chars.next();
                bytes.push(b'%');
            }
            _ => bytes.push(b),
        }
    }
    os_path(&bytes).into()
}

fn once(repo: &Repository, req: &FilterRequest<'_>) -> Result<Option<Vec<u8>>, Fail> {
    let words = editor::words(req.command)?;
    let (program, options) = words.split_first().ok_or("empty filter command")?;
    let args: Vec<_> = options.iter().map(|s| expand(s, req.path)).collect();
    let (ok, out) = external::run(repo, program, &args, req.input)?;
    Ok(ok.then_some(out))
}

fn persistent(
    repo: &Repository,
    req: &FilterRequest<'_>,
    pool: &mut BTreeMap<String, Process>,
) -> Result<Option<Vec<u8>>, Fail> {
    if !pool.contains_key(req.command) {
        let driver = Process::start(repo, req.command)?;
        pool.insert(req.command.into(), driver);
    }
    let process = pool.get_mut(req.command).unwrap();
    let result = process.apply(req);
    if result.is_err() {
        let _ = process.child.kill();
        pool.remove(req.command);
    }
    result
}

struct Pipe(OwnedHandle);

impl Read for Pipe {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        oscall::io::read(&self.0, data).map_err(Into::into)
    }
}

impl Write for Pipe {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        oscall::io::write(&self.0, data).map_err(Into::into)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Process {
    child: Child,
    input: Option<Pipe>,
    output: std::io::BufReader<Pipe>,
    capabilities: [bool; 2],
}

impl Drop for Process {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = global::wait(&mut self.child);
    }
}

impl Process {
    fn start(repo: &Repository, command: &str) -> Result<Self, Fail> {
        let words = editor::words(command)?;
        let (name, args) = words.split_first().ok_or("empty filter process")?;
        let exe = global::program(Some(repo), name)?;
        let (stdin, input) = oscall::io::pipe().map_err(|e| e.to_string())?;
        let (output, stdout) = oscall::io::pipe().map_err(|e| e.to_string())?;
        let child = Command::new(exe.as_path())
            .arg0(name)
            .args(args)
            .current_dir(repo.work_tree().unwrap_or(repo.git_dir()))
            .stdin(Stdio::Handle(stdin.as_handle()))
            .stdout(Stdio::Handle(stdout.as_handle()))
            .spawn()
            .map_err(|e| e.to_string())?;
        drop((stdin, stdout));
        let mut driver = Self {
            child,
            input: Some(Pipe(input)),
            output: std::io::BufReader::new(Pipe(output)),
            capabilities: [false; 2],
        };
        if let Err(e) = driver.negotiate() {
            let _ = driver.child.kill();
            return Err(e);
        }
        Ok(driver)
    }

    fn negotiate(&mut self) -> CmdResult {
        self.send(&[b"git-filter-client\n", b"version=2\n"])?;
        if self.headers()? != [b"git-filter-server".as_slice(), b"version=2"] {
            return Err("invalid filter protocol greeting".into());
        }
        self.send(&[b"capability=clean\n", b"capability=smudge\n"])?;
        for line in self.headers()? {
            match line.as_slice() {
                b"capability=clean" => self.capabilities[0] = true,
                b"capability=smudge" => self.capabilities[1] = true,
                _ => return Err("unexpected filter capability".into()),
            }
        }
        Ok(())
    }

    fn send(&mut self, lines: &[&[u8]]) -> CmdResult {
        let input = self.input.as_mut().unwrap();
        for line in lines {
            input.write_all(&pktline::encode_data(line)?)?;
        }
        input.write_all(b"0000")?;
        Ok(())
    }

    /// Append a data packet directly into the result. Control packets
    /// other than a flush have no meaning in the filter protocol.
    fn packet(&mut self, out: &mut Vec<u8>) -> Result<bool, Fail> {
        let mut prefix = [0; 4];
        self.output.read_exact(&mut prefix)?;
        if &prefix == b"0000" {
            return Ok(false);
        }
        let n = std::str::from_utf8(&prefix)
            .ok()
            .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|s| usize::from_str_radix(s, 16).ok())
            .filter(|n| (4..=pktline::MAX_PKTLINE_LEN).contains(n))
            .ok_or("bad filter packet length")?;
        let offset = out.len();
        out.resize(offset + n - 4, 0);
        self.output.read_exact(&mut out[offset..])?;
        Ok(true)
    }

    fn headers(&mut self) -> Result<Vec<Vec<u8>>, Fail> {
        let mut headers = Vec::new();
        let mut total = 0;
        loop {
            let mut line = Vec::new();
            if !self.packet(&mut line)? {
                return Ok(headers);
            }
            total += line.len() + 4;
            if total > 65536 {
                return Err("filter header too large".into());
            }
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            headers.push(line);
        }
    }

    fn status(&mut self, direction: usize, trailing: bool) -> Result<bool, Fail> {
        let headers = self.headers()?;
        let status = headers
            .iter()
            .rev()
            .find_map(|line| line.strip_prefix(b"status="));
        match status {
            Some(b"success") => Ok(true),
            Some(b"error") => Ok(false),
            Some(b"abort") => {
                self.capabilities[direction] = false;
                Ok(false)
            }
            None if trailing => Ok(true),
            _ => Err("invalid filter status".into()),
        }
    }

    fn apply(&mut self, req: &FilterRequest<'_>) -> Result<Option<Vec<u8>>, Fail> {
        let dir = usize::from(req.checkout);
        if !self.capabilities[dir] {
            return Ok(None);
        }
        let cmd: &[u8] = if req.checkout {
            b"command=smudge\n"
        } else {
            b"command=clean\n"
        };
        let name = [b"pathname=".as_slice(), req.path, b"\n"].concat();
        self.send(&[cmd, &name])?;
        let input = self.input.as_mut().unwrap();
        for chunk in req.input.chunks(pktline::MAX_PKTLINE_LEN - 4) {
            write!(input, "{:04x}", chunk.len() + 4)?;
            input.write_all(chunk)?;
        }
        input.write_all(b"0000")?;
        if !self.status(dir, false)? {
            return Ok(None);
        }
        let mut result = Vec::new();
        while self.packet(&mut result)? {}
        Ok(self.status(dir, true)?.then_some(result))
    }
}
