# ext4-extract

[English](README.md) | [中文](README_zh.md)

A high-performance ext4 image extraction tool written in Rust.

`ext4-extract` unpacks raw ext4 filesystem images — Android system partitions,
firmware dumps, embedded Linux root filesystems — into a directory tree. It is
built for speed and exactness: a full Android system image is extracted at
more than 1 GB/s, and every file is reproduced byte-for-byte. It can also
generate Android `fs_config` and `file_contexts` metadata next to the
extracted tree for repacking workflows.

```
ext4-extract system.img out/
```

## Features

- **Fast** — parallel extraction with coalesced, disk-ordered reads; measured
  1.3–2.4 GB/s on real and synthetic Android images
- **Byte-exact output** — file contents and symlink targets are reproduced
  exactly; zero regions and special on-disk layouts are handled correctly
- **Embedded filesystems** — `--offset` extracts a filesystem that lives
  inside a larger image at an arbitrary offset (decimal or hex)
- **Full filename support** — names are handled as raw bytes: Chinese, emoji
  and other non-ASCII names, even invalid UTF-8 sequences, are preserved
  exactly
- **Sparse output** — `--sparse` stores zero regions as holes (identical file
  contents, less disk usage and write traffic)
- **IO profiles for SATA HDD and SATA SSD** — `--disk hdd|ssd` selects a
  sequential-read pipeline (no seek thrashing on rotational disks) or deep
  concurrent queues (solid state); default is `ssd`
- **Android metadata generation** — `--fsconfig` and `--contexts` write the
  per-file uid/gid/mode and SELinux label files used when repacking Android
  partitions; nothing is generated unless requested
- **Metadata restore** — `--preserve` restores permission bits and
  nanosecond timestamps from the image
- **Tiny footprint** — a single static binary (~500 KB), one dependency
  (`libc`)

## Building

```bash
cargo build --release
# binary: target/release/ext4-extract
```

## Usage

```
ext4-extract [OPTIONS] <IMAGE> <OUTPUT_DIR>
```

`<IMAGE>` is a raw ext4 image file. `<OUTPUT_DIR>` is created if missing.

| Option | Description |
| --- | --- |
| `-o, --offset <BYTES>` | Offset of the filesystem inside the image (decimal or `0x…`) |
| `-j, --threads <N>` | Worker threads (default: 4× CPU count, clamped to 4–32) |
| `--sparse` | Store zero regions as holes instead of writing zero bytes |
| `--preserve` | Restore permission bits and timestamps (off by default) |
| `--no-mode` | Do not restore permission bits |
| `--no-times` | Do not restore access/modify timestamps |
| `--specials skip\|mknod` | How to handle fifo/socket/device nodes (default: skip) |
| `--disk hdd\|ssd` | IO profile (default: `ssd`) |
| `--fsconfig <FILE>` | Write an Android `fs_config` file to `<FILE>` |
| `--contexts <FILE>` | Write an Android `file_contexts` file to `<FILE>` |
| `-q, --quiet` | Only print errors |
| `-h, --help` | Show help |
| `-V, --version` | Show version |

### Examples

```bash
# Extract a system image
ext4-extract system.img out/

# Extract a partition embedded 4 KiB into a full dump
ext4-extract --offset 4096 dump.img out/

# Extract and generate Android metadata for repacking
ext4-extract --fsconfig out/system_fs_config \
             --contexts out/system_file_contexts \
             system.img out/system

# Rotational disk input (SATA HDD)
ext4-extract --disk hdd system.img out/

# Sparse output: same bytes, holes instead of zero runs
ext4-extract --sparse system.img out/

# Restore permission bits and timestamps from the image
ext4-extract --preserve system.img out/
```

## Extraction behavior

The extracted tree reproduces the filesystem contents exactly:

- **Directories** are created recursively; entries are processed in on-disk
  order. Duplicate names (corrupt images) resolve to the last occurrence.
- **Regular files** contain the exact file bytes. Holes and uninitialized
  extents are materialized as zeroes, inline-data files are read from the
  inode table, and a block truncated by the end of the image shifts the rest
  of the stream rather than being zero-padded. Inodes that use legacy block
  maps instead of extents read as zeroes.
- **Symlinks** are created with their exact target bytes (fast and slow
  symlinks).
- **Hard links** are extracted as independent files, one per path.
- **Fifos, sockets and device nodes** are skipped by default (with a warning);
  `--specials mknod` creates them instead.
- **Unknown inode types** are skipped with a warning.
- **Metadata**: by default files are created with the process umask and the
  current timestamp. `--preserve` restores the permission bits
  (`mode & 07777`, including suid/sgid/sticky) and access/modify timestamps
  (nanosecond precision) stored in the image. uid/gid ownership is not
  changed (requires root) and extended attributes are not written to the
  extracted files.

## Android fs_config and file_contexts

When repacking an Android partition, each file needs its uid/gid/mode
(`fs_config`) and SELinux label (`file_contexts`). `--fsconfig <FILE>` and
`--contexts <FILE>` generate both files while extracting; when the options are
omitted, nothing is generated.

The path prefix inside both files is derived from the image file name
(`system.img` → `system/...`). Regular files, directories and symlinks each
produce one entry per path (hard links produce one line per path).

**fs_config** — one line per entry, in directory-walk order:

```
/ 0 0 0755
/lost+found 0 0 0700
system 0 0 0755
system/bin/sh 0 2000 0755 capabilities=0xc00000
system/bin/link 0 2000 0644 /system/bin/toybox
system/cache 1000 2001 0770
```

- Fields: `<path> <uid> <gid> <mode>` where mode is four octal digits
  (`i_mode & 07777`, so suid/sgid/sticky bits are included).
- uid/gid are the low 16 bits of the on-disk inode values.
- Files with a `security.capability` attribute get a trailing
  ` capabilities=0x…` field (the standard Android capability encoding).
- Symlink lines end with the link target.
- The first three lines are fixed headers whose order and uid/gid depend on
  the partition name: `system` → `/`, `/lost+found`, `system`; `vendor` →
  `/ 0 2000 0755`, `vendor 0 0 0755`, `vendor 0 2000 0755`; any other name →
  `/`, `<name>`, `/lost+found`.

**file_contexts** — one line per entry, sorted byte-wise:

```
/ u:object_r:rootfs:s0
/system(/.*)? u:object_r:rootfs:s0
/system u:object_r:rootfs:s0
/system/lost+\found u:object_r:rootfs:s0
/system/bin/sh u:object_r:shell_exec:s0
/system/etc/test\.conf u:object_r:system_file:s0
```

- Fields: `/<path> <selinux context>`, taken from each entry's
  `security.selinux` extended attribute. Entries without one produce no line.
- The characters `\ ^ $ . | ? * + ( ) { } [ ]` in paths are escaped with a
  backslash (so `lost+found` appears as `lost+\found`, `test.conf` as
  `test\.conf`).
- When at least one entry exists, four fixed header lines are prepended; the
  root context is taken from the first (sorted) line matching
  `lost..found`, falling back to `u:object_r:rootfs:s0`. When no entry has a
  label, the file contains a single newline.

The generated files are stable: the same image always produces the same bytes.

## IO profiles: SATA HDD and SATA SSD

| | `--disk hdd` (rotational disk) | `--disk ssd` (default) |
| --- | --- | --- |
| Read concurrency | single sequential reader thread | one reader per worker |
| Read coalescing gap | 256 KiB | 64 KiB |
| Read window size | 8 MiB | 4 MiB |
| Big file streaming | 8 MiB chunks | 4 MiB chunks |
| Thread roles | 1 reader + N writers (bounded queue) | N read/write workers |

On a rotational disk, concurrent readers in different image regions make the
drive head seek constantly, which collapses throughput to random-IOPS levels;
the `hdd` profile therefore reads the image strictly front to back with one
thread and hands assembled files to parallel writers. Solid state storage
has no such penalty and benefits from queue depth, so the default profile
reads and writes concurrently.

## Performance

Measured on an Intel Xeon Platinum 8575C (3 vCPU), tmpfs output:

| Workload | Size | Time | Throughput |
| --- | ---: | ---: | ---: |
| Android 18 GSI `system.img` (4549 entries) | 2.1 GB | 1.4 s | ~1.3 GB/s |
| Android 18 GSI with GMS (4326 entries) | 4.0 GB / 3.8 GB content | 2.4 s | ~1.5 GB/s |
| Synthetic tree (1333 files) | 572 MB | 0.24 s | ~2.4 GB/s |

Thread scaling (synthetic image): 1 thread 0.48 s → 4 threads 0.29 s →
16 threads 0.27 s. Extraction is IO-bound by design: the default thread count
oversubscribes the CPUs to hide per-file create latency.

## Included tools

The `tools/` directory contains the verification and benchmark helpers used
during development:

- `gen_corpus.py` — builds ext4 test images covering the edge cases (hash-tree
  directories, block-map inodes, inline data, holes, uninitialized extents,
  short reads, non-ASCII and invalid-UTF-8 names, symlinks, hard links,
  1K/4K block sizes, 32/64-bit descriptors) and injects pathological
  structures into a patched image
- `gen_bad.py` — creates corrupted images for error-path checks
- `compare_trees.py` / `manifest_tree.py` — exact tree comparison (file sets,
  content hashes, symlink targets), either side by side or via manifests for
  images too large to hold two trees
- `run_parity.sh` — differential test runner (also exercises `--disk hdd`)
- `gen_bench.py` / `bench.sh` — Android-like benchmark image generator and
  timing script

## Limitations

- Input must be a raw ext4 image. Android sparse images must be converted
  first (e.g. with `simg2img`).
- uid/gid ownership is not restored (requires root); extended attributes are
  used for the metadata files but not written to the extracted tree.
- Special files are skipped unless `--specials mknod` is given.
- A corrupt external xattr block is skipped with a warning (the extraction
  itself still succeeds).

## License

MIT

Repository: <https://github.com/ELF-RC/ext4-extract>
