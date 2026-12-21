//! Low-level keyboard hook and its dedicated Windows message thread.

use crate::{HookKeyAction, RawWinKeyEvent, WinKeyGrabState};
use anyhow::{anyhow, Context, Result};
use localdesk_proto::keymap::win_kbdll_to_hid;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HC_ACTION,
    KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER,
};

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThreadId() -> u32;
}

/// Swallowed key event produced by [`WindowsKeyGrabHook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrabbedKeyEvent {
    pub hid: u32,
    pub pressed: bool,
}

struct HookThreadCtx {
    viewer_hwnd: isize,
    active: Arc<AtomicBool>,
    release_needed: Arc<AtomicBool>,
    tx: mpsc::SyncSender<GrabbedKeyEvent>,
    wake_notify: Arc<dyn Fn() + Send + Sync>,
    state: WinKeyGrabState,
}

thread_local! {
    static HOOK_CTX: RefCell<Option<HookThreadCtx>> = const { RefCell::new(None) };
}

unsafe extern "system" fn ll_keyboard_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code != HC_ACTION as i32 {
        // SAFETY: Forwarding non-`HC_ACTION` hook notifications unchanged per Win32 `LowLevelKeyboardProc` contract.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let pressed = match wparam.0 as u32 {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        // SAFETY: Passing through unhandled message types unchanged per Win32 hook contract.
        _ => return unsafe { CallNextHookEx(None, code, wparam, lparam) },
    };

    let kb_ptr = lparam.0 as *const KBDLLHOOKSTRUCT;
    if kb_ptr.is_null() {
        // SAFETY: `kb_ptr` is null; forward to the next hook in chain.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: For `HC_ACTION`, Win32 guarantees `lparam` points to a valid `KBDLLHOOKSTRUCT`.
    let kb = unsafe { *kb_ptr };

    let action = HOOK_CTX.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else {
            return HookKeyAction::PassThrough;
        };
        let Some(ctx) = slot.as_mut() else {
            return HookKeyAction::PassThrough;
        };
        if !ctx.active.load(Ordering::Acquire) {
            return HookKeyAction::PassThrough;
        }

        // SAFETY: `GetForegroundWindow` is safe to query from the hook thread to scope grabs to the viewer HWND.
        let fg_ok = unsafe { GetForegroundWindow() }.0 as isize == ctx.viewer_hwnd;
        let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
        let alt_down = (kb.flags.0 & LLKHF_ALTDOWN.0) != 0;
        let scan = kb.scanCode as u16;
        let hid = win_kbdll_to_hid(kb.vkCode, scan, extended);

        let decision = ctx.state.handle_event(
            fg_ok,
            RawWinKeyEvent {
                vk_code: kb.vkCode,
                scan_code: scan,
                alt_down,
                pressed,
                hid,
            },
        );

        match decision {
            HookKeyAction::SwallowAndForward { hid, pressed } => {
                let _ = ctx.tx.try_send(GrabbedKeyEvent { hid, pressed });
                (ctx.wake_notify)();
            }
            HookKeyAction::PassThroughAndRelease => {
                ctx.release_needed.store(true, Ordering::Release);
                (ctx.wake_notify)();
            }
            HookKeyAction::PassThrough | HookKeyAction::SwallowSilent => {}
        }
        decision
    });

    match action {
        HookKeyAction::SwallowAndForward { .. } | HookKeyAction::SwallowSilent => LRESULT(1),
        HookKeyAction::PassThrough | HookKeyAction::PassThroughAndRelease => {
            // SAFETY: Forwarding non-swallowed keyboard events down the Win32 hook chain.
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
    }
}

/// Foreground-scoped `WH_KEYBOARD_LL` hook running on a dedicated Win32 message-pump
/// thread so Windows `Win`/`Super` and shell shortcuts can be intercepted cleanly while
/// Viewer Keyboard Grab is active.
pub struct WindowsKeyGrabHook {
    active: Arc<AtomicBool>,
    release_needed: Arc<AtomicBool>,
    rx: mpsc::Receiver<GrabbedKeyEvent>,
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl WindowsKeyGrabHook {
    pub fn start(
        viewer_hwnd: isize,
        wake_notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let active = Arc::new(AtomicBool::new(true));
        let release_needed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel::<GrabbedKeyEvent>(256);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32>>(1);

        let active_t = Arc::clone(&active);
        let rel_t = Arc::clone(&release_needed);
        let handle = thread::Builder::new()
            .name("localdesk-win-keygrab".to_string())
            .spawn(move || {
                let mut msg = MSG::default();
                unsafe {
                    // Ensure the Win32 thread message queue exists before publishing thread_id
                    // so an immediate PostThreadMessageW(WM_QUIT) never fails with ERROR_INVALID_THREAD_ID.
                    let _ = PeekMessageW(&mut msg, HWND::default(), WM_USER, WM_USER, PM_NOREMOVE);
                }

                HOOK_CTX.with(|cell| {
                    *cell.borrow_mut() = Some(HookThreadCtx {
                        viewer_hwnd,
                        active: active_t,
                        release_needed: rel_t,
                        tx,
                        wake_notify,
                        state: WinKeyGrabState::new(),
                    });
                });

                let hhook = match unsafe {
                    SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(ll_keyboard_hook_proc),
                        HINSTANCE::default(),
                        0,
                    )
                } {
                    Ok(h) => h,
                    Err(err) => {
                        HOOK_CTX.with(|cell| {
                            *cell.borrow_mut() = None;
                        });
                        let _ = ready_tx.send(Err(anyhow!("SetWindowsHookExW failed: {err}")));
                        return;
                    }
                };

                let tid = unsafe { GetCurrentThreadId() };
                let _ = ready_tx.send(Ok(tid));

                unsafe {
                    while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(hhook);
                }

                HOOK_CTX.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            })
            .context("spawn Windows key-grab thread")?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                active,
                release_needed,
                rx,
                thread_id,
                join_handle: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(anyhow!("Windows key-grab thread exited before hook setup"))
            }
        }
    }

    /// Drains pending swallowed key events and returns `true` if foreground focus left the
    /// Viewer while grabbed keys were active (requiring remote `ReleaseAll`).
    pub fn drain_events(&self, out: &mut Vec<GrabbedKeyEvent>) -> bool {
        for ev in self.rx.try_iter() {
            out.push(ev);
        }
        self.release_needed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for WindowsKeyGrabHook {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}
