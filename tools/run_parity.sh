#!/usr/bin/env bash
# Differential parity test: python-ext4 (ground truth) vs ext4-extract (Rust).
#
# Usage: run_parity.sh [CORPUS_DIR]
#   CORPUS_DIR defaults to ../../.openclaw/tmp/lab/corpus (dev workspace) -
#   pass a directory explicitly for a clean checkout.
#
# Requires: python3 with the python-ext4 checkout ($PYTHON_EXT4), e2fsprogs.
set -u

TOOLS_DIR="$(cd "$(dirname "$0")" && pwd)"
CORPUS="${1:-$TOOLS_DIR/../../.openclaw/tmp/lab/corpus}"
RUST_BIN="${RUST_BIN:-$TOOLS_DIR/../target/release/ext4-extract}"
WORK="${WORK:-$CORPUS/out}"
export PYTHON_EXT4="${PYTHON_EXT4:-$TOOLS_DIR/../../.openclaw/tmp/python-ext4}"

if [ ! -x "$RUST_BIN" ]; then
  echo "rust binary not found: $RUST_BIN (run: cargo build --release)" >&2
  exit 2
fi

mkdir -p "$WORK"
pass=0
fail=0

run_case() {
  local name="$1"; shift
  local img="$1"; shift
  local offset="$1"; shift

  local out_py="$WORK/${name}_py"
  local out_rs="$WORK/${name}_rs"
  local out_hdd="$WORK/${name}_hdd"
  rm -rf "$out_py" "$out_rs" "$out_hdd"

  local args=()
  if [ "$offset" != "0" ]; then
    args=(--offset "$offset")
  fi

  echo "=== case: $name (image: $(basename "$img"), offset: $offset) ==="
  if ! python3 "$TOOLS_DIR/py_extract.py" "${args[@]}" "$img" "$out_py" 2>"$WORK/${name}_py.log"; then
    echo "  python extraction FAILED (see $WORK/${name}_py.log)"
    tail -3 "$WORK/${name}_py.log" | sed 's/^/    /'
    if [ "${EXPECT_ERROR:-0}" = "1" ]; then
      if ! "$RUST_BIN" "${args[@]}" -q "$img" "$out_rs" 2>"$WORK/${name}_rs.log"; then
        echo "  rust extraction also failed (expected) -> OK"
        pass=$((pass + 1))
      else
        echo "  rust extraction unexpectedly SUCCEEDED -> MISMATCH"
        fail=$((fail + 1))
      fi
    else
      fail=$((fail + 1))
    fi
    return
  fi

  if ! "$RUST_BIN" "${args[@]}" -q "$img" "$out_rs" 2>"$WORK/${name}_rs.log"; then
    echo "  rust extraction FAILED (see $WORK/${name}_rs.log)"
    tail -3 "$WORK/${name}_rs.log" | sed 's/^/    /'
    fail=$((fail + 1))
    return
  fi

  if python3 "$TOOLS_DIR/compare_trees.py" "$out_py" "$out_rs"; then
    pass=$((pass + 1))
    rm -rf "$out_py" "$out_rs"
  else
    echo "  -> case $name FAILED"
    fail=$((fail + 1))
  fi

  # the HDD pipeline (single reader + parallel writers) must be byte-identical too
  rm -rf "$out_py" "$out_hdd"
  if python3 "$TOOLS_DIR/py_extract.py" "${args[@]}" "$img" "$out_py" 2>/dev/null &&
     "$RUST_BIN" "${args[@]}" --disk hdd -q "$img" "$out_hdd" 2>"$WORK/${name}_hdd.log" &&
     python3 "$TOOLS_DIR/compare_trees.py" "$out_py" "$out_hdd" >/dev/null; then
    echo "  --disk hdd: TREES IDENTICAL"
    pass=$((pass + 1))
    rm -rf "$out_py" "$out_hdd"
  else
    echo "  -> case $name (--disk hdd) FAILED"
    fail=$((fail + 1))
  fi
}

run_case basic        "$CORPUS/basic.ext4"   0
run_case basic_offset "$CORPUS/offset.ext4"  8192
run_case old          "$CORPUS/old.ext4"     0
run_case htree        "$CORPUS/htree.ext4"   0
run_case inline       "$CORPUS/inline.ext4"  0
run_case patched      "$CORPUS/patched.ext4" 0

# sparse-output mode must also match byte-for-byte
if [ "${WITH_SPARSE:-1}" = "1" ]; then
  echo "=== case: patched_sparse (--sparse output) ==="
  out_py="$WORK/patched_py"; out_rs="$WORK/patched_sparse_rs"
  rm -rf "$out_py" "$out_rs"
  python3 "$TOOLS_DIR/py_extract.py" "$CORPUS/patched.ext4" "$out_py" 2>/dev/null
  if "$RUST_BIN" --sparse -q "$CORPUS/patched.ext4" "$out_rs" 2>/dev/null &&
     python3 "$TOOLS_DIR/compare_trees.py" "$out_py" "$out_rs"; then
    pass=$((pass + 1))
    rm -rf "$out_py" "$out_rs"
  else
    echo "  -> case patched_sparse FAILED"
    fail=$((fail + 1))
  fi
fi

# error-path parity: corrupted images must fail in both implementations
if [ "${WITH_BAD:-1}" = "1" ]; then
  echo "=== error-path parity (corrupted images) ==="
  for name in bad_magic bad_ft bad_symlink; do
    img="$CORPUS/$name.ext4"
    [ -f "$img" ] || continue
    out_py="$WORK/${name}_py"; out_rs="$WORK/${name}_rs"
    rm -rf "$out_py" "$out_rs"
    python3 "$TOOLS_DIR/py_extract.py" "$img" "$out_py" >/dev/null 2>"$WORK/${name}_py.log"
    py_rc=$?
    "$RUST_BIN" -q "$img" "$out_rs" >/dev/null 2>"$WORK/${name}_rs.log"
    rs_rc=$?
    if [ $py_rc -ne 0 ] && [ $rs_rc -ne 0 ]; then
      echo "  $name: both failed as expected -> OK"
      pass=$((pass + 1))
    elif [ $py_rc -eq 0 ] && [ $rs_rc -eq 0 ]; then
      if python3 "$TOOLS_DIR/compare_trees.py" "$out_py" "$out_rs" >/dev/null; then
        echo "  $name: both succeeded identically -> OK"
        pass=$((pass + 1))
      else
        echo "  $name: both succeeded but trees differ -> MISMATCH"
        fail=$((fail + 1))
      fi
    else
      echo "  $name: RESULT MISMATCH (python rc=$py_rc, rust rc=$rs_rc)"
      fail=$((fail + 1))
    fi
    rm -rf "$out_py" "$out_rs"
  done
fi

echo
echo "parity results: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
