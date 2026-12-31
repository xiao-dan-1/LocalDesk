use super::*;
use std::{cell::RefCell, rc::Rc};

const ORIGINAL: DisplayMode = DisplayMode {
    width: 2560,
    height: 1440,
    refresh_hz: 200,
    bits_per_pel: 32,
    fixed_output: 0,
    orientation: 0,
};
const TARGET: DisplayMode = DisplayMode {
    width: 1920,
    height: 1080,
    ..ORIGINAL
};
const OTHER: DisplayMode = DisplayMode {
    width: 1600,
    height: 900,
    refresh_hz: 60,
    ..ORIGINAL
};

#[test]
fn select_enumerated_refresh_and_scaling() {
    let modes = [60, 120, 144, 200]
        .into_iter()
        .flat_map(|refresh_hz| {
            [0, 1, 2].map(|fixed_output| DisplayMode {
                refresh_hz,
                fixed_output,
                ..TARGET
            })
        })
        .collect::<Vec<_>>();
    let pick = |current| select_matching_mode(current, &modes, 1920, 1080);
    assert_eq!(pick(ORIGINAL), Ok(TARGET));
    assert_eq!(
        pick(DisplayMode {
            fixed_output: 1,
            ..ORIGINAL
        }),
        Ok(DisplayMode {
            fixed_output: 1,
            ..TARGET
        })
    );
    assert_eq!(
        pick(DisplayMode {
            refresh_hz: 165,
            ..ORIGINAL
        })
        .map(|m| m.refresh_hz),
        Ok(144)
    );
    assert_eq!(
        pick(DisplayMode {
            refresh_hz: 50,
            ..ORIGINAL
        }),
        Ok(TARGET)
    );
    assert_eq!(
        pick(DisplayMode {
            fixed_output: 3,
            ..ORIGINAL
        }),
        Ok(TARGET)
    );
    for bad in [
        DisplayMode {
            bits_per_pel: 16,
            ..ORIGINAL
        },
        DisplayMode {
            orientation: 1,
            ..ORIGINAL
        },
    ] {
        assert_eq!(pick(bad), Err(ModeSelectionError::NotEnumerated));
    }
}

#[test]
fn reject_invalid_missing_and_already_matched() {
    for (w, h) in [(0, 0), (320, 240), (9999, 9999), (640, 479), (7681, 4320)] {
        assert_eq!(
            select_matching_mode(ORIGINAL, &[TARGET], w, h),
            Err(ModeSelectionError::InvalidDimensions)
        );
    }
    assert_eq!(
        select_matching_mode(ORIGINAL, &[TARGET], 1919, 1080),
        Err(ModeSelectionError::NotEnumerated)
    );
    assert_eq!(
        select_matching_mode(TARGET, &[TARGET], 1920, 1080),
        Err(ModeSelectionError::AlreadyMatched)
    );
    let mut c = controller("");
    assert!(!c.match_resolution(2560, 1440).expect("already matched"));
    assert!(c.match_on_device("DISPLAY2", 1920, 1080).is_err());
    assert!(c.api.events.borrow().is_empty());
}

type Trace = Rc<RefCell<Vec<&'static str>>>;
struct Mock {
    current: DisplayMode,
    events: Trace,
    fail: &'static str,
}
impl Mock {
    fn record(&self, s: &'static str) -> Result<()> {
        self.events.borrow_mut().push(s);
        if self.fail == s {
            bail!(s);
        }
        Ok(())
    }
}
impl DisplayModeApi for Mock {
    fn current_mode(&mut self) -> Result<DisplayMode> {
        Ok(self.current)
    }
    fn enumerate_modes(&mut self) -> Result<Vec<DisplayMode>> {
        Ok(vec![ORIGINAL, TARGET, OTHER])
    }
    fn test_mode(&self, _: DisplayMode) -> Result<()> {
        self.record("test")
    }
    fn apply_mode(&mut self, m: DisplayMode) -> Result<()> {
        self.record("apply")?;
        self.current = m;
        Ok(())
    }
}
impl Watchdog for Mock {
    fn arm(&mut self, _: &str, original: DisplayMode, _: DisplayMode) -> Result<()> {
        assert_eq!(original, ORIGINAL);
        self.record("arm")
    }
    fn update(&mut self, _: DisplayMode, pending: bool) -> Result<()> {
        self.record(if pending { "pending" } else { "update" })
    }
    fn disarm(&mut self) -> Result<()> {
        self.record("disarm")
    }
}
fn controller(fail: &'static str) -> ResolutionMatchController<Mock, Mock> {
    let events = Trace::default();
    let mock = || Mock {
        current: ORIGINAL,
        events: events.clone(),
        fail,
    };
    ResolutionMatchController::new("DISPLAY1".into(), mock(), mock())
}

#[test]
fn preflight_arm_and_apply_fail_closed() {
    for (fail, expected) in [
        ("test", vec!["test"]),
        ("arm", vec!["test", "arm"]),
        ("apply", vec!["test", "arm", "apply", "disarm"]),
    ] {
        let mut c = controller(fail);
        assert!(c.match_resolution(1920, 1080).is_err());
        assert_eq!(*c.api.events.borrow(), expected);
        assert_eq!(c.api.current, ORIGINAL);
        assert!(!c.is_active());
    }
}

#[test]
fn repeated_override_keeps_first_snapshot() -> Result<()> {
    let mut c = controller("");
    assert!(c.match_resolution(1920, 1080)?);
    assert!(c.match_resolution(1600, 900)?);
    assert_eq!(c.api.current, OTHER);
    assert!(c.restore_resolution()?);
    assert!(!c.restore_resolution()?);
    assert_eq!(c.api.current, ORIGINAL);
    assert_eq!(
        *c.api.events.borrow(),
        ["test", "arm", "apply", "test", "pending", "apply", "update", "test", "apply", "disarm"]
    );
    Ok(())
}

#[test]
fn restore_guards_manual_change_and_cleanup() -> Result<()> {
    for (current, action) in [
        (ORIGINAL, RestoreAction::AlreadyOriginal),
        (TARGET, RestoreAction::RestoreToOriginal),
        (OTHER, RestoreAction::SkipUserModified),
    ] {
        assert_eq!(restore_decision(current, ORIGINAL, TARGET), action);
        let mut c = controller("");
        c.match_resolution(1920, 1080)?;
        c.api.current = current;
        assert_eq!(c.restore_resolution()?, current == TARGET);
        assert_eq!(
            c.api.current,
            if current == OTHER { OTHER } else { ORIGINAL }
        );
        assert_eq!(c.api.events.borrow().last(), Some(&"disarm"));
    }
    let mut c = controller("");
    c.match_resolution(1920, 1080)?;
    c.api.fail = "apply";
    c.watchdog.fail = "disarm";
    assert_eq!(c.restore_resolution().unwrap_err().to_string(), "apply");
    assert!(c.is_active());
    assert!(!c.api.events.borrow().contains(&"disarm"));
    c.api.fail = "";
    c.watchdog.fail = "";
    assert!(c.restore_resolution()?);
    assert!(!c.is_active());
    assert_eq!(c.api.events.borrow().last(), Some(&"disarm"));
    Ok(())
}

#[test]
fn temporary_flags_never_update_registry() {
    assert_eq!(TEMPORARY_FLAGS, 0);
    assert_eq!(TEMPORARY_FLAGS & 1, 0);
}

#[test]
fn second_apply_failure_preserves_previous_guard() -> Result<()> {
    let mut c = controller("");
    c.match_resolution(1920, 1080)?;
    c.api.fail = "apply";
    assert!(c.match_resolution(1600, 900).is_err());
    assert_eq!(c.api.current, TARGET);
    assert!(c.is_active());
    assert_eq!(c.api.events.borrow().last(), Some(&"update"));
    c.api.fail = "";
    assert!(c.restore_resolution()?);
    assert_eq!(c.api.current, ORIGINAL);
    Ok(())
}
