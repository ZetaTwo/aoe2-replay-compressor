//! Compression benchmark: plain replay vs. transposed replay under several compressors.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use aoe2_replay_compressor::replay::END_MARKER;
use aoe2_replay_compressor::{Options, decode, encode, transpose_bytes, zstd_compress};
use rayon::prelude::*;
use tracing::{info, warn};

/// A compressor configuration to measure.
#[derive(Debug, Clone, Copy)]
enum Method {
    Zstd { level: i32, long_window: bool },
    Xz { preset: u32 },
}

const METHODS: [(&str, Method); 4] = [
    (
        "zstd-3",
        Method::Zstd {
            level: 3,
            long_window: false,
        },
    ),
    (
        "zstd-19",
        Method::Zstd {
            level: 19,
            long_window: false,
        },
    ),
    (
        "zstd-22-long",
        Method::Zstd {
            level: 22,
            long_window: true,
        },
    ),
    (
        "xz-9e",
        Method::Xz {
            preset: 9 | liblzma::stream::PRESET_EXTREME,
        },
    ),
];

/// What is fed to the compressors.
const VARIANTS: [&str; 4] = ["plain", "transposed", "+preflate", "+delta"];

impl Method {
    fn compress(self, data: &[u8]) -> Result<usize> {
        Ok(match self {
            Self::Zstd { level, long_window } => {
                zstd_compress(Vec::new(), data, level, long_window)?.len()
            }
            Self::Xz { preset } => {
                let mut encoder = liblzma::write::XzEncoder::new(Vec::new(), preset);
                encoder.write_all(data)?;
                encoder.finish()?.len()
            }
        })
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Sample {
    bytes: u64,
    time: Duration,
}

impl std::ops::AddAssign for Sample {
    fn add_assign(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.time += other.time;
    }
}

/// Compressed sizes indexed by `[variant][method]`.
type Grid = [[Sample; METHODS.len()]; VARIANTS.len()];

#[derive(Debug, Default, Clone)]
struct FileResult {
    name: String,
    original: u64,
    encoded: u64,
    encode_time: Duration,
    decode_time: Duration,
    grid: Grid,
}

fn measure(method: Method, data: &[u8]) -> Result<Sample> {
    let start = Instant::now();
    let bytes = method.compress(data)? as u64;
    Ok(Sample {
        bytes,
        time: start.elapsed(),
    })
}

fn bench_file(path: &Path) -> Result<FileResult> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let start = Instant::now();
    let encoded = encode(&data, Options::default())?;
    let encode_time = start.elapsed();
    let start = Instant::now();
    if decode(&encoded)? != data {
        bail!("round trip mismatch for {}", path.display());
    }
    let decode_time = start.elapsed();
    let layout = |inflate_headers, delta_streams| Options {
        inflate_headers,
        delta_streams,
        ..Options::default()
    };
    let inputs = [
        data.clone(),
        transpose_bytes(&data, &layout(false, false))?,
        transpose_bytes(&data, &layout(true, false))?,
        transpose_bytes(&data, &layout(true, true))?,
    ];

    let mut result = FileResult {
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        original: data.len() as u64,
        encoded: encoded.len() as u64,
        encode_time,
        decode_time,
        ..Default::default()
    };
    for (row, input) in result.grid.iter_mut().zip(&inputs) {
        for (cell, (_, method)) in row.iter_mut().zip(METHODS) {
            *cell = measure(method, input)?;
        }
    }
    info!(file = %result.name, "benchmarked");
    Ok(result)
}

/// Collects `.aoe2record` files from paths, skipping fake (padded) replays.
fn collect_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            for entry in
                std::fs::read_dir(path).with_context(|| format!("listing {}", path.display()))?
            {
                let p = entry?.path();
                if p.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("aoe2record"))
                {
                    files.push(p);
                }
            }
        } else {
            files.push(path.clone());
        }
    }
    files.sort();
    let mut real = Vec::with_capacity(files.len());
    for file in files {
        if has_end_marker(&file)? {
            real.push(file);
        } else {
            warn!(file = %file.display(), "no end marker (padded fake replay?); skipping");
        }
    }
    Ok(real)
}

fn has_end_marker(path: &Path) -> Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    if file.metadata()?.len() < END_MARKER.len() as u64 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-(END_MARKER.len() as i64)))?;
    let mut tail = [0; END_MARKER.len()];
    file.read_exact(&mut tail)?;
    Ok(tail == END_MARKER)
}

fn pct(part: u64, whole: u64) -> f64 {
    100.0 * part as f64 / whole.max(1) as f64
}

/// Runs the benchmark and prints per-file and total tables.
pub fn run(paths: &[PathBuf]) -> Result<()> {
    let files = collect_files(paths)?;
    if files.is_empty() {
        bail!("no replay files found");
    }
    let results = files
        .par_iter()
        .map(|f| bench_file(f))
        .collect::<Result<Vec<_>>>()?;

    const Z19: usize = 1; // zstd-19 in METHODS
    const LAST: usize = VARIANTS.len() - 1;
    println!("zstd-19 per file:");
    print!("{:<48} {:>10}", "file", "original");
    for v in VARIANTS {
        print!(" {v:>11}");
    }
    println!(" {:>7}", "gain");
    let mut total = FileResult::default();
    for r in &results {
        print!("{:<48} {:>10}", short_name(&r.name, 48), r.original);
        for row in &r.grid {
            print!(" {:>11}", row[Z19].bytes);
        }
        let (first, last) = (r.grid[0][Z19].bytes, r.grid[LAST][Z19].bytes);
        println!(" {:>6.1}%", 100.0 - pct(last, first));
        total.original += r.original;
        total.encoded += r.encoded;
        total.encode_time += r.encode_time;
        total.decode_time += r.decode_time;
        for (trow, row) in total.grid.iter_mut().zip(&r.grid) {
            for (tcell, cell) in trow.iter_mut().zip(row) {
                *tcell += *cell;
            }
        }
    }

    println!();
    println!(
        "totals over {} files ({} bytes), all round trips verified; size (% of original) and CPU time",
        results.len(),
        total.original
    );
    print!("{:<14}", "method");
    for v in VARIANTS {
        print!(" {:>26}", v);
    }
    println!(" {:>8}", "gain");
    for (m, (name, _)) in METHODS.iter().enumerate() {
        print!("{name:<14}");
        for row in &total.grid {
            let s = row[m];
            print!(
                " {:>11} {:>5.1}% {:>7.1}s",
                s.bytes,
                pct(s.bytes, total.original),
                s.time.as_secs_f64()
            );
        }
        println!(
            " {:>7.1}%",
            100.0 - pct(total.grid[LAST][m].bytes, total.grid[0][m].bytes)
        );
    }
    println!(
        "encode (zstd-19-long, all transforms): {} bytes, {:.1}% of original; encode {:.1}s, decode {:.1}s CPU",
        total.encoded,
        pct(total.encoded, total.original),
        total.encode_time.as_secs_f64(),
        total.decode_time.as_secs_f64(),
    );
    Ok(())
}

/// The last `width` characters of `name`.
fn short_name(name: &str, width: usize) -> &str {
    let skip = name.chars().count().saturating_sub(width);
    name.char_indices()
        .nth(skip)
        .map_or(name, |(i, _)| &name[i..])
}
