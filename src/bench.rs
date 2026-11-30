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
    Zstd(Options),
    Xz { preset: u32 },
}

const METHODS: [(&str, Method); 4] = [
    (
        "zstd-3",
        Method::Zstd(Options {
            level: 3,
            long_window: false,
        }),
    ),
    (
        "zstd-19",
        Method::Zstd(Options {
            level: 19,
            long_window: false,
        }),
    ),
    (
        "zstd-22-long",
        Method::Zstd(Options {
            level: 22,
            long_window: true,
        }),
    ),
    (
        "xz-9e",
        Method::Xz {
            preset: 9 | liblzma::stream::PRESET_EXTREME,
        },
    ),
];

impl Method {
    fn compress(self, data: &[u8]) -> Result<usize> {
        Ok(match self {
            Self::Zstd(options) => zstd_compress(Vec::new(), data, options)?.len(),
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

#[derive(Debug, Default, Clone)]
struct FileResult {
    name: String,
    original: u64,
    encoded: u64,
    plain: [Sample; METHODS.len()],
    transposed: [Sample; METHODS.len()],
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
    let encoded = encode(&data, Options::default())?;
    if decode(&encoded)? != data {
        bail!("round trip mismatch for {}", path.display());
    }
    let transposed = transpose_bytes(&data)?;

    let mut result = FileResult {
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        original: data.len() as u64,
        encoded: encoded.len() as u64,
        ..Default::default()
    };
    for (i, (_, method)) in METHODS.iter().enumerate() {
        result.plain[i] = measure(*method, &data)?;
        result.transposed[i] = measure(*method, &transposed)?;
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

    let z19 = 1; // index of zstd-19 in METHODS
    let xz = 3;
    println!(
        "{:<60} {:>10} {:>10} {:>10} {:>7} {:>10} {:>10} {:>7}",
        "file", "original", "zstd-19", "re+zstd19", "gain", "xz-9e", "re+xz", "gain"
    );
    let mut total = FileResult::default();
    for r in &results {
        let name: String = r
            .name
            .chars()
            .rev()
            .take(60)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        println!(
            "{:<60} {:>10} {:>10} {:>10} {:>6.1}% {:>10} {:>10} {:>6.1}%",
            name,
            r.original,
            r.plain[z19].bytes,
            r.transposed[z19].bytes,
            100.0 - pct(r.transposed[z19].bytes, r.plain[z19].bytes),
            r.plain[xz].bytes,
            r.transposed[xz].bytes,
            100.0 - pct(r.transposed[xz].bytes, r.plain[xz].bytes),
        );
        total.original += r.original;
        total.encoded += r.encoded;
        for i in 0..METHODS.len() {
            total.plain[i] += r.plain[i];
            total.transposed[i] += r.transposed[i];
        }
    }

    println!();
    println!("{} files, all round trips verified", results.len());
    println!(
        "{:<14} {:>12} {:>8} {:>9} {:>12} {:>8} {:>9} {:>8}",
        "method", "plain", "ratio", "time", "re-encoded", "ratio", "time", "gain"
    );
    println!("{:<14} {:>12} {:>7.1}%", "none", total.original, 100.0);
    for (i, (name, _)) in METHODS.iter().enumerate() {
        let (p, t) = (total.plain[i], total.transposed[i]);
        println!(
            "{:<14} {:>12} {:>7.1}% {:>8.2}s {:>12} {:>7.1}% {:>8.2}s {:>7.1}%",
            name,
            p.bytes,
            pct(p.bytes, total.original),
            p.time.as_secs_f64(),
            t.bytes,
            pct(t.bytes, total.original),
            t.time.as_secs_f64(),
            100.0 - pct(t.bytes, p.bytes),
        );
    }
    println!(
        "{:<14} {:>12} {:>7.1}%   (container: header + zstd-19-long)",
        "encode",
        total.encoded,
        pct(total.encoded, total.original)
    );
    Ok(())
}
