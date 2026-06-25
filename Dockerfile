# syntax=docker/dockerfile:1.5
# Requires Docker 23+ / BuildKit (enabled by default).

ARG RUST_VERSION=1

# ══════════════════════════════════════════════════════════════════════════════
# Stage: deps
# Pre-compiles Cargo dependencies — stable layer, rebuilt only when
# Cargo.toml / Cargo.lock change.
# ══════════════════════════════════════════════════════════════════════════════
FROM rust:${RUST_VERSION}-slim AS deps
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo 'fn main(){}' > src/main.rs \
    && echo '' > src/lib.rs \
    && cargo build --release \
    && rm -rf src/

# ══════════════════════════════════════════════════════════════════════════════
# Stage: builder
# Compiles the h3dem binary against the cached dep artefacts.
# ══════════════════════════════════════════════════════════════════════════════
FROM deps AS builder
COPY src/ ./src/
RUN touch src/main.rs src/lib.rs && cargo build --release

# ══════════════════════════════════════════════════════════════════════════════
# Stage: geoid-data
#
# Downloads egm96-5.pgm automatically, converts it, and embeds the result.
#
# Configuration:
#   GEOID_RES — H3 resolution for geoid sampling (default 5, ~4 MB output)
#
# Build:
#   docker buildx build \
#     --build-arg GEOID_RES=5 \
#     --target geoid-data \
#     -t wegylexy/h3egm:egm96-r5 \
#     .
#
# Consume:
#   COPY --from=wegylexy/h3egm:egm96-r5 /data/geoid /data/geoid
#   # file: /data/geoid/egm96-r5.h3g
#
# Migration from old S2 images:
#   old wegylexy/s2egm:egm96-s11  →  GEOID_RES=5, tag wegylexy/h3egm:egm96-r5
# ══════════════════════════════════════════════════════════════════════════════
FROM debian:bookworm-slim AS geoid-data
ARG GEOID_RES=5
COPY --from=builder /build/target/release/h3dem /usr/local/bin/h3dem
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl bzip2 zstd \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /egm96-src /data/geoid \
    && curl -fSL \
       "https://downloads.sourceforge.net/project/geographiclib/geoids-distrib/egm96-5.tar.bz2" \
       | tar xjf - --wildcards --strip-components=1 -C /egm96-src '*.pgm' \
    && h3dem geoid /egm96-src /data/geoid --geoid-resolution "${GEOID_RES}" \
    && zstd -19 --rm /data/geoid/*.h3g \
    && rm -rf /egm96-src /usr/local/bin/h3dem \
    && apt-get purge -y --auto-remove curl bzip2 zstd

# ══════════════════════════════════════════════════════════════════════════════
# Stage: dem-data
#
# Converts 15-A.tif … 15-X.tif to a combined DEM file containing:
#   - group layer (max peak at GROUP_RES, for fast LOS pre-scan)
#   - detail layer (fine terrain at RESOLUTION, for bumpy groups)
#
# Configuration:
#   RESOLUTION          — detail terrain resolution    (default 8, ≈ 15″ source)
#   GROUP_RES           — group/pre-scan resolution    (default 3, ~60 km cells)
#   VARIANCE_RESOLUTION — σ evaluation resolution      (default 0 = auto = RESOLUTION−2)
#   VARIANCE_THRESHOLD  — σ threshold (metres) above which a group gets detail
#                         (default 5.0; use 0 to keep all land)
#
# Tiles must be provided as the named build context 'tiles':
#   docker buildx build \
#     --build-context tiles=/path/to/directory/containing/15-X.tif \
#     --build-arg RESOLUTION=8 \
#     --build-arg GROUP_RES=3 \
#     --build-arg VARIANCE_THRESHOLD=5.0 \
#     --target dem-data \
#     -t wegylexy/h3dem:r3-8 \
#     .
#
# Consume:
#   COPY --from=wegylexy/h3dem:r3-8 /data/dem /data/dem
#   # file: /data/dem/dem-r3-8.h3dem  (~6 MB at σ ≥ 5 m)
#
# Migration from old S2 images:
#   old wegylexy/s2dem:6-14_peak  →  RESOLUTION=8 GROUP_RES=3,
#                                    tag wegylexy/h3dem:r3-8
# ══════════════════════════════════════════════════════════════════════════════
FROM debian:bookworm-slim AS dem-data
ARG RESOLUTION=8
ARG GROUP_RES=3
ARG VARIANCE_RESOLUTION=0
ARG VARIANCE_THRESHOLD=0
COPY --from=builder /build/target/release/h3dem /usr/local/bin/h3dem
# Tiles are provided via: docker buildx build --build-context tiles=/path/to/tif-dir ...
COPY --from=tiles . /src-tiles/
RUN apt-get update \
    && apt-get install -y --no-install-recommends zstd \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data/dem \
    && h3dem dem /src-tiles /data/dem \
       --resolution          "${RESOLUTION}" \
       --group-resolution    "${GROUP_RES}" \
       --variance-resolution "${VARIANCE_RESOLUTION}" \
       --variance-threshold  "${VARIANCE_THRESHOLD}" \
    && zstd -19 --rm /data/dem/*.h3dem \
    && rm -rf /src-tiles /usr/local/bin/h3dem \
    && apt-get purge -y --auto-remove zstd

# ══════════════════════════════════════════════════════════════════════════════
# Stage: runtime (default target)
#
# Minimal image with just the h3dem binary for on-demand data generation
# and point queries.
#
#   docker build -t h3dem .
#   docker run --rm \
#     -v "$PWD/geoid-src:/data/geoid:ro" \
#     -v "$PWD/output:/data/output" \
#     h3dem geoid /data/geoid /data/output --geoid-resolution 5
#
#   # Query elevations:
#   docker run --rm \
#     -v "$PWD/output:/data" \
#     h3dem query /data/egm96-r5.h3g /data/dem-r3-8.h3dem \
#       51.5074,-0.1278  48.8566,2.3522
# ══════════════════════════════════════════════════════════════════════════════
FROM debian:bookworm-slim
COPY --from=builder /build/target/release/h3dem /usr/local/bin/h3dem
VOLUME ["/data/geoid", "/data/tiles", "/data/output"]
ENTRYPOINT ["h3dem"]
