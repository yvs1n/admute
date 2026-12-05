use crate::audio::get_process_exe_name;
use std::collections::HashSet;
use windows::core::VARIANT;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCondition, TreeScope_Descendants,
    UIA_ButtonControlTypeId, UIA_ControlTypePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible,
};

const BROWSER_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "brave.exe",
    "firefox.exe",
    "opera.exe",
    "vivaldi.exe",
    "zen.exe",
    "arc.exe",
    "thorium.exe",
];

#[derive(Debug, Clone)]
pub struct YouTubeAdHit {
    pub exe_name: String,
    pub window_title: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
struct BrowserWindow {
    hwnd: HWND,
    exe_name: String,
    title: String,
}

/// Experimental Windows UI Automation detector for YouTube ads in browsers.
///
/// NOTE: Without a browser extension, this is inherently best-effort/unstable:
/// - Only works when a browser window with "- YouTube" is visible and unminimized.
/// - Relies on Chromium/Firefox exposing accessible player buttons (e.g. "Skip", "My Ad Center").
pub struct YouTubeUiaDetector {
    uia: IUIAutomation,
    button_condition: IUIAutomationCondition,
}

impl YouTubeUiaDetector {
    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let button_var = VARIANT::from(UIA_ButtonControlTypeId.0);
            let button_condition =
                uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &button_var)?;
            Ok(Self {
                uia,
                button_condition,
            })
        }
    }

    /// Scans visible unminimized YouTube browser windows and returns any detected ad hits
    /// along with the set of browser executables currently showing a YouTube window.
    pub fn scan(&self) -> (Vec<YouTubeAdHit>, HashSet<String>) {
        let windows = find_visible_youtube_windows();
        let mut active_youtube_browsers = HashSet::new();
        let mut hits = Vec::new();

        for win in windows {
            active_youtube_browsers.insert(win.exe_name.clone());
            if let Some(reason) = self.inspect_window_for_ad(win.hwnd) {
                hits.push(YouTubeAdHit {
                    exe_name: win.exe_name,
                    window_title: win.title,
                    reason,
                });
            }
        }

        (hits, active_youtube_browsers)
    }

    fn inspect_window_for_ad(&self, hwnd: HWND) -> Option<String> {
        unsafe {
            let root = self.uia.ElementFromHandle(hwnd).ok()?;
            let buttons = root
                .FindAll(TreeScope_Descendants, &self.button_condition)
                .ok()?;
            let len = buttons.Length().ok()?;

            // Cap traversal just in case a page has an abnormally huge button list.
            let limit = len.min(250);
            for i in 0..limit {
                let Ok(el) = buttons.GetElement(i) else {
                    continue;
                };
                let Ok(name_bstr) = el.CurrentName() else {
                    continue;
                };
                let name = name_bstr.to_string();
                if is_youtube_ad_control_name(&name) {
                    return Some(format!("UIA button: \"{}\"", name.trim()));
                }
            }
        }
        None
    }
}

/// Checks if an accessible button/control name inside a YouTube browser window
/// indicates an active video ad rather than normal UI or sidebar content.
pub fn is_youtube_ad_control_name(raw: &str) -> bool {
    let name = raw.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }

    matches!(
        name.as_str(),
        "skip" | "skip ad" | "skip ads" | "why this ad" | "why this ad?" | "my ad center" | "visit advertiser"
    ) || name.starts_with("skip ad in ")
        || name.starts_with("skip in ")
        || name.starts_with("ad 1 of ")
        || name.starts_with("ad 2 of ")
        || name.starts_with("ad ·")
        || name.contains("my ad center")
        || name.contains("why this ad")
}

pub fn is_supported_browser_exe(exe_name: &str) -> bool {
    BROWSER_EXES.contains(&exe_name.to_lowercase().as_str())
}

fn find_visible_youtube_windows() -> Vec<BrowserWindow> {
    let mut results = Vec::new();
    unsafe {
        let ptr = &mut results as *mut Vec<BrowserWindow> as isize;
        let _ = EnumWindows(Some(enum_youtube_windows_proc), LPARAM(ptr));
    }
    results
}

unsafe extern "system" fn enum_youtube_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
        return BOOL(1);
    }

    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return BOOL(1);
    }

    let mut buf = vec![0u16; (len + 1) as usize];
    let read = GetWindowTextW(hwnd, &mut buf);
    if read <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&buf[..read as usize]);
    if !title.to_lowercase().contains("- youtube") {
        return BOOL(1);
    }

    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != 0 {
        if let Some(exe_name) = get_process_exe_name(pid) {
            if is_supported_browser_exe(&exe_name) {
                let results = &mut *(lparam.0 as *mut Vec<BrowserWindow>);
                results.push(BrowserWindow {
                    hwnd,
                    exe_name,
                    title,
                });
            }
        }
    }

    BOOL(1)
}
