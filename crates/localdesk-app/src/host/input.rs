use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use localdesk_core::{InputBlockStatus, InputInjector};
use localdesk_proto::{
    ControlMsg, InputEvent, InputStateTracker, PointerCommand, PointerMove, PointerOrder,
};
use tracing::{debug, warn};

enum PointerMode {
    Reliable,
    Ordered(PointerOrder),
}

struct InputSession {
    id: u64,
    pointer: PointerMode,
}

pub(super) struct InputGuard {
    session: Option<InputSession>,
    device: Device,
}

struct Device {
    injector: Option<Box<dyn InputInjector>>,
    tracker: InputStateTracker,
    position_failed: bool,
    last_warning: Option<Instant>,
}

impl InputGuard {
    pub(super) fn new(injector: Option<Box<dyn InputInjector>>) -> Self {
        Self {
            device: Device {
                injector,
                tracker: InputStateTracker::new(),
                position_failed: false,
                last_warning: None,
            },
            session: None,
        }
    }

    pub(super) fn begin_session(&mut self, id: u64, ordered: bool) {
        if self.session.is_some() || self.device.tracker.active_count() != 0 {
            self.release_all();
        }
        let pointer = if ordered {
            PointerMode::Ordered(PointerOrder::default())
        } else {
            PointerMode::Reliable
        };
        self.session = Some(InputSession { id, pointer });
    }

    pub(super) fn end_session(&mut self, id: u64) {
        if self.session.as_ref().is_some_and(|s| s.id == id) {
            self.session = None;
            self.release_all();
        }
    }

    pub(super) fn handle_datagram_move(&mut self, id: u64, movement: PointerMove) {
        let Some(session) = self.session.as_mut().filter(|s| s.id == id) else {
            return;
        };
        if let PointerMode::Ordered(order) = &mut session.pointer {
            if let Some(m) = order.motion(movement) {
                self.device.position_pointer(m.x, m.y);
            }
        }
    }

    pub(super) fn handle_input(&mut self, id: u64, msg: &ControlMsg) -> Result<()> {
        let Some(session) = self.session.as_mut().filter(|s| s.id == id) else {
            return Ok(());
        };
        match (&mut session.pointer, msg) {
            (
                PointerMode::Ordered(order),
                ControlMsg::Pointer {
                    epoch,
                    command,
                    previous,
                },
            ) => {
                let (position, event) = command.into_events();
                let previous = previous.filter(|m| match command {
                    PointerCommand::Action { position: None, .. } => true,
                    PointerCommand::Action {
                        position: Some(target),
                        ..
                    } => self.device.tracker.has_pressed_buttons() && (m.x, m.y) != *target,
                    PointerCommand::Move { .. } | PointerCommand::ReleaseAll => false,
                });
                let moves = order.advance(*epoch, previous)?;
                if let Some(m) = moves.before {
                    self.device.position_pointer(m.x, m.y);
                }
                if let Some((x, y)) = position {
                    self.device.position_pointer(x, y);
                }
                self.device.apply_event(&event);
                if let Some(m) = moves.after {
                    self.device.position_pointer(m.x, m.y);
                }
            }
            (PointerMode::Ordered(_), ControlMsg::Input(event @ InputEvent::Key { .. })) => {
                self.device.inject(event);
            }
            (PointerMode::Reliable, ControlMsg::Input(event)) => self.device.apply_event(event),
            _ => bail!("pointer command does not match negotiated protocol"),
        }
        Ok(())
    }

    pub(super) fn release_all(&mut self) {
        if let Some(session) = &mut self.session {
            if let PointerMode::Ordered(order) = &mut session.pointer {
                order.discard_pending();
            }
        }
        self.device.release_held();
    }

    pub(super) fn poll_input_block_status(&mut self) -> InputBlockStatus {
        self.device
            .injector
            .as_mut()
            .map(|inj| inj.poll_input_block_status())
            .unwrap_or_default()
    }
}

impl Device {
    fn position_pointer(&mut self, x: f32, y: f32) {
        self.position_failed = !(x.is_finite()
            && y.is_finite()
            && self.inject(&InputEvent::MouseMoveAbs {
                x: x.clamp(0.0, 1.0),
                y: y.clamp(0.0, 1.0),
            }));
    }

    fn apply_event(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::ReleaseAll => self.release_held(),
            InputEvent::MouseMoveAbs { x, y } => {
                self.position_pointer(x, y);
            }
            InputEvent::MouseButton { pressed: true, .. } | InputEvent::MouseWheel { .. }
                if self.position_failed => {}
            _ => {
                self.inject(event);
            }
        }
    }

    fn inject(&mut self, event: &InputEvent) -> bool {
        let Some(inj) = self.injector.as_mut() else {
            return false;
        };
        if let Err(err) = inj.inject(event) {
            self.report_failure(err);
            return false;
        }
        self.tracker.apply(event);
        true
    }

    fn report_failure(&mut self, err: anyhow::Error) {
        let now = Instant::now();
        if self
            .last_warning
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(2))
        {
            self.last_warning = Some(now);
            warn!(error = %err, "input injection failed");
        }
    }

    fn release_held(&mut self) {
        for event in self.tracker.pending_releases() {
            self.inject(&event);
        }
        // A bulk retry cannot tell us which individual releases succeeded.
        if self.tracker.active_count() != 0 {
            return;
        }
        if let Some(inj) = self.injector.as_mut() {
            if let Err(err) = inj.release_all() {
                self.report_failure(err.context("release held inputs"));
            }
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.tracker.active_count() > 0 {
            debug!(
                held = self.tracker.active_count(),
                "releasing held inputs on disconnect"
            );
            self.release_held();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{MouseButton, PointerAction};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct PointerRecorder {
        events: Arc<Mutex<Vec<InputEvent>>>,
        reject_moves: Arc<AtomicBool>,
        reject_left: Arc<AtomicBool>,
    }

    impl PointerRecorder {
        fn take_events(&self) -> Vec<InputEvent> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
    }

    impl InputInjector for PointerRecorder {
        fn inject(&mut self, event: &InputEvent) -> Result<()> {
            if matches!(event, InputEvent::MouseMoveAbs { .. })
                && self.reject_moves.load(Ordering::Relaxed)
            {
                bail!("simulated motion failure");
            }
            if matches!(
                event,
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    ..
                }
            ) && self.reject_left.load(Ordering::Relaxed)
            {
                bail!("simulated button failure");
            }
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }

        fn release_all(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn action(epoch: u32, position: Option<(f32, f32)>, action: PointerAction) -> ControlMsg {
        ControlMsg::Pointer {
            epoch,
            command: PointerCommand::Action { position, action },
            previous: None,
        }
    }

    fn button(pressed: bool) -> PointerAction {
        PointerAction::Button {
            button: MouseButton::Left,
            pressed,
        }
    }

    fn movement(epoch: u32, seq: u32) -> PointerMove {
        PointerMove {
            epoch,
            seq,
            x: 0.25,
            y: 0.5,
        }
    }

    fn setup(ordered: bool) -> (InputGuard, PointerRecorder) {
        let recorder = PointerRecorder::default();
        let mut guard = InputGuard::new(Some(Box::new(recorder.clone())));
        guard.begin_session(1, ordered);
        (guard, recorder)
    }

    #[test]
    fn old_motion_cannot_start_a_drag_or_retarget_an_unpositioned_release() {
        let (mut guard, recorder) = setup(true);
        guard.handle_datagram_move(1, movement(1, 0));
        guard
            .handle_input(1, &action(1, Some((0.75, 0.5)), button(true)))
            .unwrap();
        guard.handle_datagram_move(1, movement(0, 6));
        guard.handle_datagram_move(1, movement(1, 0));
        guard
            .handle_input(1, &action(2, None, button(false)))
            .unwrap();
        guard.handle_datagram_move(1, movement(1, 9));
        assert_eq!(
            recorder.take_events(),
            [
                InputEvent::MouseMoveAbs { x: 0.75, y: 0.5 },
                button(true).into(),
                InputEvent::MouseMoveAbs { x: 0.25, y: 0.5 },
                button(false).into(),
            ]
        );
    }

    fn after_motion(
        previous: PointerMove,
        position: Option<(f32, f32)>,
        action: PointerAction,
    ) -> ControlMsg {
        ControlMsg::Pointer {
            epoch: previous.epoch.wrapping_add(1),
            command: PointerCommand::Action { position, action },
            previous: Some(previous),
        }
    }

    #[test]
    fn drag_boundaries_hold_for_every_interleaving_of_three_moves_and_two_actions() {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            for down in 0..=order.len() {
                for up in down..=order.len() {
                    check_drag(order, down, up, Some((0.5, 0.5)));
                    check_drag(order, down, up, None);
                }
            }
        }
    }

    fn check_drag(order: [usize; 3], down: usize, up: usize, release: Option<(f32, f32)>) {
        let motion = [0, 1, 2].map(|epoch| PointerMove {
            x: 0.125 + epoch as f32 * 0.25,
            ..movement(epoch, 0)
        });
        let press = after_motion(motion[0], Some((0.25, 0.5)), button(true));
        let lift = after_motion(motion[1], release, button(false));
        let (mut guard, recorder) = setup(true);
        for slot in 0..=order.len() {
            if slot == down {
                guard.handle_input(1, &press).unwrap();
            }
            if slot == up {
                guard.handle_input(1, &lift).unwrap();
            }
            if let Some(&epoch) = order.get(slot) {
                guard.handle_datagram_move(1, motion[epoch]);
                guard.handle_datagram_move(1, motion[epoch]);
            }
        }
        let pos = |x| InputEvent::MouseMoveAbs { x, y: 0.5 };
        let mut expected = Vec::new();
        if order[..down].contains(&0) {
            expected.push(pos(0.125));
        }
        expected.extend([pos(0.25), button(true).into(), pos(0.375)]);
        if let Some((x, y)) = release {
            expected.push(InputEvent::MouseMoveAbs { x, y });
        }
        expected.extend([button(false).into(), pos(0.625)]);
        assert_eq!(
            recorder.take_events(),
            expected,
            "{order:?} down={down} up={up} release={release:?}"
        );
    }

    #[test]
    fn a_missing_drag_sample_at_the_action_target_only_positions_once() {
        let (mut guard, recorder) = setup(true);
        guard
            .handle_input(1, &action(1, None, button(true)))
            .unwrap();
        let last = movement(1, 7);
        let release = after_motion(last, Some((last.x, last.y)), button(false));
        guard.handle_input(1, &release).unwrap();
        guard.handle_datagram_move(1, last);
        assert_eq!(
            recorder.take_events(),
            [
                button(true).into(),
                InputEvent::MouseMoveAbs {
                    x: last.x,
                    y: last.y
                },
                button(false).into(),
            ]
        );
    }

    #[test]
    fn a_missing_move_is_recovered_once_for_an_unpositioned_action() {
        let wheel = PointerAction::Wheel { dx: 0, dy: 1 };
        for delivered in [false, true] {
            let (mut guard, recorder) = setup(true);
            let last = movement(0, 3);
            if delivered {
                guard.handle_datagram_move(1, last);
            }
            guard
                .handle_input(1, &after_motion(last, None, wheel))
                .unwrap();
            guard.handle_datagram_move(1, last);
            assert_eq!(
                recorder.take_events(),
                [InputEvent::MouseMoveAbs { x: 0.25, y: 0.5 }, wheel.into(),]
            );

            recorder.reject_moves.store(true, Ordering::Relaxed);
            let missed = movement(1, 0);
            if delivered {
                guard.handle_datagram_move(1, missed);
            }
            guard
                .handle_input(1, &after_motion(missed, None, wheel))
                .unwrap();
            assert!(recorder.take_events().is_empty());
            guard
                .handle_input(1, &after_motion(movement(2, 0), None, button(false)))
                .unwrap();
            assert_eq!(recorder.take_events(), [button(false).into()]);
        }
    }

    #[test]
    fn standalone_position_does_not_override_later_motion_for_a_bare_wheel() {
        let (mut guard, recorder) = setup(true);
        let command = PointerCommand::Move { x: 0.75, y: 0.5 };
        guard
            .handle_input(
                1,
                &ControlMsg::Pointer {
                    epoch: 1,
                    command,
                    previous: None,
                },
            )
            .unwrap();
        guard.handle_datagram_move(1, movement(1, 0));
        let wheel = PointerAction::Wheel { dx: 0, dy: 1 };
        guard.handle_input(1, &action(2, None, wheel)).unwrap();
        guard
            .handle_input(1, &action(3, Some((0.75, 0.5)), wheel))
            .unwrap();
        assert_eq!(
            recorder.take_events(),
            [
                InputEvent::MouseMoveAbs { x: 0.75, y: 0.5 },
                InputEvent::MouseMoveAbs { x: 0.25, y: 0.5 },
                wheel.into(),
                InputEvent::MouseMoveAbs { x: 0.75, y: 0.5 },
                wheel.into(),
            ]
        );
    }

    #[test]
    fn pointer_target_failure_blocks_press_and_wheel_but_never_release() {
        for ordered in [false, true] {
            let (mut guard, recorder) = setup(ordered);
            let mut send = |epoch, position, act: PointerAction| {
                if ordered {
                    guard
                        .handle_input(1, &action(epoch, Some(position), act))
                        .unwrap();
                } else {
                    let (x, y) = position;
                    guard
                        .handle_input(1, &ControlMsg::Input(InputEvent::MouseMoveAbs { x, y }))
                        .unwrap();
                    guard
                        .handle_input(1, &ControlMsg::Input(act.into()))
                        .unwrap();
                }
            };
            let target = (0.75, 0.5);
            let wheel = PointerAction::Wheel { dx: 0, dy: 1 };
            send(1, target, button(true));
            recorder.take_events();
            recorder.reject_moves.store(true, Ordering::Relaxed);
            send(2, target, button(false));
            send(3, target, button(true));
            send(4, target, wheel);
            recorder.reject_moves.store(false, Ordering::Relaxed);
            send(5, (f32::NAN, 0.5), wheel);
            assert_eq!(recorder.take_events(), [button(false).into()]);
            assert_eq!(guard.device.tracker.active_count(), 0);
        }
    }

    #[test]
    fn rejected_press_does_not_start_a_drag_or_schedule_a_release() {
        let (mut guard, recorder) = setup(true);
        recorder.reject_left.store(true, Ordering::Relaxed);
        guard
            .handle_input(1, &action(1, None, button(true)))
            .unwrap();
        recorder.reject_left.store(false, Ordering::Relaxed);
        guard.end_session(1);
        assert!(recorder.take_events().is_empty());
    }

    #[test]
    fn a_refused_release_survives_cleanup_without_repeating_successful_releases() {
        let (mut guard, recorder) = setup(false);
        let right = |pressed| InputEvent::MouseButton {
            button: MouseButton::Right,
            pressed,
        };
        for event in [button(true).into(), right(true)] {
            guard.handle_input(1, &ControlMsg::Input(event)).unwrap();
        }
        recorder.take_events();
        recorder.reject_left.store(true, Ordering::Relaxed);
        guard
            .handle_input(1, &ControlMsg::Input(button(false).into()))
            .unwrap();
        guard.end_session(1);
        assert_eq!(recorder.take_events(), [right(false)]);
        assert_eq!(guard.device.tracker.active_count(), 1);
        recorder.reject_left.store(false, Ordering::Relaxed);
        guard.begin_session(2, false);
        guard.end_session(2);
        assert_eq!(recorder.take_events(), [InputEvent::from(button(false))]);
        assert_eq!(guard.device.tracker.active_count(), 0);
    }

    #[test]
    fn rejected_position_blocks_actions_until_the_pointer_is_positioned_again() {
        let (mut guard, recorder) = setup(false);
        let key = InputEvent::Key {
            scancode: 4,
            pressed: true,
        };
        let wheel = InputEvent::MouseWheel { dx: 0, dy: 1 };
        let pos = InputEvent::MouseMoveAbs { x: 0.3, y: 0.6 };
        recorder.reject_moves.store(true, Ordering::Relaxed);
        for event in [
            pos.clone(),
            InputEvent::ReleaseAll,
            key.clone(),
            button(true).into(),
            wheel.clone(),
            button(false).into(),
        ] {
            guard.handle_input(1, &ControlMsg::Input(event)).unwrap();
        }
        assert_eq!(recorder.take_events(), [key, button(false).into()]);
        recorder.reject_moves.store(false, Ordering::Relaxed);
        for event in [pos.clone(), wheel.clone()] {
            guard.handle_input(1, &ControlMsg::Input(event)).unwrap();
        }
        assert_eq!(recorder.take_events(), [pos, wheel]);
    }

    #[test]
    fn release_and_takeover_isolate_stale_inputs_and_cleanup() {
        let (mut guard, recorder) = setup(true);
        guard
            .handle_input(1, &action(1, None, button(true)))
            .unwrap();
        guard
            .handle_input(
                1,
                &ControlMsg::Pointer {
                    epoch: 2,
                    command: PointerCommand::ReleaseAll,
                    previous: None,
                },
            )
            .unwrap();
        guard.handle_datagram_move(1, movement(1, 2));
        guard.handle_datagram_move(1, movement(3, 0));
        guard.end_session(1);
        guard.begin_session(2, true);
        guard.handle_datagram_move(1, movement(0, 0));
        guard
            .handle_input(1, &action(1, None, button(true)))
            .unwrap();
        guard.handle_datagram_move(2, movement(0, 0));
        guard
            .handle_input(2, &action(1, None, button(true)))
            .unwrap();
        guard.end_session(1);
        assert_eq!(guard.device.tracker.active_count(), 1);
        guard.end_session(2);
        assert_eq!(
            recorder.take_events(),
            [
                button(true).into(),
                button(false).into(),
                InputEvent::MouseMoveAbs { x: 0.25, y: 0.5 },
                button(true).into(),
                button(false).into(),
            ]
        );
    }

    #[test]
    fn protocol_mismatch_and_skipped_epochs_do_not_inject() {
        let (mut guard, recorder) = setup(true);
        let legacy_press = ControlMsg::Input(button(true).into());
        assert!(guard.handle_input(1, &legacy_press).is_err());
        assert!(guard
            .handle_input(1, &action(2, None, button(true)))
            .is_err());
        guard.begin_session(2, false);
        assert!(guard
            .handle_input(2, &action(1, None, button(true)))
            .is_err());
        guard.handle_datagram_move(2, movement(0, 0));
        assert!(recorder.take_events().is_empty());
    }
}
