#!/usr/bin/env bash
# Install the two perceptual metrics scripts/opus_quality.py runs, each at a
# fixed commit, into DEST: ViSQOL as its own repository's JAX port
# (Apache-2.0, imported from DEST/visqol) and GstPEAQ (LGPL-2.0-or-later, the
# program DEST/peaq/bin/peaq). They are measurement tools only: nothing here
# is linked into or shipped with CoreAV.
set -euo pipefail
DEST="${1:?usage: install-opus-quality-tools.sh /absolute/dir}"
VISQOL_COMMIT=a1598b143e73441b19d7ca054f55cd8f920565bf
GSTPEAQ_COMMIT=7397e49f5ede2f2429fb78f6663784e548401fec

checkout() {
  git init -q "$3"
  git -C "$3" fetch -q --depth 1 "$1" "$2"
  git -C "$3" checkout -q --detach FETCH_HEAD
  [ "$(git -C "$3" rev-parse HEAD)" = "$2" ]
}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$DEST"
checkout https://github.com/google/visqol "$VISQOL_COMMIT" "$WORK/visqol"
cp -R "$WORK/visqol/jax/src" "$DEST/visqol"
cp "$WORK/visqol/LICENSE" "$DEST/visqol/LICENSE"

checkout https://github.com/HSU-ANT/gstpeaq "$GSTPEAQ_COMMIT" "$WORK/gstpeaq"
cd "$WORK/gstpeaq"
touch ChangeLog
autoreconf -fi
./configure --prefix="$DEST/peaq" --libdir="$DEST/peaq/lib" --disable-gtk-doc
make -C src
make -C src install
