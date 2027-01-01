//! Converting the content of work-tree files with a repository's settings,
//! attributes and filters: [`crate::convert`] put to use.
//!
//! Every place where a work-tree file meets a blob goes through a [`Converter`]:
//! staging, comparing (`status`, `diff`, and all checks for local changes) and
//! checking out. The order of the steps is git's. Into the repository, the
//! `filter` driver comes first, then encoding, line endings and keywords; into
//! the work tree it is the reverse.
//!
//! The only driver there is is Git LFS. Any other one named by the attributes is
//! an error if the configuration says it is required. Otherwise the file is
//! taken as it is, as git does with a driver that is not configured.

use alloc::borrow::Cow;
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::panic::{RefUnwindSafe, UnwindSafe};

use super::{Repository, describes_file};
use crate::config::Config;
use crate::convert::{
    Conversion, ConversionError, ConversionNotice, ConvertSettings, Eol, SafeCrlf, Storing,
    has_crlf_lines, without_crlf,
};
use crate::error::Result;
use crate::index::{Index, IndexEntry};
use crate::lfs::Pointer;
use crate::lfs::attribute_files;
use crate::lfs::attributes::{AttributeValue, Attributes};
use crate::object::{Object, ObjectType};
use crate::oid::ObjectId;
use crate::worktree_fs::{WorkDir, WorkEntry};

/// What [`Repository::set_notice_handler`] takes.
pub type NoticeHandler =
    Arc<dyn Fn(&ConversionNotice) + Send + Sync + UnwindSafe + RefUnwindSafe + 'static>;

impl Repository {
    /// Sets the function to be told what `git` prints as a warning, or as an
    /// error that does not stop it, when the content of files is converted: that
    /// the line endings of a file being staged will change (`core.safecrlf`), or
    /// that the character encoding of a file is not what the attributes say.
    ///
    /// Nothing is reported without one. The operations go ahead either way.
    pub fn set_notice_handler(&mut self, handler: Option<NoticeHandler>) {
        self.notices = handler;
    }

    fn notify(&self, notice: ConversionNotice) {
        if let Some(handler) = &self.notices {
            handler(&notice);
        }
    }

    /// Apply the checkout conversions for a regular file at `path`,
    /// including keyword expansion, encoding, line endings and LFS.
    pub fn convert_to_work_tree(&self, path: &[u8], content: Vec<u8>) -> Result<Vec<u8>> {
        let converter = Converter::for_paths(self, self.effective_config()?, None, [path])?;
        let id = crate::hash::hash_object(self.algo(), ObjectType::Blob, &content);
        converter.smudge(&converter.at(path)?, path, content, &id, true)
    }

    /// What staging a file with this `content` at `path` would store, after the
    /// Git LFS clean filter and the conversion of encoding, line endings and
    /// keywords, as the attributes and settings have it (`git hash-object
    /// --path`).
    ///
    /// If the result is to be stored, say so with `write`: the content of an LFS
    /// file is then put in the LFS store, and the line endings are subject to
    /// `core.safecrlf`.
    ///
    /// The index is not consulted, so with `text=auto` or `core.autocrlf` this
    /// is the result for a new file (see [`crate::convert`]).
    pub fn convert_to_repository(
        &self,
        path: &[u8],
        content: &[u8],
        write: bool,
    ) -> Result<Vec<u8>> {
        let converter = Converter::for_paths(self, self.effective_config()?, None, [path])?;
        let how = Clean {
            write,
            safe_crlf: match write {
                true => converter.settings.safe_crlf,
                false => SafeCrlf::Off,
            },
            ..Clean::compare(None)
        };
        let content = converter.clean(&converter.at(path)?, path, content.into(), how)?;
        Ok(content.into_owned())
    }
}

/// The settings and attributes that decide how files are converted.
pub(crate) struct Converter<'r> {
    repo: &'r Repository,
    config: Config,
    pub(crate) settings: ConvertSettings,
    pub(crate) attributes: Attributes,
    /// Whether anything is converted at all; and whether there are filters.
    /// Most repositories have neither, so files need not be asked about.
    converts: bool,
    filters: bool,
}

/// What applies to one path.
#[derive(Default)]
pub(crate) struct AtPath {
    conversion: Conversion,
    /// Whether the file goes through Git LFS.
    lfs: bool,
    /// The filter driver that must be used, but cannot.
    required: Option<Vec<u8>>,
}

impl AtPath {
    /// Whether the file and the blob are the same.
    pub(crate) fn is_noop(&self) -> bool {
        !self.lfs && self.required.is_none() && self.conversion.is_noop()
    }

    pub(crate) fn is_lfs(&self) -> bool {
        self.lfs
    }

    /// Whether nothing can be done with the file for want of a filter.
    pub(crate) fn needs_filter(&self) -> bool {
        self.required.is_some()
    }
}

/// How to [`clean`](Converter::clean) a file.
#[derive(Clone, Copy)]
pub(crate) struct Clean<'a> {
    /// The result will be stored, and so is the content of an LFS file.
    pub(crate) write: bool,
    /// What to do about line endings that do not survive.
    pub(crate) safe_crlf: SafeCrlf,
    /// The blob in the index at this path, if there is one that matters.
    pub(crate) index: Option<&'a ObjectId>,
    /// Reapplying the clean rules skips the roundtrip and safecrlf checks.
    pub(crate) renormalize: bool,
    /// Do not report a wrong encoding.
    pub(crate) quiet: bool,
}

impl<'a> Clean<'a> {
    /// For comparing the file with what is in the index.
    pub(crate) fn compare(index: Option<&'a ObjectId>) -> Self {
        Clean {
            write: false,
            safe_crlf: SafeCrlf::Off,
            index,
            quiet: false,
            renormalize: false,
        }
    }
}

impl<'r> Converter<'r> {
    pub(crate) fn new(
        repo: &'r Repository,
        config: Config,
        attributes: Attributes,
    ) -> Result<Self> {
        let settings = ConvertSettings::from_config(&config, Eol::NATIVE)?;
        Ok(Converter {
            repo,
            converts: settings.may_convert(&attributes),
            filters: !attributes.is_empty(),
            settings,
            config,
            attributes,
        })
    }

    /// For the files at `paths` (and no others) as they are in the work tree.
    /// `config` is the repository's effective configuration; `index` need only be
    /// given if it is at hand.
    pub(crate) fn for_paths<'a>(
        repo: &'r Repository,
        config: Config,
        index: Option<&Index>,
        paths: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Self> {
        let attributes = attribute_files::for_paths_with(repo, &config, index, paths)?;
        Self::new(repo, config, attributes)
    }

    /// For checking out `tree` into `dest`.
    pub(crate) fn for_checkout(
        repo: &'r Repository,
        tree: &ObjectId,
        dest: &WorkDir,
    ) -> Result<Self> {
        let config = repo.effective_config()?;
        let attributes = attribute_files::for_checkout_with(repo, &config, tree, dest)?;
        Self::new(repo, config, attributes)
    }

    pub(crate) fn repo(&self) -> &'r Repository {
        self.repo
    }

    /// Finds out what applies to `path`.
    pub(crate) fn at(&self, path: &[u8]) -> Result<AtPath> {
        let mut at = AtPath::default();
        if self.converts {
            at.conversion = Conversion::new(&self.settings, &self.attributes, path)?;
        }
        if self.filters
            && let AttributeValue::Value(driver) = self.attributes.get(path, "filter")
        {
            at.lfs = driver == b"lfs";
            let required = |name| self.config.get_bool("filter", Some(name), "required");
            if !at.lfs && core::str::from_utf8(&driver).ok().and_then(required) == Some(true) {
                at.required = Some(driver);
            }
        }
        Ok(at)
    }

    /// Converts the content of the file at `path` to what staging it stores.
    pub(crate) fn clean<'c>(
        &self,
        at: &AtPath,
        path: &[u8],
        mut content: Cow<'c, [u8]>,
        how: Clean<'_>,
    ) -> Result<Cow<'c, [u8]>> {
        if let Some(driver) = &at.required {
            return Err(self.unavailable(path, driver, false));
        }
        if at.lfs {
            // A file that still holds a pointer (its object was never fetched)
            // stays that pointer.
            if how.write {
                content = Cow::Owned(self.repo.lfs_clean(&content)?);
            } else if let Some(pointer) = Pointer::for_clean(&content) {
                content = Cow::Owned(pointer.serialize());
            }
        }
        if at.conversion.is_noop() {
            return Ok(content);
        }
        let crlf_in_index = || {
            // One that is not there (in a partial clone) decides nothing.
            let blob = how.index.map(|id| self.repo.read_object(id));
            Ok(matches!(blob, Some(Ok(Object::Blob(blob))) if has_crlf_lines(&blob)))
        };
        let notice = |notice| {
            if !(how.quiet && matches!(notice, ConversionNotice::Encoding(_))) {
                self.repo.notify(notice);
            }
        };
        let how = Storing {
            write: how.write,
            check_roundtrip_encoding: if how.renormalize {
                Some("")
            } else {
                self.config.get("core", None, "checkRoundtripEncoding")
            },
            safe_crlf: how.safe_crlf,
            crlf_in_index: Some(&crlf_in_index),
            notice: &notice,
            ..Storing::compare(path)
        };
        at.conversion.to_repository(content, &how)
    }

    /// Converts the content of the blob `id` to what is checked out at `path`. An
    /// LFS pointer whose object is not in the local store stays one.
    /// `report` is whether to tell the user of problems.
    pub(crate) fn smudge(
        &self,
        at: &AtPath,
        path: &[u8],
        blob: Vec<u8>,
        id: &ObjectId,
        report: bool,
    ) -> Result<Vec<u8>> {
        if let Some(driver) = &at.required {
            let name = core::str::from_utf8(driver).unwrap_or_default();
            // Declaring it as required, and nothing else, only prevents staging.
            if (["clean", "smudge", "process"].iter())
                .any(|key| self.config.get("filter", Some(name), key).is_some())
            {
                return Err(self.unavailable(path, driver, true));
            }
        }
        if at.lfs {
            let content = self.repo.lfs_smudge(&blob)?;
            if content != blob {
                return Ok(content);
            }
        }
        if at.conversion.is_noop() {
            return Ok(blob);
        }
        let notice = |notice| {
            if report {
                self.repo.notify(notice);
            }
        };
        let content = (at.conversion).to_work_tree(path, Cow::Owned(blob), &id.to_hex(), &notice);
        Ok(content.into_owned())
    }

    /// Brings a blob into the form that staging the file at `path` anew would
    /// give it, for merging (`merge.renormalize`).
    pub(crate) fn renormalize(&self, path: &[u8], blob: Vec<u8>) -> Result<Vec<u8>> {
        let at = self.at(path)?;
        if let Some(driver) = &at.required {
            return Err(self.unavailable(path, driver, false));
        }
        let content = at.conversion.renormalize(path, Cow::Owned(blob))?;
        Ok(content.into_owned())
    }

    fn unavailable(&self, path: &[u8], driver: &[u8], checkout: bool) -> crate::Error {
        ConversionError::Filter {
            path: path.to_vec(),
            driver: driver.to_vec(),
            checkout,
        }
        .into()
    }

    /// Whether the entry `e` of an index written at the time `written` can
    /// vouch for `file`, although staging it now might store something else.
    ///
    /// When settings or attributes change, the files checked out before do not
    /// count as modified in git, because their size and times are still those in
    /// the index. This crate prefers to look at the content; so this wants to see,
    /// besides, that the difference is due to the conversion alone.
    pub(crate) fn vouched(
        &self,
        at: &AtPath,
        written: Option<u32>,
        e: &IndexEntry,
        file: &WorkEntry,
    ) -> bool {
        if at.lfs || !describes_file(written, e, &file.metadata) {
            return false;
        }
        let is = |content: &[u8]| {
            crate::hash::hash_object(self.repo.algo(), ObjectType::Blob, content) == e.id
        };
        at.required.is_some()
            || is(&file.content)
            || file.content.contains(&b'\r') && is(&without_crlf(&file.content))
    }
}
