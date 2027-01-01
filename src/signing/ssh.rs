//! SSH wire formats for public keys and signatures.
use super::*;
use purecrypto::hash::Sha384;

impl<'a> SshReader<'a> {
    pub(super) fn finish(&self) -> Result<()> {
        if self.pos != self.data.len() {
            return Err(Error::Protocol("ssh signature: trailing data".into()));
        }
        Ok(())
    }

    // SSH mpints include a sign bit. Require a canonical, positive integer
    // and bound its size before handing it to the verification library.
    fn positive(&mut self, max_bytes: usize) -> Result<&'a [u8]> {
        let bytes = self.string()?;
        let value = match bytes {
            [0, high, ..] if *high >= 128 => &bytes[1..],
            [1..=127, ..] => bytes,
            _ => return Err(Error::Protocol("ssh signature: invalid integer".into())),
        };
        if value.len() > max_bytes {
            return Err(Error::Protocol("ssh signature: oversized integer".into()));
        }
        Ok(value)
    }
}

impl SshSig {
    pub(super) fn verify(&self, message: &[u8]) -> Result<()> {
        let invalid = || Error::Protocol("ssh signature: verification failed".into());
        match (self.key_type.as_str(), self.signature_type.as_slice()) {
            ("ssh-ed25519", b"ssh-ed25519") => {
                let key = self
                    .public_key
                    .as_slice()
                    .try_into()
                    .map_err(|_| invalid())?;
                let sig = self
                    .signature
                    .as_slice()
                    .try_into()
                    .map_err(|_| invalid())?;
                Ed25519PublicKey::from_bytes(key)
                    .verify(message, &Ed25519Signature::from_bytes(sig))
                    .map_err(|_| invalid())
            }
            ("ssh-rsa", algorithm @ (b"rsa-sha2-256" | b"rsa-sha2-512")) => {
                let mut key = SshReader::new(&self.public_key);
                let exponent = key.positive(8)?;
                let modulus = key.positive(2048)?;
                key.finish()?;
                if modulus.len() < 128
                    || exponent == [1]
                    || exponent.last().unwrap() & 1 == 0
                    || modulus.last().unwrap() & 1 == 0
                {
                    return Err(invalid());
                }
                let hash = if algorithm == b"rsa-sha2-256" { 8 } else { 10 };
                verify_rsa(hash, message, &self.signature, modulus, exponent).map_err(|_| invalid())
            }
            (name, algorithm)
                if name.starts_with("ecdsa-sha2-") && algorithm == name.as_bytes() =>
            {
                let mut key = SshReader::new(&self.public_key);
                let curve = key.string()?;
                let point = key.string()?;
                key.finish()?;
                let (curve, width, digest) = match (name, curve) {
                    ("ecdsa-sha2-nistp256", b"nistp256") => (
                        PgpCurve::P256,
                        32,
                        Sha256::digest(message).as_ref().to_vec(),
                    ),
                    ("ecdsa-sha2-nistp384", b"nistp384") => (
                        PgpCurve::P384,
                        48,
                        Sha384::digest(message).as_ref().to_vec(),
                    ),
                    ("ecdsa-sha2-nistp521", b"nistp521") => (
                        PgpCurve::P521,
                        66,
                        Sha512::digest(message).as_ref().to_vec(),
                    ),
                    _ => return Err(invalid()),
                };
                if point.first() != Some(&4) || point.len() != 1 + 2 * width {
                    return Err(invalid());
                }
                let mut sig = SshReader::new(&self.signature);
                let r = sig.positive(width)?;
                let s = sig.positive(width)?;
                sig.finish()?;
                verify_ecdsa(curve, point, r, s, &digest).map_err(|_| invalid())
            }
            _ => Err(Error::Unsupported(
                "ssh signature: unsupported key or signature algorithm".into(),
            )),
        }
    }
}
