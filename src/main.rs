//! ext4-extract: high-performance ext4 image extractor with byte-exact
//! python-ext4 parity.
//!
//! Usage: ext4-extract [OPTIONS] <IMAGE> <OUTPUT_DIR>

mod ext4;
mod extract;

use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use extract::{DiskProfile, Options, Specials};

const USAGE: &str = "\
ext4-extract - high-performance ext4 image extractor (byte-exact python-ext4 parity)

Usage: ext4-extract [OPTIONS] <IMAGE> <OUTPUT_DIR>

Arguments:
  <IMAGE>         ext4 image file (raw; sparse images must be converted first)
  <OUTPUT_DIR>    directory to extract into (created if missing)

Options:
  -o, --offset <BYTES>   offset of the filesystem inside the image (decimal or 0x..)
  -j, --threads <N>      worker threads (default: 4x CPU count, clamped 4..32)
      --sparse           store zero regions as holes instead of writing zeroes
      --preserve         restore permission bits and timestamps
                         (default: python-identical behaviour - files get the
                         default mode and current timestamps)
      --no-mode          do not restore permission bits
      --no-times         do not restore access/modify timestamps
      --specials <MODE>  skip|mknod - handling of fifo/socket/device nodes
                         (default: skip)
      --disk <KIND>      hdd|ssd - IO profile (default: ssd)
                         ssd: concurrent readers, deep queues (SATA SSD/NVMe);
                         hdd: single sequential reader + parallel writers,
                         larger read windows (no seek thrashing on SATA HDDs)
      --fsconfig <FILE>  also generate an Android fs_config file at <FILE>
                         (byte-for-byte the format A.R.T produces); omit to
                         not generate the file
      --contexts <FILE>  also generate an Android file_contexts file at
                         <FILE> (byte-for-byte the format A.R.T produces);
                         omit to not generate the file
  -q, --quiet            only print errors
  -h, --help             print this help
  -V, --version          print version

The extraction result (file set + file bytes) is byte-for-byte identical to
what the python library Eeems/python-ext4 produces for the same image.
";

struct Cli {
    image: PathBuf,
    output: PathBuf,
    offset: u64,
    opts: Options,
    quiet: bool,
}

fn parse_args() -> Result<Cli, String> {
    let mut args = std::env::args().skip(1);
    let mut image: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut offset: u64 = 0;
    let mut quiet = false;
    let mut opts = Options::default();

    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("ext4-extract {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-o" | "--offset" => {
                let v = args.next().ok_or("--offset needs a value")?;
                offset = parse_num(&v).ok_or_else(|| format!("bad offset: {v}"))?;
            }
            "-j" | "--threads" => {
                let v = args.next().ok_or("--threads needs a value")?;
                opts.threads = v
                    .parse()
                    .map_err(|_| format!("bad thread count: {v}"))?;
            }
            "--sparse" => opts.sparse = true,
            "--preserve" => {
                opts.preserve_mode = true;
                opts.preserve_times = true;
            }
            "--no-mode" => opts.preserve_mode = false,
            "--no-times" => opts.preserve_times = false,
            "--specials" => {
                let v = args.next().ok_or("--specials needs a value")?;
                opts.specials = match v.as_str() {
                    "skip" => Specials::Skip,
                    "mknod" => Specials::Mknod,
                    other => return Err(format!("bad --specials mode: {other}")),
                };
            }
            "--disk" => {
                let v = args.next().ok_or("--disk needs a value")?;
                opts.disk = match v.as_str() {
                    "hdd" => DiskProfile::Hdd,
                    "ssd" => DiskProfile::Ssd,
                    other => {
                        return Err(format!(
                            "bad --disk kind: {other} (expected hdd or ssd)"
                        ))
                    }
                };
            }
            "--fsconfig" => {
                let v = args.next().ok_or("--fsconfig needs a path")?;
                opts.fsconfig = Some(PathBuf::from(v));
            }
            "--contexts" => {
                let v = args.next().ok_or("--contexts needs a path")?;
                opts.contexts = Some(PathBuf::from(v));
            }
            "-q" | "--quiet" => quiet = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option: {other}"));
            }
            other => {
                if image.is_none() {
                    image = Some(PathBuf::from(other));
                } else if output.is_none() {
                    output = Some(PathBuf::from(other));
                } else {
                    return Err(format!("unexpected argument: {other}"));
                }
            }
        }
    }

    let image = image.ok_or("missing <IMAGE> argument")?;
    let output = output.ok_or("missing <OUTPUT_DIR> argument")?;
    // A.R.T derives the fs_config / file_contexts path prefix from the image
    // file name (basename, split at '.img' / '.unsparse') - replicate exactly
    opts.partition_name = partition_name_from_image(&image);

    Ok(Cli {
        image,
        output,
        offset,
        opts,
        quiet,
    })
}

/// A.R.T `__file_name`: basename.split('.img')[0].split('.unsparse')[0]
/// with '/' replaced by '\' (irrelevant for basenames).
fn partition_name_from_image(path: &std::path::Path) -> Vec<u8> {
    let base = path
        .file_name()
        .map(|s| s.as_bytes().to_vec())
        .unwrap_or_default();
    let split_first = |hay: &[u8], needle: &[u8]| -> Vec<u8> {
        if needle.is_empty() || hay.len() < needle.len() {
            return hay.to_vec();
        }
        for i in 0..=(hay.len() - needle.len()) {
            if &hay[i..i + needle.len()] == needle {
                return hay[..i].to_vec();
            }
        }
        hay.to_vec()
    };
    let n = split_first(&base, b".img");
    let n = split_first(&n, b".unsparse");
    n.iter().map(|&b| if b == b'/' { b'\\' } else { b }).collect()
}

fn parse_num(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else {
        s.parse().ok()
    }
}

fn run() -> Result<(), String> {
    let cli = parse_args()?;
    let file = File::open(&cli.image).map_err(|e| format!("open {}: {e}", cli.image.display()))?;
    let vol = ext4::Volume::open(file, cli.offset).map_err(|e| e.to_string())?;

    if !cli.quiet {
        eprintln!(
            "ext4-extract: block size {}, inode size {}, {} block groups, {} threads{}",
            vol.block_size,
            vol.inode_size,
            vol.num_groups,
            cli.opts.threads,
            if cli.opts.sparse { ", sparse" } else { "" }
        );
    }

    let start = Instant::now();
    let vol = std::sync::Arc::new(vol);
    let stats = extract::extract(&vol, &cli.output, &cli.opts).map_err(|e| e.to_string())?;
    let elapsed = start.elapsed();

    if !cli.quiet {
        let mib = stats.bytes as f64 / (1024.0 * 1024.0);
        eprintln!(
            "extracted {} files, {} dirs, {} symlinks, {} specials ({} unknown skipped), {:.1} MiB in {:.2}s ({:.1} MiB/s)",
            stats.files,
            stats.dirs,
            stats.symlinks,
            stats.specials,
            stats.unknown,
            mib,
            elapsed.as_secs_f64(),
            if elapsed.as_secs_f64() > 0.0 {
                mib / elapsed.as_secs_f64()
            } else {
                0.0
            }
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ext4-extract: error: {e}");
            ExitCode::FAILURE
        }
    }
}
