#!/usr/bin/env python3
"""Generate an Android-system-image-like ext4 image for benchmarks.

Layout: many small files (apps/resources/xml), medium .so/.jar/.dex files and a
few very large files (including one with holes) - the workload mix the
extractor is designed for.

Usage: gen_bench.py <OUTPUT_IMG> [SIZE_MB=6144]
"""
import os
import random
import shutil
import subprocess
import sys

RNG = random.Random(4242)


def rand_data(n):
    out = bytearray()
    while len(out) < n:
        out += RNG.randbytes(min(n - len(out), 1 << 20))
    return bytes(out)


def main():
    img = sys.argv[1]
    size_mb = int(sys.argv[2]) if len(sys.argv) > 2 else 6144
    src = img + ".src"
    shutil.rmtree(src, ignore_errors=True)

    def w(rel, data):
        p = os.path.join(src, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "wb") as f:
            f.write(data)

    print("[bench] generating source tree ...")
    # 120 "apps": each with a dex (1-8MB), a few res files and xml
    for a in range(120):
        base = f"system/app/App{a:03d}"
        w(f"{base}/classes.dex", rand_data((1 + a % 8) << 20))
        for r in range(30):
            w(f"{base}/res/res{r:03d}.png", rand_data(RNG.randint(2000, 60000)))
        w(f"{base}/AndroidManifest.xml", rand_data(RNG.randint(400, 4000)))
    # 250 shared libs
    for i in range(250):
        w(f"system/lib64/lib{ i:03d}.so", rand_data(RNG.randint(100_000, 2_500_000)))
    # framework jars
    for i in range(40):
        w(f"system/framework/framework{i:02d}.jar", rand_data(RNG.randint(500_000, 12_000_000)))
    # fonts + etc (small files)
    for i in range(400):
        w(f"system/fonts/font{i:03d}.ttf", rand_data(RNG.randint(30_000, 300_000)))
    for i in range(1500):
        w(f"system/etc/conf{i:04d}.xml", rand_data(RNG.randint(100, 4000)))
    # big files
    with open(os.path.join(src, "system/build_big.img"), "wb") as f:
        for _ in range(512):
            f.write(RNG.randbytes(1 << 20))          # 512 MiB
    with open(os.path.join(src, "system/media_big.dat"), "wb") as f:
        for _ in range(1024):
            f.write(RNG.randbytes(1 << 20))          # 1 GiB
    with open(os.path.join(src, "system/sparse_big.dat"), "wb") as f:
        for _ in range(128):
            f.write(RNG.randbytes(1 << 20))          # 128 MiB data
        f.seek(3 << 30)                              # + holes up to 3 GiB
        f.write(RNG.randbytes(1 << 20))
        f.truncate((3 << 30) + (256 << 20))
    # unicode + hardlinks + symlinks
    for i, name in enumerate(["中文资源", "日本語リソース", "한국어자원", "🚀-emoji"]):
        w(f"system/etc/{name}.conf", rand_data(RNG.randint(1000, 90000)))
    for i in range(50):
        os.symlink(f"lib{i:03d}.so", os.path.join(src, f"system/lib64/alias{i:03d}.so"))
    os.link(os.path.join(src, "system/build_big.img"),
            os.path.join(src, "system/build_big.link"))

    print("[bench] mkfs.ext4 ...")
    with open(img, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)
    subprocess.run(
        ["mkfs.ext4", "-q", "-F", "-b", "4096", "-I", "256",
         "-O", "64bit,metadata_csum,dir_index,filetype,extent",
         "-d", src, img],
        check=True,
    )
    shutil.rmtree(src)
    print("[bench] done:", img)


if __name__ == "__main__":
    main()
