//! The Git LFS object transfer client (over [`rsurl`]).
//!
//! Given an LFS endpoint (derived from the git remote, e.g.
//! `https://host/owner/repo.git/info/lfs`), `LfsClient` runs the batch API to
//! learn where each object lives, then transfers it with the "basic" protocol:
//! a plain `GET` to download and `PUT` to upload, honoring the per-object auth
//! headers the batch server returns. This is the only network-touching part of
//! LFS; the request/response shaping is the sans-IO `batch`.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::error::{Error, Result};

mod locks;
pub use locks::{FileLock, LockPage, LockQuery};

use super::Pointer;
use super::batch::{self, Operation};
use crate::transport::http::config::{Settings, same_origin};

/// Content types the LFS batch API requires.
const LFS_JSON: &str = "application/vnd.git-lfs+json";

/// Cap the allocating convenience method. Larger objects can stream to disk.
const MAX_OBJECT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// An LFS transfer client bound to a batch endpoint.
#[derive(Clone)]
pub struct LfsClient {
    endpoint: String,
    settings: Settings,
}

impl core::fmt::Debug for LfsClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LfsClient").finish_non_exhaustive()
    }
}

impl LfsClient {
    /// Creates a client for an LFS endpoint URL (the `…/info/lfs` base, no
    /// trailing `/objects/batch`).
    pub fn new(endpoint: impl Into<String>) -> Self {
        LfsClient {
            endpoint: endpoint.into(),
            settings: Settings::default(),
        }
    }

    /// Use HTTP settings scoped to this endpoint, including remote-specific
    /// proxies. Transfer actions on other origins do not receive its headers.
    pub fn with_config(
        mut self,
        config: &crate::config::Config,
        remote: Option<&str>,
    ) -> Result<Self> {
        self.settings = Settings::for_url(&self.endpoint, config, remote)?.0;
        Ok(self)
    }

    fn request(&self, method: &str, url: &str) -> Result<rsurl::Request> {
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return Err(Error::Protocol("LFS requires an HTTP(S) endpoint".into()));
        }
        let request = rsurl::Request::new(method, url).map_err(map_err)?;
        self.settings
            .apply(request, same_origin(&self.endpoint, url), false)
    }

    /// Derives the LFS endpoint from a git remote URL: for an HTTP(S) remote,
    /// git-lfs drops the trailing slash, adds a missing `.git` suffix
    /// and appends `/info/lfs`.
    pub fn endpoint_from_remote(remote_url: &str) -> String {
        let remote = remote_url.trim_end_matches('/');
        let suffix = if remote.ends_with(".git") { "" } else { ".git" };
        alloc::format!("{remote}{suffix}/info/lfs")
    }

    fn batch_url(&self) -> String {
        alloc::format!("{}/objects/batch", self.endpoint.trim_end_matches('/'))
    }

    /// Runs the batch API for `pointers` and `operation`, returning the server's
    /// per-object decisions.
    pub fn batch(
        &self,
        operation: Operation,
        pointers: &[Pointer],
    ) -> Result<Vec<batch::ObjectResult>> {
        batch::parse_response(&self.batch_response(operation, pointers)?)
    }

    fn batch_response(&self, operation: Operation, pointers: &[Pointer]) -> Result<String> {
        let body = batch::build_request(operation, pointers);
        let url = self.batch_url();
        let request = self
            .request("POST", &url)?
            .header("Accept", LFS_JSON)
            .header("Content-Type", LFS_JSON)
            .body(body.into_bytes());
        self.json_response(request, &url, "batch")
    }

    fn json_response(&self, request: rsurl::Request, url: &str, operation: &str) -> Result<String> {
        use std::io::Read;
        const LIMIT: u64 = 16 << 20;
        let response = self
            .settings
            .with_upload(
                request.header("Accept-Encoding", "identity"),
                rsurl::Request::send_reader,
            )
            .map_err(map_err)?;
        self.settings
            .record_cookies(&self.endpoint, url, &response.head().headers)?;
        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(Error::Protocol(format!("lfs {operation}: HTTP {status}")));
        }
        let mut text = String::new();
        self.settings
            .monitor(response)
            .take(LIMIT + 1)
            .read_to_string(&mut text)?;
        if text.len() > LIMIT as usize {
            return Err(Error::Protocol("LFS JSON response too large".into()));
        }
        Ok(text)
    }

    /// Download and verify one object in memory. For files larger than
    /// 2 GiB, stream to a temporary file with [`Self::download_to`].
    pub fn download(&self, pointer: &Pointer, action: &batch::Action) -> Result<Vec<u8>> {
        if pointer.size > MAX_OBJECT_BYTES {
            return Err(Error::Protocol(
                "LFS object too large for an in-memory download".into(),
            ));
        }
        let mut data = Vec::new();
        self.download_to(pointer, action, &mut data)?;
        Ok(data)
    }

    /// Stream a basic transfer, checking both the exact size and SHA-256.
    /// The caller must discard the output on error. Use a staging file and
    /// publish only after this method returns successfully.
    pub fn download_to(
        &self,
        pointer: &Pointer,
        action: &batch::Action,
        output: impl std::io::Write,
    ) -> Result<()> {
        use std::io::Read;
        validate_transfer_href(&self.endpoint, &action.href)?;
        pointer.storage_path()?;
        let mut req = self
            .request("GET", &action.href)?
            .header("Accept-Encoding", "identity");
        for (k, v) in &action.headers {
            req = req.header(k, v);
        }
        let response = req.send_reader().map_err(map_err)?;
        self.settings
            .record_cookies(&self.endpoint, &action.href, &response.head().headers)?;
        if response.status() != 200 {
            return Err(Error::Protocol(alloc::format!(
                "lfs download: HTTP {}",
                response.status()
            )));
        }
        if response
            .header("Content-Encoding")
            .is_some_and(|s| !s.eq_ignore_ascii_case("identity"))
        {
            return Err(Error::Protocol("unexpected LFS content encoding".into()));
        }
        if let Some(size) = response.header("Content-Length")
            && size.parse::<u64>().ok() != Some(pointer.size)
        {
            return Err(Error::Protocol(
                "LFS content length differs from pointer size".into(),
            ));
        }
        let mut response = self.settings.monitor(response);
        let got = Pointer::copy_and_hash((&mut response).take(pointer.size), output)?;
        if &got != pointer || response.read(&mut [0])? != 0 {
            return Err(Error::InvalidOid(
                "lfs download: content does not match its pointer".into(),
            ));
        }
        Ok(())
    }

    /// Uploads one object via a batch `upload` action.
    pub fn upload(&self, action: &batch::Action, content: &[u8]) -> Result<()> {
        let req = self.action_request("PUT", action)?.body(content.to_vec());
        self.finish_upload(req, &action.href)
    }

    fn action_request(&self, method: &str, action: &batch::Action) -> Result<rsurl::Request> {
        validate_transfer_href(&self.endpoint, &action.href)?;
        let mut req = self.request(method, &action.href)?;
        for (k, v) in &action.headers {
            req = req.header(k, v);
        }
        Ok(req)
    }

    fn finish_upload(&self, req: rsurl::Request, url: &str) -> Result<()> {
        let response = self
            .settings
            .with_upload(req, rsurl::Request::send_reader)
            .map_err(map_err)?;
        self.settings
            .record_cookies(&self.endpoint, url, &response.head().headers)?;
        if !(200..300).contains(&response.status()) {
            return Err(Error::Protocol(alloc::format!(
                "lfs upload: HTTP {}",
                response.status()
            )));
        }
        Ok(())
    }

    /// Check a stream against its pointer before sending the first byte.
    /// Stage large inputs in a temporary file so changes to the source
    /// after validation cannot affect the PUT.
    pub fn upload_from(
        &self,
        pointer: &Pointer,
        action: &batch::Action,
        content: impl std::io::Read,
    ) -> Result<()> {
        pointer.storage_path()?;
        let mut req = self.action_request("PUT", action)?;
        if !action
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("Content-Type"))
        {
            req = req.header("Content-Type", "application/octet-stream");
        }
        let mut blob = rsurl::TempBlob::new();
        let got = Pointer::copy_and_hash(content.take(pointer.size.saturating_add(1)), &mut blob)?;
        if got != *pointer {
            return Err(Error::InvalidOid(alloc::format!(
                "lfs upload: content differs from {}",
                pointer.oid
            )));
        }
        self.finish_upload(req.body_blob(blob), &action.href)
    }

    /// Negotiate one batch of unique pointers and upload only missing objects.
    /// Check the complete response before opening local files. Verify each
    /// successful upload when the server supplies a verification action.
    pub fn upload_batch<R: std::io::Read>(
        &self,
        pointers: &[Pointer],
        mut open: impl FnMut(&Pointer) -> Result<R>,
    ) -> Result<()> {
        use alloc::collections::BTreeMap;
        let mut expected = BTreeMap::new();
        for pointer in pointers {
            pointer.storage_path()?;
            if expected.insert(&pointer.oid, pointer).is_some() {
                return Err(Error::Protocol("lfs upload: duplicate pointer".into()));
            }
        }
        if pointers.is_empty() {
            return Ok(());
        }
        let response = self.batch_response(Operation::Upload, pointers)?;
        let mut uploads = Vec::new();
        for (object, verify) in batch::parse_response_with_verify(&response)? {
            let pointer = expected.remove(&object.oid).ok_or_else(|| {
                Error::Protocol("lfs upload: unexpected or duplicate object".into())
            })?;
            if let Some(error) = object.error {
                return Err(Error::Protocol(alloc::format!(
                    "lfs upload: {}: {error}",
                    pointer.oid
                )));
            }
            if pointer.size != object.size {
                return Err(Error::Protocol("lfs upload: size mismatch".into()));
            }
            if let Some(upload) = object.upload {
                validate_transfer_href(&self.endpoint, &upload.href)?;
                if let Some(action) = &verify {
                    validate_transfer_href(&self.endpoint, &action.href)?;
                }
                uploads.push((pointer, upload, verify));
            } else if verify.is_some() || object.download.is_some() {
                return Err(Error::Protocol("lfs upload: missing upload action".into()));
            }
        }
        if !expected.is_empty() {
            return Err(Error::Protocol("lfs upload: incomplete batch".into()));
        }
        for (pointer, upload, verify) in uploads {
            self.upload_from(pointer, &upload, open(pointer)?)?;
            if let Some(action) = verify {
                let body = alloc::format!(r#"{{"oid":"{}","size":{}}}"#, pointer.oid, pointer.size);
                let req = self
                    .action_request("POST", &action)?
                    .header("Accept", LFS_JSON)
                    .header("Content-Type", LFS_JSON)
                    .body(body.into_bytes());
                self.json_response(req, &action.href, "verify")?;
            }
        }
        Ok(())
    }
}

/// Splits a URL into `(scheme, host)`, lowercased, discarding userinfo, port,
/// path, query, and fragment. Returns `None` if it is not a well-formed
/// absolute `scheme://host…` URL.
///
/// This is deliberately small (no full URL parser): we only need the scheme and
/// authority-host to decide whether a server-supplied transfer href stays on
/// the batch endpoint's origin.
fn scheme_and_host(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    // Authority ends at the first '/', '?' or '#'.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    // Drop any `user:pass@` userinfo.
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    // Drop the port. IPv6 literals are `[::1]:port`; strip the bracketed host.
    let host = if let Some(stripped) = hostport.strip_prefix('[') {
        // `[host]` or `[host]:port`.
        let end = stripped.find(']')?;
        &stripped[..end]
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), host.to_ascii_lowercase()))
}

/// Validates a server-supplied transfer `href` against the LFS batch
/// `endpoint`, defending against SSRF and credential/header exfiltration (E4).
///
/// Rules enforced:
///
/// * The href must be `https://`, or `http://` **only if** the batch endpoint
///   itself is `http://` (a plaintext endpoint cannot be downgraded further,
///   but an https endpoint must not be redirected to plaintext). Any other
///   scheme — `file:`, `gopher:`, `data:`, `ftp:`, … — is rejected outright, so
///   a malicious server cannot read local files or hit non-HTTP internal
///   services.
/// * The href host must equal the batch endpoint host. This same-origin
///   confinement is what makes it safe to forward the server-supplied auth
///   headers on the transfer request: they only ever go back to the origin that
///   issued them, never to `169.254.169.254` (cloud metadata) or other internal
///   hosts.
///
/// Residual risk: within the endpoint's own host, the server still chooses the
/// port and path, and same-origin is host-only (it does not pin the port). A
/// server that already controls the endpoint host is the trust anchor here, so
/// this is acceptable; the header forwarding is safe precisely because the host
/// is pinned. If a future change relaxes same-host enforcement, headers must
/// NOT be forwarded cross-origin.
fn validate_transfer_href(endpoint: &str, href: &str) -> Result<()> {
    let (href_scheme, href_host) = scheme_and_host(href)
        .ok_or_else(|| Error::Protocol(alloc::format!("lfs transfer: malformed href {href:?}")))?;
    let (ep_scheme, ep_host) = scheme_and_host(endpoint).ok_or_else(|| {
        Error::Protocol(alloc::format!(
            "lfs transfer: malformed endpoint {endpoint:?}"
        ))
    })?;

    // Scheme allow-list: https always; http only if the endpoint is http.
    let scheme_ok = match href_scheme.as_str() {
        "https" => true,
        "http" => ep_scheme == "http",
        _ => false,
    };
    if !scheme_ok {
        return Err(Error::Protocol(alloc::format!(
            "lfs transfer: refusing href with scheme {href_scheme:?} (endpoint is {ep_scheme:?})"
        )));
    }

    // Same-host confinement — keeps forwarded auth headers on-origin and blocks
    // redirection to metadata / internal hosts.
    if href_host != ep_host {
        return Err(Error::Protocol(alloc::format!(
            "lfs transfer: refusing off-origin href host {href_host:?} (endpoint host {ep_host:?})"
        )));
    }

    Ok(())
}

fn map_err(e: rsurl::Error) -> Error {
    Error::Io(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_derivation() {
        assert_eq!(
            LfsClient::endpoint_from_remote("https://host/owner/repo.git"),
            "https://host/owner/repo.git/info/lfs"
        );
        assert_eq!(
            LfsClient::endpoint_from_remote("https://host/owner/repo/"),
            "https://host/owner/repo.git/info/lfs"
        );
        let c = LfsClient::new("https://host/owner/repo.git/info/lfs");
        assert_eq!(
            c.batch_url(),
            "https://host/owner/repo.git/info/lfs/objects/batch"
        );
    }

    #[test]
    fn scheme_and_host_parsing() {
        assert_eq!(
            scheme_and_host("https://Cdn.Example.com:443/a/b?x#y"),
            Some(("https".into(), "cdn.example.com".into()))
        );
        assert_eq!(
            scheme_and_host("http://user:pass@host/x"),
            Some(("http".into(), "host".into()))
        );
        assert_eq!(
            scheme_and_host("https://[::1]:8443/x"),
            Some(("https".into(), "::1".into()))
        );
        assert_eq!(scheme_and_host("not a url"), None);
        assert_eq!(scheme_and_host("https://"), None);
    }

    #[test]
    fn href_validation_blocks_ssrf() {
        let ep = "https://host.example.com/owner/repo.git/info/lfs";

        // Same-origin https href is allowed.
        assert!(validate_transfer_href(ep, "https://host.example.com/cdn/obj").is_ok());

        // E4: cross-scheme (https endpoint → http href) is rejected.
        assert!(validate_transfer_href(ep, "http://host.example.com/cdn/obj").is_err());

        // E4: non-HTTP(S) schemes are rejected outright.
        assert!(validate_transfer_href(ep, "file:///etc/passwd").is_err());
        assert!(validate_transfer_href(ep, "gopher://host.example.com/1").is_err());
        assert!(validate_transfer_href(ep, "data:text/plain,hi").is_err());

        // E4: off-origin host (e.g. cloud metadata / internal) is rejected even
        // over https.
        assert!(validate_transfer_href(ep, "https://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_transfer_href(ep, "https://evil.example.net/obj").is_err());

        // A malformed href is rejected rather than passed through.
        assert!(validate_transfer_href(ep, "://nohost").is_err());

        // With an http endpoint, an http href on the same host is allowed
        // (a plaintext endpoint can't be downgraded further).
        let http_ep = "http://localhost/repo/info/lfs";
        assert!(validate_transfer_href(http_ep, "http://localhost/obj").is_ok());
        assert!(validate_transfer_href(http_ep, "https://localhost/obj").is_ok());
    }

    #[test]
    fn buffered_download_size_is_checked_before_opening_a_connection() {
        let mut pointer = Pointer::for_content(b"");
        pointer.size = MAX_OBJECT_BYTES + 1;
        let client = LfsClient::new("https://host.example.com");
        let action = batch::Action {
            href: String::new(),
            headers: Vec::new(),
        };
        assert!(
            matches!(client.download(&pointer, &action), Err(Error::Protocol(s)) if s.contains("too large"))
        );
    }
}
