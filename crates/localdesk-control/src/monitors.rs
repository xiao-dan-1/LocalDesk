use anyhow::Result;
#[derive(Debug, Clone)]
pub struct LocalMonitorInfo {
    pub index: usize,
    pub name: String,
    pub model: String,
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub is_primary: bool,
    pub refresh_hz: Option<f64>,
    pub scale: Option<f64>,
}

pub async fn list_local_monitors() -> Result<Vec<LocalMonitorInfo>> {
    #[cfg(target_os = "linux")]
    let monitors = localdesk_capture_linux::list_wayland_monitors()
        .await?
        .into_iter()
        .map(|m| LocalMonitorInfo {
            index: m.index,
            name: m.connector,
            model: format!("{} {}", m.vendor, m.product).trim().into(),
            width: m.width,
            height: m.height,
            left: m.left,
            top: m.top,
            is_primary: m.is_primary,
            refresh_hz: Some(m.refresh_hz),
            scale: Some(m.scale),
        });
    #[cfg(windows)]
    let monitors = localdesk_capture_windows::list_dxgi_monitors()?
        .into_iter()
        .map(|m| LocalMonitorInfo {
            index: m.index,
            name: m.name,
            model: m.adapter_name,
            width: m.bounds.width,
            height: m.bounds.height,
            left: m.bounds.left,
            top: m.bounds.top,
            is_primary: m.is_primary,
            refresh_hz: None,
            scale: None,
        });
    Ok(monitors.collect())
}

pub fn format_monitors_table(monitors: &[LocalMonitorInfo]) -> String {
    if monitors.is_empty() {
        return "No active monitors found.\n".into();
    }
    let mut out = format!(
        "{:<5} {:<16} {:<32} {:<20} {:<12} {:<6} PRIMARY\n", "INDEX", "NAME",
        "MODEL/ADAPTER", "MODE", "POSITION", "SCALE"
    );
    for m in monitors {
        let hz = m.refresh_hz.map(|n| format!("@{n:.3}Hz")).unwrap_or_default();
        let mode = format!("{}x{}{hz}", m.width, m.height);
        let pos = format!("{},{}", m.left, m.top);
        let scale = m.scale.map(|s| format!("{s:.2}")).unwrap_or_else(|| "-".into());
        out.push_str(
            &format!(
                "{:<5} {:<16} {:<32} {:<20} {:<12} {:<6} {}\n", m.index, m.name, m.model,
                mode, pos, scale, if m.is_primary { "yes" } else { "no" }
            ),
        );
    }
    out.push_str(
        if cfg!(windows) {
            "Hint: pass localdesk host --monitor <INDEX|NAME|primary>.\n"
        } else {
            "GNOME Wayland selects monitors via the portal. Run localdesk authorize-monitors or localdesk host --monitor reselect.\n"
        },
    );
    out
}

#[test]
fn monitor_position_and_scale() {
    assert!(format_monitors_table(&[]).contains("No active"));
    let table = format_monitors_table(
        &[
            LocalMonitorInfo {
                index: 0,
                name: "DP-1".into(),
                model: "Test".into(),
                width: 1920,
                height: 1080,
                left: -1920,
                top: 0,
                is_primary: true,
                refresh_hz: Some(60.0),
                scale: Some(1.25),
            },
        ],
    );
    for s in ["-1920,0", "60.000Hz", "1.25", "yes", "DP-1"] {
        assert!(table.contains(s));
    }
}
