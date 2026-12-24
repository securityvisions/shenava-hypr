#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUILD="$DIR/build"
mkdir -p "$BUILD/klm_obj"

COMMIT="$(tr -d '[:space:]' < "$DIR/UPSTREAM_COMMIT.txt")"

# 1. Clone & patch tinyasr
if [[ ! -d "$BUILD/tinyasr" ]]; then
  echo "[engine] Cloning dkaraush/tinyasr @ $COMMIT..."
  git clone https://github.com/dkaraush/tinyasr.git "$BUILD/tinyasr"
  git -C "$BUILD/tinyasr" checkout "$COMMIT"
  echo "[engine] Applying LM fusion & hotwords patch..."
  git -C "$BUILD/tinyasr" apply "$DIR/tinyasr-lm-fusion-hotwords.patch"
fi

# 2. Clone & build KenLM static shim (libklmshim.a)
if [[ ! -f "$BUILD/libklmshim.a" ]]; then
  if [[ ! -d "$BUILD/kenlm" ]]; then
    echo "[engine] Cloning kpu/kenlm..."
    git clone --depth 1 https://github.com/kpu/kenlm.git "$BUILD/kenlm"
  fi
  echo "[engine] Compiling KenLM + klm_shim.cc..."
  KLM="$BUILD/kenlm"
  CXXFLAGS="-O3 -std=c++17 -DKENLM_MAX_ORDER=6 -I$KLM"
  SRCS=(
    "$KLM"/util/bit_packing.cc
    "$KLM"/util/ersatz_progress.cc
    "$KLM"/util/exception.cc
    "$KLM"/util/file.cc
    "$KLM"/util/file_piece.cc
    "$KLM"/util/float_to_string.cc
    "$KLM"/util/integer_to_string.cc
    "$KLM"/util/mmap.cc
    "$KLM"/util/murmur_hash.cc
    "$KLM"/util/parallel_read.cc
    "$KLM"/util/pool.cc
    "$KLM"/util/read_compressed.cc
    "$KLM"/util/scoped.cc
    "$KLM"/util/spaces.cc
    "$KLM"/util/string_piece.cc
    "$KLM"/util/usage.cc
    "$KLM"/util/double-conversion/bignum.cc
    "$KLM"/util/double-conversion/bignum-dtoa.cc
    "$KLM"/util/double-conversion/cached-powers.cc
    "$KLM"/util/double-conversion/diy-fp.cc
    "$KLM"/util/double-conversion/double-to-string.cc
    "$KLM"/util/double-conversion/fast-dtoa.cc
    "$KLM"/util/double-conversion/fixed-dtoa.cc
    "$KLM"/util/double-conversion/strtod.cc
    "$KLM"/lm/bhiksha.cc
    "$KLM"/lm/binary_format.cc
    "$KLM"/lm/config.cc
    "$KLM"/lm/lm_exception.cc
    "$KLM"/lm/model.cc
    "$KLM"/lm/quantize.cc
    "$KLM"/lm/read_arpa.cc
    "$KLM"/lm/search_hashed.cc
    "$KLM"/lm/search_trie.cc
    "$KLM"/lm/sizes.cc
    "$KLM"/lm/trie.cc
    "$KLM"/lm/trie_sort.cc
    "$KLM"/lm/value_build.cc
    "$KLM"/lm/virtual_interface.cc
    "$KLM"/lm/vocab.cc
  )
  OBJS=()
  for src in "${SRCS[@]}"; do
    [[ -f "$src" ]] || continue
    rel="${src#$KLM/}"
    obj="$BUILD/klm_obj/${rel//\//_}.o"
    if [[ ! -f "$obj" ]]; then
      g++ $CXXFLAGS -c "$src" -o "$obj" &
      # throttle parallel jobs to nproc
      while (( $(jobs -r | wc -l) >= $(nproc) )); do wait -n; done
    fi
    OBJS+=("$obj")
  done
  wait
  g++ $CXXFLAGS -c "$DIR/klm_shim.cc" -o "$BUILD/klm_obj/klm_shim.o"
  OBJS+=("$BUILD/klm_obj/klm_shim.o")
  ar rcs "$BUILD/libklmshim.a" "${OBJS[@]}"
fi

# 3. Build shenava-engine release binary
echo "[engine] Building shenava-engine (release)..."
cargo build --release --manifest-path "$DIR/Cargo.toml"
echo "[engine] Built: $DIR/target/release/shenava-engine"
