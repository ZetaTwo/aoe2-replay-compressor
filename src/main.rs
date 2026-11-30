//! Command-line interface for the AoE2:DE replay compressor.

mod bench;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use aoe2_replay_compressor::replay::{self, CommandKind};
use aoe2_replay_compressor::{Compression, Options, decode, encode, hex, read_header};
use clap::{Parser, Subcommand};
use tracing::info;
use tracing_subscriber::EnvFilter;

/// Losslessly re-encode Age of Empires II: DE replays for better compression.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    /// Increase log verbosity (-v info, -vv debug, -vvv trace). RUST_LOG overrides.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Compressor {
    /// zstd: fast to decode.
    Zstd,
    /// xz with the extreme preset: smaller, slower.
    Xz,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Re-encode and compress a replay.
    Encode {
        /// Input .aoe2record file.
        input: PathBuf,
        /// Output file [default: <input>.a2rc].
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Body compressor.
        #[arg(short, long, value_enum, default_value_t = Compressor::Zstd)]
        compressor: Compressor,
        /// Compression level [default: 19 for zstd (1-22), 9 for xz (0-9)].
        #[arg(short, long)]
        level: Option<u32>,
        /// Disable zstd long-distance matching.
        #[arg(long)]
        no_long: bool,
        /// Keep chapter headers as raw deflate instead of inflating them.
        #[arg(long)]
        no_inflate: bool,
        /// Store payload streams without delta/column transforms.
        #[arg(long)]
        no_delta: bool,
        /// Overwrite the output if it exists.
        #[arg(short, long)]
        force: bool,
    },
    /// Decode a re-encoded replay back to the original bytes.
    Decode {
        /// Input .a2rc file.
        input: PathBuf,
        /// Output file [default: <input> without .a2rc].
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Overwrite the output if it exists.
        #[arg(short, long)]
        force: bool,
    },
    /// Show the structure of a replay or re-encoded file.
    Inspect {
        /// A .aoe2record or .a2rc file.
        input: PathBuf,
    },
    /// Compare compression of plain and re-encoded replays.
    Bench {
        /// Replay files or directories containing them.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    match cli.command {
        Command::Encode {
            input,
            output,
            compressor,
            level,
            no_long,
            no_inflate,
            no_delta,
            force,
        } => {
            let output = output.unwrap_or_else(|| append_extension(&input, "a2rc"));
            let data = read(&input)?;
            let compression = match compressor {
                Compressor::Zstd => {
                    let level = level.unwrap_or(19);
                    if !(1..=22).contains(&level) {
                        bail!("zstd level must be 1-22");
                    }
                    Compression::Zstd {
                        level: i32::try_from(level)?,
                        long_window: !no_long,
                    }
                }
                Compressor::Xz => {
                    let level = level.unwrap_or(9);
                    if level > 9 {
                        bail!("xz level must be 0-9");
                    }
                    Compression::Xz { level }
                }
            };
            let options = Options {
                compression,
                inflate_headers: !no_inflate,
                delta_streams: !no_delta,
            };
            let encoded = encode(&data, options).context("encoding")?;
            write(&output, &encoded, force)?;
            info!(
                input = %input.display(),
                output = %output.display(),
                original = data.len(),
                encoded = encoded.len(),
                "encoded"
            );
        }
        Command::Decode {
            input,
            output,
            force,
        } => {
            let output = output.unwrap_or_else(|| default_decode_path(&input));
            let decoded = decode(&read(&input)?).context("decoding")?;
            write(&output, &decoded, force)?;
            info!(input = %input.display(), output = %output.display(), size = decoded.len(), "decoded");
        }
        Command::Inspect { input } => inspect(&read(&input)?)?,
        Command::Bench { paths } => bench::run(&paths)?,
    }
    Ok(())
}

fn init_logging(verbose: u8) {
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("reading {}", path.display()))
}

fn write(path: &Path, data: &[u8], force: bool) -> Result<()> {
    if !force && path.exists() {
        bail!("{} exists; use --force to overwrite", path.display());
    }
    std::fs::write(path, data).with_context(|| format!("writing {}", path.display()))
}

fn append_extension(path: &Path, ext: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(ext);
    name.into()
}

fn default_decode_path(input: &Path) -> PathBuf {
    if input.extension().is_some_and(|e| e == "a2rc") {
        input.with_extension("")
    } else {
        append_extension(input, "aoe2record")
    }
}

fn inspect(data: &[u8]) -> Result<()> {
    if let Ok(header) = read_header(data) {
        println!("re-encoded replay");
        println!("  format version: {}", header.version);
        println!("  flags:          {:#04x}", header.flags);
        let codec = match header.compression {
            0 => "zstd",
            1 => "xz",
            _ => "unknown",
        };
        println!("  compression:    {codec}");
        println!("  original size:  {}", header.original_len);
        println!("  original sha256 {}", hex(&header.sha256));
        println!("  encoded size:   {}", data.len());
        return Ok(());
    }

    let parsed = replay::parse(data);
    println!(
        "replay: {} bytes, {} chapter(s)",
        data.len(),
        parsed.chapters.len()
    );
    let mut totals: BTreeMap<CommandKind, (u64, u64)> = BTreeMap::new();
    for (i, chapter) in parsed.chapters.iter().enumerate() {
        println!(
            "  chapter {i}: header {} bytes, {} commands, tail {} bytes, next at {:#x}",
            chapter.zheader.len(),
            chapter.commands.len(),
            chapter.tail.len(),
            chapter.next_chapter
        );
        for command in &chapter.commands {
            let entry = totals.entry(command.kind).or_default();
            entry.0 += 1;
            entry.1 += command.original_len() as u64;
        }
    }
    println!("  {:<10} {:>10} {:>12}", "kind", "count", "bytes");
    for (kind, (count, bytes)) in &totals {
        println!("  {:<10} {:>10} {:>12}", kind.name(), count, bytes);
    }
    if !parsed.trailing.is_empty() {
        println!("  trailing unparsed bytes: {}", parsed.trailing.len());
    }
    Ok(())
}
