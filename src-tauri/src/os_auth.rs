// Crown Browser — Cross-Platform Native OS User Verification
// Prompts the operating system's native user authentication dialog (Windows Hello /
// Windows account password with TokenUser SID match, macOS Touch ID / login password,
// Linux Polkit password) before allowing sensitive vault operations.

#[cfg(target_os = "windows")]
mod platform {
    use windows::core::{HSTRING, PCWSTR, PWSTR};
    use windows::Security::Credentials::UI::{
        UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
    };
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
    use windows::Win32::Security::Credentials::{
        CredUnPackAuthenticationBufferW, CredUIPromptForWindowsCredentialsW, CREDUI_INFOW,
        CREDUIWIN_ENUMERATE_CURRENT_USER, CREDUIWIN_GENERIC, CRED_PACK_FLAGS,
    };
    use windows::Win32::Security::{
        EqualSid, GetTokenInformation, LogonUserW, TokenUser, LOGON32_LOGON_NETWORK,
        LOGON32_PROVIDER_DEFAULT, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
    use zeroize::{Zeroize, Zeroizing};

    fn try_windows_hello(reason: &str, hwnd_opt: Option<isize>) -> Result<bool, String> {
        let availability = UserConsentVerifier::CheckAvailabilityAsync()
            .map_err(|e| format!("Windows Hello check failed: {}", e))?
            .join()
            .map_err(|e| format!("Windows Hello availability error: {}", e))?;

        if availability != UserConsentVerifierAvailability::Available {
            return Ok(false);
        }

        let msg = HSTRING::from(reason);
        let result = if let Some(raw_hwnd) = hwnd_opt.filter(|&h| h != 0) {
            let interop: Result<IUserConsentVerifierInterop, _> =
                windows::core::factory::<UserConsentVerifier, IUserConsentVerifierInterop>();
            match interop {
                Ok(factory) => {
                    let op: windows_future::IAsyncOperation<UserConsentVerificationResult> = unsafe {
                        factory
                            .RequestVerificationForWindowAsync(
                                HWND(raw_hwnd as *mut core::ffi::c_void),
                                &msg,
                            )
                            .map_err(|e| format!("Windows Hello dialog error: {}", e))?
                    };
                    op.join()
                        .map_err(|e| format!("Windows Hello verification error: {}", e))?
                }
                Err(_) => UserConsentVerifier::RequestVerificationAsync(&msg)
                    .map_err(|e| format!("Windows Hello prompt failed: {}", e))?
                    .join()
                    .map_err(|e| format!("Windows Hello result error: {}", e))?,
            }
        } else {
            UserConsentVerifier::RequestVerificationAsync(&msg)
                .map_err(|e| format!("Windows Hello prompt failed: {}", e))?
                .join()
                .map_err(|e| format!("Windows Hello result error: {}", e))?
        };

        if result == UserConsentVerificationResult::Verified {
            Ok(true)
        } else {
            Err("Windows Hello authentication was cancelled or failed.".to_string())
        }
    }

    fn read_token_user_buffer(token: HANDLE) -> Result<Vec<u8>, String> {
        let mut needed: u32 = 0;
        unsafe {
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        }
        if needed == 0 {
            return Err("Unable to query Windows token user information".to_string());
        }
        let mut buf = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                needed,
                &mut needed,
            )
            .map_err(|e| format!("GetTokenInformation failed: {}", e))?;
        }
        Ok(buf)
    }

    fn verify_token_matches_current_user(logon_token: HANDLE) -> Result<(), String> {
        let mut proc_token = HANDLE::default();
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut proc_token)
                .map_err(|e| format!("OpenProcessToken failed: {}", e))?;
        }
        let proc_buf = read_token_user_buffer(proc_token);
        unsafe {
            let _ = CloseHandle(proc_token);
        }
        let proc_buf = proc_buf?;
        let logon_buf = read_token_user_buffer(logon_token)?;

        let proc_user = unsafe { &*(proc_buf.as_ptr() as *const TOKEN_USER) };
        let logon_user = unsafe { &*(logon_buf.as_ptr() as *const TOKEN_USER) };
        let matched = unsafe { EqualSid(proc_user.User.Sid, logon_user.User.Sid).is_ok() };
        if matched {
            Ok(())
        } else {
            Err("Credentials must belong to the currently signed-in Windows user.".to_string())
        }
    }

    fn verify_with_credui(reason: &str, hwnd_opt: Option<isize>) -> Result<(), String> {
        let caption_w: Vec<u16> = "Crown Password Manager\0".encode_utf16().collect();
        let message_w: Vec<u16> = format!("{}\0", reason).encode_utf16().collect();

        let ui_info = CREDUI_INFOW {
            cbSize: std::mem::size_of::<CREDUI_INFOW>() as u32,
            hwndParent: hwnd_opt
                .filter(|&h| h != 0)
                .map(|h| HWND(h as *mut core::ffi::c_void))
                .unwrap_or_default(),
            pszMessageText: PCWSTR(message_w.as_ptr()),
            pszCaptionText: PCWSTR(caption_w.as_ptr()),
            hbmBanner: Default::default(),
        };

        let mut auth_pkg: u32 = 0;
        let mut out_buf: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut out_buf_size: u32 = 0;

        let err = unsafe {
            CredUIPromptForWindowsCredentialsW(
                Some(&ui_info),
                0,
                &mut auth_pkg,
                None,
                0,
                &mut out_buf,
                &mut out_buf_size,
                None,
                CREDUIWIN_GENERIC | CREDUIWIN_ENUMERATE_CURRENT_USER,
            )
        };

        if err != 0 || out_buf.is_null() || out_buf_size == 0 {
            if !out_buf.is_null() {
                unsafe {
                    let slice =
                        std::slice::from_raw_parts_mut(out_buf as *mut u8, out_buf_size as usize);
                    slice.zeroize();
                    windows::Win32::System::Com::CoTaskMemFree(Some(out_buf));
                }
            }
            return Err("OS authentication was cancelled.".to_string());
        }

        let mut user_buf = Zeroizing::new(vec![0u16; 512]);
        let mut domain_buf = Zeroizing::new(vec![0u16; 512]);
        let mut pass_buf = Zeroizing::new(vec![0u16; 512]);
        let mut user_len = user_buf.len() as u32;
        let mut domain_len = domain_buf.len() as u32;
        let mut pass_len = pass_buf.len() as u32;

        let unpack_res = unsafe {
            let res = CredUnPackAuthenticationBufferW(
                CRED_PACK_FLAGS(0),
                out_buf,
                out_buf_size,
                Some(PWSTR(user_buf.as_mut_ptr())),
                &mut user_len,
                Some(PWSTR(domain_buf.as_mut_ptr())),
                Some(&mut domain_len),
                Some(PWSTR(pass_buf.as_mut_ptr())),
                &mut pass_len,
            );
            let raw_slice =
                std::slice::from_raw_parts_mut(out_buf as *mut u8, out_buf_size as usize);
            raw_slice.zeroize();
            windows::Win32::System::Com::CoTaskMemFree(Some(out_buf));
            res
        };

        if unpack_res.is_err() {
            return Err("Unable to verify Windows credentials.".to_string());
        }

        let domain_ptr = if domain_buf[0] == 0 {
            PCWSTR::null()
        } else {
            PCWSTR(domain_buf.as_ptr())
        };

        let mut token = HANDLE::default();
        let logon_res = unsafe {
            LogonUserW(
                PCWSTR(user_buf.as_ptr()),
                domain_ptr,
                PCWSTR(pass_buf.as_ptr()),
                LOGON32_LOGON_NETWORK,
                LOGON32_PROVIDER_DEFAULT,
                &mut token,
            )
        };

        if logon_res.is_ok() {
            let sid_check = verify_token_matches_current_user(token);
            if !token.is_invalid() {
                unsafe {
                    let _ = CloseHandle(token);
                }
            }
            sid_check
        } else {
            Err("Windows password verification failed.".to_string())
        }
    }

    pub fn verify_user_native(reason: &str, hwnd_opt: Option<isize>) -> Result<(), String> {
        let com_inited = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
        let result = match try_windows_hello(reason, hwnd_opt) {
            Ok(true) => Ok(()),
            Ok(false) => verify_with_credui(reason, hwnd_opt),
            Err(e) => Err(e),
        };
        if com_inited {
            unsafe {
                CoUninitialize();
            }
        }
        result
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::CString;
    use std::os::raw::c_char;

    extern "C" {
        fn crown_macos_verify_user(reason_utf8: *const c_char) -> i32;
    }

    pub fn verify_user_native(reason: &str, _hwnd_opt: Option<isize>) -> Result<(), String> {
        let c_reason = CString::new(reason)
            .unwrap_or_else(|_| CString::new("Authenticate to access Crown Password Manager").unwrap());
        let rc = unsafe { crown_macos_verify_user(c_reason.as_ptr()) };
        if rc == 1 {
            Ok(())
        } else {
            Err("macOS authentication was cancelled or failed.".to_string())
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn read_process_start_time_and_uid() -> Result<(u64, u32), String> {
        let stat = fs::read_to_string("/proc/self/stat")
            .map_err(|_| "Unable to read /proc/self/stat for Polkit verification".to_string())?;
        let close_paren = stat
            .rfind(')')
            .ok_or_else(|| "Malformed /proc/self/stat".to_string())?;
        let fields: Vec<&str> = stat[close_paren + 2..].split_whitespace().collect();
        // Field 22 in /proc/self/stat is index 19 after comm
        let start_time = fields
            .get(19)
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| "Unable to parse process start time".to_string())?;

        let status_txt = fs::read_to_string("/proc/self/status")
            .map_err(|_| "Unable to read /proc/self/status for UID".to_string())?;
        let uid = status_txt
            .lines()
            .find_map(|line| {
                line.strip_prefix("Uid:")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|u| u.parse::<u32>().ok())
            })
            .ok_or_else(|| "Unable to parse current UID".to_string())?;

        Ok((start_time, uid))
    }

    pub fn verify_user_native(_reason: &str, _hwnd_opt: Option<isize>) -> Result<(), String> {
        let pkcheck_bin = if Path::new("/usr/bin/pkcheck").exists() {
            "/usr/bin/pkcheck"
        } else if Path::new("/bin/pkcheck").exists() {
            "/bin/pkcheck"
        } else {
            return Err("OS authentication requires Polkit (/usr/bin/pkcheck) on Linux.".to_string());
        };
        let pid = std::process::id();
        let (start_time, uid) = read_process_start_time_and_uid()?;
        let proc_spec = format!("{},{},{}", pid, start_time, uid);
        let status = Command::new(pkcheck_bin)
            .args([
                "--action-id",
                "org.freedesktop.policykit.exec",
                "--process",
                &proc_spec,
                "--allow-user-interaction",
            ])
            .status()
            .map_err(|_| "Unable to invoke /usr/bin/pkcheck on Linux.".to_string())?;

        if status.success() {
            Ok(())
        } else {
            Err("Linux OS authentication was cancelled or failed.".to_string())
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
mod platform {
    pub fn verify_user_native(_reason: &str, _hwnd_opt: Option<isize>) -> Result<(), String> {
        Err("OS user authentication is not supported on this platform.".to_string())
    }
}

pub fn verify_user(reason: &str, hwnd_opt: Option<isize>) -> Result<(), String> {
    let clean_reason = reason.trim();
    let prompt = if clean_reason.is_empty() {
        "Confirm your identity to access Crown Password Manager"
    } else {
        clean_reason
    };
    platform::verify_user_native(prompt, hwnd_opt)
}
