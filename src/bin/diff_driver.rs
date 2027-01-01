//! Reusable per-driver diff settings. Attribute lookups are batched by Differ.
use super::*;
use regex::bytes::Regex;

#[derive(Default)]
pub(super) struct Driver {
    pub binary: Option<bool>,
    pub textconv: Option<String>,
    cache: Option<String>,
    pub command: Option<String>,
    pub trust_exit_code: bool,
    pub word_regex: Option<String>,
    headings: Vec<(bool, Regex)>,
}

impl Driver {
    pub fn binary(value: bool) -> Self {
        Self {
            binary: Some(value),
            ..Self::default()
        }
    }
    pub fn load(repo: &Repository, name: &str) -> Result<Self, Fail> {
        let config = repo.effective_config()?;
        let get = |key| config.get("diff", Some(name), key);
        let binary = get("binary").and_then(status_bool);
        let (patterns, syntax) = if let Some(patterns) = get("xfuncname") {
            (patterns, search::Syntax::Extended)
        } else if let Some(patterns) = get("funcname") {
            (patterns, search::Syntax::Basic)
        } else {
            (builtin(name), search::Syntax::Extended)
        };
        let mut headings = Vec::new();
        for pattern in patterns.lines() {
            let exclude = pattern.starts_with('!');
            let re = syntax.compile(pattern.trim_start_matches('!'), false)?;
            headings.push((exclude, re));
        }
        Ok(Self {
            binary,
            headings,
            word_regex: get("wordregex").map(str::to_owned),
            textconv: get("textconv").map(str::to_owned),
            cache: (get("cachetextconv").and_then(status_bool) == Some(true))
                .then(|| format!("refs/notes/textconv/{name}")),
            command: get("command").map(str::to_owned),
            trust_exit_code: get("trustExitCode").and_then(status_bool) == Some(true),
        })
    }

    pub fn hunks(&self, old: &[u8], new: &[u8], options: &puregit::diff::HunkOptions) -> Vec<u8> {
        if self.headings.is_empty() {
            return puregit::diff::hunks(old, new, options);
        }
        puregit::diff::hunks_with_heading(old, new, options, |line| self.heading(line))
    }

    pub fn heading<'a>(&self, line: &'a [u8]) -> Option<&'a [u8]> {
        if self.headings.is_empty() {
            return matches!(line.first(),Some(b) if b.is_ascii_alphabetic() || b"_$".contains(b))
                .then_some(line);
        }
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        for (exclude, re) in &self.headings {
            if let Some(caps) = re.captures(line) {
                if *exclude {
                    return None;
                }
                return caps.get(1).or_else(|| caps.get(0)).map(|m| m.as_bytes());
            }
        }
        None
    }
}

// Capture only the declaration so indentation inside an impl or class is omitted.
fn builtin(name: &str) -> &'static str {
    match name {
        "rust" => {
            r#"^[ \t]*((?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const|default|extern(?:\s+"[^"]*")?)\s+)*(?:fn|struct|enum|union|trait|mod|impl|macro_rules!|type)\b.*)"#
        }
        "python" => r"^[ \t]*((?:class|(?:async[ \t]+)?def)[ \t]+.*)",
        "go" => r"^((?:func|type)[ \t].*)",
        "ruby" => r"^[ \t]*((?:class|module|def)[ \t]+.*)",
        "markdown" => r"^(#{1,6}[ \t]+.*)",
        "html" => r"^[ \t]*(<[hH][1-6]\b.*)",
        "tex" => r"^(\\(?:part|chapter|(?:sub)*section|(?:sub)?paragraph)\*?\{.*)",
        "bash" => {
            r"^[ \t]*((?:function[ \t]+[A-Za-z_][A-Za-z_0-9]*.*|[A-Za-z_][A-Za-z_0-9]*[ \t]*\(\).*))"
        }
        "cpp" | "java" | "csharp" | "php" => {
            r"!^[ \t]*(?:if|while|for|switch|catch|return|else|throw)\b
^[ \t]*((?:.*\b(?:struct|class|interface|enum|namespace|trait)[ \t]+.*|[a-zA-Z_$][^;=]*\([^;]*))$"
        }
        _ => "",
    }
}

use external::Scratch;
use std::ffi::OsString;

fn convert(repo: &Repository, command: &str, bytes: &[u8]) -> Result<Vec<u8>, Fail> {
    let words = editor::words(command)?;
    let (program, args) = words.split_first().ok_or("empty textconv command")?;
    let file = Scratch::new(repo, bytes)?;
    let mut args: Vec<OsString> = args.iter().map(Into::into).collect();
    args.push(file.path.clone().into());
    let (ok, text) = external::run(repo, program, &args, &[])?;
    if !ok {
        return Err(format!("unable to read files through textconv '{command}'").into());
    }
    Ok(text)
}

use puregit::notes::Notes;

/// Git stores a textconv cache as a parentless notes commit whose
/// entire message is the command. A changed command invalidates all
/// entries. Keep one snapshot per active driver and publish once.
pub(super) struct TextCache<'r> {
    repo: &'r Repository,
    expected: Expected,
    command: String,
    notes: Option<Notes<'r>>,
    dirty: bool,
}

impl<'r> TextCache<'r> {
    fn open(repo: &'r Repository, name: &str, command: &str) -> Option<Self> {
        let tip = match repo.refs().lookup(name) {
            Ok(Reference::Direct(id)) => Some(id),
            Err(puregit::Error::NotFound(_)) => None,
            _ => return None,
        };
        let valid = match tip {
            Some(id) => read_commit(repo, &id).ok()?.message == command.as_bytes(),
            None => false,
        };
        let notes = Notes::at(repo, name, tip.filter(|_| valid)).ok()?;
        Some(Self {
            repo,
            expected: tip.map_or(Expected::Missing, Expected::from),
            command: command.into(),
            notes: Some(notes),
            dirty: false,
        })
    }

    fn publish(&mut self) -> CmdResult {
        if !self.dirty {
            return Ok(());
        }
        let notes = self.notes.take().unwrap();
        let name = notes.name().to_owned();
        let id = notes.write_commit(
            Vec::new(),
            ident(self.repo, "AUTHOR")?,
            ident(self.repo, "COMMITTER")?,
            self.command.as_bytes().to_vec(),
        )?;
        self.repo
            .refs()
            .update_if(&name, &Reference::Direct(id), &self.expected)?;
        Ok(())
    }
}

impl Drop for TextCache<'_> {
    fn drop(&mut self) {
        // Read-only repositories and concurrent cache writers are fine.
        if !std::thread::panicking() {
            let _ = self.publish();
        }
    }
}

pub(super) fn textconv(repo: &Repository, path: &[u8], data: Vec<u8>) -> Result<Vec<u8>, Fail> {
    let differ = Differ::new(repo, DiffOpts::plumbing(repo)?);
    differ.load_attributes(std::iter::once(path))?;
    differ.convert_blob(path, data, true)
}

impl Differ<'_> {
    pub(super) fn convert_blob(
        &self,
        path: &[u8],
        data: Vec<u8>,
        stored: bool,
    ) -> Result<Vec<u8>, Fail> {
        let attrs = self.attributes.borrow();
        let Some(driver) = attrs.get(path) else {
            return Ok(data);
        };
        let Some(command) = driver.textconv.as_deref() else {
            return Ok(data);
        };
        let Some(name) = driver.cache.as_deref().filter(|_| stored) else {
            return convert(self.repo, command, &data);
        };
        let mut caches = self.text_caches.borrow_mut();
        let Some(cache) = caches
            .entry(name.to_owned())
            .or_insert_with(|| TextCache::open(self.repo, name, command))
        else {
            return convert(self.repo, command, &data);
        };
        // Hash the actual content. A replace ref can give a requested
        // object a different blob's contents.
        let key = puregit::hash::hash_object(self.repo.algo(), ObjectType::Blob, &data);
        let notes = cache.notes.as_mut().unwrap();
        if let Ok(Some(hit)) = notes.read(&key) {
            return Ok(hit);
        }
        let result = convert(self.repo, command, &data)?;
        cache.dirty |= notes.set(key, &result).is_ok();
        Ok(result)
    }

    pub(super) fn display_binary(&self, path: &[u8], data: &[u8]) -> bool {
        if self.opts.textconv
            && self
                .attributes
                .borrow()
                .get(path)
                .is_some_and(|d| d.textconv.is_some())
        {
            return false;
        }
        self.is_binary(path, data)
    }

    pub(super) fn display_contents(&self, change: &Change) -> Result<(Vec<u8>, Vec<u8>), Fail> {
        let (mut old, mut new) = self.contents(change)?;
        if self.opts.textconv {
            for (path, side, data, stored) in [
                (change.old_path(), change.old, &mut old, true),
                (&change.path, change.new, &mut new, change.content.is_none()),
            ] {
                if side.is_some_and(|s| s.0 & 0o170000 == 0o100000) {
                    *data = self.convert_blob(path, std::mem::take(data), stored)?;
                }
            }
        }
        Ok((old, new))
    }

    pub(super) fn external_diff(
        &self,
        c: &Change,
        index: usize,
        total: usize,
    ) -> Result<Option<Vec<u8>>, Fail> {
        let drivers = self.attributes.borrow();
        let driver = &drivers[c.old_path()];
        let (command, trust) = if self.opts.tool.is_some() {
            ("", false)
        } else if let Some(command) = &driver.command {
            (command.as_str(), driver.trust_exit_code)
        } else if let Some(command) = &self.opts.external_command {
            (command.as_str(), self.opts.trust_exit_code)
        } else {
            return Ok(None);
        };
        let mut args: Vec<OsString> = Vec::new();
        args.push(os_path(c.old_path()).into());
        let mut files = Vec::new();
        if !c.unmerged {
            let (old, new) = self.contents(c)?;
            for (side, bytes, work) in [(c.old, old, false), (c.new, new, c.content.is_some())] {
                if let Some((mode, id)) = side {
                    let file = Scratch::new(self.repo, &bytes)?;
                    let id = if work {
                        ObjectId::zero(self.repo.algo())
                    } else {
                        id
                    };
                    args.extend([
                        file.path.clone().into(),
                        id.to_hex().into(),
                        format!("{mode:06o}").into(),
                    ]);
                    files.push(file);
                } else {
                    args.extend(["/dev/null".into(), ".".into(), ".".into()]);
                }
            }
            if let Some(from) = &c.from {
                args.push(os_path(&c.path).into());
                let action = if from.copy { "copy" } else { "rename" };
                args.push(
                    format!(
                        "similarity index {}%\n{action} from {}\n{action} to {}\n",
                        from.similarity.percent(),
                        lossy(&self.path(c.old_path())),
                        lossy(&self.path(&c.path))
                    )
                    .into(),
                );
            }
        }
        let vars = [
            ("GIT_DIFF_PATH_COUNTER", index.to_string().into()),
            ("GIT_DIFF_PATH_TOTAL", total.to_string().into()),
        ];
        if let Some(tool) = &self.opts.tool {
            if c.unmerged {
                return Ok(Some(Vec::new()));
            }
            return tool
                .show(self.repo, &c.path, &args[1], &args[4], &vars)
                .map(Some);
        }
        let words = editor::words(command)?;
        let (program, options) = words.split_first().ok_or("empty external diff command")?;
        args.splice(..0, options.iter().map(OsString::from));
        let (code, out) = external::run_env(self.repo, program, &args, &[], false, &vars)?;
        if code != 0 && !(trust && code == 1) {
            return Err(format!("external diff died, stopping at {}", lossy(&c.path)).into());
        }
        Ok(Some(out))
    }
}
