use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{anyhow, bail, Context, Result};
use librqbit::{
    api::TorrentIdOrHash, AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig,
    ListOnlyResponse, ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig,
};
use serde::Serialize;
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

use crate::{
    catalog::Source,
    selection::{self, Criteria, FileEntry},
};

/// A torrent that has been resolved, verified and is ready to serve.
pub struct ActiveMedia {
    pub media_key: String,
    /// `librqbit::TorrentId` is a private alias for `usize`.
    pub torrent_id: usize,
    pub handle: Arc<ManagedTorrent>,
    pub file_id: usize,
    pub file_len: u64,
    pub file_name: String,
    pub info_hash: String,
    pub mime: String,
    pub title: String,
    /// Response bodies currently reading this torrent. Nothing is evicted
    /// while this is non-zero.
    readers: AtomicUsize,
    /// Unix millis of the last reader attach/detach. The idle reaper deletes
    /// the torrent (and its files) once this is older than the idle TTL.
    last_activity_ms: AtomicU64,
}

impl ActiveMedia {
    fn touch(&self) {
        self.last_activity_ms
            .store(now_millis(), Ordering::Relaxed);
    }

    pub fn readers(&self) -> usize {
        self.readers.load(Ordering::Acquire)
    }
}

/// Keeps an entry pinned while a response body is alive. Dropping it — on
/// completion, abort, or client disconnect — starts the idle clock.
pub struct ReaderGuard {
    media: Arc<ActiveMedia>,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.media.readers.fetch_sub(1, Ordering::AcqRel);
        self.media.touch();
    }
}

/// How `remove`/`release` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOutcome {
    Removed,
    /// Still being read by this many response bodies.
    Busy(usize),
    Missing,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaStatus {
    pub media_key: String,
    pub title: String,
    pub file_len: u64,
    pub downloaded_bytes: u64,
    pub progress: f64,
    pub finished: bool,
    pub state: String,
    /// Live + connecting + queued peers.
    pub peers: u32,
    /// Peers currently flagged as seeders.
    pub seeders: u32,
    /// True when a player can actually get bytes: finished, some of the file is
    /// already on disk, or at least one peer is reachable. A dead swarm is
    /// `playable: false`, which lets the API fail fast instead of streaming
    /// a response that never fills.
    pub playable: bool,
}

pub struct Engine {
    session: Arc<Session>,
    active: RwLock<HashMap<String, Arc<ActiveMedia>>>,
    /// One lock per media key, so a dead key stalls only itself instead of the
    /// whole catalog behind a single global prepare lock.
    prepare_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    data_dir: PathBuf,
    cache_cap_bytes: u64,
    /// How long metadata resolution may take before prepare fails.
    metadata_timeout: Duration,
    /// How long the stream endpoint waits for a torrent to become playable.
    availability_timeout: Duration,
}

impl Engine {
    pub async fn new(
        data_dir: &Path,
        cache_cap_bytes: u64,
        no_dht: bool,
        metadata_timeout: Duration,
        availability_timeout: Duration,
    ) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("creating data dir {}", data_dir.display()))?;

        let opts = SessionOptions {
            dht: if no_dht {
                None
            } else {
                Some(DhtSessionConfig::default())
            },
            fastresume: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(data_dir.join("session")),
            }),
            ..Default::default()
        };

        let session = Session::new_with_opts(data_dir.to_path_buf(), opts)
            .await
            .context("creating librqbit session")?;

        info!(dir = %data_dir.display(), "torrent session ready");

        Ok(Self {
            session,
            active: RwLock::new(HashMap::new()),
            prepare_locks: Mutex::new(HashMap::new()),
            data_dir: data_dir.to_path_buf(),
            cache_cap_bytes,
            metadata_timeout,
            availability_timeout,
        })
    }

    pub async fn get(&self, media_key: &str) -> Option<Arc<ActiveMedia>> {
        self.active.read().await.get(media_key).cloned()
    }

    /// Pin an entry for the lifetime of a response body.
    pub async fn acquire_reader(
        &self,
        media_key: &str,
    ) -> Option<(Arc<ActiveMedia>, ReaderGuard)> {
        // Held under the read lock so a concurrent reaper (write lock) either
        // sees this reader or removes the entry before we attach.
        let media = self.active.read().await.get(media_key).cloned()?;
        media.readers.fetch_add(1, Ordering::AcqRel);
        media.touch();
        Some((media.clone(), ReaderGuard { media }))
    }

    /// Total response bodies currently reading torrents.
    pub async fn reader_count(&self) -> usize {
        self.active.read().await.values().map(|m| m.readers()).sum()
    }

    /// Bytes currently held on disk by the cache.
    pub fn cache_bytes(&self) -> u64 {
        dir_size(&self.data_dir).unwrap_or(0)
    }

    pub async fn active_keys(&self) -> HashSet<String> {
        self.active.read().await.keys().cloned().collect()
    }

    /// Resolve a catalog row into a servable torrent.
    ///
    /// Flow: `list_only` add (metadata only, no download) -> pick the video file
    /// -> verify infohash/size -> re-add with `only_files = [file]` so the
    /// swarm only carries the bytes we actually stream.
    pub async fn prepare(&self, row: &Source) -> Result<Arc<ActiveMedia>> {
        if let Some(existing) = self.get(&row.media_key).await {
            existing.touch();
            return Ok(existing);
        }

        let _guard = {
            let key_lock = {
                let mut locks = self.prepare_locks.lock().await;
                locks
                    .entry(row.media_key.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone()
            };
            key_lock.lock_owned().await
        };
        if let Some(existing) = self.get(&row.media_key).await {
            existing.touch();
            return Ok(existing);
        }

        self.evict_if_needed(&row.media_key).await;

        let list = self.resolve_metadata(row).await?;
        let info_hash = list.info_hash.as_string();

        if let Some(expected) = row
            .expected_infohash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !expected.eq_ignore_ascii_case(&info_hash) {
                bail!(
                    "infohash mismatch for {}: catalog expects {expected}, swarm resolved {info_hash}",
                    row.media_key
                );
            }
        }

        let files: Vec<FileEntry> = list
            .info
            .iter_file_details()
            .enumerate()
            .map(|(index, detail)| FileEntry {
                index,
                name: detail.filename.to_pathbuf().to_string_lossy().to_string(),
                len: detail.len,
            })
            .collect();
        let criteria = Criteria {
            season: row.season,
            episode: row.episode,
            hint: row.file_path_hint.as_deref(),
        };
        let (file_id, file_len) = selection::pick_file(&files, &criteria)
            .with_context(|| format!("choosing a file for {}", row.media_key))?;

        if let Some(expected_size) = row.expected_size {
            if expected_size >= 0 && expected_size as u64 != file_len {
                bail!(
                    "size mismatch for {}: catalog expects {expected_size} bytes, torrent file is {file_len}",
                    row.media_key
                );
            }
        }

        // Re-add with an explicit file selection. Metadata is already in hand,
        // so this add returns immediately and never pulls unrelated files.
        let resp = self
            .session
            .add_torrent(
                AddTorrent::TorrentFileBytes(list.torrent_bytes.clone()),
                Some(AddTorrentOptions {
                    only_files: Some(vec![file_id]),
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await
            .context("adding torrent with file selection")?;

        let (torrent_id, handle) = match resp {
            AddTorrentResponse::Added(id, h) | AddTorrentResponse::AlreadyManaged(id, h) => (id, h),
            AddTorrentResponse::ListOnly(_) => bail!("unexpected list_only response"),
        };

        let metadata = self.wait_for_metadata(&handle, &row.title).await?;
        let actual_len = metadata
            .file_infos
            .get(file_id)
            .map(|f| f.len)
            .ok_or_else(|| anyhow!("file {file_id} vanished after add"))?;

        if actual_len != file_len {
            bail!(
                "file length changed between list and add for {}: {file_len} vs {actual_len}",
                row.media_key
            );
        }

        let mime = resolve_mime(
            &metadata.file_infos[file_id].relative_filename,
            row.mime_hint.as_deref(),
        );

        info!(
            key = %row.media_key,
            info_hash = %info_hash,
            file_id,
            file_len,
            mime = %mime,
            "prepared",
        );

        let media = Arc::new(ActiveMedia {
            media_key: row.media_key.clone(),
            torrent_id,
            handle,
            file_id,
            file_len,
            file_name: metadata.file_infos[file_id]
                .relative_filename
                .to_string_lossy()
                .to_string(),
            info_hash,
            mime,
            title: row.title.clone(),
            readers: AtomicUsize::new(0),
            last_activity_ms: AtomicU64::new(now_millis()),
        });

        self.active
            .write()
            .await
            .insert(row.media_key.clone(), media.clone());

        Ok(media)
    }

    async fn resolve_metadata(&self, row: &Source) -> Result<ListOnlyResponse> {
        let url = row.source_url.clone();

        for _attempt in 0..3 {
            let resp = tokio::time::timeout(
                self.metadata_timeout,
                self.session.add_torrent(
                    AddTorrent::Url(url.clone().into()),
                    Some(AddTorrentOptions {
                        list_only: true,
                        ..Default::default()
                    }),
                ),
            )
            .await;

            match resp {
                Ok(Ok(AddTorrentResponse::ListOnly(list))) => return Ok(list),
                Ok(Ok(AddTorrentResponse::AlreadyManaged(_, handle))) => {
                    // A previous attempt timed out while rqbit kept the torrent
                    // in the session and kept announcing/pulling metadata from
                    // the swarm. Keep waiting on that same torrent: deleting it
                    // would throw away every collected peer and restart DHT
                    // discovery from zero on each call.
                    let meta = tokio::time::timeout(self.metadata_timeout, async {
                        loop {
                            if let Ok(m) = handle.with_metadata(Arc::clone) {
                                return m;
                            }
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    })
                    .await
                    .with_context(|| {
                        format!(
                            "timed out waiting for existing metadata for {}",
                            row.media_key
                        )
                    })?;

                    return Ok(ListOnlyResponse {
                        info_hash: handle.info_hash(),
                        info: meta.info.clone(),
                        only_files: None,
                        output_folder: PathBuf::new(),
                        seen_peers: Vec::new(),
                        torrent_bytes: meta.torrent_bytes.clone(),
                    });
                }
                Ok(Ok(other)) => bail!(
                    "expected list_only for {}, got {}",
                    row.media_key,
                    response_name(&other)
                ),
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => continue,
            }
        }

        bail!(
            "could not resolve metadata for {} (torrent kept in session; a retry continues discovery)",
            row.media_key
        )
    }

    async fn wait_for_metadata(
        &self,
        handle: &Arc<ManagedTorrent>,
        title: &str,
    ) -> Result<Arc<librqbit::TorrentMetadata>> {
        let deadline = SystemTime::now() + self.metadata_timeout;
        loop {
            if let Ok(metadata) = handle.with_metadata(Arc::clone) {
                return Ok(metadata);
            }
            if SystemTime::now() > deadline {
                bail!("torrent metadata for {title} did not resolve in time");
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    pub async fn status(&self, media_key: &str) -> Option<MediaStatus> {
        let media = self.get(media_key).await?;
        let stats = media.handle.stats();
        let downloaded = stats
            .file_progress
            .get(media.file_id)
            .copied()
            .unwrap_or(0);
        let progress = if media.file_len == 0 {
            0.0
        } else {
            (downloaded as f64 / media.file_len as f64).min(1.0)
        };

        // `live` is None while the torrent is still initializing, so treat that
        // as "no peers yet" rather than pretending it is healthy.
        let (peers, seeders) = stats
            .live
            .as_ref()
            .map(|live| {
                let p = &live.snapshot.peer_stats;
                (p.live + p.connecting + p.queued, p.live_seeders)
            })
            .unwrap_or((0, 0));

        let playable = stats.finished || downloaded > 0 || peers > 0;

        Some(MediaStatus {
            media_key: media.media_key.clone(),
            title: media.title.clone(),
            file_len: media.file_len,
            downloaded_bytes: downloaded,
            progress,
            finished: stats.finished,
            state: stats.state.to_string(),
            peers,
            seeders,
            playable,
        })
    }

    /// Wait briefly for a torrent to become servable, then return the last
    /// status. Callers must check `playable`; a dead swarm ends here instead of
    /// producing a stream that never fills.
    pub async fn wait_playable(&self, media_key: &str) -> Option<MediaStatus> {
        let deadline = Instant::now() + self.availability_timeout;
        loop {
            let status = self.status(media_key).await?;
            if status.playable || Instant::now() >= deadline {
                return Some(status);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Remove a torrent immediately, unless a response body is still reading
    /// it. Used by `DELETE /api/media/{key}` and the client's completion hint.
    pub async fn remove(&self, media_key: &str) -> Result<RemoveOutcome> {
        let media = {
            let mut active = self.active.write().await;
            match active.get(media_key) {
                Some(m) if m.readers() > 0 => return Ok(RemoveOutcome::Busy(m.readers())),
                Some(_) => active.remove(media_key).expect("presence checked above"),
                None => return Ok(RemoveOutcome::Missing),
            }
        };
        self.delete_torrent(media.torrent_id).await?;
        Ok(RemoveOutcome::Removed)
    }

    /// Same as [`remove`], phrased for the client's "download finished" hint.
    pub async fn release(&self, media_key: &str) -> Result<RemoveOutcome> {
        self.remove(media_key).await
    }

    /// Delete entries nobody has read for `ttl`. The entries are detached from
    /// the map first, so a new reader gets a clean "prepare again" instead of
    /// racing a torrent that is about to be deleted.
    pub async fn reap_idle(&self, ttl: Duration) -> usize {
        if ttl.is_zero() {
            return 0;
        }
        let cutoff = now_millis().saturating_sub(ttl.as_millis() as u64);
        let mut released: Vec<(String, usize)> = Vec::new();
        {
            let mut active = self.active.write().await;
            let stale: Vec<String> = active
                .iter()
                .filter(|(_, m)| {
                    m.readers() == 0 && m.last_activity_ms.load(Ordering::Relaxed) <= cutoff
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in stale {
                if let Some(media) = active.remove(&key) {
                    released.push((key, media.torrent_id));
                }
            }
        }

        for (key, torrent_id) in &released {
            // A response body may have just dropped; give its file handle a
            // moment to close (Windows refuses to delete open files).
            tokio::time::sleep(Duration::from_millis(250)).await;
            match self.delete_torrent(*torrent_id).await {
                Ok(()) => info!(media_key = %key, "idle media released"),
                Err(e) => warn!(media_key = %key, error = %e, "idle release failed"),
            }
        }
        released.len()
    }

    async fn delete_torrent(&self, torrent_id: usize) -> Result<()> {
        self.session
            .delete(TorrentIdOrHash::Id(torrent_id), true)
            .await
            .context("deleting torrent")?;
        Ok(())
    }

    /// Drop least-recently-used torrents until the cache is back under the cap.
    async fn evict_if_needed(&self, keep: &str) {
        let cap = self.cache_cap_bytes;
        if cap == 0 {
            return;
        }
        if dir_size(&self.data_dir).unwrap_or(0) <= cap {
            return;
        }

        let active_ids: HashSet<usize> = {
            let guard = self.active.read().await;
            guard
                .values()
                .filter(|m| m.media_key != keep)
                .map(|m| m.torrent_id)
                .collect()
        };

        let candidates: std::sync::Mutex<Vec<(SystemTime, usize, PathBuf)>> =
            std::sync::Mutex::new(Vec::new());
        self.session.with_torrents(|iter| {
            for (id, handle) in iter {
                if active_ids.contains(&id) {
                    continue;
                }
                let folder = handle.output_folder().to_path_buf();
                let mtime = std::fs::metadata(&folder)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                if let Ok(mut guard) = candidates.lock() {
                    guard.push((mtime, id, folder));
                }
            }
        });
        let mut candidates = candidates.into_inner().unwrap_or_default();
        candidates.sort_by_key(|(mtime, _, _)| *mtime);

        for (_, id, folder) in candidates {
            if dir_size(&self.data_dir).unwrap_or(0) <= cap {
                break;
            }
            warn!(torrent_id = id, path = %folder.display(), "cache over cap, evicting");
            let _ = self.session.delete(TorrentIdOrHash::Id(id), true).await;
        }
    }
}

fn response_name(resp: &AddTorrentResponse) -> &'static str {
    match resp {
        AddTorrentResponse::AlreadyManaged(..) => "already_managed",
        AddTorrentResponse::ListOnly(_) => "list_only",
        AddTorrentResponse::Added(..) => "added",
    }
}

/// The real container is the file extension, not what the catalog claims.
/// `mime_hint` only fills in when the extension tells us nothing.
fn resolve_mime(path: &Path, hint: Option<&str>) -> String {
    match (mime_from_extension(path), hint) {
        (Some(ext), Some(hint)) if !ext.eq_ignore_ascii_case(hint) => {
            warn!(extension = ext, hint, "mime_hint disagrees with file extension; trusting the file");
            ext.to_string()
        }
        (Some(ext), _) => ext.to_string(),
        (None, Some(hint)) => hint.to_string(),
        (None, None) => "application/octet-stream".to_string(),
    }
}

fn mime_from_extension(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mkv" => Some("video/x-matroska"),
        "mov" => Some("video/quicktime"),
        "avi" => Some("video/x-msvideo"),
        "ts" => Some("video/mp2t"),
        _ => None,
    }
}

/// Unix millis, used for the idle clock.
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn dir_size(path: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    if !path.exists() {
        return Ok(0);
    }
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            total += dir_size(&entry.path())?;
        } else {
            total += meta.len();
        }
    }
    Ok(total)
}
