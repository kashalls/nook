//! Signatures that `cosign` made with a key of the signer's own or as a
//! workflow on GitHub, and what GitHub attests of the images its workflows
//! build. The signatures have two formats: one that is stored under a tag made
//! from the image's digest, and since version 3 a Sigstore bundle that refers
//! to the image.

use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use nook_config::{GithubWorkflow, PublicKey, SignedBy};
use serde::{Deserialize, Serialize};
use sigstore_trust_root::{SigstoreInstance, TrustedRoot};
use sigstore_types::Sha256Hash;
use sigstore_verify::{VerificationPolicy, Verifier};

use crate::{Digest, Error, Result};

const STATEMENT: &str = "application/vnd.in-toto+json";
pub(crate) const SIGNED: &str = "https://sigstore.dev/cosign/sign/v1";
/// Where and how something was built.
pub(crate) const PROVENANCE: &str = "https://slsa.dev/provenance/v1";
/// Who vouches that a certificate is for a workflow on GitHub.
const GITHUB: &str = "https://token.actions.githubusercontent.com";

/// A signature as the registry has it, over something that is yet to be
/// checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub enum Signature {
    /// Both in base64.
    SimpleSigning { payload: String, signature: String },
    /// A Sigstore bundle, in JSON.
    Bundle(String),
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

impl Envelope {
    fn payload(&self) -> Option<Vec<u8>> {
        BASE64_STANDARD.decode(&self.payload).ok()
    }
}

fn envelope(bundle: &str) -> Option<Envelope> {
    serde_json::from_str::<Bundle>(bundle)
        .ok()?
        .dsse_envelope
        .filter(|e| e.payload_type == STATEMENT)
}

/// Whether `payload` is one of these kinds of statement about the image.
fn states(payload: &[u8], digest: &Digest, kinds: &[&str]) -> bool {
    serde_json::from_slice::<Statement>(payload).is_ok_and(|s| {
        s.kind == "https://in-toto.io/Statement/v1"
            && kinds.contains(&&s.predicate_type[..])
            && s.subject
                .iter()
                .any(|s| s.digest.sha256.as_ref() == Some(&digest.hex()))
    })
}

fn signed_with(key: &PublicKey, data: &[u8], signature: &str) -> bool {
    BASE64_STANDARD.decode(signature).is_ok_and(|s| {
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, key.point())
            .verify(data, &s)
            .is_ok()
    })
}

impl Signature {
    /// The signature in a Sigstore bundle; none if it holds something else.
    pub(crate) fn from_bundle(json: Vec<u8>) -> Option<Self> {
        let json = String::from_utf8(json).ok()?;
        envelope(&json).map(|_| Self::Bundle(json))
    }

    /// Whether this is `key`'s signature that `digest` is an image of its
    /// owner's.
    fn is_by_key(&self, digest: &Digest, key: &PublicKey) -> bool {
        match self {
            Self::SimpleSigning { payload, signature } => {
                BASE64_STANDARD.decode(payload).is_ok_and(|payload| {
                    signed_with(key, &payload, signature)
                        && serde_json::from_slice::<Simple>(&payload).is_ok_and(
                            |Simple { critical: c }| {
                                c.kind == "cosign container image signature"
                                    && c.image.digest == digest.to_string()
                            },
                        )
                })
            }
            Self::Bundle(json) => envelope(json).is_some_and(|e| {
                e.payload().is_some_and(|payload| {
                    // The signature also covers the type of the payload.
                    let head = format!("DSSEv1 {} {STATEMENT} {} ", STATEMENT.len(), payload.len());
                    let signed = [head.as_bytes(), &payload].concat();
                    // The same key may sign other statements about an image,
                    // such as what a scanner found in it.
                    e.signatures
                        .iter()
                        .any(|s| signed_with(key, &signed, &s.sig))
                        && states(&payload, digest, &[SIGNED])
                })
            }),
        }
    }

    /// Whether one of `workflow`'s runs signed or built the image with `digest`.
    fn is_by_github(
        &self,
        digest: &Digest,
        workflow: &GithubWorkflow,
        sigstore: &Verifier,
    ) -> bool {
        let Self::Bundle(json) = self else {
            return false;
        };
        let (Ok(bundle), Ok(hash), Some(payload)) = (
            serde_json::from_str(json),
            Sha256Hash::from_hex(&digest.hex()),
            envelope(json).and_then(|e| e.payload()),
        ) else {
            return false;
        };
        // Any identity: it is compared below, since only a part of it is given.
        let policy = VerificationPolicy::any_identity().require_issuer(GITHUB);
        sigstore.verify(hash, &bundle, &policy).is_ok_and(|r| {
            r.certificate_verified()
                && r.sct_verified()
                && r.tlog_verified()
                && r.issuer() == Some(GITHUB)
                && r.identity().is_some_and(|i| workflow.is(i.as_str()))
        }) && states(&payload, digest, &[SIGNED, PROVENANCE])
    }
}

/// Make sure that one of `signatures` is `signer`'s, for the image with `digest`.
pub fn check_signed(signatures: &[Signature], digest: &Digest, signer: &SignedBy) -> Result<()> {
    let found = match signer {
        SignedBy::Key(key) => signatures.iter().any(|s| s.is_by_key(digest, key)),
        SignedBy::Github(workflow) => {
            // Comes with the release, so that nothing has to be asked or
            // believed at run time.
            let sigstore = TrustedRoot::from_embedded(SigstoreInstance::PublicGood)
                .map_err(|e| e.to_string())
                .and_then(|root| Verifier::new(&root).map_err(|e| e.to_string()))
                .map_err(|e| Error::Http("Sigstore's keys".into(), e))?;
            signatures
                .iter()
                .any(|s| s.is_by_github(digest, workflow, &sigstore))
        }
    };
    if found {
        return Ok(());
    }
    Err(Error::Unsigned {
        digest: digest.clone(),
        signer: signer.to_string(),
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

        pub fn signed_by(&self) -> SignedBy {
            SignedBy::Key(self.key())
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

    fn all(signer: &Signer, simple: &Value, statement: &Value) -> [Signature; 2] {
        let simple = simple.to_string();
        [
            Signature::SimpleSigning {
                payload: BASE64_STANDARD.encode(&simple),
                signature: signer.sign(simple.as_bytes()),
            },
            Signature::from_bundle(signer.bundle(STATEMENT, statement).to_string().into()).unwrap(),
        ]
    }

    #[test]
    fn only_the_keys_signature_for_the_image_counts() {
        let (signer, other) = (Signer::new(), Signer::new());
        let (image, another) = (Digest::of(b"image"), Digest::of(b"another"));
        for s in all(&signer, &simple(&image), &statement(&image)) {
            let s = [s];
            check_signed(&s, &image, &signer.signed_by()).unwrap();
            check_signed(&s, &another, &signer.signed_by()).unwrap_err();
            check_signed(&s, &image, &other.signed_by()).unwrap_err();
            // Others' signatures beside it don't matter.
            let others = all(&other, &simple(&image), &statement(&image));
            check_signed(&[&others[..], &s].concat(), &image, &signer.signed_by()).unwrap();

            let swap = |payload: &str| {
                let text = String::from_utf8(BASE64_STANDARD.decode(payload).unwrap()).unwrap();
                BASE64_STANDARD.encode(text.replace(&image.hex(), &another.hex()))
            };
            let edited = match &s[0] {
                Signature::SimpleSigning { payload, signature } => Signature::SimpleSigning {
                    payload: swap(payload),
                    signature: signature.clone(),
                },
                Signature::Bundle(json) => {
                    let mut b: Value = serde_json::from_str(json).unwrap();
                    let payload = &mut b["dsseEnvelope"]["payload"];
                    *payload = json!(swap(payload.as_str().unwrap()));
                    Signature::Bundle(b.to_string())
                }
            };
            check_signed(&[edited], &another, &signer.signed_by()).unwrap_err();
        }
        check_signed(&[], &image, &signer.signed_by()).unwrap_err();
    }

    #[test]
    fn other_statements_about_an_image_dont_sign_it() {
        let signer = Signer::new();
        let image = Digest::of(b"image");
        let mut kind = simple(&image);
        kind["critical"]["type"] = json!("something else");
        for predicate in [
            "https://cosign.sigstore.dev/attestation/vuln/v1",
            PROVENANCE,
        ] {
            let mut other = statement(&image);
            other["predicateType"] = json!(predicate);
            for s in all(&signer, &kind, &other) {
                check_signed(&[s], &image, &signer.signed_by()).unwrap_err();
            }
        }
        let other_type = signer.bundle("text/plain", &statement(&image));
        assert_eq!(Signature::from_bundle(other_type.to_string().into()), None);
    }

    /// What GitHub attests of `ghcr.io/home-operations/sonarr`, as published.
    const ATTESTED: &str = include_str!("../testdata/github.json");
    const ATTESTED_IMAGE: &str =
        "sha256:921745682cc184349373b740a146596adb6289e3a17377cdacccebaa49f8eab0";
    /// The signature of `ghcr.io/sigstore/cosign/cosign:v3.1.5`, as published,
    /// by an account at Google.
    const ACCOUNT: &str = include_str!("../testdata/email.json");
    const ACCOUNT_IMAGE: &str =
        "sha256:191099139868a6cd02abae63f2919e0915dcaa7bcc22bda6fbd11fd0dd5599e7";

    fn github(repo: &str, workflow: Option<&str>) -> SignedBy {
        SignedBy::Github(GithubWorkflow {
            github: repo.into(),
            workflow: workflow.map(Into::into),
        })
    }

    fn check(json: &str, image: &str, signer: &SignedBy) -> Result<()> {
        let bundle = Signature::from_bundle(json.into()).unwrap();
        check_signed(&[bundle], &image.parse().unwrap(), signer)
    }

    #[test]
    fn a_workflow_on_github_signs_what_it_built() {
        let repo = "home-operations/containers";
        for workflow in [None, Some("app-builder.yaml")] {
            check(ATTESTED, ATTESTED_IMAGE, &github(repo, workflow)).unwrap();
        }
        for (image, signer) in [
            (ACCOUNT_IMAGE, github(repo, None)),
            (ATTESTED_IMAGE, github(repo, Some("other.yaml"))),
            (ATTESTED_IMAGE, github("home-operations/other", None)),
            (ATTESTED_IMAGE, Signer::new().signed_by()),
        ] {
            check(ATTESTED, image, &signer).unwrap_err();
        }
        check(ACCOUNT, ACCOUNT_IMAGE, &github("sigstore/cosign", None)).unwrap_err();
    }

    #[test]
    fn an_altered_attestation_doesnt_count() {
        let signer = github("home-operations/containers", None);
        let good: Value = serde_json::from_str(ATTESTED).unwrap();
        let account: Value = serde_json::from_str(ACCOUNT).unwrap();
        check(&good.to_string(), ATTESTED_IMAGE, &signer).unwrap();

        let material = "/verificationMaterial";
        for part in [
            "/dsseEnvelope",
            &format!("{material}/certificate"),
            &format!("{material}/tlogEntries"),
        ] {
            let mut bad = good.clone();
            *bad.pointer_mut(part).unwrap() = account.pointer(part).unwrap().clone();
            check(&bad.to_string(), ATTESTED_IMAGE, &signer).unwrap_err();
            check(&bad.to_string(), ACCOUNT_IMAGE, &signer).unwrap_err();
        }
        let mut unlogged = good.clone();
        unlogged["verificationMaterial"]["tlogEntries"] = json!([]);
        check(&unlogged.to_string(), ATTESTED_IMAGE, &signer).unwrap_err();

        let mut other = good.clone();
        let payload = other["dsseEnvelope"]["payload"].as_str().unwrap();
        let text = String::from_utf8(BASE64_STANDARD.decode(payload).unwrap()).unwrap();
        let hex = |image: &str| image.strip_prefix("sha256:").unwrap().to_string();
        let text = text.replace(&hex(ATTESTED_IMAGE), &hex(ACCOUNT_IMAGE));
        other["dsseEnvelope"]["payload"] = json!(BASE64_STANDARD.encode(text));
        check(&other.to_string(), ACCOUNT_IMAGE, &signer).unwrap_err();
    }
}
