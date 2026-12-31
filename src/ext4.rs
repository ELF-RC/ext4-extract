//! ext4 read-only parsing with byte-exact parity with Eeems/python-ext4.
//!
//! Every parsing decision in this module mirrors the reference Python library
//! `ext4` (https://github.com/Eeems/python-ext4). Quirks that are replicated
//! deliberately (so that extraction output is byte-for-byte identical) are
//! marked with `PARITY:` comments.
//!
//! Reference mapping:
//!   Volume            -> ext4/volume.py   (Volume, Inodes)
//!   Inode / Extent    -> ext4/inode.py    (Inode, File, SymbolicLink, Directory)
//!   ExtentTree        -> ext4/extent.py   (ExtentTree, ExtentHeader, Extent)
//!   DirEntry parsing  -> ext4/directory.py + inode.py `Directory._opendir`

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

// ---------------------------------------------------------------------------
// on-disk constants
// ---------------------------------------------------------------------------

pub const EXT4_SUPER_MAGIC: u16 = 0xEF53;
#[allow(dead_code)]
pub const EXT4_GOOD_OLD_INODE_SIZE: u16 = 128;
/// sizeof(struct Inode) in the reference library (ctypes struct is 160 bytes).
pub const PY_INODE_STRUCT_SIZE: usize = 160;
/// sizeof(struct DirectoryEntry2) / DirectoryEntry: 8 + 255.
pub const PY_DIRENT_STRUCT_SIZE: usize = 263;

pub const EXT4_FEATURE_INCOMPAT_FILETYPE: u32 = 0x2;
pub const EXT4_FEATURE_INCOMPAT_EA_INODE: u32 = 0x400;
pub const EXT4_FEATURE_INCOMPAT_64BIT: u32 = 0x80;

pub const EXT4_XATTR_MAGIC: u32 = 0xEA02_0000;

pub const EXT4_FL_ENCRYPT: u32 = 0x0000_0800;
pub const EXT4_FL_INDEX: u32 = 0x0000_1000;
pub const EXT4_FL_EXTENTS: u32 = 0x0008_0000;
pub const EXT4_FL_INLINE_DATA: u32 = 0x1000_0000;
pub const EXT4_FL_CASEFOLD: u32 = 0x4000_0000;

pub const EXT4_FT_UNKNOWN: u8 = 0;
pub const EXT4_FT_REG_FILE: u8 = 1;
pub const EXT4_FT_DIR: u8 = 2;
pub const EXT4_FT_CHRDEV: u8 = 3;
pub const EXT4_FT_BLKDEV: u8 = 4;
pub const EXT4_FT_FIFO: u8 = 5;
pub const EXT4_FT_SOCK: u8 = 6;
pub const EXT4_FT_SYMLINK: u8 = 7;
pub const EXT4_FT_MAX: u8 = 8;
pub const EXT4_FT_DIR_CSUM: u8 = 0xDE;

pub const EXT4_EXT_MAGIC: u16 = 0xF30A;

// i_mode file-type nibble
pub const MODE_IFMT: u16 = 0xF000;
pub const MODE_IFIFO: u16 = 0x1000;
pub const MODE_IFCHR: u16 = 0x2000;
pub const MODE_IFDIR: u16 = 0x4000;
pub const MODE_IFBLK: u16 = 0x6000;
pub const MODE_IFREG: u16 = 0x8000;
pub const MODE_IFLNK: u16 = 0xA000;
pub const MODE_IFSOCK: u16 = 0xC000;

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// Superblock / extent-header magic mismatch (python: `MagicError`).
    Magic(String),
    /// Struct read hit EOF (python: `OSError(EIO, "Short read ...")`).
    Short(String),
    /// Malformed on-disk structure (python: `MalformedInodeError` etc).
    Malformed(String),
    /// Unexpected file type while enumerating (python: `OpenDirectoryError`).
    UnexpectedFileType(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Magic(m) => write!(f, "magic error: {m}"),
            Error::Short(m) => write!(f, "short read: {m}"),
            Error::Malformed(m) => write!(f, "malformed inode: {m}"),
            Error::UnexpectedFileType(m) => write!(f, "unexpected file type: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

#[inline]
fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

#[inline]
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

// ---------------------------------------------------------------------------
// group descriptors
// ---------------------------------------------------------------------------

pub struct GroupDesc {
    pub bg_inode_table: u64,
}

// ---------------------------------------------------------------------------
// Volume
// ---------------------------------------------------------------------------

pub struct Volume {
    pub file: File,
    /// Offset of the filesystem inside the image (python `Volume.offset`).
    pub offset: u64,
    pub block_size: u32,
    pub inode_size: u16,
    pub inodes_per_group: u32,
    #[allow(dead_code)]
    pub inodes_count: u32,
    pub num_groups: u64,
    pub gdt: Vec<GroupDesc>,
    pub feature_incompat: u32,
    #[allow(dead_code)]
    pub is64: bool,
}

impl Volume {
    /// Open the filesystem at `offset` in `file`.
    ///
    /// PARITY: mirrors `ext4.volume.Volume.__init__`:
    ///   * superblock lives at absolute offset 0x400, magic must be 0xEF53
    ///   * block_size = 2^(10 + s_log_block_size)
    ///   * number of block groups is derived from s_inodes_count /
    ///     s_inodes_per_group (the reference library does NOT use the block
    ///     count here - replicated exactly)
    ///   * group descriptor table starts at
    ///     (superblock.offset // block_size + 1) * block_size and each entry is
    ///     `desc_size` apart (32 unless INCOMPAT_64BIT)
    pub fn open(file: File, offset: u64) -> Result<Volume> {
        let mut sb = [0u8; 1024];
        read_exact_at(&file, offset + 0x400, &mut sb).map_err(|_| {
            Error::Short("Superblock".to_string())
        })?;

        let s_magic = u16le(&sb, 0x38);
        if s_magic != EXT4_SUPER_MAGIC {
            return Err(Error::Magic(format!(
                "superblock magic bytes do not match! expected=0xEF53, actual=0x{s_magic:02X}"
            )));
        }

        let s_log_block_size = u32le(&sb, 0x18);
        if s_log_block_size > 22 {
            return Err(Error::Malformed(format!(
                "s_log_block_size too large: {s_log_block_size}"
            )));
        }
        let block_size: u32 = 1u32 << (10 + s_log_block_size);
        let s_inodes_count = u32le(&sb, 0x00);
        let s_inodes_per_group = u32le(&sb, 0x28);
        let s_inode_size = u16le(&sb, 0x58);
        let feature_incompat = u32le(&sb, 0x60);
        let is64 = feature_incompat & EXT4_FEATURE_INCOMPAT_64BIT != 0;
        let desc_size: u64 = if is64 { u16le(&sb, 0xFE) as u64 } else { 32 };
        if s_inodes_per_group == 0 {
            return Err(Error::Malformed("s_inodes_per_group is 0".to_string()));
        }

        // PARITY: python computes the group count from the *inode* count.
        let num_groups =
            (s_inodes_count as u64 + s_inodes_per_group as u64 - 1) / s_inodes_per_group as u64;

        let table_offset = (0x400u64 / block_size as u64 + 1) * block_size as u64;
        let mut gdt = Vec::with_capacity(num_groups as usize);
        let mut desc = [0u8; 64];
        for index in 0..num_groups {
            let off = table_offset + index * desc_size;
            // PARITY: python's `BlockDescriptor` struct is 60 bytes and
            // `read_from_volume` insists on reading all of them even when the
            // on-disk descriptor is only 32 bytes wide.
            read_exact_at(&file, offset + off, &mut desc[..60])
                .map_err(|_| Error::Short(format!("BlockDescriptor {index}")))?;
            let lo = u32le(&desc, 8) as u64;
            let hi = if is64 { u32le(&desc, 40) as u64 } else { 0 };
            gdt.push(GroupDesc {
                bg_inode_table: hi << 32 | lo,
            });
        }

        Ok(Volume {
            file,
            offset,
            block_size,
            inode_size: s_inode_size,
            inodes_per_group: s_inodes_per_group,
            inodes_count: s_inodes_count,
            num_groups,
            gdt,
            feature_incompat,
            is64,
        })
    }

    pub fn has_filetype(&self) -> bool {
        self.feature_incompat & EXT4_FEATURE_INCOMPAT_FILETYPE != 0
    }

    /// PARITY: `Volume.read()` - read up to `want` bytes at a
    /// volume-relative position, returning what the image actually holds
    /// (short reads are propagated, never zero-filled).
    pub fn read_may_short(&self, pos: u64, want: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(want.min(1 << 17));
        let mut buf = [0u8; 65536];
        let mut remaining = want;
        let mut at = self.offset + pos;
        while remaining > 0 {
            let chunk = remaining.min(buf.len());
            let n = self.file.read_at(&mut buf[..chunk], at)?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            at += n as u64;
            remaining -= n;
        }
        Ok(out)
    }

    /// PARITY: `Volume.block_read(index)` + `Volume.read()` - one filesystem
    /// block; short when the image ends inside the block.
    pub fn block_bytes(&self, disk_block: u64) -> Result<Vec<u8>> {
        self.read_may_short(disk_block * self.block_size as u64, self.block_size as usize)
    }

    /// PARITY: `Inodes.offset(index)`.
    pub fn inode_offset(&self, ino: u32) -> Result<u64> {
        if ino == 0 {
            // PARITY: python would compute group -1 (== last group) here, but
            // directory enumeration filters inode 0 out before any lookup, so
            // this is unreachable in extraction. Keep strict behaviour.
            return Err(Error::Malformed("inode 0 lookup".to_string()));
        }
        let group_index = (ino as u64 - 1) / self.inodes_per_group as u64;
        let table_entry_index = (ino as u64 - 1) % self.inodes_per_group as u64;
        if group_index >= self.num_groups {
            return Err(Error::Malformed(format!(
                "inode {ino} is out of range (group {group_index} >= {})",
                self.num_groups
            )));
        }
        Ok(self.gdt[group_index as usize].bg_inode_table * self.block_size as u64
            + table_entry_index * self.inode_size as u64)
    }

    /// Read the 160-byte struct image of the inode (PARITY: the reference
    /// library always reads `sizeof(Inode) == 160` bytes, even when
    /// s_inode_size is 128).
    pub fn read_inode_raw(&self, ino: u32) -> Result<(u64, [u8; PY_INODE_STRUCT_SIZE])> {
        let off = self.inode_offset(ino)?;
        let mut raw = [0u8; PY_INODE_STRUCT_SIZE];
        read_exact_at(&self.file, self.offset + off, &mut raw)
            .map_err(|_| Error::Short(format!("Inode {ino}")))?;
        Ok((off, raw))
    }

    /// Parse the inode and (PARITY with `Inode.__init__`) its complete extent
    /// tree right away - a bad extent-header magic aborts even if the data is
    /// never read.
    pub fn read_inode(&self, ino: u32) -> Result<Inode> {
        let (offset, raw) = self.read_inode_raw(ino)?;
        let mut inode = Inode::parse(ino, offset, &raw);
        if inode.has_extents() {
            inode.extents = self.read_extent_tree(&raw, offset)?;
        }
        Ok(inode)
    }

    /// PARITY: `ExtentTree.__init__` - breadth-first walk of the tree,
    /// collecting leaves of every header in BFS order; each header's extents
    /// stay in on-disk order. Bad magic -> error (python `MagicError`).
    fn read_extent_tree(&self, raw: &[u8; PY_INODE_STRUCT_SIZE], inode_off: u64) -> Result<Vec<Extent>> {
        let mut out: Vec<Extent> = Vec::new();
        let mut queue: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
        queue.push_back(inode_off + 40);
        while let Some(header_off) = queue.pop_front() {
            let mut hdr = [0u8; 12];
            read_exact_at(&self.file, self.offset + header_off, &mut hdr)
                .map_err(|_| Error::Short("ExtentHeader".to_string()))?;
            let eh_magic = u16le(&hdr, 0);
            if eh_magic != EXT4_EXT_MAGIC {
                return Err(Error::Magic(format!(
                    "extent header magic bytes do not match! expected=0xF30A, actual=0x{eh_magic:04X}"
                )));
            }
            let eh_entries = u16le(&hdr, 2) as usize;
            let eh_depth = u16le(&hdr, 6);
            for i in 0..eh_entries {
                let item_off = header_off + 12 + (i as u64) * 12;
                let mut it = [0u8; 12];
                read_exact_at(&self.file, self.offset + item_off, &mut it)
                    .map_err(|_| Error::Short("Extent/Index".to_string()))?;
                if eh_depth == 0 {
                    let ee_block = u32le(&it, 0);
                    let ee_len_raw = u16le(&it, 4);
                    let ee_start_hi = u16le(&it, 6);
                    let ee_start_lo = u32le(&it, 8);
                    // PARITY: `Extent.is_initialized` = ee_len < 32768,
                    // `Extent.len` = ee_len (init) / ee_len - 32768 (uninit).
                    let uninit = ee_len_raw >= 32768;
                    let len = if uninit {
                        ee_len_raw.wrapping_sub(32768)
                    } else {
                        ee_len_raw
                    };
                    out.push(Extent {
                        ee_block,
                        len,
                        uninit,
                        ee_start: ((ee_start_hi as u64) << 32) | ee_start_lo as u64,
                    });
                } else {
                    let ei_leaf_lo = u32le(&it, 4);
                    let ei_leaf_hi = u16le(&it, 8);
                    // PARITY: `ExtentIndex.ei_leaf` always combines hi+lo.
                    let leaf = ((ei_leaf_hi as u64) << 32) | ei_leaf_lo as u64;
                    queue.push_back(leaf * self.block_size as u64);
                }
            }
        }
        let _ = raw;
        Ok(out)
    }
}

/// `read_exact_at` helper with python-style short-read detection.
fn read_exact_at(file: &File, pos: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut got = 0;
    while got < buf.len() {
        let n = file.read_at(&mut buf[got..], pos + got as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short read",
            ));
        }
        got += n;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// extents
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct Extent {
    pub ee_block: u32,
    pub len: u16,
    pub uninit: bool,
    pub ee_start: u64,
}

// ---------------------------------------------------------------------------
// inode
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Inode {
    pub ino: u32,
    /// Volume-relative offset of the inode table entry.
    pub offset: u64,
    pub mode: u16,
    pub size: u64,
    #[allow(dead_code)]
    pub atime: i64,
    pub mtime: i64,
    #[allow(dead_code)]
    pub ctime: i64,
    #[allow(dead_code)]
    pub crtime: i64,
    pub mtime_nsec: u32,
    pub atime_nsec: u32,
    #[allow(dead_code)]
    pub ctime_nsec: u32,
    #[allow(dead_code)]
    pub crtime_nsec: u32,
    #[allow(dead_code)]
    pub uid: u32,
    #[allow(dead_code)]
    pub gid: u32,
    pub flags: u32,
    pub i_blocks_lo: u32,
    pub i_block: [u8; 60],
    /// i_file_acl: block number of the external xattr block (0 = none).
    pub file_acl: u64,
    /// i_extra_isize: size of the extra inode fields (xattr region follows).
    pub extra_isize: u16,
    /// Full extent tree in python's BFS order (only when EXTENTS flag set).
    pub extents: Vec<Extent>,
}

impl Inode {
    fn parse(ino: u32, offset: u64, raw: &[u8; PY_INODE_STRUCT_SIZE]) -> Inode {
        let mode = u16le(raw, 0);
        let uid = u16le(raw, 2) as u32;
        let size_lo = u32le(raw, 4) as u64;
        let atime = u32le(raw, 8) as i64;
        let ctime = u32le(raw, 12) as i64;
        let mtime = u32le(raw, 16) as i64;
        let gid = u16le(raw, 24) as u32;
        let i_blocks_lo = u32le(raw, 28);
        let flags = u32le(raw, 32);
        let mut i_block = [0u8; 60];
        i_block.copy_from_slice(&raw[40..100]);
        let file_acl_lo = u32le(raw, 104) as u64;
        // osd2.linux2: l_i_blocks_high@116, l_i_file_acl_high@118, ...
        let file_acl_high = u16le(raw, 118) as u64;
        let size_high = u32le(raw, 108) as u64;
        let extra_isize = u16le(raw, 128);
        // ext4 extra timestamps: low 2 bits extend the seconds field to 34
        // bits, upper 30 bits are nanoseconds.
        let ctime_extra = u32le(raw, 132);
        let mtime_extra = u32le(raw, 136);
        let atime_extra = u32le(raw, 140);
        let crtime = u32le(raw, 144) as i64;
        let crtime_extra = u32le(raw, 148);
        let ext = |base: i64, extra: u32| base + (((extra & 0x3) as i64) << 32);
        Inode {
            ino,
            offset,
            mode,
            size: size_high << 32 | size_lo,
            atime: ext(atime, atime_extra),
            mtime: ext(mtime, mtime_extra),
            ctime: ext(ctime, ctime_extra),
            crtime: ext(crtime, crtime_extra),
            mtime_nsec: (mtime_extra >> 2) & 0x3FFF_FFFF,
            atime_nsec: (atime_extra >> 2) & 0x3FFF_FFFF,
            ctime_nsec: (ctime_extra >> 2) & 0x3FFF_FFFF,
            crtime_nsec: (crtime_extra >> 2) & 0x3FFF_FFFF,
            uid,
            gid,
            flags,
            i_blocks_lo,
            i_block,
            file_acl: file_acl_high << 32 | file_acl_lo,
            extra_isize,
            extents: Vec::new(),
        }
    }

    #[inline]
    pub fn has_flag(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    #[inline]
    pub fn has_extents(&self) -> bool {
        self.has_flag(EXT4_FL_EXTENTS)
    }

    #[inline]
    pub fn is_inline(&self) -> bool {
        self.has_flag(EXT4_FL_INLINE_DATA)
    }

    /// PARITY: `Inode.get_file_type` -> the class chosen by `Inode.__new__`.
    pub fn file_type(&self) -> u8 {
        match self.mode & MODE_IFMT {
            MODE_IFIFO => EXT4_FT_FIFO,
            MODE_IFCHR => EXT4_FT_CHRDEV,
            MODE_IFDIR => EXT4_FT_DIR,
            MODE_IFBLK => EXT4_FT_BLKDEV,
            MODE_IFREG => EXT4_FT_REG_FILE,
            MODE_IFLNK => EXT4_FT_SYMLINK,
            MODE_IFSOCK => EXT4_FT_SOCK,
            _ => EXT4_FT_UNKNOWN,
        }
    }

    /// PARITY: `SymbolicLink.is_fast_symlink` = i_blocks_lo == 0 and not inline.
    pub fn is_fast_symlink(&self) -> bool {
        self.i_blocks_lo == 0 && !self.is_inline()
    }
}

// ---------------------------------------------------------------------------
// file data mapping & reads (python `BlockIO` / `BlockIOBlocks` semantics)
// ---------------------------------------------------------------------------

impl Volume {
    /// Map one logical file block to a disk block, exactly like
    /// `BlockIOBlocks.__getitem__`:
    ///   * first extent (in python's BFS order) covering the block wins
    ///   * uninitialized extents and holes yield a zero block
    ///   * inodes without the EXTENTS flag have no extents at all (the
    ///     reference library does not implement block maps) => always zeros
    fn map_block(inode: &Inode, file_block: u32) -> Option<u64> {
        for e in &inode.extents {
            let end = e.ee_block as u64 + e.len as u64;
            if (e.ee_block as u64) <= file_block as u64 && (file_block as u64) < end {
                return if e.uninit {
                    None // zero block
                } else {
                    Some(e.ee_start + (file_block as u64 - e.ee_block as u64))
                };
            }
        }
        None
    }

    /// PARITY: `BlockIO.peek(size)` at `cursor` - the exact byte stream the
    /// python library produces, including its quirks:
    ///   * length is clamped to i_size
    ///   * zero blocks for holes / uninitialized extents / non-extent inodes
    ///   * a block read short at image EOF is *not* zero-padded: following
    ///     blocks are appended right after the bytes that were read (the
    ///     stream "shifts", exactly like `b"".join` over short views)
    pub fn peek_file(&self, inode: &Inode, cursor: u64, size: usize) -> Result<Vec<u8>> {
        let fsize = inode.size;
        if cursor >= fsize {
            return Ok(Vec::new());
        }
        let mut size = size;
        if cursor + size as u64 >= fsize {
            size = (fsize - cursor) as usize;
        }
        if size == 0 {
            return Ok(Vec::new());
        }
        let bs = self.block_size as u64;
        let start_index = cursor / bs;
        let end_index = (cursor + size as u64 - 1) / bs;
        let start_offset = (cursor % bs) as usize;
        let end_offset = (((cursor + size as u64 - 1) % bs) + 1) as usize;

        let mut out: Vec<u8> = Vec::with_capacity(size + self.block_size as usize);
        for i in start_index..=end_index {
            let src: Vec<u8> = match Self::map_block(inode, i as u32) {
                Some(disk) => self.block_bytes(disk)?,
                None => vec![0u8; self.block_size as usize],
            };
            // python: `view = view[start_offset:]` for the first block and
            // `view = view[:trim]` for the last; slices clamp to the length.
            let lo = if i == start_index { start_offset.min(src.len()) } else { 0 };
            let trim = if i == end_index {
                end_offset - if i == start_index { start_offset } else { 0 }
            } else {
                usize::MAX
            };
            let hi = (lo + trim).min(src.len());
            if lo < hi {
                out.extend_from_slice(&src[lo..hi]);
            }
        }
        Ok(out)
    }

    /// PARITY: `Inode._open()` inline-data path:
    ///   `volume.seek(inode.offset + 40); volume.read(i_size)`
    /// The read is *not* clamped to the inode table entry - for i_size > 60 it
    /// runs into the trailing fields and even into the following inode.
    fn read_inline_raw(&self, inode: &Inode) -> Result<Vec<u8>> {
        self.read_may_short(inode.offset + 40, inode.size as usize)
    }

    /// PARITY: `File.open().read()` / `Inode._open().read()` - the complete
    /// content stream of a file-ish inode.
    pub fn read_file_all(&self, inode: &Inode) -> Result<Vec<u8>> {
        if inode.is_inline() {
            return self.read_inline_raw(inode);
        }
        self.peek_file(inode, 0, inode.size as usize)
    }

    /// PARITY: `SymbolicLink.readlink()`.
    pub fn read_symlink(&self, inode: &Inode) -> Result<Vec<u8>> {
        if inode.is_fast_symlink() {
            if inode.size > 60 {
                return Err(Error::Malformed(format!(
                    "Fast symlink target too large: {} > 60",
                    inode.size
                )));
            }
            return self.read_may_short(inode.offset + 40, inode.size as usize);
        }
        self.read_file_all(inode)
    }

    /// PARITY: `Directory._opendir`'s `self._open().read()` - full contents of
    /// a directory inode (inline quirk / extents / zeros for block maps).
    pub fn read_dir_data(&self, inode: &Inode) -> Result<Vec<u8>> {
        self.read_file_all(inode)
    }

    /// PARITY: `Directory.__init__` constructs a `DXRoot` for every directory
    /// carrying the INDEX flag, which reads 40 bytes at the start of the
    /// directory data and errors out on a short read (python
    /// `OSError(EIO, "Short read for DXRoot")`). `data` is the full directory
    /// stream as returned by `read_dir_data`.
    pub fn check_htree_root(&self, inode: &Inode, data: &[u8]) -> Result<()> {
        if inode.has_flag(EXT4_FL_INDEX) && data.len() < 40 {
            return Err(Error::Short("DXRoot".to_string()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// directory enumeration (python `Directory._opendir` / `Directory.opendir`)
// ---------------------------------------------------------------------------

pub struct DirEntry {
    pub inode: u32,
    #[allow(dead_code)]
    pub rec_len: u16,
    /// File type as reported by `Directory.opendir` (either taken from the
    /// dirent or resolved through the target inode).
    #[allow(dead_code)]
    pub file_type: u8,
    /// Raw name bytes, truncated at the first NUL like ctypes `c_char * 255`
    /// field access does in the reference library.
    pub name: Vec<u8>,
}

/// PARITY: `Directory._opendir` + `Directory.opendir`.
///
/// `data` is the complete directory byte stream. The parser walks it as a flat
/// stream (dirents may straddle block boundaries) and reproduces every quirk:
///   * rec_len == 0        -> advance by `name.offset` (8) and continue
///   * inode == 0 or name_len == 0 -> skip rec_len
///   * rec_len < (8 + name_len + 3) & !3  ( +8 when hash_in_dirent and the
///     entry is not a fake "." / ".." / csum entry ) -> stop parsing the whole
///     directory (python warns and `break`s)
///   * names are truncated at the first NUL (ctypes `c_char * 255`)
///   * DIR_CSUM (0xDE) tail entries are skipped; any other file type outside
///     1..=7 aborts with `OpenDirectoryError`
pub fn parse_dir(vol: &Volume, inode: &Inode, data: &[u8]) -> Result<Vec<DirEntry>> {
    let has_filetype = vol.has_filetype();
    let hash_in_dirent = inode.has_flag(EXT4_FL_CASEFOLD) && inode.has_flag(EXT4_FL_ENCRYPT);
    let mut out: Vec<DirEntry> = Vec::new();
    let mut offset: usize = 0;

    while offset < data.len() {
        // PARITY: the reference reads a full 263-byte dirent struct with
        // zero-padding at EOF (short reads are silently accepted).
        let mut raw = [0u8; PY_DIRENT_STRUCT_SIZE];
        let avail = (data.len() - offset).min(PY_DIRENT_STRUCT_SIZE);
        raw[..avail].copy_from_slice(&data[offset..offset + avail]);

        let inode_no = u32le(&raw, 0);
        let rec_len = u16le(&raw, 4) as usize;

        if rec_len == 0 {
            // python: `offset += _type.name.offset` (== 8)
            offset += 8;
            continue;
        }

        let (name_len, file_type): (usize, Option<u8>) = if has_filetype {
            (raw[6] as usize, Some(raw[7]))
        } else {
            (u16le(&raw, 6) as usize, None)
        };

        if inode_no == 0 || name_len == 0 {
            offset += rec_len;
            continue;
        }

        // name field is 255 bytes; ctypes truncates `c_char * 255` at NUL
        let name_field = &raw[8..8 + 255.min(PY_DIRENT_STRUCT_SIZE - 8)];
        let name_trunc: &[u8] = match name_field.iter().position(|&b| b == 0) {
            Some(p) => &name_field[..p],
            None => name_field,
        };
        let name: Vec<u8> = name_trunc[..name_len.min(name_trunc.len())].to_vec();

        let is_fake = (name_len <= 2 && matches!(&name[..], b"." | b".."))
            || (file_type == Some(EXT4_FT_DIR_CSUM));
        // python: expected_rec_len = (name.offset + name_len + EXT4_DIR_ROUND) & ~EXT4_DIR_ROUND
        let mut expected = (8 + name_len + 3) & !3;
        if !is_fake && hash_in_dirent {
            expected += 8;
        }
        if rec_len < expected {
            eprintln!(
                "warning: directory entry is too small for name length, expected={expected}, actual={rec_len} (directory inode {})",
                inode.ino
            );
            break;
        }

        offset += rec_len;

        // PARITY: `Directory.opendir` filtering.
        let ft = match file_type {
            // no filetype feature: resolve through the target inode's i_mode
            None => {
                let (_, raw_target) = vol.read_inode_raw(inode_no)?;
                let target_mode = u16le(&raw_target, 0);
                let ft = match target_mode & MODE_IFMT {
                    MODE_IFIFO => EXT4_FT_FIFO,
                    MODE_IFCHR => EXT4_FT_CHRDEV,
                    MODE_IFDIR => EXT4_FT_DIR,
                    MODE_IFBLK => EXT4_FT_BLKDEV,
                    MODE_IFREG => EXT4_FT_REG_FILE,
                    MODE_IFLNK => EXT4_FT_SYMLINK,
                    MODE_IFSOCK => EXT4_FT_SOCK,
                    _ => EXT4_FT_UNKNOWN,
                };
                if ft == EXT4_FT_UNKNOWN || ft >= EXT4_FT_MAX {
                    return Err(Error::UnexpectedFileType(format!(
                        "file type 0x{ft:02X} for inode {inode_no}"
                    )));
                }
                ft
            }
            Some(EXT4_FT_DIR_CSUM) => continue,
            Some(ft) => {
                if ft == EXT4_FT_UNKNOWN || ft >= EXT4_FT_MAX {
                    return Err(Error::UnexpectedFileType(format!("file type 0x{ft:02X}")));
                }
                ft
            }
        };

        out.push(DirEntry {
            inode: inode_no,
            rec_len: rec_len as u16,
            file_type: ft,
            name,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// extended attributes (A.R.T EXT4Core/xattr.py semantics)
// ---------------------------------------------------------------------------

/// Xattr name prefixes by e_name_index (A.R.T NAME_INDICES).
const XATTR_NAME_INDICES: [&str; 9] = [
    "",
    "user.",
    "system.posix_acl_access",
    "system.posix_acl_default",
    "trusted.",
    "",
    "security.",
    "system.",
    "system.richacl",
];

/// ISO-8859-2 upper half table (0xA0..0xFF) - xattr entry names are decoded
/// with this codec by the reference library.
const ISO_8859_2_HIGH: [char; 96] = [
    '\u{00A0}', 'Ą', '˘', 'Ł', '¤', 'Ľ', 'Ś', '§', '¨', 'Š', 'Ş', 'Ť', 'Ź', '\u{00AD}', 'Ž', 'Ż',
    '°', 'ą', '˛', 'ł', '´', 'ľ', 'ś', 'ˇ', '¸', 'š', 'ş', 'ť', 'ź', '˝', 'ž', 'ż',
    'Ŕ', 'Á', 'Â', 'Ă', 'Ä', 'Ĺ', 'Ć', 'Ç', 'Č', 'É', 'Ę', 'Ë', 'Ě', 'Í', 'Î', 'Ď',
    'Đ', 'Ń', 'Ň', 'Ó', 'Ô', 'Ő', 'Ö', '×', 'Ř', 'Ů', 'Ú', 'Ű', 'Ü', 'Ý', 'Ţ', 'ß',
    'ŕ', 'á', 'â', 'ă', 'ä', 'ĺ', 'ć', 'ç', 'č', 'é', 'ę', 'ë', 'ě', 'í', 'î', 'ď',
    'đ', 'ń', 'ň', 'ó', 'ô', 'ő', 'ö', '÷', 'ř', 'ů', 'ú', 'ű', 'ü', 'ý', 'ţ', '˙',
];

fn decode_iso_8859_2(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| {
            if b < 0xA0 {
                b as char
            } else {
                ISO_8859_2_HIGH[(b - 0xA0) as usize]
            }
        })
        .collect()
}

/// One extended attribute: fully qualified name and raw value.
pub struct Xattr {
    pub name: String,
    pub value: Vec<u8>,
}

impl Volume {
    /// PARITY (A.R.T EXT4Core `Inode.xattrs`): collect inline (inode body) and
    /// external (i_file_acl block) extended attributes of an inode.
    ///
    /// Quirks replicated from the reference implementation:
    ///   * inline region sits at inode.offset + 128 + i_extra_isize and is only
    ///     parsed when the inode is larger than 128 bytes; bad magic there is
    ///     silently skipped
    ///   * external block needs magic 0xEA020000 and h_blocks == 1; A.R.T
    ///     aborts on violation - we warn and skip the region instead so that
    ///     extraction of the files themselves still succeeds (documented
    ///     deviation; valid Android images are unaffected)
    ///   * entries stop at the first all-zero header tuple
    ///   * unknown e_name_index values map to the empty prefix (A.R.T passes
    ///     ignore_attr_name_index=True)
    ///   * value bounds outside the region yield an empty value
    ///   * e_value_inum is only honoured when INCOMPAT_EA_INODE is set; the
    ///     value then lives in that inode's data
    pub fn read_xattrs(&self, inode: &Inode) -> Vec<Xattr> {
        let mut out = Vec::new();
        let inode_size = self.inode_size as u64;

        // inline xattrs (inode body)
        if inode_size > EXT4_GOOD_OLD_INODE_SIZE as u64 {
            let inline_offset =
                inode.offset + EXT4_GOOD_OLD_INODE_SIZE as u64 + inode.extra_isize as u64;
            let inline_size = (inode.offset + inode_size).saturating_sub(inline_offset);
            if inline_size > 4 {
                self.parse_xattr_region(inode, inline_offset, inline_size, false, &mut out);
            }
        }

        // external xattr block
        if inode.file_acl != 0 {
            let block_offset = inode.file_acl * self.block_size as u64;
            let mut hdr = [0u8; 32];
            match read_exact_at(&self.file, self.offset + block_offset, &mut hdr) {
                Ok(()) => {
                    let magic = u32le(&hdr, 0);
                    let h_blocks = u32le(&hdr, 8);
                    if magic != EXT4_XATTR_MAGIC {
                        eprintln!(
                            "warning: external xattr block of inode {} has bad magic 0x{magic:08X}, skipping",
                            inode.ino
                        );
                    } else if h_blocks != 1 {
                        eprintln!(
                            "warning: external xattr block of inode {} has h_blocks={h_blocks}, skipping",
                            inode.ino
                        );
                    } else {
                        let block_size = self.block_size as u64;
                        self.parse_xattr_region(inode, block_offset, block_size, true, &mut out);
                    }
                }
                Err(_) => {
                    eprintln!(
                        "warning: external xattr block of inode {} is unreadable, skipping",
                        inode.ino
                    );
                }
            }
        }
        out
    }

    /// Iterate the xattr entries of one region (inline body or external block).
    fn parse_xattr_region(
        &self,
        inode: &Inode,
        region_start: u64,
        region_size: u64,
        external: bool,
        out: &mut Vec<Xattr>,
    ) {
        // header magic (both layouts start with it)
        let mut magic_buf = [0u8; 4];
        if read_exact_at(&self.file, self.offset + region_start, &mut magic_buf).is_err() {
            return;
        }
        if u32le(&magic_buf, 0) != EXT4_XATTR_MAGIC {
            if external {
                eprintln!(
                    "warning: external xattr block of inode {} has bad magic, skipping",
                    inode.ino
                );
            }
            return;
        }

        let header_size: u64 = if external { 32 } else { 4 };
        let ea_inode_enabled =
            self.feature_incompat & EXT4_FEATURE_INCOMPAT_EA_INODE != 0;
        let data_size = region_size.saturating_sub(header_size);
        let mut i: u64 = 0;
        while i < data_size {
            let entry_off = region_start + header_size + i;
            let mut ent = [0u8; 16];
            if read_exact_at(&self.file, self.offset + entry_off, &mut ent).is_err() {
                break;
            }
            let e_name_len = ent[0] as u64;
            let e_name_index = ent[1] as usize;
            let e_value_offs = u16le(&ent, 2) as u64;
            let e_value_inum_raw = u32le(&ent, 4);
            let e_value_size = u32le(&ent, 8) as u64;
            let value_inum = if ea_inode_enabled { e_value_inum_raw } else { 0 };

            // PARITY: termination check ignores e_value_inum unless the
            // EA_INODE feature is on (reference `value_inum` property).
            if (e_name_len | e_name_index as u64 | e_value_offs | value_inum as u64) == 0 {
                break;
            }

            // name bytes follow the 16-byte entry
            let mut name_bytes = vec![0u8; e_name_len as usize];
            if read_exact_at(
                &self.file,
                self.offset + entry_off + 16,
                &mut name_bytes,
            )
            .is_err()
            {
                break;
            }
            // PARITY: unknown name index -> empty prefix (ignore_attr_name_index)
            let prefix = if e_name_index < XATTR_NAME_INDICES.len() {
                XATTR_NAME_INDICES[e_name_index]
            } else {
                ""
            };
            let name = format!("{}{}", prefix, decode_iso_8859_2(&name_bytes));

            // value resolution
            let value = if value_inum != 0 {
                // large value stored in its own inode (EA_INODE feature)
                match self.read_inode(value_inum) {
                    Ok(ea_ino) => self.read_file_all(&ea_ino).unwrap_or_default(),
                    Err(_) => Vec::new(),
                }
            } else if e_value_size != 0 {
                let value_offset = if external {
                    region_start + e_value_offs
                } else {
                    region_start + 4 + e_value_offs
                };
                // PARITY: out-of-bounds values read back as empty
                if value_offset + e_value_size > region_start + region_size {
                    Vec::new()
                } else {
                    self.read_may_short(value_offset, e_value_size as usize)
                        .unwrap_or_default()
                }
            } else {
                Vec::new()
            };

            out.push(Xattr { name, value });

            // PARITY: entries are padded to 4 bytes
            let entry_size = 16 + e_name_len;
            i += 4 * ((entry_size + 3) / 4);
        }
    }
}
