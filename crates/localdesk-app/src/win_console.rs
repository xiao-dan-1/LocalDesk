use anyhow::{bail, Result};

const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
const INVALID_HANDLE_VALUE: isize = -1;

const ENABLE_ECHO_INPUT: u32 = 0x0004;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(n_std_handle: u32) -> isize;
    fn GetConsoleMode(h_console_handle: isize, lp_mode: *mut u32) -> i32;
    fn SetConsoleMode(h_console_handle: isize, dw_mode: u32) -> i32;
}

fn disable_quick_edit_on_stdin() {
    // SAFETY: `GetStdHandle` returns a process-owned console handle (or 0/-1 when detached),
    // and `mode` points to a valid stack `u32`.
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        if handle == 0 || handle == INVALID_HANDLE_VALUE {
            return;
        }
        let mut mode: u32 = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return;
        }
        let next = (mode & !ENABLE_QUICK_EDIT_MODE) | ENABLE_EXTENDED_FLAGS;
        if next != mode {
            let _ = SetConsoleMode(handle, next);
        }
    }
}

fn enable_vt_on_handle(std_handle: u32) -> bool {
    // SAFETY: `std_handle` is a standard Windows console handle selector and `mode` is valid.
    unsafe {
        let handle = GetStdHandle(std_handle);
        if handle == 0 || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut mode: u32 = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        if (mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0 {
            return true;
        }
        SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

/// Disables QuickEdit mode on stdin (preventing console clicks from stalling log/event loops)
/// and enables ANSI virtual-terminal processing on stderr/stdout.
pub(crate) fn enable_ansi_and_disable_quick_edit() -> bool {
    disable_quick_edit_on_stdin();
    let _ = enable_vt_on_handle(STD_ERROR_HANDLE);
    enable_vt_on_handle(STD_OUTPUT_HANDLE)
}

/// RAII guard that disables Windows console stdin echo for secret prompts and restores it on drop.
pub(crate) struct ConsoleEchoGuard {
    handle: isize,
    orig_mode: u32,
}

impl ConsoleEchoGuard {
    pub(crate) fn disable() -> Result<Self> {
        // SAFETY: Queries and updates the console input mode of `STD_INPUT_HANDLE` when attached.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle == 0 || handle == INVALID_HANDLE_VALUE {
            bail!("failed to acquire Windows console stdin handle");
        }
        let mut orig_mode = 0u32;
        if unsafe { GetConsoleMode(handle, &mut orig_mode) } == 0 {
            bail!("GetConsoleMode failed on stdin");
        }
        if unsafe { SetConsoleMode(handle, orig_mode & !ENABLE_ECHO_INPUT) } == 0 {
            bail!("SetConsoleMode failed to mask console echo");
        }
        Ok(Self { handle, orig_mode })
    }
}

impl Drop for ConsoleEchoGuard {
    fn drop(&mut self) {
        // SAFETY: Restores the original console mode captured when `Self::disable` succeeded.
        unsafe {
            let _ = SetConsoleMode(self.handle, self.orig_mode);
        }
    }
}
