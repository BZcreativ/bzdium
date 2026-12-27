use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager};

pub const EVENT_STATE_CHANGED: &str = "state-changed";
pub const EVENT_URL_CHANGED: &str = "url-changed";
/// Transient UI message (`&str` payload) rendered as a toast by `app.js`.
pub const EVENT_NOTICE: &str = "app-notice";
pub const UI_WEBVIEW_LABEL: &str = "main";

/// What a sidebar entry is backed by. `Web` services are ordinary embedded
/// pages (webview per service); `GrokApi` is the native Grok assistant: no
/// webview at all, the UI webview renders the chat surface instead (see
/// webviews::activate and grok.rs). Serialization is camelCase on the wire
/// ("grokApi"); services.json predates this field, so it must default to Web.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ServiceKind {
    #[default]
    Web,
    GrokApi,
}

impl ServiceKind {
    /// serde's `skip_serializing_if` hands the field by reference; keep the
    /// signature in that shape so the attribute path is direct.
    pub fn is_web(kind: &ServiceKind) -> bool {
        matches!(kind, ServiceKind::Web)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Service {
    pub id: String,
    pub name: String,
    pub url: String,
    pub icon: String,
    pub enabled: bool,
    pub order: u32,
    /// What backs this entry; absent (older services.json) means Web.
    #[serde(default, skip_serializing_if = "ServiceKind::is_web")]
    pub kind: ServiceKind,
    /// Brand icon slug (dist/assets/icons/<slug>.svg); None -> monogram.
    /// Old services.json files predate this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_id: Option<String>,
    /// Uploaded custom icon: file name inside <dataDir>/icons/. Takes
    /// precedence over icon_id. Old services.json files predate this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_icon: Option<String>,
    #[serde(default)]
    pub hibernated: bool,
    #[serde(default)]
    pub badge_count: u32,
    #[serde(default)]
    pub ignore_tls_errors: bool,
    /// Per-app typography preference (family/size/shortcuts), injected into
    /// this service's webview only. Absent in services.json files written
    /// before this field existed -> `FontConfig::default()`.
    #[serde(default)]
    pub font: crate::fonts::FontConfig,
}

fn default_show_url_bar() -> bool {
    true
}

/// Where a service page's new-window links (`target="_blank"`,
/// `window.open`) are opened.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum LinkTarget {
    /// The OS default browser.
    #[default]
    Browser,
    /// A separate bzdium window (own profile, under `<dataDir>/links/`).
    Bzdium,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub hibernation_minutes: u64,
    pub minimize_to_tray: bool,
    pub start_with_windows: bool,
    pub dark_ui: bool,
    /// Older settings.json files predate this field; default to visible.
    #[serde(default = "default_show_url_bar")]
    pub show_url_bar: bool,
    /// Developer mode: surfaces DevTools entries in the UI (troubleshooting).
    /// Older settings.json files predate this field.
    #[serde(default)]
    pub dev_mode: bool,
    /// Where new-window links from service pages open. Older settings.json
    /// files predate this field; default to the OS browser.
    #[serde(default)]
    pub link_target: LinkTarget,
    /// Opt-in Agent Access API (local MCP + REST surface). OFF by default:
    /// nothing binds a socket until a human ticks this in Settings. Older
    /// settings.json files predate this field, so it must default to false —
    /// an unknown field must never silently enable a network listener.
    #[serde(default)]
    pub agent_access: bool,
    /// Watchdog: hard-reload a service webview that stopped answering
    /// liveness probes while the machine is online (recovery for wedged
    /// pages — see `watchdog.rs`). ON by default; older settings.json files
    /// predate this field and adopt the safer-for-users default.
    #[serde(default = "default_auto_recover")]
    pub auto_recover: bool,
    /// Windows only: absolute folder of a WebView2 runtime to pin every
    /// webview to (must contain msedgewebview2.exe), applied via the
    /// WEBVIEW2_BROWSER_EXECUTABLE_FOLDER loader variable before the first
    /// webview is created — i.e. it takes effect on the NEXT app start.
    /// None (or anything invalid at startup) means the system Evergreen
    /// runtime. Older settings.json files predate this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webview2_runtime_folder: Option<String>,
    /// Grok assistant (xAI API) default model id. Chosen from the live
    /// model list the API reports, never hardcoded; None = pick the first
    /// grok-* model the API returns. Older settings.json predate this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_model: Option<String>,
}

fn default_auto_recover() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hibernation_minutes: 30,
            minimize_to_tray: true,
            start_with_windows: false,
            dark_ui: true,
            show_url_bar: true,
            dev_mode: false,
            link_target: LinkTarget::Browser,
            agent_access: false,
            auto_recover: true,
            webview2_runtime_folder: None,
            grok_model: None,
        }
    }
}

/// Serializable snapshot sent to the UI (`get_state` / `state-changed`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppState {
    pub services: Vec<Service>,
    pub active_service_id: Option<String>,
    pub settings: Settings,
    pub total_badge_count: u32,
    pub data_dir: String,
}

/// Runtime state managed by Tauri. `last_active` is intentionally not
/// serialized; entries are (re)created whenever a service is activated.
pub struct StateInner {
    pub services: Vec<Service>,
    pub active_service_id: Option<String>,
    pub settings: Settings,
    pub data_dir: PathBuf,
    pub last_active: HashMap<String, Instant>,
}

pub type SharedState = Mutex<StateInner>;

impl StateInner {
    pub fn new(data_dir: PathBuf) -> Self {
        let settings = crate::storage::load_settings(&data_dir);
        let services = crate::storage::load_services(&data_dir);
        Self {
            services,
            active_service_id: None,
            settings,
            data_dir,
            last_active: HashMap::new(),
        }
    }

    pub fn snapshot(&self) -> AppState {
        let mut services = self.services.clone();
        services.sort_by_key(|s| s.order);
        let total_badge_count = services
            .iter()
            .map(|s| s.badge_count)
            .fold(0u32, u32::saturating_add);
        AppState {
            services,
            active_service_id: self.active_service_id.clone(),
            settings: self.settings.clone(),
            total_badge_count,
            data_dir: self.data_dir.to_string_lossy().into_owned(),
        }
    }

    pub fn service(&self, id: &str) -> Option<&Service> {
        self.services.iter().find(|s| s.id == id)
    }

    pub fn service_mut(&mut self, id: &str) -> Option<&mut Service> {
        self.services.iter_mut().find(|s| s.id == id)
    }

    pub fn touch(&mut self, id: &str) {
        self.last_active.insert(id.to_string(), Instant::now());
    }

    pub fn save_settings(&self) -> Result<(), String> {
        crate::storage::save_settings(&self.data_dir, &self.settings)
    }

    pub fn save_services(&self) -> Result<(), String> {
        crate::storage::save_services(&self.data_dir, &self.services)
    }
}

/// Emits the `state-changed` event carrying the full snapshot to the UI
/// webview only (spec section 6). Callers build the snapshot while holding
/// the state lock and emit AFTER releasing it (threading contract §rule 2).
/// The window title carries the unread total, so it is refreshed here too:
/// removing or disabling a service changes the total just like a new badge.
pub fn emit_snapshot(app: &AppHandle, snapshot: &AppState) {
    if let Some(window) = app.get_window(UI_WEBVIEW_LABEL) {
        let title = match snapshot.total_badge_count {
            0 => "bzdium".to_string(),
            total => format!("bzdium ({total})"),
        };
        let _ = window.set_title(&title);
    }
    if let Err(e) = app.emit_to(UI_WEBVIEW_LABEL, EVENT_STATE_CHANGED, snapshot) {
        eprintln!("failed to emit {EVENT_STATE_CHANGED}: {e}");
    }
}

/// Notifies the UI that a service webview navigated (drives the URL bar).
/// Safe to call from the `on_page_load` hook: touches no state.
pub fn emit_url_changed(app: &AppHandle, service_id: &str, url: &str) {
    use serde::Serialize;
    #[derive(Serialize, Clone)]
    #[serde(rename_all = "camelCase")]
    struct Payload<'a> {
        id: &'a str,
        url: &'a str,
    }
    if let Err(e) = app.emit_to(
        UI_WEBVIEW_LABEL,
        EVENT_URL_CHANGED,
        Payload { id: service_id, url },
    ) {
        eprintln!("failed to emit {EVENT_URL_CHANGED}: {e}");
    }
}

/// Sends a transient, user-facing message to the UI webview (rendered as a
/// toast). Needed for operations that have no command error channel — notably
/// the `on_new_window` browser hand-off, which runs inside a wry callback.
/// Without this a failure would be invisible: release builds set
/// `windows_subsystem = "windows"`, so `eprintln!` has no console to reach.
pub fn emit_notice(app: &AppHandle, message: &str) {
    if let Err(e) = app.emit_to(UI_WEBVIEW_LABEL, EVENT_NOTICE, message) {
        eprintln!("failed to emit {EVENT_NOTICE}: {e}");
    }
}
