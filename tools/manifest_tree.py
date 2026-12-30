#!/usr/bin/env python3
"""Build a byte-level manifest of an extracted tree (for large-image parity).

Every entry is one line, sorted:
    D\t<path>                  directory
    L\t<path>\t<target-hex>    symlink (target bytes hex-encoded)
    F\t<path>\t<size>\t<sha256> regular file (content hash)

Usage:
    manifest_tree.py <ROOT> > manifest.txt
    diff manifestA.txt manifestB.txt   # empty diff == byte-identical trees

This proves the same as compare_trees.py but does not require both trees to
exist at the same time (useful when they do not fit on the disk together).
"""
import hashlib
import os
import stat
import sys


def main():
    root = os.fsencode(sys.argv[1])
    lines = []
    stack = [b""]
    while stack:
        rel = stack.pop()
        d = os.path.join(root, rel) if rel else root
        with os.scandir(d) as it:
            entries = sorted(it, key=lambda e: e.name)
        for e in entries:
            name = e.name if isinstance(e.name, bytes) else os.fsencode(e.name)
            relpath = os.path.join(rel, name) if rel else name
            st = e.stat(follow_symlinks=False)
            q = relpath.hex()
            if stat.S_ISDIR(st.st_mode):
                lines.append(f"D\t{q}")
                stack.append(relpath)
            elif stat.S_ISREG(st.st_mode):
                h = hashlib.sha256()
                size = 0
                with open(os.path.join(root, relpath), "rb") as f:
                    for chunk in iter(lambda: f.read(1 << 20), b""):
                        h.update(chunk)
                        size += len(chunk)
                lines.append(f"F\t{q}\t{size}\t{h.hexdigest()}")
            elif stat.S_ISLNK(st.st_mode):
                target = os.readlink(os.path.join(root, relpath))
                if isinstance(target, str):
                    target = os.fsencode(target)
                lines.append(f"L\t{q}\t{target.hex()}")
            else:
                lines.append(f"S\t{q}\t{st.st_mode:o}")
    lines.sort()
    out = sys.stdout.buffer
    for line in lines:
        out.write(line.encode() + b"\n")


if __name__ == "__main__":
    main()
