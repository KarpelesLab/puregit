//! Scope delayed process-filter requests to one checkout. Keep just the
//! identity of pending blobs, so large files can be returned one at a time.
use super::*;
use crate::object::FileMode;
use crate::odb::ObjectDatabase;
use alloc::collections::BTreeMap;
use alloc::string::String;
use std::boxed::Box;

/// Response to a process-filter smudge during checkout.
pub enum Smudge {
    /// Filtered contents, possibly empty.
    Ready(Vec<u8>),
    /// Ask for the result later, after submitting the rest of the checkout.
    Delayed,
    /// Failed or unsupported. Required filters then stop checkout.
    Unavailable,
}

/// A previously delayed path and its filtered bytes, or None on failure.
pub struct SmudgeCompletion {
    /// Path exactly as submitted.
    pub path: Vec<u8>,
    /// Filter output. Empty bytes are a successful conversion.
    pub content: Option<Vec<u8>>,
}

/// One checkout's process filters. Pathnames are opaque, repository-relative
/// byte strings. Only requested paths can be completed.
pub trait CheckoutFilter {
    /// Submit the converted content for one worktree path.
    fn submit(&mut self, repo: &Repository, request: FilterRequest<'_>) -> Result<Smudge>;
    /// Return the next available path and its content, in any order. A
    /// missing result means filter failure. Return None when drained.
    fn next_available(&mut self) -> Result<Option<SmudgeCompletion>>;
}

/// Create an isolated process-filter session for a checkout operation.
pub type CheckoutFilterFactory =
    Arc<dyn Fn() -> Box<dyn CheckoutFilter> + Send + Sync + UnwindSafe + RefUnwindSafe + 'static>;

impl Repository {
    /// Enable delayed process-filter smudges during checkout, switch and
    /// restore. Clean and single-file requests use [Self::set_filter_handler].
    pub fn set_checkout_filter_factory(&mut self, factory: Option<CheckoutFilterFactory>) {
        self.checkout_filters = factory;
    }
}

struct Pending {
    mode: FileMode,
    id: ObjectId,
    driver: String,
    required: bool,
}

pub(crate) struct SmudgeQueue<'a, 'r> {
    converter: &'a Converter<'r>,
    session: Option<Box<dyn CheckoutFilter>>,
    pending: BTreeMap<Vec<u8>, Pending>,
}

impl<'a, 'r> SmudgeQueue<'a, 'r> {
    pub(crate) fn new(converter: &'a Converter<'r>) -> Self {
        Self {
            converter,
            session: None,
            pending: BTreeMap::new(),
        }
    }

    pub(crate) fn converter(&self) -> &Converter<'r> {
        self.converter
    }

    pub(crate) fn submit(
        &mut self,
        path: &[u8],
        mode: FileMode,
        id: &ObjectId,
        blob: Vec<u8>,
    ) -> Result<Option<Vec<u8>>> {
        let cv = self.converter;
        let at = cv.at(path)?;
        let Some((driver, factory, command)) = at.driver.as_ref().and_then(|name| {
            Some((
                name,
                cv.repo.checkout_filters.as_ref()?,
                cv.config
                    .get("filter", Some(name), "process")
                    .filter(|s| !s.is_empty())?,
            ))
        }) else {
            return cv.smudge(&at, path, blob, id, true).map(Some);
        };
        let session = self.session.get_or_insert_with(|| factory());
        let input = cv.worktree_input(&at, path, blob, id, true)?;
        let required = cv.config.get_bool("filter", Some(driver), "required") == Some(true);
        let request = FilterRequest {
            driver,
            command,
            process: true,
            checkout: true,
            path,
            input: &input,
        };
        match session.submit(cv.repo, request)? {
            Smudge::Ready(bytes) => Ok(Some(bytes)),
            Smudge::Unavailable if required => Err(cv.unavailable(path, driver.as_bytes(), true)),
            Smudge::Unavailable => Ok(Some(input)),
            Smudge::Delayed => {
                let job = Pending {
                    mode,
                    id: *id,
                    driver: driver.clone(),
                    required,
                };
                if self.pending.insert(path.to_vec(), job).is_some() {
                    return Err(crate::Error::Protocol(
                        "duplicate delayed filter request".into(),
                    ));
                }
                Ok(None)
            }
        }
    }

    pub(crate) fn finish(
        mut self,
        mut emit: impl FnMut(Vec<u8>, FileMode, ObjectId, Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let Some(mut session) = self.session else {
            return Ok(());
        };
        let cv = self.converter;
        let mut complete = |path: Vec<u8>, job: Pending, result: Option<Vec<u8>>| {
            let bytes = match result {
                Some(bytes) => bytes,
                None if job.required => {
                    return Err(cv.unavailable(&path, job.driver.as_bytes(), true));
                }
                None => {
                    let raw = cv.repo.history().read_typed(&job.id, ObjectType::Blob)?;
                    cv.worktree_input(&cv.at(&path)?, &path, raw, &job.id, false)?
                }
            };
            emit(path, job.mode, job.id, bytes)
        };
        while let Some(SmudgeCompletion { path, content }) = session.next_available()? {
            let Some(job) = self.pending.remove(&path) else {
                return Err(crate::Error::Protocol(
                    "unexpected delayed filter path".into(),
                ));
            };
            complete(path, job, content)?;
        }
        for (path, job) in self.pending {
            complete(path, job, None)?;
        }
        Ok(())
    }
}
