#!/usr/bin/env python3
"""Compare two extracted trees byte-for-byte (exact file sets + contents).

Usage: compare_trees.py <A> <B> [--meta]

Exit code 0 when the trees are identical:
  * same directory set
  * same regular-file set with identical bytes
  * same symlink set with identical (byte) link targets
  * with --meta: identical permission bits and mtimes

Special nodes (fifo/chr/blk/sock) must be absent in both trees.
"""
import hashlib
import os
import stat
import sys


def collect(root: str):
    root_b = root.encode() if isinstance(root, str) else root
    dirs, files, links, specials = {}, {}, {}, {}
    stack = [b""]
    while stack:
        rel = stack.pop()
        d = os.path.join(root_b, rel) if rel else root_b
        with os.scandir(d) as it:
            for e in it:
                name = e.name if isinstance(e.name, bytes) else os.fsencode(e.name)
                relpath = os.path.join(rel, name) if rel else name
                st = e.stat(follow_symlinks=False)
                if stat.S_ISDIR(st.st_mode):
                    dirs[relpath] = (stat.S_IMODE(st.st_mode), st.st_mtime_ns)
                    stack.append(relpath)
                elif stat.S_ISREG(st.st_mode):
                    h = hashlib.sha256()
                    with open(os.path.join(root_b, relpath), "rb") as f:
                        for chunk in iter(lambda: f.read(1 << 20), b""):
                            h.update(chunk)
                    files[relpath] = (
                        h.hexdigest(),
                        st.st_size,
                        stat.S_IMODE(st.st_mode),
                        st.st_mtime_ns,
                    )
                elif stat.S_ISLNK(st.st_mode):
                    target = os.readlink(
                        os.path.join(root_b, relpath),
                        dir_fd=None,
                    )
                    if isinstance(target, str):
                        target = os.fsencode(target)
                    links[relpath] = target
                else:
                    specials[relpath] = st.st_mode
    return dirs, files, links, specials


def main():
    args = sys.argv[1:]
    meta = "--meta" in args
    args = [a for a in args if a != "--meta"]
    if len(args) != 2:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    a_dir, a_files, a_links, a_spec = collect(args[0])
    b_dir, b_files, b_links, b_spec = collect(args[1])

    ok = True

    def check(label, a, b, formatter=repr):
        nonlocal ok
        only_a = set(a) - set(b)
        only_b = set(b) - set(a)
        if only_a:
            ok = False
            print(f"[{label}] only in A ({len(only_a)}):")
            for k in sorted(only_a)[:20]:
                print(f"    {k!r}")
        if only_b:
            ok = False
            print(f"[{label}] only in B ({len(only_b)}):")
            for k in sorted(only_b)[:20]:
                print(f"    {k!r}")
        diff = [k for k in set(a) & set(b) if a[k] != b[k]]
        if diff:
            ok = False
            print(f"[{label}] differs ({len(diff)}):")
            for k in sorted(diff)[:20]:
                print(f"    {k!r}: A={formatter(a[k])} B={formatter(b[k])}")

    if meta:
        check("dirs", a_dir, b_dir)
        check("files", a_files, b_files)
    else:
        check(
            "dirs",
            {k: () for k in a_dir},
            {k: () for k in b_dir},
        )
        check(
            "files",
            {k: (v[0], v[1]) for k, v in a_files.items()},
            {k: (v[0], v[1]) for k, v in b_files.items()},
        )
    check("symlinks", a_links, b_links)
    check("specials", a_spec, b_spec)

    total = len(a_files) + len(a_links) + len(a_dir)
    if ok:
        print(f"TREES IDENTICAL ({total} entries compared)")
        sys.exit(0)
    print("TREES DIFFER")
    sys.exit(1)


if __name__ == "__main__":
    main()
