//! Per-push callbacks. The library never runs programs on its own.
use super::*;
use crate::protocol::RefUpdateCommand;
use alloc::boxed::Box;
use alloc::string::String;

/// The phases of a reference transaction. The first two phases may veto it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionPhase {
    /// Before acquiring the ref locks.
    Preparing,
    /// Locks and expected values have been checked.
    Prepared,
    /// All changes were published.
    Committed,
    /// The transaction failed or a callback declined it.
    Aborted,
}

/// Called once per push to create a private set of callbacks.
pub type ReceiveHookFactory = fn(&Repository) -> Result<Box<dyn ReceiveHooks + '_>>;

/// Opt-in receive-pack policy. One instance is used for the entire push.
/// Return a single-line reason to reject a push or a particular ref.
/// During the pre-receive and update callbacks reads through the repository
/// include quarantined objects. Only accepted refs are passed to post-receive.
pub trait ReceiveHooks {
    /// Verify the signature and signer of a certified push. The server
    /// has already checked the nonce, commands and push options. The
    /// default rejects signed pushes without a verifier.
    fn verify_certificate(
        &self,
        _certificate: &crate::protocol::PushCertificate,
    ) -> core::result::Result<(), String> {
        Err("no push certificate verifier configured".into())
    }

    /// Inspect the command list and incoming objects. Options are absent if
    /// the client did not negotiate the push-options capability.
    fn pre_receive(
        &self,
        _commands: &[RefUpdateCommand],
        _incoming: &[ObjectId],
        _options: Option<&[Vec<u8>]>,
    ) -> core::result::Result<(), String> {
        Ok(())
    }

    /// Vet one proposed change.
    fn update(&self, _command: &RefUpdateCommand) -> core::result::Result<(), String> {
        Ok(())
    }

    /// Observe or veto publication of a group of locked refs.
    fn transaction(
        &self,
        _phase: TransactionPhase,
        _commands: &[&RefUpdateCommand],
    ) -> core::result::Result<(), String> {
        Ok(())
    }

    /// Notify observers after successful ref updates.
    fn post_receive(&self, _commands: &[&RefUpdateCommand], _options: Option<&[Vec<u8>]>) {}
}

impl Repository {
    /// Install an explicit receive-pack policy for this handle. This also
    /// applies to pushes over the local transport. The default is no callbacks.
    pub fn set_receive_hooks(&mut self, factory: Option<ReceiveHookFactory>) {
        self.receive_hooks = factory;
    }
}
