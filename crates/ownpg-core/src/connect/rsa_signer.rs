use crypto_bigint::{BoxedUint, NonZero};
use ring::rand::SystemRandom;
use ring::rsa::{KeyPair, KeyPairComponents, PublicKeyComponents};
use ring::signature::{RSA_PKCS1_SHA256, RSA_PKCS1_SHA512, RsaEncoding};
use russh::client::{AuthResult, Handle, Handler};
use russh::keys::agent::AgentIdentity;
use russh::keys::ssh_key::private::KeypairData;
use russh::keys::{Algorithm, HashAlg, PrivateKey};

pub(super) struct RsaSigner {
    pair: KeyPair,
}

impl std::fmt::Debug for RsaSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RsaSigner").finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SigningError {
    #[error("the connection ended while the key signed")]
    Connection(#[from] russh::SendError),
    #[error("the RSA key could not sign")]
    Key,
}

fn exponent_for(d: &[u8], prime: &[u8]) -> Option<Box<[u8]>> {
    let bits = |bytes: &[u8]| u32::try_from(bytes.len()).ok()?.checked_mul(8);
    let whole = BoxedUint::from_be_slice(d, bits(d)?).ok()?;
    let mut below_the_prime = prime.to_vec();
    *below_the_prime.last_mut()? &= 0xfe;
    let below_the_prime = BoxedUint::from_be_slice(&below_the_prime, bits(prime)?).ok()?;
    let below_the_prime = Option::<NonZero<BoxedUint>>::from(NonZero::new(below_the_prime))?;
    Some(whole.rem(&below_the_prime).to_be_bytes())
}

fn without_leading_zeros(bytes: &[u8]) -> &[u8] {
    let zeros = bytes.iter().take_while(|byte| **byte == 0).count();
    bytes.get(zeros..).unwrap_or_default()
}

impl RsaSigner {
    pub(super) fn of(key: &PrivateKey) -> Option<Self> {
        let KeypairData::Rsa(rsa) = key.key_data() else {
            return None;
        };
        let (public, private) = (rsa.public(), rsa.private());
        let d = private.d().as_bytes();
        let p = private.p().as_bytes();
        let q = private.q().as_bytes();
        let (d_p, d_q) = (exponent_for(d, p)?, exponent_for(d, q)?);
        KeyPair::from_components(&KeyPairComponents {
            public_key: PublicKeyComponents {
                n: public.n().as_bytes(),
                e: public.e().as_bytes(),
            },
            d,
            p,
            q,
            dP: without_leading_zeros(&d_p),
            dQ: without_leading_zeros(&d_q),
            qInv: private.iqmp().as_bytes(),
        })
        .ok()
        .map(|pair| Self { pair })
    }

    fn sign(&self, hash: HashAlg, data: &[u8]) -> Result<Vec<u8>, SigningError> {
        let padding: &'static dyn RsaEncoding = match hash {
            HashAlg::Sha512 => &RSA_PKCS1_SHA512,
            _ => &RSA_PKCS1_SHA256,
        };
        let mut signature = vec![0; self.pair.public().modulus_len()];
        self.pair
            .sign(padding, &SystemRandom::new(), data, &mut signature)
            .map_err(|_| SigningError::Key)?;
        Ok(signature)
    }

    pub(super) async fn sign_in<H: Handler>(
        &self,
        handle: &mut Handle<H>,
        user: &str,
        key: &PrivateKey,
        hash: Option<HashAlg>,
    ) -> Result<AuthResult, SigningError> {
        let hash = hash.unwrap_or(HashAlg::Sha256);
        handle
            .authenticate_publickey_with(
                user.to_owned(),
                key.public_key().clone(),
                Some(hash),
                &mut Request { signer: self, hash },
            )
            .await
    }
}

struct Request<'a> {
    signer: &'a RsaSigner,
    hash: HashAlg,
}

fn push_field(data: &mut Vec<u8>, field: &[u8]) -> Result<(), SigningError> {
    let length = u32::try_from(field.len()).map_err(|_| SigningError::Key)?;
    data.extend_from_slice(&length.to_be_bytes());
    data.extend_from_slice(field);
    Ok(())
}

impl russh::Signer for Request<'_> {
    type Error = SigningError;

    async fn auth_sign(
        &mut self,
        _key: &AgentIdentity,
        _hash: Option<HashAlg>,
        mut to_sign: Vec<u8>,
    ) -> Result<Vec<u8>, SigningError> {
        let signature = self.signer.sign(self.hash, &to_sign)?;
        let name = Algorithm::Rsa {
            hash: Some(self.hash),
        };
        let mut blob = Vec::with_capacity(signature.len().saturating_add(32));
        push_field(&mut blob, name.as_str().as_bytes())?;
        push_field(&mut blob, &signature)?;
        push_field(&mut to_sign, &blob)?;
        Ok(to_sign)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exponent_is_the_remainder_below_its_prime() {
        let number = |value: u64| value.to_be_bytes();
        for (d, prime) in [
            (1_000_003_u64, 101_u64),
            (17, 65_537),
            (u64::MAX, 4_294_967_291),
        ] {
            let remainder = exponent_for(&number(d), &number(prime)).unwrap();
            assert_eq!(
                without_leading_zeros(&remainder),
                without_leading_zeros(&number(d % (prime - 1)))
            );
        }
        assert!(exponent_for(&number(5), &[]).is_none());
        assert!(exponent_for(&number(5), &[1]).is_none());
    }

    #[test]
    fn a_key_of_a_usual_size_signs_and_a_small_one_is_left_to_the_ssh_program() {
        use ring::signature::{
            RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA512, RsaPublicKeyComponents,
        };

        let folder = tempfile::tempdir().unwrap();
        for (bits, can_sign) in [
            ("2048", true),
            ("3072", true),
            ("4096", true),
            ("1024", false),
        ] {
            let file = folder.path().join(bits);
            let made = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "rsa", "-b", bits, "-N", "", "-f"])
                .arg(&file)
                .stdout(std::process::Stdio::null())
                .status();
            if !made.is_ok_and(|status| status.success()) {
                eprintln!("ssh-keygen makes no RSA key of {bits} bits here; skipped");
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap();
            let key = russh::keys::decode_secret_key(&text, None).unwrap();
            let signer = RsaSigner::of(&key);
            assert_eq!(signer.is_some(), can_sign, "{bits}");
            let Some(signer) = signer else {
                continue;
            };
            assert!(!format!("{signer:?}").contains("d:"));
            let KeypairData::Rsa(rsa) = key.key_data() else {
                panic!("an RSA key");
            };
            let public = RsaPublicKeyComponents {
                n: rsa.public().n().as_bytes(),
                e: rsa.public().e().as_bytes(),
            };
            for (hash, rule) in [
                (HashAlg::Sha256, &RSA_PKCS1_2048_8192_SHA256),
                (HashAlg::Sha512, &RSA_PKCS1_2048_8192_SHA512),
            ] {
                let signature = signer.sign(hash, b"data").unwrap();
                public.verify(rule, b"data", &signature).unwrap();
            }
        }
    }
}
