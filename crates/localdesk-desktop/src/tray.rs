use crate::state::{Action, Operation};
use anyhow::Result;
use iced::{Subscription, futures::stream};
use localdesk_control::hosts::HostSummary;
use std::{
    hash::{Hash, Hasher},
    sync::Arc,
};
use tokio::sync::{Mutex, mpsc::{UnboundedSender, UnboundedReceiver}};
use tray_icon::{
    TrayIconBuilder, TrayIcon, TrayIconEvent, MouseButton, MouseButtonState, Icon,
    menu::{Menu, MenuItem, Submenu, MenuEvent},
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
        Subscription::run_with(
            self.clone(),
            |events| stream::unfold(
                events.clone(),
                |events| async move {
                    let next = events.0.lock().await.recv().await?;
                    Some((next, events))
                },
            ),
        )
    }
}

#[cfg(target_os = "linux")]
pub async fn watcher(tx: UnboundedSender<Event>) -> Result<()> {
    use iced::futures::StreamExt;
    let conn = zbus::Connection::session().await?;
    let name = "org.kde.StatusNotifierWatcher";
    let bus = zbus::fdo::DBusProxy::new(&conn).await?;
    let mut changes = bus.receive_name_owner_changed_with_args(&[(0, name)]).await?;
    anyhow::ensure!(bus.name_has_owner(name.try_into() ?). await ?, "无托盘宿主");
    let proxy = zbus::Proxy::new(&conn, name, "/StatusNotifierWatcher", name).await?;
    let mut gone = proxy.receive_signal("StatusNotifierHostUnregistered").await?;
    anyhow::ensure!(
        proxy.get_property::< bool > ("IsStatusNotifierHostRegistered"). await ?,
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

pub fn rgba() -> Vec<u8> {
    let mut pixels = Vec::with_capacity(4096);
    for y in 0i32..32 {
        for x in 0i32..32 {
            let edge = (x - 6).min(25 - x).min(0).pow(2)
                + (y - 6).min(25 - y).min(0).pow(2);
            let monitor = (5..27).contains(&x) && (7..22).contains(&y)
                && (!(7..25).contains(&x) || !(9..20).contains(&y));
            let stand = (14..18).contains(&x) && (22..25).contains(&y)
                || (10..22).contains(&x) && y == 25;
            pixels
                .extend_from_slice(
                    if edge > 36 {
                        &[0, 0, 0, 0]
                    } else if monitor || stand {
                        &[255, 255, 255, 255]
                    } else if (17..23).contains(&x) && (16..18).contains(&y) {
                        &[78, 245, 192, 255]
                    } else {
                        &[23, 87, 198, 255]
                    },
                );
        }
    }
    pixels
}

fn action(id: &str) -> Option<Action> {
    Some(
        match id {
            "open" => Action::Activate,
            "hide" => Action::Close,
            "quit" => Action::Exit,
            "start" => Action::Host(Operation::Start),
            "stop" => Action::Host(Operation::Stop),
            "copy" => Action::Host(Operation::CopyToken),
            _ => Action::Connect(Some(id.strip_prefix("quick:")?.parse().ok()?)),
        },
    )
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
    entries: Entries,
}

impl Tray {
    pub fn create(tx: UnboundedSender<Event>) -> Result<Self> {
        let entries = Entries {
            visible: true,
            running: false,
            quick: vec![],
        };
        let menu_tx = tx.clone();
        MenuEvent::set_event_handler(
            Some(
                Arc::new(move |e: MenuEvent| {
                    if let Some(a) = action(&e.id().0) {
                        let _ = menu_tx.send(Event::Act(a));
                    }
                }),
            ),
        );
        TrayIconEvent::set_event_handler(
            Some(move |e: TrayIconEvent| {
                if matches!(
                    e, TrayIconEvent::Click { button : MouseButton::Left, button_state :
                    MouseButtonState::Up,.. }
                ) {
                    let _ = tx.send(Event::Act(Action::Activate));
                }
            }),
        );
        let icon = TrayIconBuilder::new()
            .with_title("LocalDesk")
            .with_tooltip("LocalDesk")
            .with_icon(Icon::from_rgba(rgba(), 32, 32)?)
            .with_menu_on_left_click(false)
            .with_menu(Box::new(entries.menu()?))
            .build()?;
        Ok(Self { icon, entries })
    }
    pub fn sync(&mut self, visible: bool, running: bool, hosts: &[HostSummary]) {
        let quick = hosts
            .iter()
            .map(|h| (
                format!("quick:{}", h.addr),
                h.alias.clone().unwrap_or_else(|| h.addr.to_string()),
            ))
            .collect();
        let next = Entries { visible, running, quick };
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
    assert!(matches!(action("quick:127.0.0.1:9443"), Some(Action::Connect(Some(_)))));
    assert!(matches!(action("quit"), Some(Action::Exit)));
    assert_eq!(rgba().len(), 4096);
}
