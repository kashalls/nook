#![cfg(unix)]
//! `cargo test -p tarn-oci -- --ignored`, with `TARN_TEST_IMAGE` to pull
//! another image.

use std::fs;

use tarn_oci::{Client, Https, Layer, Limits, flatten};

#[test]
#[ignore = "pulls from a public registry"]
fn pulls_and_merges_a_real_image() {
    let image = std::env::var("TARN_TEST_IMAGE").unwrap_or("docker.io/alpine:3".into());
    let ca = fs::read("/etc/ssl/certs/ca-certificates.crt").unwrap();
    let http = Https::new(&ca).unwrap();
    let client = Client::new(&http, image.parse().unwrap(), "amd64");
    let image = client.image(&client.resolve().unwrap()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut layers = Vec::new();
    for (blob, diff_id) in image.layers {
        client.download(&blob, dir.path()).unwrap();
        layers.push(Layer {
            path: dir.path().join(blob.digest.hex()),
            diff_id,
        });
    }
    let mut out = Vec::new();
    flatten(&layers, &[], &Limits::default(), &mut out).unwrap();
    let files = tar::Archive::new(&out[..]).entries().unwrap().count();
    assert!(files > 100, "{files} files");
}
