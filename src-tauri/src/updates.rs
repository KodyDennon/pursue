//! Unsigned in-app updates.
//!
//! Tauri's signed updater is disabled (no updater-signing key), so the app finds the newest
//! installer for its exact build lane itself, downloads it in Rust (the webview cannot: GitHub
//! release downloads and the R2 mirror send no CORS headers, and a 1.6 GB CUDA MSI must not be
//! buffered in JS memory), verifies the SHA-256 published in the release manifest, and hands it
//! to the platform installer.
//!
//! Sources, in order: the R2 downloads manifest (`releases/latest/manifest.json`, which carries
//! per-installer SHA-256 and a GitHub fallback URL), then the GitHub releases API.

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;

pub const MANIFEST_URL: &str = "https://downloads.kodydennon.com/releases/latest/manifest.json";
pub const GITHUB_LATEST_URL: &str =
    "https://api.github.com/repos/KodyDennon/pursue/releases/latest";
pub const PROGRESS_EVENT: &str = "app-update-progress";

/// One installer per build lane. Each lane must only ever update to its own kind of bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerKind {
    WindowsCudaMsi,
    WindowsDirectMlMsi,
    WindowsDirectMlNsis,
    MacosDmg,
}

impl InstallerKind {
    /// `nsis_install` is true when the running app was installed by the NSIS setup.exe; the
    /// DirectML lane ships both, and switching installer technology would leave two installs.
    pub fn for_target(target: &str, nsis_install: bool) -> Option<Self> {
        match target {
            "windows-cuda-x86_64" => Some(Self::WindowsCudaMsi),
            "windows-directml-x86_64" if nsis_install => Some(Self::WindowsDirectMlNsis),
            "windows-directml-x86_64" => Some(Self::WindowsDirectMlMsi),
            "macos-metal-aarch64" => Some(Self::MacosDmg),
            _ => None,
        }
    }

    /// Stable alias used by the R2 manifest.
    pub fn manifest_alias(self) -> &'static str {
        match self {
            Self::WindowsCudaMsi => "windows-cuda.msi",
            Self::WindowsDirectMlMsi => "windows-directml.msi",
            Self::WindowsDirectMlNsis => "windows-directml-setup.exe",
            Self::MacosDmg => "macos-apple-silicon.dmg",
        }
    }

    /// Suffix of the GitHub release asset name (`PURSUE.Data.Analyzer_<version><suffix>`).
    pub fn asset_suffix(self) -> &'static str {
        match self {
            Self::WindowsCudaMsi => "_x64-cuda_en-US.msi",
            Self::WindowsDirectMlMsi => "_x64_en-US.msi",
            Self::WindowsDirectMlNsis => "_x64-setup.exe",
            Self::MacosDmg => "_aarch64.dmg",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::WindowsCudaMsi | Self::WindowsDirectMlMsi => "msi",
            Self::WindowsDirectMlNsis => "exe",
            Self::MacosDmg => "dmg",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppUpdate {
    pub version: String,
    pub file_name: String,
    pub url: String,
    pub fallback_url: Option<String>,
    pub sha256: Option<String>,
    pub bytes: Option<u64>,
    pub release_page: Option<String>,
    pub source: String,
}

#[derive(Debug, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    #[serde(default)]
    pub release_page: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<ManifestArtifact>,
}

#[derive(Debug, Deserialize)]
pub struct ManifestArtifact {
    pub name: String,
    pub alias: String,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub mirror_url: Option<String>,
    #[serde(default)]
    pub stable_url: Option<String>,
    #[serde(default)]
    pub github_fallback_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
pub struct GithubAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: Option<u64>,
    /// "sha256:<hex>" on current GitHub API responses.
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct Progress {
    downloaded: u64,
    total: u64,
}

fn parse_version(value: &str) -> Option<(u64, u64, u64)> {
    let core = value.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let major = parts.next()??;
    let minor = parts.next().unwrap_or(Some(0))?;
    let patch = parts.next().unwrap_or(Some(0))?;
    Some((major, minor, patch))
}

/// True when `candidate` is a strictly newer release than `current`.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn normalize_sha256(value: Option<&str>) -> Option<String> {
    let hex = value?
        .trim()
        .trim_start_matches("sha256:")
        .to_ascii_lowercase();
    (hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())).then_some(hex)
}

fn https(url: Option<&str>) -> Option<String> {
    url.filter(|u| u.starts_with("https://"))
        .map(str::to_string)
}

pub fn select_from_manifest(
    manifest: &ReleaseManifest,
    kind: InstallerKind,
    current: &str,
) -> Option<AppUpdate> {
    if !is_newer(&manifest.version, current) {
        return None;
    }
    let artifact = manifest
        .artifacts
        .iter()
        .find(|a| a.alias == kind.manifest_alias())?;
    if !artifact.name.ends_with(kind.asset_suffix()) {
        return None;
    }
    // Prefer the immutable per-version mirror object over the moving stable alias.
    let url = https(artifact.mirror_url.as_deref())
        .or_else(|| https(artifact.stable_url.as_deref()))
        .or_else(|| https(artifact.github_fallback_url.as_deref()))?;
    let fallback = https(artifact.github_fallback_url.as_deref()).filter(|f| *f != url);
    Some(AppUpdate {
        version: manifest.version.trim_start_matches('v').to_string(),
        file_name: artifact.name.clone(),
        url,
        fallback_url: fallback,
        sha256: normalize_sha256(artifact.sha256.as_deref()),
        bytes: artifact.bytes,
        release_page: manifest.release_page.clone(),
        source: "downloads.kodydennon.com".to_string(),
    })
}

pub fn select_from_github(
    release: &GithubRelease,
    kind: InstallerKind,
    current: &str,
) -> Option<AppUpdate> {
    if release.draft || release.prerelease || !is_newer(&release.tag_name, current) {
        return None;
    }
    let asset = release
        .assets
        .iter()
        .find(|a| a.name.ends_with(kind.asset_suffix()))?;
    Some(AppUpdate {
        version: release.tag_name.trim_start_matches('v').to_string(),
        file_name: asset.name.clone(),
        url: https(Some(&asset.browser_download_url))?,
        fallback_url: None,
        sha256: normalize_sha256(asset.digest.as_deref()),
        bytes: asset.size,
        release_page: release.html_url.clone(),
        source: "github.com".to_string(),
    })
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("PURSUE-Data-Analyzer/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("failed to create HTTP client: {e}"))
}

/// Newest installer for this lane, or None when already current. Errors only when neither
/// source could be read.
pub async fn find_update(kind: InstallerKind, current: &str) -> Result<Option<AppUpdate>, String> {
    let client = client()?;
    let manifest_error = match client
        .get(MANIFEST_URL)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .and_then(|r| r.error_for_status())
    {
        Ok(response) => match response.json::<ReleaseManifest>().await {
            Ok(manifest) => return Ok(select_from_manifest(&manifest, kind, current)),
            Err(e) => format!("invalid downloads manifest: {e}"),
        },
        Err(e) => format!("downloads manifest unreachable: {e}"),
    };

    match client
        .get(GITHUB_LATEST_URL)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .and_then(|r| r.error_for_status())
    {
        Ok(response) => {
            let release = response
                .json::<GithubRelease>()
                .await
                .map_err(|e| format!("invalid GitHub release response: {e}"))?;
            Ok(select_from_github(&release, kind, current))
        }
        Err(e) => Err(format!(
            "{manifest_error}; GitHub releases unreachable: {e}"
        )),
    }
}

/// Folder every downloaded installer lives in. `install` refuses anything outside it.
pub fn update_dir() -> PathBuf {
    std::env::temp_dir().join("pursue_updates")
}

fn safe_file_name(update: &AppUpdate, kind: InstallerKind) -> String {
    let version: String = update
        .version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    format!("pursue_update_{version}.{}", kind.extension())
}

async fn download_one(
    app: &AppHandle,
    client: &reqwest::Client,
    url: &str,
    update: &AppUpdate,
    destination: &Path,
) -> Result<(), String> {
    let response = client
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("download failed: {e}"))?;
    let total = response.content_length().or(update.bytes).unwrap_or(0);
    let partial = destination.with_extension("part");
    let mut file = tokio::fs::File::create(&partial)
        .await
        .map_err(|e| format!("cannot write {}: {e}", partial.display()))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emitted: u64 = 0;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("download interrupted: {e}"))?;
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("write failed: {e}"))?;
        downloaded += chunk.len() as u64;
        if downloaded - last_emitted >= 4 * 1024 * 1024 || downloaded == total {
            last_emitted = downloaded;
            let _ = app.emit(PROGRESS_EVENT, Progress { downloaded, total });
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("write failed: {e}"))?;
    drop(file);

    if let Some(expected) = update.bytes {
        if downloaded != expected {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(format!(
                "downloaded {downloaded} bytes, expected {expected}"
            ));
        }
    }
    if let Some(expected) = &update.sha256 {
        let actual = hex::encode(hasher.finalize());
        if &actual != expected {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(format!(
                "SHA-256 mismatch: got {actual}, expected {expected}"
            ));
        }
    }
    tokio::fs::rename(&partial, destination)
        .await
        .map_err(|e| format!("cannot finalize installer: {e}"))?;
    let _ = app.emit(
        PROGRESS_EVENT,
        Progress {
            downloaded,
            total: downloaded,
        },
    );
    Ok(())
}

/// Streams the installer to disk (trying the fallback URL if the primary fails), verifies size
/// and SHA-256, and returns its path.
pub async fn download(
    app: &AppHandle,
    update: &AppUpdate,
    kind: InstallerKind,
) -> Result<PathBuf, String> {
    if !update.file_name.ends_with(kind.asset_suffix()) {
        return Err(format!(
            "refusing {}: not an installer for this build lane",
            update.file_name
        ));
    }
    let dir = update_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let destination = dir.join(safe_file_name(update, kind));
    let client = client()?;

    let mut urls = vec![update.url.clone()];
    if let Some(fallback) = &update.fallback_url {
        urls.push(fallback.clone());
    }
    let mut errors = Vec::new();
    for url in urls {
        if https(Some(&url)).is_none() {
            errors.push(format!("{url}: not an https URL"));
            continue;
        }
        match download_one(app, &client, &url, update, &destination).await {
            Ok(()) => return Ok(destination),
            Err(e) => errors.push(e),
        }
    }
    Err(errors.join("; "))
}

/// True when `path` is a file directly inside the update folder.
pub fn is_downloaded_installer(path: &Path) -> bool {
    let (Ok(dir), Ok(file)) = (update_dir().canonicalize(), path.canonicalize()) else {
        return false;
    };
    file.parent() == Some(dir.as_path()) && file.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> ReleaseManifest {
        serde_json::from_str(
            r#"{
              "schema_version": 1, "tag": "v0.11.22", "version": "0.11.22",
              "release_page": "https://github.com/KodyDennon/pursue/releases/tag/v0.11.22",
              "artifacts": [
                {"name":"PURSUE.Data.Analyzer_0.11.22_aarch64.dmg","alias":"macos-apple-silicon.dmg","bytes":10,
                 "sha256":"52cfc43d644868afc6ff9339de657f20d6b89c27b9573b10c5dda40a6402f687",
                 "mirror_url":"https://releases.kodydennon.com/releases/v0.11.22/PURSUE.Data.Analyzer_0.11.22_aarch64.dmg",
                 "stable_url":"https://downloads.kodydennon.com/releases/latest/macos-apple-silicon.dmg",
                 "github_fallback_url":"https://github.com/KodyDennon/pursue/releases/download/v0.11.22/PURSUE.Data.Analyzer_0.11.22_aarch64.dmg"},
                {"name":"PURSUE.Data.Analyzer_0.11.22_x64-cuda_en-US.msi","alias":"windows-cuda.msi","bytes":20,
                 "sha256":"C023C795C98ACB69A3256F3B809896A32C22CDEDC36B4681B830744501CD1AD2",
                 "mirror_url":"https://releases.kodydennon.com/releases/v0.11.22/PURSUE.Data.Analyzer_0.11.22_x64-cuda_en-US.msi",
                 "github_fallback_url":"https://github.com/KodyDennon/pursue/releases/download/v0.11.22/PURSUE.Data.Analyzer_0.11.22_x64-cuda_en-US.msi"},
                {"name":"PURSUE.Data.Analyzer_0.11.22_x64-setup.exe","alias":"windows-directml-setup.exe","bytes":30,
                 "mirror_url":"https://releases.kodydennon.com/releases/v0.11.22/PURSUE.Data.Analyzer_0.11.22_x64-setup.exe"},
                {"name":"PURSUE.Data.Analyzer_0.11.22_x64_en-US.msi","alias":"windows-directml.msi","bytes":40,
                 "mirror_url":"http://insecure.example/x.msi",
                 "github_fallback_url":"https://github.com/KodyDennon/pursue/releases/download/v0.11.22/PURSUE.Data.Analyzer_0.11.22_x64_en-US.msi"}
              ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn compares_versions_numerically() {
        assert!(is_newer("0.11.22", "0.11.9"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(!is_newer("0.11.22", "0.11.22"));
        assert!(!is_newer("0.11.21", "0.11.22"));
        assert!(!is_newer("garbage", "0.11.22"));
    }

    #[test]
    fn each_lane_gets_only_its_own_installer() {
        let m = manifest();
        let cuda = select_from_manifest(&m, InstallerKind::WindowsCudaMsi, "0.11.18").unwrap();
        assert!(cuda.file_name.ends_with("_x64-cuda_en-US.msi"));
        assert!(cuda.url.starts_with("https://releases.kodydennon.com/"));
        assert!(cuda
            .fallback_url
            .as_deref()
            .unwrap()
            .starts_with("https://github.com/"));
        assert_eq!(
            cuda.sha256.as_deref(),
            Some("c023c795c98acb69a3256f3b809896a32c22cdedc36b4681b830744501cd1ad2")
        );

        let nsis = select_from_manifest(&m, InstallerKind::WindowsDirectMlNsis, "0.11.18").unwrap();
        assert!(nsis.file_name.ends_with("_x64-setup.exe"));

        let mac = select_from_manifest(&m, InstallerKind::MacosDmg, "0.11.18").unwrap();
        assert!(mac.file_name.ends_with("_aarch64.dmg"));
    }

    #[test]
    fn never_uses_plain_http_urls() {
        let msi = select_from_manifest(&manifest(), InstallerKind::WindowsDirectMlMsi, "0.11.18")
            .unwrap();
        assert!(msi.url.starts_with("https://github.com/"));
        assert_eq!(msi.fallback_url, None);
    }

    #[test]
    fn no_update_when_current() {
        assert!(
            select_from_manifest(&manifest(), InstallerKind::WindowsCudaMsi, "0.11.22").is_none()
        );
    }

    #[test]
    fn github_fallback_matches_suffix_and_digest() {
        let release: GithubRelease = serde_json::from_str(
            r#"{"tag_name":"v0.11.22","html_url":"https://github.com/x","assets":[
              {"name":"PURSUE.Data.Analyzer_0.11.22_x64-cuda_en-US.msi","browser_download_url":"https://github.com/c.msi","size":5,
               "digest":"sha256:c023c795c98acb69a3256f3b809896a32c22cdedc36b4681b830744501cd1ad2"},
              {"name":"PURSUE.Data.Analyzer_0.11.22_x64_en-US.msi","browser_download_url":"https://github.com/d.msi","size":6}
            ]}"#,
        )
        .unwrap();
        let directml =
            select_from_github(&release, InstallerKind::WindowsDirectMlMsi, "0.11.18").unwrap();
        assert_eq!(directml.url, "https://github.com/d.msi");
        assert_eq!(directml.sha256, None);
        let cuda = select_from_github(&release, InstallerKind::WindowsCudaMsi, "0.11.18").unwrap();
        assert_eq!(cuda.url, "https://github.com/c.msi");
        assert!(cuda.sha256.is_some());
        assert!(select_from_github(&release, InstallerKind::MacosDmg, "0.11.18").is_none());
    }

    /// Hits the real downloads manifest. Run with `cargo test --lib updates -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_lookup_finds_a_verified_cuda_installer() {
        let update = find_update(InstallerKind::WindowsCudaMsi, "0.0.1")
            .await
            .unwrap()
            .expect("a release newer than 0.0.1");
        assert!(update.file_name.ends_with("_x64-cuda_en-US.msi"));
        assert!(update.sha256.is_some());
        assert_eq!(update.source, "downloads.kodydennon.com");
    }

    #[test]
    fn directml_lane_follows_the_installed_technology() {
        assert_eq!(
            InstallerKind::for_target("windows-directml-x86_64", true),
            Some(InstallerKind::WindowsDirectMlNsis)
        );
        assert_eq!(
            InstallerKind::for_target("windows-directml-x86_64", false),
            Some(InstallerKind::WindowsDirectMlMsi)
        );
        assert_eq!(
            InstallerKind::for_target("unsupported-development-build", false),
            None
        );
    }
}
