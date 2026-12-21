//! Keep native DEVMODEW records locally. Never accept a raw mode from the peer.
use super::{DisplayMode, DisplayModeApi};
use anyhow::{bail, Context, Result};
use windows::{
    core::PCWSTR,
    Win32::{Foundation::HWND, Graphics::Gdi::*},
};

pub struct Gdi {
    name: Vec<u16>,
    original: Option<DEVMODEW>,
    modes: Vec<DEVMODEW>,
}

fn mode(d: &DEVMODEW) -> DisplayMode {
    let display = unsafe { d.Anonymous1.Anonymous2 };
    DisplayMode {
        width: d.dmPelsWidth,
        height: d.dmPelsHeight,
        refresh_hz: d.dmDisplayFrequency,
        bits_per_pel: d.dmBitsPerPel,
        fixed_output: display.dmDisplayFixedOutput.0,
        orientation: display.dmDisplayOrientation.0,
    }
}

impl Gdi {
    pub fn new(device: &str) -> Result<Self> {
        if !device
            .strip_prefix(r"\\.\DISPLAY")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        {
            bail!("invalid DXGI device name");
        }
        Ok(Self {
            name: device.encode_utf16().chain([0]).collect(),
            original: None,
            modes: Vec::new(),
        })
    }

    fn read(&self, index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
        let mut d = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(self.name.as_ptr()),
                index,
                &mut d,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool()
        .then_some(d)
    }

    fn change(&self, requested: DisplayMode, preflight: bool) -> Result<()> {
        let record = self
            .original
            .iter()
            .chain(&self.modes)
            .find(|d| mode(d) == requested)
            .context("not an enumerated mode or current snapshot")?;
        let flags = if preflight {
            CDS_TEST
        } else {
            CDS_TYPE(super::TEMPORARY_FLAGS)
        };
        let status = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(self.name.as_ptr()),
                Some(record),
                HWND::default(),
                flags,
                None,
            )
        };
        if status != DISP_CHANGE_SUCCESSFUL {
            bail!(
                "ChangeDisplaySettingsExW preflight={preflight} status={}",
                status.0
            );
        }
        Ok(())
    }
}

impl DisplayModeApi for Gdi {
    fn current_mode(&mut self) -> Result<DisplayMode> {
        let current = self
            .read(ENUM_CURRENT_SETTINGS)
            .context("no current mode for active DXGI device")?;
        self.original.get_or_insert(current);
        Ok(mode(&current))
    }
    fn enumerate_modes(&mut self) -> Result<Vec<DisplayMode>> {
        self.modes = (0..)
            .map_while(|i| self.read(ENUM_DISPLAY_SETTINGS_MODE(i)))
            .collect();
        Ok(self.modes.iter().map(mode).collect())
    }
    fn test_mode(&self, m: DisplayMode) -> Result<()> {
        self.change(m, true)
    }
    fn apply_mode(&mut self, m: DisplayMode) -> Result<()> {
        self.change(m, false)
    }
}

const _: () = assert!(super::TEMPORARY_FLAGS & CDS_UPDATEREGISTRY.0 == 0);
