//! Export parents before children. Allocate a mark at first emission,
//! including blobs reused by later commits and across branch boundaries.
use super::*;
use puregit::remote::Refspec;
use std::io::BufWriter;
mod selection;

#[derive(Default)]
struct Options {
    data: bool,
    done: bool,
    original: bool,
    full: bool,
    reference: bool,
    first_parent: bool,
    mark_tags: bool,
    fake_tagger: bool,
    progress: usize,
    max: Option<usize>,
    signed_tags: String,
    signed_commits: String,
    filtered_tags: String,
    export: Option<String>,
    spec: Pathspec,
    mappings: Vec<Refspec>,
}

struct Export<'a, W> {
    repo: &'a Repository,
    opts: Options,
    differ: Differ<'a>,
    out: W,
    marks: BTreeMap<ObjectId, u64>,
    commits: Marks,
    next: u64,
    count: usize,
}

pub(crate) fn run(args: &[String]) -> CmdResult {
    let repo = open_here()?;
    let (mut export, selection) = selection::parse(&repo, args)?;
    if export.opts.done {
        writeln!(export.out, "feature done")?;
    }
    export.write(selection)?;
    if export.opts.done {
        writeln!(export.out, "done")?;
    }
    export.out.flush()?;
    if let Some(name) = &export.opts.export {
        write_marks(name, &export.commits)?;
    }
    Ok(())
}

fn quote(raw: &[u8]) -> String {
    let name = quote_path(raw);
    if !name.starts_with('"') && name.contains(' ') {
        format!("\"{name}\"")
    } else {
        name
    }
}

impl<W: Write> Export<'_, W> {
    fn progress(&mut self) -> CmdResult {
        self.count += 1;
        if self.opts.progress != 0 && self.count.is_multiple_of(self.opts.progress) {
            writeln!(self.out, "progress {} objects", self.count)?;
        }
        Ok(())
    }
    fn assign(&mut self, id: ObjectId) -> CmdResult {
        self.next = self.next.checked_add(1).ok_or("mark overflow")?;
        self.marks.insert(id, self.next);
        writeln!(self.out, "mark :{}", self.next)?;
        Ok(())
    }
    fn original(&mut self, id: ObjectId) -> CmdResult {
        if self.opts.original {
            writeln!(self.out, "original-oid {id}")?;
        }
        Ok(())
    }
    fn reference(&self, id: ObjectId) -> String {
        self.marks
            .get(&id)
            .map_or_else(|| id.to_hex(), |n| format!(":{n}"))
    }
    fn signature(&mut self, kind: &str, sig: &Signature) -> CmdResult {
        let mut line = Vec::new();
        sig.write_to(&mut line);
        write!(self.out, "{kind} ")?;
        self.out.write_all(&line)?;
        self.out.write_all(b"\n")?;
        Ok(())
    }
    fn data(&mut self, bytes: &[u8], extra: bool) -> CmdResult {
        writeln!(self.out, "data {}", bytes.len())?;
        self.out.write_all(bytes)?;
        if extra || !bytes.ends_with(b"\n") {
            writeln!(self.out)?;
        }
        Ok(())
    }
    fn blob(&mut self, id: ObjectId) -> CmdResult {
        if !self.opts.data || self.marks.contains_key(&id) {
            return Ok(());
        }
        let data = self.repo.history().read_typed(&id, ObjectType::Blob)?;
        writeln!(self.out, "blob")?;
        self.assign(id)?;
        self.original(id)?;
        self.data(&data, true)?;
        self.progress()
    }
    fn commit(
        &mut self,
        name: &str,
        id: ObjectId,
        c: &Commit,
        parents: &[ObjectId],
        reset: bool,
        mut changes: Vec<Change>,
    ) -> CmdResult {
        for change in &changes {
            if let Some((mode, id)) = change.new
                && mode != 0o160000
            {
                self.blob(id)?;
            }
        }
        if reset {
            writeln!(self.out, "reset {name}")?;
        }
        writeln!(self.out, "commit {name}")?;
        self.assign(id)?;
        self.commits.insert(self.next, id);
        self.original(id)?;
        self.signature("author", &c.author)?;
        self.signature("committer", &c.committer)?;
        self.signatures(id, &c.extra_headers)?;
        for line in c.extra_headers.split_inclusive(|&b| b == b'\n') {
            if line.starts_with(b"encoding ") {
                self.out.write_all(line)?;
            }
        }
        self.data(&c.message, false)?;
        for (n, &p) in parents.iter().enumerate() {
            let cmd = if n == 0 { "from" } else { "merge" };
            writeln!(self.out, "{cmd} {}", self.reference(p))?;
        }
        if self.opts.full {
            writeln!(self.out, "deleteall")?;
        }
        // Git orders longer names first on prefix ties. Deleting an
        // old file after writing its new children would remove the entire
        // directory, so skip that redundant deletion. M replaces the file.
        changes.sort_by(|a, b| {
            let (x, y) = (a.old_path(), b.old_path());
            let n = x.len().min(y.len());
            x[..n].cmp(&y[..n]).then_with(|| y.len().cmp(&x.len()))
        });
        let mut directories = BTreeSet::new();
        if changes.iter().any(|c| c.new.is_none()) {
            for c in &changes {
                if c.new.is_some() {
                    for (i, &b) in c.path.iter().enumerate() {
                        if b == b'/' {
                            directories.insert(c.path[..i].to_vec());
                        }
                    }
                }
            }
        }
        for change in changes {
            let path = quote(&change.path);
            if let Some(from) = &change.from {
                let kind = if from.copy { 'C' } else { 'R' };
                writeln!(self.out, "{kind} {} {path}", quote(&from.path))?;
                if change.old == change.new {
                    continue;
                }
            }
            if let Some((mode, object)) = change.new {
                let data = if mode == 0o160000 || !self.opts.data {
                    object.to_hex()
                } else {
                    self.reference(object)
                };
                writeln!(self.out, "M {mode:06o} {data} {path}")?;
            } else if !directories.contains(&change.path) {
                writeln!(self.out, "D {path}")?;
            }
        }
        writeln!(self.out)?;
        self.progress()
    }

    fn signatures(&mut self, id: ObjectId, headers: &[u8]) -> CmdResult {
        let mut lines = headers.split(|&b| b == b'\n').peekable();
        let mut signatures = Vec::new();
        while let Some(line) = lines.next() {
            let (algo, first) = if let Some(value) = line.strip_prefix(b"gpgsig ") {
                ("sha1", value)
            } else if let Some(value) = line.strip_prefix(b"gpgsig-sha256 ") {
                ("sha256", value)
            } else {
                continue;
            };
            let mut data = first.to_vec();
            while let Some(part) = lines.next_if(|l| l.starts_with(b" ")) {
                data.push(b'\n');
                data.extend(&part[1..]);
            }
            signatures.push((algo, data));
        }
        if signatures.is_empty() {
            return Ok(());
        }
        match self.opts.signed_commits.as_str() {
            "" | "strip" => return Ok(()),
            "warn-strip" => {
                eprintln!("warning: stripping signature(s) from commit {id}");
                return Ok(());
            }
            "verbatim" => (),
            "warn-verbatim" => eprintln!(
                "warning: exporting {} signature(s) for commit {id}",
                signatures.len()
            ),
            _ => {
                let hint = "use --signed-commits=<mode> to handle it";
                return Err(format!("encountered signed commit {id}; {hint}").into());
            }
        }
        for (algo, data) in signatures {
            let kind = if data.starts_with(b"-----BEGIN SSH SIGNATURE-----") {
                "ssh"
            } else if data.starts_with(b"-----BEGIN PGP SIGNATURE-----") {
                "openpgp"
            } else if data.starts_with(b"-----BEGIN SIGNED MESSAGE-----") {
                "x509"
            } else {
                "unknown"
            };
            writeln!(self.out, "gpgsig {algo} {kind}")?;
            self.data(&data, true)?;
        }
        Ok(())
    }

    fn reset(&mut self, name: &str, id: Option<ObjectId>) -> CmdResult {
        let from = id.map_or_else(
            || ObjectId::zero(self.repo.algo()).to_hex(),
            |id| self.reference(id),
        );
        writeln!(self.out, "reset {name}\nfrom {from}\n")?;
        self.progress()
    }

    fn tag(&mut self, name: &str, id: ObjectId, tag: &Tag, target: ObjectId) -> CmdResult {
        let signed = tag.signature().is_some();
        let strip = match self.opts.signed_tags.as_str() {
            _ if !signed => false,
            "strip" | "warn-strip" => true,
            "verbatim" | "warn-verbatim" => false,
            _ => {
                return Err(format!(
                    "encountered signed tag {id}; use --signed-tags=<mode> to handle it"
                )
                .into());
            }
        };
        if signed && self.opts.signed_tags.starts_with("warn") {
            eprintln!("warning: exporting signed tag {id}");
        }
        let short = name.strip_prefix("refs/tags/").unwrap_or(name);
        writeln!(self.out, "tag {short}")?;
        if self.opts.mark_tags {
            self.assign(id)?;
        }
        writeln!(self.out, "from {}", self.reference(target))?;
        self.original(id)?;
        if let Some(sig) = &tag.tagger {
            self.signature("tagger", sig)?;
        } else if self.opts.fake_tagger {
            writeln!(
                self.out,
                "tagger Unspecified Tagger <unspecified-tagger> 0 +0000"
            )?;
        }
        let end = if strip {
            tag.message.len() - tag.signature().unwrap().len()
        } else {
            tag.message.len()
        };
        self.data(&tag.message[..end], true)
    }
}
