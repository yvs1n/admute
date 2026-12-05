use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HBITMAP};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
    TrackPopupMenu, TranslateMessage, HICON, ICONINFO, IDC_ARROW, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
pub const WM_TRAY_REFRESH: u32 = WM_APP + 2;

const ID_TOGGLE_SPOTIFY: usize = 1001;
const ID_TOGGLE_YOUTUBE: usize = 1002;
const ID_TOGGLE_PAUSE: usize = 1003;
const ID_CHECK_UPDATE: usize = 1004;
const ID_EXIT: usize = 1005;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Monitoring,
    Muting,
    Paused,
}

pub struct SharedState {
    pub spotify_enabled: AtomicBool,
    pub youtube_enabled: AtomicBool,
    pub paused: AtomicBool,
    pub running: AtomicBool,
    pub is_muting: AtomicBool,
    pub update_requested: AtomicBool,
    pub status_text: Mutex<String>,
    tray_hwnd: AtomicIsize,
}

impl SharedState {
    pub fn new(spotify_enabled: bool, youtube_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            spotify_enabled: AtomicBool::new(spotify_enabled),
            youtube_enabled: AtomicBool::new(youtube_enabled),
            paused: AtomicBool::new(false),
            running: AtomicBool::new(true),
            is_muting: AtomicBool::new(false),
            update_requested: AtomicBool::new(false),
            status_text: Mutex::new("Monitoring".to_string()),
            tray_hwnd: AtomicIsize::new(0),
        })
    }

    pub fn request_exit(&self) {
        self.running.store(false, Ordering::Relaxed);
        let raw = self.tray_hwnd.load(Ordering::Relaxed);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(raw as *mut _),
                    WM_COMMAND,
                    WPARAM(ID_EXIT),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn set_status(&self, text: impl Into<String>, muting: bool) {
        self.is_muting.store(muting, Ordering::Relaxed);
        if let Ok(mut guard) = self.status_text.lock() {
            *guard = text.into();
        }
        self.notify_tray_refresh();
    }

    pub fn notify_tray_refresh(&self) {
        let raw = self.tray_hwnd.load(Ordering::Relaxed);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut _), WM_TRAY_REFRESH, WPARAM(0), LPARAM(0));
            }
        }
    }
}

static GLOBAL_STATE: OnceLock<Arc<SharedState>> = OnceLock::new();

struct TrayIcons {
    monitoring: HICON,
    muting: HICON,
    paused: HICON,
}

impl TrayIcons {
    fn create() -> Self {
        Self {
            // Emerald green, coral red, slate gray
            monitoring: create_dot_icon(0xFF22C55E),
            muting: create_dot_icon(0xFFEF4444),
            paused: create_dot_icon(0xFF94A3B8),
        }
    }

    fn for_state(&self, state: TrayVisualState) -> HICON {
        match state {
            TrayVisualState::Monitoring => self.monitoring,
            TrayVisualState::Muting => self.muting,
            TrayVisualState::Paused => self.paused,
        }
    }
}

impl Drop for TrayIcons {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyIcon(self.monitoring);
            let _ = DestroyIcon(self.muting);
            let _ = DestroyIcon(self.paused);
        }
    }
}

thread_local! {
    static TRAY_ICONS: RefCell<Option<TrayIcons>> = const { RefCell::new(None) };
}

fn with_tray_icon<F: FnOnce(HICON)>(state: &SharedState, f: F) {
    let visual = current_visual_state(state);
    TRAY_ICONS.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let icons = borrow.get_or_insert_with(TrayIcons::create);
        f(icons.for_state(visual));
    });
}

pub fn run_tray_loop(state: Arc<SharedState>) -> windows::core::Result<()> {
    let _ = GLOBAL_STATE.set(state.clone());

    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class_name = w!("AdMuteTrayWindowClass");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            w!("AdMute"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )?;

        state.tray_hwnd.store(hwnd.0 as isize, Ordering::Relaxed);

        with_tray_icon(&state, |icon| {
            let nid = build_notify_data(hwnd, icon, &state);
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        with_tray_icon(&state, |icon| {
            let nid = build_notify_data(hwnd, icon, &state);
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        });
        TRAY_ICONS.with(|cell| {
            *cell.borrow_mut() = None;
        });
        state.tray_hwnd.store(0, Ordering::Relaxed);
    }

    Ok(())
}

fn current_visual_state(state: &SharedState) -> TrayVisualState {
    if state.paused.load(Ordering::Relaxed) {
        TrayVisualState::Paused
    } else if state.is_muting.load(Ordering::Relaxed) {
        TrayVisualState::Muting
    } else {
        TrayVisualState::Monitoring
    }
}

fn build_notify_data(hwnd: HWND, icon: HICON, state: &SharedState) -> NOTIFYICONDATAW {
    let status = state
        .status_text
        .lock()
        .map(|s| s.clone())
        .unwrap_or_else(|_| "Monitoring".to_string());
    let tip_text = format!("AdMute - {status}");
    let mut sz_tip = [0u16; 128];
    for (i, ch) in tip_text.encode_utf16().take(127).enumerate() {
        sz_tip[i] = ch;
    }

    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        szTip: sz_tip,
        ..Default::default()
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_REFRESH => {
            if let Some(state) = GLOBAL_STATE.get() {
                with_tray_icon(state, |icon| {
                    let nid = build_notify_data(hwnd, icon, state);
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                });
            }
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let event = lparam.0 as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONDBLCLK {
                show_context_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if let Some(state) = GLOBAL_STATE.get() {
                match id {
                    ID_TOGGLE_SPOTIFY => {
                        let prev = state.spotify_enabled.load(Ordering::Relaxed);
                        state.spotify_enabled.store(!prev, Ordering::Relaxed);
                    }
                    ID_TOGGLE_YOUTUBE => {
                        let prev = state.youtube_enabled.load(Ordering::Relaxed);
                        state.youtube_enabled.store(!prev, Ordering::Relaxed);
                    }
                    ID_TOGGLE_PAUSE => {
                        let prev = state.paused.load(Ordering::Relaxed);
                        state.paused.store(!prev, Ordering::Relaxed);
                        if !prev {
                            state.set_status("Paused", false);
                        } else {
                            state.set_status("Monitoring", false);
                        }
                    }
                    ID_CHECK_UPDATE => {
                        state.update_requested.store(true, Ordering::Relaxed);
                        state.set_status("Checking for updates...", false);
                    }
                    ID_EXIT => {
                        state.running.store(false, Ordering::Relaxed);
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(state) = GLOBAL_STATE.get() {
                state.running.store(false, Ordering::Relaxed);
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Some(state) = GLOBAL_STATE.get() else {
        return;
    };
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };

    let status_text = state
        .status_text
        .lock()
        .map(|s| s.clone())
        .unwrap_or_else(|_| "Monitoring".to_string());
    let status_label = HSTRING::from(format!(
        "AdMute v{} — {status_text}",
        crate::updater::CURRENT_VERSION
    ));

    let spotify_on = state.spotify_enabled.load(Ordering::Relaxed);
    let youtube_on = state.youtube_enabled.load(Ordering::Relaxed);
    let paused = state.paused.load(Ordering::Relaxed);

    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &status_label);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(
        menu,
        MF_STRING | if spotify_on { MF_CHECKED } else { MF_UNCHECKED },
        ID_TOGGLE_SPOTIFY,
        w!("Mute Spotify Ads"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING | if youtube_on { MF_CHECKED } else { MF_UNCHECKED },
        ID_TOGGLE_YOUTUBE,
        w!("Mute YouTube Ads (Experimental UIA)"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING | if paused { MF_CHECKED } else { MF_UNCHECKED },
        ID_TOGGLE_PAUSE,
        w!("Pause Monitoring"),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, ID_CHECK_UPDATE, w!("Check for Updates"));
    let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, w!("Exit (Unmute All)"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

fn create_dot_icon(argb_fill: u32) -> HICON {
    const SIZE: i32 = 16;
    let mut pixels = [0u32; (SIZE * SIZE) as usize];
    let center = 7.5f32;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist_sq = dx * dx + dy * dy;
            let idx = (y * SIZE + x) as usize;
            if dist_sq <= 5.2 * 5.2 {
                pixels[idx] = argb_fill;
            } else if dist_sq <= 6.8 * 6.8 {
                pixels[idx] = 0xFF0F172A; // crisp dark outline
            } else {
                pixels[idx] = 0x00000000;
            }
        }
    }

    let mask = [0u16; SIZE as usize];
    unsafe {
        let hbm_color: HBITMAP = CreateBitmap(SIZE, SIZE, 1, 32, Some(pixels.as_ptr().cast()));
        let hbm_mask: HBITMAP = CreateBitmap(SIZE, SIZE, 1, 1, Some(mask.as_ptr().cast()));
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&ii).unwrap_or_default();
        let _ = DeleteObject(hbm_color);
        let _ = DeleteObject(hbm_mask);
        icon
    }
}
