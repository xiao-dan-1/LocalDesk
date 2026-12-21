use super::dib::copy_staging_rows;
use super::monitor::parse_d3d11_zerocopy_env;
use super::*;

#[test]
fn staging_copy_skips_padding_and_rejects_short_rows() {
    let src = [1u8, 2, 3, 4, 99, 99, 99, 99, 5, 6, 7, 8];
    let mut dst = [0u8; 8];
    // SAFETY: both four-byte rows are present and separate from dst.
    unsafe {
        copy_staging_rows(src.as_ptr(), 8, 4, &mut dst).unwrap();
        assert_eq!(dst, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(copy_staging_rows(src.as_ptr(), 3, 4, &mut dst).is_err());
    }
}

fn landed_pixel(
    x: f32,
    y: f32,
    mon: MonitorBounds,
    screen: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (dx, dy) = monitor_norm_to_virtual_abs(x, y, mon, screen);
    let decode = |code, origin, size| {
        assert!((0..=65535).contains(&code));
        origin + ((i64::from(code) * i64::from(size)) >> 16) as i32
    };
    (
        decode(dx, screen.0, screen.2),
        decode(dy, screen.1, screen.3),
    )
}

#[test]
fn absolute_input_lands_on_the_requested_pixel() {
    let mon = MonitorBounds {
        left: 0,
        top: 0,
        width: 2560,
        height: 1440,
    };
    let at = |x, y| landed_pixel(x, y, mon, (0, 0, 2560, 1440));
    assert_eq!(at(0.0, 0.0), (0, 0));
    assert_eq!(at(1.0, 1.0), (2559, 1439));
    assert_eq!(at(0.5, 0.5), (1280, 720));
    assert_eq!(at(612.0 / 1280.0, 370.0 / 720.0), (1224, 740));
    assert_eq!(at(0.675, 0.55), (1728, 792));
    assert_eq!(at(0.001, 0.001), (3, 1));
}

#[test]
fn secondary_monitor_offset_maps_into_combined_virtual_screen() {
    // Right monitor (1920x1080) placed to the right of primary (2560x1440):
    // Virtual screen spans (0, 0, 4480, 1440).
    let mon = MonitorBounds {
        left: 2560,
        top: 0,
        width: 1920,
        height: 1080,
    };
    let vscreen = (0, 0, 4480, 1440);
    assert_eq!(landed_pixel(0.0, 0.0, mon, vscreen), (2560, 0));
    assert_eq!(landed_pixel(1.0, 1.0, mon, vscreen), (4479, 1079));
    assert_eq!(landed_pixel(-0.1, 1.1, mon, vscreen), (2560, 1079));
}

#[test]
fn absolute_input_round_trips_each_pixel_including_negative_monitor_origins() {
    for (extent, offset, span) in [
        (1, 0, 1),
        (1365, 1, 3840),
        (1920, 2560, 4480),
        (3840, 0, 7680),
        (32769, 0, 32769),
        (65535, 0, 65535),
        (65536, 0, 65536),
    ] {
        let origin = -span / 2;
        let mon = MonitorBounds {
            left: origin + offset,
            top: -offset,
            width: extent,
            height: extent,
        };
        let screen = (origin, -offset, span, span);
        for pixel in 0..extent {
            let n = pixel as f32 / extent as f32;
            assert_eq!(
                landed_pixel(n, n, mon, screen),
                (mon.left + pixel as i32, mon.top + pixel as i32),
                "pixel {pixel} of {extent}, virtual size {span}"
            );
        }
    }
}

#[test]
fn counterexamples_monitor_norm_to_virtual_abs_handles_nan_and_min_bounds() {
    let mon = MonitorBounds {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };
    let (x_nan, y_nan) = monitor_norm_to_virtual_abs(
        f32::NAN,
        f32::INFINITY,
        mon,
        (0, 0, i32::MIN, i32::MIN),
    );
    assert!((0..=65535).contains(&x_nan));
    assert!((0..=65535).contains(&y_nan));
    assert_eq!(
        landed_pixel(f32::NAN, f32::INFINITY, mon, (0, 0, 1920, 1080)),
        (0, 0)
    );
    let stale = MonitorBounds {
        left: i32::MIN,
        top: i32::MAX,
        width: 0,
        height: u32::MAX,
    };
    assert_eq!(
        landed_pixel(1.0, 1.0, stale, (-1920, -720, 3840, 1440)),
        (-1920, 719)
    );
}

#[test]
fn bug10_and_22_dxgi_initial_frame_gate_emits_once_and_never_clobbers_live_frame() {
    // Case 1: Initial WAIT_TIMEOUT or LastPresentTime==0 emits fallback once.
    let mut gate = DxgiInitialFrameGate::new(Some(vec![42u8; 16]));
    assert!(gate.is_pending());
    assert_eq!(gate.take_fallback_if_pending(), Some(vec![42u8; 16]));
    assert!(!gate.is_pending());
    assert_eq!(gate.take_fallback_if_pending(), None);

    // Case 2: Live DXGI frame arrives first -> drops fallback so stale frame never emits.
    let mut gate2 = DxgiInitialFrameGate::new(Some(vec![99u8; 16]));
    gate2.on_real_frame();
    assert!(!gate2.is_pending());
    assert_eq!(gate2.take_fallback_if_pending(), None);
}

#[test]
fn bug14_prop_win_key_grab_state_500_random_sequences_never_leaks_held_keys() {
    use std::collections::HashSet;

    let mut rng = 0x517c_c1b7_2722_0a95u64;
    let mut next_u32 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 32) as u32
    };

    let key_pool: &[(u32, Option<u32>)] = &[
        (WIN_VK_LWIN, Some(WIN_HID_LEFT_GUI)),
        (WIN_VK_RWIN, Some(WIN_HID_RIGHT_GUI)),
        (WIN_VK_RCONTROL, Some(0xE4)),
        (WIN_VK_LCONTROL, Some(0xE0)),
        (WIN_VK_LMENU, Some(0xE2)),
        (WIN_VK_TAB, Some(WIN_HID_TAB)),
        (WIN_VK_ESCAPE, Some(WIN_HID_ESCAPE)),
        (b'L' as u32, Some(0x0F)),
        (b'R' as u32, Some(0x15)),
        (b'A' as u32, Some(0x04)),
    ];

    for _seed in 0..500 {
        let mut st = WinKeyGrabState::new();
        let mut host_swallowed: HashSet<u32> = HashSet::new();

        for _step in 0..48 {
            let fg = (next_u32() % 10) != 0; // 10% chance focus leaves viewer
            let (vk, hid) = key_pool[(next_u32() as usize) % key_pool.len()];
            let pressed = (next_u32() & 1) != 0;
            let alt_down = (next_u32() & 3) == 0;
            let scan_code = if vk == WIN_VK_LCONTROL && (next_u32() % 5) == 0 {
                WIN_ALTGR_FAKE_LCTRL_SCAN
            } else {
                0
            };
            let action = st.handle_event(
                fg,
                RawWinKeyEvent {
                    vk_code: vk,
                    scan_code,
                    pressed,
                    alt_down,
                    hid,
                },
            );
            match action {
                HookKeyAction::PassThrough => {
                    assert!(!(vk == WIN_VK_LWIN && fg && pressed));
                }
                HookKeyAction::PassThroughAndRelease => {
                    assert!(!fg, "PassThroughAndRelease only on focus loss");
                    assert!(!host_swallowed.is_empty());
                    host_swallowed.clear();
                }
                HookKeyAction::SwallowAndForward { hid: h, pressed: p } => {
                    if p {
                        assert!(
                            host_swallowed.insert(h),
                            "duplicate SwallowAndForward pressed for hid={h:#x}"
                        );
                    } else {
                        assert!(
                            host_swallowed.remove(&h),
                            "unmatched SwallowAndForward release for hid={h:#x}"
                        );
                    }
                }
                HookKeyAction::SwallowSilent => {
                    assert!(fg);
                    assert!(pressed);
                }
            }
        }

        // Losing focus at the end must either cleanly release all or have nothing held.
        let end_action = st.handle_event(false, mk_ev(b'A' as u32, false, Some(0x04)));
        if host_swallowed.is_empty() {
            assert_eq!(end_action, HookKeyAction::PassThrough);
        } else {
            assert_eq!(end_action, HookKeyAction::PassThroughAndRelease);
        }
        assert!(!st.has_swallowed());
    }

    // Table overflow (>32 swallowed keys while Win is held) refuses new swallows so keys never stick.
    let mut full = WinKeyGrabState::new();
    assert_eq!(
        full.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: true
        }
    );
    for i in 0..32u32 {
        let hid = 0x04 + i;
        let vk = if i < 26 { b'A' as u32 + i } else { 0x70 + (i - 26) };
        assert_eq!(
            full.handle_event(true, mk_ev(vk, true, Some(hid))),
            HookKeyAction::SwallowAndForward { hid, pressed: true }
        );
    }
    assert_eq!(
        full.handle_event(true, mk_ev(b'Z' as u32, true, Some(0x99))),
        HookKeyAction::PassThrough
    );
}

fn mk_ev(vk_code: u32, pressed: bool, hid: Option<u32>) -> RawWinKeyEvent {
    RawWinKeyEvent {
        vk_code,
        scan_code: 0,
        alt_down: false,
        pressed,
        hid,
    }
}

#[test]
fn win_key_grab_solo_super_and_repeat_suppression() {
    let mut s = WinKeyGrabState::new();
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: true
        }
    );
    // Auto-repeat while held is swallowed silently without spamming remote.
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowSilent
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: false
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_RWIN, true, Some(WIN_HID_RIGHT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_RIGHT_GUI,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_RWIN, false, Some(WIN_HID_RIGHT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_RIGHT_GUI,
            pressed: false
        }
    );
}

#[test]
fn win_key_grab_chord_fifo_both_release_orders() {
    let mut s = WinKeyGrabState::new();
    const HID_D: u32 = 0x07;
    const VK_D: u32 = b'D' as u32;

    // Order 1: Win Down -> D Down -> D Up -> Win Up
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(VK_D, true, Some(HID_D))),
        HookKeyAction::SwallowAndForward {
            hid: HID_D,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(VK_D, false, Some(HID_D))),
        HookKeyAction::SwallowAndForward {
            hid: HID_D,
            pressed: false
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: false
        }
    );

    // Order 2: Win Down -> D Down -> Win Up -> D Up (must not leave orphan SDL KeyUp or stuck D)
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(VK_D, true, Some(HID_D))),
        HookKeyAction::SwallowAndForward {
            hid: HID_D,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: false
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(VK_D, false, Some(HID_D))),
        HookKeyAction::SwallowAndForward {
            hid: HID_D,
            pressed: false
        }
    );
}

#[test]
fn win_key_grab_win_shift_arrow_chord() {
    let mut s = WinKeyGrabState::new();
    const VK_LSHIFT: u32 = 0xA0;
    const HID_LSHIFT: u32 = 0xE1;
    const VK_RIGHT: u32 = 0x27;
    const HID_RIGHT: u32 = 0x4F;

    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(VK_LSHIFT, true, Some(HID_LSHIFT))),
        HookKeyAction::SwallowAndForward {
            hid: HID_LSHIFT,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(VK_RIGHT, true, Some(HID_RIGHT))),
        HookKeyAction::SwallowAndForward {
            hid: HID_RIGHT,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: false
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(VK_RIGHT, false, Some(HID_RIGHT))),
        HookKeyAction::SwallowAndForward {
            hid: HID_RIGHT,
            pressed: false
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(VK_LSHIFT, false, Some(HID_LSHIFT))),
        HookKeyAction::SwallowAndForward {
            hid: HID_LSHIFT,
            pressed: false
        }
    );
}

#[test]
fn win_key_grab_preserves_rctrl_escape_and_pregrab_release() {
    let mut s = WinKeyGrabState::new();
    // Releasing LWin that was pressed before grab started passes through cleanly.
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::PassThrough
    );

    // RCtrl ALWAYS passes through even while LWin is held so 2xRCtrl can escape.
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_RCONTROL, true, Some(0xE4))),
        HookKeyAction::PassThrough
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_RCONTROL, false, Some(0xE4))),
        HookKeyAction::PassThrough
    );

    // AltGr synthetic LCtrl (scanCode 0x21D) also always passes through.
    assert_eq!(
        s.handle_event(
            true,
            RawWinKeyEvent {
                vk_code: WIN_VK_LCONTROL,
                scan_code: WIN_ALTGR_FAKE_LCTRL_SCAN,
                alt_down: false,
                pressed: true,
                hid: Some(0xE0),
            }
        ),
        HookKeyAction::PassThrough
    );
}

#[test]
fn win_key_grab_shell_shortcuts_and_foreground_loss() {
    let mut s = WinKeyGrabState::new();

    // Alt+Tab swallowed & forwarded.
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LMENU, true, Some(0xE2))),
        HookKeyAction::PassThrough
    );
    assert_eq!(
        s.handle_event(
            true,
            RawWinKeyEvent {
                vk_code: WIN_VK_TAB,
                scan_code: 0x0F,
                alt_down: true,
                pressed: true,
                hid: Some(WIN_HID_TAB),
            }
        ),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_TAB,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_TAB, false, Some(WIN_HID_TAB))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_TAB,
            pressed: false
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LMENU, false, Some(0xE2))),
        HookKeyAction::PassThrough
    );

    // Ctrl+Esc swallowed & forwarded.
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LCONTROL, true, Some(0xE0))),
        HookKeyAction::PassThrough
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_ESCAPE, true, Some(WIN_HID_ESCAPE))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_ESCAPE,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_ESCAPE, false, Some(WIN_HID_ESCAPE))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_ESCAPE,
            pressed: false
        }
    );

    // Foreground loss while Win is held triggers PassThroughAndRelease and resets state.
    assert_eq!(
        s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::SwallowAndForward {
            hid: WIN_HID_LEFT_GUI,
            pressed: true
        }
    );
    assert_eq!(
        s.handle_event(false, mk_ev(b'L' as u32, true, Some(0x0F))),
        HookKeyAction::PassThroughAndRelease
    );
    // Subsequent non-foreground event sees clean reset state.
    assert_eq!(
        s.handle_event(false, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
        HookKeyAction::PassThrough
    );
}

#[test]
fn shared_monitor_bounds_update_remaps_normalized_coordinates() {
    let shared = std::sync::Arc::new(std::sync::Mutex::new(MonitorBounds {
        left: 0,
        top: 0,
        width: 2560,
        height: 1440,
    }));
    let mon_before = *shared.lock().unwrap();
    assert_eq!(
        landed_pixel(1.0, 1.0, mon_before, (0, 0, 2560, 1440)),
        (2559, 1439)
    );
    *shared.lock().unwrap() = MonitorBounds {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };
    let mon_after = *shared.lock().unwrap();
    assert_eq!(
        landed_pixel(1.0, 1.0, mon_after, (0, 0, 1920, 1080)),
        (1919, 1079)
    );
    assert_eq!(
        landed_pixel(1.0, 0.5, mon_after, (0, 0, 3840, 1080)),
        (1919, 540)
    );
}

#[test]
fn pointer_shape_to_cursor_bitmap_converts_color_masked_and_monochrome() {
    let color = PointerShape {
        kind: PointerShapeKind::Color,
        width: 2,
        height: 1,
        pitch: 8,
        hotspot_x: 1,
        hotspot_y: 0,
        data: vec![10, 20, 30, 255, 40, 50, 60, 128], // BGRA
    };
    let bmp = pointer_shape_to_rgba(&color).expect("color cursor");
    assert_eq!(bmp.rgba, vec![30, 20, 10, 255, 60, 50, 40, 128]);
    assert_eq!(bmp.hotspot_x, 1);

    let masked = PointerShape {
        kind: PointerShapeKind::MaskedColor,
        width: 3,
        height: 1,
        pitch: 12,
        hotspot_x: 0,
        hotspot_y: 0,
        data: vec![
            1, 2, 3, 0, // opaque BGR -> RGBA
            0, 0, 0, 255, // transparent XOR
            10, 20, 30, 255, // inverted non-zero XOR
        ],
    };
    let mbmp = pointer_shape_to_rgba(&masked).expect("masked color cursor");
    assert_eq!(
        mbmp.rgba,
        vec![3, 2, 1, 255, 0, 0, 0, 0, 30 ^ 0xff, 20 ^ 0xff, 10 ^ 0xff, 255]
    );

    // 3x1 monochrome cursor: (0,0)=AND=1,XOR=0 (transparent); (1,0)=AND=1,XOR=1 (XOR black);
    // (2,0)=AND=0,XOR=1 (opaque white). (0,0) gets halo (255,255,255,220).
    let mono = PointerShape {
        kind: PointerShapeKind::Monochrome,
        width: 3,
        height: 2,
        pitch: 1,
        hotspot_x: 1,
        hotspot_y: 0,
        data: vec![0b1100_0000, 0b0110_0000],
    };
    let mono_bmp = pointer_shape_to_rgba(&mono).expect("mono cursor");
    assert_eq!(
        mono_bmp.rgba,
        vec![255, 255, 255, 220, 0, 0, 0, 255, 255, 255, 255, 255]
    );
}

#[test]
fn select_monitor_index_handles_primary_numeric_name_and_errors() {
    let empty: Vec<MonitorInfo> = Vec::new();
    assert!(select_monitor_index(&empty, None).is_err());

    let monitors = vec![
        MonitorInfo {
            index: 0,
            name: "\\\\.\\DISPLAY1".to_string(),
            adapter_name: "NVIDIA GeForce RTX 4070 Ti SUPER".to_string(),
            bounds: MonitorBounds {
                left: 1920,
                top: 0,
                width: 2560,
                height: 1440,
            },
            is_primary: false,
        },
        MonitorInfo {
            index: 1,
            name: "\\\\.\\DISPLAY2".to_string(),
            adapter_name: "NVIDIA GeForce RTX 4070 Ti SUPER".to_string(),
            bounds: MonitorBounds {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            },
            is_primary: true,
        },
    ];

    assert_eq!(select_monitor_index(&monitors, None).unwrap(), 1);
    assert_eq!(select_monitor_index(&monitors, Some("primary")).unwrap(), 1);
    assert_eq!(select_monitor_index(&monitors, Some("0")).unwrap(), 0);
    assert_eq!(select_monitor_index(&monitors, Some("display1")).unwrap(), 0);
    assert_eq!(select_monitor_index(&monitors, Some("\\\\.\\DISPLAY2")).unwrap(), 1);
    assert!(select_monitor_index(&monitors, Some("5")).is_err());
    assert!(select_monitor_index(&monitors, Some("DISPLAY9")).is_err());

    // Without any primary monitor, falls back to largest area.
    let no_primary = vec![
        MonitorInfo {
            is_primary: false,
            ..monitors[1].clone()
        },
        monitors[0].clone(),
    ];
    assert_eq!(select_monitor_index(&no_primary, None).unwrap(), 1);
}

#[test]
fn cf_dib_roundtrip_handles_32bpp_24bpp_top_down_bitfields_and_invalid_inputs() {
    // 32bpp bottom-up roundtrip preserving non-zero alpha
    let w = 3u32;
    let h = 2u32;
    let bgra = vec![
        1, 2, 3, 255, 4, 5, 6, 128, 7, 8, 9, 64,
        10, 11, 12, 200, 13, 14, 15, 255, 16, 17, 18, 90,
    ];
    let dib = bgra_to_cf_dib(w, h, &bgra).expect("encode bgra to cf_dib");
    let (dw, dh, decoded) = cf_dib_to_bgra(&dib).expect("decode cf_dib");
    assert_eq!((dw, dh), (w, h));
    assert_eq!(decoded, bgra);

    // 32bpp all-zero alpha (BGRX GDI screenshot) promotes alpha to 255
    let bgrx = vec![10, 20, 30, 0, 40, 50, 60, 0];
    let dib_bgrx = bgra_to_cf_dib(2, 1, &bgrx).unwrap();
    let (_, _, dec_bgrx) = cf_dib_to_bgra(&dib_bgrx).unwrap();
    assert_eq!(dec_bgrx, vec![10, 20, 30, 255, 40, 50, 60, 255]);

    // 24bpp top-down with DWORD row padding (width=1 -> 3 bytes + 1 pad = 4 stride)
    let mut dib24 = Vec::new();
    dib24.extend_from_slice(&40u32.to_le_bytes());
    dib24.extend_from_slice(&1i32.to_le_bytes());
    dib24.extend_from_slice(&(-2i32).to_le_bytes()); // top-down
    dib24.extend_from_slice(&1u16.to_le_bytes());
    dib24.extend_from_slice(&24u16.to_le_bytes());
    dib24.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib24.extend_from_slice(&[0u8; 20]);
    dib24.extend_from_slice(&[11, 22, 33, 0x99]); // row 0 + pad
    dib24.extend_from_slice(&[44, 55, 66, 0x88]); // row 1 + pad
    let (w24, h24, dec24) = cf_dib_to_bgra(&dib24).unwrap();
    assert_eq!((w24, h24), (1, 2));
    assert_eq!(dec24, vec![11, 22, 33, 255, 44, 55, 66, 255]);

    // 32bpp BI_BITFIELDS (RGBA mask order in 40-byte header + 12-byte masks)
    let mut dib_bf = Vec::new();
    dib_bf.extend_from_slice(&40u32.to_le_bytes());
    dib_bf.extend_from_slice(&1i32.to_le_bytes());
    dib_bf.extend_from_slice(&(-1i32).to_le_bytes());
    dib_bf.extend_from_slice(&1u16.to_le_bytes());
    dib_bf.extend_from_slice(&32u16.to_le_bytes());
    dib_bf.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
    dib_bf.extend_from_slice(&[0u8; 20]);
    dib_bf.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // R mask
    dib_bf.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G mask
    dib_bf.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // B mask
    dib_bf.extend_from_slice(&[200, 150, 100, 0]); // R=200, G=150, B=100 in memory
    let (wbf, hbf, dec_bf) = cf_dib_to_bgra(&dib_bf).unwrap();
    assert_eq!((wbf, hbf), (1, 1));
    assert_eq!(dec_bf, vec![100, 150, 200, 255]);

    // Truncated / overflow / unsupported rejections
    assert!(cf_dib_to_bgra(&[]).is_err());
    assert!(cf_dib_to_bgra(&dib[..dib.len() - 1]).is_err());
    assert!(bgra_to_cf_dib(0, 1, &[]).is_err());
    assert!(bgra_to_cf_dib(2, 2, &[0u8; 4]).is_err());
}

#[test]
fn cf_dib_rejects_unsupported_bit_depth_before_decoding() {
    let mut dib = bgra_to_cf_dib(1, 1, &[0; 4]).unwrap();
    for depth in [0u16, 1, 8, 16, 48, 64] {
        dib[14..16].copy_from_slice(&depth.to_le_bytes());
        let err = cf_dib_to_bgra(&dib).unwrap_err();
        assert_eq!(err.to_string(), format!("unsupported CF_DIB bits-per-pixel {depth}"));
    }
}

#[test]
fn cf_dibv5_bitmapv5header_decodes_cleanly() {
    // 124-byte BITMAPV5HEADER with 32bpp BI_BITFIELDS (BGRA masks)
    let mut v5 = vec![0u8; 124];
    v5[0..4].copy_from_slice(&124u32.to_le_bytes()); // bV5Size
    v5[4..8].copy_from_slice(&2i32.to_le_bytes()); // width
    v5[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // top-down height = 1
    v5[12..14].copy_from_slice(&1u16.to_le_bytes()); // planes
    v5[14..16].copy_from_slice(&32u16.to_le_bytes()); // bpp
    v5[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
    v5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
    v5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
    v5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
    v5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
    v5.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
    let (w, h, bgra) = cf_dib_to_bgra(&v5).expect("decode 124-byte CF_DIBV5");
    assert_eq!((w, h), (2, 1));
    assert_eq!(bgra, vec![10, 20, 30, 255, 40, 50, 60, 128]);
}

#[test]
fn parse_d3d11_zerocopy_env_defaults_on_and_disables_explicit_false_values() {
    assert!(parse_d3d11_zerocopy_env(None));
    assert!(parse_d3d11_zerocopy_env(Some("1")));
    assert!(parse_d3d11_zerocopy_env(Some("true")));
    assert!(!parse_d3d11_zerocopy_env(Some("0")));
    assert!(!parse_d3d11_zerocopy_env(Some(" false ")));
    assert!(!parse_d3d11_zerocopy_env(Some("OFF")));
    assert!(!parse_d3d11_zerocopy_env(Some("No")));
}

#[test]
fn prop_cf_dib_and_pointer_shape_adversarial_500_seeds() {
    let mut rng: u64 = 0xCAFE_BABE_1122_3344;
    let mut next_u64 = || {
        rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    for seed in 0..500 {
        if seed < 200 {
            let w = ((next_u64() % 96) + 1) as u32;
            let h = ((next_u64() % 96) + 1) as u32;
            let zero_alpha = seed % 3 == 0;
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            for chunk in bgra.as_chunks_mut::<4>().0 {
                let px = next_u64();
                chunk[0] = (px & 0xFF) as u8;
                chunk[1] = ((px >> 8) & 0xFF) as u8;
                chunk[2] = ((px >> 16) & 0xFF) as u8;
                chunk[3] = if zero_alpha { 0 } else { ((px >> 24) & 0xFF) as u8 };
            }
            let any_nonzero_alpha = bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
            let dib = bgra_to_cf_dib(w, h, &bgra).expect("valid bgra_to_cf_dib");
            let (rw, rh, dec) = cf_dib_to_bgra(&dib).expect("roundtrip cf_dib_to_bgra");
            assert_eq!((rw, rh), (w, h));
            for (src, dst) in bgra.as_chunks::<4>().0.iter().zip(dec.as_chunks::<4>().0) {
                assert_eq!(dst[0], src[0]);
                assert_eq!(dst[1], src[1]);
                assert_eq!(dst[2], src[2]);
                let expected_a = if any_nonzero_alpha { src[3] } else { 255 };
                assert_eq!(dst[3], expected_a);
            }
        } else {
            // Adversarial / truncated / malformed DIB buffers must never panic.
            let mut garbage = vec![0u8; (next_u64() % 128) as usize];
            for b in &mut garbage {
                *b = (next_u64() & 0xFF) as u8;
            }
            if garbage.len() >= 16 && seed % 2 == 0 {
                // Inject huge dimensions to exercise integer-overflow checks.
                let header_size = 40u32;
                garbage[0..4].copy_from_slice(&header_size.to_le_bytes());
                garbage[4..8].copy_from_slice(&0x7FFF_FFFFi32.to_le_bytes());
                garbage[8..12].copy_from_slice(&0x7FFF_FFFFi32.to_le_bytes());
            }
            let _ = cf_dib_to_bgra(&garbage);
        }

        let kind = match next_u64() % 3 {
            0 => PointerShapeKind::Monochrome,
            1 => PointerShapeKind::Color,
            _ => PointerShapeKind::MaskedColor,
        };
        let w = match next_u64() % 6 {
            0 => 0,
            1 => 257,
            _ => ((next_u64() % 64) + 1) as u32,
        };
        let cursor_h = match next_u64() % 6 {
            0 => 0,
            1 => 257,
            _ => ((next_u64() % 64) + 1) as u32,
        };
        let raw_h = if kind == PointerShapeKind::Monochrome {
            cursor_h * 2
        } else {
            cursor_h
        };
        let min_pitch = if kind == PointerShapeKind::Monochrome {
            w.div_ceil(8)
        } else {
            w * 4
        };
        let pitch = match next_u64() % 5 {
            0 => 0,
            1 => min_pitch.saturating_sub(1),
            _ => min_pitch + (next_u64() % 32) as u32,
        };
        let expected_rows = if kind == PointerShapeKind::Monochrome {
            cursor_h * 2
        } else {
            cursor_h
        };
        let full_len = (pitch as usize).saturating_mul(expected_rows as usize);
        let actual_len = if next_u64() % 4 == 0 && full_len > 0 {
            full_len - 1
        } else {
            full_len
        };
        let mut data = vec![0u8; actual_len];
        for b in &mut data {
            *b = (next_u64() & 0xFF) as u8;
        }
        let shape = PointerShape {
            kind,
            width: w,
            height: raw_h,
            pitch,
            hotspot_x: (next_u64() as i64 - i32::MAX as i64 / 2) as i32,
            hotspot_y: (next_u64() as i64 - i32::MAX as i64 / 2) as i32,
            data,
        };
        let out = pointer_shape_to_rgba(&shape);
        if w > 0
            && w <= 256
            && cursor_h > 0
            && cursor_h <= 256
            && pitch >= min_pitch
            && pitch > 0
            && actual_len >= full_len
        {
            let bmp = out.expect("valid pointer shape must convert");
            assert_eq!((bmp.width, bmp.height), (w, cursor_h));
            assert_eq!(bmp.rgba.len(), (w * cursor_h * 4) as usize);
            assert!((0..w as i32).contains(&bmp.hotspot_x));
            assert!((0..cursor_h as i32).contains(&bmp.hotspot_y));
        } else {
            assert!(out.is_none());
        }
    }
}

#[test]
fn uipi_classifier_covers_il_cursor_secure_desktop_and_fallback() {
    let fg_v2ray = WindowPrivilegeObservation {
        process_name: Some("v2rayN.exe".to_string()),
        privilege: TargetProcessPrivilege::Known(WindowsIntegrityLevel::HIGH),
    };
    let fg_term = WindowPrivilegeObservation {
        process_name: Some("WindowsTerminal.exe".to_string()),
        privilege: TargetProcessPrivilege::Known(WindowsIntegrityLevel::MEDIUM),
    };

    // 1. Medium Host vs High v2rayN foreground -> UIPI blocked
    let res = evaluate_windows_input_block(
        Some(WindowsIntegrityLevel::MEDIUM),
        &InputDesktopProbe::DefaultDesktop,
        Some(&fg_v2ray),
        None,
        None,
    );
    assert!(res.blocked);
    assert_eq!(res.reason, "UIPI: v2rayN.exe (High IL) > Host (Medium IL)");

    // 2. High Host vs High v2rayN foreground -> allowed
    let res = evaluate_windows_input_block(
        Some(WindowsIntegrityLevel::HIGH),
        &InputDesktopProbe::DefaultDesktop,
        Some(&fg_v2ray),
        None,
        None,
    );
    assert!(!res.blocked);
    assert!(res.reason.is_empty());

    // 3. High Host vs AccessDenied target (e.g. System/Protected process) -> UIPI blocked
    let fg_sys = WindowPrivilegeObservation {
        process_name: None,
        privilege: TargetProcessPrivilege::AccessDenied,
    };
    let res = evaluate_windows_input_block(
        Some(WindowsIntegrityLevel::HIGH),
        &InputDesktopProbe::DefaultDesktop,
        Some(&fg_sys),
        None,
        None,
    );
    assert!(res.blocked);
    assert_eq!(res.reason, "UIPI: elevated app (higher IL) > Host (High IL)");

    // 4. Medium foreground, High window under cursor -> UIPI blocked
    let res = evaluate_windows_input_block(
        Some(WindowsIntegrityLevel::MEDIUM),
        &InputDesktopProbe::DefaultDesktop,
        Some(&fg_term),
        Some(&fg_v2ray),
        None,
    );
    assert!(res.blocked);
    assert_eq!(res.reason, "UIPI: v2rayN.exe (High IL) > Host (Medium IL)");

    // 5. Secure Desktop AccessDenied / Winlogon takes priority
    let res = evaluate_windows_input_block(
        Some(WindowsIntegrityLevel::HIGH),
        &InputDesktopProbe::AccessDenied,
        Some(&fg_term),
        None,
        None,
    );
    assert!(res.blocked);
    assert_eq!(res.reason, "Secure Desktop (UAC/Winlogon) blocks input");

    let res = evaluate_windows_input_block(
        Some(WindowsIntegrityLevel::HIGH),
        &InputDesktopProbe::NonDefaultDesktop("Winlogon".to_string()),
        Some(&fg_term),
        None,
        None,
    );
    assert!(res.blocked);
    assert_eq!(res.reason, "Secure Desktop (Winlogon) blocks input");

    // 6. SendInput == 0 fallback when IL looks clear
    let res = evaluate_windows_input_block(
        Some(WindowsIntegrityLevel::MEDIUM),
        &InputDesktopProbe::DefaultDesktop,
        Some(&fg_term),
        None,
        Some(5),
    );
    assert!(res.blocked);
    assert_eq!(res.reason, "SendInput blocked by Windows (err=5)");

    // 7. Non-ASCII process name sanitization stays printable ASCII
    let non_ascii = WindowPrivilegeObservation {
        process_name: Some("工具箱\n.exe".to_string()),
        privilege: TargetProcessPrivilege::Known(WindowsIntegrityLevel::HIGH),
    };
    let res = evaluate_windows_input_block(
        Some(WindowsIntegrityLevel::MEDIUM),
        &InputDesktopProbe::DefaultDesktop,
        Some(&non_ascii),
        None,
        None,
    );
    assert!(res.blocked);
    assert!(res.reason.chars().all(|c| c.is_ascii() && !c.is_ascii_control()));
    assert_eq!(res.reason, "UIPI: ?.exe (High IL) > Host (Medium IL)");
}
