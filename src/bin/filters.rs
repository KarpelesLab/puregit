//! Configured one-shot filters and Git's process filter protocol v2.
//! The CLI installs this callback after repository discovery. A single
//! invocation can reuse a process for many paths in either direction.
use super::*;
use oscall::{
    AsHandle, OwnedHandle,
    process::{Child, Command, Stdio},
};
use puregit::{
    protocol::pktline,
    repository::{CheckoutFilter, FilterRequest, Smudge, SmudgeCompletion},
};
use std::{
    ffi::OsString,
    io::Read,
    sync::{Arc, Mutex},
};

pub(super) fn enable(repo: &mut Repository) {
    repo.set_checkout_filter_factory(Some(Arc::new(|| Box::<Checkout>::default())));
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
    let result = process
        .apply(req.checkout, req.path, req.input, false)
        .and_then(immediate);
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
    delay: bool,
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
            delay: false,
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
        self.send(&[
            b"capability=clean\n",
            b"capability=smudge\n",
            b"capability=delay\n",
        ])?;
        for line in self.headers()? {
            match line.as_slice() {
                b"capability=clean" => self.capabilities[0] = true,
                b"capability=smudge" => self.capabilities[1] = true,
                b"capability=delay" => self.delay = true,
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

    fn status(&mut self, direction: usize, trailing: bool) -> Result<Status, Fail> {
        let headers = self.headers()?;
        let status = headers
            .iter()
            .rev()
            .find_map(|line| line.strip_prefix(b"status="));
        match status {
            Some(b"success") => Ok(Status::Success),
            Some(b"delayed") if !trailing => Ok(Status::Delayed),
            Some(b"error") => Ok(Status::Failed),
            Some(b"abort") => {
                self.capabilities[direction] = false;
                Ok(Status::Failed)
            }
            None if trailing => Ok(Status::Success),
            _ => Err("invalid filter status".into()),
        }
    }

    fn apply(
        &mut self,
        checkout: bool,
        path: &[u8],
        data: &[u8],
        allow_delay: bool,
    ) -> Result<Smudge, Fail> {
        let dir = usize::from(checkout);
        if !self.capabilities[dir] {
            return Ok(Smudge::Unavailable);
        }
        let cmd: &[u8] = if checkout {
            b"command=smudge\n"
        } else {
            b"command=clean\n"
        };
        let name = [b"pathname=".as_slice(), path, b"\n"].concat();
        let can_delay = checkout && allow_delay && self.delay;
        if can_delay {
            self.send(&[cmd, &name, b"can-delay=1\n"])?;
        } else {
            self.send(&[cmd, &name])?;
        }
        let input = self.input.as_mut().unwrap();
        for chunk in data.chunks(pktline::MAX_PKTLINE_LEN - 4) {
            write!(input, "{:04x}", chunk.len() + 4)?;
            input.write_all(chunk)?;
        }
        input.write_all(b"0000")?;
        match self.status(dir, false)? {
            Status::Failed => return Ok(Smudge::Unavailable),
            Status::Delayed if can_delay => return Ok(Smudge::Delayed),
            Status::Delayed => return Err("unexpected delayed filter result".into()),
            Status::Success => (),
        }
        let mut result = Vec::new();
        while self.packet(&mut result)? {}
        if matches!(self.status(dir, true)?, Status::Success) {
            Ok(Smudge::Ready(result))
        } else {
            Ok(Smudge::Unavailable)
        }
    }
}

enum Status {
    Success,
    Failed,
    Delayed,
}

fn immediate(result: Smudge) -> Result<Option<Vec<u8>>, Fail> {
    match result {
        Smudge::Ready(bytes) => Ok(Some(bytes)),
        Smudge::Unavailable => Ok(None),
        Smudge::Delayed => Err("unexpected delay".into()),
    }
}

/// Separate sessions keep delayed paths private to one checkout, even
/// when two callers are concurrently using the same repository.
#[derive(Default)]
struct Checkout {
    drivers: BTreeMap<String, Driver>,
}

struct Driver {
    process: Process,
    pending: BTreeSet<Vec<u8>>,
    available: BTreeSet<Vec<u8>>,
    delayed: bool,
}

impl Driver {
    fn next(&mut self) -> Result<Option<SmudgeCompletion>, Fail> {
        if !self.delayed {
            return Ok(None);
        }
        if self.available.is_empty() {
            self.process.send(&[b"command=list_available_blobs\n"])?;
            // Validate each response against this driver's outstanding
            // requests before accepting the result. A list may span many
            // packets, but can never exceed the submitted set of paths.
            loop {
                let mut line = Vec::new();
                if !self.process.packet(&mut line)? {
                    break;
                }
                let path = line
                    .strip_suffix(b"\n")
                    .unwrap_or(&line)
                    .strip_prefix(b"pathname=")
                    .ok_or("invalid filter path")?;
                let path = self
                    .pending
                    .take(path)
                    .ok_or("unrequested or repeated filter path")?;
                self.available.insert(path);
            }
            if !matches!(self.process.status(1, false)?, Status::Success) {
                return Err("failed to list available blobs".into());
            }
        }
        let Some(path) = self.available.pop_first() else {
            return Ok(None);
        };
        // Only the original request carries the content and can-delay flag.
        let content = immediate(self.process.apply(true, &path, &[], false)?)?;
        Ok(Some(SmudgeCompletion { path, content }))
    }
}

impl CheckoutFilter for Checkout {
    fn submit(&mut self, repo: &Repository, request: FilterRequest<'_>) -> puregit::Result<Smudge> {
        let key = request.command;
        if !self.drivers.contains_key(key) {
            let process = match Process::start(repo, key) {
                Ok(process) => process,
                Err(e) => {
                    eprintln!("error: external filter '{key}' failed: {e:?}");
                    return Ok(Smudge::Unavailable);
                }
            };
            self.drivers.insert(
                key.to_owned(),
                Driver {
                    process,
                    pending: Default::default(),
                    available: Default::default(),
                    delayed: false,
                },
            );
        }
        let driver = self.drivers.get_mut(key).unwrap();
        match driver
            .process
            .apply(true, request.path, request.input, true)
        {
            Ok(Smudge::Delayed) => {
                driver.pending.insert(request.path.to_owned());
                driver.delayed = true;
                Ok(Smudge::Delayed)
            }
            Ok(other) => Ok(other),
            Err(e) => {
                eprintln!("error: external filter '{key}' failed: {e:?}");
                let _ = driver.process.child.kill();
                self.drivers.remove(key);
                Ok(Smudge::Unavailable)
            }
        }
    }

    fn next_available(&mut self) -> puregit::Result<Option<SmudgeCompletion>> {
        while let Some(mut entry) = self.drivers.first_entry() {
            match entry.get_mut().next() {
                Ok(Some(done)) => return Ok(Some(done)),
                Ok(None) => (),
                Err(e) => {
                    eprintln!("error: delayed filter '{}' failed: {e:?}", entry.key());
                    let _ = entry.get_mut().process.child.kill();
                }
            }
            entry.remove();
        }
        Ok(None)
    }
}
