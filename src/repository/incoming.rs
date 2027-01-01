//! Stage incoming objects and packs in their destination store. A pack's
//! index is its publication point. Never publish an incomplete stream.
use super::*;
use crate::pack::{FilePack, PackIndex, index_pack_file};
use crate::worktree_fs::{fs_err, to_std_file};
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use toctou::{Dir, OpenOptions, Resolve, Symlinks};

struct Temporary {
    dir: Arc<Dir>,
    name: Option<String>,
}

impl Temporary {
    fn create(dir: &Arc<Dir>) -> Result<(Self, File)> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let opts = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o444);
        for _ in 0..128 {
            let name = format!(
                "tmp_pack_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match dir.open_with(&name, &opts) {
                Ok(file) => {
                    return Ok((
                        Self {
                            dir: dir.clone(),
                            name: Some(name),
                        },
                        to_std_file(file),
                    ));
                }
                Err(e) if e.kind() == oscall::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(fs_err(e)),
            }
        }
        Err(Error::Io("could not allocate temporary pack name".into()))
    }

    // Both stores are content-addressed. Never overwrite a destination
    // that another process may have published in the meantime.
    fn install(self, root: &crate::worktree_fs::WorkDir, path: &str) -> Result<()> {
        let (parent, _) = path.rsplit_once('/').expect("object fanout");
        root.create_dir_all(parent.as_bytes())?;
        let name = self.name.as_ref().unwrap();
        match self.dir.hard_link(name, root.root(), path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == oscall::ErrorKind::AlreadyExists => {
                // Only accept an existing regular object, never a symlink.
                root.open_file(path.as_bytes()).map(drop)
            }
            Err(e) => Err(fs_err(e)),
        }
    }

    fn publish(mut self, dest: &str) -> Result<()> {
        let name = self.name.as_ref().unwrap();
        if let Err(e) = self.dir.rename(name, &self.dir, dest) {
            // Git for Windows marks packs and indexes read-only. A repack
            // can produce the same pack again, already open in our ODB.
            // Only reuse it after comparing the complete files.
            #[cfg(windows)]
            if e.kind() == oscall::ErrorKind::PermissionDenied
                && identical_files(&self.dir, name, dest)?
            {
                return Ok(());
            }
            return Err(fs_err(e));
        }
        self.name = None;
        Ok(())
    }
}

#[cfg(windows)]
fn identical_files(dir: &Dir, from: &str, to: &str) -> Result<bool> {
    let mut src = to_std_file(dir.open_file(from).map_err(fs_err)?);
    let mut dst = to_std_file(dir.open_file(to).map_err(fs_err)?);
    let meta = dst.metadata()?;
    if !meta.is_file() || meta.len() != src.metadata()?.len() {
        return Ok(false);
    }
    let mut a = [0; 16384];
    let mut b = [0; 16384];
    loop {
        let n = src.read(&mut a)?;
        if n == 0 {
            return Ok(dst.read(&mut b)? == 0);
        }
        dst.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if let Some(name) = &self.name {
            let _ = self.dir.remove_file(name);
        }
    }
}

impl Repository {
    /// Store a known-length blob with bounded memory. Check the length
    /// while compressing and hashing, then publish the finished loose file.
    pub fn write_blob_stream(&self, size: u64, input: impl Read) -> Result<ObjectId> {
        let root = crate::worktree_fs::WorkDir::open(&self.git_path("objects"))?;
        let dir = Arc::new(root.root().try_clone().map_err(fs_err)?);
        let (temp, file) = Temporary::create(&dir)?;
        let mut encoder = compcol::io::EncoderWriter::new(file, compcol::zlib::Encoder::new());
        write!(encoder, "blob {size}\0")?;
        let id = crate::hash::copy_object_reader(
            self.algo(),
            ObjectType::Blob,
            size,
            input,
            &mut encoder,
        )?;
        drop(encoder.finish()?);
        let hex = id.to_hex();
        temp.install(&root, &format!("{}/{}", &hex[..2], &hex[2..]))?;
        Ok(id)
    }

    /// Store a large Git LFS file while computing its pointer. Never
    /// publish a file whose length changed during the copy.
    pub fn write_lfs_stream(&self, size: u64, input: impl Read) -> Result<crate::lfs::Pointer> {
        let root = crate::worktree_fs::WorkDir::open(self.common_dir())?;
        root.create_dir_all(b"lfs/objects")?;
        let objects = root.subdir(b"lfs/objects")?;
        let dir = Arc::new(objects.root().try_clone().map_err(fs_err)?);
        let (temp, mut file) = Temporary::create(&dir)?;
        let pointer =
            crate::lfs::Pointer::copy_and_hash(input.take(size.saturating_add(1)), &mut file)?;
        drop(file);
        if pointer.size != size {
            return Err(Error::Io("LFS file changed size during copy".into()));
        }
        temp.install(&objects, &pointer.storage_path()?)?;
        Ok(pointer)
    }

    /// Stream a single pack to disk, verify it and publish its index.
    /// Equivalent to `index-pack --stdin`, optionally with `--fix-thin`.
    pub fn index_pack_stream(&self, mut input: impl Read, fix_thin: bool) -> Result<ObjectId> {
        self.stage_pack(
            |out| {
                std::io::copy(&mut input, out)?;
                Ok(())
            },
            fix_thin,
            0,
            false,
        )
        .map(|(id, _)| id)
    }

    /// Receive one pack with the same unpack threshold and promisor policy
    /// as [`Self::ingest_fetch`]. No compressed response buffer is required.
    pub fn ingest_fetch_stream(&self, mut input: impl Read) -> Result<Vec<ObjectId>> {
        self.receive_fetch(|out| {
            std::io::copy(&mut input, out)?;
            Ok(())
        })
    }

    pub(crate) fn fetch_settings(&self) -> Result<(u32, bool)> {
        let cfg = self.effective_config()?;
        let limit = cfg
            .get("fetch", None, "unpacklimit")
            .or_else(|| cfg.get("transfer", None, "unpacklimit"))
            .unwrap_or("100")
            .parse::<u32>()
            .map_err(|_| Error::Config("invalid unpack limit".into()))?;
        let promisor = cfg.is_partial_clone();
        Ok((limit, promisor))
    }

    pub(crate) fn receive_fetch(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<Vec<ObjectId>> {
        let (limit, promisor) = self.fetch_settings()?;
        self.stage_pack(write, true, limit, promisor)
            .map(|(_, ids)| ids)
    }

    fn stage_pack(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<()>,
        fix_thin: bool,
        limit: u32,
        promisor: bool,
    ) -> Result<(ObjectId, Vec<ObjectId>)> {
        let prepared = self.prepare_pack(write, fix_thin)?;
        self.install_prepared(prepared, limit, promisor)
    }

    pub(crate) fn install_prepared(
        &self,
        prepared: Prepared,
        limit: u32,
        promisor: bool,
    ) -> Result<(ObjectId, Vec<ObjectId>)> {
        let Prepared {
            pack,
            index,
            ids,
            pending,
        } = prepared;
        let hash = pack.hash;
        if ids.len() < limit as usize && !promisor {
            for id in &ids {
                if !self.objects().contains(id) {
                    let offset = index
                        .offset_of(id)
                        .ok_or_else(|| Error::Pack("missing pack entry".into()))?;
                    let (ty, data) = pack.read(offset, &index, &|id| self.objects().read(id))?;
                    self.write_object(ty, &data)?;
                }
            }
            return Ok((hash, ids));
        }
        pending.publish(promisor)?;
        self.objects().attach_file(pack, index);
        Ok((hash, ids))
    }

    pub(crate) fn prepare_pack(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<()>,
        fix_thin: bool,
    ) -> Result<Prepared> {
        self.prepare_pack_group(
            |out| {
                write(out)?;
                Ok(Vec::new())
            },
            fix_thin,
        )
        .map(|(pack, _)| pack)
    }

    // Keep downloaded packs private until all have passed validation.
    // The inline pack may use a downloaded object as a thin delta base.
    pub(crate) fn prepare_pack_group(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<Vec<Prepared>>,
        fix_thin: bool,
    ) -> Result<(Prepared, Vec<Prepared>)> {
        let root = Dir::open(&self.git_path("objects"))
            .map_err(fs_err)?
            .with_resolve(Resolve::new().symlinks(Symlinks::Deny));
        let dir = match root.open_dir("pack") {
            Ok(d) => d,
            Err(e) if e.kind() == oscall::ErrorKind::NotFound => {
                if let Err(e) = root.create_dir("pack", 0o777)
                    && e.kind() != oscall::ErrorKind::AlreadyExists
                {
                    return Err(fs_err(e));
                }
                root.open_dir("pack").map_err(fs_err)?
            }
            Err(e) => return Err(fs_err(e)),
        };
        let (temp, mut file) = Temporary::create(&Arc::new(dir))?;
        let related = {
            let mut out = BufWriter::with_capacity(65536, &mut file);
            let packs = write(&mut out)?;
            out.flush()?;
            packs
        };
        let resolver = |id: &ObjectId| {
            if fix_thin {
                for other in &related {
                    if let Some(offset) = other.index.offset_of(id) {
                        return other
                            .pack
                            .read(offset, &other.index, &|base| self.objects().read(base));
                    }
                }
                self.objects().read(id)
            } else {
                Err(Error::NotFound(crate::error::ObjectKindHint::Object(
                    id.to_hex(),
                )))
            }
        };
        let (idx, ids, hash) = index_pack_file(&mut file, self.algo(), fix_thin, &resolver)?;
        let index = PackIndex::parse(self.algo(), &idx)?;
        let pack = FilePack::open(file, self.algo())?;
        Ok((
            Prepared {
                pack,
                index,
                ids,
                pending: PendingPack { temp, idx, hash },
            },
            related,
        ))
    }
}

pub(crate) struct Prepared {
    pub(crate) pack: FilePack,
    pub(crate) index: PackIndex,
    pub(crate) ids: Vec<ObjectId>,
    pub(crate) pending: PendingPack,
}

pub(crate) struct PendingPack {
    temp: Temporary,
    idx: Vec<u8>,
    hash: ObjectId,
}

impl PendingPack {
    pub(crate) fn publish(self, promisor: bool) -> Result<()> {
        let Self { temp, idx, hash } = self;
        let (idx_temp, mut index_file) = Temporary::create(&temp.dir)?;
        index_file.write_all(&idx)?;
        drop(index_file);
        if promisor {
            let (marker, file) = Temporary::create(&temp.dir)?;
            drop(file);
            marker.publish(&format!("pack-{hash}.promisor"))?;
        }
        temp.publish(&format!("pack-{hash}.pack"))?;
        idx_temp.publish(&format!("pack-{hash}.idx"))?;
        Ok(())
    }
}

#[cfg(windows)]
#[test]
fn publishing_over_readonly_pack_requires_identical_bytes() {
    use std::fs;
    let root = std::env::temp_dir().join(format!("puregit-readonly-pack-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir(&root).unwrap();
    let dir = Arc::new(Dir::open(&root).unwrap());
    let publish = |data: &[u8]| {
        let (tmp, mut file) = Temporary::create(&dir).unwrap();
        file.write_all(data).unwrap();
        drop(file);
        tmp.publish("test.pack")
    };
    let mut data = vec![1; 32 * 1024 + 1];
    let path = root.join("test.pack");
    fs::write(&path, &data).unwrap();
    let original = fs::metadata(&path).unwrap().permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&path, readonly).unwrap();
    publish(&data).unwrap();
    assert!(publish(&data[..32 * 1024]).is_err());
    *data.last_mut().unwrap() = 2;
    assert!(publish(&data).is_err());
    assert_eq!(fs::read(&path).unwrap().last(), Some(&1));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    fs::set_permissions(&path, original).unwrap();
    drop(dir);
    fs::remove_dir_all(root).unwrap();
}
