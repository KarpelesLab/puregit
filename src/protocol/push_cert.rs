//! Signed push certificates. Signing and trust decisions belong to the
//! caller. Preserve the exact payload bytes for signature verification.
use super::*;

const VERSION: &[u8] = b"certificate version 0.1\n";
const LIMIT: usize = 8 << 20;

fn invalid() -> Error {
    Error::Protocol("invalid push certificate".into())
}

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() < 256
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-./+=_".contains(&b))
}

/// Inputs for a signed push. The signing callback returns an ASCII armored
/// OpenPGP, X.509 or SSH signature over the supplied bytes.
pub struct PushSigning<'a> {
    /// Signing identity or key fingerprint followed by Unix time and zone.
    pub pusher: &'a str,
    /// Public destination name. Never put URL credentials here.
    pub pushee: &'a str,
    /// Sign the complete payload, including the server nonce and push options.
    pub sign: &'a dyn Fn(&[u8]) -> Result<Vec<u8>>,
}

/// A parsed, unverified push certificate. Verify both the signature and
/// the server-issued nonce before attributing the push to a signer.
#[derive(Debug, Clone)]
pub struct PushCertificate {
    /// Bytes covered by the signature, including all commands.
    pub payload: Vec<u8>,
    /// Detached ASCII armored signature.
    pub signature: Vec<u8>,
    /// Server nonce from the signed header, if provided.
    pub nonce: Option<String>,
    /// Push options in signed order. Compare these to the second packet list.
    pub options: Vec<Vec<u8>>,
}

fn check_signature(bytes: &[u8]) -> Result<()> {
    let first = bytes
        .split(|&b| b == b'\n')
        .next()
        .ok_or_else(invalid)?
        .trim_ascii_end();
    let label = first.strip_prefix(b"-----BEGIN ").ok_or_else(invalid)?;
    if !matches!(
        label,
        b"PGP SIGNATURE-----" | b"SSH SIGNATURE-----" | b"SIGNED MESSAGE-----"
    ) || !bytes
        .trim_ascii_end()
        .ends_with(&[b"-----END ".as_slice(), label].concat())
        || bytes.contains(&0)
    {
        return Err(invalid());
    }
    Ok(())
}

impl PushRequest {
    /// Encode a push-cert request with the server's advertised challenge.
    pub fn encode_signed(
        &self,
        options: &[String],
        nonce: &str,
        signing: &PushSigning<'_>,
    ) -> Result<Vec<u8>> {
        if self.commands.is_empty()
            || !valid_nonce(nonce)
            || signing.pusher.is_empty()
            || [signing.pusher, signing.pushee]
                .iter()
                .any(|s| s.contains(['\r', '\n', '\0']))
            || options.iter().any(|v| v.contains(['\r', '\n', '\0']))
            || (!options.is_empty() && !self.capabilities.has("push-options"))
        {
            return Err(invalid());
        }
        let mut data = VERSION.to_vec();
        data.extend(alloc::format!("pusher {}\n", signing.pusher).bytes());
        if !signing.pushee.is_empty() {
            data.extend(alloc::format!("pushee {}\n", signing.pushee).bytes());
        }
        if !nonce.is_empty() {
            data.extend(alloc::format!("nonce {nonce}\n").bytes());
        }
        for option in options {
            data.extend(alloc::format!("push-option {option}\n").bytes());
        }
        data.push(b'\n');
        for cmd in &self.commands {
            if !cmd.name.starts_with("refs/") || !crate::refs::is_valid_ref_name(&cmd.name) {
                return Err(invalid());
            }
            data.extend(alloc::format!("{} {} {}\n", cmd.old, cmd.new, cmd.name).bytes());
        }
        if data.len() > LIMIT {
            return Err(invalid());
        }
        let signature = (signing.sign)(&data)?;
        check_signature(&signature)?;
        data.extend(signature);
        if !data.ends_with(b"\n") {
            data.push(b'\n');
        }
        if data.len() > LIMIT {
            return Err(invalid());
        }
        let mut out = pktline::encode_data(
            alloc::format!("push-cert\0 {}", self.capabilities.to_wire()).as_bytes(),
        )?;
        for line in data.split_inclusive(|&b| b == b'\n') {
            out.extend(pktline::encode_data(line)?);
        }
        out.extend(pktline::encode_data(b"push-cert-end\n")?);
        self.finish(&mut out, options)?;
        Ok(out)
    }

    /// Parse either ordinary commands or a single certificate. Certified
    /// commands come exclusively from the signed bytes.
    pub fn parse_certified(
        algo: HashAlgo,
        packets: &[Packet],
    ) -> Result<(Self, Option<PushCertificate>)> {
        let mut iter = packets
            .iter()
            .skip_while(|p| matches!(p, Packet::Data(v) if v.starts_with(b"shallow ")));
        let Some(caps) = iter.next().and_then(|p| match p {
            Packet::Data(data) => data.strip_prefix(b"push-cert\0"),
            _ => None,
        }) else {
            return Self::parse(algo, packets).map(|req| (req, None));
        };
        let capabilities =
            Capabilities::parse(core::str::from_utf8(caps).map_err(|_| invalid())?.trim());
        let mut data = Vec::new();
        loop {
            let Some(Packet::Data(line)) = iter.next() else {
                return Err(invalid());
            };
            if trim_trailing_newline(line) == b"push-cert-end" {
                break;
            }
            if line.contains(&0) || data.len().saturating_add(line.len()) > LIMIT {
                return Err(invalid());
            }
            data.extend_from_slice(line);
        }
        if !matches!(iter.next(), Some(Packet::Flush)) || iter.next().is_some() {
            return Err(invalid());
        }
        let headers = data.strip_prefix(VERSION).ok_or_else(invalid)?;
        let split = headers
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or_else(invalid)?;
        let mut lines = headers[..split].split(|&b| b == b'\n');
        if !lines
            .next()
            .is_some_and(|s| s.starts_with(b"pusher ") && s.len() > 7)
        {
            return Err(invalid());
        }
        let mut nonce = None;
        let mut pushee = false;
        let mut options = Vec::new();
        for line in lines {
            if let Some(value) = line.strip_prefix(b"nonce ") {
                let text = core::str::from_utf8(value).map_err(|_| invalid())?;
                if !valid_nonce(text) || nonce.is_some() {
                    return Err(invalid());
                }
                nonce = Some(text.to_string());
            } else if let Some(value) = line.strip_prefix(b"push-option ") {
                options.push(value.to_vec());
            } else if line.starts_with(b"pushee ") && !pushee {
                pushee = true;
            } else {
                return Err(invalid());
            }
        }
        let mut commands = Vec::new();
        let mut offset = VERSION.len() + split + 2;
        for line in data[offset..].split_inclusive(|&b| b == b'\n') {
            if line.starts_with(b"-----BEGIN ") {
                break;
            }
            let line = line.strip_suffix(b"\n").ok_or_else(invalid)?;
            let text = core::str::from_utf8(line).map_err(|_| invalid())?;
            let (old, rest) = text.split_once(' ').ok_or_else(invalid)?;
            let (new, name) = rest.split_once(' ').ok_or_else(invalid)?;
            if !name.starts_with("refs/")
                || !crate::refs::is_valid_ref_name(name)
                || commands.len() >= pktline::MAX_PACKETS
            {
                return Err(invalid());
            }
            commands.push(RefUpdateCommand {
                old: ObjectId::from_hex(algo, old)?,
                new: ObjectId::from_hex(algo, new)?,
                name: name.into(),
            });
            offset += line.len() + 1;
        }
        if commands.is_empty() {
            return Err(invalid());
        }
        let signature = data.split_off(offset);
        check_signature(&signature)?;
        Ok((
            Self {
                commands,
                capabilities,
            },
            Some(PushCertificate {
                payload: data,
                signature,
                nonce,
                options,
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_commands_round_trip_without_unsigned_additions() {
        for algo in [HashAlgo::Sha1, HashAlgo::Sha256] {
            let request = PushRequest {
                commands: alloc::vec![RefUpdateCommand {
                    old: ObjectId::zero(algo),
                    new: ObjectId::from_bytes(algo, &alloc::vec![42;algo.raw_len()]).unwrap(),
                    name: "refs/heads/main".into(),
                }],
                capabilities: Capabilities::parse("report-status push-options"),
            };
            let signing = PushSigning {
                pusher: "Test <test@example.org> 12345 +0000",
                pushee: "https://example.org/repo",
                sign: &|data| {
                    assert!(data.starts_with(VERSION));
                    assert!(data.ends_with(b" refs/heads/main\n"));
                    Ok(
                        b"-----BEGIN SSH SIGNATURE-----\nfixture\n-----END SSH SIGNATURE-----\n"
                            .to_vec(),
                    )
                },
            };
            let options = alloc::vec!["first".to_string(), "second".to_string()];
            let data = request
                .encode_signed(&options, "123-sample", &signing)
                .unwrap();
            let mut packets = pktline::decode_all(&data).unwrap();
            let flush = packets.iter().position(|p| *p == Packet::Flush).unwrap();
            packets.truncate(flush + 1);
            let (decoded, cert) = PushRequest::parse_certified(algo, &packets).unwrap();
            assert_eq!(decoded.commands, request.commands);
            assert_eq!(decoded.capabilities, request.capabilities);
            let cert = cert.unwrap();
            assert_eq!(cert.nonce.as_deref(), Some("123-sample"));
            assert_eq!(cert.options, [b"first".to_vec(), b"second".to_vec()]);
            packets.insert(flush, Packet::Data(b"extra".to_vec()));
            assert!(PushRequest::parse_certified(algo, &packets).is_err());
            assert!(
                request
                    .encode_signed(&options, "bad\nnonce", &signing)
                    .is_err()
            );
        }
    }
}
