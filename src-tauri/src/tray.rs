use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Manager};

pub const TRAY_ID: &str = "bzdium-tray";
const MENU_SHOW_ID: &str = "show";
const MENU_QUIT_ID: &str = "quit";

/// Brings the main window (and any link windows hidden with it) back.
pub fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_window(crate::state::UI_WEBVIEW_LABEL) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        crate::webviews::restore_link_windows(app);
    }
}

/// System tray: left-click toggles the window, menu offers Show and Quit.
/// Tauri emits no tray click events on Linux, so there the Show entry is the
/// only way back from "minimize to tray".
pub fn setup_tray(app: &mut App) -> tauri::Result<()> {
    let quit = MenuItem::with_id(app, MENU_QUIT_ID, "Quit bzdium", true, None::<&str>)?;
    let show = MenuItem::with_id(app, MENU_SHOW_ID, "Show bzdium", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon-32.png"))?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("bzdium")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            MENU_SHOW_ID => show_main_window(app),
            MENU_QUIT_ID => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(window) = app.get_window(crate::state::UI_WEBVIEW_LABEL) {
                    // A minimized window still counts as visible.
                    if window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false) {
                        let _ = window.hide();
                        crate::webviews::hide_link_windows(&app);
                    } else {
                        show_main_window(app);
                    }
                }
            }
        })
        .build(app)?;
    Ok(())
}
