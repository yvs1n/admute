use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_GITHUB_REPO: &str = match option_env!("ADMUTE_REPO") {
    Some(r) => r,
    None => "yas-star/admute",
};
const RELEASE_ASSET_NAME: &str = "admute.exe";

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
pub enum UpdateOutcome {
    UpToDate(String),
    UpdatedAndRestarting(String),
    NoExecutableAsset(String),
}

pub fn configured_repo() -> String {
    if let Ok(repo) = std::env::var("ADMUTE_REPO") {
        let trimmed = repo.trim();
        if trimmed.contains('/') {
            return trimmed.to_string();
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let repo_file = dir.join("admute.repo");
            if let Ok(contents) = fs::read_to_string(repo_file) {
                let trimmed = contents.trim();
                if trimmed.contains('/') {
                    return trimmed.to_string();
                }
            }
        }
    }
    DEFAULT_GITHUB_REPO.to_string()
}

/// Removes leftover `.old` / `.new` files from a prior self-update.
pub fn cleanup_stale_update_files() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old_path = with_added_ext(&exe, "old");
    let new_path = with_added_ext(&exe, "new");
    let _ = fs::remove_file(old_path);
    let _ = fs::remove_file(new_path);
}

/// Checks GitHub Releases (`releases/latest`) and, if a newer version exists with
/// an `admute.exe` asset, downloads it, swaps the running binary, and spawns the new process.
///
/// Caller is responsible for unmuting any muted apps and exiting the current process
/// when `Ok(UpdateOutcome::UpdatedAndRestarting(_))` is returned.
pub fn check_and_apply_update(console_mode: bool) -> Result<UpdateOutcome, String> {
    let repo = configured_repo();
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let json_bytes = http_get_bytes(&api_url, Some("application/vnd.github+json"))?;
    let release: GitHubRelease = serde_json::from_slice(&json_bytes)
        .map_err(|e| format!("Failed to parse GitHub release JSON: {e}"))?;

    if !is_newer_version(CURRENT_VERSION, &release.tag_name) {
        return Ok(UpdateOutcome::UpToDate(release.tag_name));
    }

    let Some(asset) = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(RELEASE_ASSET_NAME))
    else {
        return Ok(UpdateOutcome::NoExecutableAsset(release.tag_name));
    };

    let exe_bytes = http_get_bytes(&asset.browser_download_url, None)?;
    if exe_bytes.len() < 50_000 || &exe_bytes[0..2] != b"MZ" {
        return Err("Downloaded asset does not look like a valid Windows executable".to_string());
    }

    let current_exe =
        std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let new_exe = with_added_ext(&current_exe, "new");
    let old_exe = with_added_ext(&current_exe, "old");

    let _ = fs::remove_file(&old_exe);
    let _ = fs::remove_file(&new_exe);

    fs::write(&new_exe, &exe_bytes)
        .map_err(|e| format!("Failed to write {}: {e}", new_exe.display()))?;

    if let Err(e) = fs::rename(&current_exe, &old_exe) {
        let _ = fs::remove_file(&new_exe);
        return Err(format!("Failed to stage old executable: {e}"));
    }

    if let Err(e) = fs::rename(&new_exe, &current_exe) {
        let _ = fs::rename(&old_exe, &current_exe);
        return Err(format!("Failed to install new executable: {e}"));
    }

    let mut cmd = Command::new(&current_exe);
    if console_mode {
        cmd.arg("--console");
    }
    cmd.spawn()
        .map_err(|e| format!("Failed to launch updated binary: {e}"))?;

    Ok(UpdateOutcome::UpdatedAndRestarting(release.tag_name))
}

fn with_added_ext(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "admute.exe".to_string());
    path.with_file_name(format!("{name}.{suffix}"))
}

pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let cleaned = raw.trim().trim_start_matches(['v', 'V']);
    let core = cleaned.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

pub fn parse_https_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("Only https:// URLs are supported: {url}"))?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| format!("Invalid port in URL: {url}"))?,
        ),
        None => (host_port.to_string(), 443),
    };
    if host.is_empty() {
        return Err(format!("Missing host in URL: {url}"));
    }
    Ok((host, port, path.to_string()))
}

fn http_get_bytes(url: &str, accept_header: Option<&str>) -> Result<Vec<u8>, String> {
    let (host, port, path) = parse_https_url(url)?;

    unsafe {
        let user_agent = HSTRING::from(format!("admute/{CURRENT_VERSION}"));
        let session = WinHttpOpen(
            &user_agent,
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }

        let result = (|| -> Result<Vec<u8>, String> {
            let host_w = HSTRING::from(host);
            let connect = WinHttpConnect(session, &host_w, port, 0);
            if connect.is_null() {
                return Err("WinHttpConnect failed".to_string());
            }

            let req_res = (|| -> Result<Vec<u8>, String> {
                let path_w = HSTRING::from(path);
                let request = WinHttpOpenRequest(
                    connect,
                    w!("GET"),
                    &path_w,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    std::ptr::null(),
                    WINHTTP_FLAG_SECURE,
                );
                if request.is_null() {
                    return Err("WinHttpOpenRequest failed".to_string());
                }

                let inner_res = (|| -> Result<Vec<u8>, String> {
                    let policy = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS.to_ne_bytes();
                    let _ = WinHttpSetOption(
                        Some(request),
                        WINHTTP_OPTION_REDIRECT_POLICY,
                        Some(&policy),
                    );

                    let headers_w: Option<Vec<u16>> = accept_header.map(|a| {
                        format!("Accept: {a}\r\n")
                            .encode_utf16()
                            .collect::<Vec<u16>>()
                    });

                    WinHttpSendRequest(
                        request,
                        headers_w.as_deref(),
                        None,
                        0,
                        0,
                        0,
                    )
                    .map_err(|e| format!("WinHttpSendRequest failed: {e}"))?;

                    WinHttpReceiveResponse(request, std::ptr::null_mut())
                        .map_err(|e| format!("WinHttpReceiveResponse failed: {e}"))?;

                    let mut status_code: u32 = 0;
                    let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
                    let mut index: u32 = 0;
                    WinHttpQueryHeaders(
                        request,
                        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                        PCWSTR::null(),
                        Some((&mut status_code as *mut u32).cast()),
                        &mut status_len,
                        &mut index,
                    )
                    .map_err(|e| format!("WinHttpQueryHeaders failed: {e}"))?;

                    if status_code < 200 || status_code >= 300 {
                        return Err(format!("HTTP {status_code} from {url}"));
                    }

                    let mut body = Vec::new();
                    loop {
                        let mut avail: u32 = 0;
                        WinHttpQueryDataAvailable(request, &mut avail)
                            .map_err(|e| format!("WinHttpQueryDataAvailable failed: {e}"))?;
                        if avail == 0 {
                            break;
                        }
                        let mut chunk = vec![0u8; avail as usize];
                        let mut read: u32 = 0;
                        WinHttpReadData(request, chunk.as_mut_ptr().cast(), avail, &mut read)
                            .map_err(|e| format!("WinHttpReadData failed: {e}"))?;
                        if read == 0 {
                            break;
                        }
                        body.extend_from_slice(&chunk[..read as usize]);
                    }
                    Ok(body)
                })();

                let _ = WinHttpCloseHandle(request);
                inner_res
            })();

            let _ = WinHttpCloseHandle(connect);
            req_res
        })();

        let _ = WinHttpCloseHandle(session);
        result
    }
}
