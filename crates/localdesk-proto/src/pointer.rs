use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{DatagramSeqGuard, InputEvent, MouseButton, ProtoError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PointerAction {
    Button { button: MouseButton, pressed: bool },
    Wheel { dx: i32, dy: i32 },
}

impl From<PointerAction> for InputEvent {
    fn from(action: PointerAction) -> Self {
        match action {
            PointerAction::Button { button, pressed } => Self::MouseButton { button, pressed },
            PointerAction::Wheel { dx, dy } => Self::MouseWheel { dx, dy },
        }
    }
}

/// A reliable command starts a new epoch. An absent target means act at the
/// current position, for example when releasing a button outside the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum PointerCommand {
    Move {
        x: f32,
        y: f32,
    },
    Action {
        position: Option<(f32, f32)>,
        action: PointerAction,
    },
    ReleaseAll,
}

impl PointerCommand {
    pub fn from_input(event: &InputEvent) -> Option<Self> {
        let action = match *event {
            InputEvent::MouseButton { button, pressed } => {
                PointerAction::Button { button, pressed }
            }
            InputEvent::MouseWheel { dx, dy } => PointerAction::Wheel { dx, dy },
            InputEvent::MouseMoveAbs { x, y } => return Some(Self::Move { x, y }),
            InputEvent::ReleaseAll => return Some(Self::ReleaseAll),
            InputEvent::Key { .. } => return None,
        };
        Some(Self::Action {
            position: None,
            action,
        })
    }

    pub fn into_events(self) -> (Option<(f32, f32)>, InputEvent) {
        match self {
            Self::Move { x, y } => (None, InputEvent::MouseMoveAbs { x, y }),
            Self::Action { position, action } => (position, action.into()),
            Self::ReleaseAll => (None, InputEvent::ReleaseAll),
        }
    }
}

/// A movement and any retransmission share the same (epoch, seq).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PointerMove {
    pub epoch: u32,
    pub seq: u32,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, PartialEq)]
pub struct BoundaryMoves {
    pub before: Option<PointerMove>,
    pub after: Option<PointerMove>,
}

/// Per connection. Reliable commands advance exactly once, while datagrams
/// may arrive on either side of the command that started their epoch.
#[derive(Debug, Default)]
pub struct PointerOrder {
    epoch: u32,
    received: DatagramSeqGuard,
    early: BTreeMap<u32, PointerMove>,
}

impl PointerOrder {
    // Never let an untrusted datagram allocate an unbounded reorder queue.
    const MAX_AHEAD: u32 = 64;

    pub fn motion(&mut self, movement: PointerMove) -> Option<PointerMove> {
        if !movement.x.is_finite() || !movement.y.is_finite() {
            return None;
        }
        match movement.epoch.wrapping_sub(self.epoch) {
            0 => self.received.accept(movement.seq).then_some(movement),
            1..=Self::MAX_AHEAD => {
                self.early
                    .entry(movement.epoch)
                    .and_modify(|last| {
                        if DatagramSeqGuard::newer(movement.seq, last.seq) {
                            *last = movement;
                        }
                    })
                    .or_insert(movement);
                None
            }
            _ => None,
        }
    }

    /// A reliable action can overtake the final move of a drag as well as
    /// arrive behind the first move of the next drag. Deliver each at most once.
    pub fn advance(
        &mut self,
        epoch: u32,
        previous: Option<PointerMove>,
    ) -> Result<BoundaryMoves, ProtoError> {
        let expected = self.epoch.wrapping_add(1);
        if epoch != expected {
            return Err(ProtoError::PointerEpoch {
                expected,
                actual: epoch,
            });
        }
        let before = previous
            .filter(|m| m.epoch == self.epoch)
            .and_then(|m| self.motion(m));
        self.epoch = epoch;
        self.received = DatagramSeqGuard::default();
        let after = self.early.remove(&epoch).and_then(|m| self.motion(m));
        Ok(BoundaryMoves { before, after })
    }

    pub fn discard_pending(&mut self) {
        self.early.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mv(epoch: u32, seq: u32) -> PointerMove {
        PointerMove {
            epoch,
            seq,
            x: 0.25,
            y: 0.75,
        }
    }

    #[test]
    fn first_delivery_of_old_motion_cannot_start_a_drag() {
        let mut input = PointerOrder::default();
        assert_eq!(input.advance(1, None).unwrap().after, None);
        assert_eq!(input.motion(mv(0, 99)), None);
        assert_eq!(input.motion(mv(1, 0)), Some(mv(1, 0)));
        assert_eq!(input.motion(mv(1, 0)), None);
        assert_eq!(input.motion(mv(1, 3)), Some(mv(1, 3)));
        assert_eq!(input.motion(mv(1, 2)), None);
    }

    #[test]
    fn final_move_and_early_motion_stay_on_opposite_sides_of_an_action() {
        for delivered in [true, false] {
            let mut order = PointerOrder::default();
            let last = mv(0, 3);
            if delivered {
                assert_eq!(order.motion(last), Some(last));
            }
            assert_eq!(order.motion(mv(1, 2)), None);
            assert_eq!(
                order.advance(1, Some(last)).unwrap(),
                BoundaryMoves {
                    before: (!delivered).then_some(last),
                    after: Some(mv(1, 2)),
                }
            );
            assert_eq!(order.motion(last), None);
            assert_eq!(order.advance(2, Some(mv(1, 1))).unwrap().before, None);
            assert_eq!(order.advance(3, Some(mv(4, 0))).unwrap().before, None);
            assert_eq!(order.advance(4, None).unwrap().after, None);
        }
    }

    #[test]
    fn early_motion_is_coalesced_separately_for_each_action() {
        let mut input = PointerOrder::default();
        for m in [mv(2, 0), mv(1, 1), mv(1, 4), mv(1, 4), mv(1, 2)] {
            assert_eq!(input.motion(m), None);
        }
        assert_eq!(input.motion(mv(0, 3)), Some(mv(0, 3)));
        assert!(input.advance(2, None).is_err());
        assert_eq!(input.advance(1, None).unwrap().after, Some(mv(1, 4)));
        assert!(input.advance(1, None).is_err());
        assert_eq!(input.motion(mv(1, 4)), None);
        assert_eq!(input.advance(2, None).unwrap().after, Some(mv(2, 0)));
        assert_eq!(input.motion(mv(1, 8)), None);
    }

    #[test]
    fn epochs_and_motion_sequences_wrap_independently() {
        let mut input = PointerOrder {
            epoch: u32::MAX,
            ..Default::default()
        };
        assert_eq!(input.motion(mv(0, u32::MAX)), None);
        assert_eq!(input.motion(mv(0, 0)), None);
        assert_eq!(input.advance(0, None).unwrap().after, Some(mv(0, 0)));
        assert_eq!(input.motion(mv(u32::MAX, 5)), None);
        assert_eq!(input.motion(mv(0, u32::MAX)), None);
        assert_eq!(input.motion(mv(0, 1)), Some(mv(0, 1)));
    }

    #[test]
    fn early_queue_is_bounded_and_invalid_motion_cannot_poison_it() {
        let mut input = PointerOrder::default();
        for epoch in 1..=1024 {
            assert_eq!(input.motion(mv(epoch, 0)), None);
        }
        assert_eq!(input.early.len(), PointerOrder::MAX_AHEAD as usize);
        input.discard_pending();
        assert_eq!(
            input.motion(PointerMove {
                x: f32::NAN,
                ..mv(1, 3)
            }),
            None
        );
        assert_eq!(input.advance(1, None).unwrap().after, None);
        assert_eq!(input.motion(mv(1, 1)), Some(mv(1, 1)));
    }
}
