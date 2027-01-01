//! Git's fast-import interchange stream. Marks are local to a stream,
//! unless a marks file is explicitly supplied by the caller.
use super::*;
use std::io::{BufRead, BufReader};
mod export;
mod import;
mod stream;

pub(super) use export::run as export_stream;
pub(super) use import::run as import_stream;

type Marks = BTreeMap<u64, ObjectId>;

fn mark(raw: &[u8]) -> Result<u64, Fail> {
    raw.strip_prefix(b":")
        .and_then(|s| std::str::from_utf8(s).ok())
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("mark references must be of the form :<n>: {}", lossy(raw)).into())
}

fn text(raw: &[u8]) -> Result<&str, Fail> {
    std::str::from_utf8(raw).map_err(|_| "invalid UTF-8 in command".into())
}

fn location(name: &str) -> Result<(WorkDir, Vec<u8>), Fail> {
    let path = std::env::current_dir()?.join(name);
    let dir = WorkDir::open(path.parent().ok_or("invalid marks path")?)?;
    Ok((
        dir,
        path_bytes(Path::new(path.file_name().ok_or("invalid marks file")?)),
    ))
}

fn read_marks(repo: &Repository, name: &str, optional: bool) -> Result<Marks, Fail> {
    let (dir, path) = location(name)?;
    let mut marks = Marks::new();
    if optional && dir.kind(&path)?.is_none() {
        return Ok(marks);
    }
    let file = dir
        .open_file(&path)
        .map_err(|_| format!("cannot read '{name}': No such file or directory"))?;
    for line in BufReader::new(file).lines() {
        let line = line?;
        let (n, hex) = line
            .split_once(' ')
            .ok_or_else(|| format!("corrupt mark line: {line}"))?;
        let id = ObjectId::from_hex(repo.algo(), hex)?;
        if !repo.objects().contains(&id) {
            return Err(format!("object not found: {id}").into());
        }
        marks.insert(mark(n.as_bytes())?, id);
    }
    Ok(marks)
}

fn write_marks(name: &str, marks: &Marks) -> CmdResult {
    let (dir, path) = location(name)?;
    dir.write_atomic_with(&path, 0o666, |file| {
        let mut out = std::io::BufWriter::new(file);
        for (n, id) in marks {
            writeln!(out, ":{n} {id}")?;
        }
        out.flush()?;
        Ok(())
    })?;
    Ok(())
}
