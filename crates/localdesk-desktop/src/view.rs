use crate::prefs::ThemePref;
use crate::{
    state::{Action as A, Dialog, Flag, Model, Operation as Op, Page, Sensitive},
    App,
};
use iced::{
    widget::{
        button, checkbox, column, container, row, scrollable, space, text, text_input, Column, Row,
    },
    Alignment::Center,
    Border, Color, Element, Fill, Theme,
};
use localdesk_control::{
    doctor::DoctorSeverity, protocol::ControlRequest as Request, supervisor::HostServiceState,
};
use localdesk_proto::{ChromaFormat, NegotiatedVideo, VideoCodec};
type Ui<'a> = Element<'a, A>;
#[derive(Clone, Copy)]
struct Palette {
    bg: Color,
    card: Color,
    text: Color,
    muted: Color,
    secondary: Color,
    border: Color,
    accent: Color,
    primary: Color,
    hover: Color,
    success: Color,
    warn: Color,
    error: Color,
}
impl Palette {
    fn from_dark(dark: bool) -> Self {
        let rgb = Color::from_rgb8;
        if dark {
            Self {
                bg: rgb(15, 21, 31),
                card: rgb(28, 38, 53),
                text: rgb(239, 244, 253),
                muted: rgb(182, 198, 220),
                secondary: rgb(40, 58, 85),
                border: rgb(87, 107, 133),
                accent: rgb(147, 198, 255),
                primary: rgb(38, 94, 192),
                hover: rgb(56, 77, 108),
                success: rgb(102, 228, 193),
                warn: rgb(255, 197, 119),
                error: rgb(255, 154, 157),
            }
        } else {
            Self {
                bg: rgb(243, 246, 251),
                card: Color::WHITE,
                text: rgb(24, 43, 70),
                muted: rgb(83, 103, 129),
                secondary: rgb(234, 241, 255),
                border: rgb(159, 176, 199),
                accent: rgb(31, 86, 195),
                primary: rgb(31, 86, 195),
                hover: rgb(213, 229, 255),
                success: rgb(0, 118, 93),
                warn: rgb(171, 83, 17),
                error: rgb(175, 48, 57),
            }
        }
    }
    fn of(theme: &Theme) -> Self {
        Self::from_dark(matches!(theme, Theme::Dark))
    }
    fn surface(self, bg: Color, r: f32) -> container::Style {
        container::Style {
            background: Some(bg.into()),
            text_color: Some(self.text),
            border: Border {
                radius: r.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}
fn input_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let p = Palette::of(theme);
    let focus = matches!(status, text_input::Status::Focused { .. });
    text_input::Style {
        background: p.bg.into(),
        border: Border {
            width: if focus { 2. } else { 1. },
            color: if focus { p.accent } else { p.border },
            radius: 7.into(),
        },
        icon: p.muted,
        placeholder: p.muted,
        value: p.text,
        selection: p.hover,
    }
}
fn scroll_style(theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let p = Palette::of(theme);
    let mut style = scrollable::default(theme, status);
    for rail in [&mut style.vertical_rail, &mut style.horizontal_rail] {
        rail.scroller.background = if matches!(status, scrollable::Status::Active { .. }) {
            p.border
        } else {
            p.muted
        }
        .into();
    }
    style
}
fn card<'a>(body: impl Into<Ui<'a>>) -> Ui<'a> {
    container(body)
        .width(Fill)
        .padding([16, 20])
        .style(|theme| {
            let p = Palette::of(theme);
            p.surface(p.card, 13.)
        })
        .into()
}

fn small<'a>(s: impl Into<String>) -> Ui<'a> {
    text(s.into())
        .size(13)
        .style(|t| text::Style {
            color: Some(Palette::of(t).muted),
        })
        .into()
}

fn title<'a>(s: impl Into<String>) -> Ui<'a> {
    text(s.into()).size(18).into()
}

fn btn<'a>(s: &'static str, a: A, primary: bool) -> Ui<'a> {
    button(text(s).size(14))
        .padding([8, 14])
        .style(move |theme: &Theme, status| {
            let p = Palette::of(theme);
            let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
            let bg = match (primary, hover) {
                (true, true) => Color::from_rgb8(20, 66, 162),
                (true, false) => p.primary,
                (false, true) => p.hover,
                _ => p.secondary,
            };
            button::Style {
                background: Some(bg.into()),
                text_color: if primary { Color::WHITE } else { p.accent },
                border: Border {
                    radius: 8.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        })
        .on_press(a)
        .into()
}

fn tag<'a>(s: impl Into<String>, color: Color) -> Ui<'a> {
    container(text(s.into()).size(13).color(color))
        .padding([4, 10])
        .style(move |t| Palette::of(t).surface(Color { a: 0.09, ..color }, 15.))
        .into()
}

fn checkbox_style(theme: &Theme, status: checkbox::Status) -> checkbox::Style {
    let p = Palette::of(theme);
    let checked = match status {
        checkbox::Status::Active { is_checked }
        | checkbox::Status::Hovered { is_checked }
        | checkbox::Status::Disabled { is_checked } => is_checked,
    };
    let hover = matches!(status, checkbox::Status::Hovered { .. });
    checkbox::Style {
        background: if checked {
            p.primary
        } else if hover {
            p.secondary
        } else {
            p.bg
        }
        .into(),
        icon_color: Color::WHITE,
        border: Border {
            color: if hover {
                p.accent
            } else if checked {
                p.primary
            } else {
                p.border
            },
            radius: 3.into(),
            width: 1.,
        },
        text_color: Some(p.text),
    }
}

fn toggle<'a>(s: &'static str, on: bool, flag: Flag) -> Ui<'a> {
    checkbox(on)
        .style(checkbox_style)
        .label(s)
        .size(17)
        .spacing(7)
        .text_size(14)
        .on_toggle(move |v| A::Toggle(flag, v))
        .into()
}

fn options(m: &Model) -> Row<'_, A> {
    row![
        toggle("全屏", m.prefs.fullscreen, Flag::Fullscreen),
        toggle("性能面板", m.prefs.osd, Flag::Osd),
        toggle("匹配分辨率", m.prefs.match_resolution, Flag::Match),
        toggle("仅查看", m.view_only, Flag::ViewOnly),
        toggle("自动重连", m.prefs.auto_reconnect, Flag::Reconnect)
    ]
    .spacing(20)
}

fn viewer(app: &App) -> Ui<'_> {
    let p = Palette::of(&app.effective_theme());
    let m = &app.model;
    let mut form = column![
        row![
            title("快速连接"),
            space::horizontal(),
            btn(
                if m.advanced {
                    "收起高级选项"
                } else {
                    "高级选项"
                },
                A::Toggle(Flag::Advanced, !m.advanced),
                false
            )
        ]
        .align_y(Center),
        row![
            text_input("IP:端口、别名或粘贴配对链接", &m.target)
                .padding(11)
                .size(15)
                .style(input_style)
                .on_input(A::Target)
                .on_submit(A::Connect(None)),
            text_input("配对码（已保存可留空）", &m.token.0)
                .padding(11)
                .size(15)
                .secure(true)
                .style(input_style)
                .on_input(|s| A::Token(Sensitive(s)))
                .on_submit(A::Connect(None)),
            btn("连接桌面", A::Connect(None), true)
        ]
        .spacing(12)
        .align_y(Center)
    ]
    .spacing(14);
    if m.advanced {
        form = form.push(
            row![
                text_input("保存为别名（选填）", &m.alias)
                    .size(14)
                    .padding(10)
                    .style(input_style)
                    .on_input(A::Alias),
                text_input("SHA-256 指纹（64 位十六进制）", &m.pin)
                    .size(14)
                    .padding(10)
                    .style(input_style)
                    .on_input(A::Pin)
            ]
            .spacing(12),
        );
    }
    form = form.push(options(m)).push(
        row![
            toggle("首次连接时信任此主机", m.tofu, Flag::Tofu),
            small("仅限可信局域网。建议在高级选项中核对主机指纹。")
        ]
        .spacing(18)
        .align_y(Center),
    );
    let mut hosts = column![row![
        title("已保存主机"),
        tag(m.hosts.len().to_string(), p.accent),
        space::horizontal(),
        btn("刷新", A::Refresh, false)
    ]
    .spacing(10)
    .align_y(Center)]
    .spacing(12);
    if m.hosts.is_empty() {
        hosts = hosts.push(small("首次连接成功后，主机将自动保存在这里。"));
    }
    for h in &m.hosts {
        let mut actions = row![
            column![
                text(h.alias.clone().unwrap_or_else(|| h.addr.to_string())).size(16),
                small(format!("{}  ·  {}", h.addr, h.fingerprint_short)),
                small(format!(
                    "历史地址 {}  ·  MAC {}",
                    h.addrs.len().saturating_sub(1),
                    h.mac.as_deref().unwrap_or("未设置")
                ))
            ]
            .spacing(4)
            .width(Fill),
            btn("连接", A::Connect(Some(h.addr)), true),
            btn("远程解锁", A::Open(Dialog::Unlock(h.addr)), false)
        ]
        .align_y(Center)
        .spacing(7);
        if h.mac.is_some() {
            actions = actions.push(btn("唤醒", A::Wake(h.addr), false));
        }
        hosts = hosts.push(
            actions
                .push(btn("编辑", A::Open(Dialog::Edit(h.addr)), false))
                .push(btn("忘记", A::Open(Dialog::Forget(h.addr)), false)),
        );
    }
    let mut lan = column![row![
        title("局域网发现"),
        space::horizontal(),
        btn("刷新", A::Refresh, false)
    ]
    .align_y(Center)]
    .spacing(10);
    if m.discovering {
        lan = lan.push(small("正在查找局域网主机…"));
    } else if m.discovered.is_empty() {
        lan = lan.push(small("尚未发现主机，可手动输入地址。"));
    }
    for service in &m.discovered {
        let fp = service.short_fingerprint.as_str();
        for ip in &service.ipv4_addrs {
            let addr = std::net::SocketAddr::from((*ip, service.port));
            let hint = m.match_hint(fp);
            let mut details = column![
                text(service.host_name.clone()),
                small(format!("{addr}  ·  {fp}"))
            ]
            .width(Fill);
            if let Some(h) = hint.filter(|h| h.addr != addr) {
                details = details.push(small(format!("IP 已更新（{} → {addr}）", h.addr)));
            }
            lan = lan.push(
                row![
                    details,
                    btn(
                        if hint.is_some() {
                            "连接"
                        } else {
                            "填入连接"
                        },
                        A::Discovered(addr, fp.to_owned()),
                        hint.is_some()
                    )
                ]
                .align_y(Center),
            );
        }
    }
    let mut sessions = column![row![
        title("活跃窗口"),
        tag(app.viewers.len().to_string(), p.success)
    ]
    .spacing(10)
    .align_y(Center)]
    .spacing(12);
    if app.viewers.is_empty() {
        sessions = sessions.push(small("尚未打开远端桌面。重复连接将切回已有窗口。"));
    }
    for (pid, v) in &app.viewers {
        sessions = sessions.push(
            row![
                tag("运行中", p.success),
                text(v.target.to_string()),
                small(format!("PID {pid}")),
                space::horizontal(),
                btn("切到窗口", A::FocusViewer(*pid), true),
                btn("关闭窗口", A::CloseViewer(*pid), false)
            ]
            .spacing(12)
            .align_y(Center),
        );
    }
    column![card(form), card(hosts), card(lan), card(sessions)]
        .spacing(14)
        .into()
}

fn status(app: &App) -> Ui<'_> {
    let p = Palette::of(&app.effective_theme());
    let s = &app.snapshot;
    if s.status.is_some() {
        tag("●  本机运行中", p.success)
    } else if s.service.is_none() {
        tag("●  探测中", p.muted)
    } else if s.running() || s.unreachable {
        tag("●  控制通道不可用", p.warn)
    } else {
        tag("●  本机已停止", p.muted)
    }
}

fn host(app: &App) -> Ui<'_> {
    let p = Palette::of(&app.effective_theme());
    let s = &app.snapshot;
    let m = &app.model;
    let mut controls = row![
        title("本机 Host"),
        tag(s.mode(), p.accent),
        space::horizontal()
    ]
    .spacing(9)
    .align_y(Center);
    if app.working {
        controls = controls.push(small("正在处理…"))
    } else if s.running() {
        controls = controls
            .push(btn("重启", A::Host(Op::Restart), false))
            .push(btn("停止", A::Host(Op::Stop), false))
    } else {
        controls = controls.push(btn("启动 Host", A::Host(Op::Start), true))
    }
    let mut body = column![card(controls)].spacing(13);
    let mut screens = column![row![
        title("共享屏幕"),
        space::horizontal(),
        btn("刷新", A::Refresh, false)
    ]
    .align_y(Center)]
    .spacing(10);
    if let Some(st) = &s.status {
        let key = m.revealed.as_ref().map_or("••••••••", |t| t.as_str());
        let mut pair = column![
            row![
                title("配对信息"),
                space::horizontal(),
                small(format!("监听 {}   ·   PID {}", st.addr, st.pid))
            ]
            .align_y(Center),
            row![
                small(if st.addr.ip().is_loopback() {
                    "仅本机访问"
                } else {
                    "局域网地址"
                }),
                text(&s.addresses).size(15).width(Fill),
                btn("复制地址", A::Copy(s.addresses.clone()), false)
            ]
            .spacing(12)
            .align_y(Center),
            row![
                small("SHA-256"),
                text(&st.fingerprint).size(13).width(Fill),
                btn("复制指纹", A::Copy(st.fingerprint.clone()), false)
            ]
            .spacing(12)
            .align_y(Center),
            row![
                small("配对码"),
                text(key).size(17),
                btn(
                    if m.revealed.is_some() {
                        "隐藏"
                    } else {
                        "显示"
                    },
                    A::ShowToken,
                    false
                ),
                btn("复制", A::Host(Op::CopyToken), false),
                space::horizontal(),
                toggle("同时断开远端", m.kick, Flag::Kick),
                btn(
                    "轮换配对码",
                    A::Host(Op::Request(Request::RotateToken {
                        kick_current: m.kick
                    })),
                    true
                )
            ]
            .spacing(10)
            .align_y(Center)
        ]
        .spacing(9);
        if let Some(q) = &m.qr {
            let mut actions = column![
                title("扫码填入连接信息"),
                text(q.addr.to_string()).size(15),
                checkbox(q.include_token)
                    .style(checkbox_style)
                    .label("二维码包含配对码")
                    .on_toggle(A::IncludeToken),
                small(if q.include_token {
                    "仅向可信设备展示，复制的链接也含配对码。"
                } else {
                    "仅含地址与指纹，需另行填写配对码。"
                }),
            ]
            .spacing(12);
            if q.lan_ips.len() > 1 {
                actions = actions.push(btn("切换局域网 IP", A::NextIp, false));
            }
            actions = actions.push(
                row![
                    btn("复制配对链接", A::CopyQr, false),
                    btn("隐藏二维码", A::HideQr, false)
                ]
                .spacing(8),
            );
            let matrix = q.cached_qr.as_ref().map_or_else(
                || {
                    container(small("无可用地址或链接过长，请检查网络或关闭配对码。"))
                        .width(240)
                        .into()
                },
                crate::qr_widget::view,
            );
            pair = pair.push(row![matrix, actions].align_y(Center).spacing(20));
        } else {
            pair = pair.push(btn("显示配对二维码", A::Host(Op::RevealQr), false));
        }
        body = body.push(card(pair));
        let mut live = row![title("远端连接"), space::horizontal()]
            .spacing(12)
            .align_y(Center);
        if let Some(v) = &st.active_viewer {
            let mode = match v.negotiated_video {
                NegotiatedVideo::Disabled => "无视频".into(),
                NegotiatedVideo::Stream { codec, chroma, .. } => {
                    format!(
                        "{} {}",
                        match codec {
                            VideoCodec::H264 => "H.264",
                            VideoCodec::Hevc => "HEVC",
                        },
                        match chroma {
                            ChromaFormat::Yuv420 => "4:2:0",
                            ChromaFormat::Yuv444 => "4:4:4",
                        }
                    )
                }
            };
            live = live
                .push(column![
                    text(&v.client_name).size(14),
                    small(v.peer_addr.to_string())
                ])
                .push(tag(mode, p.accent))
                .push(small(format!("RTT {:.1} ms", v.rtt_us as f64 / 1000.)))
                .push(btn(
                    "断开连接",
                    A::Host(Op::Request(Request::DisconnectViewer)),
                    false,
                ));
        } else {
            live = live.push(small("等待远端连接"))
        }
        body = body.push(card(live));
        for mon in &st.monitors {
            let mut line = row![
                text(format!("{}   ·   {}", mon.index + 1, mon.name)).size(15),
                small(format!("{} × {}", mon.width, mon.height)),
                space::horizontal()
            ]
            .spacing(14)
            .align_y(Center);
            line = if st.active_monitor == mon.index {
                line.push(tag("正在共享", p.success))
            } else {
                line.push(btn(
                    "切换到此屏幕",
                    A::Host(Op::Request(Request::SwitchMonitor { index: mon.index })),
                    false,
                ))
            };
            screens = screens.push(line);
        }
    } else {
        body = body.push(card(small(if s.unreachable || s.running() {
            "控制通道不可用。请核对 Host 版本、用户与运行权限。"
        } else {
            "启动后可查看局域网地址、配对码和实时远端连接。"
        })));
        if s.local.is_empty() {
            screens = screens.push(small("未获取到本机显示器信息，请检查共享授权。"));
        }
        for mon in &s.local {
            screens = screens
                .push(text(format!("{}   {} × {}", mon.name, mon.width, mon.height)).size(15));
        }
    }
    if cfg!(target_os = "linux") {
        screens = screens.push(
            row![
                small("Wayland 共享权限变更后，请重新选择屏幕。"),
                space::horizontal(),
                btn("重新授权共享屏幕", A::Host(Op::Authorize), false)
            ]
            .align_y(Center),
        );
    }
    body.push(card(screens)).into()
}

fn settings(app: &App) -> Ui<'_> {
    let p = Palette::of(&app.effective_theme());
    let m = &app.model;
    let mut prefs = column![
        title("界面外观"),
        row![
            btn(
                "跟随系统",
                A::Theme(ThemePref::System),
                m.prefs.theme == ThemePref::System
            ),
            btn(
                "浅色",
                A::Theme(ThemePref::Light),
                m.prefs.theme == ThemePref::Light
            ),
            btn(
                "深色",
                A::Theme(ThemePref::Dark),
                m.prefs.theme == ThemePref::Dark
            )
        ]
        .spacing(10),
        title("窗口与连接"),
        toggle(
            "关闭主窗口时保留系统托盘",
            m.prefs.close_to_tray,
            Flag::Tray
        ),
        options(m),
        toggle(
            "局域网 mDNS 广播发现（仅广播主机名与短指纹，不含配对码）",
            m.prefs.mdns_broadcast,
            Flag::Mdns
        ),
        small("下次启动受控 Host 时生效。")
    ]
    .spacing(13);
    if !m.tray_available {
        prefs = prefs.push(small("未检测到托盘宿主。关闭窗口会退出应用。"));
    }
    if cfg!(windows)
        && !matches!(
            app.snapshot.service,
            Some(HostServiceState::Running | HostServiceState::Stopped)
        )
    {
        prefs = prefs.push(small(
            "未确认高权限任务。普通权限 Host 受 UIPI 限制，无法控制高权限窗口。",
        ));
    }
    if app.opts.host.is_none() {
        prefs = prefs.push(btn(
            if cfg!(windows) {
                "通过 UAC 注册高权限计划任务"
            } else {
                "安装或刷新 systemd 用户服务"
            },
            A::Host(Op::Install),
            false,
        ));
    }
    let mut checks = column![row![
        title("环境自检"),
        space::horizontal(),
        btn(
            if app.checking {
                "正在检查…"
            } else {
                "重新检查"
            },
            A::Doctor,
            false
        )
    ]
    .align_y(Center)]
    .spacing(13);
    if let Some(report) = &app.doctor {
        checks = checks.push(small(format!(
            "{}   ·   {} 项阻断   ·   {} 项警告",
            report.platform, report.blocking_count, report.warning_count
        )));
        for item in &report.checks {
            let (label, color) = match item.severity {
                DoctorSeverity::Pass => ("PASS", p.success),
                DoctorSeverity::Warn => ("WARN", p.warn),
                DoctorSeverity::Fail => ("FAIL", p.error),
                DoctorSeverity::Info => ("INFO", p.accent),
            };
            let mut detail = column![text(&item.title).size(15), small(&item.detail)].spacing(4);
            if let Some(fix) = &item.remediation {
                detail = detail.push(text(fix).size(13).color(p.warn));
            }
            checks = checks.push(row![container(tag(label, color)).width(82), detail].spacing(7));
        }
    }
    let mut keys = column![
        title("查看器快捷键"),
        small("输入模式下请先释放键盘抓取，再使用组合键。"),
        row![
            container(small("操作")).width(130),
            container(small("输入")).width(175),
            container(small("仅查看")).width(100),
            small("条件")
        ]
    ]
    .spacing(8);
    for spec in localdesk_control::shortcuts::DEFAULT_VIEWER_SHORTCUTS {
        let label = |binding: Option<localdesk_control::shortcuts::ShortcutBinding>| {
            binding.map_or_else(|| "—".to_owned(), |b| b.to_string())
        };
        keys = keys.push(row![
            container(small(spec.name)).width(130),
            container(small(label(spec.input))).width(175),
            container(small(label(spec.view))).width(100),
            small(spec.when)
        ]);
    }
    column![card(prefs), card(keys), card(checks)]
        .spacing(14)
        .into()
}

fn modal(m: &Model, d: Dialog, p: Palette) -> Ui<'_> {
    let (caption, detail, confirm) = match d {
        Dialog::Edit(a) => (
            "编辑主机别名与 MAC",
            format!("{a}  ·  留空可移除对应设置"),
            "保存",
        ),
        Dialog::Forget(a) => (
            "忘记这台主机？",
            format!("将删除 {a} 的本地配对信息，再次连接需要重新配对。"),
            "确认忘记",
        ),
        Dialog::Unlock(a) => (
            "远程解锁",
            format!("输入 {a} 上的 GDM 登录密码。密码仅用于本次解锁。"),
            "解锁",
        ),
        Dialog::Elevation => (
            "启动需要更高权限",
            "可通过 UAC 启动计划任务，或使用普通权限 Host。普通权限受 UIPI 限制。".to_owned(),
            "请求 UAC",
        ),
    };
    let mut content = column![title(caption), small(detail)].spacing(15);
    if matches!(d, Dialog::Edit(_) | Dialog::Unlock(_)) {
        let secret = matches!(d, Dialog::Unlock(_));
        content = content.push(
            text_input(
                if secret {
                    "登录密码"
                } else {
                    "主机别名"
                },
                &m.input.0,
            )
            .secure(secret)
            .padding(10)
            .style(input_style)
            .on_input(|v| A::Input(Sensitive(v)))
            .on_submit(A::Confirm),
        );
    }
    if matches!(d, Dialog::Edit(_)) {
        content = content.push(
            text_input("MAC（可选）", &m.mac)
                .padding(10)
                .style(input_style)
                .on_input(A::Mac)
                .on_submit(A::Confirm),
        );
    }
    if let Some(n) = m.notice {
        content = content.push(text(n).color(p.warn).size(14));
    }
    let mut footer = row![btn("取消", A::Cancel, false), space::horizontal()].spacing(9);
    if d == Dialog::Elevation {
        footer = footer.push(btn("普通权限启动", A::Host(Op::Fallback), false));
    }
    iced::widget::center(
        container(card(content.push(footer.push(btn(
            confirm,
            A::Confirm,
            true,
        )))))
        .width(490),
    )
    .style(|theme| {
        let p = Palette::of(theme);
        p.surface(p.bg, 0.)
    })
    .into()
}

pub fn root(app: &App) -> Ui<'_> {
    let p = Palette::of(&app.effective_theme());
    let m = &app.model;
    if let Some(d) = m.dialog {
        return modal(m, d, p);
    }
    let mut nav = row![
        container(text("LD").size(17).color(Color::WHITE))
            .padding([6, 8])
            .style(|t| {
                let p = Palette::of(t);
                p.surface(p.primary, 9.)
            }),
        text("LocalDesk").size(21),
        space::horizontal()
    ]
    .spacing(10)
    .align_y(Center);
    for (p, label) in [
        (Page::Viewer, "远端桌面"),
        (Page::Host, "本机被控端"),
        (Page::Settings, "设置与诊断"),
    ] {
        nav = nav.push(btn(label, A::Page(p), p == m.page));
    }
    nav = nav.push(space::horizontal()).push(status(app));
    let mut layout =
        Column::new().push(container(nav).padding([14, 24]).width(Fill).style(|theme| {
            let p = Palette::of(theme);
            p.surface(p.card, 0.)
        }));
    if let Some(notice) = m.notice {
        layout = layout.push(
            container(
                row![
                    text(notice).size(14).color(p.accent).width(Fill),
                    btn("知道了", A::Dismiss, false)
                ]
                .align_y(Center),
            )
            .padding([4, 24])
            .width(Fill)
            .style(|theme| {
                let p = Palette::of(theme);
                p.surface(p.secondary, 0.)
            }),
        );
    }
    let page = match m.page {
        Page::Viewer => viewer(app),
        Page::Host => host(app),
        Page::Settings => settings(app),
    };
    layout = layout.push(
        scrollable(container(page).padding([18, 24]).width(Fill))
            .style(scroll_style)
            .height(Fill),
    );
    let footer = if !m.tray_available {
        "未检测到托盘，关闭窗口将退出"
    } else if m.prefs.close_to_tray {
        "关闭窗口后可从托盘重新打开"
    } else {
        "关闭窗口将退出应用"
    };
    layout = layout.push(
        container(
            row![
                small(footer),
                space::horizontal(),
                small(concat!("LocalDesk  ", env!("CARGO_PKG_VERSION")))
            ]
            .align_y(Center),
        )
        .padding([9, 24])
        .width(Fill),
    );
    container(layout)
        .width(Fill)
        .height(Fill)
        .style(|theme| {
            let p = Palette::of(theme);
            p.surface(p.bg, 0.)
        })
        .into()
}
