#![cfg_attr(windows, windows_subsystem = "windows")]
mod components;
mod host_backend;
mod icon;
mod icons;
mod launcher;
mod platform_theme;
mod prefs;
mod probe;
mod qr_widget;
mod state;
mod tokens;
mod tray;
#[cfg(test)]
mod ui_tests;
mod view;
use anyhow::{bail, Context, Result};
use host_backend::{Backend, Outcome, Snapshot};
use iced::{
    keyboard::{key::Named, Key, Modifiers},
    widget::operation,
};
use iced::{window, Element, Size, Subscription, Task, Theme};
use localdesk_control::{
    doctor::{self, DoctorReport},
    hosts::{self, HostSummary},
    ipc::{send_desktop_activate, ControlEndpoint, DesktopActivationListener, IpcError},
};
use state::{Action, Dialog, Effect, Model, NoticeKind, Page};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, Mutex};
use tray::{Event, Events, Tray};
#[derive(Default, Clone)]
struct Options {
    help: bool,
    ipc: Option<String>,
    host: Option<String>,
    minimized: bool,
    probe: Option<PathBuf>,
    smoke_theme: Option<prefs::ThemePref>,
}

impl Options {
    fn parse() -> Result<Self> {
        let mut args = std::env::args().skip(1);
        let mut opts = Self::default();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--ipc" => opts.ipc = Some(args.next().context("缺少激活路径")?),
                "--host-ipc" => {
                    opts.host = Some(args.next().context("缺少 Host 路径")?);
                }
                "--start-minimized" => opts.minimized = true,
                "--smoke-theme" => {
                    opts.smoke_theme = Some(match args.next().as_deref() {
                        Some("light") => prefs::ThemePref::Light,
                        Some("dark") => prefs::ThemePref::Dark,
                        _ => bail!("请指定 light 或 dark"),
                    })
                }
                "--smoke-probe-dir" => {
                    opts.probe = Some(args.next().context("缺少截图目录")?.into());
                }
                "--help" | "-h" => {
                    opts.help = true;
                    break;
                }
                _ => bail!("未知参数，请查看 --help"),
            }
        }
        if opts.smoke_theme.is_some() && opts.probe.is_none() {
            bail!("主题探针需要截图目录")
        }
        Ok(opts)
    }
}

fn main() -> Result<()> {
    let opts = Options::parse()?;
    if opts.help {
        println!(
            "localdesk-desktop [--start-minimized] [--ipc PATH] [--host-ipc PATH] [--smoke-probe-dir DIR] [--smoke-theme light|dark]"
        );
        return Ok(());
    }
    let endpoint = match opts.ipc.clone() {
        Some(p) => ControlEndpoint::custom(p),
        None => ControlEndpoint::default_desktop_endpoint()?,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (tx, rx) = mpsc::unbounded_channel();
    let mut listener = match rt
        .block_on(async { DesktopActivationListener::bind(endpoint.clone()) })
    {
        Ok(l) => l,
        Err(IpcError::AlreadyRunning) => {
            let token = std::env::var("XDG_ACTIVATION_TOKEN")
                .ok()
                .filter(|s| s.len() <= 512 && !s.chars().any(char::is_control));
            rt.block_on(async {
                for retry in 0..5 {
                    match send_desktop_activate(&endpoint, token.clone(), Duration::from_secs(2))
                        .await
                    {
                        Err(IpcError::Io(_)) if retry < 4 => {
                            tokio::time::sleep(Duration::from_millis(40)).await
                        }
                        other => return other,
                    }
                }
                Err(IpcError::Timeout)
            })?;
            eprintln!("Activate acknowledged");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let sender = tx.clone();
    let server = rt.spawn(async move {
        loop {
            match listener.accept().await {
                Ok(_) => {
                    if sender.send(Event::Act(Action::Activate)).is_err() {
                        break;
                    }
                }
                Err(IpcError::Io(_)) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(_) => {}
            }
        }
    });
    let host = match opts.host.clone() {
        Some(p) => ControlEndpoint::custom(p),
        None => ControlEndpoint::default_host_endpoint()?,
    };
    let backend = Arc::new(Mutex::new(Backend::new(host, opts.host.is_some())));
    let events = Events::new(rx);
    #[cfg(target_os = "linux")]
    let available = rt.block_on(async {
        matches!(
            tokio::time::timeout(Duration::from_secs(2), tray::watcher(tx.clone())).await,
            Ok(Ok(()))
        )
    });
    #[cfg(windows)]
    let available = true;
    let smoke_failed = Arc::new(AtomicBool::new(false));
    if opts.probe.is_some() {
        let smoke_failed = smoke_failed.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(12));
            eprintln!("smoke timeout");
            smoke_failed.store(true, Ordering::Release);
            let _ = tx.send(Event::Act(Action::Exit));
        });
    }
    // ksni owns a blocking service thread. Let zbus select its async-io
    // executor before iced enters Tokio, so shutdown also works on that thread.
    let system_dark = platform_theme::initialize();
    let tray = std::cell::RefCell::new(
        available
            .then(|| Tray::create(tx, platform_theme::taskbar_dark(system_dark)).ok())
            .flatten(),
    );
    let result = iced::daemon(
        move || {
            App::boot(
                opts.clone(),
                backend.clone(),
                events.clone(),
                tray.take(),
                system_dark,
            )
        },
        App::update,
        App::view,
    )
    .title(|_: &App, _| String::from("LocalDesk"))
    .theme(|app: &App, _| app.effective_theme())
    .subscription(App::subscription)
    .default_font(tokens::font_regular())
    .run();
    server.abort();
    let _ = rt.block_on(server);
    result?;
    if smoke_failed.load(Ordering::Acquire) {
        bail!("smoke probe timed out");
    }
    Ok(())
}

type Hosts = Result<Vec<HostSummary>>;
fn load_hosts() -> Hosts {
    Ok(hosts::load_default_known_hosts()?
        .map(|k| hosts::list_hosts(&k))
        .unwrap_or_default())
}

use launcher::{LaunchDecision, Viewer};

fn focus_viewer(viewer: &mut Viewer) -> Task<Msg> {
    if viewer.focus_when_ready {
        return Task::none();
    }
    viewer.focus_when_ready = true;
    let endpoint = viewer.control.clone();
    Task::perform(launcher::focus(endpoint.clone()), move |result| {
        Msg::FocusFinished(endpoint.clone(), result)
    })
}

fn close_viewer(viewer: &mut Viewer) -> Task<Msg> {
    match viewer.force_kill.take() {
        Some(force) => Task::perform(launcher::close(viewer.control.clone(), force), |_| {
            Msg::Tick
        }),
        None => Task::none(),
    }
}

struct App {
    width: f32,
    system_dark: bool,
    model: Model,
    backend: Arc<Mutex<Backend>>,
    snapshot: Snapshot,
    doctor: Option<DoctorReport>,
    viewers: BTreeMap<u32, Viewer>,
    pending: BTreeMap<String, Viewer>,
    window: Option<window::Id>,
    tray: Option<Tray>,
    events: Events,
    refreshing: bool,
    refresh_queued: bool,
    working: bool,
    exiting: bool,
    opts: Options,
    shot: u8,
    checking: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shortcut {
    Escape,
    Next,
    Previous,
    Page(Page),
    Refresh,
    Search,
}

fn shortcut(key: &Key, mods: Modifiers) -> Option<Shortcut> {
    match key.as_ref() {
        Key::Named(Named::Escape) => Some(Shortcut::Escape),
        Key::Named(Named::Tab) if mods.shift() => Some(Shortcut::Previous),
        Key::Named(Named::Tab) => Some(Shortcut::Next),
        Key::Character(c) if mods == Modifiers::CTRL => match c {
            "1" => Some(Shortcut::Page(Page::Viewer)),
            "2" => Some(Shortcut::Page(Page::Host)),
            "3" => Some(Shortcut::Page(Page::Settings)),
            "r" | "R" => Some(Shortcut::Refresh),
            "k" | "K" => Some(Shortcut::Search),
            _ => None,
        },
        _ => None,
    }
}

enum Msg {
    Key(window::Id, Shortcut),
    Resized((window::Id, Size)),
    LinkResult(u64, Result<Outcome>),
    SystemTheme(iced::theme::Mode),
    Act(Action),
    Event(Event),
    Opened(window::Id),
    Tick,
    Refreshed(Box<Snapshot>, Hosts),
    Discovered(Result<Vec<localdesk_transport::lan_mdns::MdnsServiceInfo>>),
    Report(DoctorReport),
    HostResult(state::Operation, u64, Result<Outcome>),
    Launched(String, Result<Box<tokio::process::Child>>),
    FocusFinished(ControlEndpoint, Result<()>),
    Ended(u32, bool),
    Finished(Result<()>, &'static str),
    Capture(window::Id),
    Captured(window::Screenshot),
    Closed(Option<window::Id>),
    Reopen,
    Quit,
}

impl std::fmt::Debug for Msg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DesktopMessage")
    }
}

fn later(ms: u64, msg: Msg) -> Task<Msg> {
    Task::perform(
        async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            msg
        },
        std::convert::identity,
    )
}

impl App {
    fn effective_theme(&self) -> Theme {
        use prefs::ThemePref::*;
        match self.opts.smoke_theme.unwrap_or(self.model.prefs.theme) {
            Dark => Theme::Dark,
            Light => Theme::Light,
            System if self.system_dark => Theme::Dark,
            System => Theme::Light,
        }
    }
    fn boot(
        opts: Options,
        backend: Arc<Mutex<Backend>>,
        events: Events,
        tray: Option<Tray>,
        system_dark: bool,
    ) -> (Self, Task<Msg>) {
        eprintln!("tray_available={}", tray.is_some());
        let prefs = prefs::Prefs::load();
        let failed = prefs.is_err();
        let mut model = Model::new(prefs.unwrap_or_default(), tray.is_some());
        if failed {
            model.notice = Some(NoticeKind::Warn.notice("偏好文件无效，已使用默认选项"));
        }
        if tray.is_none() {
            eprintln!("no usable tray host; close exits and minimized start disabled")
        }
        let show = !opts.minimized || !model.tray_available;
        let mut app = Self {
            system_dark,
            model,
            backend,
            events,
            opts,
            tray,
            width: 920.,
            snapshot: Snapshot::default(),
            viewers: BTreeMap::new(),
            pending: BTreeMap::new(),
            window: None,
            doctor: None,
            refreshing: false,
            refresh_queued: false,
            working: false,
            exiting: false,
            shot: 0,
            checking: false,
        };
        let task = if show { app.open() } else { app.refresh() };
        (
            app,
            Task::batch([task, iced::system::theme().map(Msg::SystemTheme)]),
        )
    }
    fn open(&mut self) -> Task<Msg> {
        if let Some(id) = self.window {
            return window::minimize(id, false)
                .chain(window::gain_focus(id))
                .chain(self.refresh());
        }
        let (id, task) = window::open(window::Settings {
            size: Size::new(920., 640.),
            min_size: Some(Size::new(800., 540.)),
            exit_on_close_request: false,
            icon: window::icon::from_rgba(icon::render_app_icon(64), 64, 64).ok(),
            #[cfg(target_os = "linux")]
            platform_specific: window::settings::PlatformSpecific {
                application_id: localdesk_control::icon::DESKTOP_APP_ID.into(),
                ..Default::default()
            },
            ..Default::default()
        });
        self.width = 920.;
        self.window = Some(id);
        Task::batch([task.map(Msg::Opened), self.refresh(), self.discover()])
    }
    fn subscription(&self) -> Subscription<Msg> {
        let mut subscriptions = vec![
            self.events.subscription().map(Msg::Event),
            iced::system::theme_changes().map(Msg::SystemTheme),
        ];
        if self.window.is_some() {
            subscriptions.push(window::resize_events().map(Msg::Resized));
            // TextInput can capture Escape itself. Observe it once at the window boundary.
            subscriptions.push(iced::event::listen_with(|event, _, id| {
                if let iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key,
                    modifiers,
                    repeat: false,
                    ..
                }) = event
                {
                    shortcut(&key, modifiers).map(|k| Msg::Key(id, k))
                } else {
                    None
                }
            }));
            subscriptions.push(window::close_requests().map(|_| Msg::Act(Action::Close)));
            subscriptions.push(iced::time::every(Duration::from_secs(2)).map(|_| Msg::Tick));
        }
        Subscription::batch(subscriptions)
    }
    fn view(&self, _: window::Id) -> Element<'_, Msg> {
        view::root(self).map(Msg::Act)
    }
    fn discover(&mut self) -> Task<Msg> {
        if self.opts.probe.is_some()
            || self.window.is_none()
            || self.model.page != Page::Viewer
            || self.model.discovering
        {
            return Task::none();
        }
        self.model.discovering = true;
        Task::perform(hosts::discover(Duration::from_millis(900)), Msg::Discovered)
    }
    fn refresh(&mut self) -> Task<Msg> {
        if self.refreshing {
            self.refresh_queued = true;
            return Task::none();
        }
        self.refreshing = true;
        let backend = self.backend.clone();
        Task::perform(
            async move {
                let s = backend.lock().await.refresh().await;
                (Box::new(s), load_hosts())
            },
            |(s, h)| Msg::Refreshed(s, h),
        )
    }
    fn update(&mut self, msg: Msg) -> Task<Msg> {
        if self.exiting && !matches!(msg, Msg::Quit | Msg::Ended(..) | Msg::Launched(..)) {
            return Task::none();
        }
        let task = self.dispatch(msg);
        if let Some(t) = &mut self.tray {
            use icon::{TrayHostStatus::*, TrayIconVariant, TraySurface::*};
            let surface = if platform_theme::taskbar_dark(self.system_dark) {
                DarkTaskbar
            } else {
                LightTaskbar
            };
            let (status, tooltip) = if self
                .snapshot
                .status
                .as_ref()
                .is_some_and(|s| s.active_viewer.is_some())
            {
                (Connected, "LocalDesk · 远端已连接")
            } else if self.snapshot.running() {
                (Running, "LocalDesk · 本机运行中")
            } else {
                (Stopped, "LocalDesk · 本机未启动")
            };
            t.sync(
                self.window.is_some() && self.model.prefs.close_to_tray,
                self.snapshot.running(),
                &self.model.hosts,
                TrayIconVariant { surface, status },
                tooltip,
            );
        }
        task
    }
    fn handle_key(&mut self, key: Shortcut) -> Task<Msg> {
        let a = match key {
            Shortcut::Escape => Action::Escape,
            Shortcut::Previous => return operation::focus_previous(),
            Shortcut::Next => return operation::focus_next(),
            _ if self.model.dialog.is_some() => return Task::none(),
            Shortcut::Search => {
                let focus = operation::focus("search");
                if self.model.page == Page::Viewer {
                    return focus;
                }
                return Task::batch([self.dispatch(Msg::Act(Action::Page(Page::Viewer))), focus]);
            }
            Shortcut::Page(page) => Action::Page(page),
            Shortcut::Refresh if self.model.page == Page::Settings => Action::Doctor,
            Shortcut::Refresh => Action::Refresh,
        };
        self.dispatch(Msg::Act(a))
    }

    fn dispatch(&mut self, msg: Msg) -> Task<Msg> {
        match msg {
            Msg::Resized((id, size)) if self.window == Some(id) => self.width = size.width,
            Msg::Key(id, key) if self.window == Some(id) => return self.handle_key(key),
            Msg::Key(..) | Msg::Resized(..) => {}
            Msg::LinkResult(epoch, result) => {
                self.working = false;
                if self.window.is_some()
                    && self.model.page == Page::Host
                    && epoch == self.model.reveal_epoch
                {
                    if let Ok(Outcome::Qr(info)) = result {
                        if let Some(mut link) = state::QrReveal::new(info).link() {
                            self.model.notice = Some(
                                NoticeKind::Success
                                    .notice("已复制含配对码的链接，请仅分享给可信设备"),
                            );
                            return iced::clipboard::write(std::mem::take(&mut link.0));
                        }
                    }
                    self.model.notice =
                        Some(NoticeKind::Error.notice("暂时无法生成配对链接，请检查局域网地址"));
                }
            }
            Msg::SystemTheme(mode) => {
                if mode != iced::theme::Mode::None {
                    self.system_dark = mode == iced::theme::Mode::Dark
                }
            }
            Msg::Act(a) | Msg::Event(Event::Act(a)) => {
                // iced disconnects the clipboard when the last window is destroyed.
                if self.window.is_none() && matches!(a, Action::Host(state::Operation::CopyToken)) {
                    return self.open().chain(Task::done(Msg::Act(a)));
                }
                if matches!(a, Action::Activate) {
                    eprintln!("Activate received")
                }
                let focus = match &a {
                    Action::Open(Dialog::Edit(_) | Dialog::Unlock(_)) => Some("dialog-input"),
                    Action::New | Action::Clear => Some("target"),
                    Action::Target(t) | Action::Filter(t) if Model::has_uri(t) => Some("token"),
                    Action::SubmitFilter
                        if self
                            .model
                            .host_filter
                            .trim()
                            .parse::<std::net::SocketAddr>()
                            .is_ok() =>
                    {
                        Some("token")
                    }
                    Action::Discovered(_, fp) if self.model.match_hint(fp).is_none() => {
                        Some("token")
                    }
                    _ => None,
                };
                let effect = self.model.update(a);
                let task = self.apply(effect);
                return if let Some(id) = focus {
                    Task::batch([
                        task,
                        operation::focus(if id == "token" && self.model.target.is_empty() {
                            "target"
                        } else {
                            id
                        }),
                    ])
                } else {
                    task
                };
            }
            #[cfg(target_os = "linux")]
            Msg::Event(Event::Lost) => {
                self.model.tray_available = false;
                self.tray = None;
                self.model.notice =
                    Some(NoticeKind::Warn.notice("托盘宿主已断开，关闭窗口将退出应用"));
                if self.window.is_none() {
                    return self.open();
                }
            }
            Msg::Opened(id) => {
                let focus = if self.model.page == Page::Viewer && self.model.selected().is_none() {
                    operation::focus("target")
                } else {
                    Task::none()
                };
                if self.opts.probe.is_some() {
                    eprintln!("window_opened {id:?}");
                    if self.shot == 0 || self.model.page == Page::Host {
                        return Task::batch([focus, later(850, Msg::Capture(id))]);
                    }
                }
                return focus;
            }
            Msg::Discovered(result) => {
                self.model.discovering = false;
                match result {
                    Ok(list) => self.model.discovered = list,
                    Err(_) => {
                        self.model.discovered.clear();
                        self.model.notice =
                            Some(NoticeKind::Warn.notice("局域网发现不可用，可手动输入地址"));
                    }
                }
            }
            Msg::Tick => return self.refresh(),
            Msg::Refreshed(s, hosts) => {
                self.refreshing = false;
                if self.opts.probe.is_some() {
                    if let Some(status) = &s.status {
                        eprintln!(
                            "Host connected pid={} monitors={}",
                            status.pid,
                            status.monitors.len()
                        );
                    }
                }
                self.model.host_changed(
                    self.snapshot.status.as_ref().map(|h| h.pid),
                    s.status.as_ref().map(|h| h.pid),
                );
                if s.status.is_some() || !(s.unreachable || s.running()) {
                    self.model.channel_dismissed = false;
                }
                self.snapshot = *s;
                match hosts {
                    Ok(h) => {
                        for v in self
                            .viewers
                            .values_mut()
                            .filter(|v| v.fingerprint.is_none())
                        {
                            v.fingerprint = h
                                .iter()
                                .find(|host| host.addrs.contains(&v.target))
                                .map(|host| host.fingerprint.clone());
                        }
                        self.model.hosts = h;
                        self.model.select_default();
                    }
                    Err(_) => {
                        self.model.notice = Some(NoticeKind::Error.notice("无法读取已保存主机"))
                    }
                }
                if std::mem::take(&mut self.refresh_queued) {
                    return self.refresh();
                }
            }
            Msg::Report(report) => {
                self.doctor = Some(report);
                self.checking = false;
            }
            Msg::HostResult(op, epoch, result) => {
                use state::Operation::{Elevate, Fallback, Restart, Start};
                let follow_up = self.window.is_none()
                    && matches!(op, Start | Restart | Fallback | Elevate)
                    && matches!(result, Ok(Outcome::Done(_)));
                self.working = false;
                match result {
                    Ok(Outcome::Done(s)) => self.model.notice = Some(NoticeKind::Success.notice(s)),
                    #[cfg(windows)]
                    Ok(Outcome::ElevationRequired) => {
                        self.model.dialog = Some(state::Dialog::Elevation);
                        return self.open();
                    }
                    Ok(Outcome::Qr(info)) => {
                        if self.window.is_some()
                            && self.model.page == Page::Host
                            && epoch == self.model.reveal_epoch
                        {
                            self.model.qr = Some(state::QrReveal::new(info));
                        }
                    }
                    Ok(Outcome::Reveal(token)) => {
                        if self.window.is_some()
                            && self.model.page == Page::Host
                            && epoch == self.model.reveal_epoch
                        {
                            self.model.revealed = Some(token);
                        }
                    }
                    Ok(Outcome::Copy(token)) => {
                        self.model.notice =
                            Some(NoticeKind::Success.notice("配对码已复制，请注意剪贴板隐私"));
                        return iced::clipboard::write(token.as_str().into());
                    }
                    Err(_) => {
                        self.model.notice = Some(
                            NoticeKind::Error
                                .notice("操作失败，请查看设置与诊断，确认权限和本机 Host 版本"),
                        );
                        if self.window.is_none() {
                            return self.open();
                        }
                    }
                }
                // A scheduled task or portal may still be starting without a window timer.
                let refresh = self.refresh();
                return if follow_up {
                    Task::batch([refresh, later(1000, Msg::Tick)])
                } else {
                    refresh
                };
            }
            Msg::Launched(key, result) => {
                let Some(mut viewer) = self.pending.remove(&key) else {
                    return Task::none();
                };
                if let Ok(child) = result {
                    if let Some(pid) = child.id() {
                        let (force, rx) = oneshot::channel();
                        viewer.force_kill = Some(force);
                        let action = if self.exiting {
                            close_viewer(&mut viewer)
                        } else if std::mem::take(&mut viewer.focus_when_ready) {
                            focus_viewer(&mut viewer)
                        } else {
                            Task::none()
                        };
                        self.viewers.insert(pid, viewer);
                        return Task::batch([
                            action,
                            Task::perform(launcher::watch(*child, rx), move |status| {
                                Msg::Ended(pid, status.is_ok_and(|s| s.success()))
                            }),
                            later(1200, Msg::Tick),
                        ]);
                    }
                }
                if self.exiting {
                    return self.apply(Effect::Exit);
                }
                self.model.notice =
                    Some(NoticeKind::Error.notice("无法启动查看器，请检查同目录的 localdesk 程序"));
                return self.open();
            }
            Msg::FocusFinished(endpoint, result) => {
                // A process can exit (and its PID can be reused) before the reply.
                let Some(viewer) = self.viewers.values_mut().find(|v| {
                    v.control.as_str() == endpoint.as_str()
                }) else {
                    return Task::none();
                };
                viewer.focus_when_ready = false;
                self.model.notice = Some(if result.is_ok() {
                    NoticeKind::Success.notice("该主机窗口已打开，已切回前台")
                } else {
                    NoticeKind::Error.notice("无法唤醒查看器，请稍后重试")
                });
                return self.refresh();
            }
            Msg::Ended(pid, ok) => {
                self.viewers.remove(&pid);
                if self.exiting {
                    return self.apply(Effect::Exit);
                }
                if !ok {
                    self.model.notice =
                        Some(NoticeKind::Error.notice("连接异常结束，请核对地址、指纹和配对码"));
                    return self.open();
                }
                return self.refresh();
            }
            Msg::Finished(result, done) => {
                self.model.notice = Some(if result.is_ok() {
                    NoticeKind::Success.notice(done)
                } else {
                    NoticeKind::Error.notice("操作失败，请核对远端状态、密码或本地文件权限")
                });
                return self.refresh();
            }
            Msg::Capture(id) => {
                if self.window == Some(id) {
                    return window::screenshot(id).map(Msg::Captured);
                }
            }
            Msg::Captured(s) => {
                self.shot += 1;
                if let Some(dir) = &self.opts.probe {
                    if probe::save(dir, self.shot, &s).is_err() {
                        eprintln!("screenshot failed");
                        return self.apply(Effect::Exit);
                    }
                    eprintln!("shot{} {}x{}", self.shot, s.size.width, s.size.height);
                    if self.shot == 1 {
                        let close = self.model.update(Action::Close);
                        if matches!(close, Effect::Hide) {
                            return self.apply(close).chain(window::latest().map(Msg::Closed));
                        }
                        return self.apply(close);
                    }
                    return self.apply(Effect::Exit);
                }
            }
            Msg::Closed(None) => {
                eprintln!("resident windows=0 polling=off");
                return later(1200, Msg::Reopen);
            }
            Msg::Closed(Some(_)) => {
                eprintln!("probe window still open");
                return self.apply(Effect::Exit);
            }
            Msg::Reopen => {
                eprintln!("resident gap ended");
                self.model.page = Page::Host;
                if let Some(id) = self.window {
                    return later(650, Msg::Capture(id));
                }
                return self.open();
            }
            Msg::Quit => return iced::exit(),
        }
        Task::none()
    }
    fn apply(&mut self, effect: Effect) -> Task<Msg> {
        let backend = self.backend.clone();
        match effect {
            Effect::None => Task::none(),
            Effect::Save => {
                if self.model.prefs.save().is_err() {
                    self.model.notice = Some(NoticeKind::Error.notice("偏好设置写入失败"));
                }
                Task::none()
            }
            Effect::Launch(req) => {
                match launcher::plan_launch(req, self.viewers.values_mut(), self.pending.values_mut()) {
                    Ok(LaunchDecision::Focus(viewer)) => focus_viewer(viewer),
                    Ok(LaunchDecision::Pending) => Task::none(),
                    Ok(LaunchDecision::Start(viewer, spec)) => {
                        let key = viewer.control.as_str().to_owned();
                        self.pending.insert(key.clone(), viewer);
                        Task::perform(launcher::spawn_viewer(spec), move |r| {
                            Msg::Launched(key.clone(), r.map(Box::new))
                        })
                    }
                    Err(_) => {
                        self.model.notice =
                            Some(NoticeKind::Error.notice("查看器参数或控制端点无效"));
                        Task::none()
                    }
                }
            }
            Effect::FocusViewer(pid) => self
                .viewers
                .get_mut(&pid)
                .map_or_else(Task::none, focus_viewer),
            Effect::CloseViewer(pid) => self
                .viewers
                .get_mut(&pid)
                .map_or_else(Task::none, close_viewer),
            Effect::Alias(..) | Effect::Forget(_) | Effect::Wake(_) => {
                let done = if matches!(effect, Effect::Wake(_)) {
                    "已发送唤醒包"
                } else {
                    "已更新主机列表"
                };
                Task::perform(
                    async move {
                        let mut kh = hosts::load_default_known_hosts()?.context("无法读取主机")?;
                        match effect {
                            Effect::Alias(addr, name, mac) => hosts::edit_host(
                                &mut kh,
                                addr,
                                (!name.is_empty()).then_some(name),
                                mac,
                            ),
                            Effect::Forget(addr) => hosts::forget_host(&mut kh, addr),
                            Effect::Wake(addr) => hosts::wake_host(&kh, addr),
                            _ => bail!("无效的主机操作"),
                        }
                    },
                    move |r| Msg::Finished(r, done),
                )
            }
            Effect::Unlock(addr, password) => {
                self.model.notice = Some(NoticeKind::Info.notice("正在请求远端解锁…"));
                Task::perform(
                    async move {
                        let opts = localdesk_session::UnlockOptions {
                            addr,
                            fingerprint: None,
                            token: None,
                            alias: None,
                            tofu: false,
                            persist_known_host: true,
                        };
                        let mut password = password;
                        localdesk_session::run_unlock_with_password(opts, move |_| {
                            Ok(std::mem::take(&mut password.0))
                        })
                        .await
                        .map(|_| ())
                    },
                    |r| Msg::Finished(r, "远端已解锁"),
                )
            }
            Effect::Host(op) => {
                if self.working {
                    self.model.notice = Some(NoticeKind::Warn.notice("正在处理上一项操作"));
                    return Task::none();
                }
                self.working = true;
                let epoch = self.model.reveal_epoch;
                let mdns = self.model.prefs.mdns_broadcast;
                Task::perform(
                    async move {
                        let mut backend = backend.lock().await;
                        backend.mdns_broadcast = mdns;
                        backend.execute(op).await
                    },
                    move |result| Msg::HostResult(op, epoch, result),
                )
            }
            Effect::CopyLink => {
                if self.working || self.window.is_none() || self.model.page != Page::Host {
                    return Task::none();
                }
                self.working = true;
                let epoch = self.model.reveal_epoch;
                Task::perform(
                    async move {
                        backend
                            .lock()
                            .await
                            .execute(state::Operation::RevealQr)
                            .await
                    },
                    move |r| Msg::LinkResult(epoch, r),
                )
            }
            Effect::Clipboard(value) => {
                self.model.notice = Some(NoticeKind::Success.notice("已复制"));
                iced::clipboard::write(value)
            }
            Effect::Doctor => {
                if self.checking {
                    return Task::none();
                }
                self.checking = true;
                Task::perform(doctor::collect_doctor_report(), Msg::Report)
            }
            Effect::Refresh => Task::batch([self.refresh(), self.discover()]),
            Effect::Hide => {
                self.model.invalidate_reveal();
                if let Some(id) = self.window.take() {
                    return window::close(id);
                }
                Task::none()
            }
            Effect::Activate => self.open(),
            Effect::Exit => {
                self.model.invalidate_reveal();
                self.exiting = true;
                if !self.viewers.is_empty() || !self.pending.is_empty() {
                    return Task::batch(
                        self.viewers
                            .values_mut()
                            .map(close_viewer)
                            .collect::<Vec<_>>(),
                    );
                }
                Task::perform(
                    async move {
                        let _ = backend.lock().await.exit().await;
                    },
                    |_| Msg::Quit,
                )
            }
        }
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;

    pub(super) fn test_app() -> App {
        let (_, rx) = mpsc::unbounded_channel();
        App {
            system_dark: false,
            model: Model::new(prefs::Prefs::default(), true),
            backend: Arc::new(Mutex::new(Backend::new(
                ControlEndpoint::custom("unused"),
                true,
            ))),
            width: 920.,
            snapshot: Snapshot::default(),
            doctor: None,
            viewers: BTreeMap::new(),
            pending: BTreeMap::new(),
            window: None,
            tray: None,
            events: Events::new(rx),
            refreshing: false,
            refresh_queued: false,
            working: false,
            exiting: false,
            opts: Options::default(),
            shot: 0,
            checking: false,
        }
    }

    #[test]
    fn rapid_connect_coalesces_until_matching_focus_completion() -> Result<()> {
        let mut app = test_app();
        let addr = "127.0.0.1:9443".parse()?;
        let request = || launcher::ViewerLaunchRequest {
            addr,
            fingerprint: Some("ab".repeat(32)),
            alias: None,
            tofu: false,
            token: None,
            options: prefs::Prefs::default(),
            view_only: true,
        };
        let _spawn = app.apply(Effect::Launch(request()));
        let (_, viewer) = app.pending.pop_first().context("pending viewer")?;
        let endpoint = viewer.control.clone();
        app.viewers.insert(42, viewer);
        for clicks in 2..=5 {
            let tasks: usize = (0..clicks)
                .map(|_| app.apply(Effect::Launch(request())).units())
                .sum();
            assert_eq!(tasks, 1, "{clicks} clicks must enqueue just one focus task");
            let _stale = app.dispatch(Msg::FocusFinished(ControlEndpoint::custom("old"), Ok(())));
            assert_eq!(app.apply(Effect::FocusViewer(42)).units(), 0);
            let result = if clicks % 2 == 0 { Ok(()) } else { Err(anyhow::anyhow!("timeout")) };
            let _done = app.dispatch(Msg::FocusFinished(endpoint.clone(), result));
            assert_eq!(app.apply(Effect::FocusViewer(42)).units(), 1);
            assert_eq!(app.apply(Effect::Launch(request())).units(), 0);
            let _done = app.dispatch(Msg::FocusFinished(endpoint.clone(), Ok(())));
        }
        Ok(())
    }

    #[test]
    fn system_and_manual_theme_preferences() {
        let mut app = test_app();
        assert_eq!(app.effective_theme(), Theme::Light);
        let _task = app.dispatch(Msg::SystemTheme(iced::theme::Mode::Dark));
        assert_eq!(app.effective_theme(), Theme::Dark);
        assert!(matches!(
            app.model.update(Action::Theme(prefs::ThemePref::Light)),
            Effect::Save
        ));
        assert_eq!(app.effective_theme(), Theme::Light);
        app.system_dark = false;
        app.model.update(Action::Theme(prefs::ThemePref::Dark));
        assert_eq!(app.effective_theme(), Theme::Dark);
    }

    #[test]
    fn late_qr_after_reopening_is_discarded() -> Result<()> {
        use localdesk_control::{identity::SecretToken, protocol::PairingInfoSnapshot};
        let mut app = test_app();
        app.window = Some(window::Id::unique());
        app.model.page = Page::Host;
        let epoch = app.model.reveal_epoch;
        app.model.update(Action::Close);
        app.model.update(Action::Page(Page::Host));
        let info = PairingInfoSnapshot {
            addr: "10.0.0.2:9443".parse()?,
            fingerprint: "ab".repeat(32),
            pairing_token: SecretToken::new("private".into())?,
            lan_ips: vec![],
        };
        let _task = app.dispatch(Msg::HostResult(
            state::Operation::RevealQr,
            epoch,
            Ok(Outcome::Qr(info)),
        ));
        assert!(app.model.qr.is_none());
        Ok(())
    }

    #[test]
    fn r1_refresh_during_inflight_runs_once_after_completion() {
        let mut app = test_app();
        let _first = app.refresh();
        let _second = app.refresh();
        let _third = app.refresh();
        let complete = || Msg::Refreshed(Box::default(), Ok(vec![]));
        let _follow_up = app.update(complete());
        assert!(app.refreshing, "a pending refresh was lost");
        let _done = app.update(complete());
        assert!(!app.refreshing, "requests must coalesce, not start polling");
    }
}

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;
