//! archive.org resolver.
//!
//! The first real adapter behind `resolver::Resolver`. It searches the Internet
//! Archive's public collections by title and returns each item's `.torrent`
//! URL — exactly the string a source row stores. Nothing about it is special:
//! any adapter that can produce `Candidate` values plugs in the same way.
//!
//! It is deliberately a *candidate* producer. A hit still goes through the
//! matcher and a human approves it; archive.org items are frequently re-uploads,
//! commentary tracks or fan edits, so the name alone is never proof.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::resolver::{BoxFuture, Candidate, Resolver, SearchQuery};

const SEARCH_URL: &str = "https://archive.org/advancedsearch.php";
const TORRENT_BASE: &str = "https://archive.org/download";

pub struct ArchiveOrg {
    client: reqwest::Client,
    /// archive.org collection ids; empty means no collection filter.
    collections: Vec<String>,
}

impl ArchiveOrg {
    pub fn new(collections: Vec<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .user_agent(concat!("flexnit-engine/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, collections }
    }

    fn lucene(&self, q: &SearchQuery) -> String {
        // Quotes keep multi-word titles together; stray quotes/backslashes would
        // break the query, so they are dropped rather than escaped.
        let title = q.title.replace(['"', '\\'], " ");
        let title = title.trim();
        let mut query = format!("title:(\"{title}\") AND mediatype:movies");
        if !self.collections.is_empty() {
            let ors: Vec<String> = self
                .collections
                .iter()
                .map(|c| format!("collection:{c}"))
                .collect();
            query.push_str(&format!(" AND ({})", ors.join(" OR ")));
        }
        query
    }
}

impl Resolver for ArchiveOrg {
    fn name(&self) -> &'static str {
        "archive.org"
    }

    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<Vec<Candidate>>> {
        Box::pin(async move {
            if q.title.trim().is_empty() {
                return Ok(Vec::new());
            }
            let lucene = self.lucene(q);
            let resp = self
                .client
                .get(SEARCH_URL)
                .query(&[
                    ("q", lucene.as_str()),
                    ("fl[]", "identifier"),
                    ("fl[]", "title"),
                    ("fl[]", "year"),
                    ("fl[]", "item_size"),
                    ("fl[]", "downloads"),
                    ("rows", "15"),
                    ("page", "1"),
                    ("output", "json"),
                ])
                .send()
                .await
                .context("archive.org search")?;

            let status = resp.status();
            if !status.is_success() {
                bail!("archive.org returned {status}");
            }
            let body: SearchResp = resp.json().await.context("archive.org response")?;

            Ok(body
                .response
                .docs
                .into_iter()
                .filter(|d| !d.identifier.trim().is_empty())
                .map(|d| {
                    let id = d.identifier.trim().to_string();
                    let title = d
                        .title
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| id.clone());
                    let year = d.year.as_ref().and_then(value_to_year);
                    let name = match year {
                        Some(y) => format!("{} ({y})", strip_year(&title, y)),
                        None => title,
                    };
                    Candidate {
                        quality: quality_of(&name),
                        name,
                        source_url: format!("{TORRENT_BASE}/{id}/{id}_archive.torrent"),
                        infohash: None,
                        size_bytes: d.item_size,
                        seeders: None,
                        popularity: d.downloads.and_then(|v| value_to_u32(&v)),
                        provenance: "archive.org".to_string(),
                    }
                })
                .collect())
        })
    }
}

#[derive(Deserialize)]
struct SearchResp {
    response: SearchInner,
}

#[derive(Deserialize)]
struct SearchInner {
    #[serde(default)]
    docs: Vec<Doc>,
}

#[derive(Deserialize)]
struct Doc {
    #[serde(default)]
    identifier: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    year: Option<serde_json::Value>,
    #[serde(default)]
    item_size: Option<i64>,
    #[serde(default)]
    downloads: Option<serde_json::Value>,
}

/// archive.org returns `year` as a number, a string, or an array depending on
/// the item, so normalize all three.
fn value_to_year(v: &serde_json::Value) -> Option<i64> {
    match v {
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        serde_json::Value::String(s) => s
            .trim()
            .parse()
            .ok()
            .or_else(|| s.get(0..4).and_then(|y| y.parse().ok())),
        serde_json::Value::Array(a) => a.first().and_then(value_to_year),
        _ => None,
    }
}

fn value_to_u32(v: &serde_json::Value) -> Option<u32> {
    match v {
        serde_json::Value::Number(n) => n.as_u64().map(|n| n.min(u32::MAX as u64) as u32),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok().map(|n| n.min(u32::MAX as u64) as u32),
        _ => None,
    }
}

/// archive.org titles often already end in the year; don't print it twice.
fn strip_year(title: &str, year: i64) -> String {
    let y = year.to_string();
    let trimmed = title.trim();
    for suffix in [format!("({y})"), format!("[{y}]"), format!(", {y}"), format!(" - {y}")] {
        if let Some(head) = trimmed.strip_suffix(&suffix) {
            return head.trim().trim_end_matches([',', '-', '—']).trim().to_string();
        }
    }
    trimmed.to_string()
}

fn quality_of(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    ["2160p", "1080p", "720p", "480p", "4k"]
        .into_iter()
        .find(|q| lower.contains(q))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(title: &str) -> SearchQuery {
        SearchQuery::movie(None, title, Some(1968))
    }

    #[test]
    fn query_is_quoted_and_scoped_to_movies() {
        let r = ArchiveOrg::new(vec!["feature_films".into()]);
        let lucene = r.lucene(&q("Night of the Living Dead"));
        assert_eq!(
            lucene,
            "title:(\"Night of the Living Dead\") AND mediatype:movies AND (collection:feature_films)"
        );
    }

    #[test]
    fn quotes_in_titles_do_not_break_the_query() {
        let r = ArchiveOrg::new(Vec::new());
        let lucene = r.lucene(&q("The \"Best\" Film"));
        assert_eq!(lucene.matches('"').count(), 2, "{lucene}");
        assert!(lucene.contains("The  Best  Film"), "{lucene}");
    }

    #[test]
    fn year_shapes_are_normalized() {
        assert_eq!(value_to_year(&serde_json::json!(1968)), Some(1968));
        assert_eq!(value_to_year(&serde_json::json!("1968")), Some(1968));
        assert_eq!(value_to_year(&serde_json::json!("1968-10-01")), Some(1968));
        assert_eq!(value_to_year(&serde_json::json!([1968])), Some(1968));
        assert_eq!(value_to_year(&serde_json::json!("unknown")), None);
    }

    #[test]
    fn trailing_year_is_not_repeated() {
        assert_eq!(
            strip_year("Night of the Living Dead (1968)", 1968),
            "Night of the Living Dead"
        );
        assert_eq!(strip_year("Metropolis, 1927", 1927), "Metropolis");
        assert_eq!(strip_year("Metropolis", 1927), "Metropolis");
    }

    #[test]
    fn quality_is_read_from_the_title() {
        assert_eq!(quality_of("Night of the Living Dead 1080p"), Some("1080p".into()));
        assert_eq!(quality_of("Nosferatu"), None);
    }
}
