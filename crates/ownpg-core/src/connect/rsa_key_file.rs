use russh::keys::PrivateKey;
use russh::keys::ssh_key::Mpint;
use russh::keys::ssh_key::private::{RsaKeypair, RsaPrivateKey};
use russh::keys::ssh_key::public::RsaPublicKey;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::pem::PemObject;

const INTEGER: u8 = 0x02;
const OCTETS: u8 = 0x04;
const NAME: u8 = 0x06;
const SEQUENCE: u8 = 0x30;
const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

fn take(tag: u8, der: &[u8]) -> Option<(&[u8], &[u8])> {
    let (found, rest) = der.split_first()?;
    (*found == tag).then_some(())?;
    let (short, rest) = rest.split_first()?;
    if *short < 0x80 {
        return rest.split_at_checked(usize::from(*short));
    }
    let count = usize::from(*short & 0x7f);
    (1..=3).contains(&count).then_some(())?;
    let (digits, rest) = rest.split_at_checked(count)?;
    let length = digits
        .iter()
        .fold(0_usize, |whole, digit| (whole << 8) | usize::from(*digit));
    rest.split_at_checked(length)
}

fn key_of_numbers(der: &[u8]) -> Option<PrivateKey> {
    let (mut fields, _) = take(SEQUENCE, der)?;
    let mut number = || {
        let (bytes, rest) = take(INTEGER, fields)?;
        fields = rest;
        Mpint::from_bytes(bytes).ok()
    };
    let _version = number()?;
    let (n, e, d, p, q) = (number()?, number()?, number()?, number()?, number()?);
    let (_d_p, _d_q, q_inverse) = (number()?, number()?, number()?);
    let public = RsaPublicKey::new(e, n).ok()?;
    let private = RsaPrivateKey::new(d, q_inverse, p, q).ok()?;
    RsaKeypair::new(public, private).ok().map(PrivateKey::from)
}

fn wrapped_numbers(der: &[u8]) -> Option<&[u8]> {
    let (fields, _) = take(SEQUENCE, der)?;
    let (_version, fields) = take(INTEGER, fields)?;
    let (kind, fields) = take(SEQUENCE, fields)?;
    let (name, _) = take(NAME, kind)?;
    (name == RSA).then_some(())?;
    take(OCTETS, fields).map(|(numbers, _)| numbers)
}

pub(super) fn open(text: &str) -> Option<PrivateKey> {
    match PrivateKeyDer::from_pem_slice(text.as_bytes()).ok()? {
        PrivateKeyDer::Pkcs1(key) => key_of_numbers(key.secret_pkcs1_der()),
        PrivateKeyDer::Pkcs8(key) => key_of_numbers(wrapped_numbers(key.secret_pkcs8_der())?),
        _ => None,
    }
}

pub(super) fn is_locked_in_an_older_form(text: &str) -> bool {
    text.contains("BEGIN ENCRYPTED PRIVATE KEY") || text.contains("Proc-Type: 4,ENCRYPTED")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_rsa_key_opens_in_each_form_without_a_passphrase() {
        let folder = tempfile::tempdir().unwrap();
        for form in ["PEM", "PKCS8"] {
            let file = folder.path().join(form);
            let made = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "rsa", "-b", "2048", "-m", form, "-N", "", "-f"])
                .arg(&file)
                .stdout(std::process::Stdio::null())
                .status();
            if !made.is_ok_and(|status| status.success()) {
                eprintln!("ssh-keygen makes no key in the form {form} here; skipped");
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(!is_locked_in_an_older_form(&text));
            let key = open(&text).unwrap();
            let public = std::fs::read_to_string(file.with_extension("pub")).unwrap();
            let public: russh::keys::PublicKey = public.parse().unwrap();
            assert_eq!(key.public_key().key_data(), public.key_data(), "{form}");
        }
    }

    #[test]
    fn broken_bytes_open_nothing() {
        for der in [
            &[][..],
            &[SEQUENCE],
            &[SEQUENCE, 0x82, 0x01],
            &[SEQUENCE, 0x84, 1, 1, 1, 1],
            &[SEQUENCE, 3, INTEGER, 1, 0],
            &[SEQUENCE, 2, INTEGER, 9],
        ] {
            assert!(key_of_numbers(der).is_none());
            assert!(wrapped_numbers(der).is_none());
        }
        assert!(
            open("-----BEGIN RSA PRIVATE KEY-----\nMAA=\n-----END RSA PRIVATE KEY-----\n")
                .is_none()
        );
    }
}
