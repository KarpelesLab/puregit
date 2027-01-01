//! Git LFS extensions. Programs come from local configuration through
//! the opt-in filter callback. Pointers only supply names and hashes.
use super::*;
use crate::error::Error;
use crate::lfs::{Extension, Pointer};
use alloc::collections::BTreeMap;
use alloc::format;

impl Converter<'_> {
    fn extension(&self, path: &[u8], name: &str, checkout: bool, input: &[u8]) -> Result<Vec<u8>> {
        let key = format!("extension.{name}");
        let direction = if checkout { "smudge" } else { "clean" };
        let failure = || Error::Config(format!("LFS extension '{name}' failed to {direction}"));
        let command = self
            .config
            .get("lfs", Some(&key), direction)
            .filter(|c| !c.is_empty())
            .ok_or_else(failure)?;
        let run = self.repo.filter_handler.as_ref().ok_or_else(failure)?;
        run(
            self.repo,
            FilterRequest {
                driver: &key,
                command,
                checkout,
                input,
                path,
                process: false,
            },
        )?
        .ok_or_else(failure)
    }

    pub(super) fn clean_lfs(
        &self,
        path: &[u8],
        input: &[u8],
        write: bool,
    ) -> Result<Option<Vec<u8>>> {
        if input.is_empty() || Pointer::parse(input).is_ok() {
            return Ok(None);
        }
        let mut drivers = BTreeMap::new();
        for section in self.config.subsections("lfs") {
            let Some(name) = section.strip_prefix("extension.") else {
                continue;
            };
            let priority = self
                .config
                .get("lfs", Some(section), "priority")
                .unwrap_or("0")
                .parse::<u32>()
                .map_err(|_| Error::Config("invalid LFS extension priority".into()))?;
            if drivers.insert(priority, name).is_some() {
                return Err(Error::Config(format!(
                    "duplicate LFS extension priority {priority}"
                )));
            }
        }
        let mut data = Cow::Borrowed(input);
        let mut steps = Vec::new();
        for name in drivers.into_values() {
            let output = self.extension(path, name, false, &data)?;
            if data.as_ref() != output {
                if steps.len() >= 10 {
                    return Err(Error::Config("too many LFS extensions".into()));
                }
                steps.push(Extension {
                    priority: steps.len() as u8,
                    name: name.into(),
                    oid: Pointer::for_content(&data).oid,
                });
                data = Cow::Owned(output);
            }
        }
        let pointer = if write {
            self.repo.lfs_store().write(&data)?
        } else {
            Pointer::for_content(&data)
        };
        Ok(Some(if steps.is_empty() {
            pointer.serialize()
        } else {
            pointer.serialize_with_extensions(&steps)?
        }))
    }

    pub(in crate::repository) fn matches_lfs_pointer(
        &self,
        path: &[u8],
        pointer: &Pointer,
        id: &ObjectId,
    ) -> Result<bool> {
        if self
            .config
            .subsections("lfs")
            .iter()
            .any(|s| s.starts_with("extension."))
        {
            return Ok(false);
        }
        // Run the normal conversion rules on the canonical pointer. The
        // LFS clean step passes pointer files through unchanged.
        let bytes = pointer.serialize();
        let cleaned = self.clean(
            &self.at(path)?,
            path,
            bytes.as_slice().into(),
            Clean::compare(Some(id)),
        )?;
        Ok(crate::hash::hash_object(self.repo.algo(), ObjectType::Blob, &cleaned) == *id)
    }

    pub(in crate::repository) fn can_expand(&self, steps: &[Extension]) -> bool {
        steps.iter().all(|step| {
            self.repo.filter_handler.is_some()
                && self
                    .config
                    .get("lfs", Some(&format!("extension.{}", step.name)), "smudge")
                    .is_some_and(|cmd| !cmd.is_empty())
        })
    }

    pub(in crate::repository) fn undo_extensions(
        &self,
        path: &[u8],
        steps: &[Extension],
        mut data: Vec<u8>,
    ) -> Result<Vec<u8>> {
        for step in steps.iter().rev() {
            data = self.extension(path, &step.name, true, &data)?;
            if Pointer::for_content(&data).oid != step.oid {
                return Err(Error::InvalidOid(format!(
                    "LFS extension '{}' restored unexpected content",
                    step.name
                )));
            }
        }
        Ok(data)
    }

    pub(super) fn smudge_lfs(&self, path: &[u8], blob: &[u8]) -> Result<Option<Vec<u8>>> {
        let Ok((pointer, steps)) = Pointer::parse_with_extensions(blob) else {
            return Ok(None);
        };
        if !self.can_expand(&steps) {
            return Ok(None);
        }
        let data = if pointer.size == 0 && steps.is_empty() {
            Vec::new()
        } else {
            let store = self.repo.lfs_store();
            if !store.contains(&pointer.oid) {
                return Ok(None);
            }
            let data = store.read(&pointer.oid)?;
            if data.len() as u64 != pointer.size {
                return Ok(None);
            }
            data
        };
        Ok(Some(self.undo_extensions(path, &steps, data)?))
    }
}
