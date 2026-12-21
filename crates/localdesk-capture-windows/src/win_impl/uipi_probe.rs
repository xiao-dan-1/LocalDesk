//! Process integrity and interactive desktop probes backed by Win32 handles.

use super::utf16_cstr;
use crate::{
    InputDesktopProbe, TargetProcessPrivilege, WindowPrivilegeObservation, WindowsDoctorReport,
    WindowsIntegrityLevel,
};
use std::mem::size_of;
use std::ptr;
use windows::core::PWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ACCESS_DENIED, HANDLE, HWND, WIN32_ERROR,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
    DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedDesktop(HDESK);

impl Drop for OwnedDesktop {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseDesktop(self.0);
            }
        }
    }
}

fn read_token_integrity_level(token: HANDLE) -> Option<WindowsIntegrityLevel> {
    let mut needed = 0u32;
    unsafe {
        let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
    }
    if needed < size_of::<TOKEN_MANDATORY_LABEL>() as u32 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    };
    if ok.is_err() {
        return None;
    }
    let label = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()) };
    let sid = label.Label.Sid;
    if sid.0.is_null() {
        return None;
    }
    let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
    if count_ptr.is_null() {
        return None;
    }
    let count = unsafe { *count_ptr };
    if count == 0 {
        return None;
    }
    let rid_ptr = unsafe { GetSidSubAuthority(sid, (count - 1) as u32) };
    if rid_ptr.is_null() {
        return None;
    }
    Some(WindowsIntegrityLevel(unsafe { *rid_ptr }))
}

/// Returns the Mandatory Integrity Level of the current Windows process.
pub fn current_process_integrity_level() -> Option<WindowsIntegrityLevel> {
    let mut token = HANDLE::default();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok.is_err() {
        return None;
    }
    let _guard = OwnedHandle(token);
    read_token_integrity_level(token)
}

/// Probes whether the current interactive input desktop is `Default` or a Secure Desktop.
pub fn probe_input_desktop() -> InputDesktopProbe {
    unsafe { SetLastError(WIN32_ERROR(0)) };
    let desk = match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
    {
        Ok(h) => h,
        Err(_) => {
            let err = unsafe { GetLastError().0 };
            return if err == ERROR_ACCESS_DENIED.0 {
                InputDesktopProbe::AccessDenied
            } else {
                InputDesktopProbe::Failed(err)
            };
        }
    };
    let _guard = OwnedDesktop(desk);
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    unsafe { SetLastError(WIN32_ERROR(0)) };
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * size_of::<u16>()) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_err() {
        let err = unsafe { GetLastError().0 };
        return if err == ERROR_ACCESS_DENIED.0 {
            InputDesktopProbe::AccessDenied
        } else {
            InputDesktopProbe::Failed(err)
        };
    }
    let name = utf16_cstr(&buf);
    if name.eq_ignore_ascii_case("Default") {
        InputDesktopProbe::DefaultDesktop
    } else {
        InputDesktopProbe::NonDefaultDesktop(name)
    }
}

fn query_process_basename(hproc: HANDLE) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            hproc,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    if ok.is_err() || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    let base = full
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&full)
        .trim()
        .to_string();
    (!base.is_empty()).then_some(base)
}

pub(super) fn inspect_window_privilege(hwnd: HWND) -> Option<(u32, WindowPrivilegeObservation)> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    unsafe { SetLastError(WIN32_ERROR(0)) };
    let hproc = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => h,
        Err(_) => {
            let err = unsafe { GetLastError().0 };
            return if err == ERROR_ACCESS_DENIED.0 {
                Some((
                    pid,
                    WindowPrivilegeObservation {
                        process_name: None,
                        privilege: TargetProcessPrivilege::AccessDenied,
                    },
                ))
            } else {
                None
            };
        }
    };
    let _proc_guard = OwnedHandle(hproc);
    let process_name = query_process_basename(hproc);
    let mut token = HANDLE::default();
    unsafe { SetLastError(WIN32_ERROR(0)) };
    let tok_ok = unsafe { OpenProcessToken(hproc, TOKEN_QUERY, &mut token) };
    if tok_ok.is_err() {
        let err = unsafe { GetLastError().0 };
        let privilege = if err == ERROR_ACCESS_DENIED.0 {
            TargetProcessPrivilege::AccessDenied
        } else {
            TargetProcessPrivilege::Unavailable
        };
        return Some((
            pid,
            WindowPrivilegeObservation {
                process_name,
                privilege,
            },
        ));
    }
    let _tok_guard = OwnedHandle(token);
    let privilege = match read_token_integrity_level(token) {
        Some(il) => TargetProcessPrivilege::Known(il),
        None => TargetProcessPrivilege::Unavailable,
    };
    Some((
        pid,
        WindowPrivilegeObservation {
            process_name,
            privilege,
        },
    ))
}

/// Inspects Windows Host integrity level and input desktop readiness for `localdesk doctor`.
pub fn inspect_windows_host_readiness() -> WindowsDoctorReport {
    WindowsDoctorReport {
        integrity_level: current_process_integrity_level(),
        input_desktop: probe_input_desktop(),
    }
}
