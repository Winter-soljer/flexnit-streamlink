# flexnit-engine

A BitTorrent **streaming engine**: resolve a catalog entry to a torrent, verify
it, then serve the video file over HTTP with byte-range reads backed by
piece-priority scheduling.

It is deliberately *not* a movie app. The catalog is curated; there is no
public indexer. What it now has is a small **review console** for turning
candidates into approved sources, because a TMDB id is metadata, not a file.
The engine is the part that is hard, and the part that stays the same when the
source layer changes.

```
TMDB id ──► candidate ──► review ──► approved source ──► list_only add
                                                              │
                                                              ▼
                       Media3 / ffplay  ◄── HTTP range reads ◄── swarm
```

## Why this shape

`librqbit::ManagedTorrent::stream(file_id)` returns an `AsyncRead + AsyncSeek`
handle over a partially downloaded file. Internally it keeps a per-stream
**32 MiB readahead window** and asks the swarm for those pieces, interleaving
across active streams. Seeking updates the stream position, which re-prioritises
the piece queue — so `seek()` *is* the seek path, with no extra scheduling code.

That answers the biggest open question in the original plan: librqbit does
expose seek-aware prioritisation, so the libtorrent/JNI fallback is not needed
for v1.

What it does **not** do: validate containers, remux, or use web seeds. See
`SPIKE.md`.

## Measured on real swarms

Half a day of Phase 0 testing is written up in `SPIKE.md`. Short version:

- `prepare` (metadata + hash/size verification): **~1.5 s**
- cold seek to 70 % of a 210 MiB film: **0.31 s to first byte**
- 124 MiB film fully downloaded in **35 s** (3.5 MiB/s from the swarm)
- `ffprobe` and `ffmpeg` decode both work over the range endpoint, MP4 and
  WebM/Matroska, no remux

Availability is the variable, not the engine: the same code moved between
0.3 MB/s and 3.5 MB/s depending on which swarm it was talking to.

## Content rules

Two rules exist because the spike proved both were violated by the seed data:

- **The file extension wins over `mime_hint`.** Serving WebM as `video/mp4`
  breaks strict players. The hint is only used when the extension is unknown.
- **A `file_path_hint` must resolve to a video file.** A hint like `"tears"`
  will otherwise match a 4 KiB subtitle and serve that instead of the film.

`expected_infohash` and `expected_size` are the real defence against both
classes of mistake. Fill them in once a row has been verified.

## Running

```powershell
cargo build --release
.\target\release\flexnit-engine.exe --data-dir .\data --port 8080 --api-key poc-key
```

First run creates `data\catalog.sqlite` and seeds it from `catalog/seed.json`.
Torrent data lands in `data\downloads`, session state in `data\session`.

Operational flags: `--api-key` (or `FLEXNIT_API_KEY`) requires `x-api-key`, or
`?key=` for players that cannot set headers. `--metadata-timeout-secs` (15),
`--availability-timeout-secs` (5) and `--stall-timeout-secs` (15) bound the
failure paths described below.

Metadata lookup is optional: set `--tmdb-api-key` (or
`FLEXNIT_TMDB_API_KEY`) to a v3 key or v4 bearer token, and optionally
`--tmdb-base` for a proxy. Without a key the catalog and playback still work;
only TMDB lookup and match scoring are disabled.

A `.env` file in the working directory is loaded at startup (via `dotenvy`),
so secrets can stay off the command line:

```
FLEXNIT_TMDB_API_KEY=...
FLEXNIT_API_KEY=...
```

Precedence: CLI flags > real environment variables > `.env`.

`--import-seed` re-imports `catalog/seed.json` at startup. The same operation is
available at `POST /api/admin/import-seed`.

## API

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/api/health` | liveness, active count, whether TMDB is configured |
| `GET` | `/api/stats` | egress, streams, cache, uptime |
| `GET` | `/api/media` | approved sources with prepared/download progress |
| `GET` | `/api/media/{key}` | approved source plus runtime status |
| `POST` | `/api/media/{key}/prepare` | resolve, verify, start the swarm |
| `GET` | `/api/media/{key}/stream` | byte-range stream (206/200/416, or 503 when not playable) |
| `GET` | `/api/media/{key}/download` | same bytes as an attachment; prepares on demand and stays range-capable |
| `DELETE` | `/api/media/{key}` | drop the torrent and delete its files |
| `GET` | `/api/tmdb/{id}` | TMDB metadata + approved sources, ordered by priority |
| `GET` | `/api/tmdb/{id}/sources` | approved sources only |
| `GET` | `/api/search?q=&media_type=&year=` | TMDB search (the ingestion seam) |
| `POST` | `/api/resolve` | client-assisted resolve: existing approved source, else matcher auto-approve (strong + seeded) or pending; `preferred_quality` ranks resolutions |
| `POST` | `/api/media/{key}/report` | user mismatch report: demotes the source to pending with the reason attached |
| `GET` | `/api/admin/sources?status=` | every source, including pending/rejected |
| `POST` | `/api/admin/sources` | import a candidate (defaults to `pending`) |
| `GET` | `/api/admin/sources/{key}` | one source, including its magnet/`.torrent` URL |
| `PATCH` | `/api/admin/sources/{key}` | correct metadata, priority or source |
| `POST` | `/api/admin/sources/{key}/approve` | make it servable |
| `POST` | `/api/admin/sources/{key}/reject` | terminal; drops an active torrent and its files |
| `POST` | `/api/admin/sources/{key}/pending` | return it to the review queue |
| `GET` | `/api/admin/tmdb/{id}` | all sources for an id, any status |
| `GET` | `/api/admin/candidates?tmdb_id=&q=` | ask the resolver for source links, scored by the matcher |
| `POST` | `/api/admin/import-seed` | re-import the seed catalog |
| `GET` | `/api/admin/stats` | counts by review state + active torrents |

`prepare` fails with `502` if the infohash or file size does not match the
catalog row. That is the verification gate: a torrent being reachable is not
proof it is the right file.

Public projections deliberately omit `source_url`: magnets do not leak out of
the engine. Admin responses include it.

### Sources and review

The catalog is now a `sources` table, many rows per TMDB identity:

- `status`: `pending` → `approved` → servable. `rejected` is retained for audit
  and never served. `/api/media`, `/prepare`, `/stream` and `/download` all
  require `approved`.
- `kind`: `torrent` (handled by the engine) or `embed` (stored for the client's
  existing fallback).
- `media_type` + `season`/`episode`: TV rows; `prepare` selects the matching
  `SxxEyy` file inside a pack instead of blindly taking the largest file.
- `priority`: lower wins when `/api/tmdb/{id}` orders sources.
- `match_score` / `match_note`: advisory matcher output, attached on import. A
  high score is a hint for the reviewer, never an automatic approval.

The review console is at `/review`. It lists pending/approved/rejected rows,
imports candidates, searches TMDB, and lets an admin approve, reject, correct or
return a row to pending. It uses the same API key (`?key=` or the key field).

Clicking **Use** on a TMDB hit fills title/year/id *and* asks the resolver for
source links (`GET /api/admin/candidates`). The best-scoring candidate is placed
in `source_url`; the rest are listed so the reviewer can pick another. A link you
pasted by hand is never overwritten.

### Resolver

`src/resolver.rs` defines the seam; `src/tpb.rs` is the active adapter. It
searches The Pirate Bay and returns magnets with seeders/size/quality:

1. **ApiBay JSON first** (`apibay.org/q.php?q=…&cat=200`) — the API the TPB
   web UI renders from. One call returns `info_hash`, size and seeders per
   torrent, so magnets (with public trackers baked in) are built directly.
   Queries are release-shaped: title + year, or `SxxEyy` for episodes.
2. **HTML fallback** — mirrors such as `thepiratebay.site/s/?q=…&category=0&orderby=99`
   only render search *rows*; the magnet lives on each torrent's detail
   page. The adapter parses the rows, follows up to five detail links
   concurrently, and extracts the magnet, name, size and seeders from each
   detail page. Cloudflare bot-check pages are detected and skipped.

Datacenter egress (e.g. Render) gets `403` from ApiBay/Cloudflare, so on
the hosted engine clients search the index themselves (Tauri `apibay_search`
command) and hand candidates to `POST /api/resolve`; the hosted
`/api/admin/candidates` remains for local/manual ingestion.

Disable with `--no-resolver`. (`src/archive.rs` remains in-tree as the
previous adapter; archive.org `.torrent`s are webseed-only and librqbit 9.1
has no BEP 19 support, so those rows prepare but never stream.)

### When the swarm is dead

A dead swarm must not look like a slow one. Three guards enforce that:

- `status` (and therefore `/api/media` and `/prepare`) carries `peers`,
  `seeders` and `playable`. `playable` is true when the file is finished, some
  of it is on disk, or at least one peer is reachable.
- `stream` returns `503` if the torrent is not playable within
  `--availability-timeout-secs`, instead of sending a `206` that never fills.
- If bytes stop arriving mid-stream, the response body aborts after
  `--stall-timeout-secs` so the player can retry rather than buffer forever.

Prepares take a per-key lock, not a global one: a dead key stalls only itself,
never the rest of the catalog. A magnet with no peers fails after
`--metadata-timeout-secs` (default 15 s).

### Playback

```powershell
# after prepare
ffplay -headers "Range: bytes=0-" http://127.0.0.1:8080/api/media/sintel/stream

# resumable download (same bytes, attachment disposition)
curl -C - -O "http://127.0.0.1:8080/api/media/sintel/download?key=poc-key"
```

Any player that issues HTTP range requests works the same way (Media3
`DataSource` on Android, `mpv`, `vlc`, a browser `<video>` tag).

## Catalog

`catalog/seed.json` ships with Creative Commons / public-domain films (Blender
Foundation shorts, an Internet Archive mirror). It is imported as **approved**
rows (`provenance: seed`), which is the Option 3 bootstrap: curated content now,
an automated resolver later.

Each row may carry `license`, `tmdb_id`, `expected_infohash` and
`expected_size`. The last two are optional but pin the content once you trust a
source. Rows with no `tmdb_id` still play; they simply do not participate in
TMDB discovery.

Ingestion is a separate stage from playback:

```
TMDB id ──► Resolver ──► Candidate ──► matcher ──► pending row
                                                      │
                                               review page
                                                      │
                                               approved row
```

`src/resolver.rs` defines the `Resolver` trait and normalized `Candidate`
shape; `src/archive.rs` is the shipped adapter. The reviewer is the gate: a
candidate never becomes servable without approval, so adding an index cannot
silently change what the engine serves.

## Layout

```
src/main.rs       bootstrap, CLI, HTTP server
src/api.rs        routes, playback/download, admin + review API
src/engine.rs     session, prepare/verify, only_files selection, LRU eviction
src/catalog.rs    SQLite sources table, migration, seed import
src/selection.rs  movie/TV file choice (SxxEyy, season packs, hints)
src/matcher.rs    advisory title/year/season/runtime scoring
src/resolver.rs   Resolver trait + Candidate shape (the seam)
src/tpb.rs        TPB adapter (ApiBay JSON, then HTML search -> detail pages)
src/archive.rs    archive.org adapter (search -> .torrent URLs; not wired)
src/tmdb.rs       movie/TV/episode lookup and search
src/stream.rs     Range header parsing (unit tested)
static/index.html  browser player console
static/review.html minimal approve/reject/correct queue
scripts/spike.ps1  measurement harness used to fill SPIKE.md
```
