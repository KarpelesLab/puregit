//! Transports — moving smart-protocol bytes to and from a remote.
//!
//! The [`protocol`](crate::protocol) layer is sans-IO: it builds requests and
//! parses responses but never touches a socket. A [`Transport`] is the I/O
//! frontend that connects to a remote and exchanges the two service streams git
//! defines:
//!
//! - **`git-upload-pack`** — serves a fetch/clone: the client reads the ref
//!   advertisement, sends its `want`/`have` negotiation, and receives a pack.
//! - **`git-receive-pack`** — accepts a push: the client reads the
//!   advertisement, sends its ref-update commands and a pack, and reads the
//!   report-status.
//!
//! - `git` (features `client` + `std`) — native git protocol over TCP.
//! - `http` (feature `http`) — smart HTTP(S) over `rsurl`.
//! - `ssh` (feature `ssh`) — runs the pack programs on a remote over
//!   `puressh`.

use alloc::vec::Vec;

use crate::error::Result;
use crate::protocol::RefAdvertisement;

/// Which pack service a transport request targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// `git-upload-pack` — the fetch/clone server.
    UploadPack,
    /// `git-receive-pack` — the push server.
    ReceivePack,
}

impl Service {
    /// The service's wire name, used in the smart-HTTP URL and SSH command.
    pub const fn name(self) -> &'static str {
        match self {
            Service::UploadPack => "git-upload-pack",
            Service::ReceivePack => "git-receive-pack",
        }
    }
}

/// Produces the pack after the receive-pack command section.
#[cfg(feature = "std")]
pub type PackSender<'a> = dyn FnMut(&mut dyn std::io::Write) -> Result<()> + 'a;

/// A connection to a remote repository over some concrete transport.
///
/// The lifecycle is: [`Transport::discover`] to read the ref advertisement,
/// then [`Transport::exchange`] to send the negotiation/command stream and read
/// the response (the pack, or the report-status). A single connection serves one
/// service; stateless transports (HTTP) reconnect per call internally.
pub trait Transport {
    /// Fetches the ref advertisement for `service` from the remote.
    fn discover(&mut self, service: Service) -> Result<RefAdvertisement>;

    /// Request the server's optional v2 bundle list after discovery.
    /// This returns only metadata. The caller controls which URIs to open.
    fn bundle_uris(&mut self) -> Result<Option<crate::config::Config>> {
        Ok(None)
    }

    /// Check local prerequisites of an offline transport before fetching.
    #[cfg(feature = "std")]
    fn check_fetch(&self, _repo: &crate::Repository) -> Result<()> {
        Ok(())
    }

    /// Verify a completed transfer before the caller updates references.
    #[cfg(feature = "std")]
    fn check_received(&self, _repo: &crate::Repository) -> Result<()> {
        Ok(())
    }

    /// Sends `request` (pkt-line bytes from the protocol layer) for `service`
    /// and returns the raw response bytes (the sideband-demuxed pack for a
    /// fetch, or the report-status for a push).
    fn exchange(&mut self, service: Service, request: &[u8]) -> Result<Vec<u8>>;

    /// Send update commands followed by a generated pack. Streaming
    /// transports can forward it as it is built. The default combines both
    /// parts for stateless transports and existing implementations.
    #[cfg(feature = "std")]
    fn push_pack(&mut self, mut commands: Vec<u8>, send: &mut PackSender<'_>) -> Result<Vec<u8>> {
        send(&mut commands)?;
        self.exchange(Service::ReceivePack, &commands)
    }

    /// Open a pack offloaded by a v2 fetch. Implementations must validate
    /// the scheme and enforce their origin and credential policy. The client
    /// verifies both the pack trailer and the announced object ID.
    #[cfg(feature = "std")]
    fn packfile_uri_stream(&mut self, _uri: &str) -> Result<Box<dyn std::io::Read>> {
        Err(crate::Error::Protocol(
            "unexpected packfile-uris response".into(),
        ))
    }

    /// Optionally send a final upload-pack request and return the live
    /// response, including negotiation packets and sideband framing.
    /// Return `None` without sending to use [`Transport::exchange`] instead.
    #[cfg(feature = "std")]
    fn upload_pack_stream(&mut self, _request: &[u8]) -> Result<Option<Box<dyn std::io::Read>>> {
        Ok(None)
    }
}

#[cfg(feature = "http")]
pub mod dumb_http;
#[cfg(feature = "http")]
pub mod http;
#[cfg(feature = "ssh")]
pub mod ssh;
#[cfg(feature = "ssh")]
pub mod ssh_config;

#[cfg(all(feature = "client", feature = "std"))]
pub mod git;
#[cfg(all(feature = "std", any(feature = "client", feature = "ssh")))]
pub(crate) mod stream;
