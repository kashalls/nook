//! Signatures that `cosign` made with a key of the signer's own. It has two
//! formats: one that is stored under a tag made from the image's digest, and
//! since version 3 a Sigstore bundle that refers to the image.

use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use tarn_config::PublicKey;

use crate::{Digest, Error, Result};

const STATEMENT: &str = "application/vnd.in-toto+json";

/// A signature as the registry has it, over something that is yet to be
/// checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Signature {
    pub format: Format,
    /// What was signed, in base64.
    pub payload: String,
    /// In base64.
    pub signature: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Format {
    SimpleSigning,
    Bundle,
}

#[derive(Deserialize)]
struct Simple {
    critical: Critical,
}

#[derive(Deserialize)]
struct Critical {
    #[serde(rename = "type")]
    kind: String,
    image: SimpleImage,
}

#[derive(Deserialize)]
struct SimpleImage {
    #[serde(rename = "docker-manifest-digest")]
    digest: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Statement {
    #[serde(rename = "_type")]
    kind: String,
    predicate_type: String,
    subject: Vec<Subject>,
}

#[derive(Deserialize)]
struct Subject {
    digest: SubjectDigest,
}

#[derive(Deserialize)]
struct SubjectDigest {
    sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bundle {
    dsse_envelope: Option<Envelope>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    payload: String,
    payload_type: String,
    signatures: Vec<EnvelopeSignature>,
}

#[derive(Deserialize)]
struct EnvelopeSignature {
    sig: String,
}

impl Signature {
    /// The signatures in a Sigstore bundle; none if it holds something else.
    pub(crate) fn from_bundle(json: &[u8]) -> Vec<Self> {
        let Ok(Bundle {
            dsse_envelope: Some(e),
        }) = serde_json::from_slice(json)
        else {
            return Vec::new();
        };
        if e.payload_type != STATEMENT {
            return Vec::new();
        }
        e.signatures
            .into_iter()
            .map(|s| Self {
                format: Format::Bundle,
                payload: e.payload.clone(),
                signature: s.sig,
            })
            .collect()
    }

    /// Whether this is `key`'s signature that `digest` is an image of its
    /// owner's.
    fn holds(&self, digest: &Digest, key: &PublicKey) -> bool {
        let (Ok(payload), Ok(signature)) = (
            BASE64_STANDARD.decode(&self.payload),
            BASE64_STANDARD.decode(&self.signature),
        ) else {
            return false;
        };
        // A bundle's signature also covers the type of its payload.
        let signed = match self.format {
            Format::SimpleSigning => payload.clone(),
            Format::Bundle => [
                format!("DSSEv1 {} {STATEMENT} {} ", STATEMENT.len(), payload.len()).as_bytes(),
                &payload,
            ]
            .concat(),
        };
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, key.point())
            .verify(&signed, &signature)
            .is_ok()
            && match self.format {
                Format::SimpleSigning => serde_json::from_slice::<Simple>(&payload).is_ok_and(
                    |Simple { critical: c }| {
                        c.kind == "cosign container image signature"
                            && c.image.digest == digest.to_string()
                    },
                ),
                // The same key may sign other statements about an image, such
                // as what a scanner found in it.
                Format::Bundle => serde_json::from_slice::<Statement>(&payload).is_ok_and(|s| {
                    s.kind == "https://in-toto.io/Statement/v1"
                        && s.predicate_type == "https://sigstore.dev/cosign/sign/v1"
                        && s.subject
                            .iter()
                            .any(|s| s.digest.sha256.as_ref() == Some(&digest.hex()))
                }),
            }
    }
}

/// Make sure that one of `signatures` is `key`'s, for the image with `digest`.
pub fn check_signed(signatures: &[Signature], digest: &Digest, key: &PublicKey) -> Result<()> {
    if signatures.iter().any(|s| s.holds(digest, key)) {
        return Ok(());
    }
    Err(Error::Unsigned {
        digest: digest.clone(),
        key: key.fingerprint(),
        found: signatures.len(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use serde_json::{Value, json};

    use super::*;

    pub struct Signer(EcdsaKeyPair);

    impl Signer {
        pub fn new() -> Self {
            Self(EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING).unwrap())
        }

        pub fn key(&self) -> PublicKey {
            let mut der =
                hex::decode("3059301306072a8648ce3d020106082a8648ce3d030107034200").unwrap();
            der.extend(self.0.public_key().as_ref());
            format!(
                "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
                BASE64_STANDARD.encode(der)
            )
            .parse()
            .unwrap()
        }

        pub fn sign(&self, data: &[u8]) -> String {
            let s = self.0.sign(&SystemRandom::new(), data).unwrap();
            BASE64_STANDARD.encode(s)
        }

        pub fn bundle(&self, payload_type: &str, statement: &Value) -> Value {
            let payload = statement.to_string();
            let signed = format!(
                "DSSEv1 {} {payload_type} {} {payload}",
                payload_type.len(),
                payload.len()
            );
            json!({
                "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
                "verificationMaterial": { "publicKey": { "hint": "x" } },
                "dsseEnvelope": {
                    "payload": BASE64_STANDARD.encode(&payload), "payloadType": payload_type,
                    "signatures": [{ "sig": self.sign(signed.as_bytes()) }]
                }
            })
        }
    }

    pub fn statement(digest: &Digest) -> Value {
        json!({
            "_type": "https://in-toto.io/Statement/v1",
            "subject": [{ "digest": { "sha256": digest.hex() } }],
            "predicateType": "https://sigstore.dev/cosign/sign/v1", "predicate": {}
        })
    }

    pub fn simple(digest: &Digest) -> Value {
        json!({
            "critical": {
                "identity": { "docker-reference": "ghcr.io/a/b" },
                "image": { "docker-manifest-digest": digest.to_string() },
                "type": "cosign container image signature"
            },
            "optional": null
        })
    }

    fn all(signer: &Signer, simple: &Value, statement: &Value) -> [Vec<Signature>; 2] {
        let simple = simple.to_string();
        [
            vec![Signature {
                format: Format::SimpleSigning,
                payload: BASE64_STANDARD.encode(&simple),
                signature: signer.sign(simple.as_bytes()),
            }],
            Signature::from_bundle(signer.bundle(STATEMENT, statement).to_string().as_bytes()),
        ]
    }

    #[test]
    fn only_the_keys_signature_for_the_image_counts() {
        let (signer, other) = (Signer::new(), Signer::new());
        let (image, another) = (Digest::of(b"image"), Digest::of(b"another"));
        for s in all(&signer, &simple(&image), &statement(&image)) {
            assert_eq!(s.len(), 1);
            check_signed(&s, &image, &signer.key()).unwrap();
            check_signed(&s, &another, &signer.key()).unwrap_err();
            check_signed(&s, &image, &other.key()).unwrap_err();
            // Others' signatures beside it don't matter.
            let [a, b] = all(&other, &simple(&image), &statement(&image));
            check_signed(&[a, b, s.clone()].concat(), &image, &signer.key()).unwrap();

            // One kind of payload can't be passed off as the other.
            let mut swapped = s[0].clone();
            swapped.format = match s[0].format {
                Format::SimpleSigning => Format::Bundle,
                Format::Bundle => Format::SimpleSigning,
            };
            check_signed(&[swapped], &image, &signer.key()).unwrap_err();
            let mut edited = s[0].clone();
            edited.payload = BASE64_STANDARD.encode(
                String::from_utf8(BASE64_STANDARD.decode(&edited.payload).unwrap())
                    .unwrap()
                    .replace(&image.hex(), &another.hex()),
            );
            check_signed(&[edited], &another, &signer.key()).unwrap_err();
        }
        check_signed(&[], &image, &signer.key()).unwrap_err();
    }

    #[test]
    fn other_statements_about_an_image_dont_sign_it() {
        let signer = Signer::new();
        let image = Digest::of(b"image");
        let mut scan = statement(&image);
        scan["predicateType"] = json!("https://cosign.sigstore.dev/attestation/vuln/v1");
        let mut kind = simple(&image);
        kind["critical"]["type"] = json!("something else");
        for s in all(&signer, &kind, &scan) {
            check_signed(&s, &image, &signer.key()).unwrap_err();
        }
        let other_type = signer.bundle("text/plain", &statement(&image));
        assert!(Signature::from_bundle(other_type.to_string().as_bytes()).is_empty());
    }
}
