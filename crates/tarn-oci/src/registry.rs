//! The parts of the OCI distribution protocol that pulling needs.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde::{Deserialize, Serialize};

use crate::digest::Hashing;
use crate::signature::{Format, Signature};
use crate::{Digest, Error, Http, Reference, Response, Result};

const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

const BUNDLE: &str = "application/vnd.dev.sigstore.bundle.v0.3+json";
const SIMPLE_SIGNING: &str = "application/vnd.dev.cosign.simplesigning.v1+json";
/// Says what a bundle is about, if the signer added it.
const PREDICATE: &str = "dev.sigstore.bundle.predicateType";
const SIGNED: &str = "https://sigstore.dev/cosign/sign/v1";

/// More than this many signatures of one image aren't looked at.
const MAX_SIGNATURES: usize = 32;
const MAX_SIGNATURE: u64 = 256 << 10;
/// Manifests and configs are small JSON documents.
const MAX_JSON: u64 = 4 << 20;
const MAX_TOKEN: u64 = 64 << 10;
/// The runtime's specification allows any number; overlayfs images stop at 127.
const MAX_LAYERS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: Digest,
    pub size: u64,
    #[serde(default)]
    platform: Option<Platform>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Platform {
    architecture: String,
    os: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    manifests: Vec<Descriptor>,
    config: Option<Descriptor>,
    #[serde(default)]
    layers: Vec<Descriptor>,
}

/// What refers to an image, or what such a thing consists of.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Part {
    #[serde(default)]
    media_type: String,
    #[serde(default)]
    artifact_type: String,
    digest: Digest,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Parts {
    manifests: Vec<Part>,
    layers: Vec<Part>,
}

/// What the image says about running it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Config {
    pub user: String,
    pub env: Vec<String>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub working_dir: String,
    pub stop_signal: Option<String>,
}

#[derive(Deserialize)]
struct RootFs {
    diff_ids: Vec<Digest>,
}

#[derive(Deserialize)]
struct ImageConfig {
    architecture: String,
    os: String,
    #[serde(default)]
    config: Option<Config>,
    rootfs: RootFs,
}

/// An image for this platform, checked against its digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// The digest of the image's own manifest.
    pub manifest: Digest,
    pub config: Config,
    /// Compressed layers, lowest first, each with the digest of its contents
    /// once decompressed.
    pub layers: Vec<(Descriptor, Digest)>,
}

pub struct Client<'a> {
    http: &'a dyn Http,
    image: Reference,
    architecture: &'a str,
    token: RefCell<Option<String>>,
}

fn io_err(what: &str) -> impl Fn(io::Error) -> Error + '_ {
    move |e| Error::Io(what.to_string(), e)
}

fn read_limited(body: impl Read, limit: u64, what: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    body.take(limit + 1)
        .read_to_end(&mut out)
        .map_err(io_err(what))?;
    if out.len() as u64 > limit {
        return Err(Error::TooBig(what.to_string(), limit));
    }
    Ok(out)
}

fn check(what: &str, want: &Digest, got: &Digest) -> Result<()> {
    if want == got {
        return Ok(());
    }
    Err(Error::Mismatch {
        what: what.to_string(),
        want: want.to_string(),
        got: got.to_string(),
    })
}

fn json<'de, T: Deserialize<'de>>(what: &str, data: &'de [u8]) -> Result<T> {
    serde_json::from_slice(data).map_err(|e| Error::Invalid(format!("{what}: {e}")))
}

/// The parameters of a `Bearer key="value",...` challenge.
fn challenge(header: &str) -> Option<Vec<(&str, &str)>> {
    let (scheme, mut rest) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let mut out = Vec::new();
    while let Some((key, after)) = rest.split_once("=\"") {
        let (value, after) = after.split_once('"')?;
        out.push((key.trim_matches([' ', ',']), value));
        rest = after;
    }
    Some(out)
}

fn query_value(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Document {
    Manifest,
    Config,
}

/// The image `name` with `digest`, from a directory [`Client::fetch`] filled.
/// Nothing there is trusted: every document is checked again, and layers are
/// when they are packed.
pub fn stored(name: &Reference, architecture: &str, digest: &Digest, dir: &Path) -> Result<Image> {
    read_image(name, architecture, digest, &|_, d, limit| {
        let path = dir.join(d.hex());
        let what = path.display().to_string();
        read_limited(fs::File::open(&path).map_err(io_err(&what))?, limit, &what)
    })
}

/// Reads a document of at most so many bytes.
type Load<'a> = &'a dyn Fn(Document, &Digest, u64) -> Result<Vec<u8>>;

/// Follow `digest` to the image for `architecture` and its config.
fn read_image(name: &Reference, architecture: &str, digest: &Digest, load: Load) -> Result<Image> {
    let manifest = |digest: &Digest| {
        let what = format!("the manifest of {name}");
        let body = load(Document::Manifest, digest, MAX_JSON)?;
        check(&what, digest, &Digest::of(&body))?;
        json::<Manifest>(&what, &body)
    };
    let mut digest = digest.clone();
    let mut m = manifest(&digest)?;
    if !m.manifests.is_empty() {
        if m.config.is_some() {
            return Err(Error::Invalid(format!(
                "{name} is both an index and an image"
            )));
        }
        let d = m
            .manifests
            .iter()
            .find(|d| {
                d.platform
                    .as_ref()
                    .is_some_and(|p| p.os == "linux" && p.architecture == architecture)
            })
            .ok_or_else(|| {
                Error::Invalid(format!("{name} has no image for linux/{architecture}"))
            })?;
        digest = d.digest.clone();
        m = manifest(&digest)?;
    }
    let config = m
        .config
        .ok_or_else(|| Error::Invalid(format!("{name} is not an image")))?;
    if m.layers.len() > MAX_LAYERS {
        return Err(Error::TooBig(
            "the number of layers".into(),
            MAX_LAYERS as u64,
        ));
    }
    let what = format!("the config of {name}");
    if config.size > MAX_JSON {
        return Err(Error::TooBig(what, MAX_JSON));
    }
    let body = load(Document::Config, &config.digest, config.size)?;
    check(&what, &config.digest, &Digest::of(&body))?;
    let c: ImageConfig = json(&what, &body)?;
    if c.os != "linux" || c.architecture != architecture {
        return Err(Error::Invalid(format!(
            "{name} is for {}/{}, not linux/{architecture}",
            c.os, c.architecture
        )));
    }
    if c.rootfs.diff_ids.len() != m.layers.len() {
        return Err(Error::Invalid(format!(
            "{what} lists {} layers, but the image has {}",
            c.rootfs.diff_ids.len(),
            m.layers.len()
        )));
    }
    Ok(Image {
        manifest: digest,
        config: c.config.unwrap_or_default(),
        layers: m.layers.into_iter().zip(c.rootfs.diff_ids).collect(),
    })
}

impl<'a> Client<'a> {
    /// Pull `image` for Linux on `architecture`, in OCI's spelling: `amd64`.
    pub fn new(http: &'a dyn Http, image: Reference, architecture: &'a str) -> Self {
        Self {
            http,
            image,
            architecture,
            token: RefCell::new(None),
        }
    }

    fn url(&self, kind: &str, id: &str) -> String {
        let host = match self.image.registry.as_str() {
            "docker.io" => "registry-1.docker.io",
            r => r,
        };
        format!("https://{host}/v2/{}/{kind}/{id}", self.image.repository)
    }

    /// An anonymous token from the service the registry names.
    fn login(&self, www_authenticate: &str) -> Result<String> {
        let refused = || {
            Error::Invalid(format!(
                "{} refused the request and offered no anonymous login",
                self.image.registry
            ))
        };
        let params = challenge(www_authenticate).ok_or_else(refused)?;
        let get = |k: &str| params.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
        let realm = get("realm")
            .filter(|r| r.starts_with("https://") && !r.contains(['?', '#']))
            .ok_or_else(refused)?;
        let mut url = format!(
            "{realm}?scope={}",
            query_value(&format!("repository:{}:pull", self.image.repository))
        );
        if let Some(s) = get("service") {
            url += &format!("&service={}", query_value(s));
        }
        let res = self.http.get(&url, "application/json", None)?;
        if res.status != 200 {
            return Err(Error::Http(url, format!("status {}", res.status)));
        }
        #[derive(Deserialize)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        let body = read_limited(res.body, MAX_TOKEN, "the registry's token")?;
        let t: Token = json("the registry's token", &body)?;
        t.token
            .or(t.access_token)
            .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or_else(refused)
    }

    /// The answer, or nothing if the registry doesn't have that.
    fn find(&self, url: &str, accept: &str) -> Result<Option<Response>> {
        let token = self.token.borrow().clone();
        let mut res = self.http.get(url, accept, token.as_deref())?;
        if res.status == 401 {
            let token = self.login(&res.www_authenticate)?;
            res = self.http.get(url, accept, Some(&token))?;
            *self.token.borrow_mut() = Some(token);
        }
        match res.status {
            200 => Ok(Some(res)),
            404 => Ok(None),
            s => Err(Error::Http(url.to_string(), format!("status {s}"))),
        }
    }

    fn get(&self, url: &str, accept: &str) -> Result<Response> {
        self.find(url, accept)?
            .ok_or_else(|| Error::Http(url.to_string(), "status 404".into()))
    }

    fn parts(&self, kind: &str, id: &str) -> Result<Option<Parts>> {
        let accept = [OCI_INDEX, OCI_MANIFEST].join(", ");
        let Some(res) = self.find(&self.url(kind, id), &accept)? else {
            return Ok(None);
        };
        let what = format!("the signatures of {}", self.image);
        Ok(Some(json(
            &what,
            &read_limited(res.body, MAX_JSON, &what)?,
        )?))
    }

    fn signature_blob(&self, digest: &Digest) -> Result<Vec<u8>> {
        let res = self.get(&self.url("blobs", &digest.to_string()), "*/*")?;
        read_limited(res.body, MAX_SIGNATURE, "a signature")
    }

    /// Everything the registry offers as a signature of the image with `digest`,
    /// for [`crate::check_signed`] to judge.
    pub fn signatures(&self, digest: &Digest) -> Result<Vec<Signature>> {
        let mut out = Vec::new();
        let tag = format!("sha256-{}", digest.hex());
        let old = self.parts("manifests", &format!("{tag}.sig"))?;
        for part in old.unwrap_or_default().layers.iter().take(MAX_SIGNATURES) {
            let signature = part.annotations.get("dev.cosignproject.cosign/signature");
            if let (SIMPLE_SIGNING, Some(signature)) = (&part.media_type[..], signature) {
                out.push(Signature {
                    format: Format::SimpleSigning,
                    payload: BASE64_STANDARD.encode(self.signature_blob(&part.digest)?),
                    signature: signature.clone(),
                });
            }
        }
        // Registries that don't keep track of what refers to an image have a
        // list under this tag instead, which the signer keeps.
        let referring = match self.parts("referrers", &digest.to_string())? {
            None => self.parts("manifests", &tag)?,
            found => found,
        };
        let bundles = referring.unwrap_or_default().manifests;
        for part in bundles
            .iter()
            .filter(|p| {
                p.artifact_type == BUNDLE
                    && p.annotations.get(PREDICATE).is_none_or(|t| t == SIGNED)
            })
            .take(MAX_SIGNATURES)
        {
            let bundle = self.parts("manifests", &part.digest.to_string())?;
            for layer in bundle.unwrap_or_default().layers.iter().take(1) {
                out.extend(Signature::from_bundle(&self.signature_blob(&layer.digest)?));
            }
        }
        Ok(out)
    }

    fn manifest(&self, id: &str) -> Result<Vec<u8>> {
        let accept = [OCI_INDEX, DOCKER_LIST, OCI_MANIFEST, DOCKER_MANIFEST].join(", ");
        let res = self.get(&self.url("manifests", id), &accept)?;
        let what = format!("the manifest of {}", self.image);
        let body = read_limited(res.body, MAX_JSON, &what)?;
        let m: Manifest = json(&what, &body)?;
        // The type is part of what the digest covers, where the header isn't.
        if let Some(t) = &m.media_type
            && *t
                != res
                    .content_type
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
        {
            return Err(Error::Invalid(format!(
                "{what} says it is {t}, but the registry sent it as {}",
                res.content_type
            )));
        }
        Ok(body)
    }

    /// The digest the reference stands for now. A tag can move; a digest can't.
    pub fn resolve(&self) -> Result<Digest> {
        match (&self.image.digest, &self.image.tag) {
            (Some(d), _) => Ok(d.clone()),
            (None, Some(t)) => Ok(Digest::of(&self.manifest(t)?)),
            (None, None) => unreachable!("a reference has a tag or a digest"),
        }
    }

    /// Read the manifest and config of the image with `digest`.
    pub fn image(&self, digest: &Digest) -> Result<Image> {
        read_image(&self.image, self.architecture, digest, &|kind, d, limit| {
            self.document(kind, d, limit)
        })
    }

    fn document(&self, kind: Document, digest: &Digest, limit: u64) -> Result<Vec<u8>> {
        match kind {
            Document::Manifest => self.manifest(&digest.to_string()),
            Document::Config => {
                let res = self.get(&self.url("blobs", &digest.to_string()), "*/*")?;
                read_limited(res.body, limit, &format!("the config of {}", self.image))
            }
        }
    }

    /// Download all of the image with `digest` to `dir`, for [`stored`] to read,
    /// and delete everything else there.
    pub fn fetch(&self, digest: &Digest, dir: &Path) -> Result<()> {
        let keep = RefCell::new(BTreeSet::new());
        let image = read_image(&self.image, self.architecture, digest, &|kind, d, limit| {
            let body = self.document(kind, d, limit)?;
            let path = dir.join(d.hex());
            fs::write(&path, &body).map_err(io_err(&path.display().to_string()))?;
            keep.borrow_mut().insert(d.hex().to_string());
            Ok(body)
        })?;
        let mut keep = keep.into_inner();
        for (blob, _) in &image.layers {
            self.download(blob, dir)?;
            keep.insert(blob.digest.hex().to_string());
        }
        for file in fs::read_dir(dir).map_err(io_err(&dir.display().to_string()))? {
            let file = file.map_err(io_err(&dir.display().to_string()))?;
            if !keep.contains(&*file.file_name().to_string_lossy()) {
                let path = file.path();
                fs::remove_file(&path).map_err(io_err(&path.display().to_string()))?;
            }
        }
        Ok(())
    }

    /// Download `blob` to `dir`, named by its digest, unless it is there. A file
    /// gets that name only once it is complete and matches.
    pub fn download(&self, blob: &Descriptor, dir: &Path) -> Result<()> {
        let path = dir.join(blob.digest.hex());
        let what = format!("blob {}", blob.digest);
        if let Ok(have) = fs::File::open(&path) {
            let mut have = Hashing::new(have, blob.size);
            if io::copy(&mut have, &mut io::sink()).is_ok() && have.finish().0 == blob.digest {
                return Ok(());
            }
        }
        let res = self.get(&self.url("blobs", &blob.digest.to_string()), "*/*")?;
        let part = dir.join(format!("{}.part", blob.digest.hex()));
        let mut file = fs::File::create(&part).map_err(io_err(&what))?;
        let mut body = Hashing::new(res.body, blob.size);
        let done = io::copy(&mut body, &mut file)
            .and_then(|_| file.sync_all())
            .map_err(io_err(&what))
            .and_then(|()| check(&what, &blob.digest, &body.finish().0))
            .and_then(|()| fs::rename(&part, &path).map_err(io_err(&what)));
        if done.is_err() {
            let _ = fs::remove_file(&part);
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::check_signed;
    use crate::signature::tests::{Signer, simple, statement};

    /// A registry that wants a token and serves fixed answers.
    #[derive(Default)]
    struct Registry {
        answers: BTreeMap<String, (String, Vec<u8>)>,
        realm: &'static str,
        calls: RefCell<Vec<String>>,
    }

    const REPO: &str = "https://ghcr.io/v2/a/b";

    impl Http for Registry {
        fn get(&self, url: &str, _: &str, token: Option<&str>) -> Result<Response> {
            self.calls.borrow_mut().push(url.to_string());
            let res = |status, content_type: &str, auth: String, body: Vec<u8>| Response {
                status,
                content_type: content_type.into(),
                www_authenticate: auth,
                body: Box::new(io::Cursor::new(body)),
            };
            if url.starts_with("https://auth.example/token?") {
                return Ok(res(200, "", String::new(), b"{\"token\":\"t0k\"}".to_vec()));
            }
            if token != Some("t0k") {
                let auth = format!("Bearer realm=\"{}\",service=\"a b\"", self.realm);
                return Ok(res(401, "", auth, vec![]));
            }
            Ok(match self.answers.get(url) {
                Some((t, body)) => res(200, t, String::new(), body.clone()),
                None => res(404, "", String::new(), vec![]),
            })
        }
    }

    impl Registry {
        fn add(&mut self, kind: &str, media: &str, body: &[u8]) -> serde_json::Value {
            let d = Digest::of(body);
            self.answers
                .insert(format!("{REPO}/{kind}/{d}"), (media.into(), body.into()));
            json!({ "mediaType": media, "digest": d.to_string(), "size": body.len() })
        }

        /// An index tagged v1 with an amd64 image of one layer.
        fn with_image(layer: &[u8]) -> Self {
            let mut r = Self {
                realm: "https://auth.example/token",
                ..Self::default()
            };
            let layer = r.add("blobs", "layer", layer);
            let config = json!({
                "architecture": "amd64", "os": "linux",
                "config": { "User": "1000", "Cmd": ["run"], "Labels": { "x": "y" } },
                "rootfs": { "type": "layers", "diff_ids": [Digest::of(b"tar").to_string()] }
            });
            let config = r.add("blobs", "config", config.to_string().as_bytes());
            let m = json!({ "mediaType": OCI_MANIFEST, "config": config, "layers": [layer] });
            let mut m = r.add("manifests", OCI_MANIFEST, m.to_string().as_bytes());
            m["platform"] = json!({ "architecture": "amd64", "os": "linux" });
            let mut arm = m.clone();
            arm["platform"]["architecture"] = json!("arm64");
            let index = json!({ "mediaType": OCI_INDEX, "manifests": [arm, m] }).to_string();
            r.add("manifests", OCI_INDEX, index.as_bytes());
            r.answers.insert(
                format!("{REPO}/manifests/v1"),
                (OCI_INDEX.into(), index.into_bytes()),
            );
            r
        }

        fn client(&self) -> Client<'_> {
            Client::new(self, "ghcr.io/a/b:v1".parse().unwrap(), "amd64")
        }
    }

    #[test]
    fn pulls_the_image_for_its_platform() {
        let r = Registry::with_image(b"layer");
        let c = r.client();
        let image = c.image(&c.resolve().unwrap()).unwrap();
        assert_eq!(image.config.user, "1000");
        assert_eq!(image.config.cmd, Some(vec!["run".to_string()]));
        assert_eq!(image.layers[0].1, Digest::of(b"tar"));

        let dir = tempfile::tempdir().unwrap();
        let (layer, _) = &image.layers[0];
        c.download(layer, dir.path()).unwrap();
        let path = dir.path().join(layer.digest.hex());
        assert_eq!(fs::read(path).unwrap(), b"layer");

        let logins = r.calls.borrow();
        let logins: Vec<_> = logins.iter().filter(|u| u.contains("token")).collect();
        assert_eq!(
            logins,
            ["https://auth.example/token?scope=repository%3Aa%2Fb%3Apull&service=a%20b"]
        );
    }

    /// Where a registry can have an image's bundles.
    #[derive(Clone, Copy, PartialEq)]
    enum Bundles {
        Nowhere,
        Referrers,
        Tag,
    }

    #[test]
    fn signatures_are_found_wherever_cosign_puts_them() {
        let signer = Signer::new();
        for (old, bundles, count) in [
            (false, Bundles::Nowhere, 0),
            (true, Bundles::Nowhere, 1),
            (false, Bundles::Referrers, 1),
            (false, Bundles::Tag, 1),
            (true, Bundles::Tag, 2),
        ] {
            let mut r = Registry::with_image(b"layer");
            let digest = r.client().resolve().unwrap();
            let tag = format!("{REPO}/manifests/sha256-{}", digest.hex());
            if old {
                let payload = simple(&digest).to_string();
                let mut layer = r.add("blobs", SIMPLE_SIGNING, payload.as_bytes());
                layer["annotations"] = json!({
                    "dev.cosignproject.cosign/signature": signer.sign(payload.as_bytes())
                });
                let m = json!({ "mediaType": OCI_MANIFEST, "layers": [layer] }).to_string();
                r.answers
                    .insert(format!("{tag}.sig"), (OCI_MANIFEST.into(), m.into_bytes()));
            }
            if bundles != Bundles::Nowhere {
                let bundle = signer
                    .bundle("application/vnd.in-toto+json", &statement(&digest))
                    .to_string();
                let layer = r.add("blobs", BUNDLE, bundle.as_bytes());
                let m = json!({ "artifactType": BUNDLE, "layers": [layer] }).to_string();
                let mut m = r.add("manifests", OCI_MANIFEST, m.as_bytes());
                m["artifactType"] = json!(BUNDLE);
                // Not fetched: the registry has neither.
                let mut scan = m.clone();
                scan["digest"] = json!(Digest::of(b"scan").to_string());
                let mut sbom = scan.clone();
                scan["annotations"] = json!({ PREDICATE: "https://example.com/scan" });
                sbom["artifactType"] = json!("application/spdx+json");
                let index = json!({ "manifests": [scan, sbom, m] }).to_string();
                let at = match bundles {
                    Bundles::Referrers => format!("{REPO}/referrers/{digest}"),
                    _ => tag,
                };
                r.answers.insert(at, (OCI_INDEX.into(), index.into_bytes()));
            }
            let found = r.client().signatures(&digest).unwrap();
            assert_eq!(found.len(), count);
            assert_eq!(
                check_signed(&found, &digest, &signer.key()).is_ok(),
                count > 0
            );
        }
    }

    #[test]
    fn a_fetched_image_is_checked_again_when_read() {
        let mut r = Registry::with_image(b"layer");
        let digest = r.client().resolve().unwrap();
        let dir = tempfile::tempdir().unwrap();
        r.client().fetch(&digest, dir.path()).unwrap();
        let name = "ghcr.io/a/b:1".parse().unwrap();
        let read = || stored(&name, "amd64", &digest, dir.path());
        let image = read().unwrap();
        assert_eq!(image, r.client().image(&digest).unwrap());

        // Fetching again repairs a damaged layer, leaves a good one alone and
        // deletes what belongs to another image.
        let layer = dir.path().join(image.layers[0].0.digest.hex());
        fs::write(&layer, b"laYer").unwrap();
        let old = dir.path().join("0".repeat(64));
        fs::write(&old, b"old").unwrap();
        r.client().fetch(&digest, dir.path()).unwrap();
        assert_eq!(fs::read(&layer).unwrap(), b"layer");
        assert!(!old.exists());
        r.answers.retain(|url, _| {
            !url.contains("blobs") || !url.ends_with(&image.layers[0].0.digest.to_string())
        });
        r.client().fetch(&digest, dir.path()).unwrap();

        for file in fs::read_dir(dir.path()).unwrap() {
            let file = file.unwrap().path();
            if file != layer {
                let good = fs::read(&file).unwrap();
                fs::write(&file, [&good[..], b" "].concat()).unwrap();
                assert!(read().is_err(), "{}", file.display());
                fs::write(&file, good).unwrap();
            }
        }
        read().unwrap();
    }

    #[test]
    fn changed_content_is_refused() {
        for kind in ["manifests", "blobs"] {
            let mut r = Registry::with_image(b"layer");
            let resolved = r.client().resolve().unwrap();
            for (url, (_, body)) in &mut r.answers {
                if url.contains(kind) {
                    body.push(b' ');
                }
            }
            let err = r.client().image(&resolved).unwrap_err();
            assert!(
                matches!(err, Error::Mismatch { .. } | Error::TooBig(..)),
                "{err}"
            );
        }
    }

    #[test]
    fn a_wrong_or_oversized_blob_leaves_nothing_behind() {
        for served in [&b"evil!"[..], b"layer and more", b"lay"] {
            let mut r = Registry::with_image(b"layer");
            let c = r.client();
            let image = c.image(&c.resolve().unwrap()).unwrap();
            let (layer, _) = image.layers[0].clone();
            r.answers
                .get_mut(&format!("{REPO}/blobs/{}", layer.digest))
                .unwrap()
                .1 = served.to_vec();
            let dir = tempfile::tempdir().unwrap();
            r.client().download(&layer, dir.path()).unwrap_err();
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn tokens_are_only_asked_for_over_https() {
        for realm in [
            "http://auth.example/token",
            "https://auth.example/token?x=",
            "",
        ] {
            let mut r = Registry::with_image(b"layer");
            r.realm = realm;
            let err = r.client().resolve().unwrap_err();
            assert!(err.to_string().contains("no anonymous login"), "{err}");
            assert_eq!(r.calls.borrow().len(), 1);
        }
    }
}
