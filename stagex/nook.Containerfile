# syntax=docker/dockerfile:1
# Nook's Linux binaries, built with StageX's bootstrapped, reproducible Rust
# toolchain. Two builds of the same commit give the same bytes.
#   docker buildx build -f stagex/nook.Containerfile --build-arg NOOK_COMMIT=<sha> \
#     --output type=local,dest=out .
FROM docker.io/stagex/pallet-rust:sx2026.11.1@sha256:ffaa0e80e1f45d2111dd4edaac64b49307fc946d8a165d5b3249904127cc69ad AS fetch
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo fetch --locked --target x86_64-unknown-linux-musl

FROM fetch AS build
ARG NOOK_COMMIT
ENV NOOK_COMMIT=${NOOK_COMMIT} \
    CARGO_INCREMENTAL=0 \
    RUSTFLAGS="-C target-feature=+crt-static"
RUN --network=none cargo build --frozen --release --target x86_64-unknown-linux-musl \
    --bin nookctl --bin nookd --bin nook-helper --bin nook-health --bin nook-console \
    --bin nook-logship --bin nook-workload --bin nook-target

FROM scratch
COPY --from=build /src/target/x86_64-unknown-linux-musl/release/nookctl \
    /src/target/x86_64-unknown-linux-musl/release/nookd \
    /src/target/x86_64-unknown-linux-musl/release/nook-helper \
    /src/target/x86_64-unknown-linux-musl/release/nook-health \
    /src/target/x86_64-unknown-linux-musl/release/nook-console \
    /src/target/x86_64-unknown-linux-musl/release/nook-logship \
    /src/target/x86_64-unknown-linux-musl/release/nook-workload \
    /src/target/x86_64-unknown-linux-musl/release/nook-target /
