//! Persist the mapping between old and new commits for notes and Git's
//! sequencer. A sequence of squash/fixup commands has a single destination.
use super::*;

#[derive(Default)]
pub(super) struct Rewrites {
    pairs: Vec<(ObjectId, ObjectId)>,
    pending: Vec<ObjectId>,
}

impl Rewrites {
    pub(super) fn load(rb: &Rebase<'_>) -> Result<Self, Fail> {
        let mut result = Self::default();
        let parse = |s: &str| ObjectId::from_hex(rb.repo.algo(), s);
        if let Some(data) = rb.read("rewritten-list")? {
            for line in lossy(&data).lines() {
                let (old, new) = line.split_once(' ').ok_or("invalid rewritten-list")?;
                result.pairs.push((parse(old)?, parse(new)?));
            }
        }
        if let Some(data) = rb.read("rewritten-pending")? {
            for line in lossy(&data).lines() {
                result.pending.push(parse(line)?);
            }
        }
        Ok(result)
    }

    pub(super) fn record(&mut self, rb: &Rebase<'_>, old: ObjectId, more: bool) -> CmdResult {
        if self.pending.last() != Some(&old) {
            self.pending.push(old);
        }
        if !more {
            self.flush(rb.repo.head_id()?);
        }
        Ok(())
    }

    fn flush(&mut self, head: ObjectId) {
        self.pairs
            .extend(self.pending.drain(..).map(|id| (id, head)));
    }

    pub(super) fn save(&self, rb: &Rebase<'_>) -> CmdResult {
        let mut list = String::new();
        for (old, new) in &self.pairs {
            list.push_str(&format!("{old} {new}\n"));
        }
        if !list.is_empty() {
            rb.write("rewritten-list", list)?;
        }
        if self.pending.is_empty() {
            rb.remove("rewritten-pending")?;
        } else {
            let pending: String = self.pending.iter().map(|id| format!("{id}\n")).collect();
            rb.write("rewritten-pending", pending)?;
        }
        Ok(())
    }

    pub(super) fn publish(mut self, rb: &Rebase<'_>, head: ObjectId) {
        self.flush(head);
        if !self.pairs.is_empty() {
            notes::after_rewrite(rb.repo, "rebase", &self.pairs);
        }
    }
}
