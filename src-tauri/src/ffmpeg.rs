//! Optional screen recorder dependency. Probes never open the desktop or microphone.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tauri::Manager;
use tokio::process::Command;
use tokio::time::timeout;

static INSTALL: tokio::sync::Mutex<Option<Status>> = tokio::sync::Mutex::const_new(None);

#[derive(serde::Serialize, PartialEq, Debug, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ready,
    Missing,
    NoWinget,
    Incompatible,
    Failed,
    Restart,
    CheckFailed,
}

fn local(relative: &str) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(relative))
}

fn in_path(path: &std::ffi::OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("ffmpeg.exe"))
        .find(|path| path.is_file())
}

/// Use precisely the same resolution for the setup check and the recording.
pub async fn find() -> Result<Option<PathBuf>, Status> {
    timeout(Duration::from_secs(1), blocking(resolve))
        .await
        .map_err(|_| Status::CheckFailed)?
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Status> {
    // A timeout cannot stop an OS call on a disconnected drive. Bound outstanding calls.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let permit = SLOTS.try_acquire().map_err(|_| Status::CheckFailed)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| Status::CheckFailed)
}

fn resolve() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    in_path(&path)
        .or_else(|| local("Microsoft/WinGet/Links/ffmpeg.exe").filter(|p| p.is_file()))
        .or_else(updated_user_path)
}

// WinGet can add the package directory to the user's PATH instead of creating
// a link. The running process still has the old PATH.
#[cfg(windows)]
fn updated_user_path() -> Option<PathBuf> {
    let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey("Environment")
        .ok()?;
    let updated: String = key.get_value("Path").ok()?;
    in_path(&expand_path(&updated)?)
}

#[cfg(windows)]
fn expand_path(value: &str) -> Option<std::ffi::OsString> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    let input: Vec<_> = value.encode_utf16().chain([0]).collect();
    let mut buffer = vec![0u16; 32768];
    // The returned length includes the trailing NUL or reports the required capacity.
    let len = unsafe {
        ExpandEnvironmentStringsW(input.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32)
    } as usize;
    (1..=buffer.len())
        .contains(&len)
        .then(|| std::ffi::OsString::from_wide(&buffer[..len - 1]))
}

#[cfg(not(windows))]
fn updated_user_path() -> Option<PathBuf> {
    None
}

fn winget() -> Option<PathBuf> {
    // App execution alias supplied by Windows App Installer.
    local("Microsoft/WindowsApps/winget.exe").filter(|p| p.symlink_metadata().is_ok())
}

fn command(path: &Path) -> Command {
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

async fn run(mut cmd: Command, seconds: u64) -> Option<std::process::Output> {
    timeout(Duration::from_secs(seconds), async move {
        let child = blocking(move || cmd.spawn()).await.ok()?.ok()?;
        child.wait_with_output().await.ok()
    })
    .await
    .ok()?
}

async fn query(path: &Path, flag: &str) -> Option<String> {
    let mut cmd = command(path);
    cmd.arg("-hide_banner").arg(flag).stdout(Stdio::piped());
    let output = run(cmd, if flag == "-version" { 15 } else { 5 }).await?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn lists(table: &str, name: &str) -> bool {
    table
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(name))
}

fn release_version(banner: &str) -> Option<(u32, u32)> {
    let version = banner
        .strip_prefix("ffmpeg version ")?
        .trim_start_matches('n');
    let (major, rest) = version.split_once('.')?;
    let minor = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn supported_version(banner: &str) -> bool {
    if let Some(version) = release_version(banner) {
        return version >= (7, 1);
    }
    // Git builds omit the release number. FFmpeg 7.1 ships libavcodec 61.19.100.
    banner
        .lines()
        .filter_map(|line| line.strip_prefix("libavcodec "))
        .any(|line| {
            let Some((_, runtime)) = line.split_once('/') else {
                return false;
            };
            let mut parts = runtime.split('.').map(|s| s.trim().parse::<u32>());
            matches!((parts.next(), parts.next(), parts.next()),
            (Some(Ok(a)), Some(Ok(b)), Some(Ok(c))) if (a,b,c) >= (61,19,100))
        })
}

async fn compatible(path: &Path) -> bool {
    let Some(version) = query(path, "-version").await else {
        return false;
    };
    if !supported_version(&version) {
        return false;
    }
    query(path, "-devices")
        .await
        .is_some_and(|s| lists(&s, "gdigrab"))
        && query(path, "-encoders")
            .await
            .is_some_and(|s| lists(&s, "libx264") && lists(&s, "aac"))
}

async fn inspect(path: &Path) -> Status {
    if compatible(path).await {
        Status::Ready
    } else {
        Status::Incompatible
    }
}

async fn diagnostic(refresh: bool) -> Option<Status> {
    // Navigation and language changes must not erase a WinGet failure or restart prompt.
    let mut result = INSTALL.lock().await;
    if refresh {
        *result = None;
    }
    *result
}

#[tauri::command]
pub async fn check_ffmpeg(refresh: bool) -> Status {
    if let Some(status) = diagnostic(refresh).await {
        return status;
    }
    match find().await {
        Ok(Some(path)) => inspect(&path).await,
        Ok(None) if winget().is_some() => Status::Missing,
        Ok(None) => Status::NoWinget,
        Err(status) => status,
    }
}

#[tauri::command]
pub async fn install_ffmpeg(window: tauri::WebviewWindow) -> Status {
    if window.label() != "settings" {
        return Status::Failed;
    }
    let mut guard = INSTALL.lock().await;
    if let Some(status) = *guard {
        return status;
    }
    let status = install(&window).await;
    *guard = matches!(status, Status::Failed | Status::Restart).then_some(status);
    status
}

async fn install(window: &tauri::WebviewWindow) -> Status {
    match find().await {
        Ok(Some(path)) => return inspect(&path).await,
        Err(status) => return status,
        Ok(None) => {}
    }
    // The updater and movie controller check is_idle(). Dictation remains available.
    let Some(_busy) = window
        .state::<crate::state::AppState>()
        .try_begin_dictation()
    else {
        return Status::CheckFailed;
    };
    let Some(manager) = winget() else {
        return Status::NoWinget;
    };
    let mut cmd = command(&manager);
    cmd.args([
        "install",
        "--id",
        "Gyan.FFmpeg",
        "--exact",
        "--source",
        "winget",
        "--scope",
        "user",
        "--silent",
        "--disable-interactivity",
        "--no-upgrade",
    ])
    .stdout(Stdio::null());
    let success = run(cmd, 300).await.is_some_and(|out| out.status.success());
    verify_install(success, find()).await
}

async fn verify_install(
    success: bool,
    lookup: impl std::future::Future<Output = Result<Option<PathBuf>, Status>>,
) -> Status {
    if !success {
        return Status::Failed;
    }
    match lookup.await {
        Ok(Some(path)) => inspect(&path).await,
        _ => Status::Restart,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lookup_failure_preserves_winget_outcome() {
        let failed = || std::future::ready(Err(Status::CheckFailed));
        assert_eq!(verify_install(false, failed()).await, Status::Failed);
        assert_eq!(verify_install(true, failed()).await, Status::Restart);
    }

    #[tokio::test]
    async fn navigation_keeps_install_diagnostics_until_manual_refresh() {
        for status in [Status::Failed, Status::Restart] {
            *INSTALL.lock().await = Some(status);
            assert_eq!(check_ffmpeg(false).await, status);
            assert_eq!(check_ffmpeg(false).await, status);
            assert_eq!(diagnostic(true).await, None);
            assert_eq!(*INSTALL.lock().await, None);
        }
    }

    #[tokio::test]
    async fn lookup_timeout_does_not_offer_installation() {
        let result = timeout(
            Duration::from_millis(5),
            blocking(|| {
                std::thread::sleep(Duration::from_millis(100));
            }),
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn probe_captures_output_and_reaps_child() {
        let mut cmd = command(&std::env::current_exe().unwrap());
        cmd.arg("--list").stdout(Stdio::piped());
        let out = run(cmd, 5).await.unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("probe_captures_output"));
    }

    #[test]
    fn windows_release_and_snapshot_banners() {
        assert_eq!(
            release_version("ffmpeg version 7.1.1-full_build-www.gyan.dev"),
            Some((7, 1))
        );
        assert_eq!(
            release_version("ffmpeg version n6.0 Copyright"),
            Some((6, 0))
        );
        assert_eq!(
            release_version("ffmpeg version 8.0-essentials_build"),
            Some((8, 0))
        );
        assert_eq!(release_version("ffmpeg version 2026-01-05-git-abc"), None);
        assert!(!supported_version(
            "ffmpeg version N-123\nlibavcodec 60.31.102 / 60. 31.102"
        ));
        assert!(supported_version(
            "ffmpeg version N-123\nlibavcodec 61.19.100 / 61. 19.100"
        ));
        assert!(!supported_version("ffmpeg version unknown"));
    }

    #[cfg(windows)]
    #[test]
    fn expands_user_path_entries() {
        assert_eq!(
            expand_path("%LOCALAPPDATA%\\Tools").unwrap(),
            local("Tools").unwrap().into_os_string()
        );
    }

    #[test]
    fn exact_names_only() {
        assert!(lists(" D  gdigrab Windows screen", "gdigrab"));
        assert!(lists(" A....D aac AAC", "aac"));
        assert!(!lists(" V....D libx264rgb libx264 RGB", "libx264"));
    }

    #[test]
    fn relative_search_paths_are_ignored() {
        let root = std::env::temp_dir().join(format!("hr-path-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("ffmpeg.exe");
        std::fs::File::create_new(&file).unwrap();
        assert_eq!(in_path(".".as_ref()), None);
        assert_eq!(in_path(root.as_os_str()), Some(file.clone()));
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
