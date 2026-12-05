use crate::audio::{get_process_exe_name, AudioSessionInfo};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpotifyState {
    NotRunning,
    PlayingTrack(String),
    PlayingAd(String),
    PausedOrIdle,
}

/// Detects whether Spotify Desktop is currently playing an advertisement using:
/// 1. Visible Spotify window title (checked first because SMTC can lag on ad start)
/// 2. Windows SMTC metadata (Title/Artist/Album) + PlaybackControls (Next/Previous disabled)
/// 3. Audio peak fallback when Spotify outputs sound while SMTC reports non-playing/generic state
pub fn detect_spotify_state(sessions: &[AudioSessionInfo], already_muted_by_us: bool) -> SpotifyState {
    let spotify_sessions: Vec<&AudioSessionInfo> = sessions
        .iter()
        .filter(|s| s.exe_name == "spotify.exe")
        .collect();
    let spotify_peak = spotify_sessions
        .iter()
        .map(|s| s.peak)
        .fold(0.0f32, f32::max);
    let has_spotify_audio = !spotify_sessions.is_empty();

    // 1. Check visible Spotify window title first (catches ads immediately even if SMTC lags).
    let visible_titles = get_visible_spotify_window_titles();
    for title in &visible_titles {
        let lower = title.trim().to_lowercase();
        if lower == "advertisement" {
            return SpotifyState::PlayingAd("Window title: Advertisement".to_string());
        }
        if (lower == "spotify" || lower == "spotify free")
            && (spotify_peak > 0.001 || already_muted_by_us)
        {
            return SpotifyState::PlayingAd(format!("Window title '{title}' with active audio"));
        }
    }

    // 2. Check SMTC metadata and playback controls.
    if let Some(smtc_state) = check_smtc(spotify_peak, already_muted_by_us) {
        return smtc_state;
    }

    // 3. Fallback when SMTC is unavailable: use visible window title + audio peak.
    if visible_titles.is_empty() && !has_spotify_audio {
        return SpotifyState::NotRunning;
    }

    for title in &visible_titles {
        let trimmed = title.trim();
        let lower = trimmed.to_lowercase();
        if !trimmed.is_empty()
            && lower != "spotify"
            && lower != "spotify free"
            && lower != "spotify premium"
        {
            return SpotifyState::PlayingTrack(trimmed.to_string());
        }
    }

    if spotify_peak > 0.001 || already_muted_by_us {
        return SpotifyState::PlayingAd("Spotify audio active with no track title".to_string());
    }

    SpotifyState::PausedOrIdle
}

fn check_smtc(spotify_peak: f32, already_muted_by_us: bool) -> Option<SpotifyState> {
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .ok()?
        .get()
        .ok()?;
    let sessions = manager.GetSessions().ok()?;
    let count = sessions.Size().ok()?;

    for i in 0..count {
        let Ok(session) = sessions.GetAt(i) else {
            continue;
        };
        let Ok(app_id) = session.SourceAppUserModelId() else {
            continue;
        };
        if !app_id.to_string_lossy().to_lowercase().contains("spotify") {
            continue;
        }

        let playback_info = session.GetPlaybackInfo().ok();
        let status = playback_info
            .as_ref()
            .and_then(|p| p.PlaybackStatus().ok());
        let is_playing =
            status == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);

        let (next_enabled, prev_enabled) = playback_info
            .as_ref()
            .and_then(|p| p.Controls().ok())
            .map(|c| {
                (
                    c.IsNextEnabled().unwrap_or(true),
                    c.IsPreviousEnabled().unwrap_or(true),
                )
            })
            .unwrap_or((true, true));

        let props = session
            .TryGetMediaPropertiesAsync()
            .ok()
            .and_then(|op| op.get().ok());

        let (title, artist, album) = if let Some(p) = props {
            (
                p.Title()
                    .map(|s| s.to_string_lossy().trim().to_string())
                    .unwrap_or_default(),
                p.Artist()
                    .map(|s| s.to_string_lossy().trim().to_string())
                    .unwrap_or_default(),
                p.AlbumTitle()
                    .map(|s| s.to_string_lossy().trim().to_string())
                    .unwrap_or_default(),
            )
        } else {
            (String::new(), String::new(), String::new())
        };

        if !is_playing {
            // Some Spotify versions drop SMTC status to Paused/Stopped while an ad plays audio.
            if spotify_peak > 0.001 {
                return Some(SpotifyState::PlayingAd(
                    "Spotify audio active while SMTC non-playing".to_string(),
                ));
            }
            if already_muted_by_us
                && matches!(
                    classify_smtc_metadata(&title, &artist, &album, next_enabled, prev_enabled),
                    SpotifyState::PlayingAd(_)
                )
            {
                return Some(SpotifyState::PlayingAd(
                    "SMTC paused/idle on ad metadata".to_string(),
                ));
            }
            return Some(SpotifyState::PausedOrIdle);
        }

        return Some(classify_smtc_metadata(
            &title,
            &artist,
            &album,
            next_enabled,
            prev_enabled,
        ));
    }

    None
}

pub fn classify_smtc_metadata(
    title: &str,
    artist: &str,
    album: &str,
    next_enabled: bool,
    prev_enabled: bool,
) -> SpotifyState {
    let title = title.trim();
    let artist = artist.trim();
    let album = album.trim();
    let lower_title = title.to_lowercase();

    if lower_title == "advertisement"
        || lower_title == "spotify"
        || lower_title == "spotify free"
        || (title.is_empty() && artist.is_empty())
    {
        let reason = if title.is_empty() {
            "SMTC playing with empty metadata".to_string()
        } else {
            format!("SMTC title: {title}")
        };
        return SpotifyState::PlayingAd(reason);
    }

    // Newer Spotify builds show the advertiser brand in Title with empty Artist & Album,
    // or artist="Spotify" with an empty Album during promo ads (e.g. "Listen to music, ad-free.").
    if (artist.is_empty() || artist.eq_ignore_ascii_case("spotify")) && album.is_empty() {
        return SpotifyState::PlayingAd(format!(
            "SMTC '{title}' (artist='{artist}', empty album)"
        ));
    }

    // Spotify disables both Next and Previous track buttons during ads.
    if !next_enabled && !prev_enabled {
        return SpotifyState::PlayingAd(format!(
            "SMTC '{title}' has Next & Previous disabled"
        ));
    }

    let label = if artist.is_empty() {
        title.to_string()
    } else {
        format!("{artist} - {title}")
    };
    SpotifyState::PlayingTrack(label)
}

pub fn dump_spotify_diagnostics() {
    println!("=== Spotify SMTC Sessions ===");
    match GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .and_then(|op| op.get())
    {
        Ok(manager) => match manager.GetSessions() {
            Ok(sessions) => {
                let count = sessions.Size().unwrap_or(0);
                println!("SMTC session count: {count}");
                for i in 0..count {
                    if let Ok(session) = sessions.GetAt(i) {
                        let app_id = session
                            .SourceAppUserModelId()
                            .map(|s| s.to_string_lossy())
                            .unwrap_or_default();
                        let info = session.GetPlaybackInfo().ok();
                        let status = info.as_ref().and_then(|p| p.PlaybackStatus().ok());
                        let (next_en, prev_en) = info
                            .as_ref()
                            .and_then(|p| p.Controls().ok())
                            .map(|c| {
                                (
                                    c.IsNextEnabled().unwrap_or(false),
                                    c.IsPreviousEnabled().unwrap_or(false),
                                )
                            })
                            .unwrap_or((false, false));
                        let props = session
                            .TryGetMediaPropertiesAsync()
                            .ok()
                            .and_then(|op| op.get().ok());
                        let (title, artist, album) = if let Some(p) = props {
                            (
                                p.Title().map(|s| s.to_string_lossy()).unwrap_or_default(),
                                p.Artist().map(|s| s.to_string_lossy()).unwrap_or_default(),
                                p.AlbumTitle()
                                    .map(|s| s.to_string_lossy())
                                    .unwrap_or_default(),
                            )
                        } else {
                            (String::new(), String::new(), String::new())
                        };
                        println!(
                            "  [{i}] app='{app_id}' status={status:?} next={next_en} prev={prev_en} title='{title}' artist='{artist}' album='{album}'"
                        );
                    }
                }
            }
            Err(e) => println!("GetSessions failed: {e}"),
        },
        Err(e) => println!("SMTC RequestAsync failed: {e}"),
    }

    println!("=== Spotify Visible Windows ===");
    for title in get_visible_spotify_window_titles() {
        println!("  title='{title}'");
    }
}

fn get_visible_spotify_window_titles() -> Vec<String> {
    let mut titles = Vec::new();
    unsafe {
        let ptr = &mut titles as *mut Vec<String> as isize;
        let _ = EnumWindows(Some(enum_spotify_windows_proc), LPARAM(ptr));
    }
    titles
}

unsafe extern "system" fn enum_spotify_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != 0 {
        if let Some(exe) = get_process_exe_name(pid) {
            if exe == "spotify.exe" {
                let len = GetWindowTextLengthW(hwnd);
                if len > 0 {
                    let mut buf = vec![0u16; (len + 1) as usize];
                    let read = GetWindowTextW(hwnd, &mut buf);
                    if read > 0 {
                        let title = String::from_utf16_lossy(&buf[..read as usize]);
                        let titles = &mut *(lparam.0 as *mut Vec<String>);
                        titles.push(title);
                    }
                }
            }
        }
    }
    BOOL(1)
}
