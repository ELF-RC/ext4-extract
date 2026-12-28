#!/usr/bin/env python3
"""Build the differential-test corpus of ext4 images for the parity tests.

Creates a set of images covering the parsing quirks of Eeems/python-ext4:
htree dirs, block-map inodes, inline data, holes, uninitialized extents,
short reads at image EOF, non-ASCII / invalid-UTF-8 file names, symlinks,
hardlinks, 1K/4K blocks, 32/64-bit descriptors, inode sizes 128..256.

Usage: gen_corpus.py <OUTPUT_DIR>
"""
import os
import random
import shutil
import struct
import subprocess
import sys

RNG = random.Random(20261228)
if "PYTHONDONTWRITEBYTECODE" not in os.environ:
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"


def run(*cmd, **kw):
    r = subprocess.run(cmd, capture_output=True, **kw)
    if r.returncode != 0:
        print("FAILED:", cmd)
        print(r.stdout.decode(errors="replace"))
        print(r.stderr.decode(errors="replace"))
        raise SystemExit(1)
    return r


def write_file(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)


def rand_data(n):
    out = bytearray()
    while len(out) < n:
        out += RNG.randbytes(min(n - len(out), 1 << 16))
    return bytes(out)


def build_tree_basic(src):
    """Rich tree: sizes around block boundaries, holes, names, links."""
    shutil.rmtree(src, ignore_errors=True)
    os.makedirs(src)

    # flat directory with many files (htree material)
    for i in range(300):
        write_file(os.path.join(src, f"small_{i:04d}.dat"), f"payload {i}\n".encode() * (i % 7 + 1))

    # block-boundary sizes
    for size in (0, 1, 2, 15, 4095, 4096, 4097, 8191, 8192, 8193, 65535, 65536, 65537):
        write_file(os.path.join(src, f"size_{size}.bin"), rand_data(size))

    # nested dirs
    p = src
    for level in range(6):
        p = os.path.join(p, f"level{level}")
        os.makedirs(p)
        write_file(os.path.join(p, f"nested{level}.txt"), f"level {level}\n".encode() * 100)
    write_file(os.path.join(p, "deep.bin"), rand_data(3 * 1024 * 1024))

    # big random file
    with open(os.path.join(src, "big_random.bin"), "wb") as f:
        for _ in range(64):
            f.write(RNG.randbytes(1 << 20))

    # file with holes (sparse source file)
    with open(os.path.join(src, "sparse_holes.bin"), "wb") as f:
        f.write(b"A" * (1 << 20))
        f.seek(64 << 20)
        f.write(b"B" * (1 << 20))
        f.seek(200 << 20)
        f.write(b"C" * (1 << 20))
        f.truncate(220 << 20)

    # empty file & empty dir
    write_file(os.path.join(src, "empty_file"), b"")
    os.makedirs(os.path.join(src, "empty_dir"))

    # symlinks
    os.symlink("small_0000.dat", os.path.join(src, "link_fast_short"))
    os.symlink("x" * 60, os.path.join(src, "link_fast_60"))
    os.symlink("t" * 300, os.path.join(src, "link_slow"))
    os.symlink("../../small_0000.dat", os.path.join(src, "link_relative"))
    os.symlink("/nonexistent/path", os.path.join(src, "link_absolute"))
    os.symlink("link_fast_short", os.path.join(src, "link_chain"))

    # hardlinks
    os.link(os.path.join(src, "size_4096.bin"), os.path.join(src, "hardlink_1"))
    os.link(os.path.join(src, "size_4096.bin"), os.path.join(src, "hardlink_2"))

    # non-ASCII names
    names = [
        "中文文件.txt",
        "日本語のファイル",
        "한국어파일",
        "árvore-témoin",
        "Ελληνικά",
        "emoji-🚀-file",
        "mixed-中文-English-٩٠",
        "한 中 日 🚀 mixed",
        " " * 3 + "spaces  and  dots...txt",
        "newline\nin\nname.txt",
        "tab\tname",
        "quote'name\".txt",
        "x" * 255,
        "深" * 80,
        "über-öl-ä",
        "˞ˠʰʷ-name",
    ]
    for i, name in enumerate(names):
        write_file(os.path.join(src, name), f"unicode content {i}: {name}\n".encode("utf-8"))

    # invalid-UTF-8 names (raw bytes)
    for i, raw in enumerate([b"\xff\xfe", b"gbk-\xd6\xd0\xce\xc4", b"\x80\x81\x82", b"a\xffb"]):
        path = os.path.join(os.fsencode(src), b"raw_" + raw + b".dat")
        write_file(path, f"raw name content {i}\n".encode())

    # invalid-UTF-8 symlink target
    os.symlink(b"target\xff\xfe", os.path.join(os.fsencode(src), b"link_raw_target"))

    # permissions variety (for --meta tests)
    for name, mode in (("perm_755", 0o755), ("perm_600", 0o600), ("perm_444", 0o444), ("perm_777", 0o777)):
        p = os.path.join(src, name)
        write_file(p, f"mode {mode:o}\n".encode())
        os.chmod(p, mode)


def build_tree_small(src):
    shutil.rmtree(src, ignore_errors=True)
    os.makedirs(src)
    for i in range(50):
        write_file(os.path.join(src, f"f{i:03d}"), rand_data(i * 37 % 5000))
    os.symlink("f000", os.path.join(src, "link"))


def build_tree_htree(src):
    shutil.rmtree(src, ignore_errors=True)
    os.makedirs(src)
    for i in range(3000):
        write_file(os.path.join(src, f"ht{i:05d}"), f"htree payload {i}\n".encode())


def build_tree_inline(src):
    shutil.rmtree(src, ignore_errors=True)
    os.makedirs(src)
    for i in range(20):
        write_file(os.path.join(src, f"tiny{i}"), f"in{i}\n".encode())


def mkimage(img, size_mb, src, *opts):
    with open(img, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)
    run("mkfs.ext4", "-q", "-F", *opts, "-d", src, img)
    return img


# --------------------------------------------------------------------------
# raw-image surgery helpers (python-ext4 semantics for locating structures)
# --------------------------------------------------------------------------

def vol_offsets(img):
    with open(img, "rb") as f:
        f.seek(0x400)
        sb = f.read(1024)
    (log_bs,) = struct.unpack_from("<I", sb, 0x18)
    block_size = 1 << (10 + log_bs)
    inodes_count, blocks_count = struct.unpack_from("<II", sb, 0x00)
    inodes_per_group = struct.unpack_from("<I", sb, 0x28)[0]
    inode_size = struct.unpack_from("<H", sb, 0x58)[0]
    incompat = struct.unpack_from("<I", sb, 0x60)[0]
    desc_size = struct.unpack_from("<H", sb, 0xFE)[0] if incompat & 0x80 else 32
    gdt = (0x400 // block_size + 1) * block_size
    return dict(block_size=block_size, inode_size=inode_size,
                inodes_per_group=inodes_per_group,
                num_groups=(inodes_count + inodes_per_group - 1) // inodes_per_group,
                gdt=gdt, desc_size=desc_size, is64=bool(incompat & 0x80))


def inode_offset(img, ino):
    v = vol_offsets(img)
    group = (ino - 1) // v["inodes_per_group"]
    idx = (ino - 1) % v["inodes_per_group"]
    with open(img, "rb") as f:
        f.seek(v["gdt"] + group * v["desc_size"])
        gd = f.read(64)
    lo = struct.unpack_from("<I", gd, 8)[0]
    hi = struct.unpack_from("<I", gd, 40)[0] if v["is64"] else 0
    table = (hi << 32 | lo) * v["block_size"]
    return table + idx * v["inode_size"], v


def read_inode(img, ino):
    off, v = inode_offset(img, ino)
    with open(img, "rb") as f:
        f.seek(off)
        raw = f.read(256)
    return off, raw, v


def write_at(img, off, data):
    with open(img, "r+b") as f:
        f.seek(off)
        f.write(data)


def find_inode_by_name(img, dir_ino, name):
    """Very small directory scanner used to locate test inodes."""
    import importlib
    sys.path.insert(0, os.environ.get(
        "PYTHON_EXT4",
        os.path.join(os.path.dirname(os.path.abspath(__file__)), "python-ext4"),
    ))
    ext4 = importlib.import_module("ext4")
    with open(img, "rb") as f:
        vol = ext4.Volume(f)
        return vol.inode_at(name).i_no


def patch_image(img):
    """Inject pathological structures to exercise python quirks."""
    # 1. uninitialized extent: take a file with one extent, mark it uninit
    ino = find_inode_by_name(img, 2, "/size_8192.bin")
    off, raw, v = read_inode(img, ino)
    assert struct.unpack_from("<I", raw, 32)[0] & 0x80000  # EXTENTS
    # extent header at off+40: magic, entries, max, depth
    magic, entries, _mx, depth = struct.unpack_from("<HHHH", raw, 40)
    assert magic == 0xF30A and entries == 1 and depth == 0
    ee_block, ee_len, hi, lo = struct.unpack_from("<IHHI", raw, 52)
    ee_len = (ee_len + 32768) & 0xFFFF  # mark uninitialized
    write_at(img, off + 52, struct.pack("<IHHI", ee_block, ee_len, hi, lo))

    # 2. hole in the middle + tail beyond i_size: split a 2-extent layout
    ino = find_inode_by_name(img, 2, "/size_65537.bin")
    off, raw, v = read_inode(img, ino)
    magic, entries, _mx, depth = struct.unpack_from("<HHHH", raw, 40)
    assert magic == 0xF30A and entries == 1 and depth == 0
    ee_block, ee_len, hi, lo = struct.unpack_from("<IHHI", raw, 52)
    # keep blocks 0..3 and 8..11 -> hole 4..7 (tail zero region beyond i_size
    # is produced by truncating i_size instead)
    hdr = struct.pack("<HHHH", 0xF30A, 2, 4, 0) + struct.pack("<I", 0)
    e1 = struct.pack("<IHHI", 0, 4, hi, lo)
    e2 = struct.pack("<IHHI", 8, 4, hi, lo + 8)
    write_at(img, off + 40, hdr + e1 + e2)
    # 3. short-read shift: a bogus extent past the end of the image
    ino = find_inode_by_name(img, 2, "/big_random.bin")
    off, raw, v = read_inode(img, ino)
    magic, entries, _mx, depth = struct.unpack_from("<HHHH", raw, 40)
    assert magic == 0xF30A and entries == 1 and depth == 0
    # last extent: point 16 blocks of the file at the very end of the image
    size = os.path.getsize(img)
    bad_block = (size // v["block_size"]) - 8
    ee_block, ee_len, hi, lo = struct.unpack_from("<IHHI", raw, 52)
    hdr = struct.pack("<HHHH", 0xF30A, 2, 4, 0) + struct.pack("<I", 0)
    e1 = struct.pack("<IHHI", 0, 8, hi, lo)
    e2 = struct.pack("<IHHI", 8, 8, 0, bad_block)
    write_at(img, off + 40, hdr + e1 + e2)

    # 4. inline-data file with i_size > 60 (unclamped read past the inode)
    ino = find_inode_by_name(img, 2, "/perm_600")
    off, raw, v = read_inode(img, ino)
    flags = (struct.unpack_from("<I", raw, 32)[0] | 0x10000000) & ~0x00080000  # INLINE, no EXTENTS
    write_at(img, off + 32, struct.pack("<I", flags))
    write_at(img, off + 4, struct.pack("<I", 200))  # i_size_lo = 200
    # seed some recognizable bytes into the i_block area
    write_at(img, off + 40, b"INLINE-DATA-" * 5)

    # 5. normal inline-data file (i_size 40 <= 60)
    ino = find_inode_by_name(img, 2, "/perm_777")
    off, raw, v = read_inode(img, ino)
    flags = (struct.unpack_from("<I", raw, 32)[0] | 0x10000000) & ~0x00080000  # INLINE, no EXTENTS
    write_at(img, off + 32, struct.pack("<I", flags))
    write_at(img, off + 4, struct.pack("<I", 40))
    write_at(img, off + 40, b"X" * 40)

    # 6. block-map file (EXTENTS flag cleared -> python reads zeroes)
    ino = find_inode_by_name(img, 2, "/perm_755")
    off, raw, v = read_inode(img, ino)
    flags = struct.unpack_from("<I", raw, 32)[0] & ~0x00080000
    write_at(img, off + 32, struct.pack("<I", flags))
    # fake a block map pointing somewhere real; both tools must ignore it
    write_at(img, off + 40, struct.pack("<5I", 100, 101, 102, 103, 104))

    # 7. file whose i_size exceeds the allocated blocks (tail = zeroes)
    ino = find_inode_by_name(img, 2, "/size_0.bin")
    off, raw, v = read_inode(img, ino)
    write_at(img, off + 4, struct.pack("<I", 9000))
    write_at(img, off + 108, struct.pack("<I", 0))  # i_size_high


def make_corpus(out):
    os.makedirs(out, exist_ok=True)
    src = os.path.join(out, "src")

    print("[corpus] building source trees...")
    build_tree_basic(os.path.join(src, "basic"))
    build_tree_small(os.path.join(src, "small"))
    build_tree_htree(os.path.join(src, "htree"))
    build_tree_inline(os.path.join(src, "inline"))

    print("[corpus] basic.ext4 ...")
    mkimage(os.path.join(out, "basic.ext4"), 768, os.path.join(src, "basic"),
            "-b", "4096", "-I", "256", "-O", "64bit,metadata_csum,dir_index,filetype,extent")

    print("[corpus] old.ext4 (block-map, no filetype, 1K, 128-byte inodes) ...")
    mkimage(os.path.join(out, "old.ext4"), 128, os.path.join(src, "small"),
            "-b", "1024", "-I", "128",
            "-O", "^64bit,^metadata_csum,^dir_index,^filetype,^extent,^huge_file")

    print("[corpus] htree.ext4 (1K blocks, forced hash-tree dirs) ...")
    img = mkimage(os.path.join(out, "htree.ext4"), 128, os.path.join(src, "htree"),
                  "-b", "1024", "-O", "64bit,dir_index,filetype,extent")
    run("e2fsck", "-fyD", img)

    print("[corpus] inline.ext4 ...")
    img = mkimage(os.path.join(out, "inline.ext4"), 32, os.path.join(src, "inline"),
                  "-b", "4096", "-O", "inline_data,^64bit")
    # make sure files really carry the inline flag
    ino = find_inode_by_name(img, 2, "/tiny0")
    off, raw, v = read_inode(img, ino)
    flags = struct.unpack_from("<I", raw, 32)[0]
    if not flags & 0x10000000:
        print("  (mkfs -d did not inline; forcing inline layout manually)")
        for i in range(20):
            ino = find_inode_by_name(img, 2, f"/tiny{i}")
            off, raw, v = read_inode(img, ino)
            data = f"in{i}\n".encode()
            flags = struct.unpack_from("<I", raw, 32)[0] | 0x10000000
            write_at(img, off + 32, struct.pack("<I", flags))
            write_at(img, off + 4, struct.pack("<I", len(data)))
            write_at(img, off + 40, data)
    run("e2fsck", "-fn", img)

    print("[corpus] patched.ext4 (quirk injection) ...")
    shutil.copy(os.path.join(out, "basic.ext4"), os.path.join(out, "patched.ext4"))
    patch_image(os.path.join(out, "patched.ext4"))

    print("[corpus] offset.ext4 (image embedded at +8KiB) ...")
    with open(os.path.join(out, "offset.ext4"), "wb") as out_f:
        out_f.write(b"\xA5" * 8192)
        with open(os.path.join(out, "basic.ext4"), "rb") as in_f:
            shutil.copyfileobj(in_f, out_f)

    print("[corpus] done:", out)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(__doc__)
        sys.exit(2)
    make_corpus(sys.argv[1])
