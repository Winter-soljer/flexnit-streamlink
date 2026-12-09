# SPIKE — Phase 0 findings

Measured on Windows 11, `rustc 1.99.0 (x86_64-pc-windows-msvc)`, release build,
home connection, `librqbit 9.1.0`. Peers discovered through DHT + the trackers
embedded in the torrents.

Corpus: Creative Commons / public-domain films only (Blender Foundation
releases mirrored by webtorrent.io). No third-party index was involved.

## Verdict

**The architecture holds.** Progressive playback from a partial swarm works,
seeking works, and both MP4 and WebM/MKV play over plain HTTP range requests
without a remux step. The libtorrent/JNI fallback is not needed.

## The keystone question, answered

> Does `librqbit` allow the caller to control piece priorities?

Yes, implicitly but sufficiently. `ManagedTorrent::stream(file_id)` returns a
handle that is both `AsyncRead` and `AsyncSeek`, and keeps a **32 MiB readahead
window per stream** (`PER_STREAM_BUF_DEFAULT` in `torrent_state/streaming.rs`).
Multiple streams are interleaved piece-by-piece. `seek()` updates the stream
position, which changes the piece queue on the next scheduler pass.

Consequences:

- Seek latency is bounded by *piece acquisition* for the new position, not by
  an API limitation. No custom scheduler needed for v1.
- There is no way to express an explicit deadline or per-piece priority. The
  engine is optimistic: it fetches the next 32 MiB as fast as the swarm allows.
  That is fine for streaming, but it means the buffer depth is fixed, not
  bitrate-aware.
- rqbit also prioritises the **first and last piece of every file**
  (`FileInfo::iter_piece_priorities`). That is why `ffprobe` can read an MP4
  whose `moov` sits at the tail almost immediately.

## Measurements

| Metric | Sintel (124 MiB MP4) | Cosmos Laundromat (210 MiB MP4) | Tears of Steel (545 MiB WebM) |
| --- | --- | --- | --- |
| `prepare` (metadata + verify) | 1.44 s | 1.58 s | 1.36 s |
| Time to first byte, cold seek @70 % | — | **0.31 s** | 1.84 s¹ |
| Time to first byte, head | 0.74 s | 0.02 s (warm) | — |
| 4 MiB range, cold | 13.2 s (0.30 MB/s) | 9.4 s (0.45 MB/s) | — |
| 4 MiB range, warm | — | 5.5 s (0.76 MB/s) | — |
| Full download | 123.3 MiB in 35.3 s (**3.5 MiB/s**) | — | — |
| `ffprobe` over the stream | 0.56 s | ok | ok |
| Decode 15–20 s of video | 0.36 s | — | 2.35 s |

¹ Not a clean cold measurement: 257 MiB of that torrent was already on disk from
an earlier run, and the initial check reported `have 257.0Mi / needed 287.9Mi`.

Reads: `curl -w '%{time_starttransfer}'` against `/api/media/{key}/stream`.
Playback: `ffmpeg -i <stream-url> -t N -f null -` and `ffmpeg -ss 600` for the
warm seek test.

### What the numbers mean

- **Prepare is cheap** (~1.5 s) because `list_only` fetches the `.torrent` and
  metadata without touching file contents, and the infohash/size checks are
  local.
- **Cold seek is sub-second** to first byte, then bounded by swarm throughput.
  A 4 MiB read that takes 10 s is a ~0.4 MB/s swarm, not an engine problem. On
  the well-seeded Sintel swarm the same file moved at 3.5 MiB/s sustained.
- **Availability is the real variable.** Same engine, same machine, 0.3 MB/s to
  3.5 MB/s depending on which swarm you ask. Any product on top of this has to
  surface swarm health, not assume it.

## Assumptions that died

| Assumption | Reality |
| --- | --- |
| WebSeeds give an HTTP fallback | **Not supported by `librqbit` 9.1.0.** No `url-list`/webseed handling anywhere in the crate. Swarm-only. This would need libtorrent or a custom downloader. |
| Browser WebTorrent covers the web client | Already known: WebRTC-only, cannot reach normal peers. Confirmed by the fact that all these torrents carry `wss://` trackers alongside `udp://` ones — those peers are invisible to a TCP/uTP client. |
| MP4 tail-`moov` needs a remux | Not in practice here. rqbit's first/last-piece priority makes `moov`-at-tail probes fast, and `ffprobe` worked on every file. Remux stays a *fallback for pathological containers*, not a core component. |
| MIME can be taken from the catalog | It lies. The Tears of Steel catalog row said `video/mp4`; the largest file is a 545 MiB **WebM**. Extension now wins, with a warning when the catalog disagrees. |

## Bugs the spike caught (fixed)

1. **`file_path_hint` matched a sidecar.** `"tears"` resolved to a 4,850-byte
   subtitle instead of the 545 MiB video. The picker now prefers the largest
   *video* match before falling back to any match.
2. **`mime_hint` overrode the real container.** Serving a WebM as `video/mp4`
   confuses strict players. Extension now takes precedence; the hint is only a
   fallback.
3. Both bugs are the same class of failure: **the catalog row is a claim, the
   torrent is the truth.** Verification (`expected_infohash`, `expected_size`)
   is what keeps claims honest, and it was empty in the seed data — which is
   exactly why bug 1 got through.

## Still unproven

- **Android / Media3.** Not tested here. Matroska support in Media3 depends on
  the device and API level, so `video/x-matroska` rows may need a transcode or a
  per-device capability check.
- **Bitrate-aware buffering.** 32 MiB is fixed. For a 20 Mbps 4K stream that is
  ~13 s of buffer; for a 1 Mbps stream it is ~4 minutes. Fine, but it is not
  tuned per media.
- **Cold-start under load.** One viewer at a time. Concurrent streams compete
  for the same swarm and the same disk.
- **Cache eviction.** Implemented as naive LRU over torrent folders, never
  exercised against the cap.
- **Long-run stability.** Sessions were minutes, not hours.

## Dead-swarm behaviour (guards added)

Measured with a valid `.torrent` whose infohash has no swarm, plus a magnet with
no peers/trackers, on an isolated instance with DHT disabled.

| Case | Before | After |
| --- | --- | --- |
| `stream` on a dead swarm | `206` + headers, then **0 bytes forever**; status stayed `live`, 0 downloaded | **`503` in 5.1 s** with an explicit "not playable / 0 peers" message |
| `prepare` on a dead magnet | **90.1 s**, then `502` | **15.1 s**, then `502` |
| Healthy `prepare` while a dead one is in flight | **89.6 s** (blocked by a global lock) | **2.0 s** (per-key lock) |
| Healthy `prepare` with nothing in flight | 0.60 s | 0.60 s |

The dead swarm used to be invisible: a player got a valid `206` and buffered
indefinitely. Now `status` exposes `peers`/`seeders`/`playable`, `stream`
refuses to start a body it cannot fill, and a mid-stream stall aborts the body
after `--stall-timeout-secs`. `scripts/make_dead_torrent.py` and
`catalog/dead-seed.json` reproduce the case.

## Phase A: sources, TMDB and review

Phase A turned the single-row `media` catalog into a `sources` table and added
ingestion without changing the playback path. Verified against a mock TMDB
server so the flow is deterministic:

| Step | Result |
| --- | --- |
| Migrate the old `media` table | 5 legacy rows copied in as `approved` / `legacy`; public JSON omits `source_url` |
| Seed import | 5 rows imported as `approved` / `seed` |
| Import movie candidate (TMDB 603) | key `tmdb:603:1080p`, title/year filled, **auto 91%**, status `pending` |
| Import wrong-year candidate | **review 71%**, reason `year mismatch (2003 vs 1999)`; kept as `rejected` with its audit trail |
| Import TV S01E03 (TMDB 1399) | key `tmdb:1399:s01e03:1080p`, episode metadata resolved, **auto 100%** |
| Approve / reject in the review page | pending→approved count updated; rejected row disappeared from public `/api/media` |
| Public `/api/tmdb/603` | metadata + approved sources, ordered by priority, no magnet |
| Admin `/api/admin/sources/{key}` | includes the magnet |
| Playback after the schema change | prepare 2.37 s, 34 peers, warm range `206` in **4.4 ms** |
| Download endpoint | `206`, `Content-Disposition: attachment`, `Content-Range`, resumable |

One real bug surfaced during this pass: the matcher was comparing TMDB's runtime
to the runtime copied from TMDB, so the signal always matched. It now scores only
an *admin/ffprobe-supplied* runtime; the 720p re-import dropped from 91% to 83%
with no tautological runtime reason.

The review page was exercised end to end in Chromium: approve, edit-prefill
(key/title/TMDB/season/episode), TMDB search and "Use", with zero console
errors. TV file selection (`SxxEyy`, season packs, bare episode numbers) is unit
tested, not yet exercised against a real multi-episode pack.

## Resolver: archive.org, and why it is catalog-only

`src/archive.rs` implements `Resolver` against archive.org's public
collections. Search → score → fill the form works:

| Step | Result |
| --- | --- |
| `GET /api/admin/candidates?tmdb_id=10331` | 15 candidates, top match **auto 83%**, ~1.3 s |
| "Use" on a TMDB hit | title/year/id filled *and* best candidate placed in `source_url` |
| Import | `tmdb:10331` pending, `expected_size` left empty (see below) |
| Re-import over a rejected key | replaces the row and returns it to pending, instead of `409` |
| Approve + prepare | **4.26 s**, selected `...mp4` (430 MB) from a 414 MB item |

Playback then failed, and the cause is structural rather than a bug:

```
Range: bytes=0-1048575  ->  206, 0 bytes, curl 18 (closed after the 15 s stall)
engine: peers 0, downloaded 0
torrent: announce http://bt1.archive.org:6969 (dead) + url-list (webseed)
librqbit 9.1: no url-list / webseed / BEP 19 code anywhere in the crate tree
```

So archive.org items are webseed-only, and this engine has no webseed path. The
row prepares, reports `playable: true` briefly while a peer is visible, then
stalls — exactly the failure the guards were built to surface. A candidate from
an index with live swarms does not have this problem; the adapter is the variable,
not the pipeline.

Two smaller things this pass caught:

1. `expected_size` is verified against the **selected file** length, not the
   torrent total. Auto-filling archive.org's `item_size` (whole item, including
   extras) would have made every multi-file item fail `prepare` with `502`. The
   UI no longer fills size from a candidate.
2. A rejected key used to block re-import forever (`409`), which made "reject
   this bad link, try another" impossible. Re-import now replaces a rejected row.

## Resolver: TPB (ApiBay + HTML detail-page fallback)

`src/tpb.rs` replaced archive.org as the wired adapter. Two findings drove it:

1. The TPB web search (`/s/?q=…&category=0&orderby=99`) is JavaScript-rendered
   and Cloudflare-wrapped from a server IP, and its rows carry no magnets —
   each row links to a detail page where the magnet lives.
2. The JSON the page renders from, `apibay.org/q.php?q=…&cat=200`, is *not*
   wrapped: it returns `info_hash`, size and seeders in one call, so magnets
   can be built (with public trackers) without any detail-page round trip.

The adapter tries ApiBay first (release-shaped queries: title+year,
`SxxEyy`), then falls back to scraping mirrors: parse search rows, follow up
to five detail pages concurrently, extract magnet/name/size/seeders.
Bot-check pages are detected and skipped.

Verified live (31 unit tests, release build clean):

| Step | Result |
| --- | --- |
| `GET /api/admin/candidates?q=Spider-Man+Brand+New+Day&year=2026` | 15 candidates, top auto 83%, 5,492 seeders |
| `GET /api/admin/candidates?tmdb_id=603` | 15 candidates (TMDB title/year reused) |
| Review page: TMDB search → Use | `source_url` filled from tpb magnet, zero console errors |
| Import → approve → prepare (throwaway instance) | prepare 2.19 s, 582 peers, correct file selected, infohash verified |
| `.env` (`FLEXNIT_TMDB_API_KEY`) | picked up at startup, no env var on the command line |

## Recommended next steps

1. Pin `expected_infohash` + `expected_size` for every catalog row after the
   first successful prepare (the engine already logs both).
2. Test the Phase A flow against a real multi-episode season pack; verify
   `prepare` lands on the requested episode.
3. ~~Point the resolver at an index with live swarms.~~ Done: TPB adapter
   (item above). Still open: a real multi-episode season-pack prepare test,
   and pinning `expected_size` after first successful prepare (item 1).
4. Test on a real Android device with Media3 before designing the client
   around Matroska.
5. Only if webseed support becomes a product requirement: evaluate libtorrent
   (C++/JNI) — that is the single biggest cost multiplier in this design. It is
   also the only way archive.org items become streamable here.
