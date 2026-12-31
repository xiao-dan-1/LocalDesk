//! Pure transitions. Only effects may cross the process, storage or IPC boundaries.
use crate::{launcher::ViewerLaunchRequest, prefs::Prefs};
use localdesk_control::{
    hosts::{normalize_fingerprint, HostSummary},
    identity::SecretToken,
    protocol::ControlRequest,
};
use std::{fmt, net::SocketAddr};
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Viewer,
    Host,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CloseAction {
    HideToTray,
    ExitApp,
}

#[derive(Clone, Default)]
pub struct Sensitive(pub String);
impl fmt::Debug for Sensitive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for Sensitive {
    fn drop(&mut self) {
        localdesk_proto::zeroize_volatile_str(&mut self.0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    Edit(SocketAddr),
    Unlock(SocketAddr),
    Forget(SocketAddr),
    Elevation,
    RotateToken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Start,
    Stop,
    Restart,
    Install,
    Authorize,
    Elevate,
    Fallback,
    Request(ControlRequest),
    CopyToken,
    Reveal,
    RevealQr,
}

#[derive(Clone, Copy)]
pub enum Flag {
    Advanced,
    Tofu,
    Fullscreen,
    Osd,
    Match,
    ViewOnly,
    Reconnect,
    Tray,
    Mdns,
    Kick,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub message: &'static str,
}

impl NoticeKind {
    pub fn notice(self, message: &'static str) -> Notice {
        Notice {
            kind: self,
            message,
        }
    }
}

#[derive(Clone)]
pub enum Action {
    Escape,
    Filter(String),
    SubmitFilter,
    Select(SocketAddr),
    New,
    Back,
    Clear,
    TogglePassed,
    ToggleShortcuts,
    Page(Page),
    Target(String),
    Alias(String),
    Mac(String),
    Discovered(SocketAddr, String),
    Wake(SocketAddr),
    Pin(String),
    Token(Sensitive),
    Toggle(Flag, bool),
    Open(Dialog),
    Cancel,
    Confirm,
    Input(Sensitive),
    Connect(Option<SocketAddr>),
    FocusViewer(u32),
    CloseViewer(u32),
    Host(Operation),
    Copy(String),
    ShowToken,
    HideQr,
    CopyQr,
    NextIp,
    IncludeToken(bool),
    Theme(crate::prefs::ThemePref),
    Doctor,
    Refresh,
    Close,
    Exit,
    Activate,
    Dismiss,
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DesktopAction")
    }
}

pub enum Effect {
    None,
    Save,
    Launch(ViewerLaunchRequest),
    FocusViewer(u32),
    CloseViewer(u32),
    Alias(SocketAddr, String, Option<String>),
    Wake(SocketAddr),
    Forget(SocketAddr),
    Unlock(SocketAddr, Sensitive),
    Host(Operation),
    Clipboard(String),
    CopyLink,
    Doctor,
    Refresh,
    Hide,
    Exit,
    Activate,
}

use localdesk_control::{protocol::PairingInfoSnapshot, qr::QrCode};
use localdesk_transport::pairing_uri::{
    format_pairing_uri, parse_pairing_uri, PairingSecret, PairingUri,
};
use std::net::Ipv4Addr;

pub struct QrReveal {
    pub addr: SocketAddr,
    pub lan_ips: Vec<Ipv4Addr>,
    pub selected_ip_index: usize,
    fingerprint: String,
    token: SecretToken,
    pub include_token: bool,
    pub cached_qr: Option<QrCode>,
}
impl QrReveal {
    pub fn new(info: PairingInfoSnapshot) -> Self {
        let mut lan_ips = info.lan_ips;
        if !info.addr.ip().is_unspecified() {
            lan_ips.clear()
        }
        lan_ips.retain(|ip| !ip.is_unspecified() && !ip.is_loopback());
        let mut state = Self {
            addr: info.addr,
            lan_ips,
            selected_ip_index: 0,
            fingerprint: info.fingerprint,
            token: info.pairing_token,
            include_token: true,
            cached_qr: None,
        };
        state.rebuild();
        state
    }
    pub fn link(&self) -> Option<PairingSecret> {
        let uri = PairingUri {
            addr: self.addr,
            fingerprint: self.fingerprint.clone(),
            alias: None,
            token: self
                .include_token
                .then(|| PairingSecret(self.token.as_str().to_owned())),
        };
        format_pairing_uri(&uri).ok().map(PairingSecret)
    }
    fn rebuild(&mut self) {
        self.cached_qr = None;
        if let Some(&ip) = self.lan_ips.get(self.selected_ip_index) {
            self.addr.set_ip(ip.into());
        }
        self.cached_qr = self
            .link()
            .and_then(|link| QrCode::encode(link.0.as_bytes()).ok());
    }
}

pub struct Model {
    pub qr: Option<QrReveal>,
    pub reveal_epoch: u64,
    pub page: Page,
    pub prefs: Prefs,
    pub tray_available: bool,
    pub hosts: Vec<HostSummary>,
    pub discovered: Vec<localdesk_transport::lan_mdns::MdnsServiceInfo>,
    pub discovering: bool,
    pub mac: String,
    pub target: String,
    pub alias: String,
    pub pin: String,
    pub token: Sensitive,
    pub advanced: bool,
    pub tofu: bool,
    pub view_only: bool,
    pub dialog: Option<Dialog>,
    pub input: Sensitive,
    pub notice: Option<Notice>,
    pub selected_host: Option<SocketAddr>,
    pub composing_new: bool,
    pub host_filter: String,
    pub doctor_show_passed: bool,
    pub shortcuts_expanded: bool,
    pub channel_dismissed: bool,
    pub kick: bool,
    pub revealed: Option<SecretToken>,
}

impl Model {
    pub fn new(prefs: Prefs, tray_available: bool) -> Self {
        Self {
            qr: None,
            reveal_epoch: 0,
            page: Page::Viewer,
            prefs,
            tray_available,
            hosts: vec![],
            discovered: vec![],
            discovering: false,
            mac: String::new(),
            target: String::new(),
            alias: String::new(),
            pin: String::new(),
            token: Sensitive::default(),
            advanced: false,
            tofu: false,
            view_only: false,
            dialog: None,
            input: Sensitive::default(),
            notice: None,
            selected_host: None,
            composing_new: false,
            host_filter: String::new(),
            doctor_show_passed: false,
            shortcuts_expanded: false,
            channel_dismissed: false,
            kick: false,
            revealed: None,
        }
    }
    pub fn select_default(&mut self) {
        if !self
            .hosts
            .iter()
            .any(|h| Some(h.addr) == self.selected_host)
        {
            self.selected_host = self.hosts.first().map(|h| h.addr);
        }
    }

    pub fn selected(&self) -> Option<&HostSummary> {
        self.hosts
            .iter()
            .find(|h| Some(h.addr) == self.selected_host)
    }

    pub fn matches(&self, name: &str, addr: SocketAddr) -> bool {
        let q = self.host_filter.trim().to_lowercase();
        q.is_empty() || name.to_lowercase().contains(&q) || addr.to_string().contains(&q)
    }

    pub fn has_uri(value: &str) -> bool {
        value
            .as_bytes()
            .windows(b"localdesk://".len())
            .any(|w| w.eq_ignore_ascii_case(b"localdesk://"))
    }

    fn reset_form(&mut self) {
        self.target.clear();
        self.alias.clear();
        self.pin.clear();
        self.advanced = false;
        self.token = Sensitive::default();
        self.tofu = false;
    }

    pub fn effective_close_action(&self) -> CloseAction {
        if self.tray_available && self.prefs.close_to_tray {
            CloseAction::HideToTray
        } else {
            CloseAction::ExitApp
        }
    }
    fn validate_alias(&self, addr: SocketAddr, s: &str) -> Result<(), &'static str> {
        if !s.is_empty() {
            localdesk_transport::validate_host_alias(s)
                .map_err(|_| "别名限 1–64 位字母、数字、点、短横线或下划线")?;
            if self.hosts.iter().any(|h| {
                h.addr != addr && h.alias.as_ref().is_some_and(|a| a.eq_ignore_ascii_case(s))
            }) {
                return Err("该别名已被其他主机使用");
            }
        }
        Ok(())
    }
    pub fn match_hint(&self, prefix: &str) -> Option<&HostSummary> {
        let mut matches = self
            .hosts
            .iter()
            .filter(|h| prefix.len() == 12 && h.fingerprint.starts_with(prefix));
        let found = matches.next()?;
        matches.next().is_none().then_some(found)
    }
    fn connect(&self, saved: Option<SocketAddr>) -> Result<ViewerLaunchRequest, &'static str> {
        let target = self.target.trim();
        let addr = saved
            .or_else(|| target.parse().ok())
            .or_else(|| {
                self.hosts
                    .iter()
                    .find(|h| {
                        h.alias
                            .as_ref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(target))
                    })
                    .map(|h| h.addr)
            })
            .ok_or("请输入 IP:端口 或已保存的别名")?;
        if addr.port() == 0 || addr.ip().is_unspecified() {
            return Err("请输入有效的地址与端口");
        }
        let known = self.hosts.iter().find(|h| h.addrs.contains(&addr));
        if saved.is_some() && known.is_none() {
            return Err("该主机已被移除");
        }
        let mut fingerprint = known.map(|h| h.fingerprint.clone());
        let mut alias = None;
        let mut token = None;
        if saved.is_none() {
            if !self.pin.trim().is_empty() {
                let fp = normalize_fingerprint(&self.pin)
                    .map_err(|_| "SHA-256 指纹必须为 64 位十六进制")?;
                if fingerprint.as_ref().is_some_and(|f| f != &fp) {
                    return Err("指纹与已保存主机不一致，连接已阻止");
                }
                fingerprint = Some(fp);
            }
            if !self.alias.is_empty() {
                self.validate_alias(addr, &self.alias)?;
                alias = Some(self.alias.clone());
            }
            if !self.token.0.is_empty() {
                if self.token.0.len() > 512 {
                    return Err("配对码过长");
                }
                token = Some(
                    SecretToken::new(self.token.0.clone())
                        .map_err(|_| "配对码不能包含空白或控制字符")?,
                );
            }
        }
        if known.is_none() && token.is_none() {
            return Err("首次连接需要配对码");
        }
        if fingerprint.is_none() && !self.tofu {
            return Err("请核对指纹或明确勾选首次信任");
        }
        Ok(ViewerLaunchRequest {
            addr,
            tofu: fingerprint.is_none(),
            fingerprint,
            token,
            alias,
            options: self.prefs,
            view_only: self.view_only,
        })
    }
    pub fn invalidate_reveal(&mut self) {
        self.qr = None;
        self.revealed = None;
        self.reveal_epoch = self.reveal_epoch.wrapping_add(1);
    }
    pub fn host_changed(&mut self, old: Option<u32>, new: Option<u32>) {
        if old != new {
            self.invalidate_reveal()
        }
    }
    fn clear_private(&mut self) {
        self.invalidate_reveal();
        self.input = Sensitive::default();
        self.dialog = None;
        self.kick = false;
        self.token = Sensitive::default();
        self.tofu = false;
    }
    pub fn update(&mut self, a: Action) -> Effect {
        use Action::*;
        use NoticeKind::*;
        let previous = self.notice.take();
        match a {
            Escape if self.dialog.is_some() => return self.update(Cancel),
            Escape if previous.is_some() => {}
            Escape | Back
                if self.page == crate::state::Page::Viewer
                    && (self.composing_new || self.advanced) =>
            {
                self.reset_form();
                self.composing_new = false;
            }
            Escape | Dismiss => {
                if self.page == crate::state::Page::Host && previous.is_none() {
                    self.channel_dismissed = true;
                }
            }
            Back => {}
            TogglePassed => self.doctor_show_passed = !self.doctor_show_passed,
            ToggleShortcuts => self.shortcuts_expanded = !self.shortcuts_expanded,
            Filter(value) if Self::has_uri(&value) => return self.update(Target(value)),
            Filter(value) => self.host_filter = value,
            SubmitFilter => {
                let target = self.host_filter.trim();
                if let Ok(addr) = target.parse::<SocketAddr>() {
                    if addr.port() == 0 || addr.ip().is_unspecified() {
                        self.notice = Some(Error.notice("请输入有效的地址与端口"));
                    } else {
                        self.reset_form();
                        self.composing_new = true;
                        self.host_filter.clear();
                        self.target = addr.to_string();
                    }
                } else if let Some(h) = self.hosts.iter().find(|h| {
                    h.alias
                        .as_ref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(target))
                }) {
                    return self.update(Select(h.addr));
                } else {
                    self.notice = Some(Info.notice("可选择列表中的设备，或输入 IP:端口 后回车"));
                }
            }
            Select(addr) => {
                if self.hosts.iter().any(|h| h.addr == addr) {
                    self.reset_form();
                    self.composing_new = false;
                    self.selected_host = Some(addr);
                }
            }
            Clear | New => {
                self.reset_form();
                self.composing_new = true;
                self.host_filter.clear();
            }
            Page(p) => {
                self.clear_private();
                self.page = p;
                self.channel_dismissed = false;
                return if p == crate::state::Page::Settings {
                    Effect::Doctor
                } else {
                    Effect::Refresh
                };
            }
            Target(t) => {
                if Self::has_uri(&t) {
                    let raw = Sensitive(t);
                    self.reset_form();
                    self.composing_new = true;
                    self.host_filter.clear();
                    match parse_pairing_uri(&raw.0) {
                        Ok(info) => {
                            self.target = info.addr.to_string();
                            self.pin = info.fingerprint;
                            self.alias = info.alias.unwrap_or_default();
                            self.advanced = true;
                            self.notice =
                                Some(Success.notice(if let Some(mut token) = info.token {
                                    self.token = Sensitive(std::mem::take(&mut token.0));
                                    "已解析配对链接并填入地址、指纹与配对码，请核对后连接"
                                } else {
                                    "已填入地址和指纹，请补充配对码后连接"
                                }));
                        }
                        Err(_) => {
                            self.notice = Some(Error.notice("配对链接无效，请检查后重新粘贴"))
                        }
                    }
                    return Effect::None;
                }
                self.target = t;
                self.tofu = false;
                self.token = Sensitive::default();
            }
            Alias(s) => self.alias = s,
            Mac(value) => self.mac = value,
            Wake(addr) => return Effect::Wake(addr),
            Discovered(addr, prefix) => {
                self.clear_private();
                if let Some(h) = self.match_hint(&prefix) {
                    if self.hosts.iter().any(|other| {
                        other.addrs.contains(&addr) && other.fingerprint != h.fingerprint
                    }) {
                        self.notice = Some(Error.notice("地址与已保存指纹冲突，连接已阻止"));
                    } else if let Ok(mut req) = self.connect(Some(h.addr)) {
                        req.addr = addr;
                        self.selected_host = Some(h.addr);
                        self.composing_new = false;
                        return Effect::Launch(req);
                    }
                } else {
                    self.composing_new = true;
                    self.target = addr.to_string();
                    self.pin.clear();
                    self.alias.clear();
                    self.notice = Some(Warn.notice("请核对完整指纹后连接"));
                }
            }
            Pin(s) => {
                self.pin = s;
                self.tofu = false;
            }
            Token(s) => self.token = s,
            Toggle(flag, on) => {
                match flag {
                    Flag::Tofu => self.tofu = on,
                    Flag::Advanced => {
                        self.advanced = on;
                        if on {
                            self.composing_new = true;
                        }
                    }
                    Flag::ViewOnly => self.view_only = on,
                    Flag::Kick => self.kick = on,
                    Flag::Fullscreen => self.prefs.fullscreen = on,
                    Flag::Osd => self.prefs.osd = on,
                    Flag::Match => self.prefs.match_resolution = on,
                    Flag::Reconnect => self.prefs.auto_reconnect = on,
                    Flag::Mdns => self.prefs.mdns_broadcast = on,
                    Flag::Tray => self.prefs.close_to_tray = on,
                }
                if matches!(
                    flag,
                    Flag::Fullscreen
                        | Flag::Osd
                        | Flag::Match
                        | Flag::Reconnect
                        | Flag::Tray
                        | Flag::Mdns
                ) {
                    return Effect::Save;
                }
            }
            Open(d) => {
                self.dialog = Some(d);
                self.kick = false;
                self.input = Sensitive::default();
                if let Dialog::Edit(addr) = d {
                    self.mac = self
                        .hosts
                        .iter()
                        .find(|h| h.addr == addr)
                        .and_then(|h| h.mac.clone())
                        .unwrap_or_default();
                    self.input.0 = self
                        .hosts
                        .iter()
                        .find(|h| h.addr == addr)
                        .and_then(|h| h.alias.clone())
                        .unwrap_or_default();
                }
            }
            Input(v) => {
                if matches!(self.dialog, Some(Dialog::Unlock(_) | Dialog::Edit(_))) {
                    self.input = v;
                }
            }
            Cancel => {
                self.kick = false;
                self.dialog = None;
                self.input = Sensitive::default();
            }
            Confirm => {
                let input = std::mem::take(&mut self.input);
                let Some(d) = self.dialog.take() else {
                    return Effect::None;
                };
                match d {
                    Dialog::Unlock(addr) if !input.0.is_empty() => {
                        return Effect::Unlock(addr, input);
                    }
                    Dialog::Unlock(_) => {
                        self.dialog = Some(d);
                        self.notice = Some(Error.notice("请输入远端登录密码"));
                    }
                    Dialog::Forget(addr) => return Effect::Forget(addr),
                    Dialog::Edit(addr) => match self.validate_alias(addr, &input.0) {
                        Ok(()) => {
                            let mac = (!self.mac.is_empty())
                                .then(|| localdesk_transport::wol::normalize_mac(&self.mac))
                                .transpose();
                            if let Ok(mac) = mac {
                                return Effect::Alias(addr, input.0.clone(), mac);
                            }
                            self.dialog = Some(d);
                            self.input = input;
                            self.notice = Some(Error.notice("MAC 地址无效"));
                        }
                        Err(e) => {
                            self.dialog = Some(d);
                            self.input = input;
                            self.notice = Some(Error.notice(e));
                        }
                    },
                    Dialog::RotateToken => {
                        self.invalidate_reveal();
                        return Effect::Host(Operation::Request(ControlRequest::RotateToken {
                            kick_current: std::mem::take(&mut self.kick),
                        }));
                    }
                    Dialog::Elevation => return Effect::Host(Operation::Elevate),
                }
            }
            Connect(target) => match self.connect(target) {
                Ok(req) => {
                    self.clear_private();
                    return Effect::Launch(req);
                }
                Err(msg) => self.notice = Some(Error.notice(msg)),
            },
            Theme(theme) => {
                self.prefs.theme = theme;
                return Effect::Save;
            }
            HideQr => self.invalidate_reveal(),
            CopyQr if self.qr.is_none() && self.page == crate::state::Page::Host => {
                return Effect::CopyLink
            }
            CopyQr => {
                if let Some(mut s) = self.qr.as_ref().and_then(QrReveal::link) {
                    return Effect::Clipboard(std::mem::take(&mut s.0));
                }
                self.notice = Some(Error.notice("没有可用的配对地址"));
            }
            NextIp => {
                if let Some(q) = self.qr.as_mut().filter(|q| q.lan_ips.len() > 1) {
                    q.selected_ip_index = (q.selected_ip_index + 1) % q.lan_ips.len();
                    q.rebuild();
                }
            }
            IncludeToken(on) => {
                if let Some(q) = &mut self.qr {
                    q.include_token = on;
                    q.rebuild();
                }
            }
            Host(op) => {
                self.dialog = None;
                self.invalidate_reveal();
                return Effect::Host(op);
            }
            ShowToken => {
                if self.revealed.take().is_none() {
                    return Effect::Host(Operation::Reveal);
                }
            }
            FocusViewer(pid) => return Effect::FocusViewer(pid),
            CloseViewer(pid) => return Effect::CloseViewer(pid),
            Copy(v) => return Effect::Clipboard(v),
            Doctor => return Effect::Doctor,
            Refresh => return Effect::Refresh,
            Activate => return Effect::Activate,
            Close => {
                self.clear_private();
                return match self.effective_close_action() {
                    CloseAction::HideToTray => Effect::Hide,
                    CloseAction::ExitApp => Effect::Exit,
                };
            }
            Exit => {
                self.clear_private();
                return Effect::Exit;
            }
        }
        Effect::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pairing_import_never_launches() {
        let mut m = Model::new(Prefs::default(), false);
        m.tofu = true;
        let raw = format!(
            "  LocalDesk://pair?v=1&addr=10.0.0.1:9443&fp={}&name=lab",
            "ab".repeat(32)
        );
        assert!(matches!(
            m.update(Action::Target(format!("{raw}&token=private"))),
            Effect::None
        ));
        assert!(m.advanced && !m.tofu && m.token.0 == "private");
        assert_eq!(
            (m.target.as_str(), m.pin.len(), m.alias.as_str()),
            ("10.0.0.1:9443", 64, "lab")
        );
        assert!(matches!(m.update(Action::Target(raw)), Effect::None));
        assert!(m.token.0.is_empty());
        assert!(matches!(
            m.update(Action::Target("localdesk://pair?token=private".into())),
            Effect::None
        ));
        assert!(
            m.target.is_empty()
                && !m
                    .notice
                    .map(|n| n.message)
                    .unwrap_or_default()
                    .contains("private")
        );
    }
    fn qr() -> anyhow::Result<QrReveal> {
        Ok(QrReveal::new(PairingInfoSnapshot {
            addr: "0.0.0.0:9443".parse()?,
            lan_ips: vec!["10.0.0.1".parse()?, "10.0.0.2".parse()?],
            pairing_token: SecretToken::new("private".into())?,
            fingerprint: "aa".repeat(32),
        }))
    }
    #[test]
    fn qr_clear_and_stale_response_guard() -> anyhow::Result<()> {
        let mut m = Model::new(Prefs::default(), true);
        assert!(m.qr.is_none());
        for a in [
            Action::Page(Page::Viewer),
            Action::Close,
            Action::HideQr,
            Action::Exit,
            Action::Host(Operation::Request(ControlRequest::RotateToken {
                kick_current: false,
            })),
        ] {
            m.qr = Some(qr()?);
            let generation = m.reveal_epoch;
            m.update(a);
            assert!(m.qr.is_none() && generation != m.reveal_epoch);
        }
        m.qr = Some(qr()?);
        m.host_changed(Some(3), Some(3));
        assert!(m.qr.is_some());
        m.host_changed(Some(3), Some(4));
        assert!(m.qr.is_none());
        Ok(())
    }
    #[test]
    fn qr_opt_out_and_address_selection() -> anyhow::Result<()> {
        let mut m = Model::new(Prefs::default(), true);
        m.qr = Some(qr()?);
        assert!(
            matches!(m.update(Action::CopyQr),Effect::Clipboard(s) if s.contains("token=private"))
        );
        m.update(Action::IncludeToken(false));
        m.update(Action::NextIp);
        let Effect::Clipboard(s) = m.update(Action::CopyQr) else {
            panic!("no link")
        };
        assert!(!s.contains("token=") && !s.contains("private") && s.contains("10.0.0.2"));
        let code = QrCode::encode(s.as_bytes())?;
        assert!(m
            .qr
            .as_ref()
            .and_then(|q| q.cached_qr.as_ref())
            .is_some_and(|q| q.render_rgba(1, 4) == code.render_rgba(1, 4)));
        Ok(())
    }
    #[test]
    fn no_ghost_window() {
        for tray in [false, true] {
            for pref in [false, true] {
                let mut m = Model::new(
                    Prefs {
                        close_to_tray: pref,
                        ..Prefs::default()
                    },
                    tray,
                );
                assert_eq!(
                    matches!(m.update(Action::Close), Effect::Hide),
                    tray && pref
                );
            }
        }
    }
    #[test]
    fn tofu_is_bound_to_target_and_pins_are_checked() {
        let mut m = Model::new(Prefs::default(), false);
        assert!(m.connect(None).is_err());
        m.target = "10.0.0.1:9443".into();
        assert!(m.connect(None).is_err());
        m.token = Sensitive("canary".into());
        assert!(m.connect(None).is_err());
        m.update(Action::Toggle(Flag::Tofu, true));
        assert!(m.connect(None).is_ok());
        m.alias = "bad alias".into();
        assert!(m.connect(None).is_err());
        m.alias = "office".into();
        m.update(Action::Pin("ab".repeat(31)));
        assert!(m.connect(None).is_err());
        m.update(Action::Pin("ab".repeat(32)));
        assert!(m.connect(None).is_ok());
        m.update(Action::Target("10.0.0.2:9443".into()));
        assert!(!m.tofu && m.token.0.is_empty());
    }
    #[test]
    fn dialog_scrubs_on_submit_and_cancel() -> anyhow::Result<()> {
        let mut m = Model::new(Prefs::default(), true);
        for action in [Action::Confirm, Action::Cancel, Action::Close] {
            m.update(Action::Open(Dialog::Unlock("127.0.0.1:1".parse()?)));
            let input = Sensitive("canary".into());
            assert!(!format!("{input:?}").contains("canary"));
            let msg = Action::Input(input);
            assert!(!format!("{msg:?}").contains("canary"));
            m.update(msg);
            let submit = matches!(action, Action::Confirm);
            assert_eq!(matches!(m.update(action), Effect::Unlock(..)), submit);
            assert!(m.input.0.is_empty() && m.dialog.is_none());
        }
        Ok(())
    }
}

#[cfg(test)]
mod action_tests {
    use super::*;
    use anyhow::Result;
    #[test]
    fn mdns_hint_requires_unique_full_pin() -> Result<()> {
        let mut m = Model::new(Prefs::default(), true);
        let old = "192.0.2.1:9".parse()?;
        let next = "192.0.2.2:9".parse()?;
        let fp = "ab".repeat(32);
        let action = Action::Discovered(next, fp[..12].into());
        for n in 0..2 {
            m.hosts.push(HostSummary {
                addr: old,
                addrs: vec![old],
                mac: None,
                alias: None,
                fingerprint: if n == 0 {
                    fp.clone()
                } else {
                    format!("{}cc", &fp[..62])
                },
                fingerprint_short: String::new(),
            });
            if n == 0 {
                let Effect::Launch(req) = m.update(action.clone()) else {
                    anyhow::bail!("missing launch")
                };
                assert_eq!(req.addr, next);
                assert_eq!(req.fingerprint.as_ref(), Some(&fp));
                assert!(!req.tofu && req.token.is_none());
            }
        }
        assert!(matches!(m.update(action), Effect::None));
        assert_eq!(m.target, next.to_string());
        Ok(())
    }

    #[test]
    fn saved_alias_never_reuses_quick_connect_secret() -> Result<()> {
        let mut m = Model::new(Prefs::default(), true);
        let addr = "127.0.0.1:9443".parse()?;
        m.hosts.push(HostSummary {
            addrs: vec![addr],
            mac: None,
            addr,
            alias: Some("Desk".into()),
            fingerprint: "ab".repeat(32),
            fingerprint_short: String::new(),
        });
        m.target = "desk".into();
        m.token = Sensitive("unrelated".into());
        m.pin = "cd".repeat(32);
        assert!(m.connect(None).is_err());
        let Effect::Launch(req) = m.update(Action::Connect(Some(addr))) else {
            anyhow::bail!("no launch")
        };
        assert!(req.token.is_none() && !req.tofu && req.alias.is_none());
        assert!(m.token.0.is_empty());
        assert!(m.validate_alias("127.0.0.2:9443".parse()?, "desk").is_err());
        assert!(matches!(
            m.update(Action::Open(Dialog::Forget(addr))),
            Effect::None
        ));
        assert!(matches!(m.update(Action::Confirm), Effect::Forget(a) if a == addr));
        assert!(matches!(m.update(Action::Confirm), Effect::None));
        Ok(())
    }
    #[test]
    fn actions_clear_secrets_and_issue_only_explicit_effects() -> Result<()> {
        let mut m = Model::new(Prefs::default(), true);
        assert!(matches!(
            m.update(Action::ShowToken),
            Effect::Host(Operation::Reveal)
        ));
        m.revealed = Some(SecretToken::new("canary".into())?);
        assert!(matches!(m.update(Action::ShowToken), Effect::None));
        assert!(m.revealed.is_none());
        for f in [
            Flag::Tray,
            Flag::Fullscreen,
            Flag::Osd,
            Flag::Reconnect,
            Flag::Match,
        ] {
            assert!(matches!(m.update(Action::Toggle(f, false)), Effect::Save));
        }
        for f in [Flag::Advanced, Flag::Tofu, Flag::ViewOnly, Flag::Kick] {
            assert!(matches!(m.update(Action::Toggle(f, true)), Effect::None));
        }
        m.update(Action::Token(Sensitive("canary".into())));
        m.revealed = Some(SecretToken::new("canary".into())?);
        assert!(matches!(
            m.update(Action::Page(Page::Settings)),
            Effect::Doctor
        ));
        assert!(m.token.0.is_empty() && !m.tofu && m.revealed.is_none());
        assert!(matches!(
            m.update(Action::Page(Page::Viewer)),
            Effect::Refresh
        ));
        assert!(matches!(m.update(Action::Activate), Effect::Activate));
        assert!(matches!(m.update(Action::Exit), Effect::Exit));
        Ok(())
    }

    #[test]
    fn explicit_dialog_and_host_transitions() -> Result<()> {
        let mut m = Model::new(Prefs::default(), false);
        let addr = "127.0.0.1:9443".parse()?;
        m.update(Action::Open(Dialog::Edit(addr)));
        m.update(Action::Input(Sensitive("bad name".into())));
        assert!(matches!(m.update(Action::Confirm), Effect::None));
        assert!(m.dialog == Some(Dialog::Edit(addr)) && m.notice.is_some());
        m.update(Action::Input(Sensitive("desk".into())));
        assert!(
            matches!(m.update(Action::Confirm), Effect::Alias(a,n,None) if a==addr && n=="desk")
        );
        m.update(Action::Open(Dialog::Unlock(addr)));
        assert!(matches!(m.update(Action::Confirm), Effect::None));
        assert!(m.notice.is_some());
        m.update(Action::Cancel);
        m.update(Action::Open(Dialog::Elevation));
        assert!(matches!(
            m.update(Action::Confirm),
            Effect::Host(Operation::Elevate)
        ));
        for op in [
            Operation::Start,
            Operation::Stop,
            Operation::Restart,
            Operation::Install,
            Operation::Fallback,
            Operation::Authorize,
            Operation::CopyToken,
            Operation::Request(ControlRequest::DisconnectViewer),
            Operation::Request(ControlRequest::SwitchMonitor { index: 1 }),
            Operation::Request(ControlRequest::RotateToken { kick_current: true }),
        ] {
            assert!(matches!(m.update(Action::Host(op)), Effect::Host(actual) if actual==op));
        }
        assert!(matches!(
            m.update(Action::CloseViewer(5)),
            Effect::CloseViewer(5)
        ));
        assert!(matches!(m.update(Action::Copy("addr".into())), Effect::Clipboard(s) if s=="addr"));
        assert!(matches!(m.update(Action::Doctor), Effect::Doctor));
        assert!(matches!(m.update(Action::Refresh), Effect::Refresh));
        assert!(matches!(m.update(Action::Dismiss), Effect::None));
        Ok(())
    }
}

#[cfg(test)]
mod c1_tests {
    use super::*;
    fn model() -> Model {
        Model::new(Prefs::default(), true)
    }

    #[test]
    fn directory_import_is_not_a_launch_or_a_filter_secret() -> anyhow::Result<()> {
        let mut m = model();
        let addr = "10.0.0.5:9443".parse()?;
        m.hosts.push(HostSummary {
            addr,
            addrs: vec![addr],
            alias: Some("Office".into()),
            fingerprint: "ab".repeat(32),
            fingerprint_short: String::new(),
            mac: None,
        });
        m.select_default();
        assert_eq!(m.selected_host, Some(addr));
        m.update(Action::Filter("OfFi".into()));
        assert!(m.matches("office", addr));
        assert!(!m.matches("lab", addr));
        m.update(Action::Filter("10.0.0.".into()));
        assert!(m.matches("lab", addr));
        m.update(Action::Filter("10.0.0.1:9443".into()));
        assert!(matches!(m.update(Action::SubmitFilter), Effect::None));
        assert!(m.composing_new && m.target == "10.0.0.1:9443");
        let uri = format!(
            "localdesk://pair?v=1&addr=10.0.0.2:9443&fp={}&token=private",
            "aa".repeat(32)
        );
        assert!(matches!(m.update(Action::Filter(uri)), Effect::None));
        assert!(m.host_filter.is_empty() && m.token.0 == "private" && !m.tofu);
        assert_eq!(m.notice.map(|n| n.kind), Some(NoticeKind::Success));
        m.update(Action::Escape);
        assert!(m.composing_new && m.notice.is_none());
        m.update(Action::Escape);
        assert!(!m.composing_new && m.token.0.is_empty() && m.pin.is_empty());
        m.update(Action::Filter("localdesk://bad?token=private".into()));
        assert_eq!(m.notice.map(|n| n.kind), Some(NoticeKind::Error));
        assert!(m.host_filter.is_empty() && m.token.0.is_empty());
        Ok(())
    }
    #[test]
    fn rotation_requires_confirmation_and_does_not_latch_kick() {
        let mut m = model();
        for kick in [false, true] {
            assert!(matches!(
                m.update(Action::Open(Dialog::RotateToken)),
                Effect::None
            ));
            m.update(Action::Toggle(Flag::Kick, true));
            assert!(matches!(m.update(Action::Escape), Effect::None));
            assert!(m.dialog.is_none() && !m.kick);
            assert!(matches!(m.update(Action::Confirm), Effect::None));
            m.update(Action::Open(Dialog::RotateToken));
            m.update(Action::Toggle(Flag::Kick, kick));
            let epoch = m.reveal_epoch;
            assert!(matches!(
                m.update(Action::Confirm),
                Effect::Host(Operation::Request(ControlRequest::RotateToken { kick_current }))
                    if kick_current == kick
            ));
            assert!(m.reveal_epoch != epoch && !m.kick && m.dialog.is_none());
        }
    }
    #[test]
    fn preference_disclosure_is_ephemeral() {
        let mut m = model();
        for expected in [true, false] {
            assert!(matches!(m.update(Action::TogglePassed), Effect::None));
            assert!(matches!(m.update(Action::ToggleShortcuts), Effect::None));
            assert_eq!(
                (m.doctor_show_passed, m.shortcuts_expanded),
                (expected, expected)
            );
        }
        for flag in [
            Flag::Fullscreen,
            Flag::Match,
            Flag::Osd,
            Flag::Mdns,
            Flag::Reconnect,
        ] {
            assert!(matches!(m.update(Action::Toggle(flag, true)), Effect::Save));
        }
        assert!(m.prefs.fullscreen && m.prefs.match_resolution && m.prefs.osd);
    }
}
