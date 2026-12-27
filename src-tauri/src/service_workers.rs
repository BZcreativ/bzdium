//! Unsticks service workers that WebView2 leaves in "starting" forever.
//!
//! WebView2 bug (MicrosoftEdge/WebView2Feedback #5764): when a webview has any
//! WebResourceRequested filter, a service worker using static routes often
//! never finishes starting after the app is restarted. The page comes from the
//! worker's cache, but every other request waits for the worker for good. Gmail
//! has such a worker: it opens without icons, says "Not connected" and never
//! finishes loading. wry registers a filter on every webview for Tauri's IPC,
//! so bzdium cannot avoid the trigger. Reloading does not help; stopping the
//! stuck worker does, and the browser then starts it normally.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::Manager;
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;
use webview2_com::{
    take_pwstr, CallDevToolsProtocolMethodCompletedHandler, DevToolsProtocolEventReceivedEventHandler,
};
use windows_core::{HSTRING, PWSTR};

/// What is known about the workers of one webview.
#[derive(Default)]
struct Workers {
    /// Version ids of workers that are starting now.
    starting: HashSet<String>,
    stops: u32,
}

type Shared = Arc<Mutex<Workers>>;

/// How long a worker may take to start. A healthy one needs well under a
/// second; the limit doubles after every stop, so a machine that is merely slow
/// cannot have its workers stopped over and over.
fn patience(stops: u32) -> Duration {
    Duration::from_secs(2 << stops.min(4))
}

/// Watches the service workers of one service webview for its lifetime.
pub fn watch(webview: &tauri::Webview<tauri::Wry>) {
    let app = webview.app_handle().clone();
    let label = webview.label().to_string();
    let workers = Shared::default();
    let result = webview.with_webview(move |platform| {
        let subscribed = unsafe {
            platform.controller().CoreWebView2().and_then(|core| {
                let events = core
                    .GetDevToolsProtocolEventReceiver(&HSTRING::from("ServiceWorker.workerVersionUpdated"))?;
                let handler = DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        let mut json = PWSTR::null();
                        args.ParameterObjectAsJson(&mut json)?;
                        for id in newly_starting(&workers, &take_pwstr(json)) {
                            stop_if_stuck(app.clone(), label.clone(), workers.clone(), id);
                        }
                    }
                    Ok(())
                }));
                let mut token = Default::default();
                events.add_DevToolsProtocolEventReceived(&handler, &mut token)?;
                call(&core, "ServiceWorker.enable", "{}")
            })
        };
        if let Err(e) = subscribed {
            eprintln!("service workers: cannot watch: {e}");
        }
    });
    if let Err(e) = result {
        eprintln!("service workers: cannot reach the webview: {e}");
    }
}

/// Records one `workerVersionUpdated` event and returns the ids of workers
/// that have just begun to start.
fn newly_starting(workers: &Shared, event: &str) -> Vec<String> {
    let event: serde_json::Value = serde_json::from_str(event).unwrap_or_default();
    let Ok(mut workers) = workers.lock() else {
        return Vec::new();
    };
    let mut new = Vec::new();
    for version in event["versions"].as_array().into_iter().flatten() {
        let Some(id) = version["versionId"].as_str() else {
            continue;
        };
        if version["runningStatus"] != "starting" {
            workers.starting.remove(id);
        } else if workers.starting.insert(id.to_string()) {
            new.push(id.to_string());
        }
    }
    new
}

fn stop_if_stuck(app: tauri::AppHandle, label: String, workers: Shared, id: String) {
    let limit = patience(workers.lock().map_or(0, |w| w.stops));
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        {
            let Ok(mut workers) = workers.lock() else {
                return;
            };
            // Removing it lets the next "starting" event arm a new check.
            if !workers.starting.remove(&id) {
                return;
            }
            workers.stops += 1;
        }
        let Some(webview) = app.get_webview(&label) else {
            return;
        };
        let _ = webview.with_webview(move |platform| {
            let params = serde_json::json!({ "versionId": id }).to_string();
            let stopped = unsafe {
                platform
                    .controller()
                    .CoreWebView2()
                    .and_then(|core| call(&core, "ServiceWorker.stopWorker", &params))
            };
            if let Err(e) = stopped {
                eprintln!("service workers: could not stop a stuck worker: {e}");
            }
        });
    });
}

unsafe fn call(core: &ICoreWebView2, method: &str, params: &str) -> windows_core::Result<()> {
    let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
    core.CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params), &done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_workers_that_stay_in_starting_are_tracked() {
        let starting = Shared::default();
        let event = |id: &str, status: &str| {
            serde_json::json!({ "versions": [{ "versionId": id, "runningStatus": status }] }).to_string()
        };
        assert_eq!(newly_starting(&starting, &event("1", "starting")), ["1"]);
        assert!(newly_starting(&starting, &event("1", "starting")).is_empty(), "one check per start");
        assert_eq!(newly_starting(&starting, &event("2", "starting")), ["2"]);
        assert!(newly_starting(&starting, &event("1", "running")).is_empty());
        assert_eq!(starting.lock().unwrap().starting, HashSet::from(["2".to_string()]));
        assert_eq!(newly_starting(&starting, &event("1", "starting")), ["1"], "a later start is checked again");
        assert!(newly_starting(&starting, "not json").is_empty());
    }

    #[test]
    fn patience_grows_with_every_stop_and_is_capped() {
        assert_eq!(patience(0), Duration::from_secs(2));
        assert_eq!(patience(1), Duration::from_secs(4));
        assert_eq!(patience(99), Duration::from_secs(32));
    }
}
