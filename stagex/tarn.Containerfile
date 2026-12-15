# syntax=docker/dockerfile:1
# Tarn's Linux binaries, built with StageX's bootstrapped, reproducible Rust
# toolchain. Two builds of the same commit give the same bytes.
#   docker buildx build -f stagex/tarn.Containerfile --build-arg TARN_COMMIT=<sha> \
#     --output type=local,dest=out .
FROM docker.io/stagex/pallet-rust:sx2026.11.1@sha256:ffaa0e80e1f45d2111dd4edaac64b49307fc946d8a165d5b3249904127cc69ad AS fetch
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo fetch --locked --target x86_64-unknown-linux-musl

FROM fetch AS build
ARG TARN_COMMIT
ENV TARN_COMMIT=${TARN_COMMIT} \
    CARGO_INCREMENTAL=0 \
    RUSTFLAGS="-C target-feature=+crt-static"
RUN --network=none cargo build --frozen --release --target x86_64-unknown-linux-musl \
    --bin tarnctl --bin tarnd --bin tarn-helper --bin tarn-health --bin tarn-console \
    --bin tarn-logship --bin tarn-workload

FROM scratch
COPY --from=build /src/target/x86_64-unknown-linux-musl/release/tarnctl \
    /src/target/x86_64-unknown-linux-musl/release/tarnd \
    /src/target/x86_64-unknown-linux-musl/release/tarn-helper \
    /src/target/x86_64-unknown-linux-musl/release/tarn-health \
    /src/target/x86_64-unknown-linux-musl/release/tarn-console \
    /src/target/x86_64-unknown-linux-musl/release/tarn-logship \
    /src/target/x86_64-unknown-linux-musl/release/tarn-workload /
