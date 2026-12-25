// Crown Browser — Windows Taskbar Jump List & User-Private Single-Instance IPC
// Registers native Windows Taskbar Tasks ("New window", "New Incognito window") via COM
// ICustomDestinationList and forwards Jump List invocations to an already-running Crown
// instance over a current-user-SID-restricted, overlapped, first-instance Named Pipe.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchIntent {
    Default,
    NewWindow,
    NewIncognito,
}

/// Strictly parses CLI launch arguments for Jump List / shortcut intents.
/// Only exact known flags (`--incognito`, `--new-window`) are recognized; arbitrary payloads are ignored.
pub fn parse_launch_intent<I, S>(args: I) -> LaunchIntent
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut intent = LaunchIntent::Default;
    for arg in args.into_iter().skip(1) {
        let trimmed = arg.as_ref().trim();
        if trimmed.eq_ignore_ascii_case("--incognito") {
            return LaunchIntent::NewIncognito;
        }
        if trimmed.eq_ignore_ascii_case("--new-window") {
            intent = LaunchIntent::NewWindow;
        }
    }
    intent
}

/// Strips Windows verbatim path prefixes (`\\?\UNC\` -> `\\`, `\\?\` -> ``) so Shell/COM APIs
/// like `IShellLinkW::SetPath` and `SetIconLocation` always accept paths cleanly.
pub fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{}", rest)
    } else if let Some(rest) = raw.strip_prefix("\\\\?\\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

#[cfg(target_os = "windows")]
mod win_impl {
    use super::{strip_windows_verbatim_prefix, LaunchIntent};
    use std::ffi::OsStr;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use windows::core::{Interface, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_IO_PENDING,
        ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER,
    };
    use windows::Win32::Storage::EnhancedStorage::PKEY_Title;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_WRITE, FILE_SHARE_NONE,
        OPEN_EXISTING, PIPE_ACCESS_INBOUND, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
    };
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, GetCurrentProcess, OpenProcessToken, ResetEvent,
        WaitForSingleObject, INFINITE,
    };
    use windows::Win32::UI::Shell::Common::{IObjectArray, IObjectCollection};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{
        DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW,
        ShellLink,
    };

    const APP_USER_MODEL_ID: &str = "com.crown.browser";
    const INCOGNITO_ICO_BYTES: &[u8] = include_bytes!("../icons/incognito.ico");
    const CMD_NEW_WINDOW: &[u8] = b"NEW_WINDOW";
    const CMD_NEW_INCOGNITO: &[u8] = b"NEW_INCOGNITO";
    const PIPE_READ_TIMEOUT_MS: u32 = 1000;
    const IPC_SPAWN_DEBOUNCE_MS: u64 = 200;

    pub struct SingleInstanceGuard {
        _mutex_handle: HANDLE,
        pipe_name: String,
        user_sid: String,
    }

    pub enum SingleInstanceOutcome {
        Primary(SingleInstanceGuard),
        Forwarded,
        FallbackStandalone,
    }

    // HANDLE is an opaque OS kernel handle safe to retain across threads for process lifetime.
    unsafe impl Send for SingleInstanceGuard {}
    unsafe impl Sync for SingleInstanceGuard {}

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            unsafe {
                if !self._mutex_handle.is_invalid() {
                    let _ = CloseHandle(self._mutex_handle);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn current_user_sid_string() -> Option<String> {
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return None;
            }
            let mut needed: u32 = 0;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
            if needed == 0 || needed > 4096 {
                let _ = CloseHandle(token);
                return None;
            }
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr() as *mut _),
                needed,
                &mut needed,
            );
            let _ = CloseHandle(token);
            if ok.is_err() {
                return None;
            }
            let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut sid_pwstr = PWSTR::null();
            if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr).is_err()
                || sid_pwstr.is_null()
            {
                return None;
            }
            let sid_str = sid_pwstr.to_string().ok();
            let _ = LocalFree(Some(HLOCAL(sid_pwstr.0 as *mut _)));
            sid_str.filter(|s| {
                s.starts_with("S-1-")
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || b == b'S' || b == b'-')
            })
        }
    }

    /// Allocates a strict current-user-SID-only Win32 SECURITY_DESCRIPTOR (`D:P(A;;GA;;;<SID>)`).
    /// Fails closed (returns `None`) if SDDL conversion fails. Caller must `LocalFree` the descriptor.
    unsafe fn build_user_only_sd(user_sid: &str) -> Option<PSECURITY_DESCRIPTOR> {
        let sddl_wide = to_wide_null(&format!("D:P(A;;GA;;;{})", user_sid));
        let mut sd = PSECURITY_DESCRIPTOR::default();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .is_ok()
            && !sd.0.is_null()
        {
            Some(sd)
        } else {
            None
        }
    }

    fn instance_names(user_sid: &str, app_data_dir: &Path) -> (String, String) {
        let seed = format!("{}|{}", user_sid, app_data_dir.to_string_lossy().to_lowercase());
        let digest = ring::digest::digest(&ring::digest::SHA256, seed.as_bytes());
        let tag = hex::encode(&digest.as_ref()[..8]);
        (
            format!("Local\\com.crown.browser.single_instance.{}", tag),
            format!("\\\\.\\pipe\\com.crown.browser.ipc.{}", tag),
        )
    }

    /// Acquires the per-user single-instance mutex with a strict current-user-SID DACL.
    /// - Returns `Forwarded` ONLY when an already-running primary instance acknowledged the token.
    /// - Returns `FallbackStandalone` on mutex error or unreachable pipe so Crown never dies silently.
    pub fn try_acquire_or_forward(
        app_data_dir: &Path,
        intent: LaunchIntent,
    ) -> SingleInstanceOutcome {
        let Some(user_sid) = current_user_sid_string() else {
            return SingleInstanceOutcome::FallbackStandalone;
        };
        let (mutex_name, pipe_name) = instance_names(&user_sid, app_data_dir);
        let wide_mutex = to_wide_null(&mutex_name);
        unsafe {
            let Some(sd) = build_user_only_sd(&user_sid) else {
                return SingleInstanceOutcome::FallbackStandalone;
            };
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let mutex_res = CreateMutexW(Some(&sa), false, PCWSTR(wide_mutex.as_ptr()));
            let _ = LocalFree(Some(HLOCAL(sd.0)));

            let Ok(handle) = mutex_res else {
                return SingleInstanceOutcome::FallbackStandalone;
            };
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                let token = match intent {
                    LaunchIntent::NewIncognito => CMD_NEW_INCOGNITO,
                    LaunchIntent::Default | LaunchIntent::NewWindow => CMD_NEW_WINDOW,
                };
                if send_pipe_command(&pipe_name, token) {
                    return SingleInstanceOutcome::Forwarded;
                }
                return SingleInstanceOutcome::FallbackStandalone;
            }
            SingleInstanceOutcome::Primary(SingleInstanceGuard {
                _mutex_handle: handle,
                pipe_name,
                user_sid,
            })
        }
    }

    fn send_pipe_command(pipe_name: &str, token: &[u8]) -> bool {
        let wide_pipe = to_wide_null(pipe_name);
        for _ in 0..10 {
            unsafe {
                // SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS prevents any pipe server from impersonating us.
                let res = CreateFileW(
                    PCWSTR(wide_pipe.as_ptr()),
                    FILE_GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                    None,
                );
                if let Ok(pipe) = res {
                    if pipe != INVALID_HANDLE_VALUE {
                        let mut written = 0u32;
                        let ok = WriteFile(pipe, Some(token), Some(&mut written), None).is_ok();
                        let _ = FlushFileBuffers(pipe);
                        let _ = CloseHandle(pipe);
                        if ok && written as usize == token.len() {
                            return true;
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Starts the single-instance Named Pipe listener:
    /// - Creates the pipe ONCE with `FILE_FLAG_FIRST_PIPE_INSTANCE` (defeats pipe squatting),
    ///   `PIPE_REJECT_REMOTE_CLIENTS`, `PIPE_TYPE_MESSAGE`, `nMaxInstances = 1`, and a mandatory
    ///   current-user-SID DACL (fails closed if SDDL fails).
    /// - Uses `FILE_FLAG_OVERLAPPED` + 1000 ms read timeout + `CancelIoEx` (defeats blocking-read DoS).
    /// - Enforces a 200 ms spawn debounce to prevent rapid window-spawn flooding.
    pub fn start_single_instance_listener<F>(guard: &SingleInstanceGuard, on_intent: F)
    where
        F: Fn(LaunchIntent) + Send + 'static,
    {
        let pipe_name = guard.pipe_name.clone();
        let user_sid = guard.user_sid.clone();
        std::thread::spawn(move || {
            let wide_pipe = to_wide_null(&pipe_name);
            unsafe {
                let Some(sd) = build_user_only_sd(&user_sid) else {
                    eprintln!("[Crown Shell] Refusing to create single-instance pipe without user DACL.");
                    return;
                };
                let sa = SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd.0,
                    bInheritHandle: false.into(),
                };

                let pipe = CreateNamedPipeW(
                    PCWSTR(wide_pipe.as_ptr()),
                    PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_MESSAGE
                        | PIPE_READMODE_MESSAGE
                        | PIPE_WAIT
                        | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    0,
                    64,
                    0,
                    Some(&sa),
                );
                let _ = LocalFree(Some(HLOCAL(sd.0)));

                if pipe == INVALID_HANDLE_VALUE {
                    eprintln!("[Crown Shell] Single-instance pipe creation refused or already squatted.");
                    return;
                }

                let Ok(event) = CreateEventW(None, true, false, PCWSTR::null()) else {
                    let _ = CloseHandle(pipe);
                    return;
                };

                let mut last_dispatch: Option<Instant> = None;

                loop {
                    let _ = ResetEvent(event);
                    let mut ov = OVERLAPPED {
                        hEvent: event,
                        ..Default::default()
                    };

                    let connected = match ConnectNamedPipe(pipe, Some(&mut ov)) {
                        Ok(()) => true,
                        Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                            if WaitForSingleObject(event, INFINITE) == WAIT_OBJECT_0 {
                                let mut dummy = 0u32;
                                GetOverlappedResult(pipe, &ov, &mut dummy, false).is_ok()
                            } else {
                                false
                            }
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(100));
                            false
                        }
                    };

                    if connected {
                        let _ = ResetEvent(event);
                        let mut read_ov = OVERLAPPED {
                            hEvent: event,
                            ..Default::default()
                        };
                        let mut buf = [0u8; 32];
                        let mut read_len = 0u32;
                        let read_ok = match ReadFile(pipe, Some(&mut buf), None, Some(&mut read_ov))
                        {
                            Ok(()) => GetOverlappedResult(pipe, &read_ov, &mut read_len, false).is_ok(),
                            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                                if WaitForSingleObject(event, PIPE_READ_TIMEOUT_MS) == WAIT_OBJECT_0 {
                                    GetOverlappedResult(pipe, &read_ov, &mut read_len, false).is_ok()
                                } else {
                                    let _ = CancelIoEx(pipe, Some(&read_ov));
                                    let _ = GetOverlappedResult(pipe, &read_ov, &mut read_len, true);
                                    false
                                }
                            }
                            Err(_) => false,
                        };

                        if read_ok {
                            let msg = &buf[..(read_len as usize).min(buf.len())];
                            let parsed_intent = if msg == CMD_NEW_INCOGNITO {
                                Some(LaunchIntent::NewIncognito)
                            } else if msg == CMD_NEW_WINDOW {
                                Some(LaunchIntent::NewWindow)
                            } else {
                                None
                            };
                            if let Some(intent) = parsed_intent {
                                let allow = last_dispatch
                                    .map(|t| t.elapsed() >= Duration::from_millis(IPC_SPAWN_DEBOUNCE_MS))
                                    .unwrap_or(true);
                                if allow {
                                    last_dispatch = Some(Instant::now());
                                    on_intent(intent);
                                }
                            }
                        }

                        let _ = DisconnectNamedPipe(pipe);
                    }
                }
            }
        });
    }

    fn ensure_incognito_icon_file(app_data_dir: &Path) -> Option<PathBuf> {
        let icons_dir = app_data_dir.join("icons");
        if let Ok(dmeta) = std::fs::symlink_metadata(&icons_dir) {
            if dmeta.file_type().is_symlink() || !dmeta.file_type().is_dir() {
                return None;
            }
        } else {
            std::fs::create_dir_all(&icons_dir).ok()?;
        }
        let ico_path = icons_dir.join("incognito.ico");
        if let Ok(meta) = std::fs::symlink_metadata(&ico_path) {
            if meta.file_type().is_symlink() {
                return None;
            }
            if meta.is_file()
                && meta.len() == INCOGNITO_ICO_BYTES.len() as u64
                && std::fs::read(&ico_path)
                    .map(|b| b.as_slice() == INCOGNITO_ICO_BYTES)
                    .unwrap_or(false)
            {
                return Some(ico_path);
            }
        }
        let mut rand_bytes = [0u8; 6];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut rand_bytes).ok()?;
        let tmp_path = ico_path.with_extension(format!("ico.{}.tmp", hex::encode(rand_bytes)));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .ok()?;
        if f.write_all(INCOGNITO_ICO_BYTES).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            return None;
        }
        drop(f);
        if std::fs::rename(&tmp_path, &ico_path).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            return None;
        }
        Some(ico_path)
    }

    unsafe fn build_jump_list_link(
        exe_path: &str,
        args: &str,
        title: &str,
        icon_path: &str,
        icon_index: i32,
    ) -> windows::core::Result<IShellLinkW> {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe_path))?;
        link.SetArguments(&HSTRING::from(args))?;
        link.SetDescription(&HSTRING::from(title))?;
        link.SetIconLocation(&HSTRING::from(icon_path), icon_index)?;
        let store: IPropertyStore = link.cast()?;
        let prop_val = PROPVARIANT::from(title);
        store.SetValue(&PKEY_Title, &prop_val)?;
        store.Commit()?;
        Ok(link)
    }

    /// Registers Windows Taskbar Jump List tasks ("New window" & "New Incognito window")
    /// bound to Crown's AppUserModelID (`com.crown.browser`) using the active `Crown.exe` path.
    pub fn register_windows_jump_list(app_data_dir: &Path) {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let exe_str = strip_windows_verbatim_prefix(&exe.to_string_lossy());
        let incog_icon_str = ensure_incognito_icon_file(app_data_dir)
            .map(|p| strip_windows_verbatim_prefix(&p.to_string_lossy()))
            .unwrap_or_else(|| exe_str.clone());

        unsafe {
            let com_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let should_uninit = com_hr.is_ok();

            let result: windows::core::Result<()> = (|| {
                let dest_list: ICustomDestinationList =
                    CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
                dest_list.SetAppID(&HSTRING::from(APP_USER_MODEL_ID))?;

                let mut min_slots = 0u32;
                let _removed: IObjectArray = dest_list.BeginList(&mut min_slots)?;

                let commit_res: windows::core::Result<()> = (|| {
                    let tasks: IObjectCollection =
                        CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;

                    let new_win = build_jump_list_link(
                        &exe_str,
                        "--new-window",
                        "New window",
                        &exe_str,
                        0,
                    )?;
                    tasks.AddObject(&new_win)?;

                    let new_incog = build_jump_list_link(
                        &exe_str,
                        "--incognito",
                        "New Incognito window",
                        &incog_icon_str,
                        0,
                    )?;
                    tasks.AddObject(&new_incog)?;

                    let tasks_array: IObjectArray = tasks.cast()?;
                    dest_list.AddUserTasks(&tasks_array)?;
                    dest_list.CommitList()?;
                    Ok(())
                })();

                if commit_res.is_err() {
                    let _ = dest_list.AbortList();
                }
                commit_res
            })();

            if let Err(err) = result {
                eprintln!("[Crown Shell] Taskbar Jump List registration skipped: {}", err);
            }

            if should_uninit {
                CoUninitialize();
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::{
    register_windows_jump_list, start_single_instance_listener, try_acquire_or_forward,
    SingleInstanceGuard, SingleInstanceOutcome,
};
