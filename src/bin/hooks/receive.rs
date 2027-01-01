//! Git receive hooks run from the target git directory. A private object
//! directory gives external programs the same view as a Rust callback.
use super::*;
use puregit::client::{ReceiveHooks, TransactionPhase};
use puregit::protocol::RefUpdateCommand;
use std::cell::OnceCell;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) fn receiving(mut repo: Repository) -> Repository {
    repo.set_receive_hooks(Some(|repo| {
        let hooks = Hooks::at(repo, true)
            .map_err(|_| puregit::Error::Config("cannot set up receive hooks".into()))?;
        Ok(Box::new(Receive {
            hooks,
            incoming: OnceCell::new(),
        }))
    }));
    repo
}

struct Receive<'r> {
    hooks: Hooks<'r>,
    incoming: OnceCell<Incoming>,
}

struct Incoming {
    objects: WorkDir,
    name: String,
    path: PathBuf,
    alternate: PathBuf,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        let _ = self.objects.remove_dir_all(self.name.as_bytes());
    }
}

impl Incoming {
    fn stage(repo: &Repository, ids: &[ObjectId]) -> Result<Self, Fail> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let alternate = discovery::real_path(repo.git_path("objects"))?;
        let objects = WorkDir::open(&alternate)?;
        let name = loop {
            let name = format!(
                "incoming-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match objects.root().create_dir(name.as_bytes(), 0o700) {
                Ok(()) => break name,
                Err(e) if e.kind() == oscall::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string().into()),
            }
        };
        let path = alternate.join(&name);
        let incoming = Self {
            objects,
            name,
            path,
            alternate,
        };
        let loose =
            puregit::odb::LooseOdb::new(puregit::vfs::StdFs::new(&incoming.path), repo.algo());
        for id in ids {
            let (kind, data) = repo.objects().read(id)?;
            if loose.write(kind, &data)? != *id {
                return Err("invalid quarantined object".into());
            }
        }
        Ok(incoming)
    }
}

fn lines<'a>(commands: impl IntoIterator<Item = &'a RefUpdateCommand>) -> Vec<u8> {
    let mut data = Vec::new();
    for cmd in commands {
        writeln!(&mut data, "{} {} {}", cmd.old, cmd.new, cmd.name).unwrap();
    }
    data
}

fn options(hooks: &mut Hooks<'_>, options: Option<&[Vec<u8>]>) {
    let values = options.unwrap_or_default();
    hooks.set("GIT_PUSH_OPTION_COUNT", values.len().to_string());
    for (i, value) in values.iter().enumerate() {
        hooks.set(&format!("GIT_PUSH_OPTION_{i}"), os_path(value));
    }
}

fn declined(name: &str, err: Fail) -> String {
    if let Fail::Fatal(msg) = err {
        eprintln!("error: {msg}");
    }
    format!("{name} declined")
}

impl Receive<'_> {
    fn inspecting(&self) -> Hooks<'_> {
        let mut hooks = self.hooks.clone();
        if let Some(dir) = self.incoming.get() {
            hooks.set("GIT_OBJECT_DIRECTORY", &dir.path);
            hooks.set("GIT_QUARANTINE_PATH", &dir.path);
            hooks.set("GIT_ALTERNATE_OBJECT_DIRECTORIES", &dir.alternate);
        }
        hooks
    }
}

impl ReceiveHooks for Receive<'_> {
    fn pre_receive(
        &self,
        commands: &[RefUpdateCommand],
        ids: &[ObjectId],
        opts: Option<&[Vec<u8>]>,
    ) -> Result<(), String> {
        let installed = self
            .hooks
            .installed("pre-receive")
            .map_err(|e| declined("pre-receive hook", e))?;
        if (installed
            || self
                .hooks
                .installed("update")
                .map_err(|e| declined("hook", e))?
            || self
                .hooks
                .installed("reference-transaction")
                .map_err(|e| declined("reference-transaction hook", e))?)
            && commands.iter().any(|cmd| !cmd.new.is_zero())
        {
            let incoming =
                Incoming::stage(self.hooks.repo, ids).map_err(|e| declined("quarantine", e))?;
            let _ = self.incoming.set(incoming);
        }
        if installed {
            let mut hooks = self.inspecting();
            options(&mut hooks, opts);
            hooks
                .check("pre-receive", &[], Some(&lines(commands)))
                .map_err(|e| declined("pre-receive hook", e))?;
        }
        Ok(())
    }

    fn update(&self, cmd: &RefUpdateCommand) -> Result<(), String> {
        self.inspecting()
            .check(
                "update",
                &[
                    cmd.name.as_ref(),
                    cmd.old.to_hex().as_ref(),
                    cmd.new.to_hex().as_ref(),
                ],
                None,
            )
            .map_err(|e| declined("hook", e))?;
        Ok(())
    }

    fn transaction(
        &self,
        phase: TransactionPhase,
        commands: &[&RefUpdateCommand],
    ) -> Result<(), String> {
        let state = match phase {
            TransactionPhase::Preparing => "preparing",
            TransactionPhase::Prepared => "prepared",
            TransactionPhase::Committed => "committed",
            TransactionPhase::Aborted => "aborted",
        };
        if self
            .hooks
            .installed("reference-transaction")
            .map_err(|e| declined("reference-transaction hook", e))?
        {
            let hooks = match phase {
                TransactionPhase::Committed => self.hooks.clone(),
                _ => self.inspecting(),
            };
            hooks
                .check(
                    "reference-transaction",
                    &[state.as_ref()],
                    Some(&lines(commands.iter().copied())),
                )
                .map_err(|e| declined("reference-transaction hook", e))?;
        }
        Ok(())
    }

    fn post_receive(&self, commands: &[&RefUpdateCommand], opts: Option<&[Vec<u8>]>) {
        let mut hooks = self.hooks.clone();
        options(&mut hooks, opts);
        hooks.notify("post-receive", &[], Some(&lines(commands.iter().copied())));
        let names: Vec<_> = commands.iter().map(|c| OsStr::new(&c.name)).collect();
        self.hooks.notify("post-update", &names, None);
    }
}
