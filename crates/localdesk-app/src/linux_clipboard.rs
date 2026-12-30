use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CStr, CString};
use std::io::{Read as _, Write as _};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_media::decode_image_to_png;
use localdesk_proto::{
    is_valid_png_header, should_prefer_clipboard_image_over_text, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_CLIPBOARD_TEXT_BYTES,
};
use tracing::{debug, info, warn};

const RTLD_LAZY: c_int = 0x1;
const RTLD_LOCAL: c_int = 0x0;
const POLLIN: i16 = 0x0001;

const PROPERTY_NOTIFY: c_int = 28;
const SELECTION_CLEAR: c_int = 29;
const SELECTION_REQUEST: c_int = 30;
const SELECTION_NOTIFY: c_int = 31;
const PROPERTY_NEW_VALUE: c_int = 0;
const PROPERTY_DELETE: c_int = 1;
const PROPERTY_CHANGE_MASK: c_long = 1 << 22;
const PROP_MODE_REPLACE: c_int = 0;
const PROP_MODE_APPEND: c_int = 2;
const ANY_PROPERTY_TYPE: Atom = 0;
const XA_ATOM: Atom = 4;
const XA_INTEGER: Atom = 19;
const XA_STRING: Atom = 31;
const XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK: c_ulong = 1;
const XFIXES_SELECTION_NOTIFY: c_int = 0;

const SUPPORTED_IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/bmp",
    "image/x-bmp",
    "image/x-ms-bmp",
    "image/jpeg",
    "image/jpg",
    "image/webp",
];

type Atom = c_ulong;
type Window = c_ulong;
type Time = c_ulong;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct XAnyEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    window: Window,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct XPropertyEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    window: Window,
    atom: Atom,
    time: Time,
    state: c_int,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct XSelectionClearEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    window: Window,
    selection: Atom,
    time: Time,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct XSelectionRequestEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    owner: Window,
    requestor: Window,
    selection: Atom,
    target: Atom,
    property: Atom,
    time: Time,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct XSelectionEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    requestor: Window,
    selection: Atom,
    target: Atom,
    property: Atom,
    time: Time,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct XFixesSelectionNotifyEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut c_void,
    window: Window,
    subtype: c_int,
    owner: Window,
    selection: Atom,
    timestamp: Time,
    selection_timestamp: Time,
}

#[repr(C)]
#[derive(Copy, Clone)]
union XEvent {
    type_: c_int,
    any: XAnyEvent,
    property: XPropertyEvent,
    selection_clear: XSelectionClearEvent,
    selection_request: XSelectionRequestEvent,
    selection: XSelectionEvent,
    xfixes_selection: XFixesSelectionNotifyEvent,
    pad: [c_long; 24],
}

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

macro_rules! load_sym {
    ($lib:expr, $name:literal, $ty:ty) => {{
        let ptr = unsafe { dlsym($lib, $name.as_ptr()) };
        if ptr.is_null() {
            bail!("missing symbol {}", $name.to_string_lossy());
        }
        unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) }
    }};
}

struct X11Fns {
    lib_x11: *mut c_void,
    lib_xfixes: *mut c_void,
    x_open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    x_close_display: unsafe extern "C" fn(*mut c_void) -> c_int,
    x_connection_number: unsafe extern "C" fn(*mut c_void) -> c_int,
    x_default_screen: unsafe extern "C" fn(*mut c_void) -> c_int,
    x_root_window: unsafe extern "C" fn(*mut c_void, c_int) -> Window,
    x_create_simple_window:
        unsafe extern "C" fn(*mut c_void, Window, c_int, c_int, c_uint, c_uint, c_uint, c_ulong, c_ulong) -> Window,
    x_destroy_window: unsafe extern "C" fn(*mut c_void, Window) -> c_int,
    x_select_input: unsafe extern "C" fn(*mut c_void, Window, c_long) -> c_int,
    x_intern_atom: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> Atom,
    x_get_atom_name: unsafe extern "C" fn(*mut c_void, Atom) -> *mut c_char,
    x_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    x_flush: unsafe extern "C" fn(*mut c_void) -> c_int,
    x_pending: unsafe extern "C" fn(*mut c_void) -> c_int,
    x_next_event: unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int,
    x_get_selection_owner: unsafe extern "C" fn(*mut c_void, Atom) -> Window,
    x_set_selection_owner: unsafe extern "C" fn(*mut c_void, Atom, Window, Time) -> c_int,
    x_convert_selection: unsafe extern "C" fn(*mut c_void, Atom, Atom, Atom, Window, Time) -> c_int,
    x_send_event: unsafe extern "C" fn(*mut c_void, Window, c_int, c_long, *mut XEvent) -> c_int,
    x_change_property:
        unsafe extern "C" fn(*mut c_void, Window, Atom, Atom, c_int, c_int, *const u8, c_int) -> c_int,
    x_get_window_property: unsafe extern "C" fn(
        *mut c_void,
        Window,
        Atom,
        c_long,
        c_long,
        c_int,
        Atom,
        *mut Atom,
        *mut c_int,
        *mut c_ulong,
        *mut c_ulong,
        *mut *mut u8,
    ) -> c_int,
    x_delete_property: unsafe extern "C" fn(*mut c_void, Window, Atom) -> c_int,
    x_max_request_size: unsafe extern "C" fn(*mut c_void) -> c_long,
    x_extended_max_request_size: Option<unsafe extern "C" fn(*mut c_void) -> c_long>,
    xfixes_query_extension: Option<unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int>,
    xfixes_select_selection_input: Option<unsafe extern "C" fn(*mut c_void, Window, Atom, c_ulong)>,
}

impl X11Fns {
    fn load() -> Result<Self> {
        let lib_x11 = unsafe { dlopen(c"libX11.so.6".as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
        if lib_x11.is_null() {
            bail!("dlopen(libX11.so.6) failed");
        }
        let lib_xfixes = unsafe { dlopen(c"libXfixes.so.3".as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
        let res = (|| -> Result<Self> {
            let x_extended_max_request_size = unsafe {
                let p = dlsym(lib_x11, c"XExtendedMaxRequestSize".as_ptr());
                (!p.is_null())
                    .then(|| std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> c_long>(p))
            };
            let (xfixes_query_extension, xfixes_select_selection_input) = if !lib_xfixes.is_null() {
                unsafe {
                    let q = dlsym(lib_xfixes, c"XFixesQueryExtension".as_ptr());
                    let s = dlsym(lib_xfixes, c"XFixesSelectSelectionInput".as_ptr());
                    if !q.is_null() && !s.is_null() {
                        (
                            Some(std::mem::transmute::<
                                *mut c_void,
                                unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int,
                            >(q)),
                            Some(std::mem::transmute::<
                                *mut c_void,
                                unsafe extern "C" fn(*mut c_void, Window, Atom, c_ulong),
                            >(s)),
                        )
                    } else {
                        (None, None)
                    }
                }
            } else {
                (None, None)
            };

            Ok(Self {
                lib_x11,
                lib_xfixes,
                x_open_display: load_sym!(
                    lib_x11,
                    c"XOpenDisplay",
                    unsafe extern "C" fn(*const c_char) -> *mut c_void
                ),
                x_close_display: load_sym!(
                    lib_x11,
                    c"XCloseDisplay",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                x_connection_number: load_sym!(
                    lib_x11,
                    c"XConnectionNumber",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                x_default_screen: load_sym!(
                    lib_x11,
                    c"XDefaultScreen",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                x_root_window: load_sym!(
                    lib_x11,
                    c"XRootWindow",
                    unsafe extern "C" fn(*mut c_void, c_int) -> Window
                ),
                x_create_simple_window: load_sym!(
                    lib_x11,
                    c"XCreateSimpleWindow",
                    unsafe extern "C" fn(*mut c_void, Window, c_int, c_int, c_uint, c_uint, c_uint, c_ulong, c_ulong) -> Window
                ),
                x_destroy_window: load_sym!(
                    lib_x11,
                    c"XDestroyWindow",
                    unsafe extern "C" fn(*mut c_void, Window) -> c_int
                ),
                x_select_input: load_sym!(
                    lib_x11,
                    c"XSelectInput",
                    unsafe extern "C" fn(*mut c_void, Window, c_long) -> c_int
                ),
                x_intern_atom: load_sym!(
                    lib_x11,
                    c"XInternAtom",
                    unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> Atom
                ),
                x_get_atom_name: load_sym!(
                    lib_x11,
                    c"XGetAtomName",
                    unsafe extern "C" fn(*mut c_void, Atom) -> *mut c_char
                ),
                x_free: load_sym!(
                    lib_x11,
                    c"XFree",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                x_flush: load_sym!(
                    lib_x11,
                    c"XFlush",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                x_pending: load_sym!(
                    lib_x11,
                    c"XPending",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                x_next_event: load_sym!(
                    lib_x11,
                    c"XNextEvent",
                    unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int
                ),
                x_get_selection_owner: load_sym!(
                    lib_x11,
                    c"XGetSelectionOwner",
                    unsafe extern "C" fn(*mut c_void, Atom) -> Window
                ),
                x_set_selection_owner: load_sym!(
                    lib_x11,
                    c"XSetSelectionOwner",
                    unsafe extern "C" fn(*mut c_void, Atom, Window, Time) -> c_int
                ),
                x_convert_selection: load_sym!(
                    lib_x11,
                    c"XConvertSelection",
                    unsafe extern "C" fn(*mut c_void, Atom, Atom, Atom, Window, Time) -> c_int
                ),
                x_send_event: load_sym!(
                    lib_x11,
                    c"XSendEvent",
                    unsafe extern "C" fn(*mut c_void, Window, c_int, c_long, *mut XEvent) -> c_int
                ),
                x_change_property: load_sym!(
                    lib_x11,
                    c"XChangeProperty",
                    unsafe extern "C" fn(*mut c_void, Window, Atom, Atom, c_int, c_int, *const u8, c_int) -> c_int
                ),
                x_get_window_property: load_sym!(
                    lib_x11,
                    c"XGetWindowProperty",
                    unsafe extern "C" fn(
                        *mut c_void,
                        Window,
                        Atom,
                        c_long,
                        c_long,
                        c_int,
                        Atom,
                        *mut Atom,
                        *mut c_int,
                        *mut c_ulong,
                        *mut c_ulong,
                        *mut *mut u8,
                    ) -> c_int
                ),
                x_delete_property: load_sym!(
                    lib_x11,
                    c"XDeleteProperty",
                    unsafe extern "C" fn(*mut c_void, Window, Atom) -> c_int
                ),
                x_max_request_size: load_sym!(
                    lib_x11,
                    c"XMaxRequestSize",
                    unsafe extern "C" fn(*mut c_void) -> c_long
                ),
                x_extended_max_request_size,
                xfixes_query_extension,
                xfixes_select_selection_input,
            })
        })();
        if res.is_err() {
            unsafe {
                if !lib_xfixes.is_null() {
                    dlclose(lib_xfixes);
                }
                dlclose(lib_x11);
            }
        }
        res
    }
}

impl Drop for X11Fns {
    fn drop(&mut self) {
        unsafe {
            if !self.lib_xfixes.is_null() {
                dlclose(self.lib_xfixes);
            }
            if !self.lib_x11.is_null() {
                dlclose(self.lib_x11);
            }
        }
    }
}

/// Event observed on the local Linux clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxClipboardEvent {
    Text(String),
    ImagePng(Vec<u8>),
}

enum WorkerCmd {
    SetText(String),
    SetImagePng(Vec<u8>),
    CheckChange,
    Shutdown,
}

#[derive(Clone)]
enum OwnedPayload {
    Text(Arc<Vec<u8>>),
    ImagePng(Arc<Vec<u8>>),
}

struct IncrSendTransfer {
    requestor: Window,
    property: Atom,
    target: Atom,
    data: Arc<Vec<u8>>,
    offset: usize,
    chunk_size: usize,
    started: Instant,
}

struct X11Atoms {
    selection: Atom,
    targets: Atom,
    timestamp: Atom,
    incr: Atom,
    utf8_string: Atom,
    text_plain_utf8: Atom,
    text_plain: Atom,
    image_png: Atom,
    image_bmp: Atom,
    image_xbmp: Atom,
    image_msbmp: Atom,
    image_jpeg: Atom,
    image_jpg: Atom,
    image_webp: Atom,
    data_prop: Atom,
    ts_prop: Atom,
}

impl X11Atoms {
    fn intern(fns: &X11Fns, dpy: *mut c_void, selection_name: &str) -> Result<Self> {
        let intern = |name: &str| -> Result<Atom> {
            let cstr = CString::new(name)?;
            let atom = unsafe { (fns.x_intern_atom)(dpy, cstr.as_ptr(), 0) };
            if atom == 0 {
                bail!("XInternAtom({name}) returned None");
            }
            Ok(atom)
        };
        Ok(Self {
            selection: intern(selection_name)?,
            targets: intern("TARGETS")?,
            timestamp: intern("TIMESTAMP")?,
            incr: intern("INCR")?,
            utf8_string: intern("UTF8_STRING")?,
            text_plain_utf8: intern("text/plain;charset=utf-8")?,
            text_plain: intern("text/plain")?,
            image_png: intern("image/png")?,
            image_bmp: intern("image/bmp")?,
            image_xbmp: intern("image/x-bmp")?,
            image_msbmp: intern("image/x-ms-bmp")?,
            image_jpeg: intern("image/jpeg")?,
            image_jpg: intern("image/jpg")?,
            image_webp: intern("image/webp")?,
            data_prop: intern("LOCALDESK_CLIP_DATA")?,
            ts_prop: intern("LOCALDESK_CLIP_TS")?,
        })
    }

    fn text_target_mime(&self, target: Atom) -> Option<&'static str> {
        if target == self.utf8_string {
            Some("UTF8_STRING")
        } else if target == self.text_plain_utf8 {
            Some("text/plain;charset=utf-8")
        } else if target == self.text_plain {
            Some("text/plain")
        } else if target == XA_STRING {
            Some("STRING")
        } else {
            None
        }
    }

    fn image_target_mime(&self, target: Atom) -> Option<&'static str> {
        if target == self.image_png {
            Some("image/png")
        } else if target == self.image_bmp {
            Some("image/bmp")
        } else if target == self.image_xbmp {
            Some("image/x-bmp")
        } else if target == self.image_msbmp {
            Some("image/x-ms-bmp")
        } else if target == self.image_jpeg {
            Some("image/jpeg")
        } else if target == self.image_jpg {
            Some("image/jpg")
        } else if target == self.image_webp {
            Some("image/webp")
        } else {
            None
        }
    }
}

struct X11Context {
    fns: X11Fns,
    dpy: *mut c_void,
    win: Window,
    atoms: X11Atoms,
    xfixes_event_base: Option<c_int>,
    chunk_size: usize,
    owned: Option<OwnedPayload>,
    owned_ts: Time,
    incr_sends: Vec<IncrSendTransfer>,
    last_seen_owner: Window,
    last_seen_ts: Time,
    dirty_read: bool,
}

impl Drop for X11Context {
    fn drop(&mut self) {
        self.clear_incr_sends();
        unsafe {
            (self.fns.x_destroy_window)(self.dpy, self.win);
            (self.fns.x_close_display)(self.dpy);
        }
    }
}

impl X11Context {
    fn new(selection_name: &str) -> Result<Self> {
        let fns = X11Fns::load()?;
        let x_close_display = fns.x_close_display;
        let dpy = unsafe { (fns.x_open_display)(ptr::null()) };
        if dpy.is_null() {
            bail!("XOpenDisplay failed (DISPLAY unset or unreachable)");
        }

        let res = (|| -> Result<Self> {
            let screen = unsafe { (fns.x_default_screen)(dpy) };
            let root = unsafe { (fns.x_root_window)(dpy, screen) };
            let win = unsafe { (fns.x_create_simple_window)(dpy, root, 0, 0, 1, 1, 0, 0, 0) };
            if win == 0 {
                bail!("XCreateSimpleWindow failed");
            }
            unsafe {
                (fns.x_select_input)(dpy, win, PROPERTY_CHANGE_MASK);
            }
            let atoms = match X11Atoms::intern(&fns, dpy, selection_name) {
                Ok(a) => a,
                Err(err) => {
                    unsafe {
                        (fns.x_destroy_window)(dpy, win);
                    }
                    return Err(err);
                }
            };

            let mut xfixes_event_base = None;
            if let (Some(q), Some(sel_in)) =
                (fns.xfixes_query_extension, fns.xfixes_select_selection_input)
            {
                let mut ev_base: c_int = 0;
                let mut err_base: c_int = 0;
                if unsafe { q(dpy, &mut ev_base, &mut err_base) } != 0 {
                    unsafe {
                        sel_in(dpy, root, atoms.selection, XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK);
                    }
                    xfixes_event_base = Some(ev_base);
                }
            }

            let max_words = unsafe {
                let ext = fns
                    .x_extended_max_request_size
                    .map(|f| f(dpy))
                    .unwrap_or(0);
                if ext > 0 {
                    ext
                } else {
                    (fns.x_max_request_size)(dpy)
                }
            };
            let chunk_size = ((max_words.max(4096) as usize) * 4)
                .saturating_sub(1024)
                .clamp(16 * 1024, 256 * 1024);

            let initial_owner = unsafe { (fns.x_get_selection_owner)(dpy, atoms.selection) };
            unsafe {
                (fns.x_flush)(dpy);
            }

            Ok(Self {
                fns,
                dpy,
                win,
                atoms,
                xfixes_event_base,
                chunk_size,
                owned: None,
                owned_ts: 0,
                incr_sends: Vec::new(),
                last_seen_owner: initial_owner,
                last_seen_ts: 0,
                dirty_read: false,
            })
        })();

        if res.is_err() {
            unsafe {
                x_close_display(dpy);
            }
        }
        let mut ctx = res?;
        if ctx.last_seen_owner != 0 {
            ctx.last_seen_ts = ctx
                .read_timestamp_timeout(Duration::from_millis(250))
                .unwrap_or(0);
        }
        Ok(ctx)
    }

    fn x_fd(&self) -> c_int {
        unsafe { (self.fns.x_connection_number)(self.dpy) }
    }

    fn atom_name(&self, atom: Atom) -> Option<String> {
        let p = unsafe { (self.fns.x_get_atom_name)(self.dpy, atom) };
        if p.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
        unsafe {
            (self.fns.x_free)(p.cast());
        }
        Some(s)
    }

    fn unwatch_requestor_if_idle(&self, requestor: Window) {
        if requestor == 0 || requestor == self.win {
            return;
        }
        if !self.incr_sends.iter().any(|tx| tx.requestor == requestor) {
            unsafe {
                (self.fns.x_select_input)(self.dpy, requestor, 0);
            }
        }
    }

    fn clear_incr_sends(&mut self) {
        let cleared = std::mem::take(&mut self.incr_sends);
        for tx in cleared {
            self.unwatch_requestor_if_idle(tx.requestor);
        }
    }

    fn expire_stale_incr_sends(&mut self) {
        let now = Instant::now();
        let mut expired = Vec::new();
        self.incr_sends.retain(|tx| {
            let keep = now.duration_since(tx.started) <= Duration::from_secs(15);
            if !keep {
                expired.push(tx.requestor);
            }
            keep
        });
        for req in expired {
            self.unwatch_requestor_if_idle(req);
        }
    }

    fn send_selection_notify(&self, req: &XSelectionRequestEvent, property: Atom) {
        let mut ev = XEvent {
            selection: XSelectionEvent {
                type_: SELECTION_NOTIFY,
                serial: 0,
                send_event: 1,
                display: req.display,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property,
                time: req.time,
            },
        };
        unsafe {
            (self.fns.x_send_event)(self.dpy, req.requestor, 0, 0, &mut ev);
            (self.fns.x_flush)(self.dpy);
        }
    }

    fn handle_selection_request(&mut self, req: XSelectionRequestEvent) {
        if req.selection != self.atoms.selection {
            self.send_selection_notify(&req, 0);
            return;
        }
        let Some(owned) = self.owned.clone() else {
            self.send_selection_notify(&req, 0);
            return;
        };
        let prop = if req.property != 0 {
            req.property
        } else {
            req.target
        };

        if req.target == self.atoms.targets {
            let target_atoms: Vec<Atom> = match &owned {
                OwnedPayload::Text(_) => vec![
                    self.atoms.targets,
                    self.atoms.timestamp,
                    self.atoms.utf8_string,
                    self.atoms.text_plain_utf8,
                    self.atoms.text_plain,
                    XA_STRING,
                ],
                OwnedPayload::ImagePng(_) => vec![
                    self.atoms.targets,
                    self.atoms.timestamp,
                    self.atoms.image_png,
                ],
            };
            unsafe {
                (self.fns.x_change_property)(
                    self.dpy,
                    req.requestor,
                    prop,
                    XA_ATOM,
                    32,
                    PROP_MODE_REPLACE,
                    target_atoms.as_ptr().cast(),
                    target_atoms.len() as c_int,
                );
            }
            self.send_selection_notify(&req, prop);
            return;
        }

        if req.target == self.atoms.timestamp {
            let ts: c_ulong = self.owned_ts;
            unsafe {
                (self.fns.x_change_property)(
                    self.dpy,
                    req.requestor,
                    prop,
                    XA_INTEGER,
                    32,
                    PROP_MODE_REPLACE,
                    (&ts as *const c_ulong).cast(),
                    1,
                );
            }
            self.send_selection_notify(&req, prop);
            return;
        }

        let payload: Option<(Atom, Arc<Vec<u8>>)> = match &owned {
            OwnedPayload::Text(bytes) if self.atoms.text_target_mime(req.target).is_some() => {
                Some((req.target, Arc::clone(bytes)))
            }
            OwnedPayload::ImagePng(bytes) if req.target == self.atoms.image_png => {
                Some((self.atoms.image_png, Arc::clone(bytes)))
            }
            _ => None,
        };

        let Some((prop_type, data)) = payload else {
            self.send_selection_notify(&req, 0);
            return;
        };

        if data.len() <= self.chunk_size {
            unsafe {
                (self.fns.x_change_property)(
                    self.dpy,
                    req.requestor,
                    prop,
                    prop_type,
                    8,
                    PROP_MODE_REPLACE,
                    data.as_ptr(),
                    data.len() as c_int,
                );
            }
            self.send_selection_notify(&req, prop);
            return;
        }

        // Large payload: initiate ICCCM INCR protocol.
        self.expire_stale_incr_sends();
        if self.incr_sends.len() >= 8 {
            let evicted = self.incr_sends.remove(0);
            self.unwatch_requestor_if_idle(evicted.requestor);
        }
        unsafe {
            (self.fns.x_select_input)(self.dpy, req.requestor, PROPERTY_CHANGE_MASK);
            let total_size: c_ulong = data.len() as c_ulong;
            (self.fns.x_change_property)(
                self.dpy,
                req.requestor,
                prop,
                self.atoms.incr,
                32,
                PROP_MODE_REPLACE,
                (&total_size as *const c_ulong).cast(),
                1,
            );
        }
        self.incr_sends.push(IncrSendTransfer {
            requestor: req.requestor,
            property: prop,
            target: prop_type,
            data,
            offset: 0,
            chunk_size: self.chunk_size,
            started: Instant::now(),
        });
        self.send_selection_notify(&req, prop);
    }

    fn handle_incr_send_property_delete(&mut self, ev: &XPropertyEvent) {
        if ev.state != PROPERTY_DELETE {
            return;
        }
        let Some(idx) = self
            .incr_sends
            .iter()
            .position(|t| t.requestor == ev.window && t.property == ev.atom)
        else {
            return;
        };
        let done = {
            let tx = &mut self.incr_sends[idx];
            if tx.offset < tx.data.len() {
                let end = (tx.offset + tx.chunk_size).min(tx.data.len());
                let slice = &tx.data[tx.offset..end];
                unsafe {
                    (self.fns.x_change_property)(
                        self.dpy,
                        tx.requestor,
                        tx.property,
                        tx.target,
                        8,
                        PROP_MODE_REPLACE,
                        slice.as_ptr(),
                        slice.len() as c_int,
                    );
                    (self.fns.x_flush)(self.dpy);
                }
                tx.offset = end;
                false
            } else {
                unsafe {
                    (self.fns.x_change_property)(
                        self.dpy,
                        tx.requestor,
                        tx.property,
                        tx.target,
                        8,
                        PROP_MODE_REPLACE,
                        ptr::null(),
                        0,
                    );
                    (self.fns.x_flush)(self.dpy);
                }
                true
            }
        };
        if done {
            let finished = self.incr_sends.remove(idx);
            self.unwatch_requestor_if_idle(finished.requestor);
        }
    }

    fn dispatch_event(&mut self, ev: XEvent) {
        let etype = unsafe { ev.type_ };
        if let Some(xf_base) = self.xfixes_event_base {
            if etype == xf_base + XFIXES_SELECTION_NOTIFY {
                let xev = unsafe { ev.xfixes_selection };
                if xev.selection == self.atoms.selection {
                    if xev.owner != self.win && xev.owner != 0 {
                        let key = (xev.owner, xev.selection_timestamp);
                        if key != (self.last_seen_owner, self.last_seen_ts) {
                            self.last_seen_owner = xev.owner;
                            self.last_seen_ts = xev.selection_timestamp;
                            self.dirty_read = true;
                        }
                    } else if xev.owner == 0 {
                        self.last_seen_owner = 0;
                        self.last_seen_ts = 0;
                    }
                }
                return;
            }
        }
        match etype {
            SELECTION_REQUEST => {
                let req = unsafe { ev.selection_request };
                self.handle_selection_request(req);
            }
            SELECTION_CLEAR => {
                let clr = unsafe { ev.selection_clear };
                if clr.selection == self.atoms.selection {
                    self.owned = None;
                    self.clear_incr_sends();
                }
            }
            PROPERTY_NOTIFY => {
                let pev = unsafe { ev.property };
                self.handle_incr_send_property_delete(&pev);
            }
            _ => {}
        }
    }

    fn wait_next_event_until(&mut self, deadline: Instant) -> Option<XEvent> {
        loop {
            if unsafe { (self.fns.x_pending)(self.dpy) } > 0 {
                let mut ev = unsafe { std::mem::zeroed::<XEvent>() };
                unsafe {
                    (self.fns.x_next_event)(self.dpy, &mut ev);
                }
                return Some(ev);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let rem_ms = deadline.duration_since(now).as_millis().clamp(1, 500) as c_int;
            let mut pfd = PollFd {
                fd: self.x_fd(),
                events: POLLIN,
                revents: 0,
            };
            let rc = unsafe { poll(&mut pfd, 1, rem_ms) };
            if rc <= 0 {
                continue;
            }
        }
    }

    fn acquire_server_timestamp(&mut self) -> Time {
        unsafe {
            (self.fns.x_change_property)(
                self.dpy,
                self.win,
                self.atoms.ts_prop,
                XA_STRING,
                8,
                PROP_MODE_APPEND,
                ptr::null(),
                0,
            );
            (self.fns.x_flush)(self.dpy);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while let Some(ev) = self.wait_next_event_until(deadline) {
            let etype = unsafe { ev.type_ };
            if etype == PROPERTY_NOTIFY {
                let pev = unsafe { ev.property };
                if pev.window == self.win
                    && pev.atom == self.atoms.ts_prop
                    && pev.state == PROPERTY_NEW_VALUE
                {
                    return pev.time;
                }
            }
            self.dispatch_event(ev);
        }
        0
    }

    fn set_ownership(&mut self, payload: OwnedPayload) {
        let ts = self.acquire_server_timestamp();
        self.owned = Some(payload);
        self.owned_ts = ts;
        self.clear_incr_sends();
        unsafe {
            (self.fns.x_set_selection_owner)(self.dpy, self.atoms.selection, self.win, ts);
            (self.fns.x_flush)(self.dpy);
        }
    }

    fn convert_and_read(&mut self, target: Atom, max_bytes: usize) -> Option<(Atom, c_int, Vec<u8>)> {
        self.convert_and_read_timeout(target, max_bytes, Duration::from_millis(1500))
    }

    fn convert_and_read_timeout(
        &mut self,
        target: Atom,
        max_bytes: usize,
        notify_timeout: Duration,
    ) -> Option<(Atom, c_int, Vec<u8>)> {
        unsafe {
            (self.fns.x_delete_property)(self.dpy, self.win, self.atoms.data_prop);
            (self.fns.x_convert_selection)(
                self.dpy,
                self.atoms.selection,
                target,
                self.atoms.data_prop,
                self.win,
                0,
            );
            (self.fns.x_flush)(self.dpy);
        }

        let notify_deadline = Instant::now() + notify_timeout;
        let mut notify_prop: Option<Atom> = None;
        while let Some(ev) = self.wait_next_event_until(notify_deadline) {
            let etype = unsafe { ev.type_ };
            if etype == SELECTION_NOTIFY {
                let sev = unsafe { ev.selection };
                if sev.requestor == self.win
                    && sev.selection == self.atoms.selection
                    && sev.target == target
                {
                    notify_prop = Some(sev.property);
                    break;
                }
            }
            self.dispatch_event(ev);
        }

        let prop = notify_prop.filter(|&p| p != 0)?;
        let long_len = ((max_bytes / 4) + 16) as c_long;
        let mut actual_type: Atom = 0;
        let mut actual_format: c_int = 0;
        let mut nitems: c_ulong = 0;
        let mut bytes_after: c_ulong = 0;
        let mut prop_ptr: *mut u8 = ptr::null_mut();

        let rc = unsafe {
            (self.fns.x_get_window_property)(
                self.dpy,
                self.win,
                prop,
                0,
                long_len,
                1, // delete = True
                ANY_PROPERTY_TYPE,
                &mut actual_type,
                &mut actual_format,
                &mut nitems,
                &mut bytes_after,
                &mut prop_ptr,
            )
        };
        if rc != 0 {
            if !prop_ptr.is_null() {
                unsafe { (self.fns.x_free)(prop_ptr.cast()) };
            }
            return None;
        }

        if actual_type != self.atoms.incr {
            let elem_bytes = match actual_format {
                8 => 1usize,
                16 => 2usize,
                32 => std::mem::size_of::<c_ulong>(),
                _ => {
                    if !prop_ptr.is_null() {
                        unsafe { (self.fns.x_free)(prop_ptr.cast()) };
                    }
                    return None;
                }
            };
            let byte_len = (nitems as usize).saturating_mul(elem_bytes);
            if bytes_after > 0 || byte_len > max_bytes {
                if !prop_ptr.is_null() {
                    unsafe { (self.fns.x_free)(prop_ptr.cast()) };
                }
                return None;
            }
            let data = if byte_len == 0 || prop_ptr.is_null() {
                Vec::new()
            } else {
                unsafe { std::slice::from_raw_parts(prop_ptr, byte_len) }.to_vec()
            };
            if !prop_ptr.is_null() {
                unsafe { (self.fns.x_free)(prop_ptr.cast()) };
            }
            return Some((actual_type, actual_format, data));
        }

        // INCR receive: initial property already deleted by `delete = 1` above.
        if !prop_ptr.is_null() {
            unsafe { (self.fns.x_free)(prop_ptr.cast()) };
        }
        unsafe {
            (self.fns.x_flush)(self.dpy);
        }

        let total_deadline = Instant::now() + Duration::from_secs(10);
        let mut acc = Vec::new();
        let mut chunk_type = actual_type;
        let mut chunk_format = 8;

        loop {
            let chunk_deadline = total_deadline.min(Instant::now() + Duration::from_secs(2));
            let mut got_new_value = false;
            while let Some(ev) = self.wait_next_event_until(chunk_deadline) {
                let etype = unsafe { ev.type_ };
                if etype == PROPERTY_NOTIFY {
                    let pev = unsafe { ev.property };
                    if pev.window == self.win
                        && pev.atom == prop
                        && pev.state == PROPERTY_NEW_VALUE
                    {
                        got_new_value = true;
                        break;
                    }
                }
                self.dispatch_event(ev);
            }
            if !got_new_value {
                return None;
            }

            let mut c_type: Atom = 0;
            let mut c_fmt: c_int = 0;
            let mut c_nitems: c_ulong = 0;
            let mut c_after: c_ulong = 0;
            let mut c_ptr: *mut u8 = ptr::null_mut();
            let crc = unsafe {
                (self.fns.x_get_window_property)(
                    self.dpy,
                    self.win,
                    prop,
                    0,
                    long_len,
                    1,
                    ANY_PROPERTY_TYPE,
                    &mut c_type,
                    &mut c_fmt,
                    &mut c_nitems,
                    &mut c_after,
                    &mut c_ptr,
                )
            };
            unsafe {
                (self.fns.x_flush)(self.dpy);
            }
            if crc != 0 {
                if !c_ptr.is_null() {
                    unsafe { (self.fns.x_free)(c_ptr.cast()) };
                }
                return None;
            }
            if c_nitems == 0 {
                if !c_ptr.is_null() {
                    unsafe { (self.fns.x_free)(c_ptr.cast()) };
                }
                break;
            }
            let elem_bytes = match c_fmt {
                8 => 1usize,
                16 => 2usize,
                32 => std::mem::size_of::<c_ulong>(),
                _ => {
                    if !c_ptr.is_null() {
                        unsafe { (self.fns.x_free)(c_ptr.cast()) };
                    }
                    return None;
                }
            };
            chunk_type = c_type;
            chunk_format = c_fmt;
            let byte_len = (c_nitems as usize).saturating_mul(elem_bytes);
            if c_after > 0 || acc.len().saturating_add(byte_len) > max_bytes || c_ptr.is_null() {
                if !c_ptr.is_null() {
                    unsafe { (self.fns.x_free)(c_ptr.cast()) };
                }
                return None;
            }
            acc.extend_from_slice(unsafe { std::slice::from_raw_parts(c_ptr, byte_len) });
            unsafe { (self.fns.x_free)(c_ptr.cast()) };
        }

        Some((chunk_type, chunk_format, acc))
    }

    fn read_targets(&mut self) -> Option<Vec<Atom>> {
        let (ty, fmt, bytes) = self.convert_and_read(self.atoms.targets, 64 * 1024)?;
        if ty != XA_ATOM || fmt != 32 {
            return None;
        }
        let atom_size = std::mem::size_of::<Atom>();
        let mut out = Vec::with_capacity(bytes.len() / atom_size);
        for chunk in bytes.chunks_exact(atom_size) {
            let mut raw = [0u8; std::mem::size_of::<Atom>()];
            raw.copy_from_slice(chunk);
            out.push(Atom::from_ne_bytes(raw));
        }
        Some(out)
    }

    fn read_timestamp(&mut self) -> Option<Time> {
        self.read_timestamp_timeout(Duration::from_millis(1500))
    }

    fn read_timestamp_timeout(&mut self, timeout: Duration) -> Option<Time> {
        let (_, fmt, bytes) = self.convert_and_read_timeout(self.atoms.timestamp, 64, timeout)?;
        if fmt != 32 || bytes.len() < std::mem::size_of::<Time>() {
            return None;
        }
        let mut raw = [0u8; std::mem::size_of::<Time>()];
        raw.copy_from_slice(&bytes[..std::mem::size_of::<Time>()]);
        Some(Time::from_ne_bytes(raw))
    }

    fn maybe_check_external_change(&mut self) {
        let owner = unsafe { (self.fns.x_get_selection_owner)(self.dpy, self.atoms.selection) };
        if owner == 0 || owner == self.win {
            return;
        }
        if owner != self.last_seen_owner {
            self.last_seen_owner = owner;
            self.last_seen_ts = self.read_timestamp().unwrap_or(0);
            self.dirty_read = true;
            return;
        }
        if let Some(ts) = self.read_timestamp() {
            if ts != 0 && ts != self.last_seen_ts {
                self.last_seen_ts = ts;
                self.dirty_read = true;
            }
        }
    }

    fn read_selection_event(&mut self) -> Option<LinuxClipboardEvent> {
        let owner = unsafe { (self.fns.x_get_selection_owner)(self.dpy, self.atoms.selection) };
        if owner == 0 || owner == self.win {
            return None;
        }
        let targets = self.read_targets()?;
        let (text_target, image_target) = select_x11_targets(&self.atoms, &targets);

        let text_opt = text_target.and_then(|t| {
            let (_, fmt, bytes) = self.convert_and_read(t, MAX_CLIPBOARD_TEXT_BYTES)?;
            if fmt != 8 || bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return None;
            }
            if t == XA_STRING {
                // ISO-8859-1 / Latin-1 fallback -> UTF-8
                Some(bytes.into_iter().map(char::from).collect::<String>())
            } else {
                String::from_utf8(bytes).ok()
            }
        });

        if let Some((img_atom, img_mime)) = image_target {
            if should_prefer_clipboard_image_over_text(text_opt.as_deref()) {
                if let Some((_, fmt, bytes)) =
                    self.convert_and_read(img_atom, MAX_CLIPBOARD_IMAGE_BYTES)
                {
                    if fmt == 8 && !bytes.is_empty() {
                        match decode_image_to_png(img_mime, &bytes) {
                            Ok(png) => return Some(LinuxClipboardEvent::ImagePng(png)),
                            Err(err) => {
                                warn!(
                                    mime = img_mime,
                                    bytes = bytes.len(),
                                    error = %err,
                                    "failed to decode X11 clipboard image to PNG"
                                );
                            }
                        }
                    }
                } else {
                    let atom_desc = self
                        .atom_name(img_atom)
                        .unwrap_or_else(|| img_mime.to_string());
                    warn!(mime = %atom_desc, "failed to read X11 clipboard image target");
                }
            }
        }

        text_opt
            .filter(|s| !s.is_empty() && s.len() <= MAX_CLIPBOARD_TEXT_BYTES)
            .map(LinuxClipboardEvent::Text)
    }
}

fn select_x11_targets(atoms: &X11Atoms, targets: &[Atom]) -> (Option<Atom>, Option<(Atom, &'static str)>) {
    let text_priority = [
        atoms.utf8_string,
        atoms.text_plain_utf8,
        atoms.text_plain,
        XA_STRING,
    ];
    let text_target = text_priority
        .into_iter()
        .find(|cand| targets.contains(cand));

    let image_priority = [
        atoms.image_png,
        atoms.image_bmp,
        atoms.image_xbmp,
        atoms.image_msbmp,
        atoms.image_jpeg,
        atoms.image_jpg,
        atoms.image_webp,
    ];
    let image_target = image_priority
        .into_iter()
        .find(|cand| targets.contains(cand))
        .and_then(|atom| atoms.image_target_mime(atom).map(|mime| (atom, mime)));

    (text_target, image_target)
}

struct X11ClipboardWorker {
    cmd_tx: Sender<WorkerCmd>,
    event_rx: Receiver<LinuxClipboardEvent>,
    wake_tx: UnixStream,
    join: Option<JoinHandle<()>>,
    has_xfixes: bool,
}

impl X11ClipboardWorker {
    fn spawn(selection_name: &str) -> Result<Self> {
        let (wake_rx, wake_tx) = UnixStream::pair().context("create X11 clipboard wakeup pair")?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let (event_tx, event_rx) = mpsc::channel::<LinuxClipboardEvent>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<bool>>();
        let sel_name = selection_name.to_string();

        let join = thread::Builder::new()
            .name("localdesk-x11-clip".to_string())
            .spawn(move || {
                let mut ctx = match X11Context::new(&sel_name) {
                    Ok(c) => {
                        let _ = ready_tx.send(Ok(c.xfixes_event_base.is_some()));
                        c
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                let x_fd = ctx.x_fd();
                let wake_fd = wake_rx.as_raw_fd();
                let mut drain_buf = [0u8; 64];

                loop {
                    while unsafe { (ctx.fns.x_pending)(ctx.dpy) } > 0 {
                        let mut ev = unsafe { std::mem::zeroed::<XEvent>() };
                        unsafe {
                            (ctx.fns.x_next_event)(ctx.dpy, &mut ev);
                        }
                        ctx.dispatch_event(ev);
                    }

                    let mut should_exit = false;
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            WorkerCmd::SetText(text) => {
                                ctx.set_ownership(OwnedPayload::Text(Arc::new(text.into_bytes())));
                            }
                            WorkerCmd::SetImagePng(png) => {
                                ctx.set_ownership(OwnedPayload::ImagePng(Arc::new(png)));
                            }
                            WorkerCmd::CheckChange => {
                                ctx.maybe_check_external_change();
                            }
                            WorkerCmd::Shutdown => {
                                should_exit = true;
                                break;
                            }
                        }
                    }
                    if should_exit {
                        break;
                    }

                    if ctx.dirty_read {
                        ctx.dirty_read = false;
                        if let Some(ev) = ctx.read_selection_event() {
                            let _ = event_tx.send(ev);
                        }
                    }

                    ctx.expire_stale_incr_sends();
                    unsafe {
                        (ctx.fns.x_flush)(ctx.dpy);
                    }
                    if unsafe { (ctx.fns.x_pending)(ctx.dpy) } > 0 || ctx.dirty_read {
                        continue;
                    }

                    let timeout_ms = if ctx.incr_sends.is_empty() { 2000 } else { 500 };
                    let mut pfds = [
                        PollFd {
                            fd: x_fd,
                            events: POLLIN,
                            revents: 0,
                        },
                        PollFd {
                            fd: wake_fd,
                            events: POLLIN,
                            revents: 0,
                        },
                    ];
                    let rc = unsafe { poll(pfds.as_mut_ptr(), 2, timeout_ms) };
                    if rc > 0 && (pfds[1].revents & POLLIN) != 0 {
                        let mut r = &wake_rx;
                        while matches!(r.read(&mut drain_buf), Ok(n) if n > 0) {}
                    }
                }
            })
            .context("spawn X11 clipboard thread")?;

        let has_xfixes = ready_rx
            .recv()
            .map_err(|_| anyhow!("X11 clipboard worker exited during startup"))??;

        Ok(Self {
            cmd_tx,
            event_rx,
            wake_tx,
            join: Some(join),
            has_xfixes,
        })
    }

    fn wake(&self) {
        let mut w = &self.wake_tx;
        let _ = w.write(&[1u8]);
    }

    fn send_cmd(&self, cmd: WorkerCmd) -> Result<()> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| anyhow!("X11 clipboard worker closed"))?;
        self.wake();
        Ok(())
    }
}

impl Drop for X11ClipboardWorker {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
        self.wake();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub fn has_wl_clipboard() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let paste_ok = Command::new("wl-paste")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        let copy_ok = Command::new("wl-copy")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        paste_ok && copy_ok
    })
}

fn read_cmd_stdout_limited(mut child: std::process::Child, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if let Some(stdout) = child.stdout.as_mut() {
        let mut chunk = [0u8; 8192];
        loop {
            let n = stdout.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            if out.len().saturating_add(n) > max_bytes {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            out.extend_from_slice(&chunk[..n]);
        }
    }
    let status = child.wait().ok()?;
    if status.success() && !out.is_empty() {
        Some(out)
    } else {
        None
    }
}

fn poll_wl_paste_image_png() -> Option<Vec<u8>> {
    let types_out = Command::new("wl-paste")
        .arg("--list-types")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !types_out.status.success() {
        return None;
    }
    let types = String::from_utf8_lossy(&types_out.stdout);
    let mime_list: Vec<&str> = types
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let img_mime = SUPPORTED_IMAGE_MIMES
        .iter()
        .copied()
        .find(|cand| mime_list.iter().any(|m| m.eq_ignore_ascii_case(cand)))?;

    let text_mime = mime_list
        .iter()
        .copied()
        .find(|m| m.eq_ignore_ascii_case("text/plain;charset=utf-8"))
        .or_else(|| {
            mime_list
                .iter()
                .copied()
                .find(|m| m.to_ascii_lowercase().starts_with("text/plain"))
        });

    let text_opt = text_mime.and_then(|tm| {
        let child = Command::new("wl-paste")
            .args(["--no-newline", "--type", tm])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let bytes = read_cmd_stdout_limited(child, MAX_CLIPBOARD_TEXT_BYTES)?;
        String::from_utf8(bytes).ok()
    });

    if !should_prefer_clipboard_image_over_text(text_opt.as_deref()) {
        return None;
    }

    let child = Command::new("wl-paste")
        .args(["--no-newline", "--type", img_mime])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let bytes = read_cmd_stdout_limited(child, MAX_CLIPBOARD_IMAGE_BYTES)?;
    match decode_image_to_png(img_mime, &bytes) {
        Ok(png) => Some(png),
        Err(err) => {
            warn!(mime = img_mime, error = %err, "wl-paste clipboard image decode failed");
            None
        }
    }
}

enum Backend {
    X11Native(X11ClipboardWorker),
    WlClipboard { last_img_poll: Instant },
    TextOnly,
}

/// Linux Viewer clipboard backend supporting native X11/XWayland image+text and `wl-clipboard` fallback.
pub struct LinuxClipboard {
    backend: Backend,
}

impl LinuxClipboard {
    pub fn new(sdl_video_driver: &str) -> Self {
        if sdl_video_driver.eq_ignore_ascii_case("wayland") && has_wl_clipboard() {
            info!(
                backend = "wl-clipboard",
                sdl_video_driver,
                "Linux Viewer clipboard active"
            );
            return Self {
                backend: Backend::WlClipboard {
                    last_img_poll: Instant::now(),
                },
            };
        }

        match X11ClipboardWorker::spawn("CLIPBOARD") {
            Ok(worker) => {
                info!(
                    backend = "x11-native",
                    xfixes = worker.has_xfixes,
                    sdl_video_driver,
                    "Linux Viewer clipboard active"
                );
                Self {
                    backend: Backend::X11Native(worker),
                }
            }
            Err(err) => {
                if has_wl_clipboard() {
                    info!(
                        backend = "wl-clipboard",
                        x11_error = %err,
                        sdl_video_driver,
                        "Linux Viewer clipboard fell back to wl-clipboard"
                    );
                    Self {
                        backend: Backend::WlClipboard {
                            last_img_poll: Instant::now(),
                        },
                    }
                } else {
                    warn!(
                        x11_error = %err,
                        sdl_video_driver,
                        "Linux Viewer image clipboard disabled: X11 clipboard unavailable and wl-clipboard (wl-paste/wl-copy) not found; install wl-clipboard or run with X11/XWayland DISPLAY"
                    );
                    Self {
                        backend: Backend::TextOnly,
                    }
                }
            }
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            Backend::X11Native(_) => "x11-native",
            Backend::WlClipboard { .. } => "wl-clipboard",
            Backend::TextOnly => "sdl-text-only",
        }
    }

    pub fn handles_text_natively(&self) -> bool {
        matches!(self.backend, Backend::X11Native(_))
    }

    pub fn notify_focus_gained(&self) {
        if let Backend::X11Native(worker) = &self.backend {
            let _ = worker.send_cmd(WorkerCmd::CheckChange);
        }
    }

    pub fn notify_clipboard_update(&self) {
        if let Backend::X11Native(worker) = &self.backend {
            let _ = worker.send_cmd(WorkerCmd::CheckChange);
        }
    }

    pub fn poll_local(&mut self) -> Vec<LinuxClipboardEvent> {
        match &mut self.backend {
            Backend::X11Native(worker) => {
                let mut out = Vec::new();
                while let Ok(ev) = worker.event_rx.try_recv() {
                    out.push(ev);
                }
                out
            }
            Backend::WlClipboard { last_img_poll } => {
                if last_img_poll.elapsed() >= Duration::from_millis(500) {
                    *last_img_poll = Instant::now();
                    if let Some(png) = poll_wl_paste_image_png() {
                        return vec![LinuxClipboardEvent::ImagePng(png)];
                    }
                }
                Vec::new()
            }
            Backend::TextOnly => Vec::new(),
        }
    }

    pub fn set_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Ok(());
        }
        match &self.backend {
            Backend::X11Native(worker) => worker.send_cmd(WorkerCmd::SetText(text.to_string())),
            Backend::WlClipboard { .. } | Backend::TextOnly => {
                bail!("native set_text unsupported on backend {}", self.backend_name())
            }
        }
    }

    pub fn set_image_png(&mut self, png: &[u8]) -> Result<()> {
        if !is_valid_png_header(png) {
            bail!("refused invalid PNG clipboard payload ({} bytes)", png.len());
        }
        match &self.backend {
            Backend::X11Native(worker) => worker.send_cmd(WorkerCmd::SetImagePng(png.to_vec())),
            Backend::WlClipboard { .. } => {
                let data = png.to_vec();
                thread::spawn(move || {
                    match Command::new("wl-copy")
                        .args(["--type", "image/png"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .spawn()
                    {
                        Ok(mut child) => {
                            if let Some(mut stdin) = child.stdin.take() {
                                if let Err(err) = stdin.write_all(&data) {
                                    warn!(error = %err, "wl-copy stdin write failed");
                                }
                            }
                            match child.wait_with_output() {
                                Ok(out) if !out.status.success() => {
                                    let stderr = String::from_utf8_lossy(&out.stderr);
                                    warn!(
                                        status = ?out.status.code(),
                                        stderr = %stderr.trim(),
                                        "wl-copy image/png exited non-zero"
                                    );
                                }
                                Err(err) => warn!(error = %err, "wl-copy wait failed"),
                                Ok(_) => {}
                            }
                        }
                        Err(err) => warn!(error = %err, "failed to spawn wl-copy"),
                    }
                });
                Ok(())
            }
            Backend::TextOnly => {
                debug!("skipped remote clipboard image: no Linux image clipboard backend active");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_media::encode_bgra_to_png;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ATOM_SEQ: AtomicU64 = AtomicU64::new(1);

    fn unique_test_selection() -> String {
        let seq = TEST_ATOM_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("LOCALDESK_UNIT_TEST_CLIP_{}_{seq}", std::process::id())
    }

    fn wait_for_event(rx: &Receiver<LinuxClipboardEvent>, timeout: Duration) -> Option<LinuxClipboardEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            match rx.try_recv() {
                Ok(ev) => return Some(ev),
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Err(_) => return None,
            }
        }
    }

    #[test]
    fn x11_private_selection_small_png_incr_png_and_utf8_text_roundtrip() {
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let sel = unique_test_selection();
        let owner = match X11ClipboardWorker::spawn(&sel) {
            Ok(w) => w,
            Err(err) => {
                // Headless CI without reachable X server
                eprintln!("skipping X11 clipboard test: {err}");
                return;
            }
        };
        let reader = X11ClipboardWorker::spawn(&sel).expect("spawn X11 reader worker");

        let small_bgra = vec![0x42u8; 32 * 32 * 4];
        let small_png = encode_bgra_to_png(32, 32, &small_bgra).expect("encode small png");
        owner
            .send_cmd(WorkerCmd::SetImagePng(small_png.clone()))
            .expect("set small png");
        thread::sleep(Duration::from_millis(40));
        reader
            .send_cmd(WorkerCmd::CheckChange)
            .expect("check small png");
        let got_small = wait_for_event(&reader.event_rx, Duration::from_secs(3))
            .expect("receive small png from X11 selection");
        assert_eq!(got_small, LinuxClipboardEvent::ImagePng(small_png));

        // 2. Large PNG (> 512 KiB) forcing bidirectional X11 INCR chunking
        let w = 640u32;
        let h = 480u32;
        let mut noisy_bgra = Vec::with_capacity((w * h * 4) as usize);
        let mut rng: u64 = 0x1234_5678_9ABC_DEF0;
        for _ in 0..(w * h) {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            noisy_bgra.push((rng & 0xff) as u8);
            noisy_bgra.push(((rng >> 8) & 0xff) as u8);
            noisy_bgra.push(((rng >> 16) & 0xff) as u8);
            noisy_bgra.push(255);
        }
        let big_png = encode_bgra_to_png(w, h, &noisy_bgra).expect("encode big png");
        assert!(
            big_png.len() > 512 * 1024,
            "expected >512 KiB PNG to exercise INCR, got {} bytes",
            big_png.len()
        );
        owner
            .send_cmd(WorkerCmd::SetImagePng(big_png.clone()))
            .expect("set big png");
        thread::sleep(Duration::from_millis(40));
        reader
            .send_cmd(WorkerCmd::CheckChange)
            .expect("check big png");
        let got_big = wait_for_event(&reader.event_rx, Duration::from_secs(8))
            .expect("receive INCR big png from X11 selection");
        assert_eq!(got_big, LinuxClipboardEvent::ImagePng(big_png));

        let sample_text = "你好 LocalDesk clipboard 🚀".to_string();
        owner
            .send_cmd(WorkerCmd::SetText(sample_text.clone()))
            .expect("set utf8 text");
        thread::sleep(Duration::from_millis(40));
        reader
            .send_cmd(WorkerCmd::CheckChange)
            .expect("check utf8 text");
        let got_text = wait_for_event(&reader.event_rx, Duration::from_secs(3))
            .expect("receive utf8 text from X11 selection");
        assert_eq!(got_text, LinuxClipboardEvent::Text(sample_text));

        // 4. Clean Drop joins threads without hanging
        drop(reader);
        drop(owner);
    }

    #[test]
    fn x11_reader_does_not_reemit_preexisting_selection_on_initial_check() {
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let sel = unique_test_selection();
        let owner = match X11ClipboardWorker::spawn(&sel) {
            Ok(w) => w,
            Err(err) => {
                eprintln!("skipping X11 preexisting-selection test: {err}");
                return;
            }
        };

        // Populate selection BEFORE spawning the reader (simulating preexisting host clipboard).
        owner
            .send_cmd(WorkerCmd::SetText("preexisting clipboard text".to_string()))
            .expect("set preexisting text");
        thread::sleep(Duration::from_millis(40));

        let reader = X11ClipboardWorker::spawn(&sel).expect("spawn X11 reader worker");
        reader
            .send_cmd(WorkerCmd::CheckChange)
            .expect("initial focus check");
        assert!(
            wait_for_event(&reader.event_rx, Duration::from_millis(250)).is_none(),
            "reader must not emit preexisting clipboard content on initial CheckChange"
        );

        // Subsequent new copy MUST still be emitted cleanly.
        owner
            .send_cmd(WorkerCmd::SetText("fresh local copy".to_string()))
            .expect("set fresh text");
        thread::sleep(Duration::from_millis(40));
        reader
            .send_cmd(WorkerCmd::CheckChange)
            .expect("check fresh copy");
        let got = wait_for_event(&reader.event_rx, Duration::from_secs(3))
            .expect("receive fresh text copy");
        assert_eq!(got, LinuxClipboardEvent::Text("fresh local copy".to_string()));

        drop(reader);
        drop(owner);
    }
}

#[cfg(test)]
#[test]
fn pbt_mime_order() {
    crate::pbt::check(|c| {
        let a = X11Atoms {
            selection: 1,
            targets: 2,
            timestamp: 3,
            incr: 4,
            utf8_string: 5,
            text_plain_utf8: 6,
            text_plain: 7,
            image_png: 8,
            image_bmp: 9,
            image_xbmp: 10,
            image_msbmp: 11,
            image_jpeg: 12,
            image_jpg: 13,
            image_webp: 14,
            data_prop: 15,
            ts_prop: 16,
        };
        let targets: Vec<_> = c.0.iter().map(|v| (v % 40) as Atom).collect();
        let (text, image) = select_x11_targets(&a, &targets);
        assert_eq!(
            text,
            targets
                .iter()
                .copied()
                .filter(|v| matches!(*v, 5..=7 | XA_STRING))
                .min()
        );
        assert_eq!(
            image.map(|x| x.0),
            targets
                .iter()
                .copied()
                .filter(|v| (8..=14).contains(v))
                .min()
        );
    });
}
