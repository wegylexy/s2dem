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
#   GEOID_RES — H3 resolution for geoid sampling (default 3, ~84 KB output)
#
# Build:
#   docker buildx build \
#     --build-arg GEOID_RES=3 \
#     --target geoid-data \
#     -t wegylexy/h3egm:egm96-r3 \
#     .
#
# Consume:
#   COPY --from=wegylexy/h3egm:egm96-r3 /data/geoid /data/geoid
#   # file: /data/geoid/egm96-h3r3.h3g
#
# Migration from old S2 images:
#   old wegylexy/s2egm:egm96-s11  →  GEOID_RES=6, tag wegylexy/h3egm:egm96-r6
# ══════════════════════════════════════════════════════════════════════════════
FROM debian:bookworm-slim AS geoid-data
ARG GEOID_RES=3
COPY --from=builder /build/target/release/h3dem /usr/local/bin/h3dem
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl bzip2 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /egm96-src /data/geoid \
    && curl -fSL \
       "https://downloads.sourceforge.net/project/geographiclib/geoids-distrib/egm96-5.tar.bz2" \
       | tar xjf - --wildcards --strip-components=1 -C /egm96-src '*.pgm' \
    && h3dem geoid /egm96-src /data/geoid --geoid-resolution "${GEOID_RES}" \
    && rm -rf /egm96-src /usr/local/bin/h3dem \
    && apt-get purge -y --auto-remove curl bzip2

# ══════════════════════════════════════════════════════════════════════════════
# Stage: dem-data
#
# Converts 15-A.tif … 15-X.tif to a coarse DEM file (one global file) plus
# fine DEM group files (one per GROUP_RES cell, only for "bumpy" areas).
#
# Configuration:
#   COARSE_RES          — coarse (peak-culling) layer resolution (default 6, ~27 MB)
#   FINE_RES            — fine (terrain-detail) layer resolution  (default 9)
#   GROUP_RES           — grouping resolution for fine files      (default 3, ~229 KB/file)
#   VARIANCE_THRESHOLD  — σ threshold (metres) above which a coarse cell gets
#                         fine detail; lower = more files, higher accuracy (default 50.0)
#
# Tiles must be provided as the named build context 'tiles':
#   docker buildx build \
#     --build-context tiles=/path/to/directory/containing/15-X.tif \
#     --build-arg COARSE_RES=6 \
#     --build-arg FINE_RES=9 \
#     --build-arg GROUP_RES=3 \
#     --build-arg VARIANCE_THRESHOLD=50.0 \
#     --target dem-data \
#     -t wegylexy/h3dem:6-9-g3 \
#     .
#
# Consume:
#   COPY --from=wegylexy/h3dem:6-9-g3 /data/dem /data/dem
#   # files: /data/dem/dem-coarse-h3r6.h3dem  (global)
#   #        /data/dem/{token}.h3dem           (fine groups, one per GROUP_RES cell)
#
# Migration from old S2 images:
#   old wegylexy/s2dem:6-14_peak  →  COARSE_RES=6 FINE_RES=9 GROUP_RES=3,
#                                    tag wegylexy/h3dem:6-9-g3
# ══════════════════════════════════════════════════════════════════════════════
FROM debian:bookworm-slim AS dem-data
ARG COARSE_RES=6
ARG FINE_RES=9
ARG GROUP_RES=3
ARG VARIANCE_THRESHOLD=50.0
COPY --from=builder /build/target/release/h3dem /usr/local/bin/h3dem
# Tiles are provided via: docker buildx build --build-context tiles=/path/to/tif-dir ...
COPY --from=tiles . /src-tiles/
RUN mkdir -p /data/dem \
    && h3dem dem /src-tiles /data/dem \
       --coarse-resolution "${COARSE_RES}" \
       --fine-resolution   "${FINE_RES}" \
       --group-resolution  "${GROUP_RES}" \
       --variance-threshold "${VARIANCE_THRESHOLD}" \
    && rm -rf /src-tiles /usr/local/bin/h3dem

# ══════════════════════════════════════════════════════════════════════════════
# Stage: runtime (default target)
#
# Minimal image with just the h3dem binary for on-demand data generation.
#
#   docker build -t h3dem .
#   docker run --rm \
#     -v "$PWD/geoid-src:/data/geoid:ro" \
#     -v "$PWD/output:/data/output" \
#     h3dem geoid /data/geoid /data/output --geoid-resolution 3
# ══════════════════════════════════════════════════════════════════════════════
FROM debian:bookworm-slim
COPY --from=builder /build/target/release/h3dem /usr/local/bin/h3dem
VOLUME ["/data/geoid", "/data/tiles", "/data/output"]
ENTRYPOINT ["h3dem"]
