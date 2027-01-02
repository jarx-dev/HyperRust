//! Keeps the offline speech model (`hyperrust_core::stt::offline`) ready:
//! downloads the one for the dictation language, asks its repository once a
//! day for a newer one and installs that when the user says so.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use hyperrust_core::config::SttSettings;
use hyperrust_core::stt::offline::{self, Installed, OfflineModel, Release};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

use crate::paths;
use crate::state::AppState;

const FIRST_CHECK_DELAY: Duration = Duration::from_secs(20);
/// As in `model_watch`: one long sleep would drift with every suspend.
const WAKE: Duration = Duration::from_secs(3_600);
const RETRY: Duration = Duration::from_secs(600);
const CHECK_AGE_S: u64 = 86_400;
/// Nothing is fetched until no dictation ran for this long.
const QUIET_MS: u64 = 5_000;

struct Shared {
    installed: Option<Installed>,
    /// The repository's answer for the language it was asked about.
    latest: Option<Latest>,
    downloading: bool,
    error: Option<String>,
}

struct Latest {
    language: String,
    /// Unix seconds.
    at: u64,
    /// `None`: no model for this language.
    release: Option<Release>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { installed: None, latest: None, downloading: false, error: None });
static WAKE_UP: Notify = Notify::const_new();
static UPDATE_REQUESTED: AtomicBool = AtomicBool::new(false);

fn shared() -> std::sync::MutexGuard<'static, Shared> {
    SHARED.lock().expect("offline model")
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Off,
    /// The language is detected automatically; a model is per language.
    NoLanguage,
    Unsupported,
    Downloading,
    Failed,
    Waiting,
    Ready,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct OfflineStatus {
    phase: Phase,
    /// A newer model can be installed with [`update_offline_model`].
    update: bool,
    /// A newer model exists that only a newer HyperRust can read.
    needs_newer_app: bool,
    error: Option<String>,
}

fn status(s: &Shared, stt: &SttSettings) -> OfflineStatus {
    let language = stt.language().unwrap_or_default();
    let latest = s.latest.as_ref().filter(|l| l.language == language);
    let release = latest.and_then(|l| l.release.as_ref());
    let covered = s.installed.as_ref().filter(|i| i.model(&paths::offline_model_dir(), language).is_some());
    let phase = if !stt.offline_fallback {
        Phase::Off
    } else if language.is_empty() {
        Phase::NoLanguage
    } else if s.downloading {
        Phase::Downloading
    } else if covered.is_some() {
        Phase::Ready
    } else if s.error.is_some() {
        Phase::Failed
    } else if latest.is_some_and(|l| l.release.is_none()) {
        Phase::Unsupported
    } else {
        Phase::Waiting
    };
    let ready = phase == Phase::Ready;
    OfflineStatus {
        update: ready && release.zip(covered).is_some_and(|(r, i)| !r.is_installed(i)),
        needs_newer_app: ready && release.is_some_and(|r| r.needs_newer_app),
        error: s.error.clone(),
        phase,
    }
}

#[tauri::command]
pub fn get_offline_status(state: tauri::State<'_, AppState>) -> OfflineStatus {
    status(&shared(), &state.settings().stt)
}

#[tauri::command]
pub fn update_offline_model() {
    UPDATE_REQUESTED.store(true, Ordering::SeqCst);
    WAKE_UP.notify_one();
}

pub fn settings_changed(app: &AppHandle) {
    WAKE_UP.notify_one();
    changed(app);
}

/// An open settings window asks for the status again.
fn changed(app: &AppHandle) {
    let _ = app.emit("offline-model", ());
}

/// The model to fall back to in a dictation with these settings.
pub fn model(stt: &SttSettings) -> Option<OfflineModel> {
    let language = stt.language().filter(|_| stt.offline_fallback)?;
    shared().installed.as_ref()?.model(&paths::offline_model_dir(), language)
}

pub async fn run(app: AppHandle) {
    shared().installed = offline::installed(&paths::offline_model_dir());
    tokio::time::sleep(FIRST_CHECK_DELAY).await;
    loop {
        let result = refresh(&app).await;
        if let Err(e) = &result {
            tracing::warn!("model offline: {e}");
        }
        let pause = if result.is_ok() { WAKE } else { RETRY };
        {
            let mut s = shared();
            s.downloading = false;
            s.error = result.err();
        }
        changed(&app);
        let _ = tokio::time::timeout(pause, WAKE_UP.notified()).await;
    }
}

async fn refresh(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let update = UPDATE_REQUESTED.swap(false, Ordering::SeqCst);
    let stt = state.settings().stt;
    let Some(language) = stt.language().filter(|_| stt.offline_fallback) else {
        return Ok(());
    };
    let missing = model(&stt).is_none();
    let now = crate::history::now_ms() / 1000;
    let fresh = shared().latest.as_ref().is_some_and(|l| l.language == language && now.abs_diff(l.at) < CHECK_AGE_S);
    if fresh && !update && (!missing || shared().latest.as_ref().is_some_and(|l| l.release.is_none())) {
        return Ok(());
    }
    while !state.is_idle(QUIET_MS) {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if missing || update {
        shared().downloading = true;
        changed(app);
    }
    let release = offline::latest(&state.http, language).await.map_err(|e| e.to_string())?;
    shared().latest = Some(Latest { language: language.into(), at: now, release: release.clone() });
    let Some(release) = release else {
        return Ok(());
    };
    if missing || update {
        let installed = offline::install(&state.http, &paths::offline_model_dir(), &release, || !state.is_idle(0))
            .await
            .map_err(|e| e.to_string())?;
        shared().installed = Some(installed);
        tracing::info!("model offline gotowy ({language})");
    } else if status(&shared(), &stt).update {
        crate::model_watch::announce_offline_model(app, release.id());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_follows_the_settings() {
        let mut s = Shared { installed: None, latest: None, downloading: false, error: None };
        let mut stt = SttSettings::default();
        assert_eq!(status(&s, &stt).phase, Phase::Waiting);
        s.latest = Some(Latest { language: "pl".into(), at: 0, release: None });
        assert_eq!(status(&s, &stt).phase, Phase::Unsupported);
        s.error = Some("x".into());
        assert_eq!(status(&s, &stt).phase, Phase::Failed);
        s.installed = serde_json::from_str(r#"{"languages": ["pl"], "asr": "a", "vad": "b"}"#).ok();
        assert_eq!(status(&s, &stt).phase, Phase::Ready);
        stt.language = String::new();
        assert_eq!(status(&s, &stt).phase, Phase::NoLanguage);
        stt.offline_fallback = false;
        assert_eq!(status(&s, &stt).phase, Phase::Off);
    }
}
