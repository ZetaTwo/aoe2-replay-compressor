//! The `archive` subcommands.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use aoe2_replay_compressor::HeaderMode;
use aoe2_replay_compressor::archive::{Archive, ArchiveOptions, ArchiveReader, FrameId};
use tracing::info;

use crate::roundtrip::{collect, is_zip, read_zip};

/// Replays encoded per [`Archive::append_all`] call: bounds memory use.
const BATCH: usize = 64;

/// Appends replays to `path`, creating it if needed, and prints their ids.
/// With `new_anchor`, the first replay starts a new anchor.
pub fn add(
    path: &Path,
    inputs: &[PathBuf],
    options: ArchiveOptions,
    new_anchor: bool,
    seal: bool,
) -> Result<()> {
    let mut archive = if path.exists() {
        Archive::open(path, options)
    } else {
        Archive::create(path, options)
    }
    .with_context(|| format!("opening {}", path.display()))?;
    let before = archive.entries().len();
    let mut new_anchor = new_anchor;

    let mut batch: Vec<(String, Vec<u8>)> = Vec::new();
    let mut flush = |archive: &mut Archive, batch: &mut Vec<(String, Vec<u8>)>| -> Result<()> {
        let mut ids = Vec::new();
        let mut rest = &batch[..];
        if new_anchor && let Some(((_, first), others)) = batch.split_first() {
            ids.push(archive.append_anchor(first).context("appending")?);
            new_anchor = false;
            rest = others;
        }
        let refs: Vec<&[u8]> = rest.iter().map(|(_, data)| data.as_slice()).collect();
        ids.extend(archive.append_all(&refs).context("appending")?);
        for ((name, _), id) in batch.iter().zip(ids) {
            println!("{id}  {name}");
        }
        batch.clear();
        Ok(())
    };
    for input in collect(inputs)? {
        if is_zip(&input) {
            batch.extend(read_zip(&input).with_context(|| format!("reading {}", input.display()))?);
        } else {
            batch.push((input.display().to_string(), crate::read(&input)?));
        }
        if batch.len() >= BATCH {
            flush(&mut archive, &mut batch)?;
        }
    }
    flush(&mut archive, &mut batch)?;

    let added = archive.entries().len() - before;
    info!(added, total = archive.entries().len(), "appended");
    if seal {
        archive.finish().context("sealing")?;
    } else {
        eprintln!("not sealed; run `archive seal` when done appending");
    }
    Ok(())
}

/// Writes the index of `path`.
pub fn seal(path: &Path) -> Result<()> {
    Archive::open(path, ArchiveOptions::default())
        .and_then(Archive::finish)
        .with_context(|| format!("sealing {}", path.display()))
}

/// Prints the frames of `path`.
pub fn list(path: &Path) -> Result<()> {
    let reader = reader(path)?;
    let entries = reader.entries();
    let mut users = std::collections::HashMap::new();
    for reference in entries.iter().filter_map(|e| e.reference) {
        *users.entry(reference).or_insert(0) += 1;
    }
    println!(
        "{:<64}  {:>10}  {:>10}  {:>10}  role",
        "id", "original", "stored", "build"
    );
    for entry in entries {
        let role = match (users.get(&entry.id), entry.reference) {
            (Some(n), _) => format!("anchor of {n}"),
            (None, Some(reference)) => format!("-> {}", &reference.to_string()[..12]),
            (None, None) => "alone".to_owned(),
        };
        let build = entry
            .build
            .map_or_else(|| "?".to_owned(), |b| b.to_string());
        println!(
            "{}  {:>10}  {:>10}  {build:>10}  {role}",
            entry.id, entry.original_len, entry.len
        );
    }
    let original: u64 = entries.iter().map(|e| e.original_len).sum();
    let stored = std::fs::metadata(path)?.len();
    println!(
        "{} replays, {original} bytes stored in {stored} ({:.1}%)",
        entries.len(),
        100.0 * stored as f64 / original.max(1) as f64
    );
    Ok(())
}

/// Decodes the replay `id` (or a unique prefix of it) from `path`.
pub fn get(path: &Path, id: &str, output: Option<PathBuf>, force: bool) -> Result<()> {
    let reader = reader(path)?;
    let id = resolve(&reader, id)?;
    let replay = reader.get(&id).with_context(|| format!("decoding {id}"))?;
    let output = output.unwrap_or_else(|| PathBuf::from(format!("{id}.aoe2record")));
    crate::write(&output, &replay, force)?;
    info!(output = %output.display(), size = replay.len(), "decoded");
    Ok(())
}

fn reader(path: &Path) -> Result<ArchiveReader<File>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    ArchiveReader::new(file).with_context(|| format!("reading {}", path.display()))
}

fn resolve(reader: &ArchiveReader<File>, prefix: &str) -> Result<FrameId> {
    let prefix = prefix.to_ascii_lowercase();
    let mut matches = reader
        .entries()
        .iter()
        .map(|e| e.id)
        .filter(|id| id.to_string().starts_with(&prefix));
    match (matches.next(), matches.next()) {
        (Some(id), None) => Ok(id),
        (None, _) => bail!("no replay with id {prefix}"),
        (Some(_), Some(_)) => bail!("id prefix {prefix} is ambiguous"),
    }
}

/// Archive options from the command line.
pub fn options(headers: HeaderMode, level: i32) -> Result<ArchiveOptions> {
    if !(1..=22).contains(&level) {
        bail!("zstd level must be 1-22");
    }
    Ok(ArchiveOptions::default()
        .with_headers(headers)
        .with_level(level))
}
