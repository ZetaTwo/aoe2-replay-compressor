//! Compression benchmark: plain replay vs. transposed replay under several compressors.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use aoe2_replay_compressor::internals::{compress, transpose_bytes};
use aoe2_replay_compressor::replay::END_MARKER;
use aoe2_replay_compressor::{
    Compression, HeaderMode, Options, content_sha256, decode, decode_collection, encode,
    encode_collection,
};
use rayon::prelude::*;
use tracing::{info, warn};

const METHODS: [(&str, Compression); 4] = [
    (
        "zstd-3",
        Compression::Zstd {
            level: 3,
            long_window: false,
        },
    ),
    (
        "zstd-19",
        Compression::Zstd {
            level: 19,
            long_window: false,
        },
    ),
    (
        "zstd-22-long",
        Compression::Zstd {
            level: 22,
            long_window: true,
        },
    ),
    ("xz-9e", Compression::Xz { level: 9 }),
];

/// Whether a decoded replay matches its original under `options`: byte for
/// byte, or by content when headers are re-deflated.
fn same_replay(decoded: &[u8], original: &[u8], options: &Options) -> bool {
    if options.headers == HeaderMode::Redeflate {
        content_sha256(decoded) == content_sha256(original)
    } else {
        decoded == original
    }
}

/// Steps compiled into this build, as a column label.
const STEPS: &str = if cfg!(feature = "delta") {
    "+delta"
} else if cfg!(feature = "transpose") {
    "+transpose"
} else {
    "preflate"
};

/// What is fed to the compressors: the original file and the container body.
const VARIANTS: [&str; 2] = ["plain", STEPS];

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

fn measure(method: Compression, data: &[u8]) -> Result<Sample> {
    let start = Instant::now();
    let bytes = compress(Vec::new(), data, method)?.len() as u64;
    Ok(Sample {
        bytes,
        time: start.elapsed(),
    })
}

fn bench_file(path: &Path, options: &Options) -> Result<FileResult> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let start = Instant::now();
    let encoded = encode(&data, *options)?;
    let encode_time = start.elapsed();
    let start = Instant::now();
    if !same_replay(&decode(&encoded)?, &data, options) {
        bail!("round trip mismatch for {}", path.display());
    }
    let decode_time = start.elapsed();
    let inputs = [data.clone(), transpose_bytes(&data, options)?];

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
pub fn run(paths: &[PathBuf], options: &Options) -> Result<()> {
    let files = collect_files(paths)?;
    if files.is_empty() {
        bail!("no replay files found");
    }
    let results = files
        .par_iter()
        .map(|f| bench_file(f, options))
        .collect::<Result<Vec<_>>>()?;
    let together = bench_collection(&files, options)?;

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
        "encode (zstd-19-long, {STEPS}): {} bytes, {:.1}% of original; encode {:.1}s, decode {:.1}s CPU",
        total.encoded,
        pct(total.encoded, total.original),
        total.encode_time.as_secs_f64(),
        total.decode_time.as_secs_f64(),
    );
    println!(
        "encode, all files as one collection: {} bytes, {:.1}% of original ({:.1}% smaller than one by one)",
        together,
        pct(together, total.original),
        100.0 - pct(together, total.encoded),
    );
    Ok(())
}

/// Encodes all files as one collection, verifies it and returns its size.
fn bench_collection(files: &[PathBuf], options: &Options) -> Result<u64> {
    let datas = files
        .iter()
        .map(|f| std::fs::read(f).with_context(|| format!("reading {}", f.display())))
        .collect::<Result<Vec<_>>>()?;
    let names: Vec<String> = (0..files.len()).map(|i| i.to_string()).collect();
    let replays: Vec<(&str, &[u8])> = names
        .iter()
        .zip(&datas)
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let encoded = encode_collection(&replays, *options)?;
    let decoded = decode_collection(&encoded)?;
    if !decoded
        .iter()
        .zip(&datas)
        .all(|(e, d)| same_replay(&e.data, d, options))
    {
        bail!("collection round trip mismatch");
    }
    Ok(encoded.len() as u64)
}

/// The last `width` characters of `name`.
fn short_name(name: &str, width: usize) -> &str {
    let skip = name.chars().count().saturating_sub(width);
    name.char_indices()
        .nth(skip)
        .map_or(name, |(i, _)| &name[i..])
}

/// Sizes for one series, encoded one by one and together.
#[derive(Debug, Default, Clone, Copy)]
struct SeriesResult {
    games: usize,
    original: u64,
    plain_zstd19: u64,
    single: u64,
    together: u64,
}

impl std::ops::AddAssign for SeriesResult {
    fn add_assign(&mut self, o: Self) {
        self.games += o.games;
        self.original += o.original;
        self.plain_zstd19 += o.plain_zstd19;
        self.single += o.single;
        self.together += o.together;
    }
}

fn bench_series(files: &[PathBuf], options: &Options) -> Result<SeriesResult> {
    let datas = files
        .iter()
        .map(|f| std::fs::read(f).with_context(|| format!("reading {}", f.display())))
        .collect::<Result<Vec<_>>>()?;
    let zstd19 = Compression::Zstd {
        level: 19,
        long_window: false,
    };
    let mut result = SeriesResult {
        games: datas.len(),
        ..Default::default()
    };
    for (file, data) in files.iter().zip(&datas) {
        let encoded = encode(data, *options)?;
        if !same_replay(&decode(&encoded)?, data, options) {
            bail!("round trip mismatch for {}", file.display());
        }
        result.original += data.len() as u64;
        result.plain_zstd19 += compress(Vec::new(), data, zstd19)?.len() as u64;
        result.single += encoded.len() as u64;
    }
    let names: Vec<String> = (0..files.len()).map(|i| i.to_string()).collect();
    let replays: Vec<(&str, &[u8])> = names
        .iter()
        .zip(&datas)
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let encoded = encode_collection(&replays, *options)?;
    if !decode_collection(&encoded)?
        .iter()
        .zip(&datas)
        .all(|(e, d)| same_replay(&e.data, d, options))
    {
        bail!("collection round trip mismatch for {}", files[0].display());
    }
    result.together = encoded.len() as u64;
    info!(series = %files[0].parent().unwrap_or(Path::new("")).display(), games = result.games, "benchmarked");
    Ok(result)
}

/// Benchmarks each subdirectory of `roots` as a series and prints totals
/// grouped by the number of games per series.
pub fn run_series(roots: &[PathBuf], options: &Options) -> Result<()> {
    let mut series = Vec::new();
    for root in roots {
        for entry in
            std::fs::read_dir(root).with_context(|| format!("listing {}", root.display()))?
        {
            let dir = entry?.path();
            if dir.is_dir() {
                let files = collect_files(std::slice::from_ref(&dir))?;
                if !files.is_empty() {
                    series.push(files);
                }
            }
        }
    }
    if series.is_empty() {
        bail!("no series found");
    }
    let results = series
        .par_iter()
        .map(|files| bench_series(files, options))
        .collect::<Result<Vec<_>>>()?;

    let mut by_games: std::collections::BTreeMap<usize, (usize, SeriesResult)> = Default::default();
    let mut total = SeriesResult::default();
    for r in &results {
        let bucket = by_games.entry(r.games.min(5)).or_default();
        bucket.0 += 1;
        bucket.1 += *r;
        total += *r;
    }
    println!(
        "{:<9} {:>7} {:>7} {:>14} {:>16} {:>16} {:>16} {:>7}",
        "games", "series", "replays", "original", "plain zstd-19", "one by one", "together", "gain"
    );
    let row = |label: String, n: usize, r: &SeriesResult| {
        println!(
            "{:<9} {:>7} {:>7} {:>14} {:>9} {:>5.1}% {:>9} {:>5.1}% {:>9} {:>5.1}% {:>6.1}%",
            label,
            n,
            r.games,
            r.original,
            r.plain_zstd19,
            pct(r.plain_zstd19, r.original),
            r.single,
            pct(r.single, r.original),
            r.together,
            pct(r.together, r.original),
            100.0 - pct(r.together, r.single),
        );
    };
    for (games, (n, r)) in &by_games {
        let label = if *games == 5 {
            "5+".to_owned()
        } else {
            games.to_string()
        };
        row(label, *n, r);
    }
    row("all".to_owned(), results.len(), &total);
    println!("all round trips verified; gain = together vs one by one");
    Ok(())
}
