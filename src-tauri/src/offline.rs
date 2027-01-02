//! Keeps the offline speech model (`hyperrust_core::stt::offline`) ready:
//! downloads the one for the dictation language, asks its repository once a
//! day for a newer one and installs that when the user says so.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use hyperrust_core::config::SttSettings;
use hyperrust_core::error::Error;
use hyperrust_core::stt::offline::{self, Gate, Installed, OfflineModel, Offer};
use hyperrust_core::update;
use reqwest::Client;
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
/// Nothing is fetched or announced until no dictation ran for this long.
const QUIET_MS: u64 = 5_000;

struct Shared {
    installed: Option<Installed>,
    /// The repository's answer for the language it was asked about.
    latest: Option<Latest>,
    downloading: bool,
    /// The last thing tried failed. Stays until the next try.
    error: Option<Failure>,
}

struct Latest {
    language: String,
    /// Unix seconds.
    at: u64,
    offer: Offer,
    /// The offered model does not install here (damaged, no disk space): it is
    /// not downloaded again until the next daily check or a click.
    unusable: bool,
}

struct Failure {
    text: String,
    /// Installing failed, not asking for the newest model.
    install: bool,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { installed: None, latest: None, downloading: false, error: None });
static WAKE_UP: Notify = Notify::const_new();
static UPDATE_REQUESTED: AtomicBool = AtomicBool::new(false);
/// The installed model should be loaded once to see whether it still works.
static UNCHECKED: AtomicBool = AtomicBool::new(true);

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
    /// The only models for the language need a newer HyperRust.
    NeedsApp,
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
    /// `error` is about installing, not about asking for a newer model.
    install_failed: bool,
    /// A missing model is tried again within minutes, not once a day.
    retries_soon: bool,
}

fn status(s: &Shared, stt: &SttSettings, dir: &Path) -> OfflineStatus {
    let language = stt.language().unwrap_or_default();
    let latest = s.latest.as_ref().filter(|l| l.language == language);
    let release = latest.and_then(|l| l.offer.release.as_ref());
    let needs_newer_app = latest.is_some_and(|l| l.offer.needs_newer_app);
    let covered = s.installed.as_ref().filter(|i| i.model(dir, language).is_some());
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
    } else if latest.is_some() && release.is_none() {
        if needs_newer_app {
            Phase::NeedsApp
        } else {
            Phase::Unsupported
        }
    } else {
        Phase::Waiting
    };
    let ready = phase == Phase::Ready;
    OfflineStatus {
        update: ready && release.zip(covered).is_some_and(|(r, i)| !r.is_installed(i)),
        needs_newer_app: ready && needs_newer_app,
        error: s.error.as_ref().map(|e| e.text.clone()),
        install_failed: s.error.as_ref().is_some_and(|e| e.install),
        retries_soon: !latest.is_some_and(|l| l.unusable),
        phase,
    }
}

#[tauri::command]
pub fn get_offline_status(state: tauri::State<'_, AppState>) -> OfflineStatus {
    status(&shared(), &state.settings().stt, &paths::offline_model_dir())
}

/// Install the newest model now, or try again after a failure.
#[tauri::command]
pub fn update_offline_model() {
    UPDATE_REQUESTED.store(true, Ordering::SeqCst);
    WAKE_UP.notify_one();
}

pub fn settings_changed(app: &AppHandle) {
    WAKE_UP.notify_one();
    changed(app);
}

/// A dictation failed although a model was ready: see whether it still loads.
pub fn check_again() {
    UNCHECKED.store(true, Ordering::SeqCst);
    WAKE_UP.notify_one();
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

/// The language the saved settings want a model for.
fn wanted(state: &AppState) -> Option<String> {
    let stt = state.settings().stt;
    stt.language().filter(|_| stt.offline_fallback).map(str::to_string)
}

async fn wait_until_quiet(state: &AppState) {
    while !state.is_idle(QUIET_MS) {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub async fn run(app: AppHandle) {
    let dir = paths::offline_model_dir();
    offline::cleanup(&dir);
    shared().installed = offline::installed(&dir);
    let client = match update::client() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("model offline: {e}");
            return;
        }
    };
    tokio::time::sleep(FIRST_CHECK_DELAY).await;
    loop {
        check_installed(&app, &dir).await;
        let result = refresh(&app, &client, &dir).await;
        let failed = {
            let mut s = shared();
            s.downloading = false;
            match result {
                Ok(true) => s.error = None,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!("model offline: {}", e.text);
                    s.error = Some(e);
                }
            }
            s.error.is_some()
        };
        changed(&app);
        let _ = tokio::time::timeout(if failed { RETRY } else { WAKE }, WAKE_UP.notified()).await;
    }
}

/// Forget a model that no longer loads, so that [`refresh`] downloads it again.
async fn check_installed(app: &AppHandle, dir: &Path) {
    if !UNCHECKED.swap(false, Ordering::SeqCst) {
        return;
    }
    let installed = shared().installed.clone();
    let Some(installed) = installed else {
        return;
    };
    wait_until_quiet(&app.state::<AppState>()).await;
    if let Err(e) = installed.check(dir).await {
        tracing::warn!("model offline uszkodzony: {e}");
        offline::discard(dir);
        shared().installed = None;
        changed(app);
    }
}

/// The language to ask the repository about now, if any.
fn due(state: &AppState) -> Option<String> {
    let language = wanted(state)?;
    let missing = model(&state.settings().stt).is_none();
    let now = crate::history::now_ms() / 1000;
    let s = shared();
    let fresh = s.latest.as_ref().filter(|l| l.language == language && now.abs_diff(l.at) < CHECK_AGE_S);
    let due = match fresh {
        None => true,
        Some(l) => UPDATE_REQUESTED.load(Ordering::SeqCst) || (missing && l.offer.release.is_some() && !l.unusable),
    };
    due.then_some(language)
}

/// Whether trying again soon may help.
fn is_temporary(e: &Error) -> bool {
    matches!(e, Error::Network(_) | Error::Timeout(_) | Error::Http { .. } | Error::RateLimited { .. })
}

/// Ask for the newest model and install it when there is none yet or the user
/// wants it. `false`: nothing to do now.
async fn refresh(app: &AppHandle, client: &Client, dir: &Path) -> Result<bool, Failure> {
    let state = app.state::<AppState>();
    if due(&state).is_none() {
        return Ok(false);
    }
    wait_until_quiet(&state).await;
    // The settings may have changed in the meantime.
    let Some(language) = due(&state) else {
        return Ok(false);
    };
    let still_wanted = || wanted(&state).as_ref() == Some(&language);
    let update = UPDATE_REQUESTED.swap(false, Ordering::SeqCst);
    let install = update || model(&state.settings().stt).is_none();
    if install {
        shared().downloading = true;
        changed(app);
    }
    let offer = offline::latest(client, &language).await.map_err(|e| Failure { text: e.to_string(), install: false })?;
    let release = offer.release.clone();
    let at = crate::history::now_ms() / 1000;
    shared().latest = Some(Latest { language: language.clone(), at, offer, unusable: false });
    let Some(release) = release else {
        return Ok(true);
    };
    if install {
        let gate = || match (still_wanted(), state.is_idle(0)) {
            (false, _) => Gate::Stop,
            (_, false) => Gate::Wait,
            _ => Gate::Go,
        };
        match offline::install(client, dir, &release, gate).await {
            Ok(installed) => {
                shared().installed = Some(installed);
                tracing::info!("model offline gotowy ({language})");
            }
            // The changed settings have already asked for the next round.
            Err(Error::Cancelled) => {}
            Err(e) => {
                if let Some(latest) = shared().latest.as_mut() {
                    latest.unusable = !is_temporary(&e);
                }
                return Err(Failure { text: e.to_string(), install: true });
            }
        }
        return Ok(true);
    }
    wait_until_quiet(&state).await;
    if still_wanted() && status(&shared(), &state.settings().stt, dir).update {
        crate::model_watch::announce_offline_model(app, release.id());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_follows_the_settings() {
        let dir = std::env::temp_dir().join(format!("hyperrust-offline-app-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Shared { installed: None, latest: None, downloading: false, error: None };
        let mut stt = SttSettings::default();
        let phase = |s: &Shared, stt: &SttSettings| status(s, stt, &dir).phase;
        assert_eq!(phase(&s, &stt), Phase::Waiting);
        s.latest = Some(Latest { language: "pl".into(), at: 0, offer: Offer::default(), unusable: false });
        assert_eq!(phase(&s, &stt), Phase::Unsupported);
        s.latest.as_mut().unwrap().offer.needs_newer_app = true;
        assert_eq!(phase(&s, &stt), Phase::NeedsApp);
        s.error = Some(Failure { text: "x".into(), install: true });
        assert_eq!(phase(&s, &stt), Phase::Failed);
        assert!(status(&s, &stt, &dir).retries_soon);
        s.latest.as_mut().unwrap().unusable = true;
        assert!(!status(&s, &stt, &dir).retries_soon);
        // A model whose files are gone is not ready.
        s.installed = serde_json::from_str(r#"{"languages": ["pl"], "asr": "a", "vad": "b"}"#).ok();
        assert_eq!(phase(&s, &stt), Phase::Failed);
        for name in ["tinyasr-a.bin", "tinyasr-b.bin"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        assert_eq!(phase(&s, &stt), Phase::Ready);
        assert!(status(&s, &stt, &dir).needs_newer_app);
        stt.language = String::new();
        assert_eq!(phase(&s, &stt), Phase::NoLanguage);
        stt.offline_fallback = false;
        assert_eq!(phase(&s, &stt), Phase::Off);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
