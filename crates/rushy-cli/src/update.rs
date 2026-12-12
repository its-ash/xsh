//! `xsh app update-*`: finds and downloads a new version from GitHub releases.
//!
//! The addresses come from the version number, never from the reply of the
//! server. A download must match its `.sha256` file and contain a correctly
//! signed app of that version. The app then replaces itself.

use std::io::Write as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use reqwest::StatusCode;
use reqwest::header::{ETAG, HeaderMap, IF_NONE_MATCH, RETRY_AFTER};
use semver::Version;
use serde_json::{Value, json};

use crate::app::App;

const REPO: &str = "its-ash/xsh";
const CHECK_CACHE: &str = "update-check.json";
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(10);
const MAX_ARCHIVE_BYTES: usize = 400 * 1024 * 1024;
const NOTES_LIMIT: usize = 1_500;
const ALLOWED_REDIRECT_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct CheckCache {
    etag: String,
    latest: String,
    notes: String,
}

fn target() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64-apple-darwin"
    } else {
        "x86_64-apple-darwin"
    }
}

fn redirect_allowed(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|h| {
            ALLOWED_REDIRECT_HOSTS
                .iter()
                .any(|allowed| h.eq_ignore_ascii_case(allowed))
        })
}

fn client(timeout: Duration) -> Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        if redirect_allowed(attempt.url()) {
            attempt.follow()
        } else {
            let msg = format!("disallowed redirect target: {}", attempt.url());
            attempt.error(msg)
        }
    });
    Ok(reqwest::Client::builder()
        .https_only(true)
        .redirect(policy)
        .timeout(timeout)
        .user_agent(concat!("xsh/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

fn parse_check_cache(bytes: &[u8]) -> Option<CheckCache> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let etag = v["etag"].as_str()?.trim();
    let latest = v["latest"].as_str()?.trim();
    if etag.is_empty() || Version::parse(latest).is_err() {
        return None;
    }
    let notes = v["notes"].as_str().unwrap_or_default().to_owned();
    Some(CheckCache {
        etag: etag.to_owned(),
        latest: latest.to_owned(),
        notes,
    })
}

async fn load_check_cache(path: PathBuf) -> Option<CheckCache> {
    tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(path).ok()?;
        parse_check_cache(&bytes)
    })
    .await
    .ok()
    .flatten()
}

async fn save_check_cache(path: PathBuf, cache: CheckCache) {
    let _ = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        std::fs::create_dir_all(parent)?;
        let payload = json!({
            "etag": cache.etag,
            "latest": cache.latest,
            "notes": cache.notes,
        })
        .to_string();
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(payload.as_bytes())?;
        tmp.persist(&path).map(|_| ()).map_err(|e| e.error)
    })
    .await;
}

fn rate_limit_error(status: StatusCode, headers: &HeaderMap, now_unix: u64) -> Option<String> {
    if status != StatusCode::FORBIDDEN && status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let remaining_zero = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "0");
    let retry_after = headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if status != StatusCode::TOO_MANY_REQUESTS && !remaining_zero && retry_after.is_none() {
        return None;
    }
    let wait_secs = retry_after.or_else(|| {
        headers
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|reset| reset.saturating_sub(now_unix))
    });
    Some(match wait_secs {
        Some(secs) if secs >= 60 => format!(
            "GitHub API rate limit exceeded; retry in ~{} minute(s)",
            secs.div_ceil(60)
        ),
        Some(secs) if secs > 0 => {
            format!("GitHub API rate limit exceeded; retry in ~{secs}s")
        }
        _ => "GitHub API rate limit exceeded; try again later".to_owned(),
    })
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn print_check_result(current: &str, latest: &Version, notes: &str) -> Result<()> {
    let update = *latest > Version::parse(current)?;
    println!(
        "{}",
        json!({
            "current": current,
            "latest": latest.to_string(),
            "update": update,
            "notes": notes,
        })
    );
    Ok(())
}

/// Prints whether a newer release exists, as JSON (using `ETag` caching in the
/// user data directory when available).
pub async fn check() -> Result<()> {
    let cache_dir = rushy_config::Paths::discover()
        .ok()
        .map(|p| p.data_dir().to_path_buf());
    check_in(cache_dir.as_deref()).await
}

/// Prints whether a newer release exists, as JSON, storing `ETag` metadata inside
/// `cache_dir` when provided.
pub async fn check_in(cache_dir: Option<&Path>) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let cache_path = cache_dir.map(|d| d.join(CHECK_CACHE));
    let cached = match &cache_path {
        Some(p) => load_check_cache(p.clone()).await,
        None => None,
    };

    let http = client(CHECK_TIMEOUT)?;
    let mut req = http
        .get(&url)
        .header("Accept", "application/vnd.github+json");
    if let Some(c) = &cached {
        req = req.header(IF_NONE_MATCH, &c.etag);
    }
    let res = req.send().await.context("cannot reach GitHub")?;
    let status = res.status();
    if status == StatusCode::NOT_MODIFIED
        && let Some(c) = cached
        && let Ok(latest) = Version::parse(&c.latest)
    {
        return print_check_result(current, &latest, &c.notes);
    }
    if status == StatusCode::NOT_FOUND {
        println!("{}", json!({ "current": current, "update": false }));
        return Ok(());
    }
    if let Some(msg) = rate_limit_error(status, res.headers(), now_unix_secs()) {
        bail!("{msg}");
    }
    let etag = res
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let v: Value = res.error_for_status()?.json().await?;
    let tag = v["tag_name"].as_str().context("the release has no tag")?;
    let latest = Version::parse(tag.trim_start_matches('v')).context("bad release tag")?;
    let notes: String = v["body"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(NOTES_LIMIT)
        .collect();
    if let (Some(path), Some(etag)) = (cache_path, etag) {
        save_check_cache(
            path,
            CheckCache {
                etag,
                latest: latest.to_string(),
                notes: notes.clone(),
            },
        )
        .await;
    }
    print_check_result(current, &latest, &notes)
}

async fn fetch(http: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let res = http
        .get(url)
        .send()
        .await
        .with_context(|| format!("cannot download {url}"))?;
    if let Some(msg) = rate_limit_error(res.status(), res.headers(), now_unix_secs()) {
        bail!("{msg}");
    }
    let mut res = res
        .error_for_status()
        .with_context(|| format!("cannot download {url}"))?;
    if res
        .content_length()
        .is_some_and(|n| n > MAX_ARCHIVE_BYTES as u64)
    {
        bail!("the download is too large");
    }
    let mut data = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        if data.len().saturating_add(chunk.len()) > MAX_ARCHIVE_BYTES {
            bail!("the download is too large");
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    if !out.status.success() {
        bail!(
            "{program} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn check_app(app: &Path, version: &Version) -> Result<()> {
    let text = |p: &Path| p.to_string_lossy().into_owned();
    for name in ["XshApp", "xsh"] {
        if !app.join("Contents/MacOS").join(name).is_file() {
            bail!("the download has no {name} program");
        }
    }
    let plist = text(&app.join("Contents/Info.plist"));
    let found = run(
        "/usr/bin/plutil",
        &[
            "-extract",
            "CFBundleShortVersionString",
            "raw",
            "-o",
            "-",
            &plist,
        ],
    )?;
    if found != version.to_string() {
        bail!("the download is version {found}, not {version}");
    }
    run(
        "/usr/bin/codesign",
        &["--verify", "--deep", "--strict", &text(app)],
    )?;
    Ok(())
}

fn unpack_and_verify(
    data: &[u8],
    want_sha256: &str,
    dir: &Path,
    name: &str,
    version: &Version,
) -> Result<PathBuf> {
    if rushy_bundles::sha256_hex(data) != want_sha256.to_ascii_lowercase() {
        bail!("the download does not match its checksum");
    }
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("cannot clear the old update"),
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    let archive = dir.join("update.tar.gz");
    std::fs::write(&archive, data)?;
    run(
        "/usr/bin/tar",
        &[
            "--no-same-owner",
            "--no-same-permissions",
            "-xzf",
            &archive.to_string_lossy(),
            "-C",
            &dir.to_string_lossy(),
        ],
    )?;
    std::fs::remove_file(&archive)?;
    let new_app = dir.join(name).join("xsh.app");
    check_app(&new_app, version)?;
    Ok(new_app)
}

/// Downloads and checks `version`, and prints the path of the new app as JSON.
pub async fn download(app: &App, version: &str) -> Result<()> {
    let version = Version::parse(version).context("bad version")?;
    let current = Version::parse(env!("CARGO_PKG_VERSION")).context("bad current version")?;
    if version <= current {
        bail!("version {version} is not newer than current version {current}");
    }
    let tag = format!("v{version}");
    let name = format!("xsh-{tag}-{}", target());
    let url = format!("https://github.com/{REPO}/releases/download/{tag}/{name}.tar.gz");
    let http = client(DOWNLOAD_TIMEOUT)?;
    let sums = fetch(&http, &format!("{url}.sha256")).await?;
    let sums = String::from_utf8_lossy(&sums);
    let want = sums
        .split_whitespace()
        .next()
        .filter(|s| s.len() == 64)
        .context("bad checksum file")?
        .to_owned();
    let data = fetch(&http, &url).await?;
    let dir = app.paths.data_dir().join("updates");

    let new_app =
        tokio::task::spawn_blocking(move || unpack_and_verify(&data, &want, &dir, &name, &version))
            .await
            .context("update verification task panicked")??;

    println!("{}", json!({ "app": new_app }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn redirect_policy_allows_only_github_https() {
        for ok in [
            "https://github.com/its-ash/xsh/releases/download/v1.0.0/a.tar.gz",
            "https://objects.githubusercontent.com/github-production-release-asset/foo",
            "https://release-assets.githubusercontent.com/foo",
        ] {
            let u = reqwest::Url::parse(ok).ok();
            assert!(u.as_ref().is_some_and(redirect_allowed), "{ok}");
        }
        for bad in [
            "http://github.com/its-ash/xsh",
            "https://evil.example.com/a.tar.gz",
            "https://github.com.evil.com/a.tar.gz",
        ] {
            let u = reqwest::Url::parse(bad).ok();
            assert!(!u.as_ref().is_some_and(redirect_allowed), "{bad}");
        }
    }

    #[test]
    fn detects_github_rate_limit_responses() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("1700000180"));
        let msg = rate_limit_error(StatusCode::FORBIDDEN, &headers, 1_700_000_000);
        assert_eq!(
            msg.as_deref(),
            Some("GitHub API rate limit exceeded; retry in ~3 minute(s)")
        );

        let mut retry_headers = HeaderMap::new();
        retry_headers.insert(RETRY_AFTER, HeaderValue::from_static("45"));
        let msg = rate_limit_error(StatusCode::TOO_MANY_REQUESTS, &retry_headers, 1_700_000_000);
        assert_eq!(
            msg.as_deref(),
            Some("GitHub API rate limit exceeded; retry in ~45s")
        );

        let plain_403 = HeaderMap::new();
        assert!(rate_limit_error(StatusCode::FORBIDDEN, &plain_403, 0).is_none());
        assert!(rate_limit_error(StatusCode::OK, &headers, 0).is_none());
    }

    #[test]
    fn parses_valid_etag_cache_and_rejects_corrupt_entries() {
        let raw = json!({
            "etag": "W/\"abc123\"",
            "latest": "1.2.3",
            "notes": "Bug fixes"
        })
        .to_string();
        assert_eq!(
            parse_check_cache(raw.as_bytes()),
            Some(CheckCache {
                etag: "W/\"abc123\"".to_owned(),
                latest: "1.2.3".to_owned(),
                notes: "Bug fixes".to_owned(),
            })
        );
        assert!(parse_check_cache(br#"{"etag":"","latest":"1.2.3"}"#).is_none());
        assert!(parse_check_cache(br#"{"etag":"abc","latest":"not-semver"}"#).is_none());
    }
}
