// SPDX-License-Identifier: AGPL-3.0-or-later
//! The session over a whole core: the scripted test core, started as the
//! generic launch path starts one and driven through the contract alone.

use super::*;
use crate::screen::{self, Rect};
use std::rc::Rc;
use unemu_core_api::test_support::{MemoryContent, MemoryStorage};
use unemu_core_api::{
    Content, ContentSource, Core, CreateRequest, Error, OfferedContent, Rate, Status,
};
use unemu_test_core::picture::{background, cross_colour, field_area, field_colour, OVERSCAN};
use unemu_test_core::sound::{frame_index, sample};
use unemu_test_core::{TestCore, BATTERY_RECORD};
use winit::event::ElementState::{Pressed, Released};

/// A digest standing for a script's bytes: the core trusts the one the
/// front end gives, and two scripts get two.
fn digest_of(script: &str) -> [u8; 32] {
    let mut digest = [0u8; 32];
    for (index, byte) in script.bytes().enumerate() {
        digest[index % 32] = digest[index % 32].wrapping_mul(31).wrapping_add(byte);
    }
    digest
}

struct Source(Vec<u8>);

impl ContentSource for Source {
    fn open(&self, sha256: &[u8; 32], size: u64) -> Result<Content, Error> {
        let script = std::str::from_utf8(&self.0).unwrap();
        assert_eq!((*sha256, size), (digest_of(script), self.0.len() as u64));
        Ok(Content::Bytes(self.0.clone()))
    }
}

/// A machine for `script` over `storage`: identify, validate, create.
fn machine_on(script: &str, storage: &MemoryStorage) -> Box<dyn Machine> {
    let core: &dyn Core = &TestCore;
    let content = MemoryContent::new(script.as_bytes().to_vec());
    let identified = core
        .identify(&OfferedContent::new(
            "test.utc",
            digest_of(script),
            script.len() as u64,
            &content,
        ))
        .unwrap()
        .expect("the test core runs the script");
    let config = identified.config.as_document();
    core.validate(identified.platform, config).unwrap();
    core.create(&CreateRequest::new(
        identified.platform,
        config,
        &Source(script.as_bytes().to_vec()),
        Rc::new(storage.clone()),
    ))
    .unwrap()
}

fn session_on(script: &str, storage: &MemoryStorage) -> Session {
    Session::new(machine_on(script, storage), DisplayId(0), &mut io::sink()).unwrap()
}

fn session(script: &str) -> Session {
    session_on(script, &MemoryStorage::new())
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// The events that reached a machine with `echo-input`, from the messages a
/// session wrote, in `Debug` form.
fn echoed(messages: &[u8]) -> Vec<String> {
    String::from_utf8(messages.to_vec())
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("input at "))
        .map(|line| line.split_once(": ").unwrap().1.to_string())
        .collect()
}

fn pixel(session: &Session, x: u32, y: u32) -> u32 {
    let picture = session.picture().unwrap();
    picture.pixels[(y * picture.width + x) as usize]
}

/// Ten virtual seconds of the test core's square wave at `rate`, through
/// the session to a device at 48 kHz, taken out of the ring after every
/// advance; and the same tone made here and converted in one go.
fn ten_seconds_of_sound(rate: &str, tone: Rate) -> (Vec<[i16; 2]>, Vec<[i16; 2]>, u64) {
    let script = format!("unemu-test-core 1\nclock 1000000\nsound {rate} 1000\n");
    let mut session = session(&script);
    let source = session.audio.source();
    session.audio.configure_for_test(48_000);
    session.audio.activate_for_test();
    let mut played = Vec::new();
    for millis in (10..=10_000).step_by(10) {
        session.advance_fully(ms(millis)).unwrap();
        played.extend(session.audio.drain_for_test());
    }
    assert_eq!(session.machine().now(), Ticks(10_000_000));
    let handed = frame_index(Ticks(10_000_000), Rate::new(1_000_000, 1), source);
    let reference_audio = HostAudio::for_source(source);
    reference_audio.configure_for_test(48_000);
    reference_audio.activate_for_test();
    let ideal: Vec<_> = (0..handed)
        .map(|index| sample(index, source, tone))
        .collect();
    let mut reference = Vec::new();
    for block in ideal.chunks(441) {
        reference_audio.push(block);
        reference.extend(reference_audio.drain_for_test());
    }
    (played, reference, handed)
}

#[test]
fn sound_of_the_test_core_reaches_the_device_at_its_rate_with_no_frame_lost_or_invented() {
    let tone = Rate::new(1_000, 1);
    for (rate, exact) in [
        ("984375/22", Rate::new(984_375, 22)),
        ("44100", Rate::new(44_100, 1)),
    ] {
        let (played, reference, handed) = ten_seconds_of_sound(rate, tone);
        assert_eq!(handed, 10 * exact.numerator / exact.denominator, "{rate}");
        // Every frame the machine handed over was converted, once, in order.
        let (n, d) = (u128::from(exact.numerator), u128::from(exact.denominator));
        assert_eq!(
            played.len() as u128,
            (u128::from(handed) - 1) * 48_000 * d / n + 1,
            "{rate}"
        );
        assert_eq!(played, reference, "{rate}");
        // The tone keeps its frequency at the device's rate.
        let rising = played
            .windows(2)
            .filter(|pair| pair[0][0] < 0 && pair[1][0] >= 0)
            .count();
        let periods = 1000.0 * played.len() as f64 / 48_000.0;
        assert!((rising as f64 - periods).abs() <= 1.0, "{rate}: {rising}");
    }
}

#[test]
fn a_bound_key_works_the_test_cores_pad_and_an_unbound_one_reaches_nobody() {
    let mut session = session(
        "unemu-test-core 1
clock 1000000
pad 0 up,down,left,right,a,b,start,select Controller 1
echo-input
",
    );
    for (key, state) in [
        (KeyCode::KeyX, Pressed),
        (KeyCode::KeyX, Pressed),
        (KeyCode::KeyK, Pressed),
        (KeyCode::KeyK, Released),
    ] {
        session.key_event(key, state);
    }
    let mut messages = Vec::new();
    session
        .advance_fully_with_warnings(ms(2), &mut messages)
        .unwrap();
    assert_eq!(
        echoed(&messages),
        [format!(
            "{:?}",
            InputEvent::pad(PortId(0), PadControl::A, true)
        )],
        "one pad event, no key event"
    );
    let field = field_area(session.picture().unwrap().visible);
    assert_eq!(
        pixel(&session, field.x, field.y),
        field_colour(&[&[PadControl::A]])
    );
}

const GUN: &str = "unemu-test-core 1
clock 1000000
picture 40 30
aspect 4 3
visible 4 2 32 26
absolute 2 1 Gun
echo-input
";

const PANEL: Rect = Rect {
    x: 20.0,
    y: 10.0,
    width: 640.0,
    height: 480.0,
};

/// The point of the panel at the centre of `pixel` of the whole picture.
fn point_at(layout: &screen::ScreenLayout, pixel: (u32, u32)) -> (f32, f32) {
    let source = layout.source;
    (
        layout.dest.x + (pixel.0 - source.x) as f32 * layout.dest.width / source.width as f32 + 0.5,
        layout.dest.y
            + (pixel.1 - source.y) as f32 * layout.dest.height / source.height as f32
            + 0.5,
    )
}

#[test]
fn the_pointer_aims_at_the_whole_picture_with_overscan_hidden_and_shown_and_none_outside() {
    let mut session = session(GUN);
    assert!(session.aims());
    session.mouse.pointer_inside(true);
    session.mouse_button_with_grab(MouseButton::Left, Pressed, || panic!("no capture"));
    session.mouse_button_with_grab(MouseButton::Left, Released, || panic!("no capture"));
    assert!(!session.mouse.captured());
    let mut messages = Vec::new();
    session
        .advance_fully_with_warnings(ms(1), &mut messages)
        .unwrap();

    // Overscan hidden: the visible part fills the screen.
    let picture = session.picture().unwrap().clone();
    let hidden = screen::layout(&picture, PANEL, false, false).unwrap();
    let (x, y) = point_at(&hidden, (10, 7));
    session.pointer_at(hidden.pointer_position(x, y));
    // A move within the same pixel sends nothing.
    session.pointer_at(hidden.pointer_position(x + 0.25, y + 0.25));
    session.mouse_button(MouseButton::Left, Pressed);
    session
        .advance_fully_with_warnings(ms(2), &mut messages)
        .unwrap();
    assert_eq!(pixel(&session, 10, 7), cross_colour(1));
    assert_eq!(pixel(&session, 12, 7), cross_colour(1));
    assert_eq!(pixel(&session, 13, 7), background(2));

    // Overscan shown: a place in the overscan.
    let shown = screen::layout(&picture, PANEL, true, false).unwrap();
    let (x, y) = point_at(&shown, (1, 1));
    session.pointer_at(shown.pointer_position(x, y));
    session.mouse_button(MouseButton::Left, Released);
    session
        .advance_fully_with_warnings(ms(3), &mut messages)
        .unwrap();
    assert_eq!(pixel(&session, 1, 1), cross_colour(0));
    assert_eq!(pixel(&session, 10, 7), background(3));

    // Off the screen's rectangle: nowhere.
    session.pointer_at(shown.pointer_position(PANEL.x - 1.0, y));
    session
        .advance_fully_with_warnings(ms(4), &mut messages)
        .unwrap();
    assert_eq!(pixel(&session, 1, 1), OVERSCAN);

    // Focus loss: everything released, then nowhere again.
    session.pointer_at(shown.pointer_position(x, y));
    session.mouse_button(MouseButton::Left, Pressed);
    session.focus_changed(false);
    session
        .advance_fully_with_warnings(ms(5), &mut messages)
        .unwrap();
    assert_eq!(pixel(&session, 1, 1), OVERSCAN);

    let place = |position| format!("{:?}", InputEvent::pointer_position(PortId(2), position));
    let button = |pressed| format!("{:?}", InputEvent::pointer_button(PortId(2), 0, pressed));
    let centre = |pixel: u32, size: u32| (((2 * pixel + 1) << 16) / (2 * size)) as u16;
    assert_eq!(
        echoed(&messages),
        [
            // The click before any aiming: the gun's trigger, not a capture.
            button(true),
            button(false),
            place(Some((centre(10, 40), centre(7, 30)))),
            button(true),
            place(Some((centre(1, 40), centre(1, 30)))),
            button(false),
            place(None),
            place(Some((centre(1, 40), centre(1, 30)))),
            button(true),
            format!("{:?}", InputEvent::ReleaseAll),
            place(None),
        ]
    );
}

#[test]
fn a_reset_by_kind_goes_to_the_machine_and_restarts_a_halted_one() {
    let storage = MemoryStorage::new();
    let mut session = session_on(
        "unemu-test-core 1
clock 1000000
resets soft,hard
battery
at 5000 halt
",
        &storage,
    );
    assert_eq!(session.resets(), [ResetKind::Soft, ResetKind::Hard]);
    session.advance_fully(ms(3)).unwrap();
    assert_eq!(pixel(&session, 0, 0), background(3));
    session
        .reset(ResetKind::Soft, ms(3), &mut io::sink())
        .unwrap();
    session.advance_fully(ms(4)).unwrap();
    assert_eq!(
        pixel(&session, 0, 0),
        background(1),
        "the frames count again"
    );
    session.advance_fully(ms(10)).unwrap();
    assert!(session.awaits_reset());
    assert_eq!(session.machine().now(), Ticks(5_000));
    session
        .reset(ResetKind::Hard, ms(10), &mut io::sink())
        .unwrap();
    assert!(session.running && !session.halted);
    // Paced from the reset: the five milliseconds it waited halted are not
    // caught up.
    session.advance_fully(ms(11)).unwrap();
    assert_eq!(session.machine().now(), Ticks(6_000));
    session.finish(&mut io::sink()).unwrap();
    // The creation and the hard reset were starts; the soft one was not.
    let record = storage.durable(BATTERY_RECORD).unwrap();
    assert!(String::from_utf8(record).unwrap().ends_with("starts 2\n"));

    // A kind the machine does not list is refused and changes nothing.
    let mut session = self::session("unemu-test-core 1\nclock 1000000\nresets soft\n");
    assert_eq!(session.resets(), [ResetKind::Soft]);
    session.advance_fully(ms(3)).unwrap();
    let refused = session
        .reset(ResetKind::Hard, ms(3), &mut io::sink())
        .unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Unsupported);
    assert!(session.running);
    session.advance_fully(ms(4)).unwrap();
    assert_eq!(pixel(&session, 0, 0), background(4));
    // A stopped session has no machine to reset.
    session.running = false;
    let refused = session
        .reset(ResetKind::Soft, ms(4), &mut io::sink())
        .unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Usage);
}

const STATES: &str = "unemu-test-core 1
clock 1000000
sound 48000 1000
pad 0 a,b
saved-state
";

#[test]
fn a_state_saved_changed_and_loaded_through_the_session() {
    let mut session = session(STATES);
    assert!(session.saves_state());
    session.audio.configure_for_test(48_000);
    session.audio.activate_for_test();
    session.key_event(KeyCode::KeyX, Pressed);
    session.advance_fully(ms(10)).unwrap();
    session.audio.drain_for_test();
    let saved = session.picture().unwrap().clone();
    let field = field_area(saved.visible);
    assert_eq!(
        pixel(&session, field.x, field.y),
        field_colour(&[&[PadControl::A]])
    );
    let identity = session.state_identity().unwrap();
    let mut state = Vec::new();
    session.save_state(&mut state).unwrap();

    // Change it: the other button, twenty more milliseconds, sound queued.
    session.key_event(KeyCode::KeyX, Released);
    session.key_event(KeyCode::KeyZ, Pressed);
    session.advance_fully(ms(30)).unwrap();
    assert_ne!(session.picture().unwrap().pixels, saved.pixels);
    assert!(session.audio.queued_for_test() > 0);

    session.load_state(&mut state.as_slice(), ms(30)).unwrap();
    assert_eq!(session.machine().now(), Ticks(10_000));
    assert_eq!(session.state_identity().as_deref(), Some(identity.as_str()));
    assert_eq!(
        session.picture().unwrap().pixels,
        saved.pixels,
        "the screen shows the loaded picture at once"
    );
    assert_eq!(
        session.audio.queued_for_test(),
        0,
        "the sound queued before the load is dropped"
    );

    // Paced from the load: ten milliseconds of host time are ten of guest
    // time from the loaded one, and the sound follows the loaded time.
    session.advance_fully(ms(40)).unwrap();
    assert_eq!(session.machine().now(), Ticks(20_000));
    let rate = Rate::new(48_000, 1);
    let tone = Rate::new(1_000, 1);
    let expected: Vec<_> = (480..960).map(|index| sample(index, rate, tone)).collect();
    assert_eq!(session.audio.drain_for_test(), expected);
    // The load released what the state held; Z, still down, presses afresh.
    assert_eq!(pixel(&session, field.x, field.y), field_colour(&[&[]]));
    session.key_event(KeyCode::KeyZ, Pressed);
    session.advance_fully(ms(42)).unwrap();
    assert_eq!(
        pixel(&session, field.x, field.y),
        field_colour(&[&[PadControl::B]])
    );
}

#[test]
fn a_state_of_another_identity_is_refused_and_the_session_goes_on() {
    let mut first = session(STATES);
    first.advance_fully(ms(5)).unwrap();
    let mut state = Vec::new();
    first.save_state(&mut state).unwrap();
    let mut other = session(&format!("{STATES}title another\n"));
    assert_ne!(other.state_identity(), first.state_identity());
    other.advance_fully(ms(3)).unwrap();
    let before = other.picture().unwrap().clone();
    let refused = other.load_state(&mut state.as_slice(), ms(3)).unwrap_err();
    assert_eq!(refused.kind, ErrorKind::State);
    assert!(!refused.to_string().is_empty(), "a message to show");
    assert!(other.running);
    assert_eq!(other.machine().now(), Ticks(3_000));
    assert_eq!(other.picture(), Some(&before));
    other.advance_fully(ms(4)).unwrap();
    assert_eq!(other.machine().now(), Ticks(4_000), "pacing as before");
    // A state saved running runs; one saved halted waits for its reset.
    let mut halted = session(&format!("{STATES}at 2000 halt\n"));
    halted.advance_fully(ms(1)).unwrap();
    let mut running = Vec::new();
    halted.save_state(&mut running).unwrap();
    halted.advance_fully(ms(5)).unwrap();
    assert!(halted.awaits_reset());
    let mut waiting = Vec::new();
    halted.save_state(&mut waiting).unwrap();
    assert_eq!(halted.machine().status(), Status::Halted);
    halted.load_state(&mut running.as_slice(), ms(5)).unwrap();
    assert!(halted.running && !halted.awaits_reset());
    halted.load_state(&mut waiting.as_slice(), ms(5)).unwrap();
    assert!(halted.awaits_reset() && !halted.running);
}

#[test]
fn after_a_load_or_a_hard_reset_the_gun_points_where_the_host_pointer_rests() {
    let mut session = session(&format!("{GUN}saved-state\nresets soft,hard\n"));
    session.advance_fully(ms(1)).unwrap();
    let picture = session.picture().unwrap().clone();
    let layout = screen::layout(&picture, PANEL, false, false).unwrap();
    let place = |pixel| {
        let (x, y) = point_at(&layout, pixel);
        layout.pointer_position(x, y)
    };
    session.pointer_at(place((10, 7)));
    session.advance_fully(ms(2)).unwrap();
    let mut state = Vec::new();
    session.save_state(&mut state).unwrap();
    session.pointer_at(place((20, 15)));
    session.advance_fully(ms(3)).unwrap();
    assert_eq!(pixel(&session, 20, 15), cross_colour(0));

    // The state aimed elsewhere; the pointer rests and the trigger is pulled.
    session.load_state(&mut state.as_slice(), ms(3)).unwrap();
    assert_eq!(pixel(&session, 10, 7), cross_colour(0), "the saved picture");
    session.mouse_button(MouseButton::Left, Pressed);
    session.advance_fully(ms(5)).unwrap();
    assert_eq!(
        pixel(&session, 20, 15),
        cross_colour(1),
        "the shot is at the host place"
    );
    assert_eq!(pixel(&session, 10, 7), background(4));

    // A hard reset tells the device the place again, and nothing is held.
    session.mouse_button(MouseButton::Left, Released);
    let mut messages = Vec::new();
    session
        .advance_fully_with_warnings(ms(6), &mut messages)
        .unwrap();
    session
        .reset(ResetKind::Hard, ms(6), &mut io::sink())
        .unwrap();
    session
        .advance_fully_with_warnings(ms(7), &mut messages)
        .unwrap();
    let (x, y) = point_at(&layout, (20, 15));
    let again = format!(
        "{:?}",
        InputEvent::pointer_position(PortId(2), layout.pointer_position(x, y))
    );
    assert_eq!(echoed(&messages).last(), Some(&again));
}

#[test]
fn a_running_reset_releases_cached_pad_keys_so_a_fresh_press_reaches_the_core() {
    for kind in [ResetKind::Soft, ResetKind::Hard] {
        let mut session = session("unemu-test-core 1\nclock 1000000\nframe 1000\npad 0 a,b,start\nresets soft,hard\necho-input\n");
        session.key_event(KeyCode::KeyX, Pressed);
        session.advance_fully(ms(1)).unwrap();
        session.reset(kind, ms(1), &mut io::sink()).unwrap();
        session.key_event(KeyCode::KeyX, Pressed);
        let mut diagnostics = Vec::new();
        session
            .advance_fully_with_warnings(ms(2), &mut diagnostics)
            .unwrap();
        assert_eq!(
            echoed(&diagnostics),
            [format!(
                "{:?}",
                InputEvent::pad(PortId(0), PadControl::A, true)
            )]
        );
    }
}

fn timeline_session(clock: u64, frame: u64) -> Session {
    let mut session = session(&format!(
        "unemu-test-core 1\nclock {clock}\nframe {frame}\npicture 16 16\nframe-stops\nresets soft,hard\nsaved-state\n"
    ));
    session.enable_frame_timeline();
    session
}

#[test]
fn frame_timeline_captures_every_boundary_and_bounds_the_backlog() {
    let mut session = timeline_session(1_000_000, 7_000);
    session.advance_fully(ms(35)).unwrap();
    let frames: Vec<_> = session.queued_pictures().collect();
    assert_eq!(frames.len(), 5);
    for (index, frame) in frames.iter().enumerate() {
        let millis = (index as u64 + 1) * 7;
        assert_eq!(frame.virtual_time, Ticks(millis * 1_000));
        assert_eq!(frame.present_at, Some(ms(millis + 40)));
        assert_eq!(frame.picture.serial, index as u64 + 2);
    }
    assert!(frames
        .windows(2)
        .all(|pair| pair[0].picture.pixels != pair[1].picture.pixels));
    assert_eq!(session.machine().now(), Ticks(35_000));
    assert_eq!(session.picture().unwrap().serial, 6);

    // More than one frame in a one-millisecond chunk must stop and continue.
    let mut fast = timeline_session(1_000_000, 100);
    fast.advance_fully(ms(1)).unwrap();
    let ticks: Vec<_> = fast
        .queued_pictures()
        .map(|frame| frame.virtual_time.0)
        .collect();
    assert_eq!(ticks.len(), crate::presentation::FRAME_QUEUE_CAPACITY);
    assert_eq!(ticks[0], 100, "the next deadline survives overflow");
    assert_eq!(ticks.last(), Some(&1_000));
    assert!(ticks.windows(2).all(|pair| pair[0] < pair[1]));
}

fn timeline_at_display_refreshes(frame_ticks: u64) -> Vec<u64> {
    use crate::threaded::PictureUpdate;
    let mut session = timeline_session(420_000, frame_ticks);
    let mut next_slice = ms(20);
    let mut shown = 1;
    let mut pictures = Vec::new();
    for refresh in 1..=150u64 {
        let now = Duration::from_nanos((refresh * 1_000_000_000).div_ceil(60));
        while next_slice <= now {
            session.advance_fully(next_slice).unwrap();
            next_slice += ms(20);
        }
        let presentation = session.take_picture_at(now);
        if let PictureUpdate::Replace(picture) = presentation.picture {
            shown = picture.serial;
        }
        let due_ticks = crate::pacing::virtual_ticks(
            now.saturating_sub(PRESENTATION_LATENCY),
            Rate::new(420_000, 1),
        ) as u64;
        assert_eq!(shown, due_ticks / frame_ticks + 1, "refresh {refresh}");
        assert!(presentation.next_due.is_none_or(|instant| instant > now));
        pictures.push(shown);
    }
    pictures
}

#[test]
fn frame_timeline_selects_the_newest_due_frame_at_seventy_hertz() {
    timeline_at_display_refreshes(6_000);
}

#[test]
fn frame_timeline_shows_thirty_hertz_pictures_for_exactly_two_refreshes() {
    let pictures = timeline_at_display_refreshes(14_000);
    for serial in 2..70 {
        assert_eq!(
            pictures.iter().filter(|&&shown| shown == serial).count(),
            2,
            "picture {serial}"
        );
    }
}

#[test]
fn frame_timeline_shows_every_frame_with_an_interval_longer_than_a_refresh() {
    let pictures = timeline_at_display_refreshes(8_400);
    for serial in 2..120 {
        assert!(pictures.contains(&serial), "picture {serial}");
    }
}

#[test]
fn frame_timeline_discards_waiting_frames_on_occlusion_and_reset() {
    use crate::threaded::PictureUpdate;
    let mut session = timeline_session(1_000_000, 10_000);
    session.advance_fully(ms(20)).unwrap();
    session.occlusion_changed(true, ms(20));
    assert_eq!(session.queued_pictures().len(), 0);
    assert_eq!(
        session.take_picture_at(ms(1_000)).picture,
        PictureUpdate::Keep
    );
    session.occlusion_changed(false, ms(1_000));
    session.advance_fully(ms(1_020)).unwrap();
    assert_eq!(
        session.queued_pictures().next().unwrap().present_at,
        Some(ms(1_050))
    );
    session
        .reset(ResetKind::Soft, ms(1_020), &mut io::sink())
        .unwrap();
    assert_eq!(session.queued_pictures().len(), 0);
    assert_eq!(
        session.take_picture_at(ms(2_000)).picture,
        PictureUpdate::Keep
    );
}

#[test]
fn frame_timeline_reanchors_after_discarding_catch_up_debt() {
    use crate::threaded::PictureUpdate;
    let mut session = timeline_session(1_000_000, 10_000);
    session.advance_fully(ms(20)).unwrap();
    session.advance_fully(ms(1_000)).unwrap();
    let frames: Vec<_> = session.queued_pictures().collect();
    assert_eq!(frames.len(), 5);
    assert_eq!(frames[0].virtual_time, Ticks(30_000));
    assert_eq!(frames[0].present_at, Some(ms(1_000)));
    let presentation = session.take_picture_at(ms(1_000));
    assert!(matches!(presentation.picture, PictureUpdate::Replace(picture) if picture.serial == 4));
    assert_eq!(presentation.next_due, Some(ms(1_010)));
    let debt = session.pacing.dropped;
    session.advance_fully(ms(1_000)).unwrap();
    assert_eq!(session.pacing.dropped, debt);
    assert_eq!(session.queued_pictures().len(), 4);
}

#[test]
fn frame_timeline_speed_changes_and_unlimited_publish_immediately() {
    use crate::threaded::PictureUpdate;
    let mut session = timeline_session(1_000_000, 10_000);
    session.advance_fully(ms(20)).unwrap();
    session.select_speed(Speed::Double, ms(20));
    let current = session.take_picture_at(ms(20));
    assert!(matches!(current.picture, PictureUpdate::Replace(picture) if picture.serial == 3));
    assert_eq!(current.next_due, None);
    session.advance_fully(ms(30)).unwrap();
    let due: Vec<_> = session
        .queued_pictures()
        .map(|frame| frame.present_at)
        .collect();
    assert_eq!(due, [Some(ms(65)), Some(ms(70))]);
    session.hold_fast_forward(true, ms(30));
    assert_eq!(session.take_picture_at(ms(30)).next_due, None);
    let mut calls = 0;
    session
        .advance_with_slice_clock(ms(40), &mut io::sink(), || {
            calls += 1;
            if calls < 21 {
                Duration::ZERO
            } else {
                ms(100)
            }
        })
        .unwrap();
    assert_eq!(session.queued_pictures().len(), 0);
    let serial = session.picture().unwrap().serial;
    let current = session.take_picture_at(ms(40));
    assert!(matches!(current.picture, PictureUpdate::Replace(picture) if picture.serial == serial));
    assert_eq!(current.next_due, None);
    session.hold_fast_forward(false, ms(40));
    assert_eq!(session.pacing.effective(), Speed::Double);
    session.select_speed(Speed::Unlimited, ms(40));
    assert_eq!(session.take_picture_at(ms(40)).next_due, None);
}

#[test]
fn frame_timeline_load_replaces_the_picture_and_starts_a_new_epoch() {
    use crate::threaded::PictureUpdate;
    let mut session = timeline_session(1_000_000, 10_000);
    session.advance_fully(ms(20)).unwrap();
    let mut saved = Vec::new();
    session.save_state(&mut saved).unwrap();
    let pixels = session.shared_picture().unwrap().pixels;
    session.advance_fully(ms(40)).unwrap();
    session
        .load_state(&mut saved.as_slice(), ms(1_000))
        .unwrap();
    let loaded = session.take_picture_at(ms(1_000));
    let PictureUpdate::Replace(picture) = loaded.picture else {
        panic!("loaded picture")
    };
    assert_eq!(picture.serial, session.picture().unwrap().serial);
    assert_eq!(picture.pixels, pixels);
    assert!(
        !Arc::ptr_eq(&picture.pixels, &pixels),
        "loads invalidate pixel reuse"
    );
    assert_eq!(loaded.next_due, None);
    session.advance_fully(ms(1_020)).unwrap();
    assert_eq!(
        session.queued_pictures().next().unwrap().present_at,
        Some(ms(1_050))
    );
}

fn assert_final_frame(event: &str) {
    use crate::threaded::PictureUpdate;
    for edge in [10_000, 15_000] {
        let mut session = session(&format!(
            "unemu-test-core 1\nclock 1000000\nframe 10000\nframe-stops\nat {edge} {event}\n"
        ));
        session.enable_frame_timeline();
        session.advance_fully(ms(20)).unwrap();
        assert!(!session.running);
        assert_eq!(
            session.queued_pictures().len(),
            1,
            "one completed picture, without duplication"
        );
        let selected = session.take_picture_at(ms(100));
        let PictureUpdate::Replace(picture) = selected.picture else {
            panic!("final picture missing: {event}")
        };
        assert_eq!(picture.pixels.as_ref(), session.picture().unwrap().pixels);
        assert_eq!(
            session.take_picture_at(ms(200)).picture,
            PictureUpdate::Keep
        );
    }
}

#[test]
fn fix_round_halt_publishes_final_frame_once() {
    assert_final_frame("halt");
}
#[test]
fn fix_round_power_off_publishes_final_frame_once() {
    assert_final_frame("power-off");
}
#[test]
fn fix_round_guest_error_publishes_final_frame_once() {
    assert_final_frame("fail scripted failure");
}

#[test]
fn fix_round_unlimited_copies_only_the_last_picture_in_a_slice() {
    for held in [false, true] {
        let mut session = timeline_session(1_000_000, 100);
        if held {
            session.hold_fast_forward(true, Duration::ZERO);
        } else {
            session.select_speed(Speed::Unlimited, Duration::ZERO);
        }
        let mut chunks = 0;
        session
            .advance_with_slice_clock(ms(20), &mut io::sink(), || {
                chunks += 1;
                if chunks <= 20 {
                    Duration::ZERO
                } else {
                    ms(100)
                }
            })
            .unwrap();
        assert_eq!(
            session.picture_copies, 1,
            "200 retraces need only the final core-to-Picture copy"
        );
        assert_eq!(session.shared_picture_copies, 1, "one shared publication");
        assert_eq!(session.machine().now(), Ticks(20_000));
    }
}

#[test]
fn fix_round_synchronous_latest_picture_needs_no_shared_pixel_copy() {
    for frame_stops in [false, true] {
        let mut session = session(&format!(
            "unemu-test-core 1\nclock 1000000\nframe 1000\npicture 4 3\n{}",
            if frame_stops { "frame-stops\n" } else { "" }
        ));
        for slice in 1..=4 {
            session.advance_fully(ms(slice * 20)).unwrap();
        }
        assert!(session.picture().is_some());
        assert_eq!(
            session.picture_copies, 4,
            "one final picture per advance, as before the timeline"
        );
        assert_eq!(
            session.shared_picture_copies, 0,
            "Session::picture needs no Arc buffer"
        );
        let selected = session.take_picture_at(ms(100));
        assert!(matches!(
            selected.picture,
            crate::threaded::PictureUpdate::Replace(_)
        ));
        assert_eq!(selected.virtual_time, None);
        assert_eq!(selected.present_at, None);
        assert_eq!(selected.skipped, 0);
        assert_eq!(
            session.shared_picture_copies, 1,
            "first timeline take opts into shared publication lazily"
        );
    }
}
