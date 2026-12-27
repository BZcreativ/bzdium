use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, State, WebviewUrl, Wry};

use crate::badges;
use crate::state::{emit_snapshot, AppState, Service, SharedState};

/// Sidebar width in logical pixels (window geometry contract, spec section 6).
pub const SIDEBAR_WIDTH: f64 = 72.0;

/// Height of the URL bar strip in logical pixels when visible.
pub const URL_BAR_HEIGHT: f64 = 40.0;

pub const WEBVIEW2_DOWNLOAD_URL: &str =
    "https://developer.microsoft.com/en-us/microsoft-edge/webview2/";

pub fn label_for(service_id: &str) -> String {
    format!("service-{service_id}")
}

// ---------------------------------------------------------------------------
// Last-loaded-URL registry (badge origin gate, round-2 finding N1)
// ---------------------------------------------------------------------------

/// Webview label -> last URL reported by its `on_page_load` hook. Written on
/// the event loop (where the hook runs with the URL in hand), read from
/// `report_title`. This exists because `Webview::url()` is a BLOCKING
/// channel getter — calling it from a sync command on the main thread
/// would self-deadlock — and because the webview LABEL never changes when
/// a page navigates, so the label check alone cannot stop off-origin badge
/// forgery.
static WEBVIEW_URLS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn record_webview_url(label: &str, url: &str) {
    WEBVIEW_URLS
        .lock()
        .map(|mut m| m.insert(label.to_string(), url.to_string()))
        .ok();
}

/// True when the webview's last loaded URL is on the service's home host
/// (www-insensitive). Unknown webview or unparsable URLs fail CLOSED.
pub fn webview_on_home_origin(label: &str, home_url: &str) -> bool {
    let current = match WEBVIEW_URLS.lock() {
        Ok(m) => match m.get(label) {
            Some(u) => u.clone(),
            None => return false,
        },
        Err(_) => return false,
    };
    hosts_match(&current, home_url)
}

fn strip_www(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

/// Page-initiated URLs may only ever reach the user's browser over http(s).
/// Everything else (file:, custom schemes, javascript:, about:) is dropped —
/// web content must not be able to launch protocol handlers. The check is
/// parse-based (not a string prefix) so tricks like uppercase schemes,
/// leading control characters, or an empty host cannot slip past, and any
/// embedded NUL/control byte hard-fails before the string reaches
/// ShellExecuteW/xdg-open.
fn external_open_allowed(url: &str) -> bool {
    if url.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    match tauri::Url::parse(url) {
        Ok(parsed) => {
            matches!(parsed.scheme(), "http" | "https") && !parsed.host_str().unwrap_or("").is_empty()
        }
        Err(_) => false,
    }
}

/// Opens a URL with the shell's default handler (the user's browser for
/// http/https). Direct ShellExecuteW FFI — see Cargo.toml note on why the
/// opener plugin was dropped.
#[cfg(windows)]
fn open_in_default_browser(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // Safety: null parent HWND; wide-string args are valid for the call's
    // lifetime; "open" verb + http(s) URL validated by the caller.
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let wide: Vec<u16> = format!("{url}\0").encode_utf16().collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns >32 on success.
    if result as usize > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW failed with code {}", result as isize))
    }
}

#[cfg(target_os = "linux")]
fn open_in_default_browser(url: &str) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to run xdg-open: {e}"))
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn open_in_default_browser(url: &str) -> Result<(), String> {
    let _ = url;
    Err("external links unsupported on this platform".to_string())
}

/// Shared profile for in-app link windows (`settings.linkTarget == "bzdium"`).
/// wry requires distinct `data_directory`s only when the WebView2 environment
/// *options* differ (see wry's `web_context.rs`); ours are identical for every
/// webview, so a single shared profile is safe, keeps logins across link
/// windows, and cannot grow without bound the way a per-window profile would.
const LINKS_DIR: &str = "links";

/// Upper bound on simultaneously open link windows (round-3 finding 2). A
/// page scripting `window.open(...)` in a loop must not be able to spawn
/// unbounded windows/threads; beyond the cap links fall back to a notice.
const MAX_LINK_WINDOWS: usize = 5;

/// Labels of link windows hidden because the main window went to the tray.
/// Restored (not recreated) when the main window is shown again, so an
/// in-progress read is not lost to a stray click on the close button.
static TRAY_HIDDEN_LINKS: LazyLock<Mutex<Vec<String>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn link_window_count(app: &AppHandle) -> usize {
    app.webviews()
        .iter()
        .filter(|(label, _)| label.starts_with("link-"))
        .count()
}

/// Hides every visible link window and remembers it for `restore_link_windows`.
pub fn hide_link_windows(app: &AppHandle) {
    let mut hidden = match TRAY_HIDDEN_LINKS.lock() {
        Ok(h) => h,
        Err(_) => return,
    };
    hidden.clear();
    for (label, _) in app.webviews() {
        let label = label.to_string();
        if !label.starts_with("link-") {
            continue;
        }
        if let Some(window) = app.get_window(&label) {
            if window.is_visible().unwrap_or(false) {
                let _ = window.hide();
                hidden.push(label);
            }
        }
    }
}

/// Re-shows link windows hidden by `hide_link_windows` (tray restore).
pub fn restore_link_windows(app: &AppHandle) {
    if let Ok(mut hidden) = TRAY_HIDDEN_LINKS.lock() {
        for label in hidden.drain(..) {
            if let Some(window) = app.get_window(&label) {
                let _ = window.show();
            }
        }
    }
}

/// Last URL a service webview reported through `on_page_load`.
fn current_webview_url(label: &str) -> Option<String> {
    WEBVIEW_URLS.lock().ok().and_then(|m| m.get(label).cloned())
}

/// What to do with a page-initiated new window. `allow_in_app` is false for
/// link windows themselves, so a page opened *inside* bzdium always sends its
/// own popups to the real browser rather than nesting more windows.
fn handle_new_window(app: &AppHandle, url: &tauri::Url, allow_in_app: bool) {
    if !external_open_allowed(url.as_str()) {
        return;
    }
    let in_app = allow_in_app
        && app
            .state::<SharedState>()
            .lock()
            .map(|inner| inner.settings.link_target == crate::state::LinkTarget::Bzdium)
            .unwrap_or(false);
    if in_app {
        open_link_window(app, url);
    } else if let Err(e) = open_in_default_browser(url.as_str()) {
        crate::state::emit_notice(app, &format!("Could not open this link in your browser: {e}"));
    }
}

/// Opens `url` in its own bzdium window. The webview is created on a plain
/// thread rather than the message loop: webview creation pumps a nested
/// message loop, and this runs inside wry's `NewWindowRequested` dispatch
/// (see the threading contract in the design spec).
fn open_link_window(app: &AppHandle, url: &tauri::Url) {
    if link_window_count(app) >= MAX_LINK_WINDOWS {
        crate::state::emit_notice(
            app,
            "Too many link windows are open — close one before opening more links in bzdium.",
        );
        return;
    }
    let handle = app.clone();
    let target = url.clone();
    std::thread::spawn(move || {
        let profile = match handle.state::<SharedState>().lock() {
            Ok(inner) => inner.data_dir.join(LINKS_DIR),
            Err(_) => {
                crate::state::emit_notice(
                    &handle,
                    "Could not open this link in bzdium: app state unavailable.",
                );
                return;
            }
        };
        let _ = fs::create_dir_all(&profile);
        let title = target.as_str().to_string();
        let sink = handle.clone();
        let built = tauri::WebviewWindowBuilder::new(
            &handle,
            format!("link-{}", uuid::Uuid::new_v4()),
            WebviewUrl::External(target),
        )
        .title(title)
        .inner_size(1024.0, 768.0)
        .disable_drag_drop_handler()
        .data_directory(profile)
        // Same https-only navigation rule as service webviews: a link window
        // matches no capability, and it must stay that way.
        .on_navigation(|url| url.scheme() == "https")
        .on_new_window(move |url, _features| {
            handle_new_window(&sink, &url, false);
            tauri::webview::NewWindowResponse::Deny
        })
        .build();
        if let Err(e) = built {
            crate::state::emit_notice(&handle, &format!("Could not open this link in bzdium: {e}"));
        }
    });
}

/// Opens the page a service is currently showing in the OS default browser
/// (context menu → "Open in browser"). Falls back to the service's configured
/// URL when its webview has not reported a load yet.
#[tauri::command]
pub fn open_service_external(state: State<'_, SharedState>, id: String) -> Result<(), String> {
    let (configured, label) = {
        let inner = state.lock().map_err(|e| e.to_string())?;
        let service = inner
            .service(&id)
            .ok_or_else(|| format!("unknown service id {id}"))?;
        (service.url.clone(), label_for(&id))
    };
    let url = current_webview_url(&label).unwrap_or(configured);
    if !external_open_allowed(&url) {
        return Err("only http(s) pages can be opened in the browser".to_string());
    }
    open_in_default_browser(&url)
}

/// Opens an explicit https URL in the OS default browser (Settings links to
/// the provider console/docs/website). Same scheme + control-byte guard as
/// page-initiated opens.
#[tauri::command]
pub fn open_url_external(url: String) -> Result<(), String> {
    if !external_open_allowed(&url) {
        return Err("only http(s) pages can be opened in the browser".to_string());
    }
    open_in_default_browser(&url)
}

fn hosts_match(a: &str, b: &str) -> bool {
    match (
        tauri::Url::parse(a.trim()),
        tauri::Url::parse(b.trim()),
    ) {
        (Ok(a), Ok(b)) => match (a.host_str(), b.host_str()) {
            (Some(a), Some(b)) => {
                strip_www(a).eq_ignore_ascii_case(strip_www(b))
            }
            _ => false,
        },
        _ => false,
    }
}

fn webview_error(e: impl std::fmt::Display) -> String {
    format!(
        "failed to create service webview: {e}. If the WebView2 runtime is missing, install it from {WEBVIEW2_DOWNLOAD_URL}"
    )
}

/// Document-start script that stops the webview from reporting itself as an
/// automation client. WebView2 (like any embedded Chromium) exposes
/// `navigator.webdriver === true`, and Google treats that as a bot signal:
/// sessions from it are periodically revoked and sign-in is eventually refused
/// outright ("This browser or app may not be secure"). A normal browser
/// reports `false`, so the property is redefined before any page script can
/// read it. Nothing else about the page changes.
fn automation_script() -> &'static str {
    "Object.defineProperty(navigator, 'webdriver', {get: () => false, configurable: true});"
}

/// Windows browser args for a service webview. wry REPLACES its default args
/// when `additional_browser_args` is set (wry webview2/mod.rs), so its
/// defaults are repeated here; `AutomationControlled` joins them because the
/// engine-level `navigator.webdriver` signal has the same sign-in cost as the
/// script above — one is belt, the other braces.
fn windows_browser_args(ignore_tls_errors: bool) -> String {
    let mut args = String::from(
        "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
         --disable-blink-features=AutomationControlled",
    );
    if ignore_tls_errors {
        args.push_str(" --ignore-certificate-errors");
    }
    args
}

/// (Re)creates the webview for a service. No-op if it already exists.
/// The webview is created at the correct bounds and then hidden unless
/// `visible` is requested.
pub fn create_service_webview(
    app: &AppHandle,
    service: &Service,
    data_dir: &Path,
    visible: bool,
) -> Result<(), String> {
    let label = label_for(&service.id);
    if app.get_webview(&label).is_some() {
        if visible {
            return show_only(app, Some(&service.id));
        }
        return Ok(());
    }
    let window = app
        .get_window(crate::state::UI_WEBVIEW_LABEL)
        .ok_or("main window not found")?;
    let url: tauri::Url = service
        .url
        .parse()
        .map_err(|e| format!("invalid service URL {}: {e}", service.url))?;
    let session_dir = data_dir
        .join(crate::storage::SESSIONS_DIR)
        .join(&service.id);
    fs::create_dir_all(&session_dir).map_err(|e| format!("cannot create session dir: {e}"))?;

    let (position, size) = service_bounds(app, &window)?;
    // `on_new_window` runs inside a wry callback, so it has no command return
    // value to carry an error back to the UI. Clone the handle to report a
    // failed hand-off as a toast — release builds have no console, where an
    // `eprintln!` would be invisible.
    let notice_sink = app.clone();
    // Prime the URL registry with the service URL BEFORE the webview exists:
    // the injected badge script reports the title as soon as the page loads,
    // and `on_page_load` (the only other writer) may not have fired yet —
    // the origin gate would silently drop that first report (badge race).
    record_webview_url(&label, url.as_str());
    // Same priming for the per-app font config: the page bundle generated below
    // is a snapshot of the config at creation time, and `on_page_load` runs
    // lock-free (it re-applies from this registry, never from the app state).
    crate::fonts::remember(&service.id, &service.font, &service.url);
    let builder = tauri::webview::WebviewBuilder::<Wry>::new(label, WebviewUrl::External(url))
        .data_directory(session_dir)
        // Tauri's own drop handler replaces WebView2's, so with it enabled no
        // page on Windows can receive a dropped file (chat attachments).
        .disable_drag_drop_handler()
        .initialization_script(automation_script())
        .initialization_script(badges::init_script(&service.id))
        .initialization_script(crate::watchdog::probe_script(&service.id))
        // Per-app typography: one bundle that carries the stylesheet, the
        // right-click font menu and the font-size shortcuts. Document-start is
        // the only place that can style the page before its first paint, and
        // WebView2 re-runs it on every navigation, so a reload keeps the font.
        .initialization_script(crate::fonts::init_script(&service.id, &service.font, &service.url))
        // Remote content may only ever navigate its own webview over https.
        // bzdium's URL policy is https-only everywhere; without this check a
        // page could walk its webview to another scheme and, if an engine
        // ever landed it on a local origin, inherit the UI's capabilities.
        .on_navigation(|url| url.scheme() == "https")
        .on_page_load(|webview, payload| {
            // Drives the URL bar and feeds the badge origin gate.
            // Deliberately lock-free: label + url only.
            let owner = webview.app_handle().clone();
            let label = webview.label().to_string();
            record_webview_url(&label, payload.url().as_str());
            if let Some(id) = label.strip_prefix("service-") {
                crate::state::emit_url_changed(&owner, id, payload.url().as_str());
                // The init script carries the font config as it was when this
                // webview was created; the user may have changed it since (and
                // the page can reload itself at any time). Re-apply from the
                // lock-free registry so every navigation lands on the current
                // typography instead of the stale snapshot.
                if let Some((cfg, home)) = crate::fonts::cached(id) {
                    crate::fonts::apply_live(&owner, id, &cfg, &home);
                }
            }
        })
        .on_new_window(move |url, _features| {
            // External links (target=_blank / window.open): http(s) goes to
            // the default browser, or to a bzdium window when the user chose
            // that in Settings; every other scheme is dropped and the page
            // itself can never create an in-app popup.
            handle_new_window(&notice_sink, &url, true);
            tauri::webview::NewWindowResponse::Deny
        })
        .focused(visible);

    // Windows equivalent of Linux's TlsErrorsPolicy::Ignore (linux_layout.rs).
    // Every service now passes args (AutomationControlled, see
    // `windows_browser_args`), so wry's defaults must be repeated for all of
    // them. Scope is safe: WebView2 runs one browser process per data
    // directory, every service already gets its own session dir, and link
    // windows share a different profile — TLS is only relaxed for services
    // that explicitly opted in.
    #[cfg(windows)]
    let builder = builder.additional_browser_args(&windows_browser_args(service.ignore_tls_errors));
    let webview = window
        .add_child(builder, position, size)
        .map_err(webview_error)?;

    #[cfg(windows)]
    crate::service_workers::watch(&webview);

    #[cfg(target_os = "linux")]
    {
        crate::linux_layout::attach_service(&window, &webview, position, service.ignore_tls_errors)?;
    }

    if visible {
        let _ = webview.set_focus();
    } else {
        let _ = webview.hide();
    }
    Ok(())
}

/// Top offset of the service webview area: below the URL bar when the
/// setting is on, flush otherwise. Brief state read — safe on any thread.
fn content_top_offset(app: &AppHandle) -> f64 {
    let state: tauri::State<'_, SharedState> = app.state();
    state
        .lock()
        .map(|inner| if inner.settings.show_url_bar { URL_BAR_HEIGHT } else { 0.0 })
        .unwrap_or(0.0)
}

/// Position and size (logical px) a service webview should occupy:
/// right of the sidebar and, when the URL bar is visible, below it.
fn service_bounds(app: &AppHandle, window: &tauri::Window) -> Result<(LogicalPosition<f64>, LogicalSize<f64>), String> {
    let (width, height) = content_size_logical(window)?;
    let offset_y = content_top_offset(app);
    Ok((
        LogicalPosition::new(SIDEBAR_WIDTH, offset_y),
        LogicalSize::new(
            (width - SIDEBAR_WIDTH).max(1.0),
            (height - offset_y).max(1.0),
        ),
    ))
}

fn content_size_logical(window: &tauri::Window) -> Result<(f64, f64), String> {
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    Ok((
        size.width as f64 / scale,
        size.height as f64 / scale,
    ))
}

/// Closes a service webview if it exists.
pub fn close_webview(app: &AppHandle, service_id: &str) -> Result<(), String> {
    if let Some(webview) = app.get_webview(&label_for(service_id)) {
        webview.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// True while the UI shows a dialog or menu (see `set_overlay_mode`). Service
/// webviews sit above the UI, so nothing may be shown until it closes — not
/// even by a background reload.
static OVERLAY_OPEN: AtomicBool = AtomicBool::new(false);

/// Shows the webview of `active_id` (if any) and hides all other service
/// webviews. Bounds of the shown webview are resynced.
pub fn show_only(app: &AppHandle, active_id: Option<&str>) -> Result<(), String> {
    let active_id = active_id.filter(|_| !OVERLAY_OPEN.load(Ordering::SeqCst));
    let window = app
        .get_window(crate::state::UI_WEBVIEW_LABEL)
        .ok_or("main window not found")?;
    let (position, size) = service_bounds(app, &window)?;
    for webview in window.webviews() {
        let label = webview.label().to_string();
        if !label.starts_with("service-") {
            continue;
        }
        let is_active = active_id == Some(&label["service-".len()..]);
        if is_active {
            // Linux: geometry is owned by linux_layout (allocating children in
            // the GtkFixed keeps the toplevel minimum at 480x400; wry's
            // set_size would pin it at the current size again).
            #[cfg(not(target_os = "linux"))]
            {
                webview.set_position(position).map_err(|e| e.to_string())?;
                webview.set_size(size).map_err(|e| e.to_string())?;
            }
            webview.show().map_err(|e| e.to_string())?;
            let _ = webview.set_focus();
        } else {
            webview.hide().map_err(|e| e.to_string())?;
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Geometry on Linux is derived from the container allocation; only
        // the top offset (URL bar) is state. `size` is for the Windows path.
        let _ = size;
        crate::linux_layout::sync_all_bounds(&window, position.y, active_id)?;
    }
    Ok(())
}

/// Re-applies the geometry contract to every open service webview
/// (called on window resize and after URL-bar toggles).
pub fn sync_bounds(app: &AppHandle) {
    let Some(window) = app.get_window(crate::state::UI_WEBVIEW_LABEL) else {
        return;
    };
    let Ok((position, size)) = service_bounds(app, &window) else {
        return;
    };
    // Linux: same as show_only — linux_layout owns geometry on GTK.
    #[cfg(not(target_os = "linux"))]
    for webview in window.webviews() {
        if !webview.label().starts_with("service-") {
            continue;
        }
        let _ = webview.set_position(position);
        let _ = webview.set_size(size);
    }
    #[cfg(target_os = "linux")]
    {
        let active_id = {
            let state: tauri::State<'_, SharedState> = app.state();
            state.lock().ok().and_then(|i| i.active_service_id.clone())
        };
        // Top offset only — see show_only.
        let _ = size;
        let _ = crate::linux_layout::sync_all_bounds(&window, position.y, active_id.as_deref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_numbers_follow_sidebar_order_and_skip_disabled_services() {
        let service = |id: &str, order: u32, enabled: bool| -> crate::state::Service {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "url": "https://example.com/", "icon": "X",
                "enabled": enabled, "order": order
            }))
            .unwrap()
        };
        let services = [service("c", 2, true), service("off", 1, false), service("a", 0, true)];
        assert_eq!(service_at(&services, 1).as_deref(), Some("a"));
        assert_eq!(service_at(&services, 2).as_deref(), Some("c"));
        assert_eq!(service_at(&services, 3), None);
        assert_eq!(service_at(&services, 0), None);
    }

    #[test]
    fn windows_args_keep_wry_defaults_and_add_automation_disable() {
        let args = windows_browser_args(false);
        // wry's defaults (wry 0.57 webview2/mod.rs) must survive the merge —
        // it replaces its own defaults when any args are passed.
        assert!(args.contains("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection"));
        assert!(args.contains("--disable-blink-features=AutomationControlled"));
        assert!(!args.contains("--ignore-certificate-errors"));
        // flags must stay space-separated after the string continuation
        assert!(!args.contains("Protection--disable-blink"));
        assert!(args.contains("Protection --disable-blink"));
    }

    #[test]
    fn windows_args_relax_tls_only_when_opted_in() {
        let args = windows_browser_args(true);
        assert!(args.contains("--ignore-certificate-errors"));
        assert!(args.contains("--disable-blink-features=AutomationControlled"));
    }

    #[test]
    fn automation_script_shadows_webdriver_before_page_scripts() {
        let s = automation_script();
        assert!(s.starts_with("Object.defineProperty(navigator, 'webdriver'"));
        assert!(s.contains("() => false"));
    }

    #[test]
    fn host_matching_rules() {
        assert!(hosts_match("https://web.whatsapp.com/", "https://web.whatsapp.com"));
        assert!(hosts_match("https://www.instagram.com/x", "https://instagram.com"));
        assert!(hosts_match(
            "https://web.telegram.org/k/",
            "https://web.telegram.org/"
        ));
        // off-origin navigation is rejected (round-2 N1 core case)
        assert!(!hosts_match("https://evil.example/", "https://web.whatsapp.com/"));
        // lookalike suffixes must not pass
        assert!(!hosts_match("https://web.whatsapp.com.evil.example/", "https://web.whatsapp.com/"));
        assert!(!hosts_match("not a url", "https://web.whatsapp.com/"));
        assert!(!hosts_match("https://web.whatsapp.com/", "not a url"));
    }

    #[test]
    fn external_open_scheme_guard() {
        assert!(external_open_allowed("https://github.com/BZcreativ/bzdium"));
        assert!(external_open_allowed("http://example.com/x"));
        // never hand page-supplied non-http schemes to the OS
        assert!(!external_open_allowed("file:///C:/Windows/system32/evil.exe"));
        assert!(!external_open_allowed("ms-settings:privacy"));
        assert!(!external_open_allowed("javascript:alert(1)"));
        assert!(!external_open_allowed("about:blank"));
        assert!(!external_open_allowed(""));
        // parse-level hardening: control bytes / NUL / hostless http URLs
        // must not reach the OS handler; an uppercase-but-http(s) URL is
        // still an http(s) URL and stays allowed
        assert!(!external_open_allowed("https://example.com/\u{0}calc"));
        assert!(!external_open_allowed("java\tscript:alert(1)"));
        assert!(external_open_allowed("HTTPS://EXAMPLE.COM/x"));
        assert!(!external_open_allowed("http://?query-without-host"));
        assert!(!external_open_allowed("https://"));
    }

    #[test]
    fn origin_gate_fails_closed_for_unknown_webviews() {
        assert!(!webview_on_home_origin("service-unknown", "https://web.whatsapp.com/"));
    }

    #[test]
    fn origin_gate_tracks_recorded_urls() {
        record_webview_url("service-test-a", "https://web.whatsapp.com/");
        assert!(webview_on_home_origin("service-test-a", "https://web.whatsapp.com/"));
        assert!(webview_on_home_origin("service-test-a", "https://www.web.whatsapp.com/"));
        // navigation away from the service host stops badge reporting
        record_webview_url("service-test-a", "https://accounts.google.com/");
        assert!(webview_on_home_origin("service-test-a", "https://accounts.google.com/"));
        assert!(!webview_on_home_origin("service-test-a", "https://web.whatsapp.com/"));
    }
}

/// Activates a service: wakes it if hibernated, shows its webview, hides
/// the others, resets its hibernation timer. Manages the state lock itself
/// and NEVER holds it across webview operations — webview creation runs on
/// the event loop with a nested message pump, and a sync command processed
/// inside that pump while the lock is held would deadlock the whole app.
/// The native Grok assistant has no webview: activating it hides every
/// service webview so the UI webview's chat surface shows through.
pub fn activate(app: &AppHandle, state: &SharedState, id: &str) -> Result<(), String> {
    let (service, data_dir) = {
        let mut inner = state.lock().map_err(|e| e.to_string())?;
        let service = inner
            .service(id)
            .cloned()
            .ok_or_else(|| format!("unknown service id {id}"))?;
        if !service.enabled {
            return Err(format!("{} is disabled — enable it in Edit", service.name));
        }
        let data_dir = inner.data_dir.clone();
        inner.touch(id);
        if service.hibernated {
            if let Some(s) = inner.service_mut(id) {
                s.hibernated = false;
            }
            inner.save_services()?;
        }
        inner.active_service_id = Some(id.to_string());
        (service, data_dir)
    };
    if service.kind == crate::state::ServiceKind::GrokApi {
        return show_only(app, None);
    }
    create_service_webview(app, &service, &data_dir, true)?;
    show_only(app, Some(id))
}

#[tauri::command]
pub async fn set_active_service(
    app: AppHandle,
    state: State<'_, SharedState>,
    id: Option<String>,
) -> Result<AppState, String> {
    match id {
        Some(id) => {
            // State may be persisted by activate before its webview op
            // fails — emit the fresh state either way so the UI matches
            // disk, then surface the error as a toast (N10 pattern).
            if let Err(e) = activate(&app, &state, &id) {
                eprintln!("set_active_service: activation failed: {e}");
                if let Ok(inner) = state.lock() {
                    let snapshot = inner.snapshot();
                    drop(inner);
                    emit_snapshot(&app, &snapshot);
                }
                return Err(e);
            }
            let snapshot = state.lock().map_err(|e| e.to_string())?.snapshot();
            emit_snapshot(&app, &snapshot);
            Ok(snapshot)
        }
        None => {
            let snapshot = {
                let mut inner = state.lock().map_err(|e| e.to_string())?;
                inner.active_service_id = None;
                inner.snapshot()
            };
            if let Err(e) = show_only(&app, None) {
                eprintln!("set_active_service: hide-all failed: {e}");
                emit_snapshot(&app, &snapshot);
                return Err(e);
            }
            emit_snapshot(&app, &snapshot);
            Ok(snapshot)
        }
    }
}

/// How long to wait between closing a webview and recreating it on reload.
/// WebView2 shares one browser process per data directory and keeps it alive for
/// a moment after the last controller closes. Recreating the webview inside that
/// window reuses the OLD browser process — and therefore the old (possibly
/// wedged) network stack. Measured on WebView2 155: hibernate + ~1.5 s + wake
/// yields a new browser process (new DevTools port, new PID); back-to-back
/// close + create does not (same browser PID, same port, new renderers only).
const RELOAD_SETTLE_MS: u64 = 1500;

/// Reloads a service page. This is a **hard** reload: the webview is closed and
/// recreated, so the page gets a fresh WebView2 browser process and profile
/// network stack.
///
/// Why not `location.reload()`: when a service webview's network stack wedges,
/// the page keeps rendering its last frame but every request hangs forever. The
/// page then sits in its own "offline" state — observed with Gmail, which shows
/// "Not connected.", dims the message list, stops filling in sender/subject and
/// never opens a message, while the console fills with
/// "Exceeded max retries while waiting for Gbar to load." A soft reload does not
/// recover from this because the reload's own document request hangs too; only a
/// new browser process clears it (verified: hibernate + wake recovers, reload
/// does not). Consequence: the page comes back at the service's configured URL
/// rather than the current deep link — same as hibernation wake.
#[tauri::command]
pub async fn reload_service(
    app: AppHandle,
    state: State<'_, SharedState>,
    id: String,
) -> Result<AppState, String> {
    // Surface UNKNOWN_SERVICE_ID through the injected state like every other
    // command, then delegate to the shared hard-reload path.
    {
        let inner = state.lock().map_err(|e| e.to_string())?;
        let service = inner
            .service(&id)
            .ok_or_else(|| format!("unknown service id {id}"))?;
        if service.kind == crate::state::ServiceKind::GrokApi {
            return Err(format!("{} is the native assistant — there is no page to reload", service.name));
        }
        if !service.enabled {
            return Err(format!("{} is disabled — enable it in Edit", service.name));
        }
    }
    schedule_hard_reload(&app, &id)
}

/// Removes a service's stored browser state (cookies, localStorage, IndexedDB,
/// cache and service workers) and reopens the page at its configured URL.
///
/// This is the recovery path for state that lives in the profile rather than
/// in the page: a replayed one-time sign-in token, a service worker serving an
/// obsolete bundle, or a site that has decided the stored session is invalid.
/// A hard reload cannot fix those because it keeps the same profile.
#[tauri::command]
pub async fn clear_service_data(
    app: AppHandle,
    state: State<'_, SharedState>,
    id: String,
) -> Result<AppState, String> {
    let (service, data_dir) = {
        let inner = state.lock().map_err(|e| e.to_string())?;
        let service = inner
            .service(&id)
            .cloned()
            .ok_or_else(|| format!("unknown service id {id}"))?;
        if service.kind == crate::state::ServiceKind::GrokApi {
            return Err(format!(
                "{} is the native assistant — it stores no web data",
                service.name
            ));
        }
        (service, inner.data_dir.clone())
    };
    // Close first: WebView2 keeps file handles on the profile while a
    // controller exists, so deleting under a live webview would race it.
    if let Err(e) = close_webview(&app, &id) {
        eprintln!("clear_service_data: closing {id} failed: {e}");
    }
    let profile = data_dir.join(crate::storage::SESSIONS_DIR).join(&id);
    tauri::async_runtime::spawn_blocking(move || remove_profile_dir(&profile))
        .await
        .map_err(|e| e.to_string())??;
    // Recreate after the old browser process has exited (RELOAD_SETTLE_MS).
    let snapshot = schedule_hard_reload(&app, &id)?;
    crate::state::emit_notice(
        &app,
        &format!("Cleared stored data for {}.", service.name),
    );
    Ok(snapshot)
}

/// Deletes a WebView2 profile directory. WebView2 releases its handles a
/// moment after the controller closes, so a briefly busy directory is retried
/// instead of reported as a failure. A directory that is already gone counts
/// as success — the caller's goal is "no stored data left".
fn remove_profile_dir(dir: &std::path::Path) -> Result<(), String> {
    let mut last: Option<std::io::Error> = None;
    for attempt in 0..12 {
        match fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last = Some(e);
                if attempt < 11 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            }
        }
    }
    Err(format!(
        "could not delete {}: {}",
        dir.display(),
        last.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Deletes the profile of a service that no longer exists. The browser process
/// usually still holds its files right after the webview closed, so a busy
/// folder is retried off-thread; the user is told if login data stays behind.
pub fn discard_profile(app: &AppHandle, dir: std::path::PathBuf) {
    if fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        if let Err(e) = remove_profile_dir(&dir) {
            crate::state::emit_notice(&app, &format!("Saved session data was not fully deleted: {e}"));
        }
    });
}

/// Shared hard-reload path: the Reload command, the page watchdog
/// (`watchdog.rs`), and any future recovery flow all go through here, so
/// there is exactly one teardown/rebuild sequence to reason about.
pub fn schedule_hard_reload(app: &AppHandle, id: &str) -> Result<AppState, String> {
    let state: tauri::State<'_, SharedState> = app.state();
    let snapshot = {
        let mut inner = state.lock().map_err(|e| e.to_string())?;
        let service = inner
            .service_mut(id)
            .ok_or_else(|| format!("unknown service id {id}"))?;
        if std::mem::take(&mut service.hibernated) {
            inner.save_services()?;
        }
        inner.touch(id);
        inner.snapshot()
    };
    // Webview ops must not run under the state lock (webview creation pumps a
    // nested message loop — see the locking contract above). Closing is tolerant
    // of a missing webview, so a service that failed to create is still reloadable.
    if let Err(e) = close_webview(app, id) {
        eprintln!("reload: closing {id} failed: {e}");
    }
    // Recreate off the command path (creation pumps a nested message loop) and
    // only after the old browser process has had time to exit — see RELOAD_SETTLE_MS.
    let handle = app.clone();
    let id = id.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(RELOAD_SETTLE_MS));
        // The user keeps working during the pause: they may have switched to,
        // removed, disabled or hibernated a service. Act on the state as it is
        // now, never on what it was when the reload was requested.
        let state: tauri::State<'_, SharedState> = handle.state();
        let current = state.lock().ok().and_then(|inner| {
            let service = inner.service(&id).filter(|s| s.enabled && !s.hibernated)?.clone();
            Some((service, inner.data_dir.clone()))
        });
        let Some((service, data_dir)) = current else {
            return;
        };
        // Created hidden; show_only below reveals it if it is the active one.
        if let Err(e) = create_service_webview(&handle, &service, &data_dir, false) {
            crate::state::emit_notice(&handle, &format!("Could not reload the page: {e}"));
            return;
        }
        let Ok(snapshot) = state.lock().map(|inner| inner.snapshot()) else {
            return;
        };
        // Re-apply the geometry/visibility contract: only the active service shows.
        if let Err(e) = show_only(&handle, snapshot.active_service_id.as_deref()) {
            eprintln!("reload: show_only after reload failed: {e}");
        }
        emit_snapshot(&handle, &snapshot);
    });
    emit_snapshot(&app, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub async fn navigate(
    app: AppHandle,
    state: State<'_, SharedState>,
    id: String,
    action: String,
) -> Result<AppState, String> {
    let (service, data_dir, is_active, snapshot) = {
        let mut inner = state.lock().map_err(|e| e.to_string())?;
        let service = inner
            .service(&id)
            .cloned()
            .ok_or_else(|| format!("unknown service id {id}"))?;
        if !service.enabled {
            return Err(format!("{} is disabled — enable it in Edit", service.name));
        }
        if service.kind == crate::state::ServiceKind::GrokApi {
            return Err(format!("{} is the native assistant — it has no web page to navigate", service.name));
        }
        let data_dir = inner.data_dir.clone();
        if service.hibernated {
            if let Some(s) = inner.service_mut(&id) {
                s.hibernated = false;
            }
            inner.save_services()?;
        }
        inner.touch(&id);
        let is_active = inner.active_service_id.as_deref() == Some(id.as_str());
        let snapshot = inner.snapshot();
        (service, data_dir, is_active, snapshot)
    };
    if app.get_webview(&label_for(&id)).is_none() {
        // Create hidden unless this service is the active one: two visible
        // service webviews at once would paint over each other while the
        // sidebar still points at the other service.
        create_service_webview(&app, &service, &data_dir, is_active)?;
        if is_active {
            show_only(&app, Some(&id))?;
        }
    }
    if let Some(webview) = app.get_webview(&label_for(&id)) {
        match action.as_str() {
            "back" => webview.eval("history.back()").map_err(|e| e.to_string())?,
            "forward" => webview.eval("history.forward()").map_err(|e| e.to_string())?,
            "home" => {
                let url = service.url.parse().map_err(|e| format!("{e}"))?;
                webview.navigate(url).map_err(|e| e.to_string())?;
            }
            other => return Err(format!("unknown navigate action {other:?}")),
        }
    }
    emit_snapshot(&app, &snapshot);
    Ok(snapshot)
}

/// Developer mode: opens DevTools on a webview — `Some(service id)` for that
/// service's page, `None` for the UI webview itself. Async per the locking
/// contract (webview op); requires the tauri `devtools` feature, which also
/// enables it in release builds.
#[tauri::command]
pub async fn open_devtools(
    app: AppHandle,
    state: State<'_, SharedState>,
    id: Option<String>,
) -> Result<(), String> {
    let dev_mode = state
        .lock()
        .map_err(|e| e.to_string())?
        .settings
        .dev_mode;
    if !dev_mode {
        return Err("developer mode is disabled".to_string());
    }
    let label = match id {
        Some(id) => label_for(&id),
        None => crate::state::UI_WEBVIEW_LABEL.to_string(),
    };
    let webview = app
        .get_webview(&label)
        .ok_or_else(|| format!("webview {label} not found"))?;
    webview.open_devtools();
    Ok(())
}

/// Navigates a service webview to an explicit https URL (URL bar "Go").
#[tauri::command]
pub async fn navigate_url(
    app: AppHandle,
    state: State<'_, SharedState>,
    id: String,
    url: String,
) -> Result<(), String> {
    let url = crate::services::validate_https_url(&url)?;
    let (service, data_dir, is_active, snapshot) = {
        let mut inner = state.lock().map_err(|e| e.to_string())?;
        let service = inner
            .service(&id)
            .cloned()
            .ok_or_else(|| format!("unknown service id {id}"))?;
        if service.kind == crate::state::ServiceKind::GrokApi {
            return Err(format!("{} is the native assistant — use the chat box to talk to it", service.name));
        }
        if !service.enabled {
            return Err(format!("{} is disabled — enable it in Edit", service.name));
        }
        let data_dir = inner.data_dir.clone();
        if service.hibernated {
            if let Some(s) = inner.service_mut(&id) {
                s.hibernated = false;
            }
            inner.save_services()?;
        }
        inner.touch(&id);
        let is_active = inner.active_service_id.as_deref() == Some(id.as_str());
        (service, data_dir, is_active, inner.snapshot())
    };
    if app.get_webview(&label_for(&id)).is_none() {
        create_service_webview(&app, &service, &data_dir, is_active)?;
        if is_active {
            show_only(&app, Some(&id))?;
        }
    }
    if let Some(webview) = app.get_webview(&label_for(&id)) {
        let parsed = url.parse().map_err(|e| format!("invalid URL: {e}"))?;
        webview.navigate(parsed).map_err(|e| e.to_string())?;
    }
    emit_snapshot(&app, &snapshot);
    Ok(())
}

/// UI overlays (modals, context menu) live in the UI webview, which sits
/// below service webviews in z-order — an open dialog over the content area
/// would be occluded by the active service webview. While an overlay is
/// open the UI asks us to hide all service webviews; on close we restore
/// the active one. Pure view operation: no state change, no event.
#[tauri::command]
pub fn set_overlay_mode(
    app: AppHandle,
    state: State<'_, SharedState>,
    open: bool,
) -> Result<(), String> {
    let active = {
        let inner = state.lock().map_err(|e| e.to_string())?;
        inner.active_service_id.clone()
    };
    OVERLAY_OPEN.store(open, Ordering::SeqCst);
    show_only(&app, active.as_deref())?;
    // A dialog opened from inside a page (Font settings…) would otherwise
    // leave the keyboard in the page that was just hidden.
    if open {
        if let Some(ui) = app.get_webview(crate::state::UI_WEBVIEW_LABEL) {
            let _ = ui.set_focus();
        }
    }
    Ok(())
}

/// Id of the service Ctrl+`number` leads to: disabled services are skipped, so
/// the numbers match what can actually be opened.
fn service_at(services: &[crate::state::Service], number: usize) -> Option<String> {
    let mut enabled: Vec<_> = services.iter().filter(|s| s.enabled).collect();
    enabled.sort_by_key(|s| s.order);
    enabled.get(number.checked_sub(1)?).map(|s| s.id.clone())
}

/// Ctrl+1..9: opens the service at that sidebar position and moves keyboard
/// focus into it, so the user can type or switch again without the mouse.
/// A position with no service does nothing.
#[tauri::command]
pub async fn switch_service(app: AppHandle, state: State<'_, SharedState>, number: usize) -> Result<(), String> {
    let target = {
        let inner = state.lock().map_err(|e| e.to_string())?;
        service_at(&inner.services, number)
    };
    let Some(id) = target else {
        return Ok(());
    };
    set_active_service(app.clone(), state, Some(id.clone())).await?;
    // The native assistant has no webview of its own: its chat is in the UI.
    let webview = app
        .get_webview(&label_for(&id))
        .or_else(|| app.get_webview(crate::state::UI_WEBVIEW_LABEL));
    if let Some(webview) = webview {
        webview.set_focus().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn hibernate_service(
    app: AppHandle,
    state: State<'_, SharedState>,
    id: String,
) -> Result<AppState, String> {
    let snapshot = {
        let mut inner = state.lock().map_err(|e| e.to_string())?;
        if inner.service(&id).is_none() {
            return Err(format!("unknown service id {id}"));
        }
        let is_grok_api = inner
            .service(&id)
            .map(|s| s.kind == crate::state::ServiceKind::GrokApi)
            .unwrap_or(false);
        if is_grok_api {
            return Err("The native assistant holds no page in memory — hibernation does not apply".to_string());
        }
        if let Some(s) = inner.service_mut(&id) {
            s.hibernated = true;
            // The unread count is deliberately KEPT, matching the idle
            // hibernation scanner: the badge is the "you have mail waiting"
            // signal that justifies waking the service, and a manual
            // hibernate must not erase it.
        }
        inner.last_active.remove(&id);
        inner.save_services()?;
        inner.snapshot()
    };
    if let Err(e) = close_webview(&app, &id) {
        eprintln!("hibernate_service: webview close failed: {e}");
        emit_snapshot(&app, &snapshot);
        return Err(e);
    }
    emit_snapshot(&app, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub async fn wake_service(
    app: AppHandle,
    state: State<'_, SharedState>,
    id: String,
) -> Result<AppState, String> {
    let (service, data_dir, is_active, snapshot) = {
        let mut inner = state.lock().map_err(|e| e.to_string())?;
        let service = inner
            .service(&id)
            .cloned()
            .ok_or_else(|| format!("unknown service id {id}"))?;
        if !service.enabled {
            return Err(format!("{} is disabled — enable it in Edit", service.name));
        }
        let data_dir = inner.data_dir.clone();
        inner.touch(&id);
        if let Some(s) = inner.service_mut(&id) {
            s.hibernated = false;
        }
        inner.save_services()?;
        let is_active = inner.active_service_id.as_deref() == Some(id.as_str());
        let snapshot = inner.snapshot();
        (service, data_dir, is_active, snapshot)
    };
    // The assistant has no webview; "waking" it just activates the chat.
    if service.kind == crate::state::ServiceKind::GrokApi {
        activate(&app, &state, &id)?;
        let snapshot = state.lock().map_err(|e| e.to_string())?.snapshot();
        emit_snapshot(&app, &snapshot);
        return Ok(snapshot);
    }
    if let Err(e) = create_service_webview(&app, &service, &data_dir, is_active) {
        eprintln!("wake_service: webview create failed: {e}");
        emit_snapshot(&app, &snapshot);
        return Err(e);
    }
    if is_active {
        if let Err(e) = show_only(&app, Some(&id)) {
            eprintln!("wake_service: show failed: {e}");
            emit_snapshot(&app, &snapshot);
            return Err(e);
        }
    }
    emit_snapshot(&app, &snapshot);
    Ok(snapshot)
}

#[cfg(test)]
mod clear_data_tests {
    use super::remove_profile_dir;

    #[test]
    fn removes_an_existing_profile_dir() {
        let base = std::env::temp_dir().join(format!("bzdium-clear-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(base.join("EBWebView").join("Default")).unwrap();
        std::fs::write(base.join("EBWebView").join("Default").join("Cookies"), b"x").unwrap();
        assert!(remove_profile_dir(&base).is_ok());
        assert!(!base.exists());
    }

    #[test]
    fn missing_directory_is_success() {
        let base = std::env::temp_dir().join(format!("bzdium-missing-{}", uuid::Uuid::new_v4()));
        assert!(remove_profile_dir(&base).is_ok());
    }
}
