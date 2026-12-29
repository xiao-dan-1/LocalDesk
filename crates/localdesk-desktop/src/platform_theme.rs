#[cfg(not(windows))]
pub fn initialize() -> bool {
    false
}
#[cfg(not(windows))]
pub fn taskbar_dark(system_dark: bool) -> bool {
    system_dark
}
#[cfg(not(windows))]
pub fn tray_size() -> u32 {
    64
}

#[cfg(windows)]
pub use native::*;

#[cfg(windows)]
mod native {
    use windows::{
        core::{s, w, PCSTR, PCWSTR},
        Win32::{
            System::{
                LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
                Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
            },
            UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON},
        },
    };

    fn dark(key: PCWSTR) -> Option<bool> {
        let mut light = 1u32;
        let mut size = 4;
        // SAFETY: REG_DWORD is four bytes, pointers remain live throughout this call.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
                key,
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut light).cast()),
                Some(&mut size),
            )
        }
        .ok()
        .ok()?;
        Some(light == 0)
    }
    fn enable_menus() -> Option<()> {
        // SAFETY: RTL_OSVERSIONINFOW consists of five DWORDs and 128 WCHARs.
        // Only use the ordinal with the new ABI on Windows 10 1903 or later.
        unsafe {
            let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
            let version: unsafe extern "system" fn(*mut u32) -> i32 =
                std::mem::transmute(GetProcAddress(ntdll, s!("RtlGetVersion"))?);
            let mut info = [0u32; 69];
            info[0] = std::mem::size_of_val(&info) as u32;
            if version(info.as_mut_ptr()) != 0 || info[3] < 18362 {
                return None;
            }
            let module = LoadLibraryW(w!("uxtheme.dll")).ok()?;
            let mode: unsafe extern "system" fn(i32) -> i32 =
                std::mem::transmute(GetProcAddress(module, PCSTR(135usize as *const u8))?);
            let flush: unsafe extern "system" fn() =
                std::mem::transmute(GetProcAddress(module, PCSTR(136usize as *const u8))?);
            mode(1);
            flush();
        }
        Some(())
    }
    pub fn initialize() -> bool {
        let _ = enable_menus();
        dark(w!("AppsUseLightTheme")).unwrap_or(false)
    }
    pub fn taskbar_dark(system_dark: bool) -> bool {
        dark(w!("SystemUsesLightTheme")).unwrap_or(system_dark)
    }
    pub fn tray_size() -> u32 {
        // SAFETY: user32 is already linked. Both optional functions have fixed Win32 ABIs.
        let size = unsafe {
            let metric = SM_CXSMICON;
            let dynamic = GetModuleHandleW(w!("user32.dll")).ok().and_then(|module| {
                let dpi: unsafe extern "system" fn() -> u32 =
                    std::mem::transmute(GetProcAddress(module, s!("GetDpiForSystem"))?);
                let get: unsafe extern "system" fn(i32, u32) -> i32 =
                    std::mem::transmute(GetProcAddress(module, s!("GetSystemMetricsForDpi"))?);
                Some(get(metric.0, dpi()))
            });
            dynamic.unwrap_or_else(|| GetSystemMetrics(metric))
        };
        size.clamp(16, 128) as u32
    }
}
