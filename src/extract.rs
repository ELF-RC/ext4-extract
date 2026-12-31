//! Parallel tree extraction with byte-exact python-ext4 parity.
//!
//! Pipeline:
//!   1. sequential DFS walk in exactly the reference library's enumeration
//!      order (creates directories and symlinks, collects regular-file jobs)
//!   2. regular files are streamed by a pool of workers; the small-file lane
//!      reads disk-offset-ordered, coalesced windows, the big-file lane
//!      streams 4 MiB chunks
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

/// Per-disk-kind IO tuning. SATA HDDs need strictly sequential image reads
/// (one head - concurrent readers cause seek thrashing) and large coalescing
/// windows; SATA SSDs profit from many concurrent readers and need less
/// aggressive gap merging.
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    /// Two disk ranges closer than this are merged into one read window.
    coalesce_gap: u64,
    /// Upper bound of a single coalesced read window.
    window_max: u64,
    /// Chunk size for streaming big files.
    big_chunk: u64,
    /// Jobs taken from the sorted queue at once.
    batch: usize,
}

pub const HDD_TUNING: Tuning = Tuning {
    coalesce_gap: 256 * 1024,
    window_max: 8 * 1024 * 1024,
    big_chunk: 8 * 1024 * 1024,
    batch: 8,
};

pub const SSD_TUNING: Tuning = Tuning {
    coalesce_gap: 64 * 1024,
    window_max: 4 * 1024 * 1024,
    big_chunk: 4 * 1024 * 1024,
    batch: 8,
};

/// Files at least this big stream through the big-file lane.
const BIG_MIN: u64 = 2 * 1024 * 1024;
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

/// IO profile selection (`--disk`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiskProfile {
    /// rotational disk (SATA HDD): sequential reads, one reader.
    Hdd,
    /// non-rotational (SATA SSD / NVMe): concurrent readers. Default.
    Ssd,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub threads: usize,
    pub sparse: bool,
    pub preserve_mode: bool,
    pub preserve_times: bool,
    pub specials: Specials,
    pub disk: DiskProfile,
    /// Generate an Android fs_config file in A.R.T's exact format.
    pub fsconfig: Option<PathBuf>,
    /// Generate an Android file_contexts file in A.R.T's exact format.
    pub contexts: Option<PathBuf>,
    /// Partition name prefix derived from the image file name (A.R.T's
    /// __file_name algorithm) - used in fs_config / file_contexts paths.
    pub partition_name: Vec<u8>,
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
            // no reliable portable way to tell HDD from SSD on multi-disk
            // setups (the output directory may live on any device), so the
            // safe fast default is the SSD profile; --disk hdd opts in to
            // the single-reader sequential pipeline.
            disk: DiskProfile::Ssd,
            fsconfig: None,
            contexts: None,
            partition_name: Vec::new(),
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

/// What kind of node a config entry describes (A.R.T emits fs_config lines
/// for exactly these three kinds).
#[derive(Clone, Debug)]
enum EntryKind {
    Dir,
    File,
    Symlink(Vec<u8>),
}

/// One collected tree entry for fs_config / file_contexts generation.
struct ConfigEntry {
    /// Path components (raw name bytes, verbatim).
    components: Vec<Vec<u8>>,
    /// Low 16 bits of i_uid / i_gid - A.R.T uses exactly these.
    uid: u32,
    gid: u32,
    /// Raw i_mode (permission bits are mode & 0o7777).
    mode: u16,
    kind: EntryKind,
    /// security.capability rendered like A.R.T ("0x..."), if present.
    caps: Option<String>,
    /// security.selinux value bytes, if present.
    selinux: Option<Vec<u8>>,
}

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
    let hdd = opts.disk == DiskProfile::Hdd;
    let tuning = if hdd { HDD_TUNING } else { SSD_TUNING };

    // PARITY: hint the kernel that the image is read front to back
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::io::AsRawFd;
        libc::posix_fadvise(vol.file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL);
    }

    // phase 1: sequential DFS walk in exactly the reference library's
    // enumeration order. Pure image reads - no output IO happens here.
    let want_cfg = opts.fsconfig.is_some() || opts.contexts.is_some();
    let mut dirs: Vec<DirJob> = Vec::new();
    let mut symlinks: Vec<SymlinkJob> = Vec::new();
    let mut jobs: Vec<FileJob> = Vec::new();
    let mut cfgs: Vec<ConfigEntry> = Vec::new();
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
        want_cfg,
        &mut cfgs,
    )?;

    // duplicate output paths: the reference script opens with "wb" so the last
    // occurrence in DFS order wins - keep exactly that one.
    dedup_last(&mut jobs);

    // phase 2: create directories and symlinks (parallel, latency-bound)
    create_dirs(opts, &dirs)?;
    create_symlinks(opts, &symlinks)?;

    // phase 3: extract regular files (parallel, IO-bound)
    extract_files(vol, opts, &jobs, &mut stats, hdd, tuning)?;

    // phase 4: Android fs_config / file_contexts (A.R.T exact format);
    // only generated when explicitly requested
    if let Some(path) = &opts.fsconfig {
        let content = fsconfig_content(&opts.partition_name, &cfgs);
        write_config_file(path, &content)?;
    }
    if let Some(path) = &opts.contexts {
        let content = contexts_content(&opts.partition_name, &cfgs);
        write_config_file(path, &content)?;
    }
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
    want_cfg: bool,
    cfgs: &mut Vec<ConfigEntry>,
) -> Result<()> {
    walk_inner(vol, opts, dir, path, &mut Vec::new(), dirs, symlinks, jobs, stats, want_cfg, cfgs)
}

#[allow(clippy::too_many_arguments)]
fn walk_inner(
    vol: &Arc<Volume>,
    opts: &Options,
    dir: &Inode,
    path: &Path,
    components: &mut Vec<Vec<u8>>,
    dirs: &mut Vec<DirJob>,
    symlinks: &mut Vec<SymlinkJob>,
    jobs: &mut Vec<FileJob>,
    stats: &mut Stats,
    want_cfg: bool,
    cfgs: &mut Vec<ConfigEntry>,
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
        components.push(ent.name.clone());

        match inode.file_type() {
            EXT4_FT_DIR => {
                if want_cfg {
                    collect_config_entry(vol, &inode, components, EntryKind::Dir, cfgs);
                }
                stats.dirs += 1;
                dirs.push(DirJob {
                    path: child_path.clone(),
                    mode: inode.mode,
                    mtime: (inode.mtime, inode.mtime_nsec),
                    atime: (inode.atime, inode.atime_nsec),
                });
                walk_inner(
                    vol,
                    opts,
                    &inode,
                    &child_path,
                    components,
                    dirs,
                    symlinks,
                    jobs,
                    stats,
                    want_cfg,
                    cfgs,
                )?;
            }
            EXT4_FT_REG_FILE => {
                if want_cfg {
                    collect_config_entry(vol, &inode, components, EntryKind::File, cfgs);
                }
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
                if want_cfg {
                    collect_config_entry(
                        vol,
                        &inode,
                        components,
                        EntryKind::Symlink(target.clone()),
                        cfgs,
                    );
                }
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
        components.pop();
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
    hdd: bool,
    tuning: Tuning,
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
    let bytes = AtomicU64::new(0);

    if hdd {
        // HDD profile: ONE reader thread does all image IO strictly in disk
        // order (a SATA HDD has a single head - concurrent readers in
        // different offset ranges cause seek thrashing); writes are handed to
        // a pool of writer threads through a bounded queue, so a fast output
        // disk is still saturated.
        extract_files_hdd(
            vol, opts, &small, &big, tuning, &failed, &first_err, &bytes,
        )?;
    } else {
        // SSD profile: every worker reads and writes; deep queues are fine on
        // flash storage and saturate the device best.
        let small_next = AtomicU64::new(0);
        let big_next = AtomicU64::new(0);

        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let mut w = Worker::new(opts, tuning);
                    // small-file lane
                    loop {
                        if failed.load(Ordering::SeqCst) {
                            return;
                        }
                        let start = small_next.fetch_add(tuning.batch as u64, Ordering::SeqCst) as usize;
                        if start >= small.len() {
                            break;
                        }
                        let end = (start + tuning.batch).min(small.len());
                        if let Err(e) = w.process_batch_files(vol, &small[start..end], &bytes) {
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
    }

    stats.bytes = bytes.load(Ordering::SeqCst);
    let mut slot = first_err.lock().unwrap();
    match slot.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// HDD pipeline: single sequential reader + parallel writers.
#[allow(clippy::too_many_arguments)]
fn extract_files_hdd(
    vol: &Arc<Volume>,
    opts: &Options,
    small: &[&FileJob],
    big: &[&FileJob],
    tuning: Tuning,
    failed: &AtomicBool,
    first_err: &Mutex<Option<Error>>,
    bytes: &AtomicU64,
) -> Result<()> {
    use std::sync::mpsc;

    let threads = opts.threads.max(1);
    // bounded queue -> backpressure keeps memory in check (payloads <= BIG_MIN)
    let (tx, rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(16);
    let rx = Mutex::new(rx);
    let small_idx: Vec<usize> = (0..small.len()).collect();

    std::thread::scope(|s| {
        // reader: strictly sequential image IO
        {
            let tx = tx.clone();
            s.spawn(move || {
                let mut w = Worker::new(opts, tuning);
                let mut batch_no = 0usize;
                'outer: loop {
                    let start = batch_no * tuning.batch;
                    if start >= small.len() || failed.load(Ordering::SeqCst) {
                        break;
                    }
                    let end = (start + tuning.batch).min(small.len());
                    batch_no += 1;
                    match w.process_batch_collect(vol, &small[start..end], &small_idx[start..end]) {
                        Ok(payloads) => {
                            for (ji, data) in payloads {
                                if tx.send((ji, data)).is_err() {
                                    break 'outer; // writers are gone
                                }
                            }
                        }
                        Err(e) => {
                            let mut slot = first_err.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                            failed.store(true, Ordering::SeqCst);
                            break 'outer;
                        }
                    }
                }
                // big files: sequential read+write right here (few and large)
                for job in big.iter() {
                    if failed.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Err(e) = w.process_big(vol, job, bytes) {
                        let mut slot = first_err.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                        failed.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            });
        }
        drop(tx);

        // writers
        for _ in 0..threads {
            s.spawn(|| loop {
                if failed.load(Ordering::SeqCst) {
                    return;
                }
                let item = {
                    let guard = rx.lock().unwrap();
                    guard.recv()
                };
                match item {
                    Ok((ji, data)) => {
                        let job = small[ji];
                        if let Err(e) = write_output_data(job, opts, &data, bytes) {
                            let mut slot = first_err.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                            failed.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                    Err(_) => return,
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

// ---------------------------------------------------------------------------
// worker: windows + stream writer
// ---------------------------------------------------------------------------

/// A read window: a contiguous disk range read in one go.
struct Window {
    disk_off: u64,
    buf: Vec<u8>,
}

/// Where an assembled file stream goes: straight to the output file (SSD path)
/// or into a buffer that a writer thread will persist (HDD path).
enum JobSink<'a> {
    File(StreamWriter),
    Buf(&'a mut Vec<u8>),
}

impl JobSink<'_> {
    fn write_contrib(&mut self, data: &[u8]) {
        match self {
            JobSink::File(w) => w.write_contrib(data),
            JobSink::Buf(v) => v.extend_from_slice(data),
        }
    }

    fn add_zeros(&mut self, mut n: u64, zero: &[u8]) {
        match self {
            JobSink::File(w) => w.add_zeros(n, zero),
            JobSink::Buf(v) => {
                while n > 0 {
                    let take = (n as usize).min(zero.len());
                    v.extend_from_slice(&zero[..take]);
                    n -= take as u64;
                }
            }
        }
    }
}

struct Worker {
    opts: Options,
    tuning: Tuning,
    zero: Vec<u8>,
    windows: Vec<Window>,
    scratch: Vec<u8>,
}

impl Worker {
    fn new(opts: &Options, tuning: Tuning) -> Self {
        Worker {
            opts: opts.clone(),
            tuning,
            zero: vec![0u8; 1024 * 1024],
            windows: Vec::new(),
            scratch: Vec::with_capacity(tuning.big_chunk as usize),
        }
    }

    /// Read one disk range (volume-relative) into `self.scratch`
    /// (looping pread, short at image EOF).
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

    /// Coalesced-window batch processing, writing files directly (SSD path).
    fn process_batch_files(
        &mut self,
        vol: &Arc<Volume>,
        batch: &[&FileJob],
        bytes: &AtomicU64,
    ) -> Result<()> {
        self.process_batch_impl(vol, batch, None, bytes)
    }

    /// Coalesced-window batch processing, collecting streams into buffers
    /// (HDD path). Returns (global job index, data) pairs.
    fn process_batch_collect(
        &mut self,
        vol: &Arc<Volume>,
        batch: &[&FileJob],
        idx: &[usize],
    ) -> Result<Vec<(usize, Vec<u8>)>> {
        let mut out = Vec::with_capacity(batch.len());
        let mut bufs: Vec<Vec<u8>> = (0..batch.len()).map(|_| Vec::new()).collect();
        {
            let mut sinks: Vec<JobSink> = bufs.iter_mut().map(JobSink::Buf).collect();
            self.assemble_batch(vol, batch, &mut sinks)?;
        }
        for (k, b) in bufs.into_iter().enumerate() {
            out.push((idx[k], b));
        }
        Ok(out)
    }

    fn process_batch_impl(
        &mut self,
        vol: &Arc<Volume>,
        batch: &[&FileJob],
        _unused: Option<()>,
        bytes: &AtomicU64,
    ) -> Result<()> {
        let mut sinks: Vec<JobSink> = Vec::with_capacity(batch.len());
        for job in batch {
            sinks.push(JobSink::File(StreamWriter::create(job, &self.opts)?));
        }
        let lens = self.assemble_batch(vol, batch, &mut sinks)?;
        // finish every file sink: applies --sparse set_len, permission bits
        // and timestamps (dropping the writer without finish() would skip all
        // of that - sparse output would be truncated)
        for sink in sinks {
            if let JobSink::File(mut w) = sink {
                w.finish()?;
            }
        }
        for len in lens {
            bytes.fetch_add(len, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Core of the small-file lane: read the batch's data with coalesced
    /// windows and assemble each job's byte stream into its sink.
    /// Returns the stream length of every job.
    fn assemble_batch(
        &mut self,
        vol: &Arc<Volume>,
        batch: &[&FileJob],
        sinks: &mut [JobSink],
    ) -> Result<Vec<u64>> {
        // gather data runs, ordered by disk position
        let mut runs: Vec<(u64, u64, usize, usize)> = Vec::new(); // (disk, len, job, seg)
        for (ji, job) in batch.iter().enumerate() {
            for (si, seg) in job.segs.iter().enumerate() {
                runs.push((seg.disk_off, seg.len, ji, si));
            }
        }
        runs.sort_unstable_by_key(|r| r.0);

        // group runs into windows (contiguous slices of the sorted run list);
        // window buffers are reused across batches to avoid reallocation
        let mut nwin = 0usize;
        let mut win_start: Vec<u64> = Vec::new();
        let mut win_end: Vec<u64> = Vec::new();
        let mut win_of_run: Vec<usize> = vec![usize::MAX; runs.len()];
        for (ri, &(disk, len, _, _)) in runs.iter().enumerate() {
            let fits = match nwin {
                0 => false,
                _ => {
                    let start = win_start[nwin - 1];
                    let end = win_end[nwin - 1];
                    disk >= start
                        && disk - end <= self.tuning.coalesce_gap
                        && disk + len - start <= self.tuning.window_max
                }
            };
            if !fits {
                win_start.push(disk);
                win_end.push(disk + len);
                nwin += 1;
            } else {
                win_end[nwin - 1] = win_end[nwin - 1].max(disk + len);
            }
            win_of_run[ri] = nwin - 1;
        }

        // read the windows, reusing stored buffers
        for wi in 0..nwin {
            let start = win_start[wi];
            let len = win_end[wi] - start;
            self.read_into(vol, start, len)?;
            if wi >= self.windows.len() {
                self.windows.push(Window {
                    disk_off: 0,
                    buf: Vec::new(),
                });
            }
            self.windows[wi].disk_off = start;
            std::mem::swap(&mut self.windows[wi].buf, &mut self.scratch);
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

        // assemble the streams
        let mut lens = Vec::with_capacity(batch.len());
        for (ji, job) in batch.iter().enumerate() {
            let sink = &mut sinks[ji];
            if let Some(data) = &job.inline {
                sink.write_contrib(data);
            } else {
                let mut pos: u64 = 0;
                for (si, seg) in job.segs.iter().enumerate() {
                    if seg.file_off > pos {
                        sink.add_zeros(seg.file_off - pos, &self.zero);
                        pos = seg.file_off;
                    }
                    let ri = run_index[&(ji, si)];
                    sink.write_contrib(contrib[ri]);
                    // PARITY: zero regions always contribute their nominal
                    // length, data runs contribute whatever was readable
                    // (short reads shift the stream exactly like python's
                    // `b"".join` over truncated blocks).
                    pos += seg.len;
                }
                if job.size > pos {
                    sink.add_zeros(job.size - pos, &self.zero);
                }
            }
            lens.push(match sink {
                JobSink::File(w) => w.stream_len(),
                JobSink::Buf(v) => v.len() as u64,
            });
        }
        Ok(lens)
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
                let want = remaining.min(self.tuning.big_chunk);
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

/// Persist a fully assembled file stream (HDD writer path). Applies the
/// same sparse / metadata handling as the streaming writer.
fn write_output_data(
    job: &FileJob,
    opts: &Options,
    data: &[u8],
    bytes: &AtomicU64,
) -> Result<()> {
    let mut out = StreamWriter::create(job, opts)?;
    out.write_contrib(data);
    out.finish()?;
    bytes.fetch_add(data.len() as u64, Ordering::SeqCst);
    Ok(())
}

fn zero_run(data: &[u8]) -> usize {
    // scan 8 bytes at a time; zero runs are common in sparse mode
    let mut n = 0usize;
    while n + 8 <= data.len() {
        let w = u64::from_ne_bytes([
            data[n],
            data[n + 1],
            data[n + 2],
            data[n + 3],
            data[n + 4],
            data[n + 5],
            data[n + 6],
            data[n + 7],
        ]);
        if w != 0 {
            break;
        }
        n += 8;
    }
    while n < data.len() && data[n] == 0 {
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

// ---------------------------------------------------------------------------
// Android fs_config / file_contexts generation
//
// PARITY: these two files are byte-for-byte identical to what A.R.T
// (https://github.com/ELF-RC/A.R.T, edge branch, Scripts/Extract/ext4.py
// EXT4_EXTRACTOR) generates while unpacking an ext4 image:
//
// fs_config line formats:
//   <partition>/<path> <uid> <gid> <mode4o>[ capabilities=0x..]
//   symlinks append " <link target>"
// headers (inserted exactly like A.R.T does):
//   partition == system : "/ 0 0 0755", "/lost+found 0 0 0700", "<p> 0 0 0755"
//   partition == vendor : "/ 0 2000 0755", "<p> 0 0 0755", "<p> 0 2000 0755"
//   other               : "/ 0 0 0755", "<p> 0 0 0755", "/lost+found 0 0 0700"
// uid/gid are the LOW 16 BITS of i_uid/i_gid (A.R.T quirk), mode is
// i_mode & 07777 rendered as 4-digit octal.
//
// file_contexts line format:
//   /<escaped partition/path> <selinux context>   (entries, byte-sorted)
// escape set: \ ^ $ . | ? * + ( ) { } [ ]
// when at least one entry exists, four header lines are prepended:
//   / <ctx>, /<p>(/.*)? <ctx>, /<p> <ctx>, /<p>/lost+\found <ctx>
// where <ctx> is the context of the first (sorted) line matching the regex
// lost.{2}found, or u:object_r:rootfs:s0; without any entry the file is a
// single newline.
// ---------------------------------------------------------------------------

/// Collect the config-relevant metadata of one entry (xattrs are read here,
/// exactly like A.R.T does while scanning the tree).
fn collect_config_entry(
    vol: &Arc<Volume>,
    inode: &Inode,
    components: &[Vec<u8>],
    kind: EntryKind,
    cfgs: &mut Vec<ConfigEntry>,
) {
    let mut caps = None;
    let mut selinux = None;
    for xa in vol.read_xattrs(inode) {
        if xa.name == "security.selinux" {
            selinux = Some(xa.value);
        } else if xa.name == "security.capability" {
            caps = caps_string(&xa.value);
        }
    }
    cfgs.push(ConfigEntry {
        components: components.to_vec(),
        // PARITY: A.R.T uses int(i_uid)/int(i_gid) - the low 16 bits only
        uid: inode.uid & 0xFFFF,
        gid: inode.gid & 0xFFFF,
        mode: inode.mode,
        kind,
        caps,
        selinux,
    });
}

/// A.R.T's security.capability rendering:
///   values = unpack('<5I', value)
///   if values[1] > 65535: hex(int(f'{v[3]:04x}{v[1]:04x}', 16))
///   else:               hex(int(f'{v[3]:04x}{v[2]:04x}{v[1]:04x}', 16))
/// (A.R.T aborts on values not exactly 20 bytes; we use the first 20 bytes
/// when at least 20 are present - valid Android images always carry v2 caps.)
fn caps_string(value: &[u8]) -> Option<String> {
    if value.len() < 20 {
        return None;
    }
    let rd = |i: usize| -> u32 {
        u32::from_le_bytes([
            value[i * 4],
            value[i * 4 + 1],
            value[i * 4 + 2],
            value[i * 4 + 3],
        ])
    };
    let (v1, v2, v3) = (rd(1), rd(2), rd(3));
    let hexstr = if v1 > 65535 {
        format!("{:04x}{:04x}", v3, v1)
    } else {
        format!("{:04x}{:04x}{:04x}", v3, v2, v1)
    };
    let n = u64::from_str_radix(&hexstr, 16).ok()?;
    Some(format!("{n:#x}"))
}

fn join_lines(lines: &[Vec<u8>]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(l);
    }
    // A.R.T writes with print(): the file always ends with a newline, even
    // when there are no lines at all
    out.push(b'\n');
    out
}

fn entry_fs_path(partition: &[u8], components: &[Vec<u8>]) -> Vec<u8> {
    let mut p: Vec<u8> = Vec::new();
    p.extend_from_slice(partition);
    p.push(b'/');
    for (i, c) in components.iter().enumerate() {
        if i > 0 {
            p.push(b'/');
        }
        p.extend_from_slice(c);
    }
    p
}

fn fsconfig_content(partition: &[u8], entries: &[ConfigEntry]) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = Vec::with_capacity(entries.len() + 3);
    for e in entries {
        let mut line = entry_fs_path(partition, &e.components);
        line.extend_from_slice(
            format!(
                " {} {} {:04o}",
                e.uid & 0xFFFF,
                e.gid & 0xFFFF,
                e.mode & 0o7777
            )
            .as_bytes(),
        );
        if let Some(caps) = &e.caps {
            line.extend_from_slice(b" capabilities=");
            line.extend_from_slice(caps.as_bytes());
        }
        if let EntryKind::Symlink(target) = &e.kind {
            line.push(b' ');
            line.extend_from_slice(target);
        }
        lines.push(line);
    }

    // A.R.T's three header inserts, in exactly this order
    let is_vendor = partition == b"vendor";
    let is_system = partition == b"system";
    let a: Vec<u8> = if is_vendor {
        b"/ 0 2000 0755".to_vec()
    } else {
        b"/ 0 0 0755".to_vec()
    };
    lines.insert(0, a);
    let b: Vec<u8> = if is_vendor {
        [partition, b" 0 2000 0755".as_ref()].concat()
    } else {
        b"/lost+found 0 0 0700".to_vec()
    };
    lines.insert(1, b);
    let c: Vec<u8> = [partition, b" 0 0 0755".as_ref()].concat();
    lines.insert(if is_system { 2 } else { 1 }, c);

    join_lines(&lines)
}

/// Escape the A.R.T file_contexts regex metacharacters.
fn escape_contexts(path: &[u8]) -> Vec<u8> {
    const SPECIAL: &[u8] = b"\\^$.|?*+(){}[]";
    let mut out = Vec::with_capacity(path.len());
    for &b in path {
        if SPECIAL.contains(&b) {
            out.push(b'\\');
        }
        out.push(b);
    }
    out
}

/// A.R.T's root-context probe: regex `lost.{2}found` over the line.
fn line_has_lost_found(line: &[u8]) -> bool {
    if line.len() < 11 {
        return false;
    }
    for i in 0..=(line.len() - 11) {
        if &line[i..i + 4] == b"lost" && &line[i + 6..i + 11] == b"found" {
            return true;
        }
    }
    false
}

fn contexts_content(partition: &[u8], entries: &[ConfigEntry]) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    for e in entries {
        if let Some(ctx) = &e.selinux {
            // A.R.T: value.decode('utf-8').rstrip(chr(0)) - trailing NULs
            // stripped; invalid UTF-8 becomes lossy here (A.R.T would abort)
            let mut value = String::from_utf8_lossy(ctx).into_owned().into_bytes();
            while value.last() == Some(&0) {
                value.pop();
            }
            let mut line: Vec<u8> = Vec::new();
            line.push(b'/');
            line.extend_from_slice(&escape_contexts(&entry_fs_path(partition, &e.components)));
            line.push(b' ');
            line.extend_from_slice(&value);
            lines.push(line);
        }
    }

    if !lines.is_empty() {
        // byte-wise sort == Python str sort for UTF-8 strings
        lines.sort();
        // root context: context of the first line matching lost.{2}found
        let mut root_context: Option<Vec<u8>> = None;
        for line in &lines {
            if line_has_lost_found(line) {
                if let Some(sp) = line.iter().position(|&b| b == b' ') {
                    root_context = Some(line[sp + 1..].to_vec());
                    break;
                }
            }
        }
        let root = root_context.unwrap_or_else(|| b"u:object_r:rootfs:s0".to_vec());
        let h0: Vec<u8> = [b"/ ".as_ref(), &root].concat();
        let h1: Vec<u8> = [b"/".as_ref(), partition, b"(/.*)? ".as_ref(), &root].concat();
        let h2: Vec<u8> = [b"/".as_ref(), partition, b" ".as_ref(), &root].concat();
        let h3: Vec<u8> = [b"/".as_ref(), partition, b"/lost+\\found ".as_ref(), &root].concat();
        lines.insert(0, h0);
        lines.insert(1, h1);
        lines.insert(2, h2);
        lines.insert(3, h3);
    }

    join_lines(&lines)
}

fn write_config_file(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(Error::Io)?;
        }
    }
    fs::write(path, content).map_err(Error::Io)
}
