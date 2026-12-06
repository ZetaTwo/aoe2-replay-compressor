//! Replays in S3-compatible object storage, one object per replay.
//!
//! Each replay is stored as a frame, compressed against the current anchor:
//! a frame stored alone, named by its id. Layout under the prefix the URL
//! names:
//!
//! ```text
//! frames/<id>   a frame; <id> is the SHA-256 of the original replay
//! anchor        the id of the current anchor, as hex
//! ```
//!
//! A frame names the anchor it was compressed against, so replacing the
//! current anchor (`put --new-anchor`, say when a new game version comes
//! out) never affects frames already stored. A real system would likely keep
//! the current anchor in its database rather than in an object.
//!
//! Reading a replay takes one GET, plus one for its anchor if not cached.
//! Storing one takes a HEAD (to skip replays already stored), a GET of the
//! anchor pointer, the anchor itself if not cached, and the PUT. The first
//! anchor pointer is created with a conditional PUT, so concurrent uploaders
//! agree on it.
//!
//! ```text
//! s3-store put s3://bucket/replays game1.aoe2record game2.aoe2record
//! s3-store put --new-anchor s3://bucket/replays new-version.aoe2record
//! s3-store get s3://bucket/replays <id> -o game.aoe2record
//! ```
//!
//! Credentials and the endpoint come from the usual environment variables:
//! `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, and for
//! S3-compatible stores such as MinIO `AWS_ENDPOINT` (and `AWS_ALLOW_HTTP=true`
//! for plain HTTP). `file:///` URLs work too, for trying it out locally.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use aoe2_replay_compressor::archive::{
    Anchor, ArchiveOptions, FrameId, decode_anchor, decode_frame, encode_frame, is_good_anchor,
    read_frame_info,
};
use clap::{Parser, Subcommand};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, PutOptions};
use url::Url;

/// Replays in S3-compatible object storage, one object per replay.
#[derive(Debug, Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Store replays and print their ids.
    Put {
        /// Where replays are stored, e.g. s3://bucket/replays.
        url: Url,
        /// The replays.
        #[arg(required = true)]
        replays: Vec<PathBuf>,
        /// Store the first new replay alone and make it the current anchor.
        #[arg(long)]
        new_anchor: bool,
    },
    /// Download and decode one replay.
    Get {
        /// Where replays are stored.
        url: Url,
        /// The replay's id.
        id: FrameId,
        /// Output file [default: <id>.aoe2record].
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Put {
            url,
            replays,
            mut new_anchor,
        } => {
            let store = ReplayStore::connect(&url)?;
            for path in replays {
                let replay = tokio::fs::read(&path)
                    .await
                    .with_context(|| format!("reading {}", path.display()))?;
                let (id, outcome) = store.put(replay, new_anchor).await?;
                if !matches!(outcome, Outcome::Duplicate) {
                    new_anchor = false;
                }
                println!("{id}  {outcome:<9}  {}", path.display());
            }
        }
        Command::Get { url, id, output } => {
            let store = ReplayStore::connect(&url)?;
            let replay = store.get(&id).await?;
            let output = output.unwrap_or_else(|| format!("{id}.aoe2record").into());
            tokio::fs::write(&output, replay)
                .await
                .with_context(|| format!("writing {}", output.display()))?;
        }
    }
    Ok(())
}

/// What [`ReplayStore::put`] did.
#[derive(Debug)]
enum Outcome {
    /// The replay was already stored.
    Duplicate,
    /// Stored alone, as the current anchor.
    Anchor,
    /// Stored compressed against the current anchor.
    Stored,
    /// Stored alone: no anchor yet and a poor one itself, or another
    /// uploader set the first anchor at the same time.
    Alone,
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(match self {
            Self::Duplicate => "duplicate",
            Self::Anchor => "anchor",
            Self::Stored => "stored",
            Self::Alone => "alone",
        })
    }
}

struct ReplayStore {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
    options: ArchiveOptions,
    /// Decoded anchors, so each is fetched once.
    anchors: Mutex<HashMap<FrameId, Anchor>>,
}

impl ReplayStore {
    /// Connects to the store `url` names, configured from the environment.
    fn connect(url: &Url) -> Result<Self> {
        let (store, prefix) = object_store::parse_url_opts(url, std::env::vars())
            .with_context(|| format!("connecting to {url}"))?;
        Ok(Self {
            store: store.into(),
            prefix,
            options: ArchiveOptions::default(),
            anchors: Mutex::new(HashMap::new()),
        })
    }

    fn frame_path(&self, id: &FrameId) -> Path {
        self.prefix.clone().join("frames").join(id.to_string())
    }

    fn anchor_pointer(&self) -> Path {
        self.prefix.clone().join("anchor")
    }

    /// The anchor frame `id`, from the cache or the store.
    async fn anchor(&self, id: &FrameId) -> Result<Anchor> {
        if let Some(anchor) = self.anchors.lock().unwrap().get(id) {
            return Ok(anchor.clone());
        }
        let frame = self.store.get(&self.frame_path(id)).await?.bytes().await?;
        // Decoding is CPU-bound: keep it off the async workers.
        let anchor = tokio::task::spawn_blocking(move || decode_anchor(&frame)).await??;
        self.anchors.lock().unwrap().insert(*id, anchor.clone());
        Ok(anchor)
    }

    /// The current anchor, if one has been stored.
    async fn current_anchor(&self) -> Result<Option<Anchor>> {
        let pointer = match self.store.get(&self.anchor_pointer()).await {
            Ok(result) => result.bytes().await?,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let id: FrameId = std::str::from_utf8(&pointer)?.trim().parse()?;
        Ok(Some(self.anchor(&id).await?))
    }

    /// Stores a replay unless it is already stored. With `new_anchor`, the
    /// replay is stored alone and becomes the current anchor.
    async fn put(&self, replay: Vec<u8>, new_anchor: bool) -> Result<(FrameId, Outcome)> {
        let id = FrameId::of(&replay);
        let path = self.frame_path(&id);
        match self.store.head(&path).await {
            Ok(_) => return Ok((id, Outcome::Duplicate)),
            Err(object_store::Error::NotFound { .. }) => {}
            Err(error) => return Err(error.into()),
        }

        let anchor = match new_anchor {
            true => None,
            false => self.current_anchor().await?,
        };
        let options = self.options;
        let reference = anchor.clone();
        let (frame, good) = tokio::task::spawn_blocking(move || {
            let frame = encode_frame(&replay, &options, reference.as_ref())?;
            Ok::<_, aoe2_replay_compressor::Error>((frame, is_good_anchor(&replay)))
        })
        .await??;
        let as_anchor = frame.anchor();
        self.store.put(&path, frame.into_bytes().into()).await?;
        if anchor.is_some() {
            return Ok((id, Outcome::Stored));
        }

        // Set the anchor pointer after the frame is stored, so it never names
        // a missing frame. The first anchor is created only if absent, so
        // concurrent uploaders agree on it; a new anchor replaces it.
        let mode = match (new_anchor, good) {
            (true, _) => PutMode::Overwrite,
            (false, true) => PutMode::Create,
            (false, false) => return Ok((id, Outcome::Alone)),
        };
        let pointer = id.to_string().into_bytes();
        match self
            .store
            .put_opts(
                &self.anchor_pointer(),
                pointer.into(),
                PutOptions::from(mode),
            )
            .await
        {
            Ok(_) => {
                let as_anchor = as_anchor.expect("stored alone");
                self.anchors.lock().unwrap().insert(id, as_anchor);
                Ok((id, Outcome::Anchor))
            }
            Err(object_store::Error::AlreadyExists { .. }) => Ok((id, Outcome::Alone)),
            Err(error) => Err(error.into()),
        }
    }

    /// Downloads and decodes a replay.
    async fn get(&self, id: &FrameId) -> Result<Vec<u8>> {
        let frame = self
            .store
            .get(&self.frame_path(id))
            .await
            .with_context(|| format!("fetching replay {id}"))?
            .bytes()
            .await?;
        let anchor = match read_frame_info(&frame)?.reference {
            Some(reference) => Some(self.anchor(&reference).await?),
            None => None,
        };
        let replay =
            tokio::task::spawn_blocking(move || decode_frame(&frame, anchor.as_ref())).await??;
        Ok(replay)
    }
}
