use std::path::PathBuf;

use clap::Parser;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "flexnit-engine",
    about = "BitTorrent streaming engine: catalog -> range reads -> progressive playback"
)]
pub struct Config {
    /// Where torrent data and the session database live.
    #[arg(long, default_value = "./data")]
    pub data_dir: PathBuf,

    /// Address to bind the HTTP API to.
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,

    /// Port for the HTTP API.
    #[arg(long, default_value_t = 8080)]
    pub port: u16,

    /// Soft cap on the on-disk cache, in GB. 0 disables eviction.
    #[arg(long, default_value_t = 40)]
    pub cache_cap_gb: u64,

    /// Catalog seed file, used only when the local catalog is empty.
    #[arg(long, default_value = "./catalog/seed.json")]
    pub seed: PathBuf,

    /// Disable DHT (trackers only). Useful when the network blocks UDP.
    #[arg(long)]
    pub no_dht: bool,

    /// Require this key on /api routes (`x-api-key` header, or `?key=` for
    /// players that cannot set headers). Unset = open, which is fine on
    /// localhost and wrong on the internet.
    #[arg(long, env = "FLEXNIT_API_KEY")]
    pub api_key: Option<String>,

    /// Max seconds to resolve torrent metadata before prepare fails. A dead
    /// magnet is bounded by this instead of hanging.
    #[arg(long, env = "FLEXNIT_METADATA_TIMEOUT_SECS", default_value_t = 15)]
    pub metadata_timeout_secs: u64,

    /// Max seconds the stream endpoint waits for a torrent to become playable
    /// (peer or local data) before returning 503.
    #[arg(long, default_value_t = 5)]
    pub availability_timeout_secs: u64,

    /// Abort a response if no body bytes arrive for this many seconds.
    #[arg(long, default_value_t = 15)]
    pub stall_timeout_secs: u64,

    /// Seconds a prepared title may sit with no active reader before the
    /// engine deletes its torrent and files. 0 disables idle release.
    #[arg(long, env = "FLEXNIT_IDLE_TTL_SECS", default_value_t = 120)]
    pub idle_ttl_secs: u64,

    /// How often the idle reaper runs, in seconds.
    #[arg(long, env = "FLEXNIT_REAP_INTERVAL_SECS", default_value_t = 30)]
    pub reap_interval_secs: u64,

    /// TMDB API key (v3 key or v4 bearer token). Unset = metadata lookup
    /// disabled; playback and the catalog still work.
    #[arg(long, env = "FLEXNIT_TMDB_API_KEY")]
    pub tmdb_api_key: Option<String>,

    /// TMDB API base URL, for a proxy or a test double.
    #[arg(long, env = "FLEXNIT_TMDB_BASE", default_value = "https://api.themoviedb.org/3")]
    pub tmdb_base: String,

    /// Re-import the seed file at startup, even when the catalog is not empty.
    #[arg(long)]
    pub import_seed: bool,

    /// Disable source discovery. The review page can still import a link you
    /// paste, but "Find sources" returns 503.
    #[arg(long)]
    pub no_resolver: bool,

    /// Comma-separated archive.org collections the resolver searches.
    #[arg(
        long,
        env = "FLEXNIT_RESOLVER_COLLECTIONS",
        default_value = "feature_films,classic_tv,prelinger"
    )]
    pub resolver_collections: String,
}

impl Config {
    pub fn cache_cap_bytes(&self) -> u64 {
        self.cache_cap_gb.saturating_mul(1024 * 1024 * 1024)
    }
}
