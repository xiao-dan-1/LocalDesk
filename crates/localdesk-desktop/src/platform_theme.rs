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
                LibraryLoader::{ GetModuleHandleW, GetProcAddress, LoadLibraryExW,
                    LOAD_LIBRARY_SEARCH_SYSTEM32},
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
        #[repr(C)]
        struct RtlOsVersionInfoW {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform: u32,
            csd: [u16; 128],
        }
        const _: () = assert!(std::mem::size_of::<RtlOsVersionInfoW>() == 276);

        struct OwnedModule(windows::Win32::Foundation::HMODULE);
        impl Drop for OwnedModule {
            fn drop(&mut self) {
                // SAFETY: this HMODULE is owned by this guard and is released once.
                unsafe { let _ = windows::Win32::Foundation::FreeLibrary(self.0); }
            }
        }

        // SAFETY: the ABI and layout match the documented RTL_OSVERSIONINFOW type.
        // Only use the ordinal with the new ABI on Windows 10 1903 or later.
        unsafe {
            let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
            let version: unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32 =
                std::mem::transmute(GetProcAddress(ntdll, s!("RtlGetVersion"))?);
            let mut info = RtlOsVersionInfoW {
                size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
                major: 0,
                minor: 0,
                build: 0,
                platform: 0,
                csd: [0; 128],
            };
            if version(&mut info) != 0 || info.build < 18362 {
                return None;
            }
            let module = OwnedModule(LoadLibraryExW(
                w!("uxtheme.dll"),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            ).ok()?);
            let mode: unsafe extern "system" fn(i32) -> i32 =
                std::mem::transmute(GetProcAddress(module.0, PCSTR(135usize as *const u8))?);
            let flush: unsafe extern "system" fn() =
                std::mem::transmute(GetProcAddress(module.0, PCSTR(136usize as *const u8))?);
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
