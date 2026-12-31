# EXT4 Extract RS

[English](README.md) | [中文](README_zh.md)

A high-performance ext4 image extraction tool written in Rust. It extracts raw ext4 filesystem images — Android system partitions, firmware dumps, and embedded Linux root filesystems — into directory trees.

## Features

- **Fast** — parallel extraction with coalesced reads ordered by disk offset
- **Embedded filesystems** — `--offset` extracts filesystems at arbitrary offsets within larger images (decimal or hexadecimal)
- **Full filename support** — filenames are handled as raw bytes, preserving Chinese characters, emoji, other non-ASCII names, and even invalid UTF-8 byte sequences
- **Sparse output** — `--sparse` stores zero regions as holes
- **HDD / SSD optimization** — `--disk hdd|ssd` selects a sequential read pipeline for HDDs (avoiding seek thrashing) or deep concurrent queues for SSDs; defaults to `ssd`
- **Android metadata generation** — `--fsconfig` and `--contexts` generate per-file uid/gid/mode and SELinux labels required for repacking Android partitions; metadata is generated only when requested
- **Metadata restoration** — `--preserve` restores permission bits and nanosecond-precision timestamps from the image

## Building

**x86_64**
```bash
# Install musl tools (required for portable Linux builds)
sudo apt install -y musl-tools

rustup target add x86_64-unknown-linux-musl

# Build for compatibility across Linux distributions
cargo build --release --locked --target x86_64-unknown-linux-musl
# Output: target/x86_64-unknown-linux-musl/release/ext4-extract

# Build for the current system
cargo build --release
# Output: target/release/ext4-extract
```
**aarch64**
```bash
# Install musl tools (required for portable Linux builds)
sudo apt install -y musl-tools

rustup target add aarch64-unknown-linux-musl

# Build for compatibility across Linux distributions
cargo build --release --locked --target aarch64-unknown-linux-musl
# Output: target/aarch64-unknown-linux-musl/release/ext4-extract

# Build for the current system
cargo build --release
# Output: target/release/ext4-extract
```

## Usage

```
ext4-extract [OPTIONS] <IMAGE> <OUTPUT_DIR>
```

`<IMAGE>` is a raw ext4 image file. `<OUTPUT_DIR>` is created automatically if it does not exist.

| Option | Description |
| --- | --- |
| `-o, --offset <BYTES>` | Filesystem offset within the image (decimal or `0x…`) |
| `-j, --threads <N>` | Number of worker threads (default: 4× CPU count, clamped to 4–32) |
| `--sparse` | Store zero regions as holes instead of writing zero bytes |
| `--preserve` | Restore permission bits and timestamps (disabled by default) |
| `--no-mode` | Do not restore permission bits |
| `--no-times` | Do not restore access and modification timestamps |
| `--specials skip\|mknod` | How to handle FIFOs, sockets, and device nodes (default: `skip`) |
| `--disk hdd\|ssd` | I/O profile (default: `ssd`) |
| `--fsconfig <FILE>` | Generate a `fs_config` file at `<FILE>` |
| `--contexts <FILE>` | Generate a `file_contexts` file at `<FILE>` |
| `-q, --quiet` | Only print errors |
| `-h, --help` | Show help |
| `-V, --version` | Show version |

### Examples

```bash
# Extract a system image
ext4-extract system.img out/

# Extract a partition embedded at a 4 KiB offset within a full dump
ext4-extract --offset 4096 dump.img out/

# Extract and generate Android metadata for repacking
ext4-extract --fsconfig out/system_fs_config \
             --contexts out/system_file_contexts \
             system.img out/system

# Rotational storage input (SATA HDD)
ext4-extract --disk hdd system.img out/

# Sparse output: identical bytes, with zero regions stored as holes
ext4-extract --sparse system.img out/

# Restore permission bits and timestamps from the image
ext4-extract --preserve system.img out/
```

**fs_config** — one line per entry, in directory traversal order:

```
/ 0 0 0755
/lost+found 0 0 0700
system 0 0 0755
system/bin/sh 0 2000 0755 capabilities=0xc00000
system/bin/link 0 2000 0644 /system/bin/toybox
system/cache 1000 2001 0770
```

- Fields: `<path> <uid> <gid> <mode>`, where mode is expressed as four octal digits (`i_mode & 07777`, including suid/sgid/sticky bits).
- uid/gid are taken from the lower 16 bits of the on-disk inode values.
- Files with a `security.capability` attribute have a trailing ` capabilities=0x…` field (standard Android capability encoding).
- Symlink entries end with the link target.
- The first three lines are fixed headers whose order and uid/gid depend on the partition name: `system` → `/`, `/lost+found`, `system`; `vendor` → `/ 0 2000 0755`, `vendor 0 0 0755`, `vendor 0 2000 0755`; other names → `/`, `<name>`, `/lost+found`.

**file_contexts** — one line per entry, sorted bytewise:

```
/ u:object_r:rootfs:s0
/system(/.*)? u:object_r:rootfs:s0
/system u:object_r:rootfs:s0
/system/lost\+found u:object_r:rootfs:s0
/system/bin/sh u:object_r:shell_exec:s0
/system/etc/test\.conf u:object_r:system_file:s0
```

- Fields: `/<path> <SELinux context>`, taken from each entry's `security.selinux` extended attribute. Entries without this attribute are omitted.
- The characters `\ ^ $ . | ? * + ( ) { } [ ]` in paths are escaped with a backslash (so `lost+found` appears as `lost\+found`, and `test.conf` as `test\.conf`).
- When at least one entry exists, four fixed header lines are prepended. The root context is taken from the first sorted line matching `lost..found`, falling back to `u:object_r:rootfs:s0`. If no entries have a label, the file contains a single newline.

## I/O Profiles: HDD and SSD

| | `--disk hdd` (rotational storage) | `--disk ssd` (default) |
| --- | --- | --- |
| Read concurrency | Single sequential reader thread | One reader per worker |
| Read coalescing gap | 256 KiB | 64 KiB |
| Read window size | 8 MiB | 4 MiB |
| Large-file streaming chunks | 8 MiB | 4 MiB |
| Thread roles | 1 reader + N writers (bounded queue) | N combined read/write workers |

On rotational storage, concurrent readers accessing different regions of an image cause frequent head seeks, reducing throughput to random-I/O performance levels. The `hdd` profile therefore uses a single thread to read the image sequentially from start to finish and passes assembled file streams to parallel writers. Solid-state storage does not suffer from this penalty and benefits from greater queue depth, so the default profile performs concurrent reads and writes.

## Included Tools

The `tools/` directory contains verification and benchmarking tools used during development:

- `gen_corpus.py` — generates ext4 test images covering various edge cases (hash-tree directories, block-map inodes, inline data, holes, uninitialized extents, short reads, non-ASCII and invalid UTF-8 filenames, symlinks, hard links, 1K/4K block sizes, and 32/64-bit descriptors), and injects malformed structures into images
- `gen_bad.py` — generates corrupted images for error-path testing
- `compare_trees.py` / `manifest_tree.py` — exact directory tree comparison (file sets, content hashes, and link targets), either side by side or using manifests for images too large to hold both trees
- `run_parity.sh` — differential test runner (also covers `--disk hdd`)
- `gen_bench.py` / `bench.sh` — Android-style benchmark image generator and timing script

## Limitations

- Input must be a raw ext4 image
- uid/gid ownership is not restored
- Special files are skipped by default unless `--specials mknod` is specified
- Corrupted external xattr blocks are skipped with a warning (extraction itself still succeeds)

## Community
- QQ:1045530205
- Telegram:https://t.me/ELFRCGroup
