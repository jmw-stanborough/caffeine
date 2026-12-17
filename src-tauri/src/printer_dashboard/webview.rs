use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tauri::webview::WebviewBuilder;
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, Rect, WebviewUrl};
use tokio::sync::Mutex;

const CHILD_WEBVIEW_LABEL: &str = "printer-webui";
const MAIN_WINDOW_LABEL: &str = "main";
const WEBVIEW_CLOSE_SETTLE_DELAY: Duration = Duration::from_millis(60);
const MIN_INITIAL_WEBVIEW_DIMENSION: f64 = 100.0;
const MIN_RESIZED_WEBVIEW_DIMENSION: f64 = 50.0;

static WEBVIEW_LOCK: Mutex<()> = Mutex::const_new(());
static WEBVIEW_GENERATION: AtomicU64 = AtomicU64::new(0);

fn normalize_printer_url(raw: &str) -> Result<url::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL cannot be empty".to_string());
    }

    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };

    url::Url::parse(&with_scheme).map_err(|e| format!("Invalid URL '{with_scheme}': {e}"))
}

fn resolve_main_window_additional_browser_args(
    windows: &[tauri::utils::config::WindowConfig],
) -> Option<String> {
    windows
        .iter()
        .find(|w| w.label == MAIN_WINDOW_LABEL)
        .or_else(|| windows.first())
        .and_then(|w| w.additional_browser_args.clone())
}

fn main_window_additional_browser_args(app: &AppHandle) -> Option<String> {
    resolve_main_window_additional_browser_args(&app.config().app.windows)
}

#[cfg(target_os = "windows")]
mod win32_cleanup {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, GetWindow, GW_CHILD, GW_HWNDNEXT,
    };

    pub fn snapshot_direct_children(window: &tauri::Window) -> Vec<isize> {
        let Ok(parent) = window.hwnd() else {
            return Vec::new();
        };
        list_direct_children(HWND(parent.0))
    }

    pub fn destroy_leaked_children(
        app: &tauri::AppHandle,
        window: &tauri::Window,
        before: &[isize],
    ) {
        let Ok(parent) = window.hwnd() else {
            return;
        };
        let leaked: Vec<isize> = list_direct_children(HWND(parent.0))
            .into_iter()
            .filter(|hwnd| !before.contains(hwnd))
            .collect();
        if leaked.is_empty() {
            return;
        }
        // DestroyWindow must run on the UI thread that created wry's orphaned container HWND.
        if let Err(err) = app.run_on_main_thread(move || {
            for raw in leaked {
                let hwnd = HWND(raw as *mut c_void);
                if let Err(err) = unsafe { DestroyWindow(hwnd) } {
                    eprintln!("Failed to destroy leaked child webview container HWND: {err}");
                }
            }
        }) {
            eprintln!("Failed to schedule leaked child webview cleanup: {err}");
        }
    }

    fn list_direct_children(parent: HWND) -> Vec<isize> {
        let mut children = Vec::new();
        let mut current = unsafe { GetWindow(parent, GW_CHILD) }.ok();
        while let Some(hwnd) = current {
            if hwnd.0.is_null() {
                break;
            }
            children.push(hwnd.0 as isize);
            current = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
        }
        children
    }
}

fn restore_main_window_focus(app: &AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_window(MAIN_WINDOW_LABEL) {
        window
            .set_focus()
            .map_err(|e| format!("Failed to focus main window: {e}"))?;
    }
    if let Some(webview) = app.get_webview(MAIN_WINDOW_LABEL) {
        webview
            .set_focus()
            .map_err(|e| format!("Failed to focus main webview: {e}"))?;
    }
    Ok(())
}

async fn teardown_child_webview(app: &AppHandle, restore_main_focus: bool) -> Result<(), String> {
    if let Some(existing) = app.get_webview(CHILD_WEBVIEW_LABEL) {
        existing
            .set_bounds(Rect {
                position: LogicalPosition::new(0.0, 0.0).into(),
                size: LogicalSize::new(0.0, 0.0).into(),
            })
            .map_err(|e| format!("Failed to collapse child webview bounds: {e}"))?;
        existing
            .close()
            .map_err(|e| format!("Failed to close existing webview: {e}"))?;
        tokio::time::sleep(WEBVIEW_CLOSE_SETTLE_DELAY).await;
    }

    if restore_main_focus {
        restore_main_window_focus(app)?;
    }

    Ok(())
}

#[tauri::command]
pub async fn open_printer_webview(
    app: AppHandle,
    url: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<String, String> {
    let parsed_url = normalize_printer_url(&url)?;
    let resolved_url_str = parsed_url.to_string();

    let _guard = WEBVIEW_LOCK.lock().await;
    let current_gen = WEBVIEW_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;

    teardown_child_webview(&app, false).await?;

    if WEBVIEW_GENERATION.load(Ordering::SeqCst) != current_gen {
        restore_main_window_focus(&app)?;
        return Ok(resolved_url_str);
    }

    let window = app
        .get_window(MAIN_WINDOW_LABEL)
        .ok_or_else(|| "Main window not found".to_string())?;

    let w = width.max(MIN_INITIAL_WEBVIEW_DIMENSION);
    let h = height.max(MIN_INITIAL_WEBVIEW_DIMENSION);

    // WebView2 rejects sharing the default user data folder across differing browser args with 0x8007139F.
    let mut builder = WebviewBuilder::new(CHILD_WEBVIEW_LABEL, WebviewUrl::External(parsed_url));
    if let Some(args) = main_window_additional_browser_args(&app) {
        builder = builder.additional_browser_args(&args);
    }

    #[cfg(target_os = "windows")]
    let children_before = win32_cleanup::snapshot_direct_children(&window);

    let webview = match window.add_child(
        builder,
        LogicalPosition::new(x, y),
        LogicalSize::new(w, h),
    ) {
        Ok(webview) => webview,
        Err(e) => {
            #[cfg(target_os = "windows")]
            win32_cleanup::destroy_leaked_children(&app, &window, &children_before);
            let _ = restore_main_window_focus(&app);
            return Err(format!("Failed to create child webview: {e}"));
        }
    };

    if WEBVIEW_GENERATION.load(Ordering::SeqCst) != current_gen {
        teardown_child_webview(&app, true).await?;
        return Ok(resolved_url_str);
    }

    webview
        .set_focus()
        .map_err(|e| format!("Failed to focus child webview: {e}"))?;

    Ok(resolved_url_str)
}

#[tauri::command]
pub async fn resize_printer_webview(
    app: AppHandle,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    let _guard = WEBVIEW_LOCK.lock().await;
    if let Some(webview) = app.get_webview(CHILD_WEBVIEW_LABEL) {
        let w = width.max(MIN_RESIZED_WEBVIEW_DIMENSION);
        let h = height.max(MIN_RESIZED_WEBVIEW_DIMENSION);
        webview
            .set_bounds(Rect {
                position: LogicalPosition::new(x, y).into(),
                size: LogicalSize::new(w, h).into(),
            })
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn navigate_printer_webview(app: AppHandle, url: String) -> Result<String, String> {
    let parsed_url = normalize_printer_url(&url)?;
    let resolved_url_str = parsed_url.to_string();

    let _guard = WEBVIEW_LOCK.lock().await;
    let webview = app
        .get_webview(CHILD_WEBVIEW_LABEL)
        .ok_or_else(|| "Child webview not found".to_string())?;
    webview
        .navigate(parsed_url)
        .map_err(|e| format!("Failed to navigate child webview: {e}"))?;
    Ok(resolved_url_str)
}

#[tauri::command]
pub async fn reload_printer_webview(app: AppHandle) -> Result<(), String> {
    let _guard = WEBVIEW_LOCK.lock().await;
    let webview = app
        .get_webview(CHILD_WEBVIEW_LABEL)
        .ok_or_else(|| "Child webview not found".to_string())?;
    webview
        .eval("window.location.reload()")
        .map_err(|e| format!("Failed to reload child webview: {e}"))
}

#[tauri::command]
pub async fn close_printer_webview(app: AppHandle) -> Result<(), String> {
    let _guard = WEBVIEW_LOCK.lock().await;
    WEBVIEW_GENERATION.fetch_add(1, Ordering::SeqCst);
    teardown_child_webview(&app, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_printer_url_adds_http_scheme() {
        let parsed = normalize_printer_url("192.168.1.50").unwrap();
        assert_eq!(parsed.as_str(), "http://192.168.1.50/");
    }

    #[test]
    fn test_normalize_printer_url_preserves_https_scheme() {
        let parsed = normalize_printer_url("https://10.0.0.12:8443").unwrap();
        assert_eq!(parsed.as_str(), "https://10.0.0.12:8443/");
    }

    #[test]
    fn test_normalize_printer_url_rejects_empty_and_whitespace() {
        assert!(normalize_printer_url("").is_err());
        assert!(normalize_printer_url("   ").is_err());
    }

    #[test]
    fn test_normalize_printer_url_trims_input() {
        let parsed = normalize_printer_url("  http://printer.local/  ").unwrap();
        assert_eq!(parsed.as_str(), "http://printer.local/");
    }

    #[test]
    fn test_resolve_main_window_additional_browser_args_prefers_main_label() {
        let secondary = tauri::utils::config::WindowConfig {
            label: "secondary".to_string(),
            additional_browser_args: Some("--secondary-arg".to_string()),
            ..Default::default()
        };
        let main = tauri::utils::config::WindowConfig {
            label: MAIN_WINDOW_LABEL.to_string(),
            additional_browser_args: Some("--autoplay-policy=no-user-gesture-required".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_main_window_additional_browser_args(&[secondary, main]).as_deref(),
            Some("--autoplay-policy=no-user-gesture-required")
        );
    }

    #[test]
    fn test_resolve_main_window_additional_browser_args_falls_back_to_first() {
        let first = tauri::utils::config::WindowConfig {
            label: "primary".to_string(),
            additional_browser_args: Some("--custom-arg".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_main_window_additional_browser_args(&[first]).as_deref(),
            Some("--custom-arg")
        );
        assert_eq!(resolve_main_window_additional_browser_args(&[]), None);
    }
}
