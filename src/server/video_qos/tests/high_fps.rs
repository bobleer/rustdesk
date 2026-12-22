use super::*;

const DISPLAY: &str = "high_fps";
const KBPS: f32 = 6000.0;

fn session(cap: u32, quality: Quality) -> VideoQoS {
    let mut qos = super::smoke::session(cap, quality);
    qos.ratio = quality.ratio();
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, true);
    sync_bitrate(&mut qos);
    qos
}

fn sync_bitrate(qos: &mut VideoQoS) {
    let ratio = qos.ratio();
    qos.store_bitrate((KBPS * ratio) as u32);
}

fn seconds(qos: &mut VideoQoS, count: u32, delay: u32, dynamic: bool) {
    for _ in 0..count {
        qos.advance_ms(1000);
        qos.user_network_delay(1, delay);
        sync_bitrate(qos);
        let encoded = if dynamic { qos.fps() as usize } else { 0 };
        qos.update_display_data(DISPLAY, encoded);
        sync_bitrate(qos);
    }
}

#[test]
fn a_viewer_asking_for_more_starts_at_the_stock_rate() {
    assert_eq!(init_fps(15), INIT_FPS);
    assert_eq!(init_fps(30), INIT_FPS);
    assert_eq!(init_fps(60), FPS);
    let mut qos = session(60, Quality::Balanced);
    qos.adjust_fps();
    assert_eq!(qos.fps(), FPS);
}

#[test]
fn spare_bandwidth_raises_the_bitrate_only_above_the_stock_rate() {
    for (cap, quality, expected_kbps) in [
        (30, Quality::Balanced, KBPS * Quality::Balanced.ratio()),
        (60, Quality::Balanced, PROBE_MAX_KBPS as f32),
        (60, Quality::Low, KBPS * Quality::Low.ratio()),
        (60, Quality::Custom(0.5), KBPS * 0.5),
    ] {
        let mut qos = session(cap, quality);
        seconds(&mut qos, 120, 10, true);
        let kbps = KBPS * qos.ratio();
        assert!(
            (kbps - expected_kbps).abs() <= expected_kbps * 0.02,
            "cap={cap} {quality:?}: {kbps} kbps instead of {expected_kbps}"
        );
    }
}

#[test]
fn a_static_screen_does_not_probe() {
    let mut qos = session(60, Quality::Balanced);
    seconds(&mut qos, 60, 10, false);
    assert_eq!(qos.ratio(), Quality::Balanced.ratio());
}

#[test]
fn congestion_returns_to_the_preset_and_holds_a_lower_ceiling() {
    let mut qos = session(60, Quality::Balanced);
    let preset = Quality::Balanced.ratio();
    seconds(&mut qos, 60, 10, true);
    let peak = qos.ratio();
    assert!(peak > preset * 1.5);
    seconds(&mut qos, 1, 200, true);
    // The same second may already take one capped step up again.
    assert!(
        qos.ratio() < preset * 1.05,
        "one late reply takes the headroom back, not {}",
        qos.ratio()
    );
    seconds(&mut qos, 45, 10, true);
    assert!(qos.ratio() <= peak * 0.8 + 0.001, "{}", qos.ratio());
    seconds(&mut qos, 60, 10, true);
    assert!(qos.ratio() > peak * 0.95, "the ceiling must expire");
}

#[test]
fn an_overdue_probe_takes_the_headroom_back_before_its_reply() {
    let mut qos = session(60, Quality::Balanced);
    seconds(&mut qos, 60, 10, true);
    assert!(qos.ratio() > Quality::Balanced.ratio());
    qos.user_delay_response_elapsed(1, 400);
    assert!(qos.ratio() > Quality::Balanced.ratio());
    qos.user_delay_response_elapsed(1, 1000);
    assert_eq!(qos.ratio(), Quality::Balanced.ratio());
}

#[test]
fn encoder_frame_rate_follows_lasting_cap_changes_only() {
    let mut qos = session(30, Quality::Balanced);
    let set = |qos: &mut VideoQoS, fps| qos.users.get_mut(&1).unwrap().custom_fps = Some(fps);
    assert_eq!(qos.encoder_fps(), 30);
    set(&mut qos, 35);
    assert_eq!(qos.encoder_fps(), 30, "within tolerance");
    set(&mut qos, 60);
    assert_eq!(qos.encoder_fps(), 60);
    set(&mut qos, 20);
    assert_eq!(qos.encoder_fps(), 60);
    qos.advance_ms(9_000);
    assert_eq!(qos.encoder_fps(), 60);
    set(&mut qos, 60);
    assert_eq!(qos.encoder_fps(), 60);
    set(&mut qos, 20);
    qos.advance_ms(9_000);
    assert_eq!(qos.encoder_fps(), 60, "the hold restarts after a recovery");
    qos.advance_ms(10_000);
    assert_eq!(qos.encoder_fps(), 30);
    set(&mut qos, 120);
    assert_eq!(qos.encoder_fps(), 120);
}
