//! Command-line interface for the AoE2:DE replay compressor.

mod archive_cmd;
mod bench;
mod roundtrip;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use aoe2_replay_compressor::replay::{self, CommandKind};
use aoe2_replay_compressor::{
    Compression, HeaderMode, Options, decode_collection, encode_collection, read_index,
};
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

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Headers {
    /// Keep the original deflate bytes.
    Raw,
    /// Inflate, keeping preflate data to restore the exact original bytes.
    Preflate,
    /// Inflate and deflate again on decode; same content, different bytes.
    Redeflate,
}

impl From<Headers> for HeaderMode {
    fn from(headers: Headers) -> Self {
        match headers {
            Headers::Raw => Self::Raw,
            Headers::Preflate => Self::Preflate,
            Headers::Redeflate => Self::Redeflate,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Re-encode and compress one replay, or several together into one file.
    ///
    /// Games that share content, like the games of one series, compress much
    /// better together.
    Encode {
        /// Input .aoe2record files.
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Output file [default with one input: <input>.a2rc; required with several].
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
        /// How to store chapter headers. `redeflate` is smaller but decodes to
        /// replays whose headers are compressed differently (same content).
        #[arg(long, value_enum, default_value_t = Headers::Preflate)]
        headers: Headers,
        /// Overwrite the output if it exists.
        #[arg(short, long)]
        force: bool,
    },
    /// Decode a re-encoded file back to the original replays.
    Decode {
        /// Input .a2rc file.
        input: PathBuf,
        /// Output file for a single replay, or directory for several
        /// [default: <input> without .a2rc].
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
    /// Encode and decode replays and report where any differs from its original.
    ///
    /// Takes replay files, .zip archives of replays (as in the aoe2rec corpus)
    /// and directories of either. Also counts chapters whose headers or
    /// commands could not be parsed, which still round-trip but compress worse.
    Roundtrip {
        /// Replay files, .zip archives or directories containing them.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// How to store chapter headers; `redeflate` compares content.
        #[arg(long, value_enum, default_value_t = Headers::Preflate)]
        headers: Headers,
        /// List every replay, not only failures.
        #[arg(long)]
        all: bool,
    },
    /// Compare compression of plain and re-encoded replays.
    Bench {
        /// Replay files or directories containing them.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Treat each subdirectory of the given directories as one series and
        /// compare encoding its games one by one with encoding them together.
        #[arg(long)]
        series: bool,
        /// How to store chapter headers.
        #[arg(long, value_enum, default_value_t = Headers::Preflate)]
        headers: Headers,
    },
    /// Store replays in an append-only archive, each readable on its own.
    ///
    /// Replays are compressed against an anchor, an earlier replay stored
    /// alone, which saves about 30% over compressing each alone.
    #[command(subcommand)]
    Archive(ArchiveCommand),
}

#[derive(Debug, Subcommand)]
enum ArchiveCommand {
    /// Append replays to an archive, creating it if needed, and print their ids.
    Add {
        /// The archive (.a2ra).
        archive: PathBuf,
        /// Replay files, .zip archives of replays, or directories containing them.
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// zstd level (1-22) for new replays.
        #[arg(short, long, default_value_t = 19)]
        level: i32,
        /// How to store chapter headers of new replays. `redeflate` decodes to
        /// replays whose headers are compressed differently (same content).
        #[arg(long, value_enum, default_value_t = Headers::Redeflate)]
        headers: Headers,
        /// Store the first replay alone as a new anchor, which later replays
        /// are compressed against (by default, the archive's current anchor),
        /// for example when a new game version comes out.
        #[arg(long)]
        new_anchor: bool,
        /// Seal the archive afterwards.
        #[arg(long)]
        seal: bool,
    },
    /// Seal an archive: write the index that readers use.
    Seal {
        /// The archive (.a2ra).
        archive: PathBuf,
    },
    /// List the replays in an archive.
    List {
        /// The archive (.a2ra).
        archive: PathBuf,
    },
    /// Decode one replay from an archive.
    Get {
        /// The archive (.a2ra).
        archive: PathBuf,
        /// The replay's id, or a unique prefix of it.
        id: String,
        /// Output file [default: <id>.aoe2record].
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Overwrite the output if it exists.
        #[arg(short, long)]
        force: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    match cli.command {
        Command::Encode {
            inputs,
            output,
            compressor,
            level,
            no_long,
            headers,
            force,
        } => {
            let output = match (output, inputs.as_slice()) {
                (Some(output), _) => output,
                (None, [input]) => append_extension(input, "a2rc"),
                (None, _) => bail!("--output is required when encoding several replays"),
            };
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
            let options = Options::new(compression).with_headers(headers.into());
            let replays = read_replays(&inputs)?;
            let refs: Vec<(&str, &[u8])> = replays
                .iter()
                .map(|(name, data)| (name.as_str(), data.as_slice()))
                .collect();
            let encoded = encode_collection(&refs, options).context("encoding")?;
            write(&output, &encoded, force)?;
            info!(
                replays = replays.len(),
                output = %output.display(),
                original = replays.iter().map(|(_, d)| d.len()).sum::<usize>(),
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
            let entries = decode_collection(&read(&input)?).context("decoding")?;
            if let [entry] = entries.as_slice() {
                write(&output, &entry.data, force)?;
                info!(output = %output.display(), size = entry.data.len(), "decoded");
            } else {
                std::fs::create_dir_all(&output)
                    .with_context(|| format!("creating {}", output.display()))?;
                for (i, entry) in entries.iter().enumerate() {
                    let path = output.join(entry_file_name(&entry.name, i)?);
                    write(&path, &entry.data, force)?;
                    info!(output = %path.display(), size = entry.data.len(), "decoded");
                }
            }
        }
        Command::Inspect { input } => inspect(&read(&input)?)?,
        Command::Roundtrip {
            paths,
            headers,
            all,
        } => {
            if !roundtrip::run(&paths, headers.into(), all)? {
                bail!("some replays did not round-trip");
            }
        }
        Command::Bench {
            paths,
            series,
            headers,
        } => {
            let options = Options::default().with_headers(headers.into());
            if series {
                bench::run_series(&paths, &options)?;
            } else {
                bench::run(&paths, &options)?;
            }
        }
        Command::Archive(command) => match command {
            ArchiveCommand::Add {
                archive,
                inputs,
                level,
                headers,
                new_anchor,
                seal,
            } => {
                let options = archive_cmd::options(headers.into(), level)?;
                archive_cmd::add(&archive, &inputs, options, new_anchor, seal)?;
            }
            ArchiveCommand::Seal { archive } => archive_cmd::seal(&archive)?,
            ArchiveCommand::List { archive } => archive_cmd::list(&archive)?,
            ArchiveCommand::Get {
                archive,
                id,
                output,
                force,
            } => archive_cmd::get(&archive, &id, output, force)?,
        },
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

/// Reads the inputs, named by their file names, which must be unique.
fn read_replays(inputs: &[PathBuf]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut seen = std::collections::HashSet::new();
    inputs
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .with_context(|| format!("{} has no UTF-8 file name", path.display()))?;
            if !seen.insert(name.to_owned()) {
                bail!("two inputs are named {name}");
            }
            Ok((name.to_owned(), read(path)?))
        })
        .collect()
}

/// A safe file name for an entry: its stored name if that is a plain file
/// name, otherwise an error; unnamed entries get a numbered name.
fn entry_file_name(name: &str, index: usize) -> Result<String> {
    if name.is_empty() {
        return Ok(format!("replay-{}.aoe2record", index + 1));
    }
    let plain =
        Path::new(name).file_name().is_some_and(|n| n == name) && !name.contains(['/', '\\', '\0']);
    if !plain {
        bail!("refusing to write entry with unsafe name {name:?}");
    }
    Ok(name.to_owned())
}

/// Lowercase hex encoding.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn default_decode_path(input: &Path) -> PathBuf {
    if input.extension().is_some_and(|e| e == "a2rc") {
        input.with_extension("")
    } else {
        append_extension(input, "aoe2record")
    }
}

fn inspect(data: &[u8]) -> Result<()> {
    if let Ok(index) = read_index(data) {
        let codec = index.codec.name();
        let original: u64 = index.entries.iter().map(|e| e.original_len).sum();
        println!(
            "re-encoded file: format {}, {codec}, {}, {} replay(s), {} bytes ({:.1}% of {original})",
            index.format_version,
            if index.exact {
                "exact"
            } else {
                "headers re-deflated"
            },
            index.entries.len(),
            data.len(),
            100.0 * data.len() as f64 / original.max(1) as f64
        );
        for entry in &index.entries {
            println!(
                "  {:<50} {:>10} bytes  sha256 {}",
                entry.name,
                entry.original_len,
                hex(&entry.sha256)
            );
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_names_cannot_escape_the_output_directory() {
        assert_eq!(
            entry_file_name("g1.aoe2record", 0).unwrap(),
            "g1.aoe2record"
        );
        assert_eq!(entry_file_name("", 2).unwrap(), "replay-3.aoe2record");
        for bad in ["../x", "a/b", "/etc/passwd", "..", ".", "a\\b", "nul\0"] {
            assert!(entry_file_name(bad, 0).is_err(), "{bad:?} accepted");
        }
    }
}
