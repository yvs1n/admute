#![cfg_attr(not(test), windows_subsystem = "windows")]

mod audio;
mod spotify;
mod tray;
mod updater;
mod youtube;

use crate::audio::AudioController;
use crate::spotify::{detect_spotify_state, SpotifyState};
use crate::tray::{run_tray_loop, SharedState};
use crate::updater::UpdateOutcome;
use crate::youtube::YouTubeUiaDetector;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
// Require 2 clean scans (~1s) before unmuting a browser so back-to-back YouTube ads don't blip.
const YOUTUBE_UNMUTE_DEBOUNCE_POLLS: u8 = 2;
const INITIAL_UPDATE_DELAY: Duration = Duration::from_secs(5);
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

fn main() {
    updater::cleanup_stale_update_files();

    let args: Vec<String> = std::env::args().collect();
    let diag_mode = args.iter().any(|a| a == "--diag");
    let update_now = args.iter().any(|a| a == "--update");
    let console_mode = diag_mode || update_now || args.iter().any(|a| a == "--console");
    let start_spotify = !args.iter().any(|a| a == "--no-spotify");
    let start_youtube = !args.iter().any(|a| a == "--no-youtube");

    if console_mode {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    if diag_mode {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let audio = AudioController::new();
        println!("=== Active Audio Sessions ===");
        match audio.list_sessions() {
            Ok(sessions) => {
                for s in &sessions {
                    println!(
                        "  exe={} muted={} peak={:.5}",
                        s.exe_name, s.is_muted, s.peak
                    );
                }
            }
            Err(e) => println!("list_sessions error: {e}"),
        }
        spotify::dump_spotify_diagnostics();
        unsafe {
            CoUninitialize();
        }
        return;
    }

    if update_now {
        println!(
            "Checking for AdMute updates (current v{}, repo {})...",
            updater::CURRENT_VERSION,
            updater::configured_repo()
        );
        match updater::check_and_apply_update(true) {
            Ok(UpdateOutcome::UpToDate(tag)) => {
                println!("Already up to date (latest release: {tag}).");
            }
            Ok(UpdateOutcome::NoExecutableAsset(tag)) => {
                println!("Newer release {tag} found, but no admute.exe asset was attached yet.");
            }
            Ok(UpdateOutcome::UpdatedAndRestarting(tag)) => {
                println!("Updated to {tag} and launched new version.");
            }
            Err(e) => {
                eprintln!("Update check failed: {e}");
            }
        }
        return;
    }

    if console_mode {
        println!(
            "AdMute v{} starting (console mode)...",
            updater::CURRENT_VERSION
        );
        println!(
            "  Spotify detection: {}",
            if start_spotify { "ON" } else { "OFF" }
        );
        println!(
            "  YouTube UIA detection (EXPERIMENTAL/UNSTABLE): {}",
            if start_youtube { "ON" } else { "OFF" }
        );
        println!("  Auto-update repo: {}", updater::configured_repo());
    }

    let state = SharedState::new(start_spotify, start_youtube);

    let worker_state = Arc::clone(&state);
    let worker_handle = thread::spawn(move || {
        run_monitor_loop(worker_state, console_mode);
    });

    let update_state = Arc::clone(&state);
    let update_handle = thread::spawn(move || {
        run_updater_loop(update_state, console_mode);
    });

    if let Err(err) = run_tray_loop(Arc::clone(&state)) {
        if console_mode {
            eprintln!("Tray error: {err}");
        }
        state.running.store(false, Ordering::Relaxed);
    }

    state.running.store(false, Ordering::Relaxed);
    let _ = worker_handle.join();
    let _ = update_handle.join();
}

fn run_updater_loop(state: Arc<SharedState>, console_mode: bool) {
    let start = Instant::now();
    let mut initial_done = false;
    let mut last_check = Instant::now();

    while state.running.load(Ordering::Relaxed) {
        let manual = state.update_requested.swap(false, Ordering::Relaxed);
        let due_initial = !initial_done && start.elapsed() >= INITIAL_UPDATE_DELAY;
        let due_periodic = initial_done && last_check.elapsed() >= UPDATE_CHECK_INTERVAL;

        if manual || due_initial || due_periodic {
            initial_done = true;
            last_check = Instant::now();

            match updater::check_and_apply_update(console_mode) {
                Ok(UpdateOutcome::UpdatedAndRestarting(tag)) => {
                    if console_mode {
                        println!("[Updater] Updated to {tag}; restarting...");
                    }
                    state.set_status(format!("Updating to {tag}..."), false);
                    state.request_exit();
                    return;
                }
                Ok(UpdateOutcome::UpToDate(tag)) => {
                    if manual {
                        if console_mode {
                            println!("[Updater] Up to date (latest: {tag}).");
                        }
                        state.set_status(format!("Up to date ({tag})"), false);
                    }
                }
                Ok(UpdateOutcome::NoExecutableAsset(tag)) => {
                    if manual {
                        if console_mode {
                            println!("[Updater] Release {tag} has no admute.exe asset.");
                        }
                        state.set_status("Monitoring", false);
                    }
                }
                Err(e) => {
                    if manual || console_mode {
                        eprintln!("[Updater] Check failed: {e}");
                    }
                    if manual {
                        state.set_status("Update check failed", false);
                    }
                }
            }
        }

        thread::sleep(Duration::from_millis(500));
    }
}

fn run_monitor_loop(state: Arc<SharedState>, console_mode: bool) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let mut audio = AudioController::new();
    let yt_detector = YouTubeUiaDetector::new().ok();
    if console_mode && yt_detector.is_none() {
        eprintln!("[YouTube UIA] Failed to initialize IUIAutomation; YouTube detection unavailable.");
    }

    let mut yt_clean_streaks: HashMap<String, u8> = HashMap::new();
    let mut last_log = String::new();

    while state.running.load(Ordering::Relaxed) {
        if state.paused.load(Ordering::Relaxed) {
            if !audio.muted_apps().is_empty() {
                audio.unmute_all_ours();
                if console_mode {
                    println!("[AdMute] Paused -> unmuted all AdMute-muted apps.");
                }
            }
            yt_clean_streaks.clear();
            thread::sleep(POLL_INTERVAL);
            continue;
        }

        let sessions = audio.list_sessions().unwrap_or_default();
        let mut active_reasons: Vec<String> = Vec::new();

        // --- 1. Spotify ---
        if state.spotify_enabled.load(Ordering::Relaxed) {
            let already_muted = audio.is_muted_by_us("spotify.exe");
            match detect_spotify_state(&sessions, already_muted) {
                SpotifyState::PlayingAd(reason) => {
                    match audio.mute_app("spotify.exe") {
                        Ok(true) if console_mode => {
                            println!("[Spotify] Ad detected ({reason}) -> MUTED spotify.exe");
                        }
                        _ => {}
                    }
                    active_reasons.push("Spotify Ad".to_string());
                }
                SpotifyState::PlayingTrack(track) => {
                    if let Ok(true) = audio.unmute_app("spotify.exe") {
                        if console_mode {
                            println!("[Spotify] Track resumed ({track}) -> UNMUTED spotify.exe");
                        }
                    }
                }
                SpotifyState::PausedOrIdle | SpotifyState::NotRunning => {
                    if let Ok(true) = audio.unmute_app("spotify.exe") {
                        if console_mode {
                            println!("[Spotify] Idle/stopped -> UNMUTED spotify.exe");
                        }
                    }
                }
            }
        } else if audio.is_muted_by_us("spotify.exe") {
            let _ = audio.unmute_app("spotify.exe");
        }

        // --- 2. YouTube in Browser (Experimental UI Automation) ---
        if state.youtube_enabled.load(Ordering::Relaxed) {
            if let Some(ref detector) = yt_detector {
                let (hits, _active_yt_browsers) = detector.scan();
                let mut hitting_exes: HashSet<String> = HashSet::new();

                for hit in hits {
                    hitting_exes.insert(hit.exe_name.clone());
                    yt_clean_streaks.insert(hit.exe_name.clone(), 0);
                    match audio.mute_app(&hit.exe_name) {
                        Ok(true) if console_mode => {
                            println!(
                                "[YouTube UIA] Ad detected in {} [{}] ({}) -> MUTED {}",
                                hit.exe_name, hit.window_title, hit.reason, hit.exe_name
                            );
                        }
                        _ => {}
                    }
                    active_reasons.push(format!("YouTube ({})", hit.exe_name));
                }

                // Debounced unmute for any browser we previously muted
                let muted_browsers: Vec<String> = audio
                    .muted_apps()
                    .into_iter()
                    .filter(|exe| youtube::is_supported_browser_exe(exe))
                    .collect();

                for browser in muted_browsers {
                    if hitting_exes.contains(&browser) {
                        continue;
                    }
                    let streak = yt_clean_streaks.entry(browser.clone()).or_insert(0);
                    *streak = streak.saturating_add(1);
                    if *streak >= YOUTUBE_UNMUTE_DEBOUNCE_POLLS {
                        if let Ok(true) = audio.unmute_app(&browser) {
                            if console_mode {
                                println!("[YouTube UIA] Ad ended -> UNMUTED {browser}");
                            }
                        }
                        yt_clean_streaks.remove(&browser);
                    } else {
                        active_reasons.push(format!("YouTube ({browser}, verifying end)"));
                    }
                }
            }
        } else {
            let muted_browsers: Vec<String> = audio
                .muted_apps()
                .into_iter()
                .filter(|exe| youtube::is_supported_browser_exe(exe))
                .collect();
            for browser in muted_browsers {
                let _ = audio.unmute_app(&browser);
            }
            yt_clean_streaks.clear();
        }

        let is_muting = !audio.muted_apps().is_empty();
        let status = if is_muting {
            format!("Muting {}", active_reasons.join(", "))
        } else {
            "Monitoring".to_string()
        };

        if status != last_log {
            state.set_status(status.clone(), is_muting);
            if console_mode {
                println!("[Status] {status}");
            }
            last_log = status;
        }

        thread::sleep(POLL_INTERVAL);
    }

    audio.unmute_all_ours();
    if console_mode {
        println!("AdMute exited cleanly (all AdMute mutes restored).");
    }

    unsafe {
        CoUninitialize();
    }
}

#[cfg(test)]
mod tests {
    use super::spotify::{classify_smtc_metadata, SpotifyState};
    use super::updater::{is_newer_version, parse_https_url, parse_semver};
    use super::youtube::{is_supported_browser_exe, is_youtube_ad_control_name};

    #[test]
    fn classifies_spotify_smtc_ads_and_tracks() {
        assert!(matches!(
            classify_smtc_metadata("Advertisement", "", "", false, false),
            SpotifyState::PlayingAd(_)
        ));
        assert!(matches!(
            classify_smtc_metadata("Spotify Free", "", "", false, false),
            SpotifyState::PlayingAd(_)
        ));
        // Real-world Spotify promo ad observed in SMTC diagnostics
        assert!(matches!(
            classify_smtc_metadata("Listen to music, ad-free.", "Spotify", "", false, false),
            SpotifyState::PlayingAd(_)
        ));
        assert!(matches!(
            classify_smtc_metadata("Listen to music, ad-free.", "Spotify", "", true, true),
            SpotifyState::PlayingAd(_)
        ));
        // Advertiser brand in Title with empty artist & album
        assert!(matches!(
            classify_smtc_metadata("Brand Sponsor", "", "", true, true),
            SpotifyState::PlayingAd(_)
        ));
        // Both Next and Previous disabled
        assert!(matches!(
            classify_smtc_metadata("Some Promo", "Sponsor", "Campaign", false, false),
            SpotifyState::PlayingAd(_)
        ));
        assert_eq!(
            classify_smtc_metadata("Bohemian Rhapsody", "Queen", "A Night at the Opera", true, true),
            SpotifyState::PlayingTrack("Queen - Bohemian Rhapsody".to_string())
        );
    }

    #[test]
    fn recognizes_youtube_ad_buttons() {
        assert!(is_youtube_ad_control_name("Skip"));
        assert!(is_youtube_ad_control_name("  Skip Ad  "));
        assert!(is_youtube_ad_control_name("Skip Ads"));
        assert!(is_youtube_ad_control_name("Skip in 4"));
        assert!(is_youtube_ad_control_name("My Ad Center"));
        assert!(is_youtube_ad_control_name("Why this ad?"));
        assert!(is_youtube_ad_control_name("Visit advertiser"));
        assert!(is_youtube_ad_control_name("Ad 1 of 2"));
    }

    #[test]
    fn ignores_regular_youtube_controls() {
        assert!(!is_youtube_ad_control_name(""));
        assert!(!is_youtube_ad_control_name("Play"));
        assert!(!is_youtube_ad_control_name("Pause (k)"));
        assert!(!is_youtube_ad_control_name("Mute (m)"));
        assert!(!is_youtube_ad_control_name("Subscribe"));
        assert!(!is_youtube_ad_control_name("Sponsored"));
    }

    #[test]
    fn identifies_supported_browsers() {
        assert!(is_supported_browser_exe("chrome.exe"));
        assert!(is_supported_browser_exe("MSEdge.exe"));
        assert!(is_supported_browser_exe("brave.exe"));
        assert!(!is_supported_browser_exe("spotify.exe"));
    }

    #[test]
    fn semver_and_url_helpers_work() {
        assert_eq!(parse_semver("v0.1.2"), Some((0, 1, 2)));
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(!is_newer_version("0.1.1", "v0.1.1"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));

        let parsed = parse_https_url("https://api.github.com/repos/yas-star/admute/releases/latest")
            .expect("valid https url");
        assert_eq!(
            parsed,
            (
                "api.github.com".to_string(),
                443,
                "/repos/yas-star/admute/releases/latest".to_string()
            )
        );
        assert!(parse_https_url("http://example.com").is_err());
    }
}
