//! Candidate scoring.
//!
//! The matcher answers one question: *does this release look like the TMDB
//! title we asked for?* It is advisory. In Phase A nothing is auto-approved —
//! the score and reasons are attached to a source row and a human decides in
//! the review page. That keeps a wrong name match from silently entering the
//! production catalog.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::selection::parse_episode;

/// What TMDB says we are looking for.
#[derive(Debug, Clone)]
pub struct Target {
    pub title: String,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub runtime_secs: Option<i64>,
    /// User's preferred resolution ("720p", "1080p", ...). Small score
    /// adjustment only — identity (title/year/episode) still decides verdicts.
    pub preferred_quality: Option<String>,
}

/// Chromium/WebView2 cannot decode these audio codecs — video plays but
/// silent. Releases named with them rank below AAC/unknown audio.
pub fn audio_compatible(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !["eac3", "ddp", "ac3", "dts", "truehd", "atmos"]
        .iter()
        .any(|t| lower.contains(t))
}

/// Detect a resolution label in a release name, if one is present.
pub fn quality_of(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    ["2160p", "1080p", "720p", "576p", "480p", "4k"]
        .into_iter()
        .find(|q| lower.contains(q))
        .map(str::to_string)
}

/// What a release name (or an admin import) claims to be.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub name: String,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub runtime_secs: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Match {
    /// 0.0 – 1.0.
    pub score: f32,
    /// `"auto"` (strong), `"review"` (uncertain), `"reject"` (clearly wrong).
    pub verdict: &'static str,
    /// Identity disqualifier (title/year/season/episode contradiction). Such
    /// candidates must never be auto-approved even when the score is high.
    pub hard_mismatch: bool,
    pub reasons: Vec<String>,
}

impl Match {
    pub fn note(&self) -> String {
        format!(
            "{} ({:.0}%): {}",
            self.verdict,
            self.score * 100.0,
            self.reasons.join("; ")
        )
    }
}

static YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:19|20)\d{2}").expect("valid year regex"));
static EPISODE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:s\d{1,2}e\d{1,3}|\d{1,2}x\d{1,3})$").expect("valid episode token regex")
});
/// Unambiguous TV-episode markers ("S02E05", "Season 3 Episode 1"). Used to
/// stop a TV episode from matching a movie request whose title appears in the
/// episode name (e.g. a "Wildwood or Bust" car-show episode for the movie
/// "Wildwood").
static TV_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:s\d{1,2}[\s._-]*e\d{1,3}|season[\s._-]*\d{1,2}[\s._-]*episode[\s._-]*\d{1,3})")
        .expect("valid tv marker regex")
});

const STOPWORDS: [&str; 7] = ["the", "a", "an", "of", "and", "or", "to"];
const RELEASE_TAGS: [&str; 61] = [
    "1080p", "720p", "2160p", "480p", "576p", "4k", "uhd", "bluray", "blu", "ray", "brrip",
    "bdrip", "webrip", "webdl", "web", "dl", "hdrip", "dvdrip", "dvdscr", "hdtv", "pdtv", "x264",
    "x265", "h264", "h265", "hevc", "avc", "aac", "ac3", "eac3", "dts", "ddp", "dd", "atmos",
    "hdr", "hdr10", "10bit", "8bit", "remux", "proper", "repack", "extended", "unrated",
    "director", "directors", "cut", "internal", "complete", "limited", "multi", "dual", "audio",
    "subs", "sub", "srt", "mkv", "mp4", "avi", "mov", "torrent", "download",
];

fn normalized(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn tokens(s: &str) -> Vec<String> {
    normalized(s)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn title_tokens(name: &str, year: Option<i64>) -> BTreeSet<String> {
    let year_token = year.map(|y| y.to_string());
    tokens(name)
        .into_iter()
        .filter(|t| !STOPWORDS.contains(&t.as_str()))
        .filter(|t| !RELEASE_TAGS.contains(&t.as_str()))
        .filter(|t| !EPISODE_TOKEN.is_match(t))
        .filter(|t| year_token.as_deref() != Some(t.as_str()))
        .collect()
}

fn year_in_name(name: &str) -> Option<i64> {
    YEAR.find(name).and_then(|m| m.as_str().parse().ok())
}

fn season_episode(name: &str, c: &Candidate) -> (Option<i64>, Option<i64>) {
    let parsed = parse_episode(name);
    (
        c.season.or(parsed.map(|(s, _)| s)),
        c.episode.or(parsed.map(|(_, e)| e)),
    )
}

/// Score a candidate against TMDB metadata.
pub fn score(target: &Target, candidate: &Candidate) -> Match {
    let mut reasons = Vec::new();
    let mut hard_mismatch = false;

    // --- title -------------------------------------------------------------
    let want = title_tokens(&target.title, None);
    let got = title_tokens(&candidate.name, candidate.year.or(year_in_name(&candidate.name)));
    let title_score = if want.is_empty() {
        0.0
    } else {
        let matched = want.intersection(&got).count() as f32;
        let recall = matched / want.len() as f32;
        let precision = if got.is_empty() {
            0.0
        } else {
            matched / got.len() as f32
        };
        let mut s = recall * 0.85 + precision * 0.15;
        let target_norm = normalized(&target.title);
        if !target_norm.is_empty() && normalized(&candidate.name).contains(&target_norm) {
            s = s.max(0.97);
        }
        s
    };
    reasons.push(format!("title {:.0}%", title_score * 100.0));

    let mut total = title_score * 0.65;
    if title_score < 0.35 {
        hard_mismatch = true;
        reasons.push("title does not resemble TMDB title".to_string());
    }

    // --- year --------------------------------------------------------------
    let cand_year = candidate.year.or(year_in_name(&candidate.name));
    match (target.year, cand_year) {
        (Some(want), Some(got)) if want == got => total += 0.2,
        (Some(want), Some(got)) if (want - got).abs() == 1 => {
            total += 0.08;
            reasons.push(format!("year off by one ({got} vs {want})"));
        }
        (Some(want), Some(got)) => {
            hard_mismatch = true;
            reasons.push(format!("year mismatch ({got} vs {want})"));
        }
        (Some(want), None) => {
            total += 0.04;
            reasons.push(format!("year not in name (want {want})"));
        }
        (None, _) => total += 0.08,
    }

    // --- TV identity -------------------------------------------------------
    if let Some(want_season) = target.season {
        let (got_season, got_episode) = season_episode(&candidate.name, candidate);
        match got_season {
            Some(got) if got == want_season => total += 0.05,
            Some(got) => {
                hard_mismatch = true;
                reasons.push(format!("season mismatch (S{got:02} vs S{want_season:02})"));
            }
            None => reasons.push(format!("season not in name (want S{want_season:02})")),
        }

        if let Some(want_episode) = target.episode {
            match got_episode {
                Some(got) if got == want_episode => total += 0.22,
                Some(got) => {
                    hard_mismatch = true;
                    reasons.push(format!("episode mismatch (E{got:02} vs E{want_episode:02})"));
                }
                None => reasons.push(format!("episode not in name (want E{want_episode:02})")),
            }
        }
    } else if TV_MARKER.is_match(&candidate.name) {
        // A movie request can never be satisfied by a TV episode, even when
        // the movie title happens to appear in the episode name.
        hard_mismatch = true;
        reasons.push("TV episode name for a movie request".to_string());
    }

    // --- runtime -----------------------------------------------------------
    if let (Some(want), Some(got)) = (target.runtime_secs, candidate.runtime_secs) {
        let diff = (want - got).abs();
        if diff <= 120 {
            total += 0.08;
            reasons.push("runtime matches".to_string());
        } else if diff <= 300 {
            total += 0.02;
            reasons.push(format!("runtime close ({}s off)", diff));
        } else if diff > 600 {
            total -= 0.15;
            reasons.push(format!("runtime mismatch ({}s off)", diff));
        }
    }

    // --- resolution preference (tie-breaker, not identity) ------------------
    if let Some(pref) = target
        .preferred_quality
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let pref = pref.to_ascii_lowercase();
        match quality_of(&candidate.name) {
            Some(q) if q == pref => {
                total += 0.02;
                reasons.push(format!("quality {q} matches preference"));
            }
            Some(q) => {
                total -= 0.02;
                reasons.push(format!("quality {q} differs from preferred {pref}"));
            }
            None => {}
        }
    }

    let score = total.clamp(0.0, 1.0);
    let verdict = if hard_mismatch {
        if score >= 0.5 { "review" } else { "reject" }
    } else if score >= 0.8 {
        "auto"
    } else if score >= 0.55 {
        "review"
    } else {
        "reject"
    };

    Match {
        score,
        verdict,
        hard_mismatch,
        reasons,
    }
}

/// Best-effort display name for an imported source: the magnet `dn` parameter,
/// or the last path segment of a `.torrent` URL.
pub fn name_from_source_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("magnet:?") {
        for pair in rest.split('&') {
            if let Some(value) = pair.strip_prefix("dn=") {
                let value = value.replace('+', " ");
                return percent_encoding::percent_decode_str(&value)
                    .decode_utf8_lossy()
                    .to_string();
            }
        }
        return String::new();
    }

    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    percent_encoding::percent_decode_str(last)
        .decode_utf8_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matrix_target() -> Target {
        Target {
            title: "The Matrix".to_string(),
            year: Some(1999),
            season: None,
            episode: None,
            runtime_secs: Some(8160),
            preferred_quality: None,
        }
    }

    #[test]
    fn strong_movie_match_is_auto() {
        let m = score(
            &matrix_target(),
            &Candidate {
                name: "The.Matrix.1999.1080p.BluRay.x264-GROUP".to_string(),
                year: Some(1999),
                season: None,
                episode: None,
                runtime_secs: Some(8160),
            },
        );
        assert_eq!(m.verdict, "auto", "{}", m.note());
        assert!(m.score > 0.9);
    }

    #[test]
    fn tv_episode_never_matches_a_movie_request() {
        let target = Target {
            title: "Wildwood".to_string(),
            year: Some(2026),
            season: None,
            episode: None,
            runtime_secs: Some(7920),
            preferred_quality: Some("720p".to_string()),
        };
        let m = score(
            &target,
            &Candidate {
                name: "Shifting Gears with Aaron Kaufman S02E05 Wildwood or Bust 720p".to_string(),
                year: None,
                season: None,
                episode: None,
                runtime_secs: None,
            },
        );
        assert!(m.hard_mismatch, "{}", m.note());
        assert_ne!(m.verdict, "auto", "{}", m.note());
    }

    #[test]
    fn wrong_year_is_flagged() {
        let m = score(
            &matrix_target(),
            &Candidate {
                name: "The.Matrix.Reloaded.2003.1080p.BluRay".to_string(),
                year: Some(2003),
                season: None,
                episode: None,
                runtime_secs: None,
            },
        );
        assert_ne!(m.verdict, "auto", "{}", m.note());
        assert!(m.reasons.iter().any(|r| r.contains("year")));
    }

    #[test]
    fn tv_episode_matches_inside_a_pack_name() {
        let target = Target {
            title: "Game of Thrones".to_string(),
            year: Some(2011),
            season: Some(1),
            episode: Some(3),
            runtime_secs: Some(3600),
            preferred_quality: None,
        };
        let m = score(
            &target,
            &Candidate {
                name: "Game.of.Thrones.S01E03.1080p.BluRay".to_string(),
                year: Some(2011),
                season: Some(1),
                episode: Some(3),
                runtime_secs: Some(3600),
            },
        );
        assert_eq!(m.verdict, "auto", "{}", m.note());
    }

    #[test]
    fn wrong_episode_is_never_auto() {
        let target = Target {
            title: "Game of Thrones".to_string(),
            year: Some(2011),
            season: Some(1),
            episode: Some(3),
            runtime_secs: None,
            preferred_quality: None,
        };
        let m = score(
            &target,
            &Candidate {
                name: "Game.of.Thrones.S01E07.1080p".to_string(),
                year: Some(2011),
                season: Some(1),
                episode: Some(7),
                runtime_secs: None,
            },
        );
        assert_ne!(m.verdict, "auto", "{}", m.note());
        assert!(m.reasons.iter().any(|r| r.contains("episode mismatch")));
    }

    #[test]
    fn runtime_mismatch_lowers_an_otherwise_good_match() {
        let m = score(
            &matrix_target(),
            &Candidate {
                name: "The.Matrix.1999.1080p.BluRay".to_string(),
                year: Some(1999),
                season: None,
                episode: None,
                // 40 minutes, not the film's 136.
                runtime_secs: Some(2400),
            },
        );
        assert!(m.reasons.iter().any(|r| r.contains("runtime mismatch")), "{}", m.note());
        assert!(m.score < 0.9, "{}", m.note());
    }

    #[test]
    fn preferred_quality_breaks_ties_without_changing_identity() {
        let mut target = matrix_target();
        target.preferred_quality = Some("720p".into());
        let cand = |name: &str| Candidate {
            name: name.to_string(),
            year: Some(1999),
            season: None,
            episode: None,
            runtime_secs: None,
        };
        let m720 = score(&target, &cand("The.Matrix.1999.720p.BluRay"));
        let m1080 = score(&target, &cand("The.Matrix.1999.1080p.BluRay"));
        assert!(m720.score > m1080.score, "{} vs {}", m720.note(), m1080.note());
        assert!(m720.reasons.iter().any(|r| r.contains("matches preference")));
        assert!(m1080.reasons.iter().any(|r| r.contains("differs from preferred")));
        // Identity verdicts are unaffected: both are still strong matches.
        assert_eq!(m720.verdict, "auto");
        assert_eq!(m1080.verdict, "auto");
    }

    #[test]
    fn quality_is_detected_from_names() {
        assert_eq!(quality_of("Film.2160p.UHD"), Some("2160p".into()));
        assert_eq!(quality_of("Film 720p"), Some("720p".into()));
        assert_eq!(quality_of("Film.4K.Remux"), Some("4k".into()));
        assert_eq!(quality_of("Film 1999"), None);
    }

    #[test]
    fn audio_codec_compatibility_is_name_based() {
        assert!(audio_compatible("Film.2024.1080p.WEBRip.x264.AAC5.1"));
        assert!(audio_compatible("Film.2024.1080p.BluRay.x264"));
        assert!(!audio_compatible("Film.2024.720p.WEBRip.EAC3"));
        assert!(!audio_compatible("Film.2024.2160p.DDP5.1.Atmos"));
        assert!(!audio_compatible("Film.2024.DTS-HD.MA"));
    }

    #[test]
    fn magnet_name_is_decoded() {
        let name = name_from_source_url("magnet:?xt=urn:btih:abc&dn=The%20Matrix%201999");
        assert_eq!(name, "The Matrix 1999");
    }

    #[test]
    fn torrent_url_uses_last_segment() {
        let name = name_from_source_url("https://example.test/files/Sintel.2010.torrent?x=1");
        assert_eq!(name, "Sintel.2010.torrent");
    }
}
