//! Round-trip report: encodes and decodes every replay and, where the result
//! differs, names the first section that differs and where.
//!
//! Inputs are replay files, `.zip` archives of replays (as in the aoe2rec
//! corpus) and directories of either (not recursive). Replays without the end
//! marker (padded fakes) are skipped.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aoe2_replay_compressor::internals::{inflate_header, reencode};
use aoe2_replay_compressor::replay::{self, END_MARKER};
use aoe2_replay_compressor::{Compression, HeaderMode, Options, content_sha256, decode, encode};
use rayon::prelude::*;

/// Where a decoded replay first differs from its original.
#[derive(Debug, Default)]
struct Report {
    /// Replay name, `archive.zip/entry` for archive members.
    name: String,
    /// The first difference, or the error that stopped the round trip.
    problem: Option<String>,
    chapters: usize,
    /// Chapters whose header is stored raw because it does not inflate.
    raw_headers: usize,
    /// Chapters with bytes after their last framed command.
    tails: usize,
    /// Bytes after the last chapter.
    trailing: usize,
}

/// Counts of what was checked.
#[derive(Debug, Default)]
struct Totals {
    replays: usize,
    fakes: usize,
    unreadable: Vec<String>,
}

/// Runs the report and returns whether every replay that could be read
/// round-tripped.
pub fn run(paths: &[PathBuf], headers: HeaderMode, verbose: bool) -> Result<bool> {
    // The compression level does not affect correctness; a fast one keeps
    // whole-corpus runs short.
    let options = Options::new(Compression::Zstd {
        level: 3,
        long_window: false,
    })
    .with_headers(headers);
    let inputs = collect(paths)?;
    let results: Vec<(Vec<Report>, Totals)> = inputs
        .par_iter()
        .map(|path| check_input(path, &options))
        .collect();

    let mut totals = Totals::default();
    let mut reports = Vec::new();
    for (r, t) in results {
        reports.extend(r);
        totals.replays += t.replays;
        totals.fakes += t.fakes;
        totals.unreadable.extend(t.unreadable);
    }
    reports.sort_by(|a, b| a.name.cmp(&b.name));

    let failed: Vec<&Report> = reports.iter().filter(|r| r.problem.is_some()).collect();
    for report in &reports {
        if let Some(problem) = &report.problem {
            println!("FAIL {}: {problem}", report.name);
        } else if verbose {
            println!("ok   {}", report.name);
        }
    }
    for archive in &totals.unreadable {
        println!("SKIP {archive}: unreadable archive");
    }
    let sum = |f: fn(&Report) -> usize| reports.iter().map(f).sum::<usize>();
    let with = |f: fn(&Report) -> usize| reports.iter().filter(|r| f(r) > 0).count();
    println!(
        "{} replays: {} round-trip{}, {} fail; {} fakes skipped, {} unreadable archives",
        totals.replays,
        totals.replays - failed.len(),
        if headers == HeaderMode::Redeflate {
            " (same content)"
        } else {
            " exactly"
        },
        failed.len(),
        totals.fakes,
        totals.unreadable.len(),
    );
    println!(
        "{} chapters: {} headers stored raw, {} with unframed tails; {} replays with trailing bytes",
        sum(|r| r.chapters),
        sum(|r| r.raw_headers),
        sum(|r| r.tails),
        with(|r| r.trailing),
    );
    // Unreadable archives are listed above but are not round-trip failures.
    Ok(failed.is_empty())
}

/// Files, archives and the files and archives directly inside directories.
pub(crate) fn collect(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut inputs = Vec::new();
    for path in paths {
        if path.is_dir() {
            for entry in
                std::fs::read_dir(path).with_context(|| format!("listing {}", path.display()))?
            {
                let p = entry?.path();
                if is_replay(&p) || is_zip(&p) {
                    inputs.push(p);
                }
            }
        } else {
            inputs.push(path.clone());
        }
    }
    inputs.sort();
    Ok(inputs)
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

fn is_replay(path: &Path) -> bool {
    has_extension(path, "aoe2record")
}

pub(crate) fn is_zip(path: &Path) -> bool {
    has_extension(path, "zip")
}

fn check_input(path: &Path, options: &Options) -> (Vec<Report>, Totals) {
    let mut totals = Totals::default();
    let mut replays = Vec::new();
    if is_zip(path) {
        match read_zip(path) {
            Ok(entries) => replays = entries,
            Err(error) => totals
                .unreadable
                .push(format!("{} ({error:#})", path.display())),
        }
    } else {
        match std::fs::read(path) {
            Ok(data) => replays.push((path.display().to_string(), data)),
            Err(error) => totals
                .unreadable
                .push(format!("{} ({error})", path.display())),
        }
    }
    let mut reports = Vec::new();
    for (name, data) in replays {
        if !data.ends_with(&END_MARKER) {
            totals.fakes += 1;
            continue;
        }
        totals.replays += 1;
        reports.push(check(name, &data, options));
    }
    (reports, totals)
}

/// The `.aoe2record` members of an archive.
pub(crate) fn read_zip(path: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let member = entry.name()?.into_owned();
        if !entry.is_file() || !is_replay(Path::new(&member)) {
            continue;
        }
        let name = format!("{}/{member}", path.display());
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        out.push((name, data));
    }
    Ok(out)
}

fn check(name: String, data: &[u8], options: &Options) -> Report {
    let parsed = replay::parse(data);
    let mut report = Report {
        chapters: parsed.chapters.len(),
        raw_headers: parsed
            .chapters
            .iter()
            .filter(|c| inflate_header(c.zheader).is_none())
            .count(),
        tails: parsed
            .chapters
            .iter()
            .filter(|c| !c.tail.is_empty())
            .count(),
        trailing: parsed.trailing.len(),
        name,
        problem: None,
    };
    let content = options.headers == HeaderMode::Redeflate;
    report.problem = match reencode(data, options) {
        Err(error) => Some(format!("re-encoding failed: {error}")),
        Ok(rebuilt) => {
            let same = if content {
                content_sha256(&rebuilt) == content_sha256(data)
            } else {
                rebuilt == data
            };
            if same {
                // The body round-trips; check compression and verification too.
                encode(data, *options)
                    .and_then(|encoded| decode(&encoded))
                    .err()
                    .map(|error| format!("encode/decode failed: {error}"))
            } else {
                Some(first_difference(data, &rebuilt, content))
            }
        }
    };
    report
}

/// Offset of `part` within `file`, which it must be a slice of.
fn offset(file: &[u8], part: &[u8]) -> usize {
    part.as_ptr() as usize - file.as_ptr() as usize
}

fn first_mismatch(a: &[u8], b: &[u8]) -> usize {
    a.iter()
        .zip(b)
        .position(|(x, y)| x != y)
        .unwrap_or(a.len().min(b.len()))
}

/// Names the first section where `rebuilt` differs from `original`. With
/// `content`, headers are compared inflated and chapter offsets are ignored.
fn first_difference(original: &[u8], rebuilt: &[u8], content: bool) -> String {
    let (a, b) = (replay::parse(original), replay::parse(rebuilt));
    if a.chapters.len() != b.chapters.len() {
        return format!(
            "{} chapters instead of {}",
            b.chapters.len(),
            a.chapters.len()
        );
    }
    for (i, (ca, cb)) in a.chapters.iter().zip(&b.chapters).enumerate() {
        if !content && (ca.header_end, ca.next_chapter) != (cb.header_end, cb.next_chapter) {
            return format!(
                "chapter {i} offsets: header end {:#x}, next {:#x} instead of {:#x}, {:#x}",
                cb.header_end, cb.next_chapter, ca.header_end, ca.next_chapter
            );
        }
        let (ha, hb) = if content {
            (inflate_header(ca.zheader), inflate_header(cb.zheader))
        } else {
            (None, None)
        };
        match (ha, hb) {
            (Some(ha), Some(hb)) if ha != hb => {
                return format!(
                    "chapter {i} header: inflated bytes differ at {:#x} ({} vs {} bytes)",
                    first_mismatch(&ha, &hb),
                    hb.len(),
                    ha.len()
                );
            }
            (Some(_), Some(_)) => {}
            _ if ca.zheader != cb.zheader => {
                return format!(
                    "chapter {i} header: bytes differ at file offset {:#x}",
                    offset(original, ca.zheader) + first_mismatch(ca.zheader, cb.zheader)
                );
            }
            _ => {}
        }
        for (j, (xa, xb)) in ca.commands.iter().zip(&cb.commands).enumerate() {
            if xa != xb {
                return format!(
                    "chapter {i} command {j} ({}): differs at file offset {:#x}",
                    xa.kind.name(),
                    offset(original, xa.payload) + first_mismatch(xa.payload, xb.payload)
                );
            }
        }
        if ca.commands.len() != cb.commands.len() {
            return format!(
                "chapter {i}: {} commands instead of {}",
                cb.commands.len(),
                ca.commands.len()
            );
        }
        if ca.tail != cb.tail {
            return format!(
                "chapter {i} tail: differs at file offset {:#x}",
                offset(original, ca.tail) + first_mismatch(ca.tail, cb.tail)
            );
        }
    }
    if a.trailing != b.trailing {
        return format!(
            "trailing bytes: differ at file offset {:#x}",
            offset(original, a.trailing) + first_mismatch(a.trailing, b.trailing)
        );
    }
    format!(
        "bytes differ at file offset {:#x}",
        first_mismatch(original, rebuilt)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// One chapter with a raw header and two syncs, ending with the marker.
    fn replay(header: &[u8], sync: u32) -> Vec<u8> {
        let commands = [le(&[2, 1, 2, sync]), END_MARKER.to_vec()].concat();
        let header_end = 8 + header.len() as u32;
        [le(&[header_end, 0]), header.to_vec(), commands].concat()
    }

    #[test]
    fn names_the_first_differing_section() {
        let a = replay(b"head", 7);
        let b = replay(b"heaD", 7);
        assert_eq!(
            first_difference(&a, &b, false),
            "chapter 0 header: bytes differ at file offset 0xb"
        );
        let c = replay(b"head", 8);
        assert_eq!(
            first_difference(&a, &c, false),
            "chapter 0 command 1 (sync): differs at file offset 0x18"
        );
    }

    #[test]
    fn reports_a_clean_round_trip() {
        let report = check("r".into(), &replay(b"head", 7), &Options::default());
        assert!(report.problem.is_none(), "{:?}", report.problem);
        assert_eq!(
            (report.chapters, report.raw_headers, report.tails),
            (1, 1, 0)
        );
    }
}
