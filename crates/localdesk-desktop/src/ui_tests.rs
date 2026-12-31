fn validate_tokens(source: &str) -> Result<(), String> {
    let compact = source
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>();
    if compact.contains("from_rgb") {
        return Err("inline color".into());
    }
    for call in compact.split(".spacing(").skip(1) {
        let arg = call
            .split(')')
            .next()
            .unwrap_or_default()
            .trim_end_matches(',');
        if !matches!(arg, "XS" | "SM" | "MD" | "LG" | "XL" | "0") {
            return Err(format!("unregistered spacing {arg}"));
        }
    }
    Ok(())
}

#[test]
fn reject_literal_mutations() {
    for sample in [
        "Color::from_rgb8(20, 66, 162)",
        "Color :: from_rgba(0.,0.,0.,1.)",
        "row![].spacing(13)",
        "c .spacing ( 7.0 )",
    ] {
        println!(
            "{sample} rejected: {}",
            validate_tokens(sample).unwrap_err()
        );
    }
    assert!(validate_tokens("row![a,b].spacing(MD)").is_ok());
}
#[test]
fn view_token_discipline() {
    for source in [include_str!("view.rs"), include_str!("components.rs")] {
        assert_eq!(validate_tokens(source), Ok(()));
        assert!(!source.contains("历史地址 0") && !source.contains("MAC 未设置"));
    }
}

use super::*;
use crate::{
    components::{self, ButtonVariant::*, Validation},
    tokens::Tokens,
};
use iced::{
    advanced::{
        clipboard, mouse,
        renderer::{self, Headless as _},
        widget::{operation::focusable, Id, Operation},
    },
    widget::{button, text_input},
    Pixels, Rectangle,
};
use iced_runtime::user_interface::{Cache, UserInterface};
use localdesk_control::{
    doctor::{build_linux_doctor_report, LinuxReadiness},
    identity::SecretToken,
    monitors::LocalMonitorInfo,
    protocol::{
        ActiveViewerSnapshot, HostMonitorSnapshot, HostRunMode, HostStatusSnapshot,
        PairingInfoSnapshot, CONTROL_PROTOCOL_VERSION,
    },
    supervisor::HostServiceState,
};
use localdesk_proto::{ChromaFormat, NegotiatedVideo, VideoCodec};
use localdesk_transport::lan_mdns::{MdnsServiceInfo, ShortFingerprint};
use std::net::Ipv4Addr;

#[test]
fn keyboard_flow_and_modal_isolation() {
    let mut app = refresh_tests::test_app();
    let id = window::Id::unique();
    app.window = Some(id);
    for (k, page) in [
        ("2", Page::Host),
        ("3", Page::Settings),
        ("1", Page::Viewer),
    ] {
        let key = Key::Character(k.into());
        let cmd = shortcut(&key, Modifiers::CTRL).unwrap();
        assert_eq!(cmd, Shortcut::Page(page));
        let _task = app.dispatch(Msg::Key(id, cmd));
        assert_eq!(app.model.page, page);
        assert!(shortcut(&key, Modifiers::NONE).is_none());
    }
    assert_eq!(
        shortcut(&Key::Named(Named::Tab), Modifiers::SHIFT),
        Some(Shortcut::Previous)
    );
    assert_eq!(
        shortcut(&Key::Named(Named::Tab), Modifiers::NONE),
        Some(Shortcut::Next)
    );
    assert_eq!(
        shortcut(&Key::Character("k".into()), Modifiers::CTRL),
        Some(Shortcut::Search)
    );
    assert_eq!(
        shortcut(&Key::Character("r".into()), Modifiers::CTRL),
        Some(Shortcut::Refresh)
    );
    let _task = app.dispatch(Msg::Act(Action::Open(Dialog::RotateToken)));
    let _task = app.dispatch(Msg::Key(id, Shortcut::Page(Page::Host)));
    assert_eq!(app.model.page, Page::Viewer);
    let cmd = shortcut(&Key::Named(Named::Escape), Modifiers::NONE).unwrap();
    let _task = app.dispatch(Msg::Key(id, cmd));
    assert!(app.model.dialog.is_none());
    let _task = app.dispatch(Msg::Resized((id, Size::new(800., 540.))));
    assert_eq!(app.width, 800.);
    app.window = None;
    let _task = app.dispatch(Msg::Key(id, Shortcut::Page(Page::Host)));
    assert_eq!(app.model.page, Page::Viewer);
    assert_eq!(
        iced::advanced::subscription::into_recipes(app.subscription()).len(),
        2
    );
}

#[test]
fn notice_kinds_preserve_outcome_semantics() {
    let mut app = refresh_tests::test_app();
    let _task = app.dispatch(Msg::Discovered(Err(anyhow::anyhow!("private"))));
    assert_eq!(app.model.notice.unwrap().kind, NoticeKind::Warn);
    let _task = app.dispatch(Msg::Finished(Ok(()), "已发送唤醒包"));
    assert_eq!(app.model.notice.unwrap().kind, NoticeKind::Success);
    let _task = app.dispatch(Msg::Finished(Err(anyhow::anyhow!("private")), "成功"));
    let err = app.model.notice.unwrap();
    assert_eq!(err.kind, NoticeKind::Error);
    assert!(!err.message.contains("private"));
    app.model.update(Action::SubmitFilter);
    assert_eq!(app.model.notice.unwrap().kind, NoticeKind::Info);
}

#[test]
fn button_and_input_states_are_distinct() {
    for p in [Tokens::light(), Tokens::dark()] {
        for v in [Primary, Tinted, Subtle, Ghost, Danger] {
            use button::Status::*;
            let states =
                [Active, Hovered, Pressed, Disabled].map(|s| components::button_style(p, v, s));
            for (i, state) in states.iter().enumerate() {
                assert!(!states[..i].contains(state), "{v:?} {i}");
            }
        }
        use text_input::Status::*;
        let states = [Active, Hovered, Focused { is_hovered: false }, Disabled]
            .map(|s| components::input_style(p, s, Validation::Normal));
        let error = components::input_style(p, Focused { is_hovered: true }, Validation::Error);
        assert_eq!((error.border.width, error.border.color), (1.8, p.danger));
        assert_eq!(
            (states[2].border.width, states[2].border.color),
            (1.8, p.focus)
        );
        for (i, state) in states.iter().enumerate() {
            assert!(!states[..i].contains(state) && state != &error);
        }
    }
}

#[test]
fn explicit_copy_without_display_and_stale_response_guard() {
    let mut app = refresh_tests::test_app();
    app.model.page = Page::Host;
    app.window = Some(window::Id::unique());
    let epoch = app.model.reveal_epoch;
    assert!(matches!(app.model.update(Action::CopyQr), Effect::CopyLink));
    assert!(app.model.qr.is_none());
    app.model.update(Action::Close);
    app.model.update(Action::Page(Page::Host));
    let _task = app.dispatch(Msg::LinkResult(epoch, Ok(Outcome::Qr(pairing_info()))));
    assert!(app.model.qr.is_none() && app.model.notice.is_none());
}

fn running() -> Snapshot {
    let fp = "7f0db6aa04b049c0024d449843d52f3534749fe0ec38f019cacd7b7a41fd7f40".to_string();
    Snapshot {
        status: Some(HostStatusSnapshot {
            version: CONTROL_PROTOCOL_VERSION,
            pid: 1168302,
            addr: "0.0.0.0:9443".parse().unwrap(),
            fingerprint: fp,
            run_mode: HostRunMode::SystemdUser,
            persistent: true,
            monitors: vec![
                HostMonitorSnapshot {
                    index: 0,
                    name: "DP-1 (Dell U2723QE)".into(),
                    width: 2560,
                    height: 1440,
                    is_primary: true,
                },
                HostMonitorSnapshot {
                    index: 1,
                    name: "HDMI-1".into(),
                    width: 1920,
                    height: 1080,
                    is_primary: false,
                },
            ],
            active_monitor: 0,
            active_viewer: Some(ActiveViewerSnapshot {
                peer_addr: "192.168.1.42:54321".parse().unwrap(),
                client_name: "Studio-Win11".into(),
                negotiated_video: NegotiatedVideo::Stream {
                    codec: VideoCodec::Hevc,
                    chroma: ChromaFormat::Yuv444,
                    intra_refresh: false,
                },
                video_disabled: false,
                rtt_us: 2400,
            }),
            capture_state: "streaming".into(),
            encoder: "nvenc_hevc".into(),
        }),
        service: Some(HostServiceState::Running),
        local: vec![],
        addresses: "192.168.1.10:9443".into(),
        unreachable: false,
    }
}

fn pairing_info() -> PairingInfoSnapshot {
    PairingInfoSnapshot {
        addr: "0.0.0.0:9443".parse().unwrap(),
        lan_ips: vec![
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(10, 100, 50, 10),
        ],
        fingerprint: "7f0db6aa04b049c0024d449843d52f3534749fe0ec38f019cacd7b7a41fd7f40".into(),
        pairing_token: SecretToken::new("K7P4-M9Q2".into()).unwrap(),
    }
}

fn sample_doctor() -> DoctorReport {
    build_linux_doctor_report(LinuxReadiness {
        session_type: Some("wayland".into()),
        wayland_display: Some("wayland-0".into()),
        portal: true,
        rd_present: true,
        rd_private: true,
        rd_path: "/home/user/.config/localdesk/wayland_rd_restore_token".into(),
        sc_path: None,
        outputs: Some(Ok(vec![
            "DP-1 (2560x1440)".into(),
            "HDMI-1 (1920x1080)".into(),
        ])),
        gdm: false,
        locked: Some(false),
        enabled: "enabled".into(),
        active: "active".into(),
        autologin: None,
        autolock: "disabled".into(),
        config: "/etc/gdm3/custom.conf".into(),
    })
}

fn monitors() -> Vec<LocalMonitorInfo> {
    vec![
        LocalMonitorInfo {
            index: 0,
            name: "HDMI-1".into(),
            model: "Dell".into(),
            width: 1920,
            height: 1080,
            left: 0,
            top: 0,
            is_primary: true,
            refresh_hz: Some(60.0),
            scale: Some(1.0),
        },
        LocalMonitorInfo {
            index: 1,
            name: "eDP-1".into(),
            model: "Built-in".into(),
            width: 1920,
            height: 1080,
            left: 1920,
            top: 0,
            is_primary: false,
            refresh_hz: Some(60.0),
            scale: Some(1.0),
        },
    ]
}
fn populated(dark: bool) -> App {
    let mut app = refresh_tests::test_app();
    app.system_dark = dark;
    app.snapshot = running();
    for (ip, alias, fp) in [
        (
            42,
            "Studio-Win11",
            "a1b2c3d4e5f60718293a4b5c6d7e8f90".repeat(2),
        ),
        (
            88,
            "Ubuntu-Workstation",
            "99887766554433221100ffeeddccbbaa".repeat(2),
        ),
        (64, "Lab-Server-GPU", "ab".repeat(32)),
    ] {
        let addr = std::net::SocketAddr::from(([192, 168, 1, ip], 9443));
        let mut addrs = vec![addr];
        if ip == 42 {
            addrs.push("10.0.0.42:9443".parse().unwrap());
        }
        app.model.hosts.push(HostSummary {
            addr,
            addrs,
            mac: (ip == 42).then(|| "AA:BB:CC:DD:EE:FF".into()),
            alias: Some(alias.into()),
            fingerprint_short: hosts::short_fingerprint(&fp),
            fingerprint: fp,
        });
    }
    app.model.select_default();
    for (ip, name, prefix) in [
        (42, "Studio-Win11", "a1b2c3d4e5f6"),
        (105, "MacMini-Lab", "deadbeef1234"),
    ] {
        app.model.discovered.push(MdnsServiceInfo {
            instance_name: name.into(),
            host_name: name.into(),
            ipv4_addrs: vec![Ipv4Addr::new(192, 168, 1, ip)],
            port: 9443,
            short_fingerprint: ShortFingerprint::new(prefix).unwrap(),
        });
    }
    app.viewers.insert(
        48291,
        Viewer {
            target: app.model.hosts[0].addr,
            fingerprint: Some(app.model.hosts[0].fingerprint.clone()),
            control: ControlEndpoint::custom("unused"),
            force_kill: Some(oneshot::channel().0),
            focus_when_ready: false,
        },
    );
    app
}

#[derive(Default)]
struct LayoutAudit {
    containers: Vec<(Id, Rectangle)>,
    fields: Vec<(Id, bool)>,
    texts: Vec<(String, Rectangle)>,
    overflow: Vec<f32>,
}
impl Operation for LayoutAudit {
    fn traverse(&mut self, f: &mut dyn FnMut(&mut dyn Operation)) {
        f(self)
    }
    fn container(&mut self, id: Option<&Id>, b: Rectangle) {
        if let Some(id) = id {
            self.containers.push((id.clone(), b));
        }
    }
    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn focusable::Focusable) {
        if let Some(id) = id {
            self.fields.push((id.clone(), state.is_focused()));
        }
    }
    fn text(&mut self, _: Option<&Id>, b: Rectangle, text: &str) {
        self.texts.push((text.into(), b));
    }
    fn scrollable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        _: iced::Vector,
        _: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if content.height > bounds.height + 1. {
            self.overflow.push(content.height - bounds.height);
        }
    }
}
impl LayoutAudit {
    fn bounds(&self, name: &'static str) -> Option<Rectangle> {
        self.containers
            .iter()
            .find(|(id, _)| *id == Id::from(name))
            .map(|(_, r)| *r)
    }
    fn primaries(&self) -> usize {
        self.containers
            .iter()
            .filter(|(id, _)| *id == Id::from("primary"))
            .count()
    }
}
fn render(
    app: &App,
    height: u32,
    focus: Option<&'static str>,
) -> (window::Screenshot, LayoutAudit) {
    let mut renderer = iced_tiny_skia::Renderer::new(tokens::font_regular(), Pixels(16.));
    let mut ui = UserInterface::build(
        view::root(app),
        Size::new(app.width, height as f32),
        Cache::new(),
        &mut renderer,
    );
    if let Some(id) = focus {
        ui.operate(&renderer, &mut focusable::focus(Id::from(id)));
    }
    let _ = ui.update(
        &[iced::Event::Window(window::Event::RedrawRequested(
            iced::time::Instant::now(),
        ))],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard::Null,
        &mut vec![],
    );
    let mut audit = LayoutAudit::default();
    ui.operate(&renderer, &mut audit);
    let theme = app.effective_theme();
    ui.draw(
        &mut renderer,
        &theme,
        &renderer::Style::default(),
        mouse::Cursor::Unavailable,
    );
    let size = Size::new(app.width as u32, height);
    let bytes = renderer.screenshot(size, 1., Tokens::of(&theme).bg);
    (window::Screenshot::new(bytes, size, 1.), audit)
}

fn capture(app: &mut App, name: &str, width: u32, focus: Option<&'static str>) -> Result<()> {
    let height = if width == 800 { 540 } else { 640 };
    app.width = width as f32;
    let (shot, audit) = render(app, height, focus);
    assert_eq!(shot.size, Size::new(width, height));
    assert_eq!(shot.rgba.len(), (width * height * 4) as usize);
    assert!(
        shot.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p.as_slice() != &shot.rgba[0..4])
            .count()
            > 5000
    );
    let expected = match app.model.dialog {
        Some(Dialog::Forget(_) | Dialog::RotateToken) => 0,
        Some(_) => 1,
        None => usize::from(app.model.page != Page::Settings),
    };
    assert_eq!(
        audit.primaries(),
        expected,
        "{name}: incorrect primary count"
    );
    assert!(
        audit.overflow.is_empty(),
        "{name}: clipped content {:?}",
        audit.overflow
    );
    if let Some(dir) = std::env::var_os("LOCALDESK_UI_SNAPSHOT_DIR") {
        let dir = PathBuf::from(dir);
        probe::save(&dir, 98, &shot)?;
        let png = dir.join("shot98.png");
        let bytes = std::fs::read(&png)?;
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&bytes[16..20], &width.to_be_bytes());
        assert_eq!(&bytes[20..24], &height.to_be_bytes());
        std::fs::rename(png, dir.join(format!("{name}_{width}x{height}.png")))?;
    }
    println!(
        "{name}: {width}x{height}, primary={}, overflow={:?}, fields={:?}, geometry={:?}",
        audit.primaries(),
        audit.overflow,
        audit.fields,
        audit.containers
    );
    if let Some(id) = focus {
        assert!(audit.fields.contains(&(Id::from(id), true)), "{name}");
    }
    if let Some(dock) = audit.bounds("dock") {
        let directory = audit.bounds("directory").unwrap();
        assert_eq!(directory.width, if width == 800 { 224. } else { 264. });
        assert!((directory.y + directory.height - dock.y - dock.height).abs() <= 1.);
    }
    let qr = audit.bounds("compact-qr");
    assert_eq!(
        qr.is_some(),
        app.model.dialog.is_none() && app.model.page == Page::Host && app.model.qr.is_some(),
        "{name}"
    );
    if let Some(qr) = qr {
        let side = if width == 800 { 126. } else { 148. };
        assert_eq!(qr.size(), Size::new(side, side));
        let screens = audit.bounds("screens").unwrap();
        assert!(screens.y + screens.height <= height as f32);
        let code = app.model.qr.as_ref().unwrap().cached_qr.as_ref().unwrap();
        let n = code.size() + 2 * localdesk_control::qr::QUIET_ZONE;
        let step = side as usize / n;
        assert!(step > 0);
        let origin = |x: f32| (x + (side - (n * step) as f32) / 2.).round() as usize;
        let (x0, y0) = (origin(qr.x), origin(qr.y));
        for y in 0..n {
            for x in 0..n {
                let module = |v: usize| {
                    v.checked_sub(localdesk_control::qr::QUIET_ZONE)
                        .filter(|i| *i < code.size())
                };
                let dark = module(x)
                    .zip(module(y))
                    .is_some_and(|(x, y)| code.is_dark(x, y));
                let index = (y0 + y * step) * width as usize + x0 + x * step;
                assert_eq!(
                    shot.rgba[index * 4],
                    if dark { 0 } else { 255 },
                    "QR module ({x},{y})"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn offscreen_ui_snapshots() -> Result<()> {
    let mut app = populated(false);
    capture(&mut app, "c1_sequoia_refined_light", 920, None)?;
    app.system_dark = true;
    capture(&mut app, "c1_sequoia_refined_dark", 920, None)?;
    let mut empty = refresh_tests::test_app();
    empty.snapshot.service = Some(HostServiceState::Stopped);
    empty.model.discovering = true;
    capture(&mut empty, "01_c1_viewer_empty_light", 920, Some("target"))?;
    let uri = format!(
        "localdesk://pair?v=1&addr=192.168.1.105:9443&fp={}&name=MacMini-Lab&token=samplecode",
        "deadbeef12345678".repeat(4)
    );
    let mut new = populated(true);
    new.viewers.clear();
    new.model.update(Action::Filter(uri));
    capture(&mut new, "02_c1_viewer_new_pair_dark", 920, Some("token"))?;
    app.system_dark = false;
    capture(&mut app, "03_c1_viewer_narrow_light", 800, None)?;
    app.model.update(Action::Page(Page::Host));
    capture(&mut app, "11_c1_host_concealed_light", 920, None)?;
    app.system_dark = true;
    app.model.qr = Some(state::QrReveal::new(pairing_info()));
    app.model.revealed = Some(SecretToken::new("K7P4-M9Q2".into())?);
    capture(&mut app, "04_c1_host_running_dark", 920, None)?;
    capture(&mut app, "06_c1_host_narrow_dark", 800, None)?;
    app.model.update(Action::Open(Dialog::RotateToken));
    capture(&mut app, "12_c1_modal_rotate_dark", 800, None)?;
    empty.model.update(Action::Page(Page::Host));
    empty.snapshot.service = Some(HostServiceState::Running);
    empty.snapshot.unreachable = true;
    empty.snapshot.local = monitors();
    capture(&mut empty, "05_c1_host_error_light", 920, None)?;
    app.model.update(Action::Page(Page::Settings));
    app.doctor = Some(sample_doctor());
    app.system_dark = false;
    capture(&mut app, "07_c1_settings_light", 920, None)?;
    app.system_dark = true;
    capture(&mut app, "08_c1_settings_dark", 920, None)?;
    app.model.update(Action::Page(Page::Viewer));
    app.system_dark = false;
    let addr = app.model.hosts[0].addr;
    app.model.update(Action::Open(Dialog::Forget(addr)));
    capture(&mut app, "09_c1_modal_forget_light", 920, None)?;
    app.system_dark = true;
    app.model.update(Action::Open(Dialog::Edit(addr)));
    app.model.update(Action::Mac("not-a-valid-mac".into()));
    app.model.update(Action::Confirm);
    capture(
        &mut app,
        "10_c1_modal_edit_error_dark",
        920,
        Some("dialog-input"),
    )?;
    app.model.update(Action::Open(Dialog::Unlock(addr)));
    capture(
        &mut app,
        "13_c1_modal_unlock_dark",
        920,
        Some("dialog-input"),
    )?;
    app.model.update(Action::Open(Dialog::Elevation));
    capture(&mut app, "14_c1_modal_elevation_dark", 920, None)?;
    Ok(())
}

fn interact(app: &App, target: &str) -> Vec<Action> {
    let mut renderer = iced_tiny_skia::Renderer::new(tokens::font_regular(), Pixels(16.));
    let mut ui = UserInterface::build(
        view::root(app),
        Size::new(920., 640.),
        Cache::new(),
        &mut renderer,
    );
    let mut audit = LayoutAudit::default();
    ui.operate(&renderer, &mut audit);
    let b = audit
        .texts
        .iter()
        .find(|(s, _)| s == target)
        .unwrap_or_else(|| panic!("missing {target}"))
        .1;
    let mut messages = vec![];
    let _ = ui.update(
        &[
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(b.center()),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

#[test]
fn busy_buttons_never_dispatch_and_rotation_only_opens_sheet() {
    let mut app = populated(true);
    app.model.page = Page::Host;
    assert!(matches!(
        interact(&app, "轮换配对码").as_slice(),
        [Action::Open(Dialog::RotateToken)]
    ));
    assert!(matches!(
        interact(&app, "重启").as_slice(),
        [Action::Host(state::Operation::Restart)]
    ));
    app.working = true;
    for title in [
        "重启",
        "停止",
        "轮换配对码",
        "复制配对码",
        "显示配对二维码",
        "断开连接",
        "切换至此屏",
    ] {
        assert!(interact(&app, title).is_empty(), "{title}");
    }
    app.model.page = Page::Settings;
    app.checking = true;
    assert!(interact(&app, "正在检查…").is_empty());
    app.checking = false;
    assert!(matches!(
        interact(&app, "重新检查").as_slice(),
        [Action::Doctor]
    ));
}

#[test]
fn overlay_captures_pointer_and_scopes_tab_to_edit_fields() {
    let mut app = populated(true);
    app.model
        .update(Action::Open(Dialog::Edit(app.model.hosts[0].addr)));
    let mut renderer = iced_tiny_skia::Renderer::new(tokens::font_regular(), Pixels(16.));
    let mut ui = UserInterface::build(
        view::root(&app),
        Size::new(920., 640.),
        Cache::new(),
        &mut renderer,
    );
    ui.operate(&renderer, &mut focusable::focus(Id::from("dialog-input")));
    let mut messages = vec![];
    let _ = ui.update(
        &[
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(iced::Point::new(460., 32.)),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    assert!(messages.is_empty());
    ui.operate(&renderer, &mut focusable::focus(Id::from("dialog-input")));
    for (mut op, expected) in [
        (
            Box::new(focusable::focus_next()) as Box<dyn Operation>,
            "dialog-mac",
        ),
        (Box::new(focusable::focus_previous()), "dialog-input"),
    ] {
        ui.operate(&renderer, op.as_mut());
        if let iced::advanced::widget::operation::Outcome::Chain(mut next) = op.finish() {
            ui.operate(&renderer, next.as_mut());
        }
        let mut audit = LayoutAudit::default();
        ui.operate(&renderer, &mut audit);
        assert_eq!(audit.fields.len(), 2);
        assert!(audit.fields.contains(&(Id::from(expected), true)));
    }
}

#[test]
fn other_window_controls_survive_filter_selection_and_composition() {
    let mut app = populated(false);
    app.model.update(Action::Select(app.model.hosts[1].addr));
    app.model.update(Action::Filter("Ubuntu".into()));
    for _ in 0..2 {
        assert!(matches!(
            interact(&app, "切回窗口").as_slice(),
            [Action::FocusViewer(48291)]
        ));
        assert!(matches!(
            interact(&app, "关闭窗口").as_slice(),
            [Action::CloseViewer(48291)]
        ));
        app.model.update(Action::New);
    }
}

#[test]
fn nearby_address_has_its_own_line_at_minimum_width() {
    let mut app = populated(false);
    app.width = 800.;
    let (_, audit) = render(&app, 540, None);
    let bounds = |s: &str| audit.texts.iter().find(|(t, _)| t == s).unwrap().1;
    let address = bounds("192.168.1.105:9443");
    let badge = bounds("新");
    assert!(address.y >= badge.y + badge.height, "{address:?} {badge:?}");
    assert!(address.height < 18.);
}

#[test]
fn disclosure_controls_reveal_original_details_and_all_shortcuts() {
    use localdesk_control::{doctor::DoctorSeverity, shortcuts::DEFAULT_VIEWER_SHORTCUTS};
    let mut app = populated(false);
    app.model.page = Page::Settings;
    let report = sample_doctor();
    let passed = report
        .checks
        .iter()
        .filter(|c| c.severity == DoctorSeverity::Pass)
        .map(|c| c.detail.clone())
        .collect::<Vec<_>>();
    assert!(!passed.is_empty());
    app.doctor = Some(report);
    let (_, collapsed) = render(&app, 640, None);
    for detail in &passed {
        assert!(!collapsed.texts.iter().any(|(s, _)| s == detail));
    }
    assert!(matches!(
        interact(&app, "展开详情").as_slice(),
        [Action::TogglePassed]
    ));
    assert!(matches!(
        interact(&app, "查看全部 7 项").as_slice(),
        [Action::ToggleShortcuts]
    ));
    app.model.update(Action::TogglePassed);
    app.model.update(Action::ToggleShortcuts);
    let (_, expanded) = render(&app, 640, None);
    for detail in &passed {
        assert!(expanded.texts.iter().any(|(s, _)| s == detail));
    }
    assert_eq!(DEFAULT_VIEWER_SHORTCUTS.len(), 7);
    for spec in DEFAULT_VIEWER_SHORTCUTS {
        for text in [spec.name, spec.when] {
            assert!(expanded.texts.iter().any(|(s, _)| s == text), "{text}");
        }
    }
}
