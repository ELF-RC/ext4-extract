//! Parallel tree extraction with byte-exact python-ext4 parity.
//!
//! Pipeline:
//!   1. sequential DFS walk in exactly the reference library's enumeration
//!      order (creates directories and symlinks, collects regular-file jobs)
//!   2. regular files are read with coalesced, disk-offset-ordered windows and
//!      written by a pool of workers
//!
//! The byte stream produced for every regular file is identical to
//! `File.open().read()` of the python library, including its quirks: holes and
//! uninitialized extents read as zeroes, block-map inodes read as zeroes,
//! inline data is read from the inode table, and a block truncated by the end
//! of the image shifts the rest of the stream (no zero padding).

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ext4::{
    self, DirEntry, Error, Inode, Result, Volume, EXT4_FT_BLKDEV, EXT4_FT_CHRDEV, EXT4_FT_DIR,
    EXT4_FT_FIFO, EXT4_FT_REG_FILE, EXT4_FT_SOCK, EXT4_FT_SYMLINK,
};

// ---------------------------------------------------------------------------
// tuning constants
// ---------------------------------------------------------------------------

/// Files at least this big stream through the big-file lane.
const BIG_MIN: u64 = 2 * 1024 * 1024;
/// Jobs taken from the sorted queue at once (read-coalescing lookahead).
const BATCH: usize = 8;
/// Two disk ranges closer than this are merged into one read window.
const COALESCE_GAP: u64 = 64 * 1024;
/// Upper bound of a single coalesced read window.
const WINDOW_MAX: u64 = 4 * 1024 * 1024;
/// Chunk size for streaming big files.
const BIG_CHUNK: u64 = 4 * 1024 * 1024;
/// Zero runs at least this long become holes in --sparse mode.
const SPARSE_MIN: usize = 4096;

// ---------------------------------------------------------------------------
// options & stats
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Specials {
    Skip,
    Mknod,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub threads: usize,
    pub sparse: bool,
    pub preserve_mode: bool,
    pub preserve_times: bool,
    pub specials: Specials,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            // extraction is IO-bound: oversubscribe the CPUs so that file
            // creation latency is hidden (4x CPUs, clamped to [4, 32])
            threads: std::thread::available_parallelism()
                .map(|n| (n.get() * 4).clamp(4, 32))
                .unwrap_or(8),
            // default behaviour matches the python reference extractor exactly:
            // files are created with default mode and current timestamps
            sparse: false,
            preserve_mode: false,
            preserve_times: false,
            specials: Specials::Skip,
        }
    }
}

#[derive(Default)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub specials: u64,
    pub unknown: u64,
    pub bytes: u64,
}

// ---------------------------------------------------------------------------
// file jobs
// ---------------------------------------------------------------------------

/// One contiguous run of initialized file data.
#[derive(Clone, Copy, Debug)]
struct Seg {
    file_off: u64,
    disk_off: u64,
    len: u64,
}

struct FileJob {
    out: PathBuf,
    /// i_size of the inode; the produced stream can be shorter when the image
    /// ends inside the file (python parity).
    size: u64,
    /// Initialized data runs in file order (empty for inline data / all-zero
    /// files).
    segs: Vec<Seg>,
    /// Inline-data payload materialised at walk time (rare).
    inline: Option<Vec<u8>>,
    mode: u16,
    mtime: (i64, u32),
    atime: (i64, u32),
}

struct DirJob {
    path: PathBuf,
    mode: u16,
    mtime: (i64, u32),
    atime: (i64, u32),
}

struct SymlinkJob {
    path: PathBuf,
    target: Vec<u8>,
    mtime: (i64, u32),
    atime: (i64, u32),
}

/// Build the initialized data runs of a file, in file order.
///
/// PARITY: block mapping follows `BlockIOBlocks.__getitem__` - the *first*
/// extent covering a block wins, uninitialized extents and holes produce
/// zeroes. Extents are processed in the reference library's BFS order so
/// overlapping extents (corrupt images) resolve identically.
fn build_segs(inode: &Inode, block_size: u32) -> Vec<Seg> {
    let bs = block_size as u64;
    let size = inode.size;
    if size == 0 {
        return Vec::new();
    }
    let file_blocks = size.div_ceil(bs);

    // carve per-extent block ranges, first extent wins on overlap
    let mut covered: Vec<(u64, u64)> = Vec::new(); // sorted, disjoint
    let mut slices: Vec<(u64, u64, u64)> = Vec::new(); // (file_block, blocks, disk_block)

    for e in &inode.extents {
        if e.uninit || e.len == 0 {
            continue;
        }
        let start = e.ee_block as u64;
        let end = (e.ee_block as u64 + e.len as u64).min(file_blocks);
        if start >= end {
            continue;
        }
        // subtract already-covered blocks
        let mut holes: Vec<(u64, u64)> = vec![(start, end)];
        for &(cs, ce) in &covered {
            if ce <= start || cs >= end {
                continue;
            }
            let mut next = Vec::with_capacity(holes.len() + 1);
            for (hs, he) in holes {
                if ce <= hs || cs >= he {
                    next.push((hs, he));
                    continue;
                }
                if hs < cs {
                    next.push((hs, cs));
                }
                if ce < he {
                    next.push((ce, he));
                }
            }
            holes = next;
        }
        for (hs, he) in holes {
            if hs < he {
                slices.push((hs, he - hs, e.ee_start + (hs - e.ee_block as u64)));
            }
        }
        // merge into covered
        let mut merged = Vec::with_capacity(covered.len() + 1);
        let mut placed = false;
        for &(cs, ce) in &covered {
            if ce < start {
                merged.push((cs, ce));
            } else if cs > end {
                if !placed {
                    merged.push((start, end));
                    placed = true;
                }
                merged.push((cs, ce));
            } else {
                // overlapping: expand
                let ns = start.min(cs);
                let ne = end.max(ce);
                merged.push((ns, ne));
                placed = true;
            }
        }
        if !placed {
            merged.push((start, end));
        }
        // re-normalize
        merged.sort_by_key(|m| m.0);
        let mut norm: Vec<(u64, u64)> = Vec::new();
        for (s, e2) in merged {
            match norm.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e2),
                _ => norm.push((s, e2)),
            }
        }
        covered = norm;
    }

    slices.sort_by_key(|s| s.0);

    // merge slices that are contiguous in both file and disk space
    let mut segs: Vec<Seg> = Vec::with_capacity(slices.len());
    for (fblk, blocks, dblk) in slices {
        let file_off = fblk * bs;
        let disk_off = dblk * bs;
        let mut len = blocks * bs;
        if file_off + len > size {
            len = size - file_off;
        }
        if let Some(last) = segs.last_mut() {
            if last.file_off + last.len == file_off && last.disk_off + last.len == disk_off {
                last.len += len;
                continue;
            }
        }
        segs.push(Seg {
            file_off,
            disk_off,
            len,
        });
    }
    segs
}

// ---------------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------------

pub fn extract(vol: &Arc<Volume>, out: &Path, opts: &Options) -> Result<Stats> {
    let mut stats = Stats::default();
    let root = vol.read_inode(2)?;

    let mut dirs: Vec<DirJob> = Vec::new();
    let mut symlinks: Vec<SymlinkJob> = Vec::new();
    let mut jobs: Vec<FileJob> = Vec::new();
    dirs.push(DirJob {
        path: out.to_path_buf(),
        mode: root.mode,
        mtime: (root.mtime, root.mtime_nsec),
        atime: (root.atime, root.atime_nsec),
    });
    walk(
        vol,
        opts,
        &root,
        out,
        &mut dirs,
        &mut symlinks,
        &mut jobs,
        &mut stats,
    )?;

    // duplicate output paths: the reference script opens with "wb" so the last
    // occurrence in DFS order wins - keep exactly that one.
    dedup_last(&mut jobs);

    create_dirs(opts, &dirs)?;
    create_symlinks(opts, &symlinks)?;
    extract_files(vol, opts, &jobs, &mut stats)?;
    Ok(stats)
}

fn create_dirs(opts: &Options, dirs: &[DirJob]) -> Result<()> {
    let threads = opts.threads.min(dirs.len().max(1)).max(1);
    let failed = AtomicBool::new(false);
    let first_err: Mutex<Option<Error>> = Mutex::new(None);
    let next = AtomicU64::new(0);

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                if failed.load(Ordering::SeqCst) {
                    return;
                }
                let i = next.fetch_add(1, Ordering::SeqCst) as usize;
                if i >= dirs.len() {
                    return;
                }
                let d = &dirs[i];
                let r = (|| -> Result<()> {
                    fs::create_dir_all(&d.path).map_err(Error::Io)?;
                    if opts.preserve_mode {
                        set_mode(&d.path, d.mode);
                    }
                    if opts.preserve_times {
                        set_path_times_raw(&d.path, d.atime, d.mtime);
                    }
                    Ok(())
                })();
                if let Err(e) = r {
                    let mut slot = first_err.lock().unwrap();
                    if slot.is_none() {
                        *slot = Some(e);
                    }
                    failed.store(true, Ordering::SeqCst);
                    return;
                }
            });
        }
    });

    let mut slot = first_err.lock().unwrap();
    match slot.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn create_symlinks(opts: &Options, symlinks: &[SymlinkJob]) -> Result<()> {
    if symlinks.is_empty() {
        return Ok(());
    }
    let threads = opts.threads.min(symlinks.len()).max(1);
    let failed = AtomicBool::new(false);
    let first_err: Mutex<Option<Error>> = Mutex::new(None);
    let next = AtomicU64::new(0);

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                if failed.load(Ordering::SeqCst) {
                    return;
                }
                let i = next.fetch_add(1, Ordering::SeqCst) as usize;
                if i >= symlinks.len() {
                    return;
                }
                let l = &symlinks[i];
                let r = (|| -> Result<()> {
                    symlink_bytes(&l.target, &l.path)?;
                    if opts.preserve_times {
                        set_symlink_times_raw(&l.path, l.atime, l.mtime);
                    }
                    Ok(())
                })();
                if let Err(e) = r {
                    let mut slot = first_err.lock().unwrap();
                    if slot.is_none() {
                        *slot = Some(e);
                    }
                    failed.store(true, Ordering::SeqCst);
                    return;
                }
            });
        }
    });

    let mut slot = first_err.lock().unwrap();
    match slot.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn dedup_last(jobs: &mut Vec<FileJob>) {
    let mut last: HashMap<PathBuf, usize> = HashMap::new();
    for (i, j) in jobs.iter().enumerate() {
        last.insert(j.out.clone(), i);
    }
    let mut keep = vec![false; jobs.len()];
    for i in last.values() {
        keep[*i] = true;
    }
    let mut idx = 0;
    jobs.retain(|_| {
        let k = keep[idx];
        idx += 1;
        k
    });
}

// ---------------------------------------------------------------------------
// walk
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn walk(
    vol: &Arc<Volume>,
    opts: &Options,
    dir: &Inode,
    path: &Path,
    dirs: &mut Vec<DirJob>,
    symlinks: &mut Vec<SymlinkJob>,
    jobs: &mut Vec<FileJob>,
    stats: &mut Stats,
) -> Result<()> {
    let data = vol.read_dir_data(dir)?;
    // PARITY: `Directory.__init__` builds a DXRoot for INDEX directories,
    // which errors when fewer than 40 bytes of directory data are readable.
    vol.check_htree_root(dir, &data)?;
    let entries: Vec<DirEntry> = ext4::parse_dir(vol, dir, &data)?;

    for ent in &entries {
        // PARITY: the reference enumerates "." and ".." too; extraction skips
        // them (they are not files).
        if ent.name == b"." || ent.name == b".." {
            continue;
        }
        let child_path = path.join(OsStr::from_bytes(&ent.name));
        let inode = vol.read_inode(ent.inode)?;

        match inode.file_type() {
            EXT4_FT_DIR => {
                stats.dirs += 1;
                dirs.push(DirJob {
                    path: child_path.clone(),
                    mode: inode.mode,
                    mtime: (inode.mtime, inode.mtime_nsec),
                    atime: (inode.atime, inode.atime_nsec),
                });
                walk(
                    vol,
                    opts,
                    &inode,
                    &child_path,
                    dirs,
                    symlinks,
                    jobs,
                    stats,
                )?;
            }
            EXT4_FT_REG_FILE => {
                let inline = if inode.is_inline() {
                    // PARITY: `Inode._open()` inline path reads i_size bytes
                    // from the inode table starting at i_block - unclamped, it
                    // can run past the end of the inode.
                    Some(vol.read_file_all(&inode)?)
                } else {
                    None
                };
                let segs = if inode.is_inline() {
                    Vec::new()
                } else {
                    build_segs(&inode, vol.block_size)
                };
                stats.files += 1;
                jobs.push(FileJob {
                    out: child_path,
                    size: inode.size,
                    segs,
                    inline,
                    mode: inode.mode,
                    mtime: (inode.mtime, inode.mtime_nsec),
                    atime: (inode.atime, inode.atime_nsec),
                });
            }
            EXT4_FT_SYMLINK => {
                // PARITY: `SymbolicLink.readlink()` bytes become the target.
                let target = vol.read_symlink(&inode)?;
                stats.symlinks += 1;
                symlinks.push(SymlinkJob {
                    path: child_path,
                    target,
                    mtime: (inode.mtime, inode.mtime_nsec),
                    atime: (inode.atime, inode.atime_nsec),
                });
            }
            EXT4_FT_FIFO | EXT4_FT_CHRDEV | EXT4_FT_BLKDEV | EXT4_FT_SOCK => {
                stats.specials += 1;
                handle_special(opts, &inode, &child_path);
            }
            _ => {
                stats.unknown += 1;
                eprintln!(
                    "warning: skipping inode {} with unknown file type (mode 0x{:04X})",
                    ent.inode, inode.mode
                );
            }
        }
    }
    Ok(())
}

fn handle_special(opts: &Options, inode: &Inode, path: &Path) {
    if opts.specials == Specials::Skip {
        eprintln!(
            "warning: skipping special file {} (use --specials mknod to create it)",
            path.display()
        );
        return;
    }
    let ft = inode.file_type();
    let mode = libc::mode_t::from(inode.mode);
    let c = match CString::new(path.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => {
            eprintln!("warning: invalid path for mknod: {}", path.display());
            return;
        }
    };
    let r = unsafe {
        match ft {
            EXT4_FT_FIFO => libc::mknod(c.as_ptr(), mode | libc::S_IFIFO, 0),
            EXT4_FT_CHRDEV | EXT4_FT_BLKDEV => {
                // ext4 stores the device number in i_block[0..4] as
                // new_encode_dev: minor = dev & 0xff | (dev >> 12 & 0xfff00),
                // major = dev >> 8 & 0xfff
                let dev = u32::from_le_bytes([
                    inode.i_block[0],
                    inode.i_block[1],
                    inode.i_block[2],
                    inode.i_block[3],
                ]);
                let major = (dev >> 8) & 0xfff;
                let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
                let rdev = ((major & 0xfff) << 8) | (minor & 0xff) | ((minor & 0xfff00) << 12);
                let kind = if ft == EXT4_FT_CHRDEV {
                    libc::S_IFCHR
                } else {
                    libc::S_IFBLK
                };
                libc::mknod(c.as_ptr(), mode | kind, rdev as libc::dev_t)
            }
            _ => {
                eprintln!("warning: cannot create socket node {}", path.display());
                0
            }
        }
    };
    if r != 0 {
        eprintln!(
            "warning: mknod {} failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
}

// ---------------------------------------------------------------------------
// parallel file extraction
// ---------------------------------------------------------------------------

fn extract_files(
    vol: &Arc<Volume>,
    opts: &Options,
    jobs: &[FileJob],
    stats: &mut Stats,
) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }

    let mut small: Vec<&FileJob> = Vec::new();
    let mut big: Vec<&FileJob> = Vec::new();
    for j in jobs {
        if j.size >= BIG_MIN && j.inline.is_none() {
            big.push(j);
        } else {
            small.push(j);
        }
    }

    // disk-offset order -> sequential-ish reads on both HDD and SSD
    let disk_key = |j: &FileJob| -> u64 { j.segs.first().map(|s| s.disk_off).unwrap_or(u64::MAX) };
    small.sort_by_key(|j| disk_key(j));
    big.sort_by_key(|j| disk_key(j));

    let threads = opts.threads.max(1);
    let failed = AtomicBool::new(false);
    let first_err: Mutex<Option<Error>> = Mutex::new(None);
    let small_next = AtomicU64::new(0);
    let big_next = AtomicU64::new(0);
    let bytes = AtomicU64::new(0);

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut w = Worker::new(opts);
                // small-file lane
                loop {
                    if failed.load(Ordering::SeqCst) {
                        return;
                    }
                    let start = small_next.fetch_add(BATCH as u64, Ordering::SeqCst) as usize;
                    if start >= small.len() {
                        break;
                    }
                    let end = (start + BATCH).min(small.len());
                    if let Err(e) = w.process_batch(vol, &small[start..end], &bytes) {
                        let mut slot = first_err.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                        failed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                // big-file lane
                loop {
                    if failed.load(Ordering::SeqCst) {
                        return;
                    }
                    let i = big_next.fetch_add(1, Ordering::SeqCst) as usize;
                    if i >= big.len() {
                        break;
                    }
                    if let Err(e) = w.process_big(vol, big[i], &bytes) {
                        let mut slot = first_err.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                        failed.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            });
        }
    });

    stats.bytes = bytes.load(Ordering::SeqCst);
    let mut slot = first_err.lock().unwrap();
    match slot.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// worker: windows + stream writer
// ---------------------------------------------------------------------------

/// A read window: a contiguous disk range read in one go.
struct Window {
    disk_off: u64,
    buf: Vec<u8>,
}

struct Worker {
    opts: Options,
    zero: Vec<u8>,
    windows: Vec<Window>,
    scratch: Vec<u8>,
}

impl Worker {
    fn new(opts: &Options) -> Self {
        Worker {
            opts: opts.clone(),
            zero: vec![0u8; 1024 * 1024],
            windows: Vec::new(),
            scratch: Vec::with_capacity(BIG_CHUNK as usize),
        }
    }

    /// Read one disk range into `self.scratch` (looping pread, short at EOF).
    fn read_into(&mut self, vol: &Volume, disk_off: u64, len: u64) -> Result<()> {
        self.scratch.clear();
        let mut at = vol.offset + disk_off;
        let mut want = len;
        while want > 0 {
            let chunk = want.min(65536) as usize;
            let start = self.scratch.len();
            self.scratch.resize(start + chunk, 0);
            let n = vol.file.read_at(&mut self.scratch[start..], at)?;
            self.scratch.truncate(start + n);
            if n == 0 {
                break;
            }
            at += n as u64;
            want -= n as u64;
        }
        Ok(())
    }

    /// Coalesced-window batch processing for the small-file lane.
    fn process_batch(
        &mut self,
        vol: &Arc<Volume>,
        batch: &[&FileJob],
        bytes: &AtomicU64,
    ) -> Result<()> {
        // gather data runs, ordered by disk position
        let mut runs: Vec<(u64, u64, usize, usize)> = Vec::new(); // (disk, len, job, seg)
        for (ji, job) in batch.iter().enumerate() {
            for (si, seg) in job.segs.iter().enumerate() {
                runs.push((seg.disk_off, seg.len, ji, si));
            }
        }
        runs.sort_unstable_by_key(|r| r.0);

        // group runs into windows (contiguous slices of the sorted run list)
        self.windows.clear();
        let mut win_of_run: Vec<usize> = vec![usize::MAX; runs.len()];
        let mut cur_end: u64 = 0;
        for (ri, &(disk, len, _, _)) in runs.iter().enumerate() {
            let last = self.windows.last();
            let fits = match last {
                None => false,
                Some(w) => {
                    disk >= w.disk_off
                        && disk - cur_end <= COALESCE_GAP
                        && disk + len - w.disk_off <= WINDOW_MAX
                }
            };
            if !fits {
                self.windows.push(Window {
                    disk_off: disk,
                    buf: Vec::new(),
                });
                cur_end = disk + len;
            } else {
                cur_end = cur_end.max(disk + len);
            }
            win_of_run[ri] = self.windows.len() - 1;
        }

        // read the windows
        {
            let mut win_ranges: Vec<(u64, u64)> = vec![(0, 0); self.windows.len()];
            for (ri, &(disk, len, _, _)) in runs.iter().enumerate() {
                let w = &mut win_ranges[win_of_run[ri]];
                if w.1 == 0 {
                    *w = (disk, disk + len);
                } else {
                    w.1 = w.1.max(disk + len);
                }
            }
            for (wi, (start, end)) in win_ranges.into_iter().enumerate() {
                let len = end.saturating_sub(start);
                self.read_into(vol, start, len)?;
                self.windows[wi].disk_off = start;
                self.windows[wi].buf = std::mem::take(&mut self.scratch);
            }
        }

        // contribution of each run: the bytes that were actually readable
        // (short reads at image EOF contribute less and shift the stream)
        let mut contrib: Vec<&[u8]> = Vec::with_capacity(runs.len());
        for (ri, &(disk, len, _, _)) in runs.iter().enumerate() {
            let w = &self.windows[win_of_run[ri]];
            let off = (disk - w.disk_off) as usize;
            let avail = if off >= w.buf.len() {
                0
            } else {
                (len as usize).min(w.buf.len() - off)
            };
            contrib.push(&w.buf[off..off + avail]);
        }
        // map (job, seg) -> run index
        let mut run_index: HashMap<(usize, usize), usize> = HashMap::new();
        for (ri, &(_, _, ji, si)) in runs.iter().enumerate() {
            run_index.insert((ji, si), ri);
        }

        // write the files
        for (ji, job) in batch.iter().enumerate() {
            let mut out = StreamWriter::create(job, &self.opts)?;
            if let Some(data) = &job.inline {
                out.write_contrib(data);
            } else {
                let mut pos: u64 = 0;
                for (si, seg) in job.segs.iter().enumerate() {
                    if seg.file_off > pos {
                        out.add_zeros(seg.file_off - pos, &self.zero);
                        pos = seg.file_off;
                    }
                    let ri = run_index[&(ji, si)];
                    out.write_contrib(contrib[ri]);
                    // PARITY: zero regions always contribute their nominal
                    // length, data runs contribute whatever was readable
                    // (short reads shift the stream exactly like python's
                    // `b"".join` over truncated blocks).
                    pos += seg.len;
                }
                if job.size > pos {
                    out.add_zeros(job.size - pos, &self.zero);
                }
            }
            out.finish()?;
            bytes.fetch_add(out.stream_len(), Ordering::SeqCst);
        }
        Ok(())
    }

    /// Streaming processing for the big-file lane.
    fn process_big(&mut self, vol: &Arc<Volume>, job: &FileJob, bytes: &AtomicU64) -> Result<()> {
        let mut out = StreamWriter::create(job, &self.opts)?;
        let mut pos: u64 = 0;
        for seg in &job.segs {
            if seg.file_off > pos {
                out.add_zeros(seg.file_off - pos, &self.zero);
                pos = seg.file_off;
            }
            let mut disk = seg.disk_off;
            let mut remaining = seg.len;
            while remaining > 0 {
                let want = remaining.min(BIG_CHUNK);
                self.read_into(vol, disk, want)?;
                let data = std::mem::take(&mut self.scratch);
                out.write_contrib(&data);
                let got = data.len() as u64;
                self.scratch = data;
                if got < want {
                    // image EOF: the rest of this run contributes nothing and
                    // the remaining stream shifts up (python parity)
                    break;
                }
                disk += want;
                remaining -= want;
            }
            // nominal file position advances by the full run length
            pos += seg.len;
        }
        if job.size > pos {
            out.add_zeros(job.size - pos, &self.zero);
        }
        out.finish()?;
        bytes.fetch_add(out.stream_len(), Ordering::SeqCst);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// stream writer
// ---------------------------------------------------------------------------

/// Writes the python-compatible byte stream of one file.
///
/// `stream_pos` is the position inside the produced stream (== output file
/// offset for normal images). In `--sparse` mode long zero runs become holes
/// and the file length is fixed up in `finish()`.
struct StreamWriter {
    file: File,
    job: FileJobRef,
    opts: Options,
    stream_pos: u64,
}

#[derive(Clone, Copy)]
struct FileJobRef {
    mode: u16,
    mtime: (i64, u32),
    atime: (i64, u32),
}

impl StreamWriter {
    fn create(job: &FileJob, opts: &Options) -> Result<StreamWriter> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&job.out)
            .map_err(Error::Io)?;
        Ok(StreamWriter {
            file,
            job: FileJobRef {
                mode: job.mode,
                mtime: job.mtime,
                atime: job.atime,
            },
            opts: opts.clone(),
            stream_pos: 0,
        })
    }

    fn stream_len(&self) -> u64 {
        self.stream_pos
    }

    /// Append one contribution of file data (may contain zero runs).
    fn write_contrib(&mut self, data: &[u8]) {
        let base = self.stream_pos;
        if self.opts.sparse {
            // scan for long zero runs and turn them into holes
            let mut i = 0usize;
            while i < data.len() {
                let z = zero_run(&data[i..]);
                if z >= SPARSE_MIN {
                    i += z; // hole: nothing to write
                    continue;
                }
                // write the run of data up to the next long zero run
                let seg_start = i;
                i += z;
                loop {
                    while i < data.len() && data[i] != 0 {
                        i += 1;
                    }
                    if i >= data.len() {
                        break;
                    }
                    let z2 = zero_run(&data[i..]);
                    if z2 >= SPARSE_MIN {
                        break;
                    }
                    i += z2;
                }
                let _ = write_all_at(&self.file, &data[seg_start..i], base + seg_start as u64);
            }
        } else {
            let _ = write_all_at(&self.file, data, base);
        }
        self.stream_pos += data.len() as u64;
    }

    /// Append a zero region (hole in the source file / uninitialized extent).
    fn add_zeros(&mut self, n: u64, zero: &[u8]) {
        if !self.opts.sparse {
            let mut at = self.stream_pos;
            let mut left = n;
            while left > 0 {
                let take = left.min(zero.len() as u64) as usize;
                if write_all_at(&self.file, &zero[..take], at).is_err() {
                    break;
                }
                at += take as u64;
                left -= take as u64;
            }
        }
        self.stream_pos += n;
    }

    fn finish(&mut self) -> Result<()> {
        if self.opts.sparse {
            self.file.set_len(self.stream_pos).map_err(Error::Io)?;
        }
        if self.opts.preserve_mode {
            let _ = self
                .file
                .set_permissions(fs::Permissions::from_mode(u32::from(self.job.mode) & 0o7777));
        }
        if self.opts.preserve_times {
            let mut times = fs::FileTimes::new();
            if let Some(t) = sys_time(self.job.atime.0, self.job.atime.1) {
                times = times.set_accessed(t);
            }
            if let Some(t) = sys_time(self.job.mtime.0, self.job.mtime.1) {
                times = times.set_modified(t);
            }
            let _ = self.file.set_times(times);
        }
        Ok(())
    }
}

fn zero_run(data: &[u8]) -> usize {
    let mut n = 0;
    for &b in data {
        if b != 0 {
            break;
        }
        n += 1;
    }
    n
}

fn write_all_at(file: &File, mut data: &[u8], mut off: u64) -> std::io::Result<()> {
    while !data.is_empty() {
        let n = file.write_at(data, off)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write output file",
            ));
        }
        off += n as u64;
        data = &data[n..];
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// metadata helpers
// ---------------------------------------------------------------------------

fn set_mode(path: &Path, mode: u16) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(u32::from(mode) & 0o7777));
}

fn sys_time(secs: i64, nsec: u32) -> Option<SystemTime> {
    let nsec = u32::from(nsec).min(999_999_999);
    if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(secs as u64, nsec))
    } else {
        let abs = (-secs) as u64;
        if nsec == 0 {
            UNIX_EPOCH.checked_sub(Duration::new(abs, 0))
        } else {
            let t = UNIX_EPOCH.checked_sub(Duration::new(abs + 1, 0))?;
            t.checked_add(Duration::new(0, nsec))
        }
    }
}

fn set_path_times_raw(path: &Path, atime: (i64, u32), mtime: (i64, u32)) {
    let _ = utimensat(
        path,
        sys_time(atime.0, atime.1),
        sys_time(mtime.0, mtime.1),
        0,
    );
}

fn set_symlink_times_raw(path: &Path, atime: (i64, u32), mtime: (i64, u32)) {
    let _ = utimensat(
        path,
        sys_time(atime.0, atime.1),
        sys_time(mtime.0, mtime.1),
        libc::AT_SYMLINK_NOFOLLOW,
    );
}

fn utimensat(
    path: &Path,
    atime: Option<SystemTime>,
    mtime: Option<SystemTime>,
    flags: libc::c_int,
) -> std::io::Result<()> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))?;
    fn ts(t: Option<SystemTime>) -> libc::timespec {
        match t {
            None => libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
            Some(t) => {
                let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
                libc::timespec {
                    tv_sec: d.as_secs() as libc::time_t,
                    tv_nsec: d.subsec_nanos() as libc::c_long,
                }
            }
        }
    }
    let times = [ts(atime), ts(mtime)];
    let r = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), flags) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn symlink_bytes(target: &[u8], path: &Path) -> Result<()> {
    std::os::unix::fs::symlink(OsStr::from_bytes(target), path).map_err(Error::Io)
}
