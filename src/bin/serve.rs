//! Git's pack services over standard input and output.
use super::*;
use puregit::server;
use puregit::transport::Service;
use std::io::{self, Read};

struct Stdio<'a> {
    input: io::StdinLock<'a>,
    output: io::StdoutLock<'a>,
}

impl Stdio<'_> {
    fn open() -> Self {
        Self {
            input: io::stdin().lock(),
            output: io::stdout().lock(),
        }
    }
}

impl Read for Stdio<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.input.read(buf)
    }
}
impl Write for Stdio<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.output.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

fn open(path: &Path, strict: bool) -> Result<Repository, Fail> {
    let mut path = path.to_owned();
    let mut found = Location::at(&path)?;
    if !strict && found.is_none() {
        let mut name = path.as_os_str().to_owned();
        name.push(".git");
        if let Some(location) = Location::at(&name)? {
            path = name.into();
            found = Some(location);
        }
    }
    let location = found.ok_or_else(|| {
        format!(
            "'{}' does not appear to be a git repository",
            path.display()
        )
    })?;
    check_owner(&location, &path)?;
    Ok(hooks::receiving(Repository::open_at(location)?))
}

fn protocol(value: &str) -> u8 {
    value
        .split(':')
        .filter_map(|v| match v {
            "version=2" => Some(2),
            "version=1" => Some(1),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

pub(super) fn pack(command: &str, args: &[String]) -> CmdResult {
    let upload = command == "upload-pack";
    let usage = || usage(command, "[--stateless-rpc] [--advertise-refs] <directory>");
    let (mut strict, mut stateless, mut advertise) = (false, false, false);
    let mut path = None;
    let mut options = true;
    for arg in args {
        match arg.as_str() {
            "--strict" if upload && options => strict = true,
            "--stateless-rpc" if options => stateless = true,
            "--advertise-refs" | "--http-backend-info-refs" if options => advertise = true,
            "--quiet" | "-q" if options => (),
            "--" if options => options = false,
            s if options && s.starts_with('-') => return Err(usage()),
            s if path.is_none() => path = Some(Path::new(s)),
            _ => return Err(usage()),
        }
    }
    let repo = open(path.ok_or_else(usage)?, strict)?;
    let version = protocol(&std::env::var("GIT_PROTOCOL").unwrap_or_default());
    let mut stream = Stdio::open();
    if advertise {
        let data = if upload && version == 2 {
            server::v2_capability_advertisement(&repo)?
        } else {
            if version == 1 {
                stream.write_all(b"000eversion 1\n")?;
            }
            if upload {
                server::advertise_refs(
                    &repo,
                    Service::UploadPack,
                    server::UPLOAD_PACK_CAPABILITIES,
                )?
            } else {
                server::advertise_refs(
                    &repo,
                    Service::ReceivePack,
                    server::RECEIVE_PACK_CAPABILITIES,
                )?
            }
        };
        stream.write_all(&data)?;
    } else if stateless && !upload {
        let result = server::receive_pack_from(
            &repo,
            &mut stream.input,
            None,
            server::http::DEFAULT_MAX_BODY as u64,
            &|_| Ok(()),
            &|_| {},
        )?;
        stream.write_all(&result)?;
    } else if stateless {
        let mut data = Vec::new();
        let limit = 4 * 1024 * 1024;
        stream
            .input
            .by_ref()
            .take(limit as u64 + 1)
            .read_to_end(&mut data)?;
        if data.len() > limit {
            return Err("request exceeds size limit".into());
        }
        upload_response(&repo, version, &data, &mut stream)?;
    } else if upload {
        server::serve_upload_pack_stream(&repo, &mut stream, version)?;
    } else {
        server::serve_receive_pack_stream(&repo, &mut stream, &|_| Ok(()))?;
    }
    stream.flush()?;
    Ok(())
}

/// Only serve directories below a configured export root. Remote names
/// cannot name an absolute filesystem path, traverse parent directories,
/// select a linked worktree, or redirect through a symlink or gitfile.
struct Exports {
    root: PathBuf,
    all: bool,
    allowed: Vec<PathBuf>,
    strict: bool,
}

impl Exports {
    fn resolve(&self, request: &str) -> Option<Repository> {
        let name = request.strip_prefix('/')?;
        if name.contains(['\\', ':', '\0', '\n', '\r'])
            || name
                .split('/')
                .any(|p| matches!(p, "" | "." | "..") || p.ends_with(['.', ' ']))
        {
            return None;
        }
        self.repository(name).or_else(|| {
            if self.strict {
                None
            } else {
                self.repository(&format!("{name}.git"))
            }
        })
    }

    fn repository(&self, name: &str) -> Option<Repository> {
        let root = WorkDir::open(&self.root).ok()?;
        let path = self.root.join(name);
        if !self.allowed.is_empty()
            && !self.allowed.iter().any(|dir| {
                if self.strict {
                    dir == &path
                } else {
                    path.starts_with(dir)
                }
            })
        {
            return None;
        }
        if root.kind(name.as_bytes()).ok()?? != FileType::Directory {
            return None;
        }
        let dir = WorkDir::open(&path).ok()?;
        let gitdir = match dir.kind(b".git").ok()? {
            Some(FileType::Directory) => path.join(".git"),
            None => path.clone(),
            _ => return None,
        };
        let git = WorkDir::open(&gitdir).ok()?;
        if git.kind(b"commondir").ok()?.is_some()
            || (!self.all && git.kind(b"git-daemon-export-ok").ok()? != Some(FileType::File))
        {
            return None;
        }
        let location = Location::at(&path).ok()??;
        if location.gitfile().is_some()
            || location.git_dir() != gitdir
            || location.common_dir() != gitdir
        {
            return None;
        }
        check_owner(&location, &path).ok()?;
        Repository::open_at(location).ok().map(hooks::receiving)
    }
}

pub(super) fn daemon(args: &[String]) -> CmdResult {
    use server::daemon::{Daemon, DaemonRequest, serve_connection};
    let usage = || {
        usage(
            "daemon",
            "[--listen=<address>] [--port=<port>] [--base-path=<path>] [--export-all] [<directory>...]",
        )
    };
    let mut host = "127.0.0.1";
    let mut port = 9418u16;
    let mut root = None;
    let (mut all, mut strict, mut inetd, mut verbose) = (false, false, false, false);
    let (mut upload, mut receive) = (true, false);
    let mut workers = 8usize;
    let mut allowed = Vec::new();
    for arg in args {
        match arg.split_once('=').unwrap_or((arg, "")) {
            ("--listen", s) => host = s,
            ("--port", s) => port = s.parse().map_err(|_| usage())?,
            ("--max-connections", s) => workers = s.parse().map_err(|_| usage())?,
            ("--base-path", s) => root = Some(PathBuf::from(s).canonicalize()?),
            ("--enable", "receive-pack") => receive = true,
            ("--disable", "receive-pack") => receive = false,
            ("--enable", "upload-pack") => upload = true,
            ("--disable", "upload-pack") => upload = false,
            ("--strict-paths", _) => strict = true,
            ("--export-all", _) => all = true,
            ("--inetd", _) => inetd = true,
            ("--verbose", _) => verbose = true,
            ("--reuseaddr", _) => (),
            (s, _) if s.starts_with('-') => return Err(usage()),
            _ => allowed.push(PathBuf::from(arg).canonicalize()?),
        }
    }
    let root = match root {
        Some(path) => path,
        None if !allowed.is_empty() && cfg!(unix) => PathBuf::from("/"),
        None => std::env::current_dir()?.canonicalize()?,
    };
    let exports = Exports {
        root,
        all,
        allowed,
        strict,
    };
    let resolve = |req: &DaemonRequest| {
        let enabled = match req.service {
            Service::ReceivePack => receive,
            Service::UploadPack => upload,
        };
        if !enabled {
            return None;
        }
        let repo = exports.resolve(&req.path)?;
        let key = if req.service == Service::UploadPack {
            "uploadpack"
        } else {
            "receivepack"
        };
        if repo.config().ok()?.get_bool("daemon", None, key) == Some(false) {
            return None;
        }
        Some(repo)
    };
    if inetd {
        return Ok(serve_connection(Stdio::open(), resolve)?);
    }
    let daemon = Daemon::bind((host, port))?;
    if verbose {
        eprintln!("Listening on {}", daemon.local_addr()?);
    }
    Ok(daemon.serve_concurrent(workers, resolve)?)
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

fn response(status: u16, content_type: &str, body: &[u8], head: bool) -> CmdResult {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        _ => "Internal Server Error",
    };
    let mut out = io::stdout().lock();
    write!(
        out,
        "Status: {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache, max-age=0, must-revalidate\r\n\r\n",
        body.len()
    )?;
    if !head {
        out.write_all(body)?;
    }
    out.flush()?;
    Ok(())
}

fn upload_response(
    repo: &Repository,
    version: u8,
    body: &[u8],
    out: &mut impl Write,
) -> puregit::Result<()> {
    if version == 2 {
        server::serve_v2_upload_pack_to(repo, body, out)
    } else {
        server::upload_pack_to(repo, body, out)
    }
}

// Defer success headers until the service has accepted the request.
// CGI delimits a streamed result at EOF, without a Content-Length.
struct CgiOutput<W> {
    out: W,
    started: bool,
}
impl<W: Write> Write for CgiOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.started {
            self.started = true;
            self.out.write_all(b"Status: 200 OK\r\nContent-Type: application/x-git-upload-pack-result\r\nCache-Control: no-cache, max-age=0, must-revalidate\r\n\r\n")?;
        }
        self.out.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub(super) fn http_backend(args: &[String]) -> CmdResult {
    use server::http::{ServerConfig, handle_http_with_version};
    if !args.is_empty() {
        return Err(usage("http-backend", ""));
    }
    let method = env("REQUEST_METHOD");
    let head = method == "HEAD";
    let reject = |code| response(code, "text/plain", b"", head);
    let path = env("PATH_INFO");
    let Some((repository, endpoint)) = ["/info/refs", "/git-upload-pack", "/git-receive-pack"]
        .into_iter()
        .find_map(|suffix| path.strip_suffix(suffix).map(|name| (name, suffix)))
    else {
        return reject(404);
    };
    if !matches!(
        (method.as_str(), endpoint),
        ("GET" | "HEAD", "/info/refs") | ("POST", "/git-upload-pack" | "/git-receive-pack")
    ) {
        return reject(405);
    }
    let Some(root) = std::env::var_os("GIT_PROJECT_ROOT").filter(|s| !s.is_empty()) else {
        return reject(404);
    };
    let exports = Exports {
        root: PathBuf::from(root).canonicalize()?,
        all: std::env::var_os("GIT_HTTP_EXPORT_ALL").is_some(),
        allowed: Vec::new(),
        strict: false,
    };
    let Some(repo) = exports.resolve(repository) else {
        return reject(404);
    };
    let config = repo.config()?;
    let policy = ServerConfig {
        allow_upload: config.get_bool("http", None, "uploadpack") != Some(false),
        allow_receive: config
            .get_bool("http", None, "receivepack")
            .unwrap_or_else(|| !env("REMOTE_USER").is_empty()),
        ..ServerConfig::default()
    };
    let mut body = Vec::new();
    if method == "POST" {
        if endpoint == "/git-receive-pack" && !policy.allow_receive
            || endpoint == "/git-upload-pack" && !policy.allow_upload
        {
            return reject(403);
        }
        let encoding = env("HTTP_CONTENT_ENCODING");
        if env("CONTENT_TYPE") != format!("application/x-{}-request", &endpoint[1..])
            || !matches!(encoding.as_str(), "" | "gzip" | "x-gzip" | "identity")
        {
            return reject(415);
        }
        let length = env("CONTENT_LENGTH");
        let limit = if length.is_empty() {
            policy.max_body + 1
        } else {
            let Ok(n) = length.parse::<usize>() else {
                return reject(400);
            };
            if n > policy.max_body {
                return reject(413);
            }
            n
        };
        let length = (!length.is_empty()).then_some(limit as u64);
        let compressed = matches!(encoding.as_str(), "gzip" | "x-gzip");
        let mut input = io::stdin().lock();
        let mut gzip;
        let (reader, expected): (&mut dyn Read, _) = if compressed {
            gzip = Some(server::http::GzipBody::new(
                input,
                length,
                policy.max_body as u64,
            ));
            (gzip.as_mut().unwrap(), None)
        } else {
            gzip = None;
            (&mut input, length)
        };
        if endpoint == "/git-receive-pack" {
            let report = server::receive_pack_from(
                &repo,
                reader,
                expected,
                policy.max_body as u64,
                &|_| Ok(()),
                &|_| {},
            );
            return match report {
                Ok(bytes) if gzip.as_ref().is_none_or(|r| r.complete()) => {
                    response(200, "application/x-git-receive-pack-result", &bytes, false)
                }
                _ => reject(400),
            };
        }
        let limit = expected.unwrap_or(policy.max_body as u64 + 1);
        if reader.take(limit).read_to_end(&mut body).is_err()
            || expected.is_some_and(|size| body.len() as u64 != size)
        {
            return reject(400);
        }
        if body.len() > policy.max_body {
            return reject(413);
        }
        if endpoint == "/git-upload-pack" {
            let mut cgi = CgiOutput {
                out: io::BufWriter::new(io::stdout().lock()),
                started: false,
            };
            let v = protocol(&env("HTTP_GIT_PROTOCOL"));
            if upload_response(&repo, v, &body, &mut cgi).is_err() {
                if !cgi.started {
                    drop(cgi);
                    return reject(500);
                }
                return Err("upload-pack stream interrupted".into());
            }
            if !cgi.started {
                drop(cgi);
                return response(200, "application/x-git-upload-pack-result", &[], false);
            }
            cgi.flush()?;
            return Ok(());
        }
    }
    let result = handle_http_with_version(
        &repo,
        &policy,
        if head { "GET" } else { &method },
        endpoint,
        &env("QUERY_STRING"),
        &body,
        &env("HTTP_GIT_PROTOCOL"),
    );
    response(result.status, &result.content_type, &result.body, head)
}
