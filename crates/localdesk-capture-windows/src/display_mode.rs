//! Session-scoped overrides. Only the platform backend owns native mode records.
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

#[cfg(windows)]
pub(crate) mod gdi;
#[cfg(test)]
mod tests;
pub mod watchdog;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub bits_per_pel: u32,
    pub fixed_output: u32,
    pub orientation: u32,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ModeSelectionError {
    InvalidDimensions,
    AlreadyMatched,
    NotEnumerated,
}

pub fn select_matching_mode(
    current: DisplayMode,
    available: &[DisplayMode],
    w: u32,
    h: u32,
) -> Result<DisplayMode, ModeSelectionError> {
    if !(640..=7680).contains(&w) || !(480..=4320).contains(&h) {
        return Err(ModeSelectionError::InvalidDimensions);
    }
    if (current.width, current.height) == (w, h) {
        return Err(ModeSelectionError::AlreadyMatched);
    }
    available
        .iter()
        .copied()
        .filter(|m| {
            (m.width, m.height) == (w, h)
                && m.bits_per_pel == current.bits_per_pel
                && m.orientation == current.orientation
        })
        .max_by_key(|m| {
            (
                m.refresh_hz <= current.refresh_hz,
                m.refresh_hz,
                m.fixed_output == current.fixed_output,
                m.fixed_output == 0,
            )
        })
        .ok_or(ModeSelectionError::NotEnumerated)
}

#[derive(Debug, PartialEq, Eq)]
pub enum RestoreAction {
    AlreadyOriginal,
    RestoreToOriginal,
    SkipUserModified,
}

pub fn restore_decision(
    current: DisplayMode,
    original: DisplayMode,
    applied: DisplayMode,
) -> RestoreAction {
    if current == original {
        RestoreAction::AlreadyOriginal
    } else if current == applied {
        RestoreAction::RestoreToOriginal
    } else {
        RestoreAction::SkipUserModified
    }
}

pub trait DisplayModeApi {
    fn current_mode(&mut self) -> Result<DisplayMode>;
    fn enumerate_modes(&mut self) -> Result<Vec<DisplayMode>>;
    fn test_mode(&self, mode: DisplayMode) -> Result<()>;
    fn apply_mode(&mut self, mode: DisplayMode) -> Result<()>;
}

pub trait Watchdog {
    fn arm(&mut self, device: &str, original: DisplayMode, applied: DisplayMode) -> Result<()>;
    fn update(&mut self, applied: DisplayMode, pending: bool) -> Result<()>;
    fn disarm(&mut self) -> Result<()>;
}

pub fn restore(
    api: &mut impl DisplayModeApi,
    original: DisplayMode,
    applied: DisplayMode,
) -> Result<bool> {
    let current = api.current_mode()?;
    match restore_decision(current, original, applied) {
        RestoreAction::AlreadyOriginal => Ok(false),
        RestoreAction::SkipUserModified => {
            tracing::warn!(
                ?current,
                ?original,
                ?applied,
                "preserving user display change"
            );
            Ok(false)
        }
        RestoreAction::RestoreToOriginal => {
            api.test_mode(original)?;
            if api.current_mode()? != applied {
                tracing::warn!("display changed during restore preflight");
                return Ok(false);
            }
            api.apply_mode(original)?;
            Ok(true)
        }
    }
}

pub struct ResolutionMatchController<A, W> {
    device: String,
    api: A,
    watchdog: W,
    active: Option<(DisplayMode, DisplayMode)>,
}

impl<A: DisplayModeApi, W: Watchdog> ResolutionMatchController<A, W> {
    pub fn new(device: String, api: A, watchdog: W) -> Self {
        Self {
            device,
            api,
            watchdog,
            active: None,
        }
    }

    #[cfg(windows)]
    pub(crate) fn original_display(&self) -> Option<(&str, DisplayMode)> {
        self.active.map(|(mode, _)| (self.device.as_str(), mode))
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn match_on_device(&mut self, device: &str, w: u32, h: u32) -> Result<bool> {
        if self.device != device {
            bail!("display override belongs to another monitor");
        }
        self.match_resolution(w, h)
    }

    pub fn match_resolution(&mut self, w: u32, h: u32) -> Result<bool> {
        let current = self.api.current_mode()?;
        if self.active.is_some_and(|(_, last)| current != last) {
            bail!("display changed outside LocalDesk");
        }
        let modes = self.api.enumerate_modes()?;
        let target = match select_matching_mode(current, &modes, w, h) {
            Ok(m) => m,
            Err(ModeSelectionError::AlreadyMatched) => return Ok(false),
            Err(err) => bail!("cannot match {w}x{h}: {err:?}"),
        };
        self.api.test_mode(target)?;
        tracing::debug!(?target, "display mode preflight passed");
        let updating = self.active.is_some();
        let original = if let Some((original, _)) = self.active {
            self.watchdog.update(target, true)?;
            original
        } else {
            self.watchdog.arm(&self.device, current, target)?;
            tracing::debug!("display watchdog ARMED");
            current
        };
        let applied = (|| {
            if self.api.current_mode()? != current {
                bail!("display changed during preflight");
            }
            self.api.apply_mode(target)
        })();
        if let Err(err) = applied {
            if let Some((_, previous)) = self.active {
                self.watchdog.update(previous, false)?;
            } else {
                self.watchdog.disarm()?;
            }
            return Err(err);
        }
        self.active = Some((original, target));
        tracing::debug!(?target, "temporary display mode applied");
        // Confirm a second transition so a crash during apply also covers the prior mode.
        if updating {
            if let Err(err) = self.watchdog.update(target, false) {
                self.restore_resolution()?;
                return Err(err);
            }
        }
        Ok(true)
    }

    pub fn restore_resolution(&mut self) -> Result<bool> {
        let Some((original, applied)) = self.active else {
            return Ok(false);
        };
        let result = restore(&mut self.api, original, applied);
        match result {
            Ok(restored) => {
                self.active = None;
                self.watchdog.disarm()?;
                tracing::debug!("display watchdog DISARMED");
                Ok(restored)
            }
            Err(err) => {
                self.active = Some((original, applied));
                Err(err)
            }
        }
    }
}
pub const TEMPORARY_FLAGS: u32 = 0;
