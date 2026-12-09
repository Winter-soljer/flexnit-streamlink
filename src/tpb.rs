//! The Pirate Bay resolver.
//!
//! Two layers, both producing the same `Candidate` shape:
//!
//! 1. **ApiBay JSON** (`apibay.org/q.php`) — the API the TPB web UI itself
//!    renders from. One call returns name, `info_hash`, size and seeders per
//!    torrent, so a magnet can be built immediately, no detail page needed.
//! 2. **HTML fallback** — mirrors like `thepiratebay.site/s/` only expose
//!    search *rows*; the magnet lives on each torrent's detail page. So:
//!    parse the rows, follow up to five detail links (concurrently), and
//!    extract the magnet from each detail page.
//!
//! Category 200 ("video") is used for both movies and TV; the matcher
//! downstream does the real title/year/episode scoring.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::resolver::{BoxFuture, Candidate, Resolver, SearchQuery};

const APIBAY_URL: &str = "https://apibay.org/q.php";
const MAX_CANDIDATES: usize = 15;
const MAX_DETAIL_PAGES: usize = 5;

/// HTML mirrors tried, in order, when ApiBay is unreachable/empty.
/// `(search_endpoint, origin_for_relative_links)`
const HTML_MIRRORS: &[(&str, &str)] = &[
    ("https://thepiratebay.site/s/", "https://thepiratebay.site"),
    ("https://thepiratebay.org/search.php", "https://thepiratebay.org"),
];

/// Public trackers baked into constructed magnets so peers can be found even
/// when the swarm needs a tracker announce (librqbit also uses DHT/PEX).
pub(crate) const TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://explodie.org:6969/announce",
];

pub struct TPB {
    client: reqwest::Client,
}

impl TPB {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }

    /// ApiBay search. Returns candidates (possibly empty) or an upstream error.
    async fn search_api(&self, terms: &str, category: &str) -> Result<Vec<Candidate>> {
        let resp = self
            .client
            .get(APIBAY_URL)
            .query(&[("q", terms), ("cat", category)])
            .send()
            .await
            .context("apibay search request")?;

        let status = resp.status();
        if !status.is_success() {
            bail!("apibay returned {status}");
        }

        let body: Vec<ApiResult> = resp.json().await.context("apibay response")?;
        Ok(map_api_results(body))
    }

    /// HTML mirror search: fetch rows, follow detail pages, extract magnets.
    async fn search_html_mirror(
        &self,
        endpoint: &str,
        origin: &str,
        terms: &str,
        category: &str,
    ) -> Result<Vec<Candidate>> {
        let resp = self
            .client
            .get(endpoint)
            .query(&[
                ("q", terms),
                ("category", category),
                ("page", "0"),
                ("orderby", "99"), // seeders, descending
            ])
            .send()
            .await
            .with_context(|| format!("mirror search {endpoint}"))?;

        let status = resp.status();
        if !status.is_success() {
            bail!("mirror {endpoint} returned {status}");
        }

        let html = resp.text().await.context("mirror response text")?;
        if is_challenge_page(&html) {
            bail!("mirror {endpoint} served a bot-check page");
        }

        self.candidates_from_search_html(&html, origin).await
    }

    /// Build candidates from one search-results page: magnets embedded in the
    /// rows directly, plus magnets fetched from each row's detail page.
    async fn candidates_from_search_html(&self, html: &str, origin: &str) -> Result<Vec<Candidate>> {
        let mut out: Vec<Candidate> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        // Magnets some mirrors embed right in the listing rows.
        for magnet in extract_magnets(html) {
            push_candidate(&mut out, &mut seen, candidate_from_magnet(&magnet));
        }

        // Otherwise follow each row to its detail page and pull the magnet there.
        let rows = extract_detail_rows(html);
        let fetches: Vec<_> = rows
            .iter()
            .take(MAX_DETAIL_PAGES)
            .map(|(row_name, path)| {
                let url = resolve_url(origin, path);
                let client = self.client.clone();
                let row_name = row_name.clone();
                async move {
                    let detail = fetch_text(&client, &url).await?;
                    Ok::<Option<Candidate>, anyhow::Error>(candidate_from_detail(&detail, &url, row_name.as_deref()))
                }
            })
            .collect();

        for fetched in futures::future::join_all(fetches).await {
            if let Ok(Some(c)) = fetched {
                push_candidate(&mut out, &mut seen, Some(c));
            }
            if out.len() >= MAX_CANDIDATES {
                break;
            }
        }

        Ok(out)
    }
}

impl Resolver for TPB {
    fn name(&self) -> &'static str {
        "tpb"
    }

    fn search<'a>(&'a self, q: &'a SearchQuery) -> BoxFuture<'a, Result<Vec<Candidate>>> {
        Box::pin(async move {
            if q.title.trim().is_empty() {
                return Ok(Vec::new());
            }

            let category = "200"; // TPB "video": movies + TV; matcher does the rest.
            let terms = search_terms(q);
            let broad = q.title.trim().to_string();

            // 1) ApiBay with title + year/episode, then title only.
            let mut api_error: Option<String> = None;
            let mut api_answered = false;
            for t in [terms.as_str(), broad.as_str()] {
                if t.is_empty() {
                    continue;
                }
                match self.search_api(t, category).await {
                    Ok(found) => {
                        api_answered = true;
                        if !found.is_empty() {
                            return Ok(found);
                        }
                    }
                    Err(e) => api_error = Some(format!("{e:#}")),
                }
            }

            // 2) ApiBay empty/down: scrape HTML mirrors, list -> detail -> magnet.
            let mut mirror_error: Option<String> = None;
            for (endpoint, origin) in HTML_MIRRORS {
                match self
                    .search_html_mirror(endpoint, origin, &broad, "0")
                    .await
                {
                    Ok(found) if !found.is_empty() => return Ok(found),
                    Ok(_) => {}
                    Err(e) => mirror_error = Some(format!("{e:#}")),
                }
            }

            // 3) Genuine no-results (ApiBay answered, mirrors agreed) vs total failure.
            if api_answered {
                return Ok(Vec::new());
            }
            bail!(
                "TPB unreachable — api: {}; mirror: {}",
                api_error.as_deref().unwrap_or("no answer"),
                mirror_error.as_deref().unwrap_or("no answer")
            )
        })
    }
}

/// Search text sent to the index: release-style, so results skew to the right
/// films/episodes instead of same-title neighbours from other years.
fn search_terms(q: &SearchQuery) -> String {
    let mut terms = q.title.trim().to_string();
    match (q.season, q.episode) {
        (Some(s), Some(e)) => terms.push_str(&format!(" S{:02}E{:02}", s, e)),
        (Some(s), None) => terms.push_str(&format!(" S{:02}", s)),
        _ => {
            if let Some(y) = q.year {
                terms.push_str(&format!(" {y}"));
            }
        }
    }
    terms
}

// ---------------------------------------------------------------------------
// ApiBay (JSON) layer
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct ApiResult {
    #[serde(default)]
    name: String,
    #[serde(default)]
    info_hash: String,
    #[serde(default)]
    seeders: Option<String>,
    #[serde(default)]
    size: Option<String>,
    /// ApiBay returns `[{"error": "..."}]` instead of an empty list sometimes.
    #[serde(default)]
    #[allow(dead_code)]
    error: Option<String>,
}

fn map_api_results(results: Vec<ApiResult>) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for r in results {
        let infohash = r.info_hash.trim().to_lowercase();
        if !is_infohash(&infohash) {
            continue; // skips error rows and junk
        }
        let name = decode_html_entities(r.name.trim());
        if name.is_empty() {
            continue;
        }
        let c = Candidate {
            quality: quality_of(&name),
            name: name.clone(),
            source_url: build_magnet(&infohash, &name),
            infohash: Some(infohash.clone()),
            size_bytes: r.size.as_deref().and_then(parse_i64),
            seeders: r.seeders.as_deref().and_then(parse_u32),
            popularity: r.seeders.as_deref().and_then(parse_u32),
            provenance: "tpb".to_string(),
        };
        push_candidate(&mut out, &mut seen, Some(c));
        if out.len() >= MAX_CANDIDATES {
            break;
        }
    }
    out
}

fn build_magnet(infohash: &str, name: &str) -> String {
    let mut magnet = format!(
        "magnet:?xt=urn:btih:{}&dn={}",
        infohash,
        urlencoding::encode(name)
    );
    for tr in TRACKERS {
        magnet.push_str("&tr=");
        magnet.push_str(&urlencoding::encode(tr));
    }
    magnet
}

// ---------------------------------------------------------------------------
// HTML layer: search rows -> detail pages -> magnets
// ---------------------------------------------------------------------------

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String> {
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("fetch {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("{url} returned {status}");
    }
    Ok(resp.text().await.context("response text")?)
}

fn is_challenge_page(html: &str) -> bool {
    html.contains("Just a moment")
        || html.contains("/cdn-cgi/challenge-platform/")
        || html.contains("challenges.cloudflare.com")
}

/// Extract every magnet URI in a page, HTML-unescaped, in document order.
fn extract_magnets(html: &str) -> Vec<String> {
    // Cheap pre-filter: nothing to regex if no magnet: substring at all.
    if !html.contains("magnet:") {
        return Vec::new();
    }
    let re = regex::Regex::new(r#"magnet:\?[^"'\s<]+"#).unwrap();
    re.find_iter(html)
        .map(|m| decode_html_entities(m.as_str()).trim_end_matches(['.', ',', ')']).to_string())
        .collect()
}

/// Extract (row anchor text, detail path) pairs from search-results HTML,
/// deduplicated by path, in document order.
fn extract_detail_rows(html: &str) -> Vec<(Option<String>, String)> {
    // href="..." >text< — text may be the release name itself.
    let re = regex::Regex::new(r#"(?is)href="([^"]*(?:/torrent/|/download/)[^"]*)"[^>]*>(.*?)</a>"#).unwrap();
    let mut out: Vec<(Option<String>, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for caps in re.captures_iter(html) {
        let path = decode_html_entities(caps.get(1).unwrap().as_str()).trim().to_string();
        if path.is_empty() || path.contains("magnet:") || path.ends_with(".torrent") {
            continue;
        }
        if !seen.insert(path.clone()) {
            continue;
        }
        let label = strip_tags(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
        let label = decode_html_entities(label.trim());
        out.push(((!label.is_empty()).then_some(label), path));
    }
    out
}

/// Build a candidate from a magnet found anywhere (dn= gives the name).
fn candidate_from_magnet(magnet: &str) -> Option<Candidate> {
    let infohash = extract_infohash(magnet)?;
    let name = magnet_param(magnet, "dn")
        .and_then(|dn| urlencoding::decode(&dn).ok().map(|d| d.into_owned()))
        .map(|d| decode_html_entities(&d))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| infohash.clone());
    let name = name.trim().to_string();
    Some(Candidate {
        quality: quality_of(&name),
        name,
        source_url: magnet.to_string(),
        infohash: Some(infohash),
        size_bytes: None,
        seeders: None,
        popularity: None,
        provenance: "tpb".to_string(),
    })
}

/// Build a candidate from a fetched detail page (magnet is the point of the trip).
fn candidate_from_detail(html: &str, detail_url: &str, row_name: Option<&str>) -> Option<Candidate> {
    let magnet = extract_magnets(html).into_iter().next()?;
    let mut c = candidate_from_magnet(&magnet)?;

    let name = extract_name_from_detail(html)
        .or_else(|| row_name.map(str::to_string))
        .or_else(|| name_from_path(detail_url))
        .unwrap_or_else(|| c.name.clone());
    c.name = name.trim().to_string();
    c.quality = quality_of(&c.name);
    c.size_bytes = parse_size_from_detail(html);
    c.seeders = parse_seeders_from_detail(html);
    c.popularity = c.seeders;
    Some(c)
}

/// Torrent name from a detail page: h1, then <title>, minus site suffixes.
fn extract_name_from_detail(html: &str) -> Option<String> {
    let h1 = regex::Regex::new(r"(?is)<h1[^>]*>(.*?)</h1>").unwrap();
    if let Some(caps) = h1.captures(html) {
        let text = decode_html_entities(strip_tags(caps.get(1).unwrap().as_str()).trim());
        if !text.is_empty() {
            return Some(text);
        }
    }
    let title = regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap();
    if let Some(caps) = title.captures(html) {
        let text = decode_html_entities(strip_tags(caps.get(1).unwrap().as_str()).trim());
        for suffix in [" - The Pirate Bay", " | The Pirate Bay", " Download Torrent"] {
            if let Some(head) = text.strip_suffix(suffix) {
                let head = head.trim();
                if !head.is_empty() {
                    return Some(head.to_string());
                }
            }
        }
        if !text.is_empty() && !text.eq_ignore_ascii_case("The Pirate Bay") {
            return Some(text);
        }
    }
    None
}

/// Fallback name: decode the slug out of a /torrent/<id>/<slug>/ path.
fn name_from_path(path: &str) -> Option<String> {
    let decoded = urlencoding::decode(path).ok()?.into_owned();
    let slug = decoded
        .split('/')
        .filter(|s| !s.is_empty() && s.chars().any(|c| c.is_ascii_alphabetic()))
        .last()?;
    let slug = slug.trim();
    (!slug.is_empty()).then(|| slug.to_string())
}

fn parse_size_from_detail(html: &str) -> Option<i64> {
    let re = regex::Regex::new(r"(?i)size[:\s]*([0-9][0-9.,]*)\s*(KiB|MiB|GiB|TiB|KB|MB|GB|TB|B)\b").unwrap();
    let caps = re.captures(html)?;
    let value: f64 = caps.get(1)?.as_str().replace(',', "").parse().ok()?;
    let mult: f64 = match caps.get(2)?.as_str().to_ascii_lowercase().as_str() {
        "kib" | "kb" => 1024.0,
        "mib" | "mb" => 1024.0 * 1024.0,
        "gib" | "gb" => 1024.0 * 1024.0 * 1024.0,
        "tib" | "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    Some((value * mult) as i64)
}

fn parse_seeders_from_detail(html: &str) -> Option<u32> {
    let re = regex::Regex::new(r"(?i)(?:seeders?|seeded)[:\s]*([0-9][0-9,]*)").unwrap();
    re.captures(html)?
        .get(1)?
        .as_str()
        .replace(',', "")
        .parse()
        .ok()
}

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

fn push_candidate(out: &mut Vec<Candidate>, seen: &mut HashSet<String>, c: Option<Candidate>) {
    if let Some(c) = c {
        if !c.is_usable() {
            return;
        }
        let key = c
            .infohash
            .clone()
            .map(|h| h.to_ascii_lowercase())
            .unwrap_or_else(|| c.source_url.clone());
        if seen.insert(key) {
            out.push(c);
        }
    }
}

fn resolve_url(origin: &str, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else if let Some(stripped) = path.strip_prefix("//") {
        format!("https://{stripped}")
    } else {
        format!("{}{}", origin.trim_end_matches('/'), path)
    }
}

fn is_infohash(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn extract_infohash(magnet: &str) -> Option<String> {
    let re = regex::Regex::new(r"(?i)urn:btih:([a-fA-F0-9]{40}|[A-Z2-7]{32})").unwrap();
    re.captures(magnet)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_ascii_lowercase())
}

fn magnet_param(magnet: &str, key: &str) -> Option<String> {
    magnet.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        // First pair is "magnet:?xt=urn:btih:..." — compare on the bare key.
        let k = k.rsplit('?').next().unwrap_or(k);
        (k == key).then(|| v.to_string())
    })
}

fn strip_tags(s: &str) -> String {
    let re = regex::Regex::new(r"(?s)<[^>]+>").unwrap();
    re.replace_all(s, " ").to_string()
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn parse_i64(s: &str) -> Option<i64> {
    s.trim().parse().ok()
}

fn parse_u32(s: &str) -> Option<u32> {
    s.trim().parse().ok()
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

    #[test]
    fn movie_terms_include_the_year() {
        let q = SearchQuery::movie(None, "Spider-Man: Brand New Day", Some(2026));
        assert_eq!(search_terms(&q), "Spider-Man: Brand New Day 2026");
    }

    #[test]
    fn episode_terms_use_sxxeyy() {
        let q = SearchQuery::tv(None, "Breaking Bad", None, 1, Some(3));
        assert_eq!(search_terms(&q), "Breaking Bad S01E03");
        let pack = SearchQuery::tv(None, "Breaking Bad", None, 2, None);
        assert_eq!(search_terms(&pack), "Breaking Bad S02");
    }

    #[test]
    fn apibay_rows_become_candidates_with_magnets() {
        // Shape verified against live apibay.org/q.php output.
        let body: Vec<ApiResult> = serde_json::from_value(serde_json::json!([
            {"id":"84649481","name":"Spider-Man Brand New Day (2026) [1080p] [WEBRip] [5.1]",
             "info_hash":"2EE672984434179AA8A7C5D2EBD0A94B38EB2960","leechers":"493",
             "seeders":"5834","size":"2870563545","imdb":"tt22084616"},
            {"error":"no results"}
        ]))
        .unwrap();
        let got = map_api_results(body);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].infohash.as_deref(), Some("2ee672984434179aa8a7c5d2ebd0a94b38eb2960"));
        assert_eq!(got[0].seeders, Some(5834));
        assert_eq!(got[0].size_bytes, Some(2870563545));
        assert_eq!(got[0].quality.as_deref(), Some("1080p"));
        assert!(got[0].source_url.starts_with("magnet:?xt=urn:btih:2ee67298"));
        assert!(got[0].source_url.contains("&tr="));
    }

    #[test]
    fn duplicate_infohashes_collapse() {
        let one = |_| ApiResult {
            name: "Film 2024 1080p".into(),
            info_hash: "aabbccddeeff0011223344556677889900112233".into(),
            seeders: Some("10".into()),
            size: Some("100".into()),
            error: None,
        };
        let got = map_api_results(vec![one(()), one(())]);
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn search_rows_yield_detail_links_once() {
        let html = r#"<table>
          <tr><td><a href="/torrent/111/Spider-Man-2026">Spider-Man 2026 1080p</a></td></tr>
          <tr><td><a href="/torrent/111/Spider-Man-2026">magnet icon</a></td></tr>
          <tr><td><a href="/torrent/222/Other-Film">Other Film</a></td></tr>
          <tr><td><a href="magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa">dl</a></td></tr>
        </table>"#;
        let rows = extract_detail_rows(html);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, "/torrent/111/Spider-Man-2026");
        assert_eq!(rows[0].0.as_deref(), Some("Spider-Man 2026 1080p"));
    }

    #[test]
    fn detail_page_magnet_and_metadata_are_extracted() {
        let html = r#"<html><head><title>Spider-Man.Brand.New.Day.2026.1080p.WEBRip - The Pirate Bay</title></head>
        <body><h1>Spider-Man.Brand.New.Day.2026.1080p.WEBRip</h1>
        <a href="magnet:?xt=urn:btih:2EE672984434179AA8A7C5D2EBD0A94B38EB2960&amp;dn=Spider-Man&amp;tr=udp%3A%2F%2Fx">Get this torrent</a>
        <div>Size: 2.7 GiB &nbsp; Seeders: 5,834</div></body></html>"#;
        let c = candidate_from_detail(
            html,
            "https://thepiratebay.site/torrent/84649481/Spider-Man",
            None,
        )
        .expect("candidate");
        assert_eq!(c.name, "Spider-Man.Brand.New.Day.2026.1080p.WEBRip");
        assert_eq!(c.infohash.as_deref(), Some("2ee672984434179aa8a7c5d2ebd0a94b38eb2960"));
        assert_eq!(c.seeders, Some(5834));
        assert!(c.size_bytes.unwrap() > 2_800_000_000 && c.size_bytes.unwrap() < 3_000_000_000);
        assert_eq!(c.quality.as_deref(), Some("1080p"));
        assert!(c.source_url.contains("&dn=Spider-Man&"));
    }

    #[test]
    fn challenge_pages_are_detected() {
        assert!(is_challenge_page("<title>Just a moment...</title>"));
        assert!(!is_challenge_page("<table><tr><td>results</td></tr></table>"));
    }

    #[test]
    fn quality_is_read_from_the_title() {
        assert_eq!(quality_of("The.Matrix.1999.1080p.BluRay"), Some("1080p".into()));
        assert_eq!(quality_of("The Matrix 1999 720p"), Some("720p".into()));
        assert_eq!(quality_of("The Matrix 1999"), None);
    }
}
