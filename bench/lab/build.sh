#!/usr/bin/env bash
# Lab only. build.sh ARM OUT: the release's Linux x86-64 binaries. ARM: musl (as released), mem (musl with bench/lab/mem.c), big (the same with string instructions from 16 KiB), gnu.
set -euo pipefail
arm=$1 out=$2 T=x86_64-unknown-linux-musl
mkdir -p "$out"
if [ "$arm" != rust ]; then
  git checkout "$BASE" -- Cargo.toml Cargo.lock crates/coreav-cli
  ! grep -rq musl-copy Cargo.toml Cargo.lock crates/coreav-cli
fi
export COREAV_CODECS="$RUNNER_TEMP/codecs"
opt=release-full,native-hevc,native-h264-encoder
if [ "$arm" = gnu ]; then
  packages/cli/scripts/codecs.sh x86_64-unknown-linux-gnu "$COREAV_CODECS"
  export PKG_CONFIG_PATH="$COREAV_CODECS/lib/pkgconfig" OPUS_LIB_DIR="$COREAV_CODECS/lib" OPUS_LIB_STATIC=true CARGO_PROFILE_DIST_STRIP=symbols
  for f in full:release-full opt:$opt; do
    cargo build --locked --profile dist -p coreav-cli --bin coreav --features "${f#*:}"
    cp target/dist/coreav "$out/gnu-${f%%:*}"
  done
else
  if [ "$arm" = count ]; then
    gcc -O2 -c -fno-builtin -fno-tree-loop-distribute-patterns -fPIC bench/lab/count.c -o /tmp/mem.o
    mkdir -p /tmp/memld
    printf '#!/bin/sh\nexec /usr/bin/cc /tmp/mem.o "$@"\n' > /tmp/memld/cc
    chmod +x /tmp/memld/cc
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=/tmp/memld/cc
    packages/cli/scripts/codecs.sh $T "$COREAV_CODECS"
  elif [ "$arm" != musl ] && [ "$arm" != rust ]; then
    C=(gcc -O2 -c -fno-builtin -fno-tree-loop-distribute-patterns -fPIC)
    for test in "" -DBIG=33 -DBIG=256 -DSTR=33 -DSTR=256; do
      "${C[@]}" $test bench/lab/mem.c -o /tmp/mem.o
      gcc -O0 -fno-builtin bench/lab/mem_test.c /tmp/mem.o -o /tmp/mem_test && /tmp/mem_test
    done
    big=(); case "$arm" in big) big=(-DBIG=16384) ;; cpy) big=(-DONLY_COPY) ;; set) big=(-DONLY_SET) ;; str) big=(-DSTR=1024) ;; c512) big=(-DONLY_COPY -DSTR=512) ;; c768) big=(-DONLY_COPY -DSTR=768) ;; c1k) big=(-DONLY_COPY -DSTR=1024) ;; esac
    "${C[@]}" "${big[@]}" bench/lab/mem.c -o /tmp/mem.o
    mkdir -p /tmp/memld
    printf '#!/bin/sh\nexec /usr/bin/cc /tmp/mem.o "$@"\n' > /tmp/memld/cc
    chmod +x /tmp/memld/cc
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=/tmp/memld/cc
  fi
  builds=full; [ "$arm" != count ] || builds=
  for b in $builds; do
    packages/cli/scripts/platform.sh linux-x64 $T $b
    [ $b = full ] && d=full || d=npm
    cp packages/cli/$d/linux-x64/bin/coreav "$out/$arm-$b"
  done
  export PKG_CONFIG_PATH="$COREAV_CODECS/lib/pkgconfig" PKG_CONFIG_ALLOW_CROSS=1 OPUS_LIB_DIR="$COREAV_CODECS/lib" OPUS_LIB_STATIC=true
  export ZIG_TARGET=x86_64-linux-musl CC_x86_64_unknown_linux_musl="$PWD/packages/cli/scripts/zig.sh cc" AR_x86_64_unknown_linux_musl="$PWD/packages/cli/scripts/zig.sh ar"
  strip=symbols; [ "$arm" != count ] || strip=none
  CARGO_PROFILE_DIST_STRIP=$strip cargo build --locked --profile dist --target $T -p coreav-cli --bin coreav --features $opt
  cp target/$T/dist/coreav "$out/$arm-opt"
fi
L=$(rustc --print sysroot)/lib/rustlib/$T/lib/self-contained/libc.a
for f in "$out"/*; do echo "== $f $(stat -c %s "$f")"; python3 -I bench/lab/libcmem.py "$L" "$f" | grep -E '^mem|^binary'; done | tee "$out/$arm-libc.txt"
