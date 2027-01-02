//! Tells the user about a newer speech recognition model of the vendor they
//! use: after start-up and then once a day the public OpenRouter catalog is
//! compared with the model from the settings. A newer one gets a Windows
//! notification once and a bar in the settings window until the user switches
//! the model or closes the bar.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use hyperrust_core::catalog::{self, CatalogModel};
use hyperrust_core::Settings;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::paths;
use crate::state::AppState;

const FIRST_CHECK_DELAY: Duration = Duration::from_secs(15);
/// The loop wakes hourly and asks the catalog when the last answer is a day
/// old: one long sleep would drift with every suspend of a laptop.
const WAKE: Duration = Duration::from_secs(3_600);
const RETRY: Duration = Duration::from_secs(60);
const CATALOG_AGE_S: u64 = 86_400;
/// The catalog and the notification wait until no dictation ran for this long.
const QUIET_MS: u64 = 5_000;

/// The last fetched catalog; empty before the first answer.
static CATALOG: Mutex<Vec<CatalogModel>> = Mutex::new(Vec::new());

/// A newer model than the one in use, for the bar in the settings window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelNotice {
    owner: String,
    name: String,
    /// Unix seconds the catalog added it.
    created: u64,
    /// The model in use, as the settings name it.
    yours: String,
}

/// What the user already knows, per vendor: the date of the newest model
/// announced by a notification and of the one whose bar was closed. A model
/// is news only when it is newer than that.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Seen {
    notified: BTreeMap<String, u64>,
    dismissed: BTreeMap<String, u64>,
    /// The offline model last announced (`Release::id`).
    offline: String,
}

fn covers(seen: &BTreeMap<String, u64>, notice: &ModelNotice) -> bool {
    seen.get(&notice.owner).is_some_and(|&t| t >= notice.created)
}

impl Seen {
    fn shows_bar(&self, notice: &ModelNotice) -> bool {
        !covers(&self.dismissed, notice)
    }

    fn needs_notification(&self, notice: &ModelNotice) -> bool {
        self.shows_bar(notice) && !covers(&self.notified, notice)
    }
}

fn seen_file() -> PathBuf {
    paths::config_dir().join("model-news.json")
}

/// Kept in memory too, so an unwritable file cannot repeat a notification
/// every hour.
fn seen() -> &'static Mutex<Seen> {
    static SEEN: OnceLock<Mutex<Seen>> = OnceLock::new();
    SEEN.get_or_init(|| {
        let saved = std::fs::read_to_string(seen_file()).ok();
        Mutex::new(saved.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default())
    })
}

fn update_seen(change: impl FnOnce(&mut Seen)) {
    let mut seen = seen().lock().expect("model news");
    change(&mut seen);
    let json = serde_json::to_vec_pretty(&*seen).expect("model news serialize");
    let saved = std::fs::create_dir_all(paths::config_dir())
        .and_then(|()| hyperrust_core::update::write_atomically(&seen_file(), &json));
    if let Err(e) = saved {
        tracing::warn!("zapis model-news.json: {e}");
    }
}

fn notice(models: &[CatalogModel], settings: &Settings) -> Option<ModelNotice> {
    let yours = settings.stt.active_model();
    let model = catalog::newer(models, &catalog::openrouter_stt_id(settings.stt.provider, yours))?;
    Some(ModelNotice {
        owner: model.owner.clone(),
        name: model.name.clone(),
        created: model.created?,
        yours: yours.to_string(),
    })
}

fn current(settings: &Settings) -> Option<ModelNotice> {
    notice(&CATALOG.lock().expect("model catalog"), settings)
}

/// The bar for the saved settings, unless the user closed it.
#[tauri::command]
pub fn get_model_notice(state: State<'_, AppState>) -> Option<ModelNotice> {
    current(&state.settings()).filter(|n| seen().lock().expect("model news").shows_bar(n))
}

/// Close the bar until the vendor adds a model newer than this one.
#[tauri::command]
pub fn dismiss_model_notice(owner: String, created: u64) {
    update_seen(|s| {
        s.dismissed.insert(owner, created);
    });
}

fn now_s() -> u64 {
    crate::history::now_ms() / 1000
}

/// No request, disk write or notification during a dictation or a recording.
async fn wait_until_quiet(state: &AppState) {
    while !state.is_idle(QUIET_MS) {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

pub async fn run(app: AppHandle) {
    let state = app.state::<AppState>();
    let mut fetched_at: Option<u64> = None;
    tokio::time::sleep(FIRST_CHECK_DELAY).await;
    loop {
        if fetched_at.is_none_or(|t| now_s().abs_diff(t) >= CATALOG_AGE_S) {
            wait_until_quiet(&state).await;
            match catalog::get_list(state.http.get(catalog::OPENROUTER_STT_URL)).await {
                Ok(models) => {
                    *CATALOG.lock().expect("model catalog") = models;
                    fetched_at = Some(now_s());
                    // An open settings window asks for the bar again.
                    let _ = app.emit("model-notice", ());
                }
                Err(e) => tracing::debug!("katalog modeli: {e}"),
            }
        }
        if unannounced(&state.settings()).is_some() {
            wait_until_quiet(&state).await;
            // The model may have been changed in the meantime.
            if let Some(n) = unannounced(&state.settings()) {
                notify(&app, n);
            }
        }
        // Right after login the network may not be up yet.
        tokio::time::sleep(if fetched_at.is_some() { WAKE } else { RETRY }).await;
    }
}

fn unannounced(settings: &Settings) -> Option<ModelNotice> {
    current(settings).filter(|n| seen().lock().expect("model news").needs_notification(n))
}

fn notify(app: &AppHandle, n: ModelNotice) {
    let (name, yours) = (&n.name, &n.yours);
    tracing::info!("nowszy model rozpoznawania mowy: {name} (używany: {yours})");
    let title = hyperrust_core::tr!("Newer speech recognition model", "Nowszy model rozpoznawania mowy");
    let body = hyperrust_core::tr!(
        "{name} is available. You use {yours}. Click to change the model.",
        "Jest już {name}. Używasz {yours}. Kliknij, aby zmienić model."
    );
    if let Err(e) = toast::show(app, &title, &body) {
        // Nothing was shown: the next wake tries again.
        tracing::warn!("powiadomienie Windows: {e}");
        return;
    }
    update_seen(|s| {
        s.notified.insert(n.owner, n.created);
    });
}

/// One notification per newer offline model (`id`); the button is on the
/// speech recognition page, which a click opens.
pub fn announce_offline_model(app: &AppHandle, id: String) {
    if seen().lock().expect("model news").offline == id {
        return;
    }
    tracing::info!("nowszy model offline");
    let title = hyperrust_core::tr!("Newer offline speech model", "Nowszy model rozpoznawania offline");
    let body = hyperrust_core::tr!("Click to update it in the settings.", "Kliknij, aby zaktualizować go w ustawieniach.");
    match toast::show(app, &title, &body) {
        Ok(()) => update_seen(|s| s.offline = id),
        Err(e) => tracing::warn!("powiadomienie Windows: {e}"),
    }
}

/// Text for a toast's XML: the model name comes from the network.
#[cfg_attr(not(windows), allow(dead_code))]
fn xml_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(windows)]
mod toast {
    use std::sync::Mutex;

    use tauri::AppHandle;
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

    use super::xml_text;

    const APP_ID: &str = "pl.jarx.hyperrust";
    /// Held so the click handler lives as long as the notification may be clicked.
    static SHOWN: Mutex<Vec<ToastNotification>> = Mutex::new(Vec::new());

    /// Windows shows notifications only of apps it knows by an id. A portable
    /// EXE has no Start menu shortcut to carry one, so the id is registered in HKCU.
    fn register() -> std::io::Result<()> {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(format!(r"Software\Classes\AppUserModelId\{APP_ID}"))?;
        key.set_value("DisplayName", &"HyperRust")?;
        // Without the picture Windows shows a generic one.
        let icon = crate::paths::logs_dir().with_file_name("icon.png");
        if std::fs::write(&icon, include_bytes!("../icons/128x128.png")).is_ok() {
            key.set_value("IconUri", &icon.display().to_string())?;
        }
        Ok(())
    }

    /// Show a notification; a click opens the speech recognition page.
    pub fn show(app: &AppHandle, title: &str, body: &str) -> Result<(), String> {
        register().map_err(|e| e.to_string())?;
        let (title, body) = (xml_text(title), xml_text(body));
        let xml = format!(
            r#"<toast><visual><binding template="ToastGeneric"><text>{title}</text><text>{body}</text></binding></visual></toast>"#
        );
        let app = app.clone();
        let show = || -> windows::core::Result<()> {
            let doc = XmlDocument::new()?;
            doc.LoadXml(&HSTRING::from(xml))?;
            let toast = ToastNotification::CreateToastNotification(&doc)?;
            toast.Activated(&TypedEventHandler::new(move |_, _| {
                let app = app.clone();
                // Off the notification's thread: opening a window waits for the main one.
                tauri::async_runtime::spawn(async move { crate::tray::open_page(&app, "stt") });
                Ok(())
            }))?;
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)?;
            SHOWN.lock().expect("toast").push(toast);
            Ok(())
        };
        show().map_err(|e| e.to_string())
    }
}

#[cfg(not(windows))]
mod toast {
    pub fn show(_app: &tauri::AppHandle, _title: &str, _body: &str) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models() -> Vec<CatalogModel> {
        catalog::parse_list(
            r#"{"data": [
                {"id": "elevenlabs/scribe-v2", "created": 100},
                {"id": "elevenlabs/scribe-v3", "name": "ElevenLabs: Scribe v3", "created": 200}
            ]}"#,
        )
        .unwrap()
    }

    #[test]
    fn compares_the_model_dictations_really_use() {
        let mut s = Settings::default();
        s.stt.models.elevenlabs_realtime = "scribe_v3_live".into();
        s.stt.models.elevenlabs = "scribe_v2".into();
        assert_eq!(notice(&models(), &s), None);
        s.stt.streaming = false;
        let n = notice(&models(), &s).unwrap();
        assert_eq!((n.name.as_str(), n.yours.as_str()), ("ElevenLabs: Scribe v3", "scribe_v2"));
    }

    #[test]
    fn notifies_once_per_model_and_never_after_the_bar_was_closed() {
        let n = |created| ModelNotice { owner: "elevenlabs".into(), name: "x".into(), created, yours: "y".into() };
        let mut seen = Seen::default();
        assert!(seen.needs_notification(&n(200)));
        seen.notified.insert("elevenlabs".into(), 200);
        assert!(!seen.needs_notification(&n(200)) && seen.shows_bar(&n(200)));
        assert!(seen.needs_notification(&n(300)));
        seen.dismissed.insert("elevenlabs".into(), 300);
        assert!(!seen.shows_bar(&n(300)) && !seen.needs_notification(&n(300)));
        // Another vendor has its own dates.
        assert!(seen.needs_notification(&ModelNotice { owner: "x-ai".into(), ..n(100) }));
    }

    #[test]
    fn model_names_cannot_break_the_notification() {
        assert_eq!(xml_text("A&B <v3>"), "A&amp;B &lt;v3&gt;");
    }
}
