use localdesk_proto::MouseButton;
pub(crate) use localdesk_session::input::*;
use sdl2::mouse::MouseButton as SdlMouseButton;

pub(super) fn sdl_mouse_button(btn: SdlMouseButton) -> Option<MouseButton> {
    match btn {
        SdlMouseButton::Left => Some(MouseButton::Left),
        SdlMouseButton::Right => Some(MouseButton::Right),
        SdlMouseButton::Middle => Some(MouseButton::Middle),
        SdlMouseButton::X1 => Some(MouseButton::X1),
        SdlMouseButton::X2 => Some(MouseButton::X2),
        SdlMouseButton::Unknown => None,
    }
}

#[cfg(test)]
#[test]
fn letterbox_viewport_centers_and_rejects_black_bars() {
    let vp = crate::viewport::compute_viewport_rect(1000, 1000, 1920, 1080);
    assert_eq!(vp, (0, 218, 1000, 563));

    assert_eq!(window_pos_to_normalized(500, 100, vp), None);
    assert_eq!(window_pos_to_normalized(500, 900, vp), None);

    let tl = window_pos_to_normalized(0, 218, vp).unwrap();
    assert!((tl.0 - 0.0).abs() < 1e-4);
    assert!((tl.1 - 0.0).abs() < 1e-4);

    let mid = window_pos_to_normalized(500, 218 + 281, vp).unwrap();
    assert!((mid.0 - 0.5).abs() < 0.01);
    assert!((mid.1 - 0.5).abs() < 0.01);
}
