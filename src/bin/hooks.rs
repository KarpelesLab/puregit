//! On-disk Git hooks. Only the CLI opts in, after repository discovery and
//! ownership checks. Never use a checkout as a source of executable hooks.
use super::*;
use oscall::{
    AsHandle,
    process::{Command, Stdio},
};
use std::ffi::{OsStr, OsString};

mod receive;
pub(super) use receive::receiving;

#[derive(Clone)]
pub(super) struct Hooks<'r> {
    repo: &'r Repository,
    root: &'r Path,
    receiving: bool,
    dir: PathBuf,
    env: BTreeMap<OsString, OsString>,
}

impl<'r> Hooks<'r> {
    pub(super) fn new(repo: &'r Repository) -> Result<Self, Fail> {
        Self::at(repo, false)
    }

    fn at(repo: &'r Repository, receiving: bool) -> Result<Self, Fail> {
        let root = if receiving {
            repo.git_dir()
        } else {
            repo.work_tree().unwrap_or(repo.git_dir())
        };
        let config = repo.effective_config()?;
        let dir = match config.get("core", None, "hooksPath") {
            Some(value) if value.starts_with("~/") => PathBuf::from(
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .ok_or("cannot expand hooksPath without a home directory")?,
            )
            .join(&value[2..]),
            Some(value) => root.join(value),
            None => repo.common_dir().join("hooks"),
        };
        Ok(Self {
            repo,
            root,
            receiving,
            dir,
            env: BTreeMap::new(),
        })
    }

    pub(super) fn relative<'a>(&self, path: &'a Path) -> &'a Path {
        path.strip_prefix(self.root).unwrap_or(path)
    }

    pub(super) fn set(&mut self, key: &str, value: impl Into<OsString>) {
        self.env.insert(key.into(), value.into());
    }

    pub(super) fn commit(&mut self, author: &Signature, editing: bool) {
        self.set("GIT_AUTHOR_NAME", os_path(&author.name));
        self.set("GIT_AUTHOR_EMAIL", os_path(&author.email));
        self.set(
            "GIT_AUTHOR_DATE",
            format!("@{} {}", author.time, lossy(&author.tz)),
        );
        if !editing {
            self.set("GIT_EDITOR", ":");
        }
    }

    pub(super) fn index(&mut self, path: &Path) {
        self.set(
            "GIT_INDEX_FILE",
            path.strip_prefix(self.root).unwrap_or(path),
        );
    }

    fn find(&self, name: &str) -> Result<Option<PathBuf>, Fail> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err("invalid hook name".into());
        }
        self.program(&self.dir.join(name))
    }

    fn program(&self, path: &Path) -> Result<Option<PathBuf>, Fail> {
        let meta = match oscall::fs::metadata(path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => return Ok(None),
            Err(e)
                if matches!(
                    e.kind(),
                    oscall::ErrorKind::NotFound | oscall::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(format!("cannot check hook '{}': {e}", path.display()).into()),
        };
        if cfg!(unix) && meta.permissions().mode() & 0o111 == 0 {
            if advice(self.repo, "ignoredHook")? {
                eprintln!(
                    "hint: The '{}' hook was ignored because it's not set as executable.\nhint: You can disable this warning with `git config set advice.ignoredHook false`.",
                    path.strip_prefix(self.root).unwrap_or(path).display()
                );
            }
            return Ok(None);
        }
        let real = discovery::real_path(path)?;
        if let Some(tree) = self.repo.work_tree() {
            let root = discovery::real_path(tree)?;
            if real.starts_with(&root) && !real.starts_with(root.join(".git")) {
                return Err(format!(
                    "refusing to run hook '{}' from the work tree",
                    path.display()
                )
                .into());
            }
        }
        Ok(Some(real))
    }

    pub(super) fn monitor_path(&self, configured: &str) -> Option<PathBuf> {
        let path = self.root.join(configured);
        self.program(&path).ok().flatten()
    }

    pub(super) fn installed(&self, name: &str) -> Result<bool, Fail> {
        self.find(name).map(|p| p.is_some())
    }

    /// Returns true when the hook ran. Its stdout belongs on stderr, never
    /// mixed into porcelain output or a protocol stream.
    pub(super) fn run(
        &self,
        name: &str,
        args: &[&OsStr],
        input: Option<&[u8]>,
    ) -> Result<bool, Fail> {
        let Some(program) = self.find(name)? else {
            return Ok(false);
        };
        let mut env: BTreeMap<_, _> = std::env::vars_os().collect();
        if self.receiving {
            env.retain(|key, _| {
                let key = key.to_string_lossy().to_ascii_uppercase();
                !key.starts_with("GIT_PUSH_OPTION_")
                    && !key.starts_with("GIT_PUSH_CERT")
                    && !matches!(
                        key.as_str(),
                        "GIT_COMMON_DIR"
                            | "GIT_WORK_TREE"
                            | "GIT_PREFIX"
                            | "GIT_INDEX_FILE"
                            | "GIT_OBJECT_DIRECTORY"
                            | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                            | "GIT_QUARANTINE_PATH"
                            | "GIT_NAMESPACE"
                            | "GIT_SHALLOW_FILE"
                    )
            });
            env.insert("GIT_DIR".into(), ".".into());
        } else {
            env.insert(
                "GIT_PREFIX".into(),
                os_path(&Cwd::of(self.repo)?.prefix).into_os_string(),
            );
            for (key, path) in [
                ("GIT_DIR", self.repo.git_dir()),
                ("GIT_COMMON_DIR", self.repo.common_dir()),
                ("GIT_WORK_TREE", self.root),
            ] {
                if std::env::var_os(key).is_some() {
                    env.insert(key.into(), path.into());
                }
            }
        }
        env.extend(self.env.clone());
        let env = global::environment(env);
        let (reader, writer) = match input {
            Some(_) => {
                let (r, w) = oscall::io::pipe().map_err(|e| e.to_string())?;
                (Some(r), Some(w))
            }
            None => (None, None),
        };
        std::io::stdout().flush()?;
        let mut child = Command::new(program.as_path())
            .args(args)
            .current_dir(self.root)
            .env(&env)
            .stdin(
                reader
                    .as_ref()
                    .map_or(Stdio::Null, |r| Stdio::Handle(r.as_handle())),
            )
            .stdout(oscall::io::stderr().map_or(Stdio::Null, Stdio::Handle))
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
        drop(reader);
        let sent = if let (Some(w), Some(mut data)) = (writer, input) {
            loop {
                if data.is_empty() {
                    break Ok(());
                }
                match oscall::io::write(&w, data) {
                    Ok(0) => break Err("unable to write hook input".to_string()),
                    Ok(n) => data = &data[n..],
                    Err(e) if e.kind() == oscall::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == oscall::ErrorKind::BrokenPipe => break Ok(()),
                    Err(e) => break Err(e.to_string()),
                }
            }
        } else {
            Ok(())
        };
        let status = loop {
            match child.wait() {
                Err(e) if e.kind() == oscall::ErrorKind::Interrupted => continue,
                result => break result.map_err(|e| e.to_string())?,
            }
        };
        sent?;
        if !status.success() {
            return Err(Fail::Code(status.code().unwrap_or(1) as u8, String::new()));
        }
        Ok(true)
    }

    pub(super) fn check(
        &self,
        name: &str,
        args: &[&OsStr],
        input: Option<&[u8]>,
    ) -> Result<bool, Fail> {
        self.run(name, args, input).map_err(|e| match e {
            Fail::Code(_, msg) => Fail::Code(1, msg),
            other => other,
        })
    }

    pub(super) fn notify(&self, name: &str, args: &[&OsStr], input: Option<&[u8]>) {
        if let Err(Fail::Fatal(msg)) = self.run(name, args, input) {
            eprintln!("warning: {msg}");
        }
    }
}

pub(super) fn checkout(repo: &Repository, old: Option<ObjectId>, branch: bool) -> CmdResult {
    let zero = ObjectId::zero(repo.algo());
    let old = old.unwrap_or(zero).to_hex();
    let new = repo.head_id().unwrap_or(zero).to_hex();
    let flag = if branch { "1" } else { "0" };
    Hooks::new(repo)?.check(
        "post-checkout",
        &[old.as_ref(), new.as_ref(), flag.as_ref()],
        None,
    )?;
    Ok(())
}

pub(super) fn command(args: &[String]) -> CmdResult {
    const SYN: &str = "run [--ignore-missing] [--to-stdin=<path>] <hook-name> [-- <hook-args>]";
    let repo = open_here()?;
    let hooks = Hooks::new(&repo)?;
    let mut args = args.iter().map(String::as_str);
    if args.next() != Some("run") {
        return Err(usage("hook", SYN));
    }
    let mut ignore = false;
    let mut file = None;
    let name = loop {
        match args.next().ok_or_else(|| usage("hook", SYN))? {
            "--ignore-missing" => ignore = true,
            "--allow-unknown-hook-name" => (),
            "--to-stdin" => file = Some(args.next().ok_or_else(|| usage("hook", SYN))?),
            v if v.starts_with("--to-stdin=") => file = Some(&v[11..]),
            v if v.starts_with('-') => return Err(unknown_option("hook", v, SYN)),
            name => break name,
        }
    };
    if args.next().is_some_and(|v| v != "--") {
        return Err(usage("hook", SYN));
    }
    let args: Vec<_> = args.map(OsStr::new).collect();
    let input = if let Some(path) = file {
        let path = std::env::current_dir()?.join(path);
        let dir = WorkDir::open(path.parent().ok_or("missing hook input")?)?;
        Some(
            dir.read_file(&path_bytes(Path::new(
                path.file_name().ok_or("missing hook input")?,
            )))?
            .ok_or("missing hook input")?,
        )
    } else {
        None
    };
    if !hooks.run(name, &args, input.as_deref())? && !ignore {
        return Err(Fail::Code(
            1,
            format!("error: cannot find a hook named {name}"),
        ));
    }
    Ok(())
}
