#!/usr/bin/env python3
"""Create corrupted images to verify error-path parity (both tools must fail).

Usage: gen_bad.py <CORPUS_DIR>  (needs basic.ext4 to exist)
"""
import os
import shutil
import struct
import sys

sys.path.insert(0, os.environ.get(
    "PYTHON_EXT4",
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "python-ext4"),
))
import ext4  # noqa: E402


def find_inode(img, path):
    with open(img, "rb") as f:
        vol = ext4.Volume(f)
        return vol.inode_at(path).i_no


def main():
    corpus = sys.argv[1]
    src = os.path.join(corpus, "basic.ext4")

    # 1. bad superblock magic -> MagicError in python, magic error in rust
    img = os.path.join(corpus, "bad_magic.ext4")
    shutil.copy(src, img)
    with open(img, "r+b") as f:
        f.seek(0x400 + 0x38)
        f.write(b"\x00\x00")
    print("bad_magic.ext4")

    # 2. dirent with invalid file type (9) -> OpenDirectoryError in python,
    #    unexpected-file-type error in rust
    img = os.path.join(corpus, "bad_ft.ext4")
    shutil.copy(src, img)
    ino = find_inode(img, "/small_0000.dat")
    with open(img, "rb") as f:
        vol = ext4.Volume(f)
        root = vol.root
        data = root._open().read()
        off = 0
        img_pos = None
        while off < len(data):
            d_inode, d_rec_len, d_name_len, d_ft = struct.unpack_from("<IHBB", data, off)
            if d_inode == ino:
                # locate the dirent in the image via the extent tree
                fblk = off // vol.block_size
                for e in root.extents:
                    eff_len = e.ee_len if e.ee_len < 32768 else e.ee_len - 32768
                    if e.ee_block <= fblk < e.ee_block + eff_len:
                        img_pos = (e.ee_start + (fblk - e.ee_block)) * vol.block_size + (off % vol.block_size)
                        break
                break
            off += d_rec_len
    assert img_pos is not None, "dirent not found"
    with open(img, "r+b") as g:
        g.seek(img_pos + 7)  # file_type byte of the dirent
        g.write(b"\x09")
    print("bad_ft.ext4")

    # 3. fast symlink with i_size > 60 -> MalformedInodeError in python
    img = os.path.join(corpus, "bad_symlink.ext4")
    shutil.copy(src, img)
    ino = find_inode(img, "/link_fast_short")
    with open(img, "rb") as f:
        vol = ext4.Volume(f)
        off = vol.inodes.offset(ino)
    with open(img, "r+b") as f:
        f.seek(off + 4)  # i_size_lo
        f.write(struct.pack("<I", 61))
    print("bad_symlink.ext4")


if __name__ == "__main__":
    main()
