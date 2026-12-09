use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::catalog::{MEDIA_MOVIE, MEDIA_TV};

#[derive(Clone)]
pub struct Tmdb {
    client: reqwest::Client,
    api_key: String,
    base: String,
}

/// Normalized metadata the rest of Flexnit understands.
#[derive(Debug, Clone, Serialize)]
pub struct TmdbMeta {
    pub tmdb_id: i64,
    pub media_type: String,
    pub title: String,
    pub year: Option<i64>,
    pub runtime_secs: Option<i64>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub episode_title: Option<String>,
}

impl Tmdb {
    /// `None` when no API key is configured; callers should treat metadata as
    /// optional and keep serving the catalog from stored rows.
    pub fn new(api_key: Option<String>, base: Option<String>) -> Option<Self> {
        let api_key = api_key?.trim().to_string();
        if api_key.is_empty() {
            return None;
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .ok()?;
        Some(Self {
            client,
            api_key,
            base: base.unwrap_or_else(|| "https://api.themoviedb.org/3".to_string()),
        })
    }

    fn bearer(&self) -> bool {
        self.api_key.starts_with("eyJ")
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        extra: &[(&str, &str)],
    ) -> Result<T> {
        let url = format!("{}{}", self.base.trim_end_matches('/'), path);
        let mut req = self.client.get(&url).query(&[("language", "en-US")]);
        if self.bearer() {
            req = req.bearer_auth(&self.api_key);
        } else {
            req = req.query(&[("api_key", self.api_key.as_str())]);
        }
        if !extra.is_empty() {
            req = req.query(extra);
        }
        let resp = req.send().await.context("TMDB request")?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("TMDB {status}: {body}");
        }
        resp.json::<T>().await.context("TMDB response")
    }

    pub async fn movie(&self, id: i64) -> Result<TmdbMeta> {
        let m: MovieResp = self.get_json(&format!("/movie/{id}"), &[]).await?;
        Ok(TmdbMeta {
            tmdb_id: m.id,
            media_type: MEDIA_MOVIE.to_string(),
            title: m.title.unwrap_or_default(),
            year: parse_year(&m.release_date),
            runtime_secs: m.runtime.map(|r| r * 60),
            overview: m.overview,
            poster_path: m.poster_path,
            season: None,
            episode: None,
            episode_title: None,
        })
    }

    pub async fn tv(&self, id: i64) -> Result<TmdbMeta> {
        let t: TvResp = self.get_json(&format!("/tv/{id}"), &[]).await?;
        Ok(TmdbMeta {
            tmdb_id: t.id,
            media_type: MEDIA_TV.to_string(),
            title: t.name.unwrap_or_default(),
            year: parse_year(&t.first_air_date),
            runtime_secs: t.episode_run_time.first().map(|r| r * 60),
            overview: t.overview,
            poster_path: t.poster_path,
            season: None,
            episode: None,
            episode_title: None,
        })
    }

    pub async fn episode(&self, tv_id: i64, season: i64, episode: i64) -> Result<TmdbMeta> {
        let e: EpisodeResp = self
            .get_json(
                &format!("/tv/{tv_id}/season/{season}/episode/{episode}"),
                &[],
            )
            .await?;
        let show: TvResp = self.get_json(&format!("/tv/{tv_id}"), &[]).await?;
        Ok(TmdbMeta {
            tmdb_id: tv_id,
            media_type: MEDIA_TV.to_string(),
            title: show.name.unwrap_or_default(),
            year: parse_year(&show.first_air_date),
            runtime_secs: e
                .runtime
                .or_else(|| show.episode_run_time.first().copied())
                .map(|r| r * 60),
            overview: e.overview.or(show.overview),
            poster_path: show.poster_path,
            season: Some(season),
            episode: Some(episode),
            episode_title: e.name,
        })
    }

    /// Dispatch a TMDB identity: a TV episode when both season and episode are
    /// present, otherwise the whole title.
    pub async fn lookup(
        &self,
        media_type: &str,
        id: i64,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Result<TmdbMeta> {
        match media_type {
            MEDIA_TV => match (season, episode) {
                (Some(s), Some(e)) => self.episode(id, s, e).await,
                _ => self.tv(id).await,
            },
            _ => self.movie(id).await,
        }
    }

    pub async fn search(
        &self,
        media_type: &str,
        query: &str,
        year: Option<i64>,
    ) -> Result<Vec<TmdbMeta>> {
        if media_type == MEDIA_TV {
            let mut extra: Vec<(&str, &str)> = vec![("query", query)];
            let year_str;
            if let Some(y) = year {
                year_str = y.to_string();
                extra.push(("first_air_date_year", &year_str));
            }
            let resp: SearchResp<TvSearchItem> =
                self.get_json("/search/tv", &extra).await?;
            Ok(resp.results.into_iter().map(tv_item_to_meta).collect())
        } else {
            let mut extra: Vec<(&str, &str)> = vec![("query", query)];
            let year_str;
            if let Some(y) = year {
                year_str = y.to_string();
                extra.push(("year", &year_str));
            }
            let resp: SearchResp<MovieSearchItem> =
                self.get_json("/search/movie", &extra).await?;
            Ok(resp.results.into_iter().map(movie_item_to_meta).collect())
        }
    }
}

fn parse_year(date: &Option<String>) -> Option<i64> {
    let s = date.as_deref()?;
    if s.len() < 4 {
        return None;
    }
    s.get(0..4)?.parse().ok()
}

fn movie_item_to_meta(m: MovieSearchItem) -> TmdbMeta {
    TmdbMeta {
        tmdb_id: m.id,
        media_type: MEDIA_MOVIE.to_string(),
        title: m.title.unwrap_or_default(),
        year: parse_year(&m.release_date),
        runtime_secs: None,
        overview: m.overview,
        poster_path: m.poster_path,
        season: None,
        episode: None,
        episode_title: None,
    }
}

fn tv_item_to_meta(t: TvSearchItem) -> TmdbMeta {
    TmdbMeta {
        tmdb_id: t.id,
        media_type: MEDIA_TV.to_string(),
        title: t.name.unwrap_or_default(),
        year: parse_year(&t.first_air_date),
        runtime_secs: None,
        overview: t.overview,
        poster_path: t.poster_path,
        season: None,
        episode: None,
        episode_title: None,
    }
}

#[derive(Deserialize)]
struct MovieResp {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    runtime: Option<i64>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
}

#[derive(Deserialize)]
struct TvResp {
    id: i64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    first_air_date: Option<String>,
    #[serde(default)]
    episode_run_time: Vec<i64>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
}

#[derive(Deserialize)]
struct EpisodeResp {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    runtime: Option<i64>,
    #[serde(default)]
    overview: Option<String>,
}

#[derive(Deserialize)]
struct SearchResp<T> {
    results: Vec<T>,
}

#[derive(Deserialize)]
struct MovieSearchItem {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
}

#[derive(Deserialize)]
struct TvSearchItem {
    id: i64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    first_air_date: Option<String>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
}
