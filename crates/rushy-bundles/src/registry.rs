//! Registry index (`registry.json`) and a client with a local cache.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use reqwest::header::{ETAG, IF_NONE_MATCH};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt as _;
use url::Url;

use crate::manifest::{Manifest, valid_name};
use crate::{Error, Result};

const MAX_DOWNLOAD: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 10;
const MAX_RETRIES: usize = 2;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(200);

/// Supported registry index schema major version.
pub const INDEX_VERSION: u32 = 1;

/// Default time a cached registry index is considered fresh before revalidating.
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// Files a bundle may ship besides `bundle.toml`.
pub const EXTRA_FILES: &[&str] = &["init.rushy", "README.md"];

/// The registry index.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    /// Schema version; currently `1`.
    pub version: u32,
    /// Available bundles.
    pub bundles: Vec<RegistryEntry>,
}

impl Index {
    /// Validates the registry index schema version.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Invalid`] if the schema version is unsupported.
    pub fn validate(&self) -> Result<()> {
        if self.version == 0 || self.version > INDEX_VERSION {
            return Err(Error::Invalid {
                bundle: "registry".into(),
                reason: format!(
                    "unsupported registry index version {} (supported: {INDEX_VERSION}); upgrade xsh",
                    self.version
                ),
            });
        }
        Ok(())
    }
}

/// One bundle in the registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryEntry {
    /// Bundle name.
    pub name: String,
    /// Latest version.
    pub version: String,
    /// One-line summary.
    #[serde(default)]
    pub description: String,
    /// Source repository (informational).
    pub repo: String,
    /// SHA-256 of `bundle.toml`, lowercase hex.
    pub sha256: String,
    /// Location of `bundle.toml`, absolute or relative to the index.
    pub url: String,
    /// Extra files (`init.rushy`, `README.md`), relative to `bundle.toml`.
    #[serde(default)]
    pub files: Vec<RegistryFile>,
}

/// An extra file listed in the registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryFile {
    /// File name, one of [`EXTRA_FILES`].
    pub path: String,
    /// SHA-256, lowercase hex.
    pub sha256: String,
}

/// Where an index came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexSource {
    /// Freshly fetched (or revalidated via HTTP `304 Not Modified`).
    Network,
    /// Read from the local cache (within TTL or because the fetch failed).
    Cache,
}

/// A downloaded, verified bundle ready to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// Parsed manifest.
    pub manifest: Manifest,
    /// `(file name, bytes)`, including `bundle.toml`.
    pub files: Vec<(String, Vec<u8>)>,
}

/// Lowercase hex SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CacheMeta {
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    fetched_at: u64,
}

impl CacheMeta {
    fn is_fresh(&self, ttl: Duration) -> bool {
        if ttl.is_zero() || self.fetched_at == 0 {
            return false;
        }
        now_unix_secs().saturating_sub(self.fetched_at) < ttl.as_secs()
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn cache_meta_path(cache: &Path) -> PathBuf {
    let mut name = cache.as_os_str().to_os_string();
    name.push(".meta");
    PathBuf::from(name)
}

async fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(dir).await?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("cache");
    let tmp = dir.join(format!(".{base}.{}.{seq}.tmp", std::process::id()));
    if let Err(e) = tokio::fs::write(&tmp, bytes).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    Ok(())
}

enum FetchOutcome {
    NotModified {
        etag: Option<String>,
    },
    Body {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

fn is_transient_error(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout() || err.status().is_some_and(|s| s.is_server_error())
}

fn retry_delay(attempt: usize) -> Duration {
    RETRY_BASE_DELAY * (1u32 << attempt.min(4))
}

/// Fetches the registry index and bundle files.
///
/// Remote URLs must be `https://` on an allowlisted host. A `file://` index
/// (a local registry) may reference `file://` bundles; a remote index may not.
#[derive(Debug, Clone)]
pub struct RegistryClient {
    index_url: Url,
    allowed_hosts: Vec<String>,
    cache: PathBuf,
    cache_ttl: Duration,
    http: reqwest::Client,
}

impl RegistryClient {
    /// A client for the index at `url`, caching it at `cache`.
    ///
    /// # Errors
    ///
    /// Fails if the URL is invalid or not allowed.
    pub fn new(url: &str, allowed_hosts: &[String], cache: impl Into<PathBuf>) -> Result<Self> {
        let index_url = Url::parse(url).map_err(|e| Error::Url {
            url: url.to_owned(),
            reason: e.to_string(),
        })?;
        // A redirect must stay on an allowlisted host, or a redirect from an
        // allowed host would bypass `bundles.allowed_hosts`.
        let hosts = allowed_hosts.to_vec();
        let redirects = reqwest::redirect::Policy::custom(move |attempt| {
            let host = attempt.url().host_str().unwrap_or_default();
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if attempt.url().scheme() == "https"
                && hosts.iter().any(|h| h.eq_ignore_ascii_case(host))
            {
                attempt.follow()
            } else {
                let msg = format!(
                    "redirect to {} is not in bundles.allowed_hosts",
                    attempt.url()
                );
                attempt.error(msg)
            }
        });
        let http = reqwest::Client::builder()
            .https_only(true)
            .redirect(redirects)
            .timeout(TIMEOUT)
            .user_agent(concat!("xsh/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let client = Self {
            index_url,
            allowed_hosts: allowed_hosts.to_vec(),
            cache: cache.into(),
            cache_ttl: DEFAULT_CACHE_TTL,
            http,
        };
        client.check(&client.index_url)?;
        Ok(client)
    }

    /// Overrides how long a cached index is treated as fresh before
    /// revalidating against the remote registry.
    #[must_use]
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    /// Index URL.
    #[must_use]
    pub fn url(&self) -> &Url {
        &self.index_url
    }

    fn check(&self, url: &Url) -> Result<()> {
        let refuse = |reason: &str| Error::Url {
            url: url.to_string(),
            reason: reason.to_owned(),
        };
        match url.scheme() {
            "https" => {
                let host = url.host_str().unwrap_or_default();
                if self
                    .allowed_hosts
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(host))
                {
                    Ok(())
                } else {
                    Err(refuse("host is not in bundles.allowed_hosts"))
                }
            }
            "file" if self.index_url.scheme() == "file" => Ok(()),
            "file" => Err(refuse("a remote registry cannot point to local files")),
            _ => Err(refuse("only https:// is allowed")),
        }
    }

    async fn read_local_file(&self, url: &Url) -> Result<Vec<u8>> {
        let too_large = || Error::Url {
            url: url.to_string(),
            reason: "file is larger than 1 MiB".into(),
        };
        let path = url.to_file_path().map_err(|()| Error::Url {
            url: url.to_string(),
            reason: "not a local path".into(),
        })?;
        let meta = tokio::fs::metadata(&path).await?;
        if meta.len() > MAX_DOWNLOAD as u64 {
            return Err(too_large());
        }
        let file = tokio::fs::File::open(&path).await?;
        let cap = usize::try_from(meta.len()).unwrap_or(0);
        let mut bytes = Vec::with_capacity(cap);
        file.take((MAX_DOWNLOAD as u64) + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > MAX_DOWNLOAD {
            return Err(too_large());
        }
        Ok(bytes)
    }

    async fn fetch_url(&self, url: &Url, etag: Option<&str>) -> Result<FetchOutcome> {
        self.check(url)?;
        if url.scheme() == "file" {
            let bytes = self.read_local_file(url).await?;
            return Ok(FetchOutcome::Body { bytes, etag: None });
        }
        let too_large = || Error::Url {
            url: url.to_string(),
            reason: "file is larger than 1 MiB".into(),
        };
        for attempt in 0..=MAX_RETRIES {
            let mut req = self.http.get(url.clone());
            if let Some(tag) = etag {
                req = req.header(IF_NONE_MATCH, tag);
            }
            let res = match req.send().await {
                Ok(res) => res,
                Err(e) if attempt < MAX_RETRIES && is_transient_error(&e) => {
                    tokio::time::sleep(retry_delay(attempt)).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if res.status() == StatusCode::NOT_MODIFIED {
                let res_etag = res
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                return Ok(FetchOutcome::NotModified { etag: res_etag });
            }
            if res.status().is_server_error() && attempt < MAX_RETRIES {
                tokio::time::sleep(retry_delay(attempt)).await;
                continue;
            }
            let mut res = res.error_for_status()?;
            let res_etag = res
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            if res
                .content_length()
                .is_some_and(|n| n > MAX_DOWNLOAD as u64)
            {
                return Err(too_large());
            }
            // Read in chunks and stop at the limit: a server that sends no
            // length (or a wrong one) must not make us buffer without end.
            let mut body = Vec::new();
            let mut retry_body = false;
            loop {
                match res.chunk().await {
                    Ok(Some(chunk)) => {
                        if body.len() + chunk.len() > MAX_DOWNLOAD {
                            return Err(too_large());
                        }
                        body.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(e) if attempt < MAX_RETRIES && is_transient_error(&e) => {
                        retry_body = true;
                        break;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            if retry_body {
                tokio::time::sleep(retry_delay(attempt)).await;
                continue;
            }
            return Ok(FetchOutcome::Body {
                bytes: body,
                etag: res_etag,
            });
        }
        Err(Error::Invalid {
            bundle: "registry".into(),
            reason: "retry loop exhausted".into(),
        })
    }

    async fn get(&self, url: &Url) -> Result<Vec<u8>> {
        match self.fetch_url(url, None).await? {
            FetchOutcome::Body { bytes, .. } => Ok(bytes),
            FetchOutcome::NotModified { .. } => Err(Error::Invalid {
                bundle: "registry".into(),
                reason: "unexpected 304 Not Modified".into(),
            }),
        }
    }

    async fn load_meta(&self) -> Option<CacheMeta> {
        let bytes = tokio::fs::read(cache_meta_path(&self.cache)).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    async fn save_meta(&self, etag: Option<String>) {
        let meta = CacheMeta {
            etag,
            fetched_at: now_unix_secs(),
        };
        if let Ok(bytes) = serde_json::to_vec(&meta) {
            let _ = write_atomic(&cache_meta_path(&self.cache), &bytes).await;
        }
    }

    async fn save_cache(&self, bytes: &[u8], etag: Option<String>) {
        if write_atomic(&self.cache, bytes).await.is_ok() {
            self.save_meta(etag).await;
        }
    }

    /// Fetches the index, reusing a fresh cache within TTL, revalidating with
    /// `If-None-Match` when an `ETag` is cached, and falling back to the cache
    /// when offline.
    ///
    /// # Errors
    ///
    /// Fails when the fetch fails and there is no usable cache, or when the
    /// fetched index is malformed or has an unsupported schema version.
    pub async fn index(&self) -> Result<(Index, IndexSource)> {
        self.index_with_refresh(false).await
    }

    /// Like [`RegistryClient::index`], bypassing the cache TTL when
    /// `force_refresh` is `true`.
    ///
    /// # Errors
    ///
    /// Fails when the fetch fails and there is no usable cache, or when the
    /// fetched index is malformed or has an unsupported schema version.
    pub async fn index_with_refresh(&self, force_refresh: bool) -> Result<(Index, IndexSource)> {
        let cached_index = self.cached().await;
        let cached_meta = if cached_index.is_some() {
            self.load_meta().await
        } else {
            None
        };
        if !force_refresh
            && let (Some(cached), Some(meta)) = (&cached_index, &cached_meta)
            && meta.is_fresh(self.cache_ttl)
        {
            return Ok((cached.clone(), IndexSource::Cache));
        }
        let send_etag = cached_meta.as_ref().and_then(|m| m.etag.as_deref());
        match self.fetch_url(&self.index_url, send_etag).await {
            Ok(FetchOutcome::NotModified { etag }) => {
                if let Some(cached) = cached_index {
                    let next_etag = etag.or_else(|| cached_meta.and_then(|m| m.etag));
                    self.save_meta(next_etag).await;
                    Ok((cached, IndexSource::Network))
                } else {
                    let bytes = self.get(&self.index_url).await?;
                    let index: Index = serde_json::from_slice(&bytes)?;
                    index.validate()?;
                    self.save_cache(&bytes, etag).await;
                    Ok((index, IndexSource::Network))
                }
            }
            Ok(FetchOutcome::Body { bytes, etag }) => {
                let index: Index = serde_json::from_slice(&bytes)?;
                index.validate()?;
                self.save_cache(&bytes, etag).await;
                Ok((index, IndexSource::Network))
            }
            Err(e) => match cached_index {
                Some(index) => Ok((index, IndexSource::Cache)),
                None => Err(e),
            },
        }
    }

    /// The cached index, if readable and valid.
    pub async fn cached(&self) -> Option<Index> {
        let bytes = tokio::fs::read(&self.cache).await.ok()?;
        let index: Index = serde_json::from_slice(&bytes).ok()?;
        index.validate().ok()?;
        Some(index)
    }

    /// Entries whose name or description contains `query` (case-insensitive).
    ///
    /// # Errors
    ///
    /// Fails like [`RegistryClient::index`].
    pub async fn search(&self, query: &str) -> Result<(Vec<RegistryEntry>, IndexSource)> {
        self.search_with_refresh(query, false).await
    }

    /// Like [`RegistryClient::search`], bypassing the cache TTL when
    /// `force_refresh` is `true`.
    ///
    /// # Errors
    ///
    /// Fails like [`RegistryClient::index_with_refresh`].
    pub async fn search_with_refresh(
        &self,
        query: &str,
        force_refresh: bool,
    ) -> Result<(Vec<RegistryEntry>, IndexSource)> {
        let (index, src) = self.index_with_refresh(force_refresh).await?;
        let q = query.to_lowercase();
        let hits = index
            .bundles
            .into_iter()
            .filter(|b| {
                b.name.to_lowercase().contains(&q) || b.description.to_lowercase().contains(&q)
            })
            .collect();
        Ok((hits, src))
    }

    fn resolve(base: &Url, rel: &str) -> Result<Url> {
        base.join(rel).map_err(|e| Error::Url {
            url: rel.to_owned(),
            reason: e.to_string(),
        })
    }

    /// Downloads and verifies a bundle described by `entry`.
    ///
    /// # Errors
    ///
    /// Fails on refused URLs, download errors, checksum mismatches, or an
    /// invalid manifest.
    pub async fn download(&self, entry: &RegistryEntry) -> Result<Download> {
        if !valid_name(&entry.name) {
            return Err(Error::Invalid {
                bundle: entry.name.clone(),
                reason: "invalid name in registry".into(),
            });
        }
        let manifest_url = Self::resolve(&self.index_url, &entry.url)?;
        let bytes = self.get(&manifest_url).await?;
        verify("bundle.toml", &bytes, &entry.sha256)?;
        let text = String::from_utf8(bytes.clone()).map_err(|e| Error::Invalid {
            bundle: entry.name.clone(),
            reason: e.to_string(),
        })?;
        let manifest = Manifest::parse(Path::new("bundle.toml"), &text)?;
        if manifest.package.name != entry.name {
            return Err(Error::Invalid {
                bundle: entry.name.clone(),
                reason: format!("manifest is named `{}`", manifest.package.name),
            });
        }
        let mut files = vec![("bundle.toml".to_owned(), bytes)];
        for f in &entry.files {
            if !EXTRA_FILES.contains(&f.path.as_str()) {
                return Err(Error::Invalid {
                    bundle: entry.name.clone(),
                    reason: format!("unexpected file `{}`", f.path),
                });
            }
            let data = self.get(&Self::resolve(&manifest_url, &f.path)?).await?;
            verify(&f.path, &data, &f.sha256)?;
            files.push((f.path.clone(), data));
        }
        Ok(Download { manifest, files })
    }

    /// Looks up `name` and downloads it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInRegistry`] for unknown names, and download errors.
    pub async fn fetch(&self, name: &str) -> Result<Download> {
        let (index, _) = self.index().await?;
        let entry = index
            .bundles
            .iter()
            .find(|b| b.name == name)
            .ok_or_else(|| Error::NotInRegistry(name.to_owned()))?;
        self.download(entry).await
    }
}

fn verify(file: &str, bytes: &[u8], expected: &str) -> Result<()> {
    let actual = sha256_hex(bytes);
    if actual.eq_ignore_ascii_case(expected.trim()) {
        Ok(())
    } else {
        Err(Error::Checksum {
            file: file.to_owned(),
            expected: expected.to_owned(),
            actual,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(url: &str) -> Result<RegistryClient> {
        RegistryClient::new(
            url,
            &["raw.githubusercontent.com".to_owned()],
            "/nonexistent",
        )
    }

    #[test]
    fn urls_are_validated() -> Result<()> {
        assert!(client("http://raw.githubusercontent.com/x/registry.json").is_err());
        assert!(client("https://evil.example/registry.json").is_err());
        let remote = client("https://raw.githubusercontent.com/x/registry.json")?;
        let local = Url::parse("file:///tmp/bundle.toml").map_err(|e| Error::Url {
            url: String::new(),
            reason: e.to_string(),
        })?;
        assert!(remote.check(&local).is_err());
        Ok(())
    }

    #[test]
    fn index_version_validation() {
        let ok = Index {
            version: 1,
            bundles: Vec::new(),
        };
        assert!(ok.validate().is_ok());
        for bad in [0, 2, 99] {
            let idx = Index {
                version: bad,
                bundles: Vec::new(),
            };
            assert!(
                matches!(idx.validate(), Err(Error::Invalid { .. })),
                "{bad}"
            );
        }
    }

    #[test]
    fn cache_meta_freshness_respects_ttl() {
        let fresh = CacheMeta {
            etag: Some("\"abc\"".into()),
            fetched_at: now_unix_secs(),
        };
        assert!(fresh.is_fresh(DEFAULT_CACHE_TTL));
        assert!(!fresh.is_fresh(Duration::ZERO));
        let stale = CacheMeta {
            etag: Some("\"abc\"".into()),
            fetched_at: now_unix_secs().saturating_sub(600),
        };
        assert!(!stale.is_fresh(DEFAULT_CACHE_TTL));
    }
}
