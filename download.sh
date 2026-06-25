#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DATA_DIR="${SCRIPT_DIR}/data"

# ── EGM96 geoid ──────────────────────────────────────────────────────────────
GEOID_DIR="${DATA_DIR}/geoid"
GEOID_FILE="${GEOID_DIR}/egm96-5.pgm"

mkdir -p "${GEOID_DIR}"

if [ -f "${GEOID_FILE}" ]; then
  echo "geoid: already exists, skipping"
else
  echo "geoid: downloading egm96-5.tar.bz2..."
  TMPDIR_GEOID="$(mktemp -d)"
  curl -fSL \
    "https://sourceforge.net/projects/geographiclib/files/geoids-distrib/egm96-5.tar.bz2/download" \
    | tar xjf - -C "${TMPDIR_GEOID}"
  find "${TMPDIR_GEOID}" -name '*.pgm' -exec mv {} "${GEOID_FILE}" \;
  rm -rf "${TMPDIR_GEOID}"
  echo "geoid: -> ${GEOID_FILE}"
fi

# ── 15" DEM tiles (A–X) ──────────────────────────────────────────────────────
# Source: http://viewfinderpanoramas.org/Coverage%20map%20viewfinderpanoramas_org15.htm
DEM_DIR="${DATA_DIR}/dem"
mkdir -p "${DEM_DIR}"

for LETTER in A B C D E F G H I J K L M N O P Q R S T U V W X; do
  TILE="15-${LETTER}.tif"
  if [ -f "${DEM_DIR}/${TILE}" ]; then
    echo "dem: ${TILE} already exists, skipping"
    continue
  fi
  echo "dem: downloading ${TILE}..."
  TMP="$(mktemp --suffix=.zip)"
  curl -fSL "https://www.viewfinderpanoramas.org/DEM/TIF15/15-${LETTER}.zip" -o "${TMP}"
  unzip -j "${TMP}" "*.tif" -d "${DEM_DIR}"
  rm "${TMP}"
  echo "dem: -> ${DEM_DIR}/${TILE}"
done

echo "Done. Source data is in ${DATA_DIR}"
