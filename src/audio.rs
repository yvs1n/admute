use std::collections::HashSet;
use std::path::Path;
use windows::core::{Interface, Result, PWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eRender, IAudioSessionControl, IAudioSessionControl2, IAudioSessionManager2,
    IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone)]
pub struct AudioSessionInfo {
    pub exe_name: String, // lowercase, e.g. "spotify.exe"
    pub is_muted: bool,
    pub peak: f32,
}

/// Manages per-process WASAPI audio muting while tracking which processes
/// were muted by AdMute (so manual user mutes are never overridden).
pub struct AudioController {
    muted_by_us: HashSet<String>,
}

impl AudioController {
    pub fn new() -> Self {
        Self {
            muted_by_us: HashSet::new(),
        }
    }

    pub fn is_muted_by_us(&self, exe_name: &str) -> bool {
        self.muted_by_us.contains(&exe_name.to_lowercase())
    }

    pub fn muted_apps(&self) -> Vec<String> {
        let mut apps: Vec<String> = self.muted_by_us.iter().cloned().collect();
        apps.sort();
        apps
    }

    /// Enumerates active render audio sessions across all active output devices.
    pub fn list_sessions(&self) -> Result<Vec<AudioSessionInfo>> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let collection = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let dev_count = collection.GetCount()?;

            let mut sessions = Vec::new();
            for d in 0..dev_count {
                let Ok(device) = collection.Item(d) else {
                    continue;
                };
                let Ok(manager): Result<IAudioSessionManager2> = device.Activate(CLSCTX_ALL, None)
                else {
                    continue;
                };
                let Ok(session_enum) = manager.GetSessionEnumerator() else {
                    continue;
                };
                let Ok(count) = session_enum.GetCount() else {
                    continue;
                };

                for i in 0..count {
                    let Ok(control): Result<IAudioSessionControl> = session_enum.GetSession(i)
                    else {
                        continue;
                    };
                    let Ok(control2): Result<IAudioSessionControl2> = control.cast() else {
                        continue;
                    };
                    let Ok(pid) = control2.GetProcessId() else {
                        continue;
                    };
                    if pid == 0 {
                        continue;
                    }
                    let Some(exe_name) = get_process_exe_name(pid) else {
                        continue;
                    };
                    let is_muted = control
                        .cast::<ISimpleAudioVolume>()
                        .ok()
                        .and_then(|v| v.GetMute().ok())
                        .map(|b| b.as_bool())
                        .unwrap_or(false);
                    let peak = control
                        .cast::<IAudioMeterInformation>()
                        .ok()
                        .and_then(|m| m.GetPeakValue().ok())
                        .unwrap_or(0.0);

                    sessions.push(AudioSessionInfo {
                        exe_name,
                        is_muted,
                        peak,
                    });
                }
            }

            Ok(sessions)
        }
    }

    /// Mutes all audio sessions belonging to `target_exe` across all active render devices.
    /// Returns `Ok(true)` if we newly muted it, `Ok(false)` if it was already muted or absent.
    pub fn mute_app(&mut self, target_exe: &str) -> Result<bool> {
        let target = target_exe.to_lowercase();
        let mut newly_muted = false;

        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let collection = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let dev_count = collection.GetCount()?;

            for d in 0..dev_count {
                let Ok(device) = collection.Item(d) else {
                    continue;
                };
                let Ok(manager): Result<IAudioSessionManager2> = device.Activate(CLSCTX_ALL, None)
                else {
                    continue;
                };
                let Ok(session_enum) = manager.GetSessionEnumerator() else {
                    continue;
                };
                let Ok(count) = session_enum.GetCount() else {
                    continue;
                };

                for i in 0..count {
                    let Ok(control) = session_enum.GetSession(i) else {
                        continue;
                    };
                    let Ok(control2): Result<IAudioSessionControl2> = control.cast() else {
                        continue;
                    };
                    let Ok(pid) = control2.GetProcessId() else {
                        continue;
                    };
                    if pid == 0 {
                        continue;
                    }
                    let Some(exe) = get_process_exe_name(pid) else {
                        continue;
                    };
                    if exe != target {
                        continue;
                    }
                    let Ok(volume): Result<ISimpleAudioVolume> = control.cast() else {
                        continue;
                    };
                    let already_muted = volume.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                    if !already_muted {
                        volume.SetMute(BOOL::from(true), std::ptr::null())?;
                        newly_muted = true;
                    }
                    self.muted_by_us.insert(target.clone());
                }
            }
        }

        Ok(newly_muted)
    }

    /// Unmutes `target_exe` across all active render devices only if AdMute muted it.
    pub fn unmute_app(&mut self, target_exe: &str) -> Result<bool> {
        let target = target_exe.to_lowercase();
        if !self.muted_by_us.remove(&target) {
            return Ok(false);
        }

        let mut unmuted_any = false;
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let collection = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let dev_count = collection.GetCount()?;

            for d in 0..dev_count {
                let Ok(device) = collection.Item(d) else {
                    continue;
                };
                let Ok(manager): Result<IAudioSessionManager2> = device.Activate(CLSCTX_ALL, None)
                else {
                    continue;
                };
                let Ok(session_enum) = manager.GetSessionEnumerator() else {
                    continue;
                };
                let Ok(count) = session_enum.GetCount() else {
                    continue;
                };

                for i in 0..count {
                    let Ok(control) = session_enum.GetSession(i) else {
                        continue;
                    };
                    let Ok(control2): Result<IAudioSessionControl2> = control.cast() else {
                        continue;
                    };
                    let Ok(pid) = control2.GetProcessId() else {
                        continue;
                    };
                    if pid == 0 {
                        continue;
                    }
                    let Some(exe) = get_process_exe_name(pid) else {
                        continue;
                    };
                    if exe != target {
                        continue;
                    }
                    let Ok(volume): Result<ISimpleAudioVolume> = control.cast() else {
                        continue;
                    };
                    if volume.GetMute().map(|b| b.as_bool()).unwrap_or(false) {
                        volume.SetMute(BOOL::from(false), std::ptr::null())?;
                        unmuted_any = true;
                    }
                }
            }
        }

        Ok(unmuted_any)
    }

    /// Restores all apps muted by AdMute (called on pause or shutdown).
    pub fn unmute_all_ours(&mut self) {
        let targets: Vec<String> = self.muted_by_us.iter().cloned().collect();
        for target in targets {
            let _ = self.unmute_app(&target);
        }
    }
}

impl Drop for AudioController {
    fn drop(&mut self) {
        self.unmute_all_ours();
    }
}

pub fn get_process_exe_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);

        if !ok || len == 0 {
            return None;
        }
        let full_path = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full_path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_lowercase())
    }
}
