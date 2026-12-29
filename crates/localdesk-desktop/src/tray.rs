use crate::state::{Action, Operation};
use anyhow::Result;
use iced::{futures::stream, Subscription};
use localdesk_control::hosts::HostSummary;
use std::{
    hash::{Hash, Hasher},
    sync::Arc,
};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender},
    Mutex,
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, Submenu},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};
pub enum Event {
    Act(Action),
    #[cfg(target_os = "linux")]
    Lost,
}

#[derive(Clone)]
pub struct Events(Arc<Mutex<UnboundedReceiver<Event>>>);
impl Hash for Events {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state)
    }
}

impl Events {
    pub fn new(rx: UnboundedReceiver<Event>) -> Self {
        Self(Arc::new(Mutex::new(rx)))
    }
    pub fn subscription(&self) -> Subscription<Event> {
        Subscription::run_with(self.clone(), |events| {
            stream::unfold(events.clone(), |events| async move {
                let next = events.0.lock().await.recv().await?;
                Some((next, events))
            })
        })
    }
}

#[cfg(target_os = "linux")]
pub async fn watcher(tx: UnboundedSender<Event>) -> Result<()> {
    use iced::futures::StreamExt;
    let conn = zbus::Connection::session().await?;
    let name = "org.kde.StatusNotifierWatcher";
    let bus = zbus::fdo::DBusProxy::new(&conn).await?;
    let mut changes = bus
        .receive_name_owner_changed_with_args(&[(0, name)])
        .await?;
    anyhow::ensure!(bus.name_has_owner(name.try_into()?).await?, "无托盘宿主");
    let proxy = zbus::Proxy::new(&conn, name, "/StatusNotifierWatcher", name).await?;
    let mut gone = proxy
        .receive_signal("StatusNotifierHostUnregistered")
        .await?;
    anyhow::ensure!(
        proxy
            .get_property::<bool>("IsStatusNotifierHostRegistered")
            .await?,
        "托盘未注册"
    );
    tokio::spawn(async move {
        tokio::select! {
            _ = changes.next() => {}, _ = gone.next() => {}
        }
        let _ = tx.send(Event::Lost);
    });
    Ok(())
}

use crate::icon::{render_tray_icon, TrayHostStatus, TrayIconVariant, TraySurface};
fn tray_image(size: u32, variant: TrayIconVariant) -> Result<Icon> {
    Ok(Icon::from_rgba(
        render_tray_icon(size, variant),
        size,
        size,
    )?)
}
fn action(id: &str) -> Option<Action> {
    Some(match id {
        "open" => Action::Activate,
        "hide" => Action::Close,
        "quit" => Action::Exit,
        "start" => Action::Host(Operation::Start),
        "stop" => Action::Host(Operation::Stop),
        "copy" => Action::Host(Operation::CopyToken),
        _ => Action::Connect(Some(id.strip_prefix("quick:")?.parse().ok()?)),
    })
}

#[derive(PartialEq)]
struct Entries {
    visible: bool,
    running: bool,
    quick: Vec<(String, String)>,
}

impl Entries {
    fn menu(&self) -> Result<Menu> {
        let menu = Menu::new();
        let item = |id: &str, title: &str, enabled| {
            menu.append(&MenuItem::with_id(id, title, enabled, None))
        };
        item("open", "打开主窗口", true)?;
        item("hide", "隐藏主窗口", self.visible)?;
        item(
            "status",
            if self.running {
                "本机 Host · 运行中"
            } else {
                "本机 Host · 未连接"
            },
            false,
        )?;
        item("start", "启动本机 Host", !self.running)?;
        item("stop", "停止本机 Host", self.running)?;
        let quick = Submenu::new("快速连接", !self.quick.is_empty());
        for (id, title) in &self.quick {
            quick.append(&MenuItem::with_id(id.as_str(), title, true, None))?;
        }
        menu.append(&quick)?;
        item("copy", "复制本机配对码", self.running)?;
        item("quit", "退出 LocalDesk", true)?;
        Ok(menu)
    }
}

pub struct Tray {
    icon: TrayIcon,
    variant: TrayIconVariant,
    size: u32,
    tooltip: &'static str,
    entries: Entries,
}

impl Tray {
    pub fn create(tx: UnboundedSender<Event>, dark: bool) -> Result<Self> {
        let entries = Entries {
            visible: true,
            running: false,
            quick: vec![],
        };
        let menu_tx = tx.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            if let Some(a) = action(&e.id().0) {
                let _ = menu_tx.send(Event::Act(a));
            }
        })));
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if matches!(
                e,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                let _ = tx.send(Event::Act(Action::Activate));
            }
        }));
        let variant = TrayIconVariant {
            surface: if dark {
                TraySurface::DarkTaskbar
            } else {
                TraySurface::LightTaskbar
            },
            status: TrayHostStatus::Stopped,
        };
        let size = crate::platform_theme::tray_size();
        let tooltip = "LocalDesk · 本机未启动";
        let icon = TrayIconBuilder::new()
            .with_title("LocalDesk")
            .with_tooltip(tooltip)
            .with_icon(tray_image(size, variant)?)
            .with_menu_on_left_click(false)
            .with_menu(Box::new(entries.menu()?))
            .build()?;
        Ok(Self {
            icon,
            entries,
            variant,
            size,
            tooltip,
        })
    }
    pub fn sync(
        &mut self,
        visible: bool,
        running: bool,
        hosts: &[HostSummary],
        variant: TrayIconVariant,
        tooltip: &'static str,
    ) {
        let size = crate::platform_theme::tray_size();
        if self.variant != variant || self.size != size {
            if let Ok(image) = tray_image(size, variant) {
                if self.icon.set_icon(Some(image)).is_ok() {
                    self.variant = variant;
                    self.size = size;
                }
            }
        }
        if tooltip != self.tooltip && self.icon.set_tooltip(Some(tooltip)).is_ok() {
            self.tooltip = tooltip;
        }
        let quick = hosts
            .iter()
            .map(|h| {
                (
                    format!("quick:{}", h.addr),
                    h.alias.clone().unwrap_or_else(|| h.addr.to_string()),
                )
            })
            .collect();
        let next = Entries {
            visible,
            running,
            quick,
        };
        if self.entries != next {
            if let Ok(menu) = next.menu() {
                self.icon.set_menu(Some(Box::new(menu)));
                self.entries = next;
            }
        }
    }
}

#[test]
fn tray_routes_only_known_commands() {
    assert!(action("quick:--invalid").is_none());
    assert!(matches!(
        action("quick:127.0.0.1:9443"),
        Some(Action::Connect(Some(_)))
    ));
    assert!(matches!(action("quit"), Some(Action::Exit)));
    assert_eq!(crate::icon::render_app_icon(64).len(), 64 * 64 * 4);
}
