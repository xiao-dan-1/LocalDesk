//! Views only describe the current snapshot. No IPC, persistence or secret reads.
use crate::{
    components::{ButtonVariant::*, *},
    icons::{device, display, icon, Glyph as G},
    prefs::ThemePref,
    state::{Action as A, Dialog, Flag, Model, NoticeKind, Operation as Op, Page, Sensitive},
    tokens::*,
    App,
};
use iced::{
    widget::{column, container, row, space, Column},
    Alignment::Center,
    Color, Fill, Padding,
};
use localdesk_control::{
    doctor::{DoctorCheck, DoctorSeverity},
    hosts::{normalize_fingerprint, HostSummary},
    protocol::{ControlRequest as Request, HostStatusSnapshot},
    shortcuts::DEFAULT_VIEWER_SHORTCUTS,
    supervisor::HostServiceState,
};
use localdesk_proto::{ChromaFormat, NegotiatedVideo, VideoCodec};
use std::net::SocketAddr;

pub fn root(app: &App) -> Ui<'_> {
    let p = Tokens::of(&app.effective_theme());
    let compact = app.width < COMPACT_WIDTH;
    let m = &app.model;
    let s = &app.snapshot;
    let host = if s.status.is_some() {
        ("本机运行中", p.ok, p.green, p.dot)
    } else if s.unreachable || s.running() {
        ("通道异常", p.warn, p.amber, p.warn)
    } else if s.service.is_none() {
        ("探测中", p.sub, p.sunken, p.muted)
    } else {
        ("本机已停止", p.sub, p.sunken, p.muted)
    };
    let (body, pad) = match m.page {
        Page::Viewer => (viewer(app, compact, p), if compact { 12 } else { 16 }),
        Page::Host => (host_page(app, compact, p), if compact { 14 } else { 22 }),
        Page::Settings => (settings(app, p), if compact { 14 } else { 22 }),
    };
    let top = top_pill(m.page, host, compact, p);
    let content = column![top, body].spacing(MD);
    let base = panel(content, p.bg, 0.)
        .width(Fill)
        .height(Fill)
        .padding([if compact { 10 } else { 14 }, pad])
        .into();
    overlay(base, m.dialog.map(|d| modal(app, d, p)), p)
}

fn banner<'a>(m: &Model, p: Palette) -> Ui<'a> {
    if let Some(n) = m.notice.filter(|_| m.dialog.is_none()) {
        container(notice_banner(n, false, p))
            .padding(Padding::default().bottom(MD as f32))
            .into()
    } else {
        space().height(0).into()
    }
}

fn viewer(app: &App, compact: bool, p: Palette) -> Ui<'_> {
    let m = &app.model;
    let selected = m.selected().filter(|_| !m.composing_new);
    let inspector = if let Some(h) = selected {
        inspect(app, h, compact, p)
    } else {
        pair_form(app, compact, p)
    };
    let pad = Padding::default().right(if compact { 4 } else { 6 });
    let work = container(column![banner(m, p), inspector])
        .width(Fill)
        .height(Fill)
        .padding(pad);
    let left = directory(app, compact, p);
    if compact {
        row![left, work].spacing(LG).into()
    } else {
        row![left, container(work).padding(Padding::default().left(4))]
            .spacing(LG)
            .into()
    }
}

fn name(h: &HostSummary) -> String {
    h.alias.clone().unwrap_or_else(|| h.addr.ip().to_string())
}
fn online(m: &Model, h: &HostSummary) -> bool {
    m.discovered.iter().any(|d| {
        m.match_hint(d.short_fingerprint.as_str())
            .is_some_and(|host| host.addr == h.addr)
    })
}
fn active_pid(app: &App, h: &HostSummary) -> Option<u32> {
    app.viewers.iter().find_map(|(&pid, v)| {
        let matches = v.fingerprint.as_ref().map_or_else(
            || h.addrs.contains(&v.target),
            |fp| fp.eq_ignore_ascii_case(&h.fingerprint),
        );
        matches.then_some(pid)
    })
}
fn directory(app: &App, compact: bool, p: Palette) -> Ui<'_> {
    let m = &app.model;
    let heading = row![
        strong("设备列表", p.text).size(SECTION).width(Fill),
        ghost(
            icon(G::Refresh, 14., p.muted),
            (!m.discovering && !app.refreshing).then_some(A::Refresh)
        )
        .padding(3)
    ]
    .align_y(Center);
    let search = field(
        "search",
        "搜索设备或输入 IP…",
        &m.host_filter,
        A::Filter,
        Validation::Normal,
    )
    .padding(Padding::from([7, 10]).left(28))
    .size(CAPTION)
    .on_submit(A::SubmitFilter);
    let search = iced::widget::stack![
        search,
        container(icon(G::Search, 13., p.muted)).padding([8, 9])
    ];
    let mut list = column![].spacing(SM);
    if m.hosts.is_empty() && m.discovered.is_empty() {
        list = list
            .push(space().height(24))
            .push(
                column![
                    badge(G::Monitor, 40., p.muted, p.sunken),
                    strong("尚未保存远端主机", p.text),
                    small(
                        "首次配对连接成功后，主机将自动保存在这里以便一键直连。",
                        p.muted
                    )
                    .width(Fill)
                ]
                .spacing(SM)
                .align_x(Center)
                .width(Fill),
            )
            .push(space().height(16))
            .push(line(p))
            .push(
                row![
                    led(p.focus),
                    small(
                        if m.discovering {
                            "正在扫描局域网可用主机…"
                        } else {
                            "未发现设备，可刷新或手动直连"
                        },
                        p.sub
                    )
                ]
                .spacing(SM)
                .align_y(Center),
            );
    } else {
        let selected = m.selected().filter(|_| !m.composing_new);
        let mut saved = column![].spacing(SM);
        let mut count = 0;
        for h in &m.hosts {
            if !m.matches(&name(h), h.addr) && !h.addrs.iter().any(|a| m.matches("", *a)) {
                continue;
            }
            count += 1;
            let sel = selected.is_some_and(|s| s.addr == h.addr);
            let tail = if online(m, h) {
                led(p.dot)
            } else {
                space().width(4).into()
            };
            let body = row![
                device(Some(&h.fingerprint), p.dark),
                column![
                    strong(name(h), if sel { p.blue } else { p.text }).size(if compact {
                        CAPTION
                    } else {
                        BODY
                    }),
                    mono(h.addr.to_string(), p.muted)
                ]
                .width(Fill),
                tail
            ]
            .align_y(Center)
            .spacing(SM);
            let item = ghost(
                container(body)
                    .padding([if compact { 7 } else { 8 }, 8])
                    .width(Fill),
                A::Select(h.addr),
            )
            .width(Fill)
            .style(move |_, s| {
                let mut style = button_style(p, Ghost, s);
                if sel {
                    style.background = Some(p.selection.into());
                    style.border.color = p.blue.scale_alpha(0.3);
                    style.border.width = 1.;
                }
                style
            });
            saved = saved.push(item);
        }
        if count > 0 {
            list = list
                .push(small(format!("已保存主机 · {count}"), p.muted).font(font_bold()))
                .push(saved);
        }
        let mut nearby = column![].spacing(SM);
        let mut hits = 0;
        for service in &m.discovered {
            let fp = service.short_fingerprint.as_str();
            let matched = m.match_hint(fp);
            for ip in &service.ipv4_addrs {
                let addr = SocketAddr::from((*ip, service.port));
                if matched.is_some_and(|h| h.addr == addr) || !m.matches(&service.host_name, addr) {
                    continue;
                }
                hits += 1;
                let mut title = row![label(&service.host_name, p.text).width(Fill)]
                    .spacing(XS)
                    .align_y(Center);
                if matched.is_none() {
                    title = title.push(panel(small("新", p.blue), p.tint, CHIP).padding([2, 3]));
                }
                let mut info = column![title, mono(addr.to_string(), p.muted)].width(Fill);
                if let Some(h) = matched {
                    info = info.push(small(format!("IP 已变更，原为 {}", h.addr), p.warn));
                }
                let body = row![device(None, p.dark), info].spacing(SM).align_y(Center);
                nearby = nearby.push(
                    ghost(body, A::Discovered(addr, fp.to_owned()))
                        .padding([6, 8])
                        .width(Fill),
                );
            }
        }
        if hits > 0 {
            list = list
                .push(space().height(4))
                .push(small(format!("局域网附近 · {hits}"), p.muted).font(font_bold()))
                .push(nearby);
        } else if count == 0 {
            list = list.push(small("没有匹配的设备", p.muted));
        }
    }
    let add = control(
        container(
            row![
                icon(G::Plus, 14., p.blue),
                small("配对新主机", p.blue).font(font_bold())
            ]
            .align_y(Center)
            .spacing(SM),
        )
        .center_x(Fill),
        Tinted,
        Some(A::New),
    )
    .width(Fill)
    .padding(9);
    island(
        column![
            heading,
            search,
            scroll(container(list).padding(Padding::default().top(6))),
            add
        ]
        .spacing(SM),
        p,
    )
    .width(if compact { 224 } else { 264 })
    .height(Fill)
    .padding(if compact { [12, 11] } else { [15, 14] })
    .id("directory")
    .into()
}
fn toggle<'a>(s: &str, on: bool, flag: Flag, p: Palette) -> Ui<'a> {
    row![
        small(s, p.sub),
        toggle_switch(on, Some(A::Toggle(flag, !on)), p)
    ]
    .spacing(SM)
    .align_y(Center)
    .into()
}

fn inspect<'a>(app: &'a App, h: &'a HostSummary, compact: bool, p: Palette) -> Ui<'a> {
    let m = &app.model;
    let pid = active_pid(app, h);
    let live = online(m, h);
    let desc = match (live, pid.is_some(), compact) {
        (true, true, false) => "局域网在线 · 活跃窗口运行中",
        (true, _, true) => "在线",
        (true, _, false) => "局域网在线",
        (_, true, _) => "活跃窗口运行中",
        _ => "已保存",
    };
    let tag = if live || pid.is_some() {
        status(desc, p.ok, p.green, p.dot)
    } else {
        status(desc, p.sub, p.sunken, p.muted)
    };
    let busy = app
        .pending
        .values()
        .any(|v| v.target == h.addr || v.fingerprint.as_ref() == Some(&h.fingerprint));
    let mut actions = row![action(
        if busy {
            "正在连接…"
        } else {
            "连接桌面"
        },
        Some(G::Play),
        Primary,
        (!busy).then_some(A::Connect(Some(h.addr))),
        if compact { [7, 15] } else { [9, 20] },
        p
    )]
    .spacing(SM)
    .align_y(Center);
    if let Some(pid) = pid {
        actions = actions.push(action(
            "切回窗口",
            Some(G::External),
            Tinted,
            A::FocusViewer(pid),
            if compact { [7, 11] } else { [9, 14] },
            p,
        ));
    }
    actions = actions.push(toggle("仅查看", m.view_only, Flag::ViewOnly, p));
    let alias = strong(name(h), p.text).size(if compact { DISPLAY_COMPACT } else { DISPLAY });
    let title = if compact {
        column![row![container(alias).max_width(292), tag]
            .spacing(SM)
            .align_y(Center)]
    } else {
        column![tag, alias].spacing(XS)
    };
    let info = title
        .push(mono(
            format!(
                "{} · 已锁定{}指纹",
                h.addr,
                if compact { "" } else { " SHA-256 " }
            ),
            p.sub,
        ))
        .push(space().height(if compact { 0 } else { 4 }))
        .push(actions)
        .spacing(XS)
        .width(Fill);
    let hero = row![display(p.dark, live, compact), info]
        .spacing(LG)
        .align_y(Center);
    let mut content = column![hero].spacing(MD);
    let creds = credentials(h, compact, p);
    if compact {
        content = content.push(creds);
    } else {
        content = content
            .push(column![small("连接与安全凭证", p.muted).font(font_bold()), creds].spacing(SM));
    }
    content = sessions(content, app, pid, compact, p);
    let body = scroll(
        container(content).padding(
            Padding::default()
                .top(if compact { 4 } else { 8 })
                .bottom(8),
        ),
    );
    column![body, dock(h, compact, p)]
        .spacing(SM)
        .height(Fill)
        .into()
}

fn sessions<'a>(
    mut body: Column<'a, A>,
    app: &App,
    current: Option<u32>,
    compact: bool,
    p: Palette,
) -> Column<'a, A> {
    for (&pid, v) in &app.viewers {
        let selected = current == Some(pid);
        let caption = if selected {
            "活跃查看窗口运行中".into()
        } else {
            v.target.to_string()
        };
        let detail = if selected && !compact {
            " · 重复连接自动切回前台，不重复拉起进程"
        } else {
            ""
        };
        let text: Ui = if compact {
            row![
                small(caption, p.text).font(font_bold()),
                mono(format!("PID {pid}"), p.sub)
            ]
            .spacing(SM)
            .width(Fill)
            .into()
        } else {
            column![
                small(caption, p.text).font(font_bold()),
                mono(format!("PID {pid}{detail}"), p.sub)
            ]
            .width(Fill)
            .into()
        };
        let mut r = row![led(p.dot), text].align_y(Center).spacing(SM);
        if !selected {
            r = r.push(subtle("切回窗口", A::FocusViewer(pid), p));
        }
        r = r.push(subtle(
            "关闭窗口",
            v.force_kill.is_some().then_some(A::CloseViewer(pid)),
            p,
        ));
        body = body.push(card(r, p).padding(if compact { [8, 13] } else { [11, 16] }));
    }
    body
}

fn copy<'a>(value: String, p: Palette) -> Ui<'a> {
    ghost(icon(G::Copy, 14., p.muted), A::Copy(value))
        .padding(4)
        .into()
}
fn fingerprint(s: &str, compact: bool) -> String {
    if s.len() != 64 || !s.is_ascii() {
        return s.to_owned();
    }
    if compact {
        format!("{} … {}", &s[..8], &s[56..])
    } else {
        format!("{} {} … {}", &s[..8], &s[8..16], &s[56..])
    }
}

fn credentials(h: &HostSummary, compact: bool, p: Palette) -> Ui<'static> {
    let kv = |g, fg, bg, title: &str, value: String, tail: Ui<'static>| -> Ui<'static> {
        row![
            badge(g, if compact { 24. } else { 28. }, fg, bg),
            label(title, p.text)
                .size(if compact { CAPTION } else { BODY })
                .width(if compact { 92 } else { 112 }),
            mono(value, p.sub).width(Fill),
            tail
        ]
        .spacing(SM)
        .align_y(Center)
        .into()
    };
    let sep = || row![space().width(if compact { 32 } else { 36 }), line(p)];
    let locked = row![
        chip("已锁定", p.ok, p.green),
        copy(h.fingerprint.clone(), p)
    ]
    .align_y(Center)
    .spacing(XS);
    let mut list = column![
        kv(
            G::Globe,
            p.blue,
            p.tint,
            "主连接地址",
            h.addr.to_string(),
            copy(h.addr.to_string(), p)
        ),
        sep(),
        kv(
            G::ShieldCheck,
            p.ok,
            p.green,
            "SHA-256 指纹",
            fingerprint(&h.fingerprint, compact),
            locked.into()
        )
    ];
    let backups = h
        .addrs
        .iter()
        .filter(|a| **a != h.addr)
        .map(|a| {
            if a.port() == h.addr.port() {
                a.ip().to_string()
            } else {
                a.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" · ");
    if let Some(mac) = &h.mac {
        let tail = if backups.is_empty() {
            space().into()
        } else {
            mono(format!("备用 {backups}"), p.muted)
                .width(Fill)
                .align_x(iced::alignment::Horizontal::Right)
                .into()
        };
        list = list.push(sep()).push(kv(
            G::Power,
            p.warn,
            p.amber,
            if compact {
                "唤醒 MAC"
            } else {
                "远程唤醒 MAC"
            },
            mac.clone(),
            tail,
        ));
    } else if !backups.is_empty() {
        list = list.push(sep()).push(kv(
            G::Globe,
            p.blue,
            p.tint,
            "备用地址",
            backups.clone(),
            copy(backups, p),
        ));
    }
    let list = if compact {
        list.spacing(SM)
    } else {
        list.spacing(MD)
    };
    card(list, p)
        .padding(if compact { [11, 14] } else { [13, 18] })
        .into()
}

fn dock(h: &HostSummary, compact: bool, p: Palette) -> Ui<'static> {
    let item = |g, c, short: &str, long: &str, a: Option<A>| {
        let color = if a.is_some() { p.text } else { p.muted };
        ghost(
            row![
                icon(g, 14., if a.is_some() { c } else { color }),
                small(if compact { short } else { long }, color).font(font_bold())
            ]
            .spacing(XS)
            .align_y(Center),
            a,
        )
        .padding([6, 4])
    };
    let forget = ghost(
        panel(
            row![
                icon(G::Trash, 14., p.danger),
                small(if compact { "忘记" } else { "忘记主机" }, p.danger).font(font_bold())
            ]
            .spacing(XS)
            .align_y(Center),
            p.red,
            INSET,
        )
        .padding([6, 11]),
        A::Open(Dialog::Forget(h.addr)),
    );
    island(
        row![
            item(
                G::Lock,
                p.purple,
                "解锁",
                "远程解锁",
                Some(A::Open(Dialog::Unlock(h.addr)))
            ),
            divider(16, p),
            item(
                G::Power,
                p.warn,
                "唤醒",
                "发送唤醒",
                h.mac.as_ref().map(|_| A::Wake(h.addr))
            ),
            divider(16, p),
            item(
                G::Pencil,
                p.blue,
                "编辑",
                "编辑信息",
                Some(A::Open(Dialog::Edit(h.addr)))
            ),
            space::horizontal(),
            forget
        ]
        .spacing(MD)
        .align_y(Center),
        p,
    )
    .padding(if compact { [7, 12] } else { [9, 16] })
    .id("dock")
    .into()
}

fn pair_form(app: &App, compact: bool, p: Palette) -> Ui<'_> {
    let m = &app.model;
    // Discovery can finish mid-keystroke. Keep the welcome form and its focus
    // until the user actually chooses a nearby device or advanced pairing.
    let welcome = m.hosts.is_empty() && !m.composing_new && !m.advanced;
    let mut content = column![].spacing(XL);
    if welcome {
        content = content.push(
            column![
                display(p.dark, false, compact),
                strong("连接第一台局域网桌面", p.text).size(if compact {
                    DISPLAY_COMPACT
                } else {
                    DISPLAY
                }),
                small(
                    "输入对方 IP 与配对码，或直接粘贴被控端生成的配对链接。",
                    p.sub
                )
            ]
            .spacing(SM)
            .align_x(Center)
            .width(Fill),
        );
    }
    let mut form = column![].spacing(MD);
    if !welcome {
        let mut heading = row![column![
            strong("连接与配对新主机", p.text).size(TITLE),
            small(
                if m.pin.is_empty() {
                    "请核对目标设备的地址与安全指纹。"
                } else {
                    "请核对地址与指纹，确认无误后再连接。"
                },
                p.sub
            )
        ]
        .width(Fill)]
        .align_y(Center);
        if m.selected().is_some() {
            heading = heading.push(subtle("返回已选主机", A::Back, p));
        }
        form = form.push(heading).push(line(p));
    }
    let address = field(
        "target",
        "例如 192.168.1.42:9443 或粘贴配对链接",
        &m.target,
        A::Target,
        Validation::Normal,
    )
    .on_submit(A::Connect(None));
    let code = field(
        "token",
        "输入被控端显示的配对码",
        &m.token.0,
        |v| A::Token(Sensitive(v)),
        Validation::Normal,
    )
    .secure(true)
    .on_submit(A::Connect(None));
    if welcome {
        form = form
            .push(row![
                small("目标地址或配对链接", p.text)
                    .font(font_bold())
                    .width(Fill),
                small("支持直接粘贴 localdesk:// 链接", p.muted)
            ])
            .push(address)
            .push(small("配对码", p.text).font(font_bold()))
            .push(code);
    } else {
        form = form
            .push(
                row![
                    column![small("目标地址", p.sub).font(font_bold()), address]
                        .spacing(XS)
                        .width(Fill),
                    column![
                        small("保存别名（选填）", p.sub).font(font_bold()),
                        field("alias", "主机别名", &m.alias, A::Alias, Validation::Normal)
                    ]
                    .spacing(XS)
                    .width(Fill)
                ]
                .spacing(MD),
            )
            .push(column![small("配对码", p.sub).font(font_bold()), code].spacing(XS));
        let valid = normalize_fingerprint(&m.pin).is_ok();
        let mut heading = row![small(
            if valid {
                "SHA-256 指纹（连接时锁定）"
            } else {
                "SHA-256 指纹"
            },
            p.sub
        )
        .font(font_bold())
        .width(Fill)]
        .align_y(Center);
        let validation = if valid {
            heading = heading
                .push(icon(G::ShieldCheck, 14., p.ok))
                .push(small("64 位格式有效", p.ok));
            Validation::Valid
        } else if !m.pin.trim().is_empty() {
            heading = heading.push(small("请输入 64 位十六进制指纹", p.danger));
            Validation::Error
        } else {
            Validation::Normal
        };
        form = form.push(
            column![
                heading,
                field("pin", "请核对被控端的完整指纹", &m.pin, A::Pin, validation)
                    .font(font_mono())
                    .size(CAPTION)
            ]
            .spacing(XS),
        );
    }
    if m.pin.trim().is_empty() {
        form = form.push(
            row![
                small("首次连接信任此主机（仅限可信局域网）", p.sub).width(Fill),
                toggle_switch(m.tofu, Some(A::Toggle(Flag::Tofu, !m.tofu)), p)
            ]
            .align_y(Center),
        );
    }
    let mut actions = row![toggle(
        if welcome {
            "仅查看"
        } else {
            "仅查看模式"
        },
        m.view_only,
        Flag::ViewOnly,
        p
    )]
    .spacing(SM)
    .align_y(Center);
    if welcome {
        actions = actions
            .push(ghost(
                row![
                    small("高级选项（别名 / 指纹）", p.blue),
                    icon(G::ChevronRight, 12., p.blue)
                ]
                .align_y(Center)
                .spacing(XS),
                A::Toggle(Flag::Advanced, true),
            ))
            .push(space::horizontal());
    } else {
        actions = actions
            .push(space::horizontal())
            .push(subtle("清空表单", A::Clear, p));
    }
    let connect = action(
        if m.pin.is_empty() {
            "连接桌面"
        } else {
            "核对并连接桌面"
        },
        Some(G::Play),
        Primary,
        A::Connect(None),
        [9, 18],
        p,
    );
    let form = card(form.push(line(p)).push(actions.push(connect)), p).padding([18, 20]);
    content = sessions(content.push(form), app, None, compact, p);
    let top = if welcome && !compact { 28 } else { 2 };
    scroll(
        container(content)
            .width(Fill)
            .padding(Padding::default().top(top).bottom(8)),
    )
    .into()
}

fn host_page(app: &App, compact: bool, p: Palette) -> Ui<'_> {
    let m = &app.model;
    let s = &app.snapshot;
    let fault = s.status.is_none() && (s.unreachable || s.running());
    let mut page = column![].spacing(MD);
    let notice = m.notice.or_else(|| {
        (fault && !m.channel_dismissed)
            .then(|| NoticeKind::Error.notice("控制端点无响应，请核对本机 Host 权限与版本"))
    });
    if let Some(n) = notice.filter(|_| m.dialog.is_none()) {
        page = page.push(notice_banner(n, fault, p));
    }
    if let Some(st) = &s.status {
        if let Some(v) = &st.active_viewer {
            let mode = match v.negotiated_video {
                NegotiatedVideo::Disabled => "无视频".to_string(),
                NegotiatedVideo::Stream { codec, chroma, .. } => format!(
                    "{} {}",
                    match codec {
                        VideoCodec::H264 => "H.264",
                        VideoCodec::Hevc => "HEVC",
                    },
                    match chroma {
                        ChromaFormat::Yuv420 => "4:2:0",
                        ChromaFormat::Yuv444 => "4:4:4",
                    }
                ),
            };
            let live = row![
                led(p.dot),
                column![
                    row![
                        strong(format!("远端已连接 · {}", v.client_name), p.text),
                        chip(mode, p.blue, p.tint),
                        chip(format!("{:.1} ms", v.rtt_us as f64 / 1000.), p.ok, p.green)
                    ]
                    .spacing(SM)
                    .align_y(Center),
                    mono(format!("{} · 远端会话进行中", v.peer_addr), p.sub)
                ]
                .width(Fill),
                tinted_action(
                    "断开连接",
                    p.danger,
                    p.red,
                    (!app.working).then_some(A::Host(Op::Request(Request::DisconnectViewer))),
                    p
                )
            ]
            .spacing(SM)
            .align_y(Center);
            page = page.push(panel(live, p.green, CARD).padding(if compact {
                [8, 14]
            } else {
                [10, 16]
            }));
        }
        page = page.push(pairing(app, st, compact, p));
    } else {
        let (title, detail, g, fg, bg) = if fault {
            (
                "本机被控端控制通道不可用",
                "本地控制端点未响应。请检查 Host 版本、运行权限或重启服务。",
                G::Warn,
                p.warn,
                p.amber,
            )
        } else if s.service.is_none() {
            (
                "正在探测本机被控端",
                "正在检查本机服务与共享屏幕。",
                G::Monitor,
                p.sub,
                p.sunken,
            )
        } else {
            (
                "本机被控端已停止",
                "启动后可查看局域网地址、配对码和实时远端连接。",
                G::Broadcast,
                p.blue,
                p.tint,
            )
        };
        let mut buttons = column![action(
            if app.working {
                "正在处理…"
            } else if fault {
                "重启 Host"
            } else {
                "启动 Host"
            },
            Some(if fault { G::Refresh } else { G::Play }),
            Primary,
            (!app.working && s.service.is_some()).then_some(A::Host(if fault {
                Op::Restart
            } else {
                Op::Start
            })),
            [8, 16],
            p
        )]
        .spacing(SM)
        .align_x(iced::alignment::Horizontal::Right);
        if fault {
            buttons = buttons.push(action(
                "前往环境自检",
                Some(G::Sliders),
                Subtle,
                A::Page(Page::Settings),
                [6, 12],
                p,
            ));
        }
        page = page.push(card(
            row![
                badge(g, 44., fg, bg),
                column![
                    row![
                        strong(title, p.text).size(TITLE),
                        chip(s.mode(), p.sub, p.sunken)
                    ]
                    .align_y(Center)
                    .spacing(SM),
                    label(detail, p.sub)
                ]
                .spacing(XS)
                .width(Fill),
                buttons
            ]
            .spacing(LG)
            .align_y(Center),
            p,
        ));
    }
    scroll(
        container(page.push(screens(app, compact, p))).padding(Padding::default().top(2).bottom(8)),
    )
    .into()
}

fn pairing<'a>(app: &'a App, st: &HostStatusSnapshot, compact: bool, p: Palette) -> Ui<'a> {
    let m = &app.model;
    let ready = |action| (!app.working).then_some(action);
    let mut heading = row![
        strong("配对信息", p.text).size(SECTION),
        chip(app.snapshot.mode(), p.sub, p.sunken)
    ]
    .spacing(SM)
    .align_y(Center);
    if st.active_viewer.is_none() {
        heading = heading.push(small("等待远端连接", p.sub));
    }
    let heading = heading
        .push(space::horizontal())
        .push(action(
            "重启",
            Some(G::Refresh),
            Subtle,
            ready(A::Host(Op::Restart)),
            [4, 10],
            p,
        ))
        .push(action(
            "停止",
            Some(G::Power),
            Subtle,
            ready(A::Host(Op::Stop)),
            [4, 10],
            p,
        ));
    let key = |s: &str| small(s, p.muted).width(if compact { 66 } else { 78 });
    let addr =
        m.qr.as_ref()
            .map(|q| q.addr.to_string())
            .unwrap_or_else(|| app.snapshot.addresses.clone());
    let address = row![
        badge(G::Globe, 24., p.blue, p.tint),
        key(if st.addr.ip().is_loopback() {
            "仅本机访问"
        } else {
            "局域网地址"
        }),
        mono(&addr, p.text).width(Fill),
        copy(addr, p)
    ]
    .spacing(SM)
    .align_y(Center);
    let pin = row![
        badge(G::ShieldCheck, 24., p.ok, p.green),
        key("指纹前段"),
        mono(fingerprint(&st.fingerprint, compact), p.text).width(Fill),
        copy(st.fingerprint.clone(), p)
    ]
    .spacing(SM)
    .align_y(Center);
    let token = row![
        badge(G::Lock, 24., p.purple, p.violet),
        key("配对码"),
        iced::widget::text(m.revealed.as_ref().map_or("••••••••", |t| t.as_str()))
            .color(p.text)
            .font(font_mono())
            .size(SECTION)
            .width(Fill),
        action(
            if m.revealed.is_some() {
                "隐藏"
            } else {
                "显示"
            },
            Some(G::Eye),
            Subtle,
            ready(A::ShowToken),
            [4, 10],
            p
        )
    ]
    .spacing(SM)
    .align_y(Center);
    let actions = row![
        action(
            "复制配对码",
            Some(G::Copy),
            Primary,
            ready(A::Host(Op::CopyToken)),
            if compact { [6, 13] } else { [8, 16] },
            p
        ),
        action(
            "复制配对链接",
            Some(G::Qr),
            Tinted,
            ready(A::CopyQr),
            if compact { [6, 11] } else { [8, 13] },
            p
        ),
        space::horizontal(),
        tinted_action(
            "轮换配对码",
            p.warn,
            p.amber,
            ready(A::Open(Dialog::RotateToken)),
            p
        )
    ]
    .spacing(SM)
    .align_y(Center);
    let left = column![heading, address, pin, token, actions].width(Fill);
    let left = if compact {
        left.spacing(SM)
    } else {
        left.spacing(MD)
    };
    let size = if compact { 126 } else { 148 };
    let right: Ui = if let Some(q) = &m.qr {
        let qr: Ui = if let Some(code) = &q.cached_qr {
            // The native matrix respects layout limits and keeps its four-module quiet zone.
            panel(crate::qr_widget::view(code), Color::WHITE, CONTROL)
                .width(size)
                .height(size)
                .id("compact-qr")
                .into()
        } else {
            container(small(
                "无可用地址或链接过长，请检查网络或关闭配对码。",
                p.warn,
            ))
            .width(size)
            .height(size)
            .into()
        };
        let mut options = row![
            small("含配对码", p.muted),
            toggle_switch(q.include_token, ready(A::IncludeToken(!q.include_token)), p)
        ]
        .spacing(SM)
        .align_y(Center);
        if q.lan_ips.len() > 1 {
            options = options.push(ghost(small("切换 IP", p.blue), ready(A::NextIp)));
        }
        options = options.push(ghost(small("隐藏", p.blue), A::HideQr));
        column![qr, options].spacing(XS).align_x(Center).into()
    } else {
        let content = column![
            icon(G::Qr, 42., p.blue),
            small("显示配对二维码", p.blue).font(font_bold()),
            small("链接含配对码", p.sub)
        ]
        .spacing(SM)
        .align_x(Center);
        ghost(
            panel(content, p.tint, CONTROL)
                .center_x(size)
                .center_y(size),
            ready(A::Host(Op::RevealQr)),
        )
        .into()
    };
    let layout = row![left, divider(if compact { 148 } else { 174 }, p), right]
        .align_y(Center)
        .spacing(LG);
    card(layout, p)
        .padding(if compact { [12, 14] } else { [16, 20] })
        .into()
}

fn screens(app: &App, compact: bool, p: Palette) -> Ui<'_> {
    let s = &app.snapshot;
    let mut heading = row![strong(
        if s.status.is_some() {
            "共享屏幕"
        } else {
            "本机检测到的显示器"
        },
        p.text
    )
    .size(SECTION)
    .width(Fill)]
    .align_y(Center);
    if cfg!(target_os = "linux") {
        heading = heading.push(subtle(
            "重新授权共享屏幕",
            (!app.working).then_some(A::Host(Op::Authorize)),
            p,
        ));
    }
    let mut list = column![heading];
    if let Some(st) = &s.status {
        for (i, mon) in st.monitors.iter().enumerate() {
            if i > 0 {
                list = list.push(line(p));
            }
            let active = st.active_monitor == mon.index;
            let (fg, bg) = if active {
                (p.ok, p.green)
            } else {
                (p.muted, p.sunken)
            };
            let op = if active {
                status("正在共享", p.ok, p.green, p.dot)
            } else {
                action(
                    "切换至此屏",
                    None,
                    Subtle,
                    (!app.working).then_some(A::Host(Op::Request(Request::SwitchMonitor {
                        index: mon.index,
                    }))),
                    [4, 10],
                    p,
                )
            };
            list = list.push(
                row![
                    badge(G::Monitor, 24., fg, bg),
                    mono((mon.index.saturating_add(1)).to_string(), p.sub),
                    label(&mon.name, p.text)
                        .font(if active { font_bold() } else { font_regular() })
                        .width(if compact { 180 } else { 232 }),
                    mono(format!("{} × {}", mon.width, mon.height), p.sub).width(Fill),
                    op
                ]
                .spacing(SM)
                .align_y(Center),
            );
        }
    } else {
        if s.local.is_empty() {
            list = list.push(small("未获取到本机显示器信息，请检查共享授权。", p.sub));
        }
        for (i, mon) in s.local.iter().enumerate() {
            if i > 0 {
                list = list.push(line(p));
            }
            list = list.push(
                row![
                    badge(G::Monitor, 24., p.sub, p.sunken),
                    label(&mon.name, p.text).width(160),
                    mono(format!("{} × {}", mon.width, mon.height), p.sub).width(Fill),
                    small(
                        if mon.is_primary {
                            "主显示器"
                        } else {
                            "扩展屏"
                        },
                        p.muted
                    )
                ]
                .spacing(SM)
                .align_y(Center),
            );
        }
        if cfg!(target_os = "linux") {
            list = list.push(line(p)).push(small(
                "Wayland 共享授权变更后，请重新选择屏幕并重启 Host 生效。",
                p.muted,
            ));
        }
    }
    let list = if compact {
        list.spacing(SM)
    } else {
        list.spacing(MD)
    };
    card(list, p)
        .padding(if compact { [11, 14] } else { [14, 20] })
        .id("screens")
        .into()
}

fn settings(app: &App, p: Palette) -> Ui<'_> {
    let m = &app.model;
    let prefs = m.prefs;
    let mut theme = row![];
    for (v, s) in [
        (ThemePref::System, "跟随系统"),
        (ThemePref::Light, "浅色"),
        (ThemePref::Dark, "深色"),
    ] {
        let active = prefs.theme == v;
        let title = small(s, if active { p.text } else { p.sub }).font(if active {
            font_bold()
        } else {
            font_regular()
        });
        let item = ghost(title, A::Theme(v))
            .padding([5, 13])
            .style(move |_, s| {
                let mut style = button_style(p, Ghost, s);
                if active {
                    style.background = Some(if p.dark { p.active } else { p.card }.into());
                }
                style.border.radius = INSET.into();
                style
            });
        theme = theme.push(item);
    }
    let desc = |title: &str, explanation: &str| {
        column![strong(title, p.text), small(explanation, p.muted)].width(Fill)
    };
    let tray_text = if m.tray_available {
        "关闭窗口后保持后台托盘驻留与快速连接菜单"
    } else {
        "未检测到托盘宿主，关闭主窗口将退出应用"
    };
    let mut defaults = row![small("默认查看器偏好", p.sub).font(font_bold()).width(Fill)]
        .spacing(SM)
        .align_y(Center);
    for (name, on, flag) in [
        ("全屏", prefs.fullscreen, Flag::Fullscreen),
        ("性能面板", prefs.osd, Flag::Osd),
        ("匹配分辨率", prefs.match_resolution, Flag::Match),
    ] {
        let (fg, bg) = if on {
            (p.blue, p.tint)
        } else {
            (p.sub, p.sunken)
        };
        defaults = defaults.push(ghost(
            panel(
                small(format!("{name} · {}", if on { "开" } else { "关" }), fg),
                bg,
                CHIP,
            )
            .padding([3, 8]),
            A::Toggle(flag, !on),
        ));
    }
    if app.opts.host.is_none() {
        defaults = defaults.push(action(
            if cfg!(windows) {
                "通过 UAC 注册高权限计划任务"
            } else {
                "安装/刷新用户服务"
            },
            None,
            Subtle,
            (!app.working).then_some(A::Host(Op::Install)),
            [4, 10],
            p,
        ));
    }
    let mut settings = column![
        row![
            desc("界面外观", "可自动跟随系统浅色或深色主题"),
            panel(theme, p.sunken, CONTROL).padding(3)
        ]
        .align_y(Center),
        line(p),
        row![
            desc("关闭主窗口时最小化到托盘", tray_text),
            toggle_switch(
                m.tray_available && prefs.close_to_tray,
                m.tray_available
                    .then_some(A::Toggle(Flag::Tray, !prefs.close_to_tray)),
                p
            )
        ]
        .align_y(Center),
        line(p),
        row![
            desc("自动重连", "断线后自动尝试重连"),
            toggle_switch(
                prefs.auto_reconnect,
                Some(A::Toggle(Flag::Reconnect, !prefs.auto_reconnect)),
                p
            ),
            space().width(32),
            desc(
                "局域网 mDNS 广播",
                "仅广播主机名与短指纹，不含配对码。下次启动 Host 生效"
            ),
            toggle_switch(
                prefs.mdns_broadcast,
                Some(A::Toggle(Flag::Mdns, !prefs.mdns_broadcast)),
                p
            )
        ]
        .spacing(MD)
        .align_y(Center),
        line(p),
        defaults
    ]
    .spacing(SM);
    if cfg!(windows)
        && !matches!(
            app.snapshot.service,
            Some(HostServiceState::Running | HostServiceState::Stopped)
        )
    {
        settings = settings.push(small(
            "未确认高权限任务。普通权限 Host 受 UIPI 限制，无法控制高权限窗口。",
            p.warn,
        ));
    }
    let body = column![
        card(settings, p).padding([14, 20]),
        doctor(app, p),
        shortcuts(m, p)
    ]
    .spacing(MD);
    scroll(container(column![banner(m, p), body]).padding(Padding::default().bottom(8))).into()
}

fn advice(check: &DoctorCheck) -> (&str, &str) {
    match check.id {
        "session" => ("图形会话", "请在 GNOME Wayland 用户会话中运行"),
        "portal" => ("桌面 Portal", "请检查会话 D-Bus 与桌面 Portal 服务"),
        "rd" if check.severity == DoctorSeverity::Warn => {
            ("远程桌面恢复令牌", "请将令牌文件权限限制为 0600")
        }
        "rd" => ("远程桌面恢复令牌", "请交互式启动 Host，并允许共享屏幕"),
        "sc" => ("屏幕共享恢复令牌", ""),
        "outputs" => ("显示器", "请检查 Mutter 显示配置与当前活动显示器"),
        "gdm" => ("GDM 远程解锁", "请检查系统总线上的 GDM 服务状态"),
        "unit" => ("用户服务", "请检查 systemd 用户服务是否已安装、启用并运行"),
        "autolock" => (
            "冷重启自动登录与锁屏",
            "如需重启后无人值守，请检查 GDM 自动登录与 autolock 服务",
        ),
        "integrity" => (
            "进程完整性级别",
            "请以管理员身份运行，或使用 UAC 注册高权限计划任务",
        ),
        "desktop" => ("输入桌面", "请检查 UAC 安全桌面和锁屏状态"),
        "scope" => (
            "控制权限范围",
            "高权限任务仅覆盖交互桌面。UAC 安全桌面需要 SYSTEM 服务。",
        ),
        _ => (
            &check.title,
            check.remediation.as_deref().unwrap_or_default(),
        ),
    }
}
fn doctor(app: &App, p: Palette) -> Ui<'_> {
    use DoctorSeverity::*;
    let report = app.doctor.as_ref();
    let count = report.map_or(0, |r| {
        r.checks.iter().filter(|c| c.severity == Pass).count()
    });
    let title = report.map_or("环境自检".into(), |r| {
        format!("环境自检 · {}", r.platform)
    });
    let summary = report.map_or("正在读取系统环境…".into(), |r| {
        format!(
            "{} 项阻断 · {} 项建议优化 · {count} 项已通过",
            r.blocking_count, r.warning_count
        )
    });
    let mut list = column![row![
        column![strong(title, p.text), small(summary, p.sub)].width(Fill),
        action(
            if app.checking {
                "正在检查…"
            } else {
                "重新检查"
            },
            Some(G::Refresh),
            Subtle,
            (!app.checking).then_some(A::Doctor),
            [5, 11],
            p
        )
    ]
    .align_y(Center)]
    .spacing(SM);
    if let Some(report) = report {
        for severity in [Fail, Warn, Info, Pass] {
            if severity == Pass && count > 0 {
                let expanded = app.model.doctor_show_passed;
                let toggle = row![
                    icon(G::ShieldCheck, 15., p.ok),
                    small(format!("已通过的 {count} 项检查"), p.sub).width(Fill),
                    small(
                        if expanded {
                            "收起详情"
                        } else {
                            "展开详情"
                        },
                        p.blue
                    ),
                    icon(G::ChevronRight, 12., p.blue)
                ]
                .spacing(SM)
                .align_y(Center);
                list = list
                    .push(line(p))
                    .push(ghost(toggle, A::TogglePassed).width(Fill));
                if !expanded {
                    break;
                }
            }
            let (g, fg, bg) = match severity {
                Fail => (G::Warn, p.danger, p.red),
                Warn => (G::Warn, p.warn, p.amber),
                Info => (G::Monitor, p.blue, p.tint),
                Pass => (G::Check, p.ok, p.green),
            };
            for item in report.checks.iter().filter(|c| c.severity == severity) {
                let (title, fix) = advice(item);
                let title = match (item.id, severity) {
                    ("gdm", Warn) => "GDM 远程解锁暂不可用".to_owned(),
                    ("autolock", Warn) => "冷重启自动登录与锁屏配置不完整".to_owned(),
                    (_, Fail) => format!("{title} · 阻断"),
                    (_, Warn) => format!("{title} · 需关注"),
                    _ => title.into(),
                };
                let mut info = column![strong(title, p.text)].width(Fill);
                if severity != Pass && !fix.is_empty() {
                    info = info.push(small(fix, fg));
                }
                info = info.push(mono(&item.detail, p.muted));
                list = list
                    .push(line(p))
                    .push(row![badge(g, 24., fg, bg), info].spacing(MD));
            }
        }
    }
    card(list, p).padding([13, 20]).into()
}
fn shortcuts(m: &Model, p: Palette) -> Ui<'static> {
    use localdesk_control::shortcuts::{ShortcutBinding, ViewerShortcutAction::*};
    let all = DEFAULT_VIEWER_SHORTCUTS;
    let expand = if m.shortcuts_expanded {
        "收起".into()
    } else {
        format!("查看全部 {} 项", all.len())
    };
    let mut content = column![row![
        strong("查看器常用快捷键", p.text),
        space::horizontal(),
        ghost(
            row![small(expand, p.blue), icon(G::ChevronRight, 12., p.blue)]
                .spacing(XS)
                .align_y(Center),
            A::ToggleShortcuts
        ),
        mono(concat!("LocalDesk v", env!("CARGO_PKG_VERSION")), p.muted)
    ]
    .spacing(LG)
    .align_y(Center)]
    .spacing(SM);
    let key = |binding: Option<ShortcutBinding>| {
        binding.map_or_else(|| "—".into(), |b| b.to_string().replace(" + ", "+"))
    };
    if m.shortcuts_expanded {
        content = content.push(small("输入模式下请先释放键盘抓取，再使用组合键。", p.sub));
        let entry = |name: &str, input: Ui<'static>, view: Ui<'static>, hint: &str| {
            row![
                small(name, p.text).width(128),
                container(input).width(160),
                container(view).width(100),
                small(hint, p.sub)
            ]
            .align_y(Center)
        };
        content = content.push(entry(
            "操作",
            small("输入模式", p.sub).into(),
            small("仅查看", p.sub).into(),
            "条件",
        ));
        for spec in all {
            content = content.push(entry(
                spec.name,
                chip(key(spec.input), p.text, p.sunken),
                chip(key(spec.view), p.text, p.sunken),
                spec.when,
            ));
        }
    } else {
        let mut keys = row![].align_y(Center);
        for spec in all {
            let name = match spec.action {
                ToggleFullscreen => "全屏",
                ToggleOsd => "性能",
                SwitchMonitor => "切屏",
                ToggleKeyboardGrab => "释放键盘",
                _ => continue,
            };
            if spec.action != ToggleFullscreen {
                keys = keys.push(space::horizontal());
            }
            let mut binding = key(spec.input);
            if spec.action == ToggleKeyboardGrab {
                binding.insert_str(0, "双击");
            }
            keys = keys.push(
                row![small(name, p.muted), chip(binding, p.text, p.sunken)]
                    .spacing(XS)
                    .align_y(Center),
            );
        }
        content = content.push(keys);
    }
    card(content, p).padding([11, 20]).id("shortcuts").into()
}

fn modal(app: &App, d: Dialog, p: Palette) -> Ui<'_> {
    let m = &app.model;
    let (g, fg, bg, title, subtitle, confirm, width) = match d {
        Dialog::Edit(addr) => (
            G::Pencil,
            p.blue,
            p.tint,
            "编辑主机别名与 MAC",
            format!("{addr} · 留空可移除对应设置"),
            "保存修改",
            460,
        ),
        Dialog::Forget(addr) => {
            let host = m
                .hosts
                .iter()
                .find(|h| h.addr == addr)
                .and_then(|h| h.alias.as_ref())
                .map_or_else(|| addr.to_string(), |a| format!("{a} · {addr}"));
            (
                G::Trash,
                p.danger,
                p.red,
                "忘记这台主机？",
                host,
                "确认忘记",
                440,
            )
        }
        Dialog::Unlock(addr) => (
            G::Lock,
            p.purple,
            p.violet,
            "远程解锁",
            format!("{addr} · 登录密码仅用于本次解锁"),
            "解锁",
            460,
        ),
        Dialog::Elevation => (
            G::ShieldCheck,
            p.warn,
            p.amber,
            "启动需要更高权限",
            "可通过 UAC 启动计划任务，普通权限 Host 受 UIPI 限制。".into(),
            "请求 UAC",
            520,
        ),
        Dialog::RotateToken => (
            G::Refresh,
            p.warn,
            p.amber,
            "确认轮换配对码？",
            "旧配对码和包含它的配对链接将失效。".into(),
            "确认轮换",
            440,
        ),
    };
    let heading = row![
        badge(g, 36., fg, bg),
        column![strong(title, p.text).size(TITLE), mono(subtitle, p.sub)].width(Fill)
    ]
    .align_y(Center)
    .spacing(MD);
    let mut content = column![heading].spacing(MD);
    let mut hint = "按 Esc 取消";
    let mut error = m
        .notice
        .filter(|n| n.kind == NoticeKind::Error)
        .map(|n| n.message);
    match d {
        Dialog::Forget(_) => {
            let warning = concat!(
                "将删除本地保存的配对凭证与 SHA-256 信任指纹。",
                "下次连接此主机时，需要重新核对指纹并输入配对码。"
            );
            content = content.push(label(warning, p.sub));
        }
        Dialog::Edit(_) | Dialog::Unlock(_) => {
            let secret = matches!(d, Dialog::Unlock(_));
            let title = if secret {
                "GDM 登录密码"
            } else {
                "主机别名"
            };
            let mac_error = error == Some("MAC 地址无效");
            let validation = if !mac_error && error.is_some() {
                Validation::Error
            } else {
                Validation::Normal
            };
            let input = field(
                "dialog-input",
                title,
                &m.input.0,
                |s| A::Input(Sensitive(s)),
                validation,
            )
            .secure(secret)
            .on_submit(A::Confirm);
            content =
                content.push(column![small(title, p.sub).font(font_bold()), input].spacing(XS));
            if !secret {
                hint = "按 Esc 取消 · Enter 保存";
                let validation = if mac_error {
                    Validation::Error
                } else {
                    Validation::Normal
                };
                let mac = field(
                    "dialog-mac",
                    "AA:BB:CC:DD:EE:FF",
                    &m.mac,
                    A::Mac,
                    validation,
                )
                .on_submit(A::Confirm);
                content = content.push(
                    column![small("远程唤醒 MAC（可选）", p.sub).font(font_bold()), mac]
                        .spacing(XS),
                );
                if mac_error {
                    error = Some(concat!(
                        "MAC 地址格式无效，应为 6 组十六进制字节",
                        "（如 AA:BB:CC:DD:EE:FF）"
                    ));
                }
            }
        }
        Dialog::RotateToken => {
            content = content.push(toggle("同时断开远端", m.kick, Flag::Kick, p))
        }
        Dialog::Elevation => {}
    }
    if let Some(msg) = error {
        content = content.push(
            row![icon(G::Warn, 14., p.danger), small(msg, p.danger)]
                .spacing(XS)
                .align_y(Center),
        );
    }
    let mut buttons = row![
        small(hint, p.muted),
        space::horizontal(),
        subtle("取消", A::Cancel, p)
    ]
    .spacing(SM)
    .align_y(Center);
    if d == Dialog::Elevation {
        buttons = buttons.push(subtle(
            "普通权限启动",
            (!app.working).then_some(A::Host(Op::Fallback)),
            p,
        ));
    }
    let ready = !app.working || !matches!(d, Dialog::Elevation | Dialog::RotateToken);
    let confirm = if d == Dialog::RotateToken {
        tinted_action(confirm, p.warn, p.amber, ready.then_some(A::Confirm), p)
    } else {
        action(
            confirm,
            None,
            if matches!(d, Dialog::Forget(_)) {
                Danger
            } else {
                Primary
            },
            ready.then_some(A::Confirm),
            [8, 18],
            p,
        )
    };
    sheet(
        content.push(space().height(8)).push(buttons.push(confirm)),
        width,
        p,
    )
}
