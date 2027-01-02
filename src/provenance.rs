//! Checks that an archive was built by the release workflow of this repository.
//!
//! GitHub signs that for each release, in the format of [Sigstore](https://docs.sigstore.dev). The
//! key for it only exists while the workflow runs. Its certificate names the repository, the
//! workflow and the tag, and is signed by Sigstore, whose key is part of this binary. Somebody who
//! can change the files of a release, including its checksums, can therefore not forge the proof.
//!
//! That the signature was entered in Sigstore's public log is not checked.

use p256::ecdsa::signature::Verifier;
use serde_json::Value;

/// Numbers that GitHub has given to the repository and its owner. Unlike their names, they never
/// change, and nobody else can get them.
const REPOSITORY_ID: &str = "1514590856";
const OWNER_ID: &str = "197669220";

const WORKFLOW: &str = "/.github/workflows/release.yml";
const TOKEN_ISSUER: &str = "https://token.actions.githubusercontent.com";
const PAYLOAD_TYPE: &str = "application/vnd.in-toto+json";
const PREDICATE_TYPE: &str = "https://slsa.dev/provenance/v1";

/// The public keys that Sigstore signs certificates with, as points on the curve P-384: that of
/// `sigstore-intermediate`, which is valid until October 2031. See `gh attestation trusted-root`.
const SIGSTORE_KEYS: [&str; 1] = [
    "04f11552ff2b07f8d3afb836723c866d8a581417d3656ab62901df473f5bc1047d54e4257becb492eecd19887e\
     2713b1efee9b52e8bbef47f49393bf7c2d580cccb949e077887c5ded1d269ec4b718a52012af5912d0dfd18012\
     73ffd8d60a25e7",
];

/// Starts the object identifiers of what Sigstore adds to its certificates: 1.3.6.1.4.1.57264.1.
const SIGSTORE_EXTENSIONS: [u8; 9] = [0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01];

// The last numbers of these identifiers.
const ISSUER: u8 = 8;
const BUILD_SIGNER: u8 = 9;
const RUNNER: u8 = 11;
const SOURCE: u8 = 12;
const SOURCE_REF: u8 = 14;
const SOURCE_ID: u8 = 15;
const SOURCE_OWNER_ID: u8 = 17;

const SEQUENCE: u8 = 0x30;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OBJECT_ID: u8 = 0x06;
const UTF8_STRING: u8 = 0x0c;
const EXTENSIONS: u8 = 0xa3;

/// Checks that `bundle` proves that the archive `name` with this SHA-256 `digest` was built by the
/// release workflow for `tag`. Otherwise returns what is wrong.
pub fn verify(bundle: &[u8], name: &str, digest: &str, tag: &str) -> Result<(), String> {
    let bundle: Value =
        serde_json::from_slice(bundle).map_err(|err| format!("the proof is not JSON: {err}"))?;
    let field = |path: &str| bundle.pointer(path).and_then(Value::as_str);
    let bytes = |path: &str| {
        let text = field(path).ok_or_else(|| format!("the proof has no {path}"))?;
        decode_base64(text).ok_or_else(|| format!("{path} of the proof is not Base64"))
    };

    let certificate = bytes("/verificationMaterial/certificate/rawBytes")?;
    let certificate = Certificate::parse(&certificate).ok_or("its certificate is damaged")?;
    if !SIGSTORE_KEYS
        .iter()
        .any(|key| certificate.is_signed_by(key))
    {
        return Err("its certificate is not signed by a key of Sigstore that is known here".into());
    }
    certificate.check_origin(tag)?;

    let payload = bytes("/dsseEnvelope/payload")?;
    let signature = bytes("/dsseEnvelope/signatures/0/sig")?;
    let kind = field("/dsseEnvelope/payloadType").unwrap_or_default();
    if kind != PAYLOAD_TYPE || !certificate.has_signed(&signed_message(kind, &payload), &signature)
    {
        return Err("its signature does not match".to_string());
    }

    let statement: Value =
        serde_json::from_slice(&payload).map_err(|_| "the signed statement is not JSON")?;
    if statement["predicateType"] != PREDICATE_TYPE {
        return Err("the signed statement is not about a build".to_string());
    }
    let mut subjects = statement["subject"].as_array().into_iter().flatten();
    let is_built = subjects.any(|file| file["name"] == name && file["digest"]["sha256"] == digest);
    is_built
        .then_some(())
        .ok_or_else(|| format!("it is about other files than {name} with this content"))
}

/// Returns the bytes that are signed for a payload, see
/// <https://github.com/secure-systems-lab/dsse/blob/master/protocol.md>.
fn signed_message(kind: &str, payload: &[u8]) -> Vec<u8> {
    let start = format!("DSSEv1 {} {kind} {} ", kind.len(), payload.len());
    [start.as_bytes(), payload].concat()
}

/// The parts of an X.509 certificate that matter here.
struct Certificate<'a> {
    /// Everything that its issuer has signed.
    signed: &'a [u8],
    signature: &'a [u8],
    /// A point on the curve P-256.
    key: &'a [u8],
    /// The identifiers and values of its extensions.
    extensions: Vec<(&'a [u8], &'a [u8])>,
}

impl<'a> Certificate<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let mut parts = Reader(Reader(bytes).expect(SEQUENCE)?.content);
        let signed = parts.expect(SEQUENCE)?;
        parts.expect(SEQUENCE)?;
        let signature = bits(parts.expect(BIT_STRING)?)?;

        // Version, number, algorithm, issuer, validity and subject come before the key.
        let mut fields = Reader(signed.content);
        for _ in 0..6 {
            fields.next()?;
        }
        let mut key = Reader(fields.expect(SEQUENCE)?.content);
        key.expect(SEQUENCE)?;
        let key = bits(key.expect(BIT_STRING)?)?;

        let list = std::iter::from_fn(|| fields.next()).find(|field| field.tag == EXTENSIONS)?;
        let mut list = Reader(Reader(list.content).expect(SEQUENCE)?.content);
        let mut extensions = Vec::new();
        while let Some(extension) = list.next() {
            let mut extension = Reader(extension.content);
            let id = extension.expect(OBJECT_ID)?.content;
            // Some say in between whether they are critical.
            let mut rest = std::iter::from_fn(|| extension.next());
            let value = rest.find(|part| part.tag == OCTET_STRING)?;
            extensions.push((id, value.content));
        }
        Some(Self {
            signed: signed.whole,
            signature,
            key,
            extensions,
        })
    }

    /// Returns true if the owner of `key`, a point on the curve P-384, has signed the certificate.
    fn is_signed_by(&self, key: &str) -> bool {
        use p384::ecdsa::{Signature, VerifyingKey};
        let key = decode_hex(key).and_then(|key| VerifyingKey::from_sec1_bytes(&key).ok());
        let signature = Signature::from_der(self.signature).ok();
        key.zip(signature)
            .is_some_and(|(key, signature)| key.verify(self.signed, &signature).is_ok())
    }

    /// Returns true if the owner of the certificate has signed `message`.
    fn has_signed(&self, message: &[u8], signature: &[u8]) -> bool {
        use p256::ecdsa::{Signature, VerifyingKey};
        let key = VerifyingKey::from_sec1_bytes(self.key).ok();
        let signature = Signature::from_der(signature).ok();
        key.zip(signature)
            .is_some_and(|(key, signature)| key.verify(message, &signature).is_ok())
    }

    /// Returns what Sigstore has found out about the one that asked for the certificate.
    fn claim(&self, number: u8) -> &'a str {
        let id = [&SIGSTORE_EXTENSIONS[..], &[number]].concat();
        let mut found = self.extensions.iter().filter(|(other, _)| *other == id);
        let (Some((_, value)), None) = (found.next(), found.next()) else {
            return "";
        };
        let text = Reader(value).expect(UTF8_STRING);
        text.and_then(|text| std::str::from_utf8(text.content).ok())
            .unwrap_or_default()
    }

    /// Checks that the certificate was given to the release workflow of this repository for `tag`.
    fn check_origin(&self, tag: &str) -> Result<(), String> {
        let tag = format!("refs/tags/{tag}");
        let workflow = format!("{}{WORKFLOW}@{tag}", self.claim(SOURCE));
        let expected = [
            (ISSUER, TOKEN_ISSUER),
            (SOURCE_ID, REPOSITORY_ID),
            (SOURCE_OWNER_ID, OWNER_ID),
            (SOURCE_REF, &tag),
            (BUILD_SIGNER, &workflow),
            (RUNNER, "github-hosted"),
        ];
        for (number, value) in expected {
            let found = self.claim(number);
            if found != value {
                return Err(format!(
                    "it was built by something else than the release workflow of callwake for this \
                     version: expected {value}, found '{found}'"
                ));
            }
        }
        Ok(())
    }
}

/// Returns the whole bytes of a bit string.
fn bits<'a>(element: Element<'a>) -> Option<&'a [u8]> {
    // The first byte is the number of bits that are left over.
    element.content.strip_prefix(&[0])
}

/// A value in the encoding of certificates, DER.
#[derive(Clone, Copy)]
struct Element<'a> {
    tag: u8,
    content: &'a [u8],
    /// The content with the tag and the length.
    whole: &'a [u8],
}

/// Reads one value after the other.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn next(&mut self) -> Option<Element<'a>> {
        let (&tag, rest) = self.0.split_first()?;
        let (&first, rest) = rest.split_first()?;
        // Longer lengths come in as many bytes as the first one says.
        let (length, rest) = match first {
            0..=0x7f => (usize::from(first), rest),
            0x81..=0x83 => {
                let (bytes, rest) = rest.split_at_checked(usize::from(first & 0x7f))?;
                let length = bytes
                    .iter()
                    .fold(0, |sum, byte| sum << 8 | usize::from(*byte));
                (length, rest)
            }
            _ => return None,
        };
        let (content, rest) = rest.split_at_checked(length)?;
        let (whole, _) = self.0.split_at_checked(self.0.len() - rest.len())?;
        self.0 = rest;
        Some(Element {
            tag,
            content,
            whole,
        })
    }

    fn expect(&mut self, tag: u8) -> Option<Element<'a>> {
        self.next().filter(|element| element.tag == tag)
    }
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=').as_bytes();
    let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
    for group in text.chunks(4) {
        let mut bits = 0_u32;
        for byte in group {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
            bits = bits << 6 | u32::from(value);
        }
        bits <<= 6 * (4 - group.len());
        let whole = match group.len() {
            1 => return None,
            count => count - 1,
        };
        bytes.extend(&bits.to_be_bytes()[1..=whole]);
    }
    Some(bytes)
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u8>> = text
        .chars()
        .map(|digit| u8::try_from(digit.to_digit(16)?).ok())
        .collect();
    let digits = digits?;
    let (pairs, _) = digits.as_chunks::<2>();
    Some(pairs.iter().map(|[high, low]| high << 4 | low).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What GitHub has signed for version 1.2.1.
    const BUNDLE: &str = include_str!("../tests/fixtures/release-v1.2.1.sigstore.json");
    const NAME: &str = "callwake-v1.2.1-x86_64-pc-windows-msvc.zip";
    const DIGEST: &str = "fb5f1a40c9eaa651c091c9e8e0a9142c45b19afae8aa80bf7048c75b2b05ddb1";

    fn encode_base64(bytes: &[u8]) -> String {
        const DIGITS: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut text = String::new();
        for group in bytes.chunks(3) {
            let byte = |at: usize| u32::from(group.get(at).copied().unwrap_or(0));
            let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
            for at in 0..4 {
                let digit = DIGITS[(bits >> (18 - 6 * at) & 63) as usize];
                text.push(if at > group.len() { '=' } else { digit.into() });
            }
        }
        text
    }

    /// Returns the proof with the bytes at `path` changed.
    fn changed(path: &str, change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut bundle: Value = serde_json::from_str(BUNDLE).unwrap();
        let text = bundle.pointer_mut(path).unwrap();
        let mut bytes = decode_base64(text.as_str().unwrap()).unwrap();
        change(&mut bytes);
        *text = encode_base64(&bytes).into();
        serde_json::to_vec(&bundle).unwrap()
    }

    fn replace(bytes: &mut [u8], old: &str, new: &str) {
        assert_eq!(old.len(), new.len());
        let mut places = 0..=bytes.len() - old.len();
        let at = places.find(|at| bytes[*at..].starts_with(old.as_bytes()));
        bytes[at.unwrap()..][..new.len()].copy_from_slice(new.as_bytes());
    }

    #[test]
    fn proof_of_a_real_release_is_accepted() {
        verify(BUNDLE.as_bytes(), NAME, DIGEST, "v1.2.1").unwrap();
    }

    #[test]
    fn proof_of_something_else_is_refused() {
        let refusal = |name: &str, digest: &str, tag: &str| {
            verify(BUNDLE.as_bytes(), name, digest, tag).unwrap_err()
        };
        let other = DIGEST.replace("fb5f", "fb5e");
        assert!(refusal(NAME, &other, "v1.2.1").contains("other files"));
        let arm = NAME.replace("x86_64", "aarch64");
        assert!(refusal(&arm, DIGEST, "v1.2.1").contains("other files"));
        // An old release that is passed off as a new one.
        let error = refusal(NAME, DIGEST, "v1.2.2");
        assert!(error.contains("refs/tags/v1.2.2"), "{error}");
        assert!(error.contains("'refs/tags/v1.2.1'"), "{error}");
    }

    #[test]
    fn forged_proofs_are_refused() {
        let refusal = |bundle: &[u8]| verify(bundle, NAME, DIGEST, "v1.2.1").unwrap_err();
        let statement = "/dsseEnvelope/payload";
        let other = changed(statement, |text| replace(text, "fb5f1a40", "00000000"));
        assert_eq!(refusal(&other), "its signature does not match");
        let signature = changed("/dsseEnvelope/signatures/0/sig", |bytes| bytes[20] ^= 1);
        assert_eq!(refusal(&signature), "its signature does not match");

        let certificate = "/verificationMaterial/certificate/rawBytes";
        for (old, new) in [("1514590856", "1514590857"), ("v1.2.1", "v1.2.2")] {
            let other = changed(certificate, |bytes| replace(bytes, old, new));
            let error = refusal(&other);
            assert!(error.contains("not signed by a key of Sigstore"), "{error}");
        }
        // Cut off at any place, it is damaged or not signed, and nothing panics.
        for length in 0..decode_length(certificate) {
            refusal(&changed(certificate, |bytes| bytes.truncate(length)));
        }
        for text in ["", "{}", "[]", "{\"verificationMaterial\":{}}"] {
            refusal(text.as_bytes());
        }
    }

    fn decode_length(path: &str) -> usize {
        let bundle: Value = serde_json::from_str(BUNDLE).unwrap();
        let text = bundle.pointer(path).and_then(Value::as_str).unwrap();
        decode_base64(text).unwrap().len()
    }

    #[test]
    fn certificates_of_other_workflows_are_refused() {
        let bundle: Value = serde_json::from_str(BUNDLE).unwrap();
        let path = "/verificationMaterial/certificate/rawBytes";
        let bytes = decode_base64(bundle.pointer(path).unwrap().as_str().unwrap()).unwrap();
        let check = |bytes: &[u8]| {
            let certificate = Certificate::parse(bytes).unwrap();
            certificate.check_origin("v1.2.1")
        };
        check(&bytes).unwrap();
        for number in [
            ISSUER,
            BUILD_SIGNER,
            RUNNER,
            SOURCE,
            SOURCE_REF,
            SOURCE_ID,
            SOURCE_OWNER_ID,
        ] {
            let certificate = Certificate::parse(&bytes).unwrap();
            let claim = certificate.claim(number).as_ptr() as usize - bytes.as_ptr() as usize;
            let mut other = bytes.clone();
            other[claim + 3] ^= 1;
            let error = check(&other).unwrap_err();
            assert!(error.contains("something else"), "{number}: {error}");
        }
    }

    #[test]
    fn base64_is_decoded() {
        for text in ["", "a", "ab", "abc", "abcd", "\0\u{ff}\u{3f}\u{3e}"] {
            let encoded = encode_base64(text.as_bytes());
            assert_eq!(decode_base64(&encoded).unwrap(), text.as_bytes());
        }
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");
        for wrong in ["a", "ab c", "ab\n", "a===", "äb"] {
            assert!(decode_base64(wrong).is_none(), "{wrong:?}");
        }
    }
}
