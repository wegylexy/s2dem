# syntax=docker/dockerfile:1

# ── Build stage ──────────────────────────────────────────────────────────────
FROM rust:1-slim AS builder

WORKDIR /build

# Cache dependencies separately from source.
COPY Cargo.toml ./
RUN mkdir src && echo 'fn main(){}' > src/main.rs \
    && cargo build --release \
    && rm -rf src/

# Build the real binary.
COPY src/ ./src/
RUN touch src/main.rs && cargo build --release

# ── Runtime stage ─────────────────────────────────────────────────────────────
FROM debian:bookworm-slim

COPY --from=builder /build/target/release/h3dem /usr/local/bin/h3dem

# Volumes the caller is expected to mount:
#   /data/geoid   – directory containing egm96-5.pgm
#   /data/tiles   – directory containing 15-A.tif … 15-X.tif
#   /data/output  – output directory

VOLUME ["/data/geoid", "/data/tiles", "/data/output"]

ENTRYPOINT ["h3dem"]

# Example usage:
#
#   # Generate geoid file at H3 resolution 4
#   docker run --rm \
#     -v "$PWD/geoid:/data/geoid:ro" \
#     -v "$PWD/output:/data/output" \
#     h3dem geoid /data/geoid /data/output --resolution 4
#
#   # Generate DEM tiles (group res 3, sample res 7)
#   docker run --rm \
#     -v "$PWD/dem/15:/data/tiles:ro" \
#     -v "$PWD/output:/data/output" \
#     h3dem dem /data/tiles /data/output --group-resolution 3 --resolution 7
