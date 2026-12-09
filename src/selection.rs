//! Choosing which file inside a torrent to serve.
//!
//! Movies are easy: the largest video, or the one a hint names. TV is the hard
//! case: a season pack contains many episodes, and the thing that identifies
//! the right file is `SxxEyy` in its name, not its size. Keep that logic in one
//! place so the engine stays about bytes, not naming conventions.

use std::sync::LazyLock;

use anyhow::{bail, Result};
use regex::Regex;

/// One file as the torrent metadata describes it.
#[derive(Debug, Clone)]
pub struct FileEntry {
    pub index: usize,
    pub name: String,
    pub len: u64,
}

/// What the catalog row says the caller wants.
#[derive(Debug, Default, Clone, Copy)]
pub struct Criteria<'a> {
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// A substring match, e.g. `sintel.mp4`, used before falling back to size.
    pub hint: Option<&'a str>,
}

const VIDEO_EXTS: [&str; 8] = ["mp4", "m4v", "webm", "mkv", "avi", "mov", "ts", "mpg"];

pub fn is_video(name: &str) -> bool {
    std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| VIDEO_EXTS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// `S01E03`, `S1E3`, `1x03`, `Season 1 Episode 3`, tolerant of separators.
static SXXEYY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)s(\d{1,2})[\s._-]*e(\d{1,3})").expect("valid SxxEyy regex")
});
static NXNN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^0-9])(\d{1,2})x(\d{1,3})(?:[^0-9]|$)").expect("valid NxNN regex")
});
static SEASON_EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)season[\s._-]*(\d{1,2})[\s._-]*episode[\s._-]*(\d{1,3})")
        .expect("valid season/episode regex")
});
static SEASON_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])s(?:eason)?[\s._-]*(\d{1,2})(?:[^a-z0-9]|$)")
        .expect("valid season regex")
});

/// Parse a season/episode pair out of a release name.
pub fn parse_episode(name: &str) -> Option<(i64, i64)> {
    for re in [&*SXXEYY, &*NXNN, &*SEASON_EPISODE] {
        if let Some(c) = re.captures(name) {
            let season = c.get(1)?.as_str().parse().ok()?;
            let episode = c.get(2)?.as_str().parse().ok()?;
            return Some((season, episode));
        }
    }
    None
}

/// Parse only the season, for season packs whose files may not name episodes.
pub fn parse_season(name: &str) -> Option<i64> {
    if let Some((season, _)) = parse_episode(name) {
        return Some(season);
    }
    SEASON_ONLY
        .captures(name)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

/// A bare `03` / `Episode 3` fallback for packs that name files by number only.
fn loose_episode(name: &str, episode: i64) -> bool {
    if episode <= 0 {
        return false;
    }
    let stem = std::path::Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    stem.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty() && t.len() <= 3 && t.chars().all(|c| c.is_ascii_digit()))
        .any(|t| t.trim_start_matches('0').parse::<i64>().ok() == Some(episode))
}

fn best(files: &[&FileEntry]) -> Option<(usize, u64)> {
    files
        .iter()
        .filter(|f| is_video(&f.name))
        .max_by_key(|f| f.len)
        .or_else(|| files.iter().max_by_key(|f| f.len))
        .map(|f| (f.index, f.len))
}

/// Pick the file to serve.
///
/// Order of preference:
/// 1. exact `SxxEyy` match for the requested episode;
/// 2. a number-only fallback inside a season pack;
/// 3. the season (for a pack requested as a whole);
/// 4. an explicit `file_path_hint`;
/// 5. largest video, then largest file of any kind.
pub fn pick_file(files: &[FileEntry], criteria: &Criteria<'_>) -> Result<(usize, u64)> {
    if files.is_empty() {
        bail!("torrent contains no files");
    }

    if let Some(season) = criteria.season {
        if let Some(episode) = criteria.episode {
            let exact: Vec<&FileEntry> = files
                .iter()
                .filter(|f| parse_episode(&f.name) == Some((season, episode)))
                .collect();
            if let Some(hit) = best(&exact) {
                return Ok(hit);
            }

            let loose: Vec<&FileEntry> = files
                .iter()
                .filter(|f| {
                    loose_episode(&f.name, episode)
                        && parse_season(&f.name)
                            .map(|s| s == season)
                            .unwrap_or(true)
                })
                .collect();
            if let Some(hit) = best(&loose) {
                return Ok(hit);
            }
        } else {
            let pack: Vec<&FileEntry> = files
                .iter()
                .filter(|f| parse_season(&f.name) == Some(season))
                .collect();
            if let Some(hit) = best(&pack) {
                return Ok(hit);
            }
        }
    }

    if let Some(hint) = criteria
        .hint
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let hint = hint.to_lowercase();
        let matches: Vec<&FileEntry> = files
            .iter()
            .filter(|f| f.name.to_lowercase().contains(&hint))
            .collect();
        if let Some(hit) = best(&matches) {
            return Ok(hit);
        }
    }

    files
        .iter()
        .filter(|f| is_video(&f.name))
        .max_by_key(|f| f.len)
        .or_else(|| files.iter().max_by_key(|f| f.len))
        .map(|f| (f.index, f.len))
        .ok_or_else(|| anyhow::anyhow!("no servable file in torrent"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(index: usize, name: &str, len: u64) -> FileEntry {
        FileEntry {
            index,
            name: name.to_string(),
            len,
        }
    }

    fn sample() -> Vec<FileEntry> {
        vec![
            entry(0, "Show.S02.1080p/Show.S02E01.mkv", 900),
            entry(1, "Show.S02.1080p/Show.S02E02.mkv", 901),
            entry(2, "Show.S02.1080p/Show.S02E03.mkv", 902),
            entry(3, "Show.S02.1080p/Show.S02E03.srt", 10),
            entry(4, "Show.S02.1080p/poster.jpg", 5000),
        ]
    }

    #[test]
    fn picks_requested_episode_not_largest_file() {
        let files = sample();
        let c = Criteria {
            season: Some(2),
            episode: Some(3),
            hint: None,
        };
        assert_eq!(pick_file(&files, &c).unwrap(), (2, 902));
    }

    #[test]
    fn handles_one_x_naming() {
        let files = vec![
            entry(0, "Show.1x01.mkv", 100),
            entry(1, "Show.1x02.mkv", 200),
        ];
        let c = Criteria {
            season: Some(1),
            episode: Some(2),
            hint: None,
        };
        assert_eq!(pick_file(&files, &c).unwrap(), (1, 200));
    }

    #[test]
    fn handles_season_episode_words() {
        let files = vec![entry(0, "Season 3 Episode 7.mkv", 300)];
        assert_eq!(parse_episode(&files[0].name), Some((3, 7)));
    }

    #[test]
    fn bare_number_fallback_inside_season_pack() {
        let files = vec![
            entry(0, "Show.S01.1080p/01.mkv", 100),
            entry(1, "Show.S01.1080p/02.mkv", 200),
            entry(2, "Show.S01.1080p/03.mkv", 300),
        ];
        let c = Criteria {
            season: Some(1),
            episode: Some(2),
            hint: None,
        };
        assert_eq!(pick_file(&files, &c).unwrap(), (1, 200));
    }

    #[test]
    fn season_pack_without_episode_picks_largest_video() {
        let files = sample();
        let c = Criteria {
            season: Some(2),
            episode: None,
            hint: None,
        };
        assert_eq!(pick_file(&files, &c).unwrap(), (2, 902));
    }

    #[test]
    fn movie_hint_beats_larger_poster() {
        let files = vec![
            entry(0, "Sintel/sintel.mp4", 100),
            entry(1, "Sintel/poster.jpg", 5000),
        ];
        let c = Criteria {
            season: None,
            episode: None,
            hint: Some("sintel.mp4"),
        };
        assert_eq!(pick_file(&files, &c).unwrap(), (0, 100));
    }

    #[test]
    fn movie_without_hint_picks_largest_video() {
        let files = vec![
            entry(0, "movie-a.mp4", 100),
            entry(1, "movie-b.mkv", 300),
            entry(2, "cover.png", 9000),
        ];
        let c = Criteria::default();
        assert_eq!(pick_file(&files, &c).unwrap(), (1, 300));
    }

    #[test]
    fn empty_torrent_is_an_error() {
        assert!(pick_file(&[], &Criteria::default()).is_err());
    }
}
