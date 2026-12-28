use super::*;
use localdesk_proto::{MouseButton, PointerAction, keymap::web_code_to_hid};

pub(super) async fn read(mut reader: Reader, output: &Output, current: &Current) -> Frame {
    loop {
        match reader.next().await {
            Err(_) => return ws::close(1002, "protocol error"),
            Ok(close @ Frame::Close(_)) => return close,
            Ok(Frame::Ping(data)) => {
                if output.ctrl_tx.send(Frame::Pong(data)).await.is_err() {
                    return ws::close(1001, "writer stopped");
                }
            }
            Ok(Frame::Pong(_)) => (),
            Ok(Frame::Text(data)) if dispatch(&data, output, current).is_ok() => (),
            _ => output.emit(json!({"type":"error","message":"Invalid or unavailable input"})),
        }
    }
}

fn coordinate(n: f64) -> Result<f32> {
    if !n.is_finite() { bail!("invalid coordinate") }
    Ok(n.clamp(0.,1.) as f32)
}

fn position(msg: &Value) -> Result<Option<(f32,f32)>> {
    if msg.get("x").is_none() && msg.get("y").is_none() { return Ok(None) }
    let x = coordinate(msg["x"].as_f64().context("x")?)?;
    let y = coordinate(msg["y"].as_f64().context("y")?)?;
    Ok(Some((x,y)))
}

fn dispatch(data: &[u8], output: &Output, current: &Current) -> Result<()> {
    let msg: Value = serde_json::from_slice(data)?;
    let kind = msg["type"].as_str().context("type")?;
    if kind == "ping" {
        output.emit(json!({"type":"pong","client_ms":msg["client_ms"],"gateway_us":unix_now_us()}));
        return Ok(());
    }
    let handle = lock_unpoison(current).as_ref().context("disconnected")?.0.clone();
    let pressed = || msg["pressed"].as_bool().context("pressed");
    match kind {
        "key" => {
            let code = msg["code"].as_str().and_then(web_code_to_hid).context("unknown key")?;
            handle.send_key(code, pressed()?);
        }
        "mouse_move" => {
            let (x,y) = position(&msg)?.context("missing position")?;
            handle.send_mouse_move(x,y);
        }
        "mouse_button" => {
            let button = match msg["button"].as_str() {
                Some("left") => MouseButton::Left,
                Some("right") => MouseButton::Right,
                Some("middle") => MouseButton::Middle,
                Some("x1") => MouseButton::X1,
                Some("x2") => MouseButton::X2,
                _ => bail!("invalid button"),
            };
            handle.send_pointer_action(PointerAction::Button { button, pressed: pressed()? },position(&msg)?);
        }
        "mouse_wheel" => {
            let dx = i32::try_from(msg["dx"].as_i64().context("dx")?)?;
            let dy = i32::try_from(msg["dy"].as_i64().context("dy")?)?;
            handle.send_pointer_action(PointerAction::Wheel {dx,dy},position(&msg)?);
        }
        "release_all" => { handle.release_all_inputs(); }
        "request_keyframe" => {
            output.video_tx.invalidate();
            handle.request_keyframe();
        }
        "request_recovery" => {
            // JS BigInt must not pass through a lossy JSON number. A stale
            // report must not invalidate a newer IDR already in the queue.
            let seq = match &msg["after_seq"] {
                Value::Null => None,
                Value::String(seq) => Some(seq.parse::<u64>()?),
                _ => bail!("expected decimal after_seq"),
            };
            if seq.is_none() {
                output.video_tx.invalidate();
            }
            handle.request_recovery(seq);
        }
        "set_streaming" => { handle.set_streaming_paused(msg["paused"].as_bool().context("paused")?); }
        "switch_monitor" => { handle.switch_monitor(u32::try_from(msg["index"].as_u64().context("index")?)?); }
        "clipboard_text" => {
            let text = msg["text"].as_str().context("text")?;
            if text.len() > MAX_CLIPBOARD_TEXT_BYTES { bail!("text too large") }
            handle.send_clipboard_text(text.to_owned());
        }
        "clipboard_png" => {
            let png = STANDARD.decode(msg["png_b64"].as_str().context("png")?)?;
            if !is_valid_png_header(&png) || png.len()>localdesk_proto::MAX_CLIPBOARD_IMAGE_BYTES {
                bail!("invalid PNG")
            }
            handle.send_clipboard_png(png);
        }
        _ => bail!("unknown event"),
    }
    Ok(())
}

#[test]
fn n8_coordinates() -> Result<()> {
    assert!(coordinate(f64::NAN).is_err());
    assert!(coordinate(f64::INFINITY).is_err());
    assert!(position(&json!({"x":1})).is_err());
    assert_eq!(position(&json!({"x":-1,"y":2}))?, Some((0.,1.)));
    Ok(())
}
