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
    /// Loaded once without an error, so a dictation can count on it.
    installed: Option<Installed>,
    search: Option<Search>,
    /// The language whose newest model the user asked to install.
    request: Option<String>,
}

/// What is known about the models for one language. Another language starts
/// a new one, so nothing of it can be taken for the other's.
#[derive(Default)]
struct Search {
    language: String,
    /// Unix seconds of the repository's last answer.
    checked_at: u64,
    offer: Offer,
    downloading: bool,
    /// The last try failed.
    error: Option<Failure>,
    /// The offered model does not install here (damaged, no disk space): it is
    /// not downloaded again until the next daily check or a click.
    unusable: bool,
}

struct Failure {
    error: Error,
    /// Installing failed, not asking for the newest model.
    install: bool,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { installed: None, search: None, request: None });
static WAKE_UP: Notify = Notify::const_new();
/// The installed model should be loaded once to see whether it still works.
static UNCHECKED: AtomicBool = AtomicBool::new(false);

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
    let search = s.search.as_ref().filter(|f| f.language == language);
    let release = search.and_then(|f| f.offer.release.as_ref());
    let needs_newer_app = search.is_some_and(|f| f.offer.needs_newer_app);
    let error = search.and_then(|f| f.error.as_ref());
    let covered = s.installed.as_ref().filter(|i| i.model(dir, language).is_some());
    let phase = if !stt.offline_fallback {
        Phase::Off
    } else if language.is_empty() {
        Phase::NoLanguage
    } else if search.is_some_and(|f| f.downloading) {
        Phase::Downloading
    } else if covered.is_some() {
        Phase::Ready
    } else if error.is_some() {
        Phase::Failed
    } else if search.is_some_and(|f| f.checked_at > 0) && release.is_none() {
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
        // Worded here, in the language the window has now.
        error: error.map(|e| e.error.to_string()),
        install_failed: error.is_some_and(|e| e.install),
        retries_soon: search.is_none_or(|f| !f.unusable),
        phase,
    }
}

#[tauri::command]
pub fn get_offline_status(state: tauri::State<'_, AppState>) -> OfflineStatus {
    status(&shared(), &state.settings().stt, &paths::offline_model_dir())
}

/// Install the newest model now, or try again after a failure.
#[tauri::command]
pub fn update_offline_model(state: tauri::State<'_, AppState>) {
    let language = wanted(&state);
    shared().request = language;
    WAKE_UP.notify_one();
}

pub fn settings_changed(app: &AppHandle) {
    let language = wanted(&app.state::<AppState>());
    {
        let mut s = shared();
        // A click was about the model of the language set then.
        if s.request != language {
            s.request = None;
        }
    }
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
    check_installed(&app, &dir).await;
    let client = match update::client() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("model offline: {e}");
            return;
        }
    };
    tokio::time::sleep(FIRST_CHECK_DELAY).await;
    loop {
        // One that did not load may have been locked for a moment: try it
        // again before downloading another.
        if UNCHECKED.swap(false, Ordering::SeqCst) || shared().installed.is_none() {
            check_installed(&app, &dir).await;
        }
        refresh(&app, &client, &dir).await;
        changed(&app);
        let failed = shared().search.as_ref().is_some_and(|f| f.error.is_some());
        let _ = tokio::time::timeout(if failed { RETRY } else { WAKE }, WAKE_UP.notified()).await;
    }
}

/// Offer the model on disk to dictations once it loads. Without one that does,
/// [`refresh`] downloads it again.
async fn check_installed(app: &AppHandle, dir: &Path) {
    let Some(installed) = offline::installed(dir) else {
        return;
    };
    let result = installed.check(dir).await;
    shared().installed = match result {
        Ok(()) => Some(installed),
        Err(e) => {
            tracing::warn!("model offline nie wczytuje się: {e}");
            None
        }
    };
    changed(app);
}

/// The language to ask the repository about now, if any.
fn due(state: &AppState) -> Option<String> {
    let language = wanted(state)?;
    let missing = model(&state.settings().stt).is_none();
    let now = crate::history::now_ms() / 1000;
    let s = shared();
    let requested = s.request.as_ref() == Some(&language);
    let fresh = s.search.as_ref().filter(|f| f.language == language && now.abs_diff(f.checked_at) < CHECK_AGE_S);
    let due = requested || fresh.is_none_or(|f| missing && f.offer.release.is_some() && !f.unusable);
    due.then_some(language)
}

/// Whether trying again soon may help.
fn is_temporary(e: &Error) -> bool {
    matches!(e, Error::Network(_) | Error::Timeout(_) | Error::Http { .. })
}

/// Ask for the newest model and install it when there is none yet or the user
/// wants it. Does nothing when neither is due.
async fn refresh(app: &AppHandle, client: &Client, dir: &Path) {
    let state = app.state::<AppState>();
    if due(&state).is_none() {
        return;
    }
    wait_until_quiet(&state).await;
    // The settings may have changed in the meantime.
    let Some(language) = due(&state) else {
        return;
    };
    let missing = model(&state.settings().stt).is_none();
    let requested = {
        let mut s = shared();
        let requested = s.request.take().as_ref() == Some(&language);
        let known = s.search.take().filter(|f| f.language == language).unwrap_or_default();
        s.search = Some(Search { language: language.clone(), downloading: missing || requested, error: None, unusable: false, ..known });
        requested
    };
    changed(app);
    let result = search(app, client, dir, &language, missing || requested).await;
    let still_wanted = wanted(&state).as_ref() == Some(&language);
    let mut s = shared();
    let Some(search) = s.search.as_mut() else {
        return;
    };
    search.downloading = false;
    if let Err(failure) = result {
        tracing::warn!("model offline: {}", failure.error);
        let temporary = is_temporary(&failure.error);
        search.unusable = failure.install && !temporary;
        search.error = Some(failure);
        if requested && temporary && still_wanted {
            s.request = Some(language);
        }
    }
}

async fn search(app: &AppHandle, client: &Client, dir: &Path, language: &str, install: bool) -> Result<(), Failure> {
    let state = app.state::<AppState>();
    let still_wanted = || wanted(&state).as_deref() == Some(language);
    let offer = offline::latest(client, language).await.map_err(|error| Failure { error, install: false })?;
    let release = offer.release.clone();
    if let Some(search) = shared().search.as_mut() {
        search.checked_at = crate::history::now_ms() / 1000;
        search.offer = offer;
    }
    let Some(release) = release else {
        return Ok(());
    };
    if install {
        let gate = || match (still_wanted(), state.is_idle(0)) {
            (false, _) => Gate::Stop,
            (_, false) => Gate::Wait,
            _ => Gate::Go,
        };
        let current = shared().installed.clone();
        return match offline::install(client, dir, &release, current.as_ref(), gate).await {
            Ok(installed) => {
                shared().installed = Some(installed);
                tracing::info!("model offline gotowy ({language})");
                Ok(())
            }
            // The changed settings have already asked for the next round.
            Err(Error::Cancelled) => Ok(()),
            Err(error) => Err(Failure { error, install: true }),
        };
    }
    wait_until_quiet(&state).await;
    if still_wanted() && status(&shared(), &state.settings().stt, dir).update {
        crate::model_watch::announce_offline_model(app, release.id());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_follows_the_settings() {
        let dir = std::env::temp_dir().join(format!("hyperrust-offline-app-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Shared { installed: None, search: None, request: None };
        let mut stt = SttSettings::default();
        let phase = |s: &Shared, stt: &SttSettings| status(s, stt, &dir).phase;
        assert_eq!(phase(&s, &stt), Phase::Waiting);
        s.search = Some(Search { language: "pl".into(), checked_at: 1, ..Search::default() });
        assert_eq!(phase(&s, &stt), Phase::Unsupported);
        s.search.as_mut().unwrap().offer.needs_newer_app = true;
        assert_eq!(phase(&s, &stt), Phase::NeedsApp);
        s.search.as_mut().unwrap().error = Some(Failure { error: Error::Network("x".into()), install: true });
        assert_eq!(phase(&s, &stt), Phase::Failed);
        assert!(status(&s, &stt, &dir).retries_soon);
        s.search.as_mut().unwrap().unusable = true;
        assert!(!status(&s, &stt, &dir).retries_soon);
        // Another language's failure and download are not this one's.
        s.search.as_mut().unwrap().downloading = true;
        stt.language = "en".into();
        assert_eq!(phase(&s, &stt), Phase::Waiting);
        assert!(status(&s, &stt, &dir).error.is_none());
        s.search.as_mut().unwrap().downloading = false;
        stt.language = "pl".into();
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
