//! In-app updates from GitHub Releases.
//!
//! `GET /api/update/check` asks GitHub for the latest stable release and compares its tag with
//! this build's version. `POST /api/update/install` (Windows, Setup installs only) downloads
//! `Vireo-Setup-<v>.exe`, verifies it against the release's `SHA256SUMS.txt`, starts it silently
//! outside the app's kill-on-close job and quits; Setup closes what is left, replaces the files
//! and relaunches Vireo (`/relaunch=1`, see `installer/Vireo.iss`). Elsewhere (macOS, the
//! portable ZIP, server-only mode) the UI opens the release page instead.

use axum::{extract::State, http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use crate::state::AppState;

const REPO: &str = "Cosmos-0118/vireo";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const SUMS_FILE: &str = "SHA256SUMS.txt";

type ApiErr = (StatusCode, String);

#[derive(Clone, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Clone, Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

impl GhRelease {
    fn asset(&self, name: &str) -> Option<&GhAsset> {
        self.assets.iter().find(|a| a.name.eq_ignore_ascii_case(name))
    }
}

#[derive(Serialize)]
pub struct UpdateInfo {
    current: &'static str,
    latest: String,
    available: bool,
    /// The app can download and install this update itself; otherwise open `release_url`.
    can_install: bool,
    release_url: String,
}

/// The release seen by the last check, so install uses exactly what the user was offered.
static LAST: Mutex<Option<GhRelease>> = Mutex::new(None);
static INSTALLING: AtomicBool = AtomicBool::new(false);

fn client(timeout: Duration) -> Result<reqwest::Client, ApiErr> {
    reqwest::Client::builder()
        .user_agent(concat!("vireo-updater/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .build()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn bad_gateway(e: impl std::fmt::Display) -> ApiErr {
    (StatusCode::BAD_GATEWAY, e.to_string())
}

/// `v1.2.3`, `1.2.3-beta.1` -> (1, 2, 3). Pre-release suffixes are ignored: `releases/latest`
/// never returns a pre-release.
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next()?;
    let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
    let v = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(v)
}

fn is_newer(latest: &str, current: &str) -> bool {
    matches!((parse_version(latest), parse_version(current)), (Some(l), Some(c)) if l > c)
}

fn setup_name(version: &str) -> String {
    format!("Vireo-Setup-{version}.exe")
}

/// True when this exe was installed by Vireo Setup (Inno leaves `unins000.exe` beside it), so
/// running a newer Setup upgrades it in place. The portable ZIP has no uninstaller.
fn installed_by_setup() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("unins000.exe").is_file()))
        .unwrap_or(false)
}

fn can_install(state: &AppState, rel: &GhRelease, version: &str) -> bool {
    cfg!(windows)
        && state.main_window.get().is_some()
        && installed_by_setup()
        && rel.asset(&setup_name(version)).is_some()
        && rel.asset(SUMS_FILE).is_some()
}

/// GitHub's API for this repo. `VIREO_UPDATE_API` points it at a local mock for testing the
/// update flow end to end; only loopback URLs are honoured.
fn api_base() -> String {
    match std::env::var("VIREO_UPDATE_API") {
        Ok(u) if u.starts_with("http://127.0.0.1:") || u.starts_with("http://localhost:") => {
            u.trim_end_matches('/').to_string()
        }
        _ => format!("https://api.github.com/repos/{REPO}"),
    }
}

async fn fetch_latest() -> Result<GhRelease, ApiErr> {
    fetch_latest_from(&api_base()).await
}

async fn fetch_latest_from(base: &str) -> Result<GhRelease, ApiErr> {
    let url = format!("{base}/releases/latest");
    let res = client(Duration::from_secs(20))?
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(bad_gateway)?;
    if !res.status().is_success() {
        return Err(bad_gateway(format!("GitHub answered {}", res.status())));
    }
    res.json::<GhRelease>().await.map_err(bad_gateway)
}

pub async fn check(State(state): State<AppState>) -> Result<Json<UpdateInfo>, ApiErr> {
    let rel = fetch_latest().await?;
    let latest = rel.tag_name.trim_start_matches(['v', 'V']).to_string();
    let info = UpdateInfo {
        current: CURRENT,
        available: is_newer(&latest, CURRENT),
        can_install: can_install(&state, &rel, &latest),
        release_url: rel.html_url.clone(),
        latest,
    };
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(rel);
    Ok(Json(info))
}

/// Finds `name`'s hash in `sha256sum` output (`<hex>  <name>` or `<hex> *<name>`).
fn expected_hash(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, rest) = line.trim().split_once(' ')?;
        let file = rest.trim_start_matches([' ', '*']);
        let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
        (hash.len() == 64 && file.eq_ignore_ascii_case(name)).then(|| hash.to_ascii_lowercase())
    })
}

/// Streams `url` to `dest`, returning the lower-case SHA256 of what was written.
async fn download(http: &reqwest::Client, url: &str, dest: &std::path::Path) -> Result<String, ApiErr> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let mut res = http.get(url).send().await.map_err(bad_gateway)?;
    if !res.status().is_success() {
        return Err(bad_gateway(format!("Download failed: {}", res.status())));
    }
    let io_err = |e: std::io::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let mut file = tokio::fs::File::create(dest).await.map_err(io_err)?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = res.chunk().await.map_err(bad_gateway)? {
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(io_err)?;
    }
    file.flush().await.map_err(io_err)?;
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[derive(Serialize)]
pub struct InstallRes {
    ok: bool,
}

pub async fn install(State(state): State<AppState>) -> Result<Json<InstallRes>, ApiErr> {
    if INSTALLING.swap(true, Ordering::SeqCst) {
        return Err((StatusCode::CONFLICT, "An update is already being installed.".into()));
    }
    let result = install_inner(&state).await;
    if result.is_err() {
        INSTALLING.store(false, Ordering::SeqCst);
    }
    result.map(|()| Json(InstallRes { ok: true }))
}

async fn install_inner(state: &AppState) -> Result<(), ApiErr> {
    let cached = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let rel = match cached {
        Some(r) => r,
        None => fetch_latest().await?,
    };
    let version = rel.tag_name.trim_start_matches(['v', 'V']).to_string();
    if !is_newer(&version, CURRENT) {
        return Err((StatusCode::CONFLICT, "Vireo is already up to date.".into()));
    }
    if !can_install(state, &rel, &version) {
        return Err((
            StatusCode::BAD_REQUEST,
            "This copy of Vireo can't update itself; download the update from the release page.".into(),
        ));
    }
    let exe = fetch_verified_setup(&rel, &version, &std::env::temp_dir().join("vireo-update")).await?;
    launch_setup(&exe).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Let this response reach the page, then quit so Setup can replace the files. Exiting via
    // Tauri runs the normal shutdown (shells and agent CLIs stop cleanly).
    let win = state.main_window.get().cloned();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        match win {
            Some(w) => {
                use tauri::Manager;
                w.app_handle().exit(0);
            }
            None => std::process::exit(0),
        }
    });
    Ok(())
}

/// Downloads the release's Setup into `dir` and checks it against `SHA256SUMS.txt`. Returns
/// the verified file; a mismatch leaves nothing runnable behind.
async fn fetch_verified_setup(
    rel: &GhRelease,
    version: &str,
    dir: &std::path::Path,
) -> Result<std::path::PathBuf, ApiErr> {
    let name = setup_name(version);
    let (Some(setup), Some(sums)) = (rel.asset(&name), rel.asset(SUMS_FILE)) else {
        return Err(bad_gateway("The release is missing its installer or checksums."));
    };

    let http = client(Duration::from_secs(15 * 60))?;
    let sums_text = http
        .get(&sums.browser_download_url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(bad_gateway)?
        .text()
        .await
        .map_err(bad_gateway)?;
    let expected = expected_hash(&sums_text, &name)
        .ok_or_else(|| bad_gateway(format!("{SUMS_FILE} has no entry for {name}.")))?;

    let io_err = |e: std::io::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    tokio::fs::create_dir_all(dir).await.map_err(io_err)?;
    let part = dir.join(format!("{name}.part"));
    let exe = dir.join(&name);
    let actual = download(&http, &setup.browser_download_url, &part).await?;
    if actual != expected {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(bad_gateway("The downloaded installer failed its checksum; nothing was installed."));
    }
    let _ = tokio::fs::remove_file(&exe).await;
    tokio::fs::rename(&part, &exe).await.map_err(io_err)?;
    Ok(exe)
}

#[cfg(windows)]
fn launch_setup(exe: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    // Setup must leave the app's kill-on-close job, or it would die with the app.
    std::process::Command::new(exe)
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/CLOSEAPPLICATIONS",
            "/relaunch=1",
        ])
        .creation_flags(crate::jobobject::CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .map(|_| ())
}

#[cfg(not(windows))]
fn launch_setup(_exe: &std::path::Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "In-app install is only supported on Windows.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("v0.18.0", "0.17.0"));
        assert!(is_newer("0.17.10", "0.17.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("v0.17.0", "0.17.0"));
        assert!(!is_newer("0.16.5", "0.17.0"));
        assert!(!is_newer("garbage", "0.17.0"));
        assert_eq!(parse_version("v1.2.3-beta.1"), Some((1, 2, 3)));
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn finds_hash_in_sums_file() {
        let h = "a".repeat(64);
        let sums = format!("{}  Vireo-0.18.0-win-x64.zip\n{h}  Vireo-Setup-0.18.0.exe\n", "b".repeat(64));
        assert_eq!(expected_hash(&sums, "Vireo-Setup-0.18.0.exe"), Some(h.clone()));
        let star = format!("{}  *artifacts/Vireo-Setup-0.18.0.exe\n", h.to_uppercase());
        assert_eq!(expected_hash(&star, "Vireo-Setup-0.18.0.exe"), Some(h));
        assert_eq!(expected_hash(&sums, "Vireo-Setup-9.9.9.exe"), None);
    }

    fn sha_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A local stand-in for GitHub: the release JSON, its checksum file and a fake installer.
    async fn mock_github(setup: &'static [u8], sums: String) -> String {
        use axum::{routing::get, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let release = serde_json::json!({
            "tag_name": "v99.0.0",
            "html_url": format!("{base}/release"),
            "assets": [
                { "name": "Vireo-Setup-99.0.0.exe", "browser_download_url": format!("{base}/setup.exe") },
                { "name": "SHA256SUMS.txt", "browser_download_url": format!("{base}/sums") },
            ],
        });
        let app = Router::new()
            .route(
                "/releases/latest",
                get(move || {
                    let r = release.clone();
                    async move { axum::Json(r) }
                }),
            )
            .route("/setup.exe", get(move || async move { setup }))
            .route(
                "/sums",
                get(move || {
                    let s = sums.clone();
                    async move { s }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    fn scratch_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("vireo-update-test-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn downloads_and_verifies_setup() {
        const SETUP: &[u8] = b"MZ fake installer bytes";
        let base = mock_github(SETUP, format!("{}  Vireo-Setup-99.0.0.exe\n", sha_hex(SETUP))).await;
        let rel = fetch_latest_from(&base).await.unwrap();
        assert!(is_newer(&rel.tag_name, CURRENT));

        let dir = scratch_dir();
        let exe = fetch_verified_setup(&rel, "99.0.0", &dir).await.unwrap();
        assert_eq!(exe.file_name().unwrap(), "Vireo-Setup-99.0.0.exe");
        assert_eq!(std::fs::read(&exe).unwrap(), SETUP);
        assert!(!dir.join("Vireo-Setup-99.0.0.exe.part").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rejects_installer_with_wrong_checksum() {
        let base = mock_github(b"tampered", format!("{}  Vireo-Setup-99.0.0.exe\n", "0".repeat(64))).await;
        let rel = fetch_latest_from(&base).await.unwrap();
        let dir = scratch_dir();
        let err = fetch_verified_setup(&rel, "99.0.0", &dir).await.unwrap_err();
        assert!(err.1.contains("checksum"), "{}", err.1);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing left behind");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rejects_release_without_checksum_entry() {
        let base = mock_github(b"x", format!("{}  Vireo-0.1.0-win-x64.zip\n", "a".repeat(64))).await;
        let rel = fetch_latest_from(&base).await.unwrap();
        let err = fetch_verified_setup(&rel, "99.0.0", &scratch_dir()).await.unwrap_err();
        assert!(err.1.contains("no entry"), "{}", err.1);
    }
}
