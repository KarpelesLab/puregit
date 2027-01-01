//! The native `git://` protocol over a TCP stream. There is no encryption
//! or authentication. Only use this transport on a trusted network.
use super::{Service, Transport, stream};
use crate::oid::HashAlgo;
use crate::protocol::{RefAdvertisement, pktline};
use crate::{Error, Result};
use oscall::net;
use std::io::{Read, Write};
use std::time::Duration;

struct Socket(net::OwnedSocket);

impl Read for Socket {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        net::recv(&self.0, data, net::RecvFlags::empty()).map_err(Into::into)
    }
}

impl Write for Socket {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        net::send(&self.0, data, net::SendFlags::empty()).map_err(Into::into)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One connection for discovering refs and exchanging a pack.
pub struct GitTransport {
    host: String,
    authority: String,
    port: u16,
    path: Vec<u8>,
    algo: HashAlgo,
    session: Option<(Service, Socket)>,
    version_1: bool,
}

impl GitTransport {
    /// Parse a git URL. The default port is 9418. IPv6 literals use brackets.
    pub fn from_url(url: &str, algo: HashAlgo) -> Result<Self> {
        let bad = || Error::Protocol("invalid git URL".into());
        let (authority, raw) = url
            .strip_prefix("git://")
            .and_then(|s| s.split_once('/'))
            .ok_or_else(bad)?;
        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            let (host, tail) = rest.split_once(']').ok_or_else(bad)?;
            host.parse::<std::net::Ipv6Addr>().map_err(|_| bad())?;
            let port = if tail.is_empty() {
                None
            } else {
                Some(tail.strip_prefix(':').ok_or_else(bad)?)
            };
            (host, port)
        } else {
            authority
                .split_once(':')
                .map_or((authority, None), |(host, p)| (host, Some(p)))
        };
        if host.is_empty()
            || raw.is_empty()
            || authority.contains(['@', '\\'])
            || url.bytes().any(|b| b.is_ascii_control() || b == b' ')
        {
            return Err(bad());
        }
        let port = match port {
            Some(p) => p.parse::<u16>().ok().filter(|v| *v != 0).ok_or_else(bad)?,
            None => 9418,
        };
        let mut path = vec![b'/'];
        let mut bytes = raw.bytes();
        while let Some(b) = bytes.next() {
            let b = if b == b'%' {
                let mut hex = || {
                    bytes
                        .next()
                        .and_then(|v| char::from(v).to_digit(16))
                        .ok_or_else(bad)
                };
                (hex()? * 16 + hex()?) as u8
            } else {
                b
            };
            if b.is_ascii_control() {
                return Err(bad());
            }
            path.push(b);
        }
        Ok(Self {
            host: host.to_string(),
            authority: authority.to_string(),
            port,
            path,
            algo,
            session: None,
            version_1: true,
        })
    }

    /// Request protocol v1 (the default) or use the v0 greeting.
    pub fn with_version_1(mut self, enabled: bool) -> Self {
        self.version_1 = enabled;
        self
    }

    fn close(&mut self) {
        if let Some((_, mut pending)) = self.session.take() {
            let _ = pending.write_all(b"0000");
        }
    }

    fn connect(&self) -> Result<Socket> {
        let mut last = None;
        let addrs = net::resolve_vec(&self.host, self.port, net::IpVersion::Any)
            .map_err(|e| Error::Io(e.to_string()))?;
        for addr in addrs {
            let addr = net::Address::Ip(addr);
            let result = (|| {
                let socket = net::socket(addr.family(), net::Type::Stream, net::Protocol::Tcp)?;
                let timeout = Some(Duration::from_secs(60));
                net::set_recv_timeout(&socket, timeout)?;
                net::set_send_timeout(&socket, timeout)?;
                net::connect(&socket, &addr)?;
                Ok::<_, oscall::Error>(Socket(socket))
            })();
            match result {
                Ok(s) => return Ok(s),
                Err(e) => last = Some(e.to_string()),
            }
        }
        Err(Error::Io(
            last.unwrap_or_else(|| "no address for git server".into()),
        ))
    }
}

impl Drop for GitTransport {
    fn drop(&mut self) {
        self.close();
    }
}

impl Transport for GitTransport {
    fn discover(&mut self, service: Service) -> Result<RefAdvertisement> {
        self.close();
        let mut socket = self.connect()?;
        let mut line = format!("{} ", service.name()).into_bytes();
        line.extend(&self.path);
        line.extend_from_slice(format!("\0host={}\0", self.authority).as_bytes());
        if self.version_1 {
            line.extend_from_slice(b"\0version=1\0");
        }
        socket.write_all(&pktline::encode_data(&line)?)?;
        let advert = stream::advertisement(&mut socket, self.algo)?;
        self.algo = advert.object_format;
        self.session = Some((service, socket));
        Ok(advert)
    }
    fn exchange(&mut self, service: Service, request: &[u8]) -> Result<Vec<u8>> {
        stream::response(self.send(service, request)?)
    }

    fn push_pack(
        &mut self,
        commands: Vec<u8>,
        send: &mut super::PackSender<'_>,
    ) -> Result<Vec<u8>> {
        stream::push(self.send(Service::ReceivePack, &commands)?, send)
    }

    fn upload_pack_stream(&mut self, request: &[u8]) -> Result<Option<Box<dyn std::io::Read>>> {
        Ok(Some(Box::new(self.send(Service::UploadPack, request)?)))
    }
}

impl GitTransport {
    fn send(&mut self, service: Service, request: &[u8]) -> Result<Socket> {
        if self.session.as_ref().map(|(s, _)| *s) != Some(service) {
            self.discover(service)?;
        }
        let (_, mut socket) = self.session.take().unwrap();
        socket.write_all(request)?;
        Ok(socket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_git_urls() {
        let a = GitTransport::from_url("git://[::1]:1234/a%20b", HashAlgo::Sha1).unwrap();
        assert_eq!(
            (&a.host[..], a.port, &a.path[..]),
            ("::1", 1234, &b"/a b"[..])
        );
        for bad in [
            "git://host",
            "git:///a",
            "git://host:0/a",
            "git://host:65536/a",
            "git://u@host/a",
            "git://host/%00",
            "git://host/a%0a",
        ] {
            assert!(GitTransport::from_url(bad, HashAlgo::Sha1).is_err());
        }
    }
}
