#!/usr/bin/env bash
# Benchmark: python-ext4 extraction vs ext4-extract (Rust).
#
# Usage: bench.sh <IMAGE> [WORKDIR]
#   Runs each extractor twice (second run benefits from page cache) and
#   prints wall-clock time. Output trees are removed afterwards.
set -u

IMG="$1"
WORK="${2:-$(dirname "$IMG")/bench_out}"
TOOLS_DIR="$(cd "$(dirname "$0")" && pwd)"
RUST_BIN="${RUST_BIN:-$TOOLS_DIR/../target/release/ext4-extract}"
export PYTHON_EXT4="${PYTHON_EXT4:-$TOOLS_DIR/../../.openclaw/tmp/python-ext4}"

rm -rf "$WORK"
mkdir -p "$WORK"

echo "image: $IMG ($(du -h "$IMG" | cut -f1))"
echo

echo "--- python-ext4 extraction (run 1, cold-ish) ---"
rm -rf "$WORK/py"
/usr/bin/env python3 - "$IMG" "$WORK/py" "$TOOLS_DIR/py_extract.py" <<'EOF'
import subprocess, sys, time
t = time.time()
subprocess.run([sys.executable, sys.argv[3], sys.argv[1], sys.argv[2]], check=True)
print(f"python run1: {time.time()-t:.2f}s")
EOF

echo "--- python-ext4 extraction (run 2, warm cache) ---"
rm -rf "$WORK/py"
/usr/bin/env python3 - "$IMG" "$WORK/py" "$TOOLS_DIR/py_extract.py" <<'EOF'
import subprocess, sys, time
t = time.time()
subprocess.run([sys.executable, sys.argv[3], sys.argv[1], sys.argv[2]], check=True)
print(f"python run2: {time.time()-t:.2f}s")
EOF
rm -rf "$WORK/py"

echo "--- ext4-extract (Rust) run 1 ---"
rm -rf "$WORK/rs"
/usr/bin/env python3 - "$IMG" "$WORK/rs" "$RUST_BIN" <<'EOF'
import subprocess, sys, time
t = time.time()
subprocess.run([sys.argv[3], "-q", sys.argv[1], sys.argv[2]], check=True)
print(f"rust run1:   {time.time()-t:.2f}s")
EOF

echo "--- ext4-extract (Rust) run 2 ---"
rm -rf "$WORK/rs"
/usr/bin/env python3 - "$IMG" "$WORK/rs" "$RUST_BIN" <<'EOF'
import subprocess, sys, time
t = time.time()
subprocess.run([sys.argv[3], "-q", sys.argv[1], sys.argv[2]], check=True)
print(f"rust run2:   {time.time()-t:.2f}s")
EOF

echo "--- ext4-extract (Rust) --sparse run ---"
rm -rf "$WORK/rs_sparse"
/usr/bin/env python3 - "$IMG" "$WORK/rs_sparse" "$RUST_BIN" <<'EOF'
import subprocess, sys, time
t = time.time()
subprocess.run([sys.argv[3], "-q", "--sparse", sys.argv[1], sys.argv[2]], check=True)
print(f"rust sparse: {time.time()-t:.2f}s")
EOF

echo "--- verify parity of benchmark outputs ---"
rm -rf "$WORK/py_check"
python3 "$TOOLS_DIR/py_extract.py" "$IMG" "$WORK/py_check" 2>/dev/null &
PY=$!
wait $PY
python3 "$TOOLS_DIR/compare_trees.py" "$WORK/py_check" "$WORK/rs_sparse"
rm -rf "$WORK"
