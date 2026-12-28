use super::*;
use localdesk_session::{SessionEvent,SessionEventSink,SessionPhaseSnapshot};

#[derive(Default)]
struct Changes {
    last_shape_version:u64,
    last_pos_version:u64,
    blocked:Option<String>,
    locked:bool,
    can_unlock:bool,
}

pub(super) struct Events {
    state:Arc<SessionState>,
    output:Arc<Output>,
    changes:Mutex<Changes>,
}

impl Events {
    pub fn new(state:Arc<SessionState>, output:Arc<Output>) -> Self {
        Self {state,output,changes:Mutex::default()}
    }

    fn status(&self, update:Option<(bool,bool)>) {
        let SessionPhaseSnapshot::Connected { input_block_reason, .. } = self.state.session_snapshot()
            else {return};
        let mut c = lock_unpoison(&self.changes);
        if let Some((locked,can_unlock)) = update {
            c.locked = locked;
            c.can_unlock = can_unlock;
        } else if input_block_reason==c.blocked {return}
        c.blocked = input_block_reason;
        self.output.emit(Slot::Status,json!({"type":"host_status","locked":c.locked,
            "can_unlock":c.can_unlock,"input_block_reason":c.blocked}));
    }

    fn cursor(&self) {
        let mut c = lock_unpoison(&self.changes);
        let (cursor,pos_version) = {
            let mut state = lock_unpoison(&self.state.remote_cursor);
            let (snapshot,dirty) = state.snapshot_and_clear_dirty();
            if !dirty {return}
            (snapshot,state.pos_version)
        };
        if c.last_shape_version!=cursor.shape_version {
            c.last_shape_version = cursor.shape_version;
            if let Some(shape) = cursor.shape {
                self.output.emit(Slot::Shape,json!({"type":"cursor_shape","shape_hash":shape.shape_hash.to_string(),
                    "width":shape.width,"height":shape.height,"hotspot_x":shape.hotspot_x,
                    "hotspot_y":shape.hotspot_y,"rgba_b64":STANDARD.encode(&shape.rgba),
                    "visible":cursor.visible}));
            }
        }
        if c.last_pos_version!=pos_version {
            c.last_pos_version = pos_version;
            if let Some((x,y)) = cursor.pos {
                self.output.emit(Slot::Position,json!({"type":"cursor_pos","x":x,"y":y,"visible":cursor.visible}));
            }
        }
    }
}

impl SessionEventSink for Events {
    fn on_event(&self,event:SessionEvent) {
        match event {
            SessionEvent::Ended(_) => (), // Only the supervisor decides whether to retry.
            SessionEvent::Pong(stamp) => {
                let mut waiting = lock_unpoison(&self.output.barrier);
                if waiting.as_ref().is_some_and(|(id,_)| *id==stamp) {
                    if let Some((_,tx)) = waiting.take() { let _ = tx.send(()); }
                }
            }
            SessionEvent::HostStatus{locked,can_unlock} => self.status(Some((locked,can_unlock))),
            SessionEvent::Monitors{monitors,active_index} => self.output.emit(Slot::Monitors,
                json!({"type":"monitors","monitors":monitors,"active_index":active_index})),
            SessionEvent::ClipboardText => {
                let text = lock_unpoison(&self.state.clipboard.incoming_clip).take();
                if let Some(text) = text.filter(|s| s.len()<=MAX_CLIPBOARD_TEXT_BYTES) {
                    self.output.emit(Slot::Text,json!({"type":"clipboard_text","text":text}));
                }
            }
            SessionEvent::Wake => {
                self.status(None);
                self.cursor();
                let png = lock_unpoison(&self.state.clipboard.incoming_clip_png).take();
                if let Some(png) = png.filter(|data| is_valid_png_header(data)) {
                    self.output.emit(Slot::Image,json!({"type":"clipboard_png","png_b64":STANDARD.encode(png)}));
                }
            }
        }
    }
}
