#!/usr/bin/env bash
# Compress h3dem output files with zstd level 19.
# Usage: ./compress.sh [directory]
#   directory defaults to the current working directory.
#
# NOTE: This script is for v1 files only.  v2 files (--chunked) are already
# self-compressed and do NOT need this step.
#
# Input files (*.h3dem, *.h3g) are replaced by *.h3dem.zst / *.h3g.zst.
# The Rust reader accepts both raw and .zst paths transparently.

set -euo pipefail

DIR="${1:-.}"

find "$DIR" \( -name "*.h3dem" -o -name "*.h3g" \) -print0 \
  | xargs -0 -I{} zstd -19 --rm "{}"

echo "Done. Compressed files in $DIR"
