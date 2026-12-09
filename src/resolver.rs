//! Discovery seam.
//!
//! A resolver turns a TMDB identity into torrent *candidates*. It runs at
//! ingestion, never at playback: by the time a client asks for bytes, the
//! engine only needs the stored magnet/`.torrent` on the source row.
//!
//! Phase A ships this interface with no network adapter. Option 3 (curated)
//! uses `catalog/seed.json` and admin import; a REST or RSS adapter can be
//! dropped in later without touching playback, the matcher, or the reviewer.
//!
//! DHT is deliberately *not* a resolver: it cannot search by title, only answer
//! "who has infohash X?" once something else has produced the infohash.

#![allow(dead_code)]

use std::future::Future;
use std::pin::Pin;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::catalog::{MEDIA_MOVIE, MEDIA_TV};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What we ask a resolver for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchQuery {
    pub tmdb_id: Option<i64>,
    #[serde(default = "default_movie")]
    pub media_type: String,
    pub title: String,
    pub year: Option<i64>,
    /// TV only.
    pub season: Option<i64>,
    /// TV only. `None` means "a season pack is acceptable".
    pub episode: Option<i64>,
}

impl SearchQuery {
    pub fn movie(tmdb_id: Option<i64>, title: impl Into<String>, year: Option<i64>) -> Self {
        Self {
            tmdb_id,
            media_type: MEDIA_MOVIE.to_string(),
            title: title.into(),
            year,
            season: None,
            episode: None,
        }
    }

    pub fn tv(
        tmdb_id: Option<i64>,
        title: impl Into<String>,
        year: Option<i64>,
        season: i64,
        episode: Option<i64>,
    ) -> Self {
        Self {
            tmdb_id,
            media_type: MEDIA_TV.to_string(),
            title: title.into(),
            year,
            season: Some(season),
            episode,
        }
    }
}

fn default_movie() -> String {
    MEDIA_MOVIE.to_string()
}

/// A normalized search result. Every adapter produces this shape, so the
/// matcher and reviewer never care where a candidate came from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    /// Raw release name, e.g. `The.Matrix.1999.1080p.BluRay`.
    pub name: String,
    /// Magnet URI or URL to a `.torrent` file, exactly what the engine stores.
    pub source_url: String,
    pub infohash: Option<String>,
    pub size_bytes: Option<i64>,
    pub seeders: Option<u32>,
    /// Soft popularity signal from the source, when it has one
    /// (archive.org downloads, tracker swarm size).
    pub popularity: Option<u32>,
    pub quality: Option<String>,
    /// `"curated"`, `"rest"`, `"rss"`, ...
    pub provenance: String,
}

impl Candidate {
    pub fn is_usable(&self) -> bool {
        !self.source_url.trim().is_empty()
    }
}

/// Implement this to add an index. `search` is the only required method.
pub trait Resolver: Send + Sync {
    fn name(&self) -> &'static str;
    fn search<'a>(&'a self, query: &'a SearchQuery) -> BoxFuture<'a, Result<Vec<Candidate>>>;
}
