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
                assert_eq!(state.shadow, iced::Shadow::default());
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
fn scroll_styles_have_no_shadow() {
    use iced::widget::scrollable::Status::*;
    for p in [Tokens::light(), Tokens::dark()] {
        for status in [
            Active {
                is_horizontal_scrollbar_disabled: true,
                is_vertical_scrollbar_disabled: false,
            },
            Hovered {
                is_horizontal_scrollbar_hovered: false,
                is_vertical_scrollbar_hovered: true,
                is_horizontal_scrollbar_disabled: true,
                is_vertical_scrollbar_disabled: false,
            },
            Dragged {
                is_horizontal_scrollbar_dragged: false,
                is_vertical_scrollbar_dragged: true,
                is_horizontal_scrollbar_disabled: true,
                is_vertical_scrollbar_disabled: false,
            },
        ] {
            let style = components::scroll_style(p, status);
            assert_eq!(style.container.shadow, iced::Shadow::default());
            assert_eq!(style.auto_scroll.shadow, iced::Shadow::default());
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
    let mut quads = renderer
        .layers()
        .iter()
        .flat_map(|layer| &layer.quads)
        .peekable();
    assert!(quads.peek().is_some());
    for (quad, _) in quads {
        assert_eq!(quad.shadow.color.a, 0., "{quad:?}");
        assert_eq!(quad.shadow, iced::Shadow::default(), "{quad:?}");
    }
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

// The window compositor reuses a BGRA buffer. A fresh screenshot per frame
// cannot catch drawing that escapes the damage rectangles.
mod repaint {
    use super::*;
    use iced::{Color, Point};
    use iced_tiny_skia::{graphics::Viewport, Renderer};

    // Track coverage per physical pixel. Do not sum region areas:
    // damage::group may return overlapping rectangles, including a full scrim.
    struct Coverage {
        map: Vec<u8>,
        width: usize,
        scale: f32,
    }
    impl Coverage {
        fn new(viewport: &Viewport, damage: &[Rectangle]) -> Self {
            let size = viewport.physical_size();
            let width = size.width as usize;
            let height = size.height as usize;
            let scale = viewport.scale_factor();
            let mut map = vec![0; width * height];
            for rect in damage {
                let r = *rect * scale;
                if r.width <= 0. || r.height <= 0. {
                    continue;
                }
                let x0 = (r.x.floor() as usize).min(width);
                let x1 = ((r.x + r.width).ceil() as usize).min(width);
                let y0 = r.y.floor() as usize;
                let y1 = ((r.y + r.height).ceil() as usize).min(height);
                for y in y0..y1 {
                    map[y * width + x0..y * width + x1].fill(1);
                }
            }
            Self { map, width, scale }
        }

        fn check(&self, label: &str) -> f32 {
            let count = self.map.iter().map(|&n| n as usize).sum::<usize>();
            let fraction = count as f32 / self.map.len() as f32;
            let bound = match label {
                "hover" | "press" | "release" => {
                    let px = |logical: f32| (logical * self.scale) as usize;
                    for y in px(20.)..px(44.) {
                        assert!(
                            !self.map[y * self.width + px(16.)..y * self.width + px(40.)]
                                .contains(&1),
                            "{label} damaged the logo"
                        );
                    }
                    0.05
                }
                "open" | "cancel" | "forget" | "dismiss" | "pair" | "host" | "settings" => {
                    assert!(count > 0, "{label} empty repaint");
                    return fraction;
                }
                _ => 0.85,
            };
            assert!(
                fraction > 0. && fraction < bound,
                "{label} coverage={fraction} limit={bound}"
            );
            fraction
        }

        fn contained(&self, previous: &[u8], current: &[u8]) -> bool {
            // First skip unchanged scanlines in bulk. Only inspect pixels
            // of rows the renderer actually touched.
            assert_eq!(previous.len(), 4 * self.map.len());
            assert_eq!(current.len(), previous.len());
            previous
                .chunks_exact(self.width * 4)
                .zip(current.chunks_exact(self.width * 4))
                .zip(self.map.chunks_exact(self.width))
                .all(|((old, new), mask)| {
                    old == new
                        || old
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .zip(new.as_chunks::<4>().0)
                            .zip(mask)
                            .all(|((a, b), &inside)| inside != 0 || a == b)
                })
        }
    }

    // Exact equality over the entire buffer also checks pixels outside
    // the union of all earlier repaints. No tolerance for rounding errors.
    fn pixel_diff(a: &[u8], b: &[u8]) -> (usize, u8, Option<usize>) {
        assert_eq!(a.len(), b.len());
        if a == b {
            return (0, 0, None);
        }
        let mut count = 0;
        let mut max_delta = 0;
        let mut first = None;
        for (i, (a, b)) in a
            .as_chunks::<4>()
            .0
            .iter()
            .zip(b.as_chunks::<4>().0)
            .enumerate()
        {
            if a != b {
                count += 1;
                first.get_or_insert(i);
                for (x, y) in a.iter().zip(b) {
                    max_delta = max_delta.max(x.abs_diff(*y));
                }
            }
        }
        (count, max_delta, first)
    }

    #[test]
    fn rejects_leak_drift_and_interior_error() {
        let viewport = Viewport::with_physical_size(Size::new(2, 1), 1.);
        let coverage = Coverage::new(&viewport, &[Rectangle::with_size(Size::new(1., 1.))]);
        let original = [20; 8];
        let mut leak = original;
        leak[4] += 1;
        assert!(!coverage.contained(&original, &leak));
        let mut drift = original;
        drift[0] += 4;
        assert_eq!(pixel_diff(&original, &drift), (1, 4, Some(0)));
        let mut inside = original;
        inside[0] += 3;
        assert!(coverage.contained(&original, &inside));
        assert_eq!(pixel_diff(&original, &inside), (1, 3, Some(0)));
    }

    struct Surface {
        viewport: Viewport,
        background: Color,
        pixels: Vec<u8>,
        mask: tiny_skia::Mask,
    }

    impl Surface {
        fn new(viewport: &Viewport, background: Color) -> Self {
            let size = viewport.physical_size();
            Self {
                viewport: viewport.clone(),
                background,
                pixels: vec![0; (size.width * size.height * 4) as usize],
                mask: tiny_skia::Mask::new(size.width, size.height).unwrap(),
            }
        }

        fn bounds(&self) -> Rectangle {
            Rectangle::with_size(self.viewport.logical_size())
        }

        fn draw(&mut self, renderer: &mut Renderer, damage: &[Rectangle]) {
            let size = self.viewport.physical_size();
            let mut pixels =
                tiny_skia::PixmapMut::from_bytes(&mut self.pixels, size.width, size.height)
                    .unwrap();
            renderer.draw(
                &mut pixels,
                &mut self.mask,
                &self.viewport,
                damage,
                self.background,
            );
        }

        fn present(
            &mut self,
            renderer: &mut Renderer,
            damage: &[Rectangle],
            label: &str,
            repeat: bool,
        ) {
            let coverage = Coverage::new(&self.viewport, damage);
            let fraction = coverage.check(label);
            let previous = self.pixels.clone();
            self.draw(renderer, damage);
            assert!(
                coverage.contained(&previous, &self.pixels),
                "{label}: wrote outside damage"
            );
            if repeat {
                let first = self.pixels.clone();
                for _ in 1..12 {
                    self.draw(renderer, damage);
                    assert_eq!(
                        pixel_diff(&first, &self.pixels),
                        (0, 0, None),
                        "{label}: repeated repaint drift"
                    );
                }
            }
            println!("damage {label} width={} scale={} coverage={fraction:.6} outside=0 rounds={} drift=0",
                self.viewport.logical_size().width, self.viewport.scale_factor(), if repeat {12} else {1});
        }

        fn compare(&self, renderer: &mut Renderer, label: &str, export: bool) -> usize {
            let mut full = Self::new(&self.viewport, self.background);
            full.draw(renderer, &[self.bounds()]);
            let size = self.viewport.physical_size();
            let (count, max_delta, first) = pixel_diff(&full.pixels, &self.pixels);
            let first = first.map(|i| (i as u32 % size.width, i as u32 / size.width));
            println!("{label} {size:?} scale={} diff_pixels={count} ({:.4}%) max_delta={max_delta} first={first:?}",
                self.viewport.scale_factor(), 100. * count as f32 / (size.width * size.height) as f32);
            if export {
                if let Some(dir) = std::env::var_os("LOCALDESK_RENDER_EVIDENCE_DIR") {
                    let dir = PathBuf::from(dir);
                    let stage =
                        std::env::var("LOCALDESK_RENDER_STAGE").unwrap_or_else(|_| "after".into());
                    let diff = self
                        .pixels
                        .iter()
                        .zip(&full.pixels)
                        .enumerate()
                        .map(|(i, (a, b))| {
                            if i % 4 == 3 {
                                255
                            } else {
                                a.abs_diff(*b).saturating_mul(8)
                            }
                        })
                        .collect::<Vec<_>>();
                    for (kind, bytes) in [
                        ("incremental", &self.pixels),
                        ("full", &full.pixels),
                        ("diff", &diff),
                    ] {
                        let mut rgba = bytes.clone();
                        for pixel in rgba.as_chunks_mut::<4>().0 {
                            pixel.swap(0, 2);
                        }
                        let shot =
                            window::Screenshot::new(rgba, size, self.viewport.scale_factor());
                        let index = if label.starts_with("viewer") { 97 } else { 96 };
                        probe::save(&dir, index, &shot).unwrap();
                        std::fs::rename(
                            dir.join(format!("shot{index}.png")),
                            dir.join(format!("{stage}_{label}_{kind}.png")),
                        )
                        .unwrap();
                    }
                }
            }
            count
        }

        fn stress(&mut self, renderer: &mut Renderer, points: &[Point], label: &str) {
            self.draw(renderer, &[self.bounds()]);
            let moving = label.starts_with("viewer_")
                && self.viewport.logical_size().width == 920.
                && self.viewport.scale_factor() == 1.;
            for i in 0..if moving { 12 } else { 1 } {
                let damage: Vec<_> = points
                    .iter()
                    .map(|p| {
                        let x = p.x.round() - 24. + (i % 3) as f32 * 4.;
                        let y = p.y.round() - 12. + (i % 2) as f32 * 4.;
                        Rectangle::new(Point::new(x, y), Size::new(48., 24.))
                    })
                    .collect();
                self.present(renderer, &damage, &format!("patch_{label}"), i == 0);
            }
        }
    }

    fn viewport(width: u32, scale: f32) -> Viewport {
        let height = if width == 800 { 540. } else { 640. };
        Viewport::with_physical_size(
            Size::new((width as f32 * scale) as u32, (height * scale) as u32),
            scale,
        )
    }

    fn stress_view(app: &App, scale: f32, label: &str, targets: &[&str]) -> usize {
        let mut renderer = Renderer::new(tokens::font_regular(), Pixels(16.));
        let viewport = viewport(app.width as u32, scale);
        let mut ui = UserInterface::build(
            view::root(app),
            viewport.logical_size(),
            Cache::new(),
            &mut renderer,
        );
        let mut audit = LayoutAudit::default();
        ui.operate(&renderer, &mut audit);
        let theme = app.effective_theme();
        let _ = ui.update(
            &[iced::Event::Window(window::Event::RedrawRequested(
                iced::time::Instant::now(),
            ))],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut vec![],
        );
        ui.draw(
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let points: Vec<_> = targets
            .iter()
            .map(|name| {
                audit
                    .texts
                    .iter()
                    .find(|(s, _)| s == name)
                    .unwrap_or_else(|| panic!("missing {name} in {label}"))
                    .1
                    .center()
            })
            .collect();
        let mut surface = Surface::new(&viewport, Tokens::of(&theme).bg);
        surface.stress(&mut renderer, &points, label);
        surface.compare(&mut renderer, label, scale == 1. && app.width == 920.)
    }

    const VIEWER: &[&str] = &[
        "本机被控端",
        "设备列表",
        "连接桌面",
        "主连接地址",
        "编辑信息",
    ];

    #[test]
    fn viewer_partial_damage() {
        let mut differences = 0;
        for (dark, name) in [(false, "viewer_light"), (true, "viewer_dark")] {
            let mut app = populated(dark);
            app.width = 920.;
            app.viewers.clear();
            differences += stress_view(&app, 1., name, VIEWER);
        }
        assert_eq!(differences, 0, "partial redraw diverged from a fresh frame");
    }

    #[test]
    fn clips_negative_quad_shadow() {
        use iced::widget::{container, space};
        let viewport = Viewport::with_physical_size(Size::new(160, 112), 1.);
        let mut renderer = Renderer::new(tokens::font_regular(), Pixels(16.));
        let island: components::Ui<'_> = container(container(space().width(120).height(80)).style(
            |_| container::Style {
                background: Some(Color::WHITE.into()),
                shadow: iced::Shadow {
                    color: Color::BLACK.scale_alpha(0.065),
                    offset: iced::Vector::new(0., 4.),
                    blur_radius: 16.,
                },
                ..Default::default()
            },
        ))
        .padding(2)
        .into();
        let mut ui =
            UserInterface::build(island, viewport.logical_size(), Cache::new(), &mut renderer);
        ui.draw(
            &mut renderer,
            &Theme::Light,
            &renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let mut surface = Surface::new(&viewport, Color::WHITE);
        surface.stress(&mut renderer, &[Point::new(40., 36.)], "shadow");
        surface.present(
            &mut renderer,
            &[Rectangle::new(Point::new(124., 8.), Size::new(5., 42.))],
            "penumbra",
            true,
        );
        // Exercise the clipped halo without allowing a no-op shadow renderer.
        assert!(surface.pixels[(32 * 160 + 125) * 4] < 255);
        assert_eq!(surface.compare(&mut renderer, "synthetic_shadow", false), 0);
    }

    fn difference(
        previous: &[iced_tiny_skia::Layer],
        renderer: &mut Renderer,
        bounds: Rectangle,
    ) -> Vec<Rectangle> {
        use iced_tiny_skia::{graphics::damage, Layer};
        damage::group(
            damage::diff(
                previous,
                renderer.layers(),
                |layer| vec![layer.bounds],
                Layer::damage,
            ),
            bounds,
        )
    }

    #[test]
    fn icon_cache_tracks_artwork_and_size() {
        let viewport = Viewport::with_physical_size(Size::new(96, 96), 1.);
        let mut renderer = Renderer::new(tokens::font_regular(), Pixels(16.));
        let mut surface = Surface::new(&viewport, Color::WHITE);
        let mut last = vec![];
        let mut cache = Cache::new();
        for (size, color, changed) in [
            (24., Color::BLACK, true),
            (24., Color::BLACK, false),
            (24., Tokens::light().blue, true),
            (48., Tokens::light().blue, true),
        ] {
            let mut ui = UserInterface::build(
                icons::icon(icons::Glyph::Monitor, size, color),
                viewport.logical_size(),
                cache,
                &mut renderer,
            );
            ui.draw(
                &mut renderer,
                &Theme::Light,
                &renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            cache = ui.into_cache();
            if last.is_empty() {
                surface.draw(&mut renderer, &[surface.bounds()]);
            } else {
                let dirty = difference(&last, &mut renderer, surface.bounds());
                assert_eq!(!dirty.is_empty(), changed);
                if changed {
                    let old = surface.pixels.clone();
                    surface.present(&mut renderer, &dirty, "icon", false);
                    assert!(old != surface.pixels);
                    assert_eq!(surface.compare(&mut renderer, "icon", false), 0);
                }
            }
            last = renderer.layers().to_vec();
        }
    }

    #[test]
    fn live_miter_removal() {
        use iced::advanced::Renderer as _;
        use iced_tiny_skia::graphics::geometry::{
            Frame, LineCap, LineJoin, Path, Renderer as _, Stroke,
        };
        let mut renderer = Renderer::new(tokens::font_regular(), Pixels(16.));
        let viewport = Viewport::with_physical_size(Size::new(320, 240), 1.);
        let mut surface = Surface::new(&viewport, Color::WHITE);
        renderer.reset(surface.bounds());
        let mut frame = Frame::new(&renderer, viewport.logical_size());
        let path = Path::new(|p| {
            p.move_to(Point::new(40., 110.));
            p.line_to(Point::new(90., 40.));
            p.line_to(Point::new(140., 110.));
        });
        frame.stroke(
            &path,
            Stroke {
                width: 20.,
                line_join: LineJoin::Miter,
                line_cap: LineCap::Square,
                ..Stroke::default()
            },
        );
        renderer.draw_geometry(frame.into_geometry());
        let last = renderer.layers().to_vec();
        surface.draw(&mut renderer, &[surface.bounds()]);
        assert!(surface.pixels.contains(&0));
        renderer.reset(surface.bounds());
        let dirty = difference(&last, &mut renderer, surface.bounds());
        surface.present(&mut renderer, &dirty, "miter", true);
        assert_eq!(surface.compare(&mut renderer, "miter", false), 0);
    }

    #[test]
    fn fractional_bold_text_and_input() {
        for scale in [1.25, 1.5] {
            let mut renderer = Renderer::new(tokens::font_regular(), Pixels(16.));
            let viewport = Viewport::with_physical_size(Size::new(480, 216), scale);
            let mut surface = Surface::new(&viewport, Tokens::light().bg);
            let mut cache = Cache::new();
            let mut last = vec![];
            for (label, title, focus) in [
                ("initial", "添加主机", false),
                ("cjk", "端口号", false),
                ("input", "端口号", true),
            ] {
                let content = iced::widget::column![
                    components::strong(title, Tokens::light().text),
                    components::field(
                        "test-input",
                        "地址",
                        "localhost",
                        Action::Target,
                        Validation::Normal
                    )
                ]
                .padding(13);
                let mut ui =
                    UserInterface::build(content, viewport.logical_size(), cache, &mut renderer);
                if focus {
                    ui.operate(&renderer, &mut focusable::focus(Id::from("test-input")));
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
                ui.draw(
                    &mut renderer,
                    &Theme::Light,
                    &renderer::Style::default(),
                    mouse::Cursor::Unavailable,
                );
                cache = ui.into_cache();
                if last.is_empty() {
                    surface.draw(&mut renderer, &[surface.bounds()]);
                } else {
                    let dirty = difference(&last, &mut renderer, surface.bounds());
                    surface.present(&mut renderer, &dirty, label, true);
                    assert_eq!(surface.compare(&mut renderer, label, false), 0);
                }
                last = renderer.layers().to_vec();
            }
        }
    }
    enum Step {
        Start,
        Hover,
        Press,
        Release,
        Focus(&'static str),
        Update(Action),
        ShowQr,
    }

    fn interactions(width: u32, dark: bool, scale: f32) -> Vec<String> {
        use iced_tiny_skia::Layer;
        use Step::*;
        let mut app = populated(dark);
        app.viewers.clear();
        app.width = width as f32;
        app.doctor = Some(sample_doctor());
        let theme = app.effective_theme();
        let viewport = viewport(width, scale);
        let mut surface = Surface::new(&viewport, Tokens::of(&theme).bg);
        let mut cache = Cache::new();
        let mut renderer = Renderer::new(tokens::font_regular(), Pixels(16.));
        let mut last: Vec<Layer> = Vec::new();
        let mut failed = vec![];
        let addr = app.model.hosts[1].addr;
        let mut button = Point::ORIGIN;
        for (label, step) in [
            ("initial", Start),
            ("hover", Hover),
            ("press", Press),
            ("release", Release),
            ("focus", Focus("search")),
            ("search", Update(Action::Filter("Ubuntu".into()))),
            ("select", Update(Action::Select(addr))),
            (
                "view_only",
                Update(Action::Toggle(state::Flag::ViewOnly, true)),
            ),
            ("open", Update(Action::Open(Dialog::Edit(addr)))),
            ("edit_focus", Focus("dialog-input")),
            (
                "edit",
                Update(Action::Input(state::Sensitive("Lab".into()))),
            ),
            ("cancel", Update(Action::Cancel)),
            ("forget", Update(Action::Open(Dialog::Forget(addr)))),
            ("dismiss", Update(Action::Cancel)),
            ("pair", Update(Action::New)),
            ("host", Update(Action::Page(Page::Host))),
            ("qr", ShowQr),
            ("settings", Update(Action::Page(Page::Settings))),
            ("expand", Update(Action::TogglePassed)),
        ] {
            let mut events = vec![];
            let mut focus = None;
            let mut cursor = mouse::Cursor::Unavailable;
            match step {
                Start => {}
                Hover | Press | Release => {
                    cursor = mouse::Cursor::Available(button);
                    let event = match step {
                        Press => mouse::Event::ButtonPressed(mouse::Button::Left),
                        Release => mouse::Event::ButtonReleased(mouse::Button::Left),
                        _ => mouse::Event::CursorMoved { position: button },
                    };
                    events.push(iced::Event::Mouse(event));
                }
                Focus(id) => focus = Some(id),
                Update(action) => {
                    app.model.update(action);
                }
                ShowQr => app.model.qr = Some(state::QrReveal::new(pairing_info())),
            }
            let mut ui = UserInterface::build(
                view::root(&app),
                viewport.logical_size(),
                cache,
                &mut renderer,
            );
            if let Some(id) = focus {
                ui.operate(&renderer, &mut focusable::focus(Id::from(id)));
            }
            let mut audit = LayoutAudit::default();
            ui.operate(&renderer, &mut audit);
            if last.is_empty() {
                button = audit.bounds("primary").unwrap().center();
            }
            if let Some(id) = focus {
                assert!(audit.fields.contains(&(Id::from(id), true)));
            }
            events.push(iced::Event::Window(window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )));
            let mut messages = vec![];
            let _ = ui.update(
                &events,
                cursor,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            if label == "release" {
                // Verify the click without dispatching a real connection.
                assert!(matches!(messages.as_slice(), [Action::Connect(_)]));
            }
            ui.draw(&mut renderer, &theme, &renderer::Style::default(), cursor);
            cache = ui.into_cache();
            if last.is_empty() {
                last = renderer.layers().to_vec();
                surface.draw(&mut renderer, &[surface.bounds()]);
                continue;
            }
            let damage = difference(&last, &mut renderer, surface.bounds());
            last = renderer.layers().to_vec();
            let repeat = matches!(label, "hover" | "edit" | "qr" | "expand");
            let case = format!("{label} dark={dark}");
            surface.present(&mut renderer, &damage, label, repeat);
            let changed = surface.compare(&mut renderer, &case, false);
            if changed != 0 {
                failed.push(format!("{case} scale={scale} diff_pixels={changed}"));
            }
        }
        failed
    }

    #[test]
    fn interaction_damage() {
        std::thread::scope(|threads| {
            for (width, dark) in [(920, false), (800, true)] {
                for scale in SCALES {
                    threads.spawn(move || {
                        let failed = interactions(width, dark, scale);
                        assert!(failed.is_empty(), "{}", failed.join("\n"));
                    });
                }
            }
        });
    }

    const SCALES: [f32; 4] = [1., 2., 1.25, 1.5];

    fn each_scale(test: fn(f32)) {
        std::thread::scope(|threads| {
            for scale in SCALES {
                threads.spawn(move || test(scale));
            }
        });
    }

    #[test]
    fn page_damage() {
        each_scale(|scale| {
            let mut differences = 0;
            for (width, dark) in [(920, false), (800, true)] {
                let mut app = populated(dark);
                app.width = width as f32;
                app.viewers.clear();
                let addr = app.model.hosts[0].addr;
                let name = if dark { "modal_dark" } else { "modal_light" };
                if width == 800 {
                    differences += stress_view(
                        &app,
                        scale,
                        "viewer_narrow",
                        &["本机被控端", "设备列表", "连接桌面", "主连接地址", "编辑"],
                    );
                } else if scale != 1. {
                    differences += stress_view(&app, scale, "viewer_light", VIEWER);
                }
                app.model.update(Action::Open(Dialog::Edit(addr)));
                differences += stress_view(&app, scale, name, &["主机别名", "保存修改"]);
                app.model.update(Action::Open(Dialog::Forget(addr)));
                differences += stress_view(&app, scale, "forget", &["忘记这台主机？", "确认忘记"]);
                app.model.update(Action::Cancel);
                app.model.update(Action::New);
                differences += stress_view(&app, scale, "pair", &["目标地址", "连接桌面"]);
                app.model.update(Action::Page(Page::Host));
                app.model.qr = Some(state::QrReveal::new(pairing_info()));
                differences += stress_view(&app, scale, "host", &["配对信息", "复制配对码"]);
                app.model.update(Action::Page(Page::Settings));
                app.doctor = Some(sample_doctor());
                app.model.update(Action::TogglePassed);
                differences += stress_view(&app, scale, "settings", &["界面外观", "收起详情"]);
            }
            assert_eq!(differences, 0);
        });
    }
}
