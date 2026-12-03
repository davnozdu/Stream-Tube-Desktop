//! In-app updates from the project's GitHub releases (pre-releases included).
use crate::api::http;
use crate::i18n::tf;
use crate::store;
use crate::ui::{blocking, toast};
use gpui_kit::*;
use anyhow::{Context as _, Result, anyhow};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

// Fork build: the app updates itself from this fork's releases, which the CI fills
// with macOS arm64 builds of every new upstream commit.
const REPO: &str = "davnozdu/Stream-Tube-Desktop";
/// Where release files may come from.
const RELEASE_REPOS: [&str; 1] = [REPO];
pub const RELEASES_PAGE: &str = "https://github.com/davnozdu/Stream-Tube-Desktop/releases";

#[derive(Clone, Debug)]
pub struct Release {
    pub tag: String,
    pub name: String,
    pub notes: String,
    pub page: String,
    pub prerelease: bool,
    /// installer (Windows) or archive (Linux) for this platform
    pub asset: Option<Asset>,
}

#[derive(Clone, Debug)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
    /// SHA-256 that GitHub reports for the file (lowercase hex)
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub enum Status {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release, f32),
    Error(String),
}

#[derive(Default)]
pub struct Updates {
    pub status: Status,
}
impl Global for Updates {}

static BUSY: AtomicBool = AtomicBool::new(false);

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// (major, minor, patch, stage, stage number). A plain release ranks above any
/// alpha / beta / rc of the same number.
fn parse_version(v: &str) -> (u64, u64, u64, u32, u64) {
    let v = v.trim();
    // fork builds are tagged macos-v1.0.0-<commit>, the commit must not count as a pre-release
    let v = v.strip_prefix("macos-").unwrap_or(v);
    let v = v.trim_start_matches(['v', 'V']);
    let v = match v.rsplit_once('-') {
        Some((head, tail)) if tail.len() >= 7 && tail.bytes().all(|b| b.is_ascii_hexdigit()) => head,
        _ => v,
    };
    let (core, pre) = v.split_once('-').unwrap_or((v, ""));
    let mut n = core.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    let (a, b, c) = (n.next().unwrap_or(0), n.next().unwrap_or(0), n.next().unwrap_or(0));
    let pre = pre.to_ascii_lowercase();
    let stage = if pre.is_empty() {
        9
    } else if pre.starts_with("rc") {
        3
    } else if pre.starts_with("beta") {
        2
    } else if pre.starts_with("alpha") {
        1
    } else {
        0
    };
    let num = pre.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0);
    (a, b, c, stage, num)
}

pub fn is_newer(tag: &str, current: &str) -> bool {
    parse_version(tag) > parse_version(current)
}

/// Commit baked into this build (see build.rs); empty when it was built without git.
pub fn build_sha() -> &'static str {
    option_env!("STREAMTUBE_BUILD_SHA").unwrap_or("")
}

/// The trailing commit of a fork tag: `macos-v1.0.0-4866ef2` → `4866ef2`.
fn tag_commit(tag: &str) -> Option<&str> {
    let (_, tail) = tag.trim().rsplit_once('-')?;
    (tail.len() >= 7 && tail.bytes().all(|b| b.is_ascii_hexdigit())).then_some(tail)
}

/// Is `tag` a build this copy should move to? A higher version, or the same version
/// from another commit — the fork publishes a release per upstream commit.
pub fn is_update(tag: &str) -> bool {
    if is_newer(tag, current_version()) {
        return true;
    }
    if parse_version(tag) != parse_version(current_version()) {
        return false;
    }
    match (tag_commit(tag), build_sha()) {
        (Some(tag_sha), build) => !build.is_empty() && tag_sha != build,
        _ => false,
    }
}

fn pick_asset(assets: &[Value]) -> Option<Asset> {
    let want = |name: &str| {
        let n = name.to_ascii_lowercase();
        if cfg!(windows) {
            n.ends_with(".exe") && n.contains("setup")
        } else if cfg!(target_os = "macos") {
            n.ends_with(".zip") && n.contains("macos") && n.contains("arm64")
        } else {
            n.contains("linux") && (n.ends_with(".tar.gz") || n.ends_with(".appimage"))
        }
    };
    assets.iter().find_map(|a| {
        let name = a.get("name")?.as_str()?;
        if !want(name) {
            return None;
        }
        let url = a.get("browser_download_url")?.as_str()?;
        // only files of this project's releases, saved under a plain file name
        let plain = !name.is_empty() && !name.contains(['/', '\\', ':']) && !name.starts_with('.');
        let ours = RELEASE_REPOS.iter().any(|repo| url.starts_with(&format!("https://github.com/{repo}/releases/download/")));
        if !plain || !ours {
            return None;
        }
        let sha256 = a
            .get("digest")
            .and_then(Value::as_str)
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase);
        Some(Asset { name: name.to_string(), url: url.to_string(), size: a.get("size").and_then(Value::as_u64).unwrap_or(0), sha256 })
    })
}

/// SHA-256 of a file, as lowercase hex.
pub(crate) fn file_sha256(path: &std::path::Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The newest published release, if it is newer than this build.
pub fn check() -> Result<Option<Release>> {
    let v = http::get_json(&format!("https://api.github.com/repos/{REPO}/releases?per_page=15"))?;
    let list = v.as_array().ok_or_else(|| anyhow!("unexpected reply from GitHub"))?;
    let newest = list
        .iter()
        .filter(|r| !r.get("draft").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|r| Some((r.get("tag_name")?.as_str()?.to_string(), r)))
        // of two releases with the same version, the fork's newer commit wins
        .max_by(|a, b| {
            parse_version(&a.0).cmp(&parse_version(&b.0)).then_with(|| {
                let at = |r: &Value| r.get("published_at").and_then(Value::as_str).unwrap_or("").to_string();
                at(a.1).cmp(&at(b.1))
            })
        });
    let Some((tag, r)) = newest else { return Ok(None) };
    if !is_update(&tag) {
        return Ok(None);
    }
    // A build that already installed this release must not see it as new again:
    // its own tag is not always readable from the binary (a rebuild, a merge).
    if store::kv_get("update_installed_tag").as_deref() == Some(tag.as_str()) {
        return Ok(None);
    }
    let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    Ok(Some(Release {
        name: Some(s("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| tag.clone()),
        tag,
        notes: s("body"),
        page: s("html_url"),
        prerelease: r.get("prerelease").and_then(Value::as_bool).unwrap_or(false),
        asset: r.get("assets").and_then(Value::as_array).and_then(|a| pick_asset(a)),
    }))
}

fn set_status(st: Status, cx: &mut App) {
    cx.default_global::<Updates>().status = st;
    cx.refresh_windows();
}

/// Checks GitHub. `manual` reports "up to date" and errors; the startup check stays
/// quiet unless there is something new (and not skipped).
pub fn check_now(manual: bool, cx: &mut App) {
    if matches!(cx.default_global::<Updates>().status, Status::Downloading(_, _)) || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    set_status(Status::Checking, cx);
    cx.spawn(async move |cx| {
        let res = blocking(check).await;
        BUSY.store(false, Ordering::SeqCst);
        let _ = cx.update(|cx| match res {
            Ok(Some(rel)) => {
                let skipped = store::kv_get("update_skip").as_deref() == Some(rel.tag.as_str());
                set_status(Status::Available(rel.clone()), cx);
                // Fork builds replace themselves in place, so there is nothing to ask
                // when "Install updates automatically" is on.
                #[cfg(target_os = "macos")]
                if !manual && !skipped && rel.asset.is_some() && store::settings_snapshot().install_updates {
                    install(cx);
                    return;
                }
                if manual || !skipped {
                    show_dialog(cx);
                }
            }
            Ok(None) => {
                set_status(Status::UpToDate, cx);
                if manual {
                    toast(cx, tf!("Stream Tube {0} is the latest version", current_version()));
                }
            }
            Err(e) => {
                set_status(if manual { Status::Error(e.to_string()) } else { Status::Idle }, cx);
                if manual {
                    toast(cx, tf!("Could not check for updates: {0}", e));
                }
            }
        });
    })
    .detach();
}

/// Startup check, a few seconds after launch.
pub fn check_on_startup(cx: &mut App) {
    if !store::settings_snapshot().check_updates {
        return;
    }
    // a previous update left the old bundle next to the new one, it is no longer running
    #[cfg(target_os = "macos")]
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bundle) = exe.ancestors().nth(3) {
            let _ = std::fs::remove_dir_all(bundle.with_extension("app.old"));
            let _ = std::fs::remove_dir_all(crate::store::data_dir().join("update").join("unpacked"));
        }
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(std::time::Duration::from_secs(6)).await;
        let _ = cx.update(|cx| check_now(false, cx));
    })
    .detach();
}

fn show_dialog(cx: &mut App) {
    if let Some(w) = cx.active_window().or_else(|| cx.windows().into_iter().next()) {
        let _ = w.update(cx, |_, window, cx| crate::ui::app::open_dialog(crate::ui::app::Dialog::Update, window, cx));
    }
}

pub fn skip(cx: &mut App) {
    if let Status::Available(r) = &cx.default_global::<Updates>().status {
        store::kv_set("update_skip", &r.tag);
    }
}

/// Downloads the new version and starts installing it. On Windows the installer
/// runs silently, replaces the app and opens it again.
pub fn install(cx: &mut App) {
    let rel = match &cx.default_global::<Updates>().status {
        Status::Available(r) => r.clone(),
        _ => return,
    };
    let Some(Asset { name, url, size, sha256 }) = rel.asset.clone().filter(|_| cfg!(any(windows, target_os = "macos"))) else {
        // no installer for this platform: the release page has the downloads
        let _ = open::that(&rel.page);
        return;
    };
    set_status(Status::Downloading(rel.clone(), 0.0), cx);
    let progress = std::sync::Arc::new(parking_lot::Mutex::new(0.0f32));
    let p2 = progress.clone();
    let result: std::sync::Arc<parking_lot::Mutex<Option<Result<std::path::PathBuf>>>> = Default::default();
    let r2 = result.clone();
    std::thread::spawn(move || {
        let res = (|| -> Result<std::path::PathBuf> {
            // the app's own folder, not a predictable path in a shared temp folder
            let dir = crate::store::data_dir().join("update");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(&name);
            let mut f = std::fs::File::create(&path)?;
            http::download_to(&url, &mut f, |done, total| {
                let total = total.unwrap_or(size).max(1);
                *p2.lock() = (done as f32 / total as f32).min(1.0);
                true
            })
            .context("download failed")?;
            drop(f);
            if size > 0 && std::fs::metadata(&path)?.len() != size {
                anyhow::bail!("the download is incomplete");
            }
            // the installer runs only if it is exactly the file GitHub has on the release
            let Some(want) = sha256 else {
                let _ = std::fs::remove_file(&path);
                anyhow::bail!("GitHub gave no checksum for the installer. Download it from the releases page");
            };
            if file_sha256(&path)? != want {
                let _ = std::fs::remove_file(&path);
                anyhow::bail!("the download doesn't match the release's checksum");
            }
            Ok(path)
        })();
        *r2.lock() = Some(res);
    });
    cx.spawn(async move |cx| {
        let res = loop {
            cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
            if let Some(r) = result.lock().take() {
                break r;
            }
            let p = *progress.lock();
            let rel2 = rel.clone();
            cx.update(|cx| set_status(Status::Downloading(rel2, p), cx));
        };
        cx.update(|cx| match res {
            #[cfg(target_os = "macos")]
            Ok(path) => install_macos_bundle(&path, rel, cx),
            #[cfg(not(target_os = "macos"))]
            Ok(path) => run_installer(&path, rel, cx),
            Err(e) => {
                set_status(Status::Available(rel), cx);
                toast(cx, tf!("Update failed: {0}", e));
            }
        });
    })
    .detach();
}

fn installer_command(path: &std::path::Path, executable: Option<&std::path::Path>) -> std::process::Command {
    let mut command = std::process::Command::new(path);
    command.args(["/SP-", "/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"]);
    if let Some(dir) = executable.and_then(portable_dir) {
        let mut destination = std::ffi::OsString::from("/DIR=");
        destination.push(dir);
        command.arg("/PORTABLEUPDATE=1").arg(destination);
    }
    command
}

fn portable_dir(executable: &std::path::Path) -> Option<&std::path::Path> {
    let dir = executable.parent()?;
    let name = executable.file_name()?.to_str()?;
    let portable = dir.join("streamtube.portable").is_file() || dir.join("README.md").is_file();
    (name.eq_ignore_ascii_case("streamtube.exe") && portable && dir.join("libmpv-2.dll").is_file()).then_some(dir)
}

/// macOS has no installer: unpack the release ZIP, check the signature, swap the
/// bundle in place and start the new copy. The running process keeps its own
/// (already renamed) bundle, so nothing is pulled from under it.
#[cfg(target_os = "macos")]
fn install_macos_bundle(zip: &std::path::Path, rel: Release, cx: &mut App) {
    match swap_in_macos_bundle(zip) {
        Ok(bundle) => {
            store::kv_set("update_skip", "");
            store::kv_set("update_installed_tag", &rel.tag);
            crate::flush_watch_history(cx);
            let mut open = std::process::Command::new("open");
            open.arg("-n");
            // a portable/profile install must stay on its own data directory
            if let Some(dir) = std::env::var_os("STREAMTUBE_DATA_DIR").filter(|d| !d.is_empty()) {
                let mut env = std::ffi::OsString::from("STREAMTUBE_DATA_DIR=");
                env.push(dir);
                open.arg("--env").arg(env);
            }
            if let Err(e) = open.arg(&bundle).spawn() {
                toast(cx, tf!("Updated, but the new version did not start: {0}", e));
            }
            cx.quit();
        }
        Err(e) => {
            set_status(Status::Available(rel), cx);
            toast(cx, tf!("Update failed: {0}", e));
        }
    }
}

#[cfg(target_os = "macos")]
fn swap_in_macos_bundle(zip: &std::path::Path) -> Result<std::path::PathBuf> {
    // …/Stream Tube.app/Contents/MacOS/streamtube → the bundle
    let exe = std::env::current_exe()?;
    let bundle = exe
        .ancestors()
        .nth(3)
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
        .ok_or_else(|| anyhow!("this copy is not inside an .app bundle"))?
        .to_path_buf();

    let staging = crate::store::data_dir().join("update").join("unpacked");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let unpacked = std::process::Command::new("ditto")
        .arg("-x")
        .arg("-k")
        .arg(zip)
        .arg(&staging)
        .status()?;
    if !unpacked.success() {
        anyhow::bail!("could not unpack the download");
    }
    let new = std::fs::read_dir(&staging)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .ok_or_else(|| anyhow!("the download has no app bundle"))?;

    // never install something that would not launch
    let signed = std::process::Command::new("codesign")
        .args(["--verify", "--strict"])
        .arg(&new)
        .output()?;
    if !signed.status.success() {
        anyhow::bail!("the downloaded app is not signed correctly");
    }

    let previous = bundle.with_extension("app.old");
    let _ = std::fs::remove_dir_all(&previous);
    std::fs::rename(&bundle, &previous)
        .context("could not replace the app (is it in a folder this user cannot write to?)")?;
    if let Err(e) = std::fs::rename(&new, &bundle) {
        let _ = std::fs::rename(&previous, &bundle); // put the working copy back
        anyhow::bail!("could not install the new version: {e}");
    }
    Ok(bundle)
}

fn run_installer(path: &std::path::Path, rel: Release, cx: &mut App) {
    let executable = std::env::current_exe().ok();
    let mut command = installer_command(path, executable.as_deref());
    match command.spawn() {
        Ok(_) => {
            store::kv_set("update_skip", "");
            crate::flush_watch_history(cx);
            cx.quit();
        }
        Err(e) => {
            set_status(Status::Available(rel), cx);
            toast(cx, tf!("Could not start the installer: {0}", e));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{installer_command, is_newer, pick_asset};

    #[test]
    fn portable_update_targets_the_running_copy() {
        let dir = crate::store::data_dir().join("Папка Stream Tube");
        std::fs::create_dir_all(&dir).unwrap();
        let executable = dir.join("streamtube.exe");
        let setup = std::path::Path::new("update-setup.exe");
        std::fs::write(dir.join("libmpv-2.dll"), []).unwrap();
        assert!(!installer_command(setup, Some(&executable)).get_args().any(|arg| arg == "/PORTABLEUPDATE=1"));

        // ZIPs released before the marker shipped include the README.
        std::fs::write(dir.join("README.md"), []).unwrap();
        let command = installer_command(setup, Some(&executable));
        let mut destination = std::ffi::OsString::from("/DIR=");
        destination.push(dir);
        assert!(command.get_args().any(|arg| arg == "/PORTABLEUPDATE=1"));
        assert!(command.get_args().any(|arg| arg == destination));
    }
    #[test]
    fn versions() {
        assert!(is_newer("v0.1.0", "0.1.0-alpha"));
        assert!(is_newer("v0.1.0-beta", "0.1.0-alpha"));
        assert!(is_newer("v0.1.0-alpha.2", "0.1.0-alpha"));
        assert!(is_newer("v0.2.0-alpha", "0.1.0"));
        assert!(!is_newer("v0.1.0-alpha", "0.1.0-alpha"));
        assert!(!is_newer("v0.1.0-alpha", "0.1.0"));
    }

    #[test]
    fn fork_tags() {
        // macos-v<version>-<commit>: the commit suffix is not a pre-release marker
        assert!(!is_newer("macos-v1.0.0-4866ef2", "1.0.0"));
        assert!(is_newer("macos-v1.0.1-4866ef2", "1.0.0"));
        assert!(is_newer("macos-v1.0.10-abcdef1", "macos-v1.0.9-abcdef1"));
        assert!(!is_newer("macos-v1.0.0-abcdef1", "macos-v1.0.0-aaaaaaa"));
    }

    #[test]
    fn same_version_from_another_commit_is_an_update() {
        // a build knows its own commit; the tag of another commit means a new build
        let build = super::build_sha();
        if build.is_empty() {
            return;
        }
        assert!(!super::is_update(&format!("macos-v{}", super::current_version())));
        assert!(!super::is_update(&format!("macos-v{}-{build}", super::current_version())));
        assert!(super::is_update(&format!("macos-v{}-0123456", super::current_version())));
        assert!(super::is_update("macos-v9.9.9-0123456"));
        assert!(!super::is_update(&format!("v{}", super::current_version())));
    }

    #[test]
    fn assets_come_from_this_repo_with_a_checksum() {
        let ext = if cfg!(windows) {
            "setup.exe"
        } else if cfg!(target_os = "macos") {
            "macos-arm64.zip"
        } else {
            "linux-x86_64.tar.gz"
        };
        let asset = |name: &str, url: &str| {
            serde_json::json!({ "name": name, "browser_download_url": url, "size": 5, "digest": format!("sha256:{}", "AB".repeat(32)) })
        };
        let good = format!("StreamTube-1.0.0-{ext}");
        let ok = pick_asset(&[asset(&good, &format!("https://github.com/{}/releases/download/v1.0.0/{good}", super::REPO))]).unwrap();
        assert_eq!(ok.sha256.as_deref(), Some("ab".repeat(32).as_str()));
        // another repository, or a name that is a path
        assert!(pick_asset(&[asset(&good, &format!("https://github.com/someone/else/releases/download/v1.0.0/{good}"))]).is_none());
        assert!(pick_asset(&[asset(&format!("..\\{good}"), &format!("https://github.com/{}/releases/download/v1.0.0/x", super::REPO))]).is_none());
        // the upstream project's releases are not this build's updates
        assert!(pick_asset(&[asset(&good, &format!("https://github.com/Avaneesh-Inamdar/Stream-Tube-Desktop/releases/download/v1.0.0/{good}"))]).is_none());
        assert!(pick_asset(&[asset(&good, &format!("https://github.com/{}-fork/releases/download/v1.0.0/{good}", super::REPO))]).is_none());
    }
}
