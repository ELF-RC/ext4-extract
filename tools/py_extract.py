#!/usr/bin/env python3
"""Reference extractor ("the python version") built on Eeems/python-ext4.

This script defines the ground truth the Rust extractor must match
byte-for-byte: same set of files, same bytes, same symlink targets.

Usage: py_extract.py [--offset N] <IMAGE> <OUTPUT_DIR>

The python-ext4 checkout is located via $PYTHON_EXT4 (default: ./python-ext4
next to this script).
"""
import os
import sys

_PY_EXT4 = os.environ.get(
    "PYTHON_EXT4",
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "python-ext4"),
)
sys.path.insert(0, _PY_EXT4)
import ext4  # noqa: E402


def extract(image_path: str, outdir: str, offset: int = 0) -> None:
    with open(image_path, "rb") as f:
        volume = ext4.Volume(f, offset=offset)
        os.makedirs(outdir, exist_ok=True)
        walk(volume, volume.root, outdir.encode() if isinstance(outdir, str) else outdir)


def walk(volume, dir_inode, outdir: bytes) -> None:
    for dirent, _ft in dir_inode.opendir():
        name = dirent.name_bytes
        if name in (b".", b".."):
            continue
        inode = volume.inodes[dirent.inode]
        path = os.path.join(outdir, name)
        if isinstance(inode, ext4.Directory):
            os.makedirs(path, exist_ok=True)
            walk(volume, inode, path)
        elif isinstance(inode, ext4.File):
            with open(path, "wb") as o:
                o.write(inode.open().read())
        elif isinstance(inode, ext4.SymbolicLink):
            os.symlink(inode.readlink(), path)
        # Fifo / CharacterDevice / BlockDevice / Socket / UnknownInode: skipped


def main() -> None:
    args = sys.argv[1:]
    offset = 0
    while args and args[0] == "--offset":
        offset = int(args[1])
        args = args[2:]
    if len(args) != 2:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    extract(args[0], args[1], offset)


if __name__ == "__main__":
    main()
