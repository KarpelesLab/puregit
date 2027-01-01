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

#[cfg(feature = "ssh")]
const CERT_ALGORITHMS: &[&str] = &[
    "ssh-ed25519",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "rsa-sha2-256",
    "rsa-sha2-512",
];

/// Check the issuer's signature here. Trust in that issuer, the time
/// window and the principal are separate allowed-signers decisions.
#[cfg(feature = "ssh")]
pub(super) fn certificate(kind: &str, key: &[u8]) -> Result<puressh::cert::Certificate> {
    use puressh::cert::{CertType, Certificate};
    let invalid = |_| Error::Protocol("ssh signature: invalid user certificate".into());
    let cert = Certificate::parse(&ssh_key_blob(kind, key)).map_err(invalid)?;
    cert.check_type(CertType::User).map_err(invalid)?;
    cert.verify_ca_signature(CERT_ALGORITHMS).map_err(invalid)?;
    Ok(cert)
}

impl SshSig {
    pub(super) fn verify(&self, message: &[u8]) -> Result<()> {
        let invalid = || Error::Protocol("ssh signature: verification failed".into());
        match (self.key_type.as_str(), self.signature_type.as_slice()) {
            #[cfg(feature = "ssh")]
            (name, algorithm) if name.ends_with("-cert-v01@openssh.com") => {
                if !CERT_ALGORITHMS
                    .contains(&core::str::from_utf8(algorithm).map_err(|_| invalid())?)
                {
                    return Err(invalid());
                }
                let cert = certificate(name, &self.public_key)?;
                let mut signature = Vec::new();
                write_ssh_string(&mut signature, algorithm);
                write_ssh_string(&mut signature, &self.signature);
                cert.embedded_verifier(&signature)
                    .and_then(|key| key.verify(message, &signature))
                    .map_err(|_| invalid())
            }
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

/// A caller-owned signing key. No key files or agents are consulted.
/// For RSA and ECDSA, use the validated key constructors in `purecrypto`.
pub enum SshSigningKey<'a> {
    /// Ed25519 private seed, as for [sign_ssh_ed25519].
    Ed25519(&'a [u8; 32]),
    /// RSA (at least 2048 bits), signing with rsa-sha2-512.
    Rsa(&'a purecrypto::rsa::BoxedRsaPrivateKey),
    /// NIST P-256, P-384 or P-521.
    Ecdsa(&'a purecrypto::ec::BoxedEcdsaPrivateKey),
}

/// RFC 4251 positive mpints use a leading zero when the top bit is set.
fn write_positive(out: &mut Vec<u8>, value: &purecrypto::bignum::BoxedUint) {
    let len = (value.bit_len() + 1).div_ceil(8);
    write_ssh_string(out, &value.to_be_bytes(len));
}

impl SshSigningKey<'_> {
    /// Return ASCII-armored SSHSIG bytes for Git's signature namespace.
    pub fn sign(&self, message: &[u8]) -> Result<Vec<u8>> {
        use purecrypto::ec::CurveId;
        let failed = || Error::Protocol("ssh signature: signing failed".into());
        let mut public = Vec::new();
        match self {
            Self::Ed25519(seed) => Ok(sign_ssh_ed25519(message, seed)),
            Self::Rsa(key) => {
                let pk = key.public_key();
                if !(2048..=16384).contains(&pk.modulus().bit_len()) || pk.exponent().bit_len() > 64
                {
                    return Err(Error::Unsupported(
                        "ssh signature: unsupported RSA key size".into(),
                    ));
                }
                write_ssh_string(&mut public, b"ssh-rsa");
                write_positive(&mut public, pk.exponent());
                write_positive(&mut public, pk.modulus());
                let signature = key
                    .sign_pkcs1v15::<Sha512>(&ssh_input(message))
                    .map_err(|_| failed())?;
                Ok(ssh_armor(&public, b"rsa-sha2-512", &signature))
            }
            Self::Ecdsa(key) => {
                let input = ssh_input(message);
                let (curve, signature) = match key.curve() {
                    CurveId::P256 => ("nistp256", key.sign::<Sha256>(&input)),
                    CurveId::P384 => ("nistp384", key.sign::<Sha384>(&input)),
                    CurveId::P521 => ("nistp521", key.sign::<Sha512>(&input)),
                    _ => {
                        return Err(Error::Unsupported(
                            "ssh signature: unsupported ECDSA curve".into(),
                        ));
                    }
                };
                let signature = signature.map_err(|_| failed())?;
                let name = alloc::format!("ecdsa-sha2-{curve}");
                write_ssh_string(&mut public, name.as_bytes());
                write_ssh_string(&mut public, curve.as_bytes());
                write_ssh_string(&mut public, &key.public_key().to_sec1());
                let mut encoded = Vec::new();
                write_positive(&mut encoded, signature.r());
                write_positive(&mut encoded, signature.s());
                Ok(ssh_armor(&public, name.as_bytes(), &encoded))
            }
        }
    }

    /// Sign an unsigned commit and append its multiline gpgsig header.
    pub fn sign_commit(&self, commit: &crate::object::Commit) -> Result<crate::object::Commit> {
        if commit.signature().is_some() {
            return Err(Error::Protocol("commit already signed".into()));
        }
        let mut signed = commit.clone();
        signed.append_signature(&self.sign(&commit.serialize())?);
        Ok(signed)
    }

    /// Sign an unsigned annotated tag. Put the armor on a new line and
    /// include the line ending in the signed payload.
    pub fn sign_tag(&self, tag: &crate::object::Tag) -> Result<crate::object::Tag> {
        if tag.signature().is_some() {
            return Err(Error::Protocol("tag already signed".into()));
        }
        let mut signed = tag.clone();
        if !signed.message.is_empty() && !signed.message.ends_with(b"\n") {
            signed.message.push(b'\n');
        }
        let armor = self.sign(&signed.serialize())?;
        signed.message.extend(armor);
        Ok(signed)
    }
}
