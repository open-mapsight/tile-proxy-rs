# syntax=docker/dockerfile:1

FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates/tile-proxy-rs/Cargo.toml crates/tile-proxy-rs/Cargo.toml
COPY crates/tile-bench/Cargo.toml crates/tile-bench/Cargo.toml
COPY crates/tile-proxy-rs/src crates/tile-proxy-rs/src
COPY crates/tile-bench/src crates/tile-bench/src

RUN cargo build --release --locked --bin tile-proxy-rs \
    && mkdir -p /rootfs/cache /rootfs/config

FROM gcr.io/distroless/static-debian12:nonroot

LABEL org.opencontainers.image.title="tile-proxy-rs" \
      org.opencontainers.image.description="Rust HTTP/HTTPS, WMS, raster-pipeline, and Mapbox/MapLibre style tile proxy compatible with open-mapsight/tile-proxy" \
      org.opencontainers.image.source="https://github.com/open-mapsight/tile-proxy-rs" \
      org.opencontainers.image.licenses="MIT"

COPY --from=builder /src/target/release/tile-proxy-rs /usr/local/bin/tile-proxy-rs
COPY --from=builder --chown=65532:65532 /rootfs/cache /cache
COPY --from=builder --chown=65532:65532 /rootfs/config /config

USER nonroot:nonroot
EXPOSE 8080
VOLUME ["/cache", "/config"]

ENTRYPOINT ["/usr/local/bin/tile-proxy-rs"]
CMD ["serve", "--config", "/config/config.jsonc", "--listen", "0.0.0.0:8080"]
