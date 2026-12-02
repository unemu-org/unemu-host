// SPDX-License-Identifier: AGPL-3.0-or-later
//! Deterministic host-thread tests over the local scripted core.

use super::*;
use std::{
    io::{Read, Write},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};
use unemu_core_api::{
    test_support::{MemoryContent, MemoryStorage, ScriptedMachine},
    Content, ContentSource, Core, CreateRequest, DisplayId, Error as CoreError, ErrorKind,
    Finished, Frame, InputEvent, Key, KeyState, Machine, MachineDescription, Message, NewMedium,
    OfferedContent, Outputs, PadControl, PortId, RunLimit, SlotState, Status, Stop,
};
use unemu_test_core::TestCore;
use winit::event::ElementState::{Pressed, Released};

const TIMEOUT: Duration = Duration::from_secs(5);
const SCRIPT: &str = "unemu-test-core 1\nclock 1000000\nframe 1000\npicture 4 3\nkeyboard 0\nresets soft,hard\nsaved-state\necho-input\n";

struct Source(Vec<u8>);
impl ContentSource for Source {
    fn open(&self, _: &[u8; 32], _: u64) -> Result<Content, CoreError> {
        Ok(Content::Bytes(self.0.clone()))
    }
}

fn scripted(script: &str) -> Box<dyn Machine> {
    let content = MemoryContent::new(script.as_bytes().to_vec());
    let identified = TestCore
        .identify(&OfferedContent::new(
            "test.utc",
            [0; 32],
            script.len() as u64,
            &content,
        ))
        .unwrap()
        .unwrap();
    TestCore
        .create(&CreateRequest::new(
            identified.platform,
            identified.config.as_document(),
            &Source(script.as_bytes().to_vec()),
            Rc::new(MemoryStorage::new()),
        ))
        .unwrap()
}

#[derive(Clone, Debug, PartialEq)]
enum Call {
    Created(thread::ThreadId),
    Input(InputEvent),
    Media(SlotId, MediaAction),
    Reset(ResetKind),
    Save,
    Load,
    Finish,
    Dropped(thread::ThreadId),
}

struct Observed {
    machine: Box<dyn Machine>,
    calls: Arc<Mutex<Vec<Call>>>,
    panic_run: bool,
    fail_finish: bool,
    panic_finish: bool,
    finish_attempted: bool,
    run_gate: Option<(Sender<()>, Receiver<()>)>,
    game_pixels: Option<[u32; 12]>,
    metadata: Arc<AtomicU64>,
    audio_frames: Arc<AtomicU64>,
}

impl Observed {
    fn new(script: &str, calls: Arc<Mutex<Vec<Call>>>) -> Self {
        lock(&calls).push(Call::Created(thread::current().id()));
        Self {
            machine: scripted(script),
            calls,
            panic_run: false,
            fail_finish: false,
            panic_finish: false,
            finish_attempted: false,
            run_gate: None,
            game_pixels: None,
            metadata: Arc::default(),
            audio_frames: Arc::default(),
        }
    }
    fn record(&self, call: Call) {
        lock(&self.calls).push(call);
    }
}
impl Drop for Observed {
    fn drop(&mut self) {
        self.record(Call::Dropped(thread::current().id()));
    }
}
impl Machine for Observed {
    fn description(&self) -> &MachineDescription {
        self.machine.description()
    }
    fn now(&self) -> Ticks {
        self.machine.now()
    }
    fn steps(&self) -> u64 {
        self.machine.steps()
    }
    fn status(&self) -> Status {
        if self.finish_attempted && (self.fail_finish || self.panic_finish) {
            Status::Failed
        } else {
            self.machine.status()
        }
    }
    fn run(&mut self, limit: RunLimit) -> Result<Stop, CoreError> {
        assert!(!self.panic_run, "scripted run panic");
        if let Some((entered, release)) = self.run_gate.take() {
            entered.send(()).unwrap();
            release.recv_timeout(TIMEOUT).unwrap();
        }
        self.machine.run(limit)
    }
    fn frame(&mut self, display: DisplayId) -> Result<Frame<'_>, CoreError> {
        let retraces = self.machine.now().0 / 6_000;
        let mut frame = self.machine.frame(display)?;
        if let Some(pixels) = &mut self.game_pixels {
            let game = retraces * 3 / 7;
            pixels.fill(game as u32);
            frame.pixels = pixels;
            frame.serial = game + 1;
        }
        if self.metadata.load(Ordering::SeqCst) != 0 {
            frame.aspect = (16, 9);
            frame.visible = unemu_core_api::FrameArea::new(1, 0, 2, 2);
        }
        Ok(frame)
    }
    fn drain_audio(&mut self, out: &mut Vec<[i16; 2]>) -> Result<(), CoreError> {
        let before = out.len();
        let result = self.machine.drain_audio(out);
        self.audio_frames
            .fetch_add((out.len() - before) as u64, Ordering::SeqCst);
        result
    }
    fn set_outputs(&mut self, outputs: Outputs) {
        self.machine.set_outputs(outputs);
    }
    fn input(&mut self, event: InputEvent) -> Result<(), CoreError> {
        self.record(Call::Input(event.clone()));
        self.machine.input(event)
    }
    fn slot_states(&mut self) -> Vec<SlotState> {
        self.machine.slot_states()
    }
    fn add_medium(&mut self, slot: SlotId, medium: NewMedium<'_>) -> Result<usize, CoreError> {
        self.machine.add_medium(slot, medium)
    }
    fn change_medium(&mut self, slot: SlotId, action: MediaAction) -> Result<(), CoreError> {
        self.record(Call::Media(slot, action));
        self.machine.change_medium(slot, action)
    }
    fn reset(&mut self, kind: ResetKind) -> Result<(), CoreError> {
        self.record(Call::Reset(kind));
        self.machine.reset(kind)
    }
    fn state_identity(&self) -> Option<String> {
        self.machine.state_identity()
    }
    fn save_state(&mut self, out: &mut dyn Write) -> Result<(), CoreError> {
        self.record(Call::Save);
        self.machine.save_state(out)
    }
    fn load_state(&mut self, input: &mut dyn Read) -> Result<(), CoreError> {
        self.record(Call::Load);
        self.machine.load_state(input)
    }
    fn finish(&mut self) -> Result<Finished, CoreError> {
        self.record(Call::Finish);
        if self.finish_attempted {
            return Err(CoreError::new(ErrorKind::Usage, "finish already started"));
        }
        self.finish_attempted = true;
        assert!(!self.panic_finish, "scripted finish panic");
        if self.fail_finish {
            return Err(CoreError::new(
                ErrorKind::Storage,
                "scripted finish failure",
            ));
        }
        self.machine
            .finish()
            .map(|finished| finished.with_warnings(vec!["scripted finish warning".to_owned()]))
    }
    fn drain_messages(&mut self, out: &mut Vec<Message>) {
        self.machine.drain_messages(out);
    }
}

struct ManualClock {
    now: Arc<AtomicU64>,
    waits: Sender<Option<Duration>>,
    spent: AtomicU64,
    slice_step: Arc<AtomicU64>,
}
impl Clock for ManualClock {
    fn now(&self) -> Duration {
        Duration::from_nanos(self.now.load(Ordering::SeqCst))
    }
    fn spent(&self, _: Duration) -> Duration {
        Duration::from_millis(
            self.spent
                .fetch_add(self.slice_step.load(Ordering::SeqCst), Ordering::SeqCst),
        )
    }
    fn wait(
        &self,
        receiver: &CommandReceiver,
        deadline: Option<Duration>,
    ) -> Option<SessionCommand> {
        self.spent.store(0, Ordering::SeqCst);
        self.waits.send(deadline).unwrap();
        Some(receiver.recv().unwrap_or(SessionCommand::Finish))
    }
}

struct Harness {
    session: ThreadedSession,
    now: Arc<AtomicU64>,
    waits: Receiver<Option<Duration>>,
    wakes: Receiver<()>,
    slice_step: Arc<AtomicU64>,
}
impl Harness {
    fn new(
        factory: impl FnOnce(&mut Vec<u8>) -> Result<Session, Box<dyn Error>> + Send + 'static,
    ) -> Self {
        let now = Arc::new(AtomicU64::new(0));
        let worker_now = now.clone();
        let slice_step = Arc::new(AtomicU64::new(0));
        let worker_step = slice_step.clone();
        let (waits, waiting) = mpsc::channel();
        let (wakes, woken) = mpsc::channel();
        let session = ThreadedSession::spawn_with_clock(
            factory,
            move || {
                let _ = wakes.send(());
            },
            move || ManualClock {
                now: worker_now,
                waits,
                spent: AtomicU64::new(0),
                slice_step: worker_step,
            },
        )
        .unwrap();
        waiting.recv_timeout(TIMEOUT).unwrap();
        while woken.try_recv().is_ok() {}
        Self {
            session,
            now,
            waits: waiting,
            wakes: woken,
            slice_step,
        }
    }
    fn script(script: &str) -> Self {
        let script = script.to_owned();
        Self::new(move |warnings| Session::new(scripted(&script), DisplayId(0), warnings))
    }
    fn advance(&self, millis: u64) -> SessionUpdate {
        self.now.store(millis * 1_000_000, Ordering::SeqCst);
        self.session
            .send(SessionCommand::Snapshot(mpsc::channel().0))
            .unwrap();
        self.waits.recv_timeout(TIMEOUT).unwrap();
        self.session.take_update().unwrap()
    }
    fn command(&self, command: SessionCommand) {
        self.session.send(command).unwrap();
        self.waits.recv_timeout(TIMEOUT).unwrap();
    }
    fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> SessionCommand,
    ) -> Result<T, ThreadError> {
        let receiver = self.session.request(command).unwrap();
        let reply = receiver.recv_timeout(TIMEOUT).unwrap();
        self.waits.recv_timeout(TIMEOUT).unwrap();
        reply
    }
    fn snapshot(&self) -> SessionSnapshot {
        self.request(SessionCommand::Snapshot).unwrap()
    }
}

#[test]
fn frames_advance_without_window_ticks_and_the_latest_finished_picture_wins() {
    let harness = Harness::script(SCRIPT);
    let initial = harness.session.take_update().unwrap().picture.replacement();
    let first = harness.advance(17);
    let second = harness.advance(34);
    assert_eq!(first.snapshot.ticks, Ticks(17_000));
    assert_eq!(second.snapshot.ticks, Ticks(34_000));
    assert_eq!(first.picture.replacement(), expected_picture(17));
    assert_eq!(second.picture.replacement(), expected_picture(34));
    assert_eq!(initial, expected_picture(0));
    // Leave the slot unread through several publications.
    harness.now.store(51_000_000, Ordering::SeqCst);
    harness.command(SessionCommand::Snapshot(mpsc::channel().0));
    harness.now.store(68_000_000, Ordering::SeqCst);
    harness.command(SessionCommand::Snapshot(mpsc::channel().0));
    let latest = harness.session.take_update().unwrap();
    assert_eq!(latest.snapshot.ticks, Ticks(68_000));
    assert_eq!(latest.picture.replacement(), expected_picture(68));
    assert!(harness.session.take_update().is_none());
    harness.session.finish().result.unwrap();
}

#[test]
fn pacing_preserves_speed_catch_up_debt_pause_and_occlusion() {
    for (speed, ratio) in [
        (Speed::Normal, 1),
        (Speed::Double, 2),
        (Speed::Quadruple, 4),
    ] {
        let harness = Harness::script(SCRIPT);
        harness.command(SessionCommand::Speed(speed));
        // Each slice has a finite injected budget; catch-up can continue at later paints.
        for millis in (17..=170).step_by(17) {
            harness.advance(millis);
        }
        assert_eq!(harness.snapshot().ticks, Ticks(170_000 * ratio));
        let before = harness.snapshot().ticks.0;
        let after = harness.advance(5000).snapshot.ticks.0;
        assert_eq!(after - before, 50_000 * ratio);
        // At fixed host time a second wake cannot create another guest-time target.
        harness.command(SessionCommand::Snapshot(mpsc::channel().0));
        assert_eq!(harness.snapshot().ticks.0, after);
        let after = harness.advance(5017).snapshot.ticks.0;
        assert_eq!(after - before, 67_000 * ratio);
        harness.command(SessionCommand::Paused(true));
        assert_eq!(harness.advance(6000).snapshot.ticks.0, after);
        harness.command(SessionCommand::Occluded(true));
        harness.command(SessionCommand::Paused(false));
        assert_eq!(harness.advance(7000).snapshot.ticks.0, after);
        harness.command(SessionCommand::Occluded(false));
        assert_eq!(harness.snapshot().ticks.0, after);
        assert_eq!(
            harness.advance(7017).snapshot.ticks.0,
            after + 17_000 * ratio
        );
        harness.session.finish().result.unwrap();
    }
}

#[test]
fn unlimited_and_held_fast_forward_end_at_the_injected_slice_deadline() {
    let harness = Harness::script(SCRIPT);
    harness.slice_step.store(1, Ordering::SeqCst);
    harness.command(SessionCommand::Speed(Speed::Unlimited));
    let update = harness.advance(17);
    assert!(update.snapshot.steps > 0);
    assert!(update.snapshot.steps < 20_000);
    harness.command(SessionCommand::Speed(Speed::Double));
    harness.command(SessionCommand::FastForward(true));
    assert_eq!(harness.snapshot().effective_speed, Speed::Unlimited);
    harness.command(SessionCommand::FastForward(false));
    assert_eq!(harness.snapshot().effective_speed, Speed::Double);
    harness.command(SessionCommand::Resync);
    harness.session.finish().result.unwrap();
}

#[test]
fn commands_and_replies_preserve_order_and_non_send_machine_thread_affinity() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let worker_calls = calls.clone();
    let harness = Harness::new(move |warnings| {
        Session::new(
            Box::new(Observed::new(SCRIPT, worker_calls)),
            DisplayId(0),
            warnings,
        )
    });
    harness.command(SessionCommand::Key(KeyCode::KeyA, Pressed));
    harness.command(SessionCommand::GuestKey(KeyCode::KeyA, Released));
    let saved = harness.request(SessionCommand::SaveState).unwrap();
    harness
        .request(|reply| SessionCommand::Reset(ResetKind::Soft, reply))
        .unwrap();
    harness
        .request(|reply| SessionCommand::Reset(ResetKind::Hard, reply))
        .unwrap();
    harness
        .request(|reply| SessionCommand::LoadState(saved, reply))
        .unwrap();
    assert_eq!(
        lock(&calls)[1..7],
        [
            Call::Input(InputEvent::key(PortId(0), Key::A, KeyState::Pressed)),
            Call::Input(InputEvent::key(PortId(0), Key::A, KeyState::Released)),
            Call::Save,
            Call::Reset(ResetKind::Soft),
            Call::Reset(ResetKind::Hard),
            Call::Load,
        ]
    );
    let snapshot = harness.snapshot();
    assert!(snapshot.takes_media && snapshot.saves_state && snapshot.state_identity.is_some());
    assert_eq!(snapshot.resets, &[ResetKind::Soft, ResetKind::Hard]);
    let bad = harness
        .request(|reply| SessionCommand::LoadState(vec![1, 2, 3], reply))
        .unwrap_err();
    assert!(matches!(
        bad,
        ThreadError::Contract(CoreError {
            kind: ErrorKind::State,
            ..
        })
    ));
    let report = harness.session.finish();
    report.result.unwrap();
    assert!(report.warnings.contains("scripted finish warning"));
    let calls = lock(&calls);
    let Call::Created(created) = calls[0] else {
        panic!("missing creation");
    };
    assert_ne!(created, thread::current().id());
    assert_eq!(calls.last(), Some(&Call::Dropped(created)));
    assert_eq!(
        calls.iter().filter(|call| **call == Call::Finish).count(),
        1
    );
}

#[test]
fn media_queue_insert_next_eject_and_activity_survive_frame_coalescing() {
    let script = format!("{SCRIPT}media-changes\nslot 0 floppy removable test\nmedium 0 test {} 0 First\nmedium 0 test {} 0 Second\n", "00".repeat(32), "11".repeat(32));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let worker_calls = calls.clone();
    let harness = Harness::new(move |warnings| {
        Session::new(
            Box::new(Observed::new(&script, worker_calls)),
            DisplayId(0),
            warnings,
        )
    });
    harness.command(SessionCommand::Media(SlotId(0), MediaAction::Insert(0)));
    harness.command(SessionCommand::Media(SlotId(0), MediaAction::Next));
    harness.command(SessionCommand::Media(SlotId(0), MediaAction::Eject));
    assert_eq!(lock(&calls).len(), 1);
    harness.request(SessionCommand::ApplyMedia).unwrap();
    harness.command(SessionCommand::Snapshot(mpsc::channel().0));
    let update = harness.session.take_update().unwrap();
    assert_eq!(update.slot_activity, [SlotId(0)]);
    assert_eq!(
        lock(&calls)[1..],
        [
            Call::Media(SlotId(0), MediaAction::Insert(0)),
            Call::Media(SlotId(0), MediaAction::Next),
            Call::Media(SlotId(0), MediaAction::Eject)
        ]
    );
    harness.session.finish().result.unwrap();
}

#[test]
fn pad_bindings_release_held_controls_and_focus_releases_input() {
    let harness = Harness::script("unemu-test-core 1\nclock 1000000\npad 0 a,b\necho-input\n");
    harness.command(SessionCommand::Key(KeyCode::KeyX, Pressed));
    let mut bindings = PadBindings::empty();
    bindings.bind(0, PadControl::B, Key::X);
    harness.command(SessionCommand::PadBindings(bindings.clone()));
    harness.command(SessionCommand::Key(KeyCode::KeyX, Pressed));
    harness.command(SessionCommand::Focus(false));
    let update = harness.advance(17);
    let echoed: Vec<_> = update
        .warnings
        .lines()
        .filter(|line| line.starts_with("input at "))
        .collect();
    assert_eq!(echoed.len(), 4);
    for (line, event) in echoed.iter().zip([
        InputEvent::pad(PortId(0), PadControl::A, true),
        InputEvent::pad(PortId(0), PadControl::A, false),
        InputEvent::pad(PortId(0), PadControl::B, true),
        InputEvent::ReleaseAll,
    ]) {
        assert!(line.ends_with(&format!("{event:?}")));
    }
    assert_eq!(update.snapshot.pad_bindings, bindings);
    harness.session.finish().result.unwrap();
}

#[test]
fn pointer_commands_keep_window_work_outside_the_worker() {
    let harness = Harness::script("unemu-test-core 1\nclock 1000000\npointer 1 3\necho-input\n");
    harness.command(SessionCommand::PointerInside(true));
    harness.command(SessionCommand::MouseButton(MouseButton::Left, Pressed));
    assert!(harness.snapshot().pointer_captured);
    harness.command(SessionCommand::MouseMotion(3.0, -2.0));
    harness.command(SessionCommand::MouseButton(MouseButton::Left, Released));
    harness.command(SessionCommand::ReleasePointer);
    assert!(!harness.snapshot().pointer_captured);
    harness.command(SessionCommand::RecapturePointer);
    assert!(harness.snapshot().pointer_captured);
    harness.command(SessionCommand::Focus(false));
    assert!(!harness.snapshot().pointer_captured);
    harness.session.finish().result.unwrap();
    let aimed = Harness::script("unemu-test-core 1\nclock 1000000\nabsolute 1 1\necho-input\n");
    assert!(aimed.snapshot().aims);
    aimed.command(SessionCommand::PointerAt(Some((123, 456))));
    aimed.command(SessionCommand::PointerAt(None));
    let update = aimed.advance(17);
    assert!(update.warnings.contains("123"));
    aimed.session.finish().result.unwrap();
}

#[test]
fn halted_reset_reanchors_after_the_wait() {
    let harness = Harness::script(&format!("{SCRIPT}at 1000 halt\n"));
    let halted = harness.advance(17);
    assert!(halted.snapshot.awaits_reset && halted.snapshot.takes_media);
    harness.advance(5000);
    harness.request(SessionCommand::ResetHalted).unwrap();
    assert!(!harness.snapshot().awaits_reset);
    let resumed = harness.advance(5017);
    assert_eq!(resumed.snapshot.ticks, Ticks(18_000));
    harness.session.finish().result.unwrap();
}

#[test]
fn drop_joins_and_finish_failure_and_warnings_are_returned_once() {
    for explicit in [false, true] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let worker_calls = calls.clone();
        let harness = Harness::new(move |warnings| {
            let mut observed = Observed::new(SCRIPT, worker_calls);
            observed.fail_finish = true;
            Session::new(Box::new(observed), DisplayId(0), warnings)
        });
        if explicit {
            let report = harness.session.finish();
            assert!(matches!(
                report.result,
                Err(ThreadError::Contract(CoreError {
                    kind: ErrorKind::Storage,
                    ..
                }))
            ));
        } else {
            drop(harness.session);
        }
        let calls = lock(&calls);
        assert!(matches!(calls.last(), Some(Call::Dropped(_))));
        assert_eq!(
            calls.iter().filter(|call| **call == Call::Finish).count(),
            1
        );
    }
}

#[test]
fn advance_guest_and_host_errors_reach_the_window_and_stop_execution() {
    for event in ["fail guest failure", "fail-content content failure"] {
        let harness = Harness::script(&format!("{SCRIPT}at 1000 {event}\n"));
        let update = harness.advance(17);
        assert!(!update.snapshot.running);
        assert!(update.snapshot.error.is_some());
        assert!(harness.request(SessionCommand::SaveState).is_err());
        assert!(harness.snapshot().error.is_some());
        assert_eq!(harness.advance(5000).snapshot.ticks, Ticks(1000));
        let _ = harness.session.finish();
    }
}

#[test]
fn panic_is_published_even_after_the_window_took_the_previous_update() {
    let harness = Harness::new(|warnings| {
        let mut observed = Observed::new(SCRIPT, Arc::default());
        observed.panic_run = true;
        Session::new(Box::new(observed), DisplayId(0), warnings)
    });
    harness.session.take_update().unwrap();
    harness.now.store(17_000_000, Ordering::SeqCst);
    harness
        .session
        .send(SessionCommand::Snapshot(mpsc::channel().0))
        .unwrap();
    harness.wakes.recv_timeout(TIMEOUT).unwrap();
    let update = harness.session.take_update().unwrap();
    assert!(
        matches!(update.snapshot.error, Some(ThreadError::Panic(ref text)) if text.contains("scripted run panic"))
    );
    assert!(matches!(
        harness.session.finish().result,
        Err(ThreadError::Panic(_))
    ));
}

#[test]
fn construction_errors_and_panics_return_from_spawn_without_a_machine_crossing_threads() {
    for panics in [false, true] {
        let result = ThreadedSession::spawn(
            move |_| {
                assert!(!panics, "factory panic");
                Err(Box::new(CoreError::new(
                    ErrorKind::Content,
                    "factory failure",
                )))
            },
            || {},
        );
        match result {
            Err(ThreadError::Panic(_)) if panics => {}
            Err(ThreadError::Contract(error)) if !panics => {
                assert_eq!(error.kind, ErrorKind::Content)
            }
            _ => panic!("unexpected construction result"),
        }
    }
}

#[test]
fn audio_is_drained_on_the_worker_without_opening_a_host_device() {
    let frames = Arc::new(AtomicU64::new(0));
    let worker_frames = frames.clone();
    let harness = Harness::new(move |warnings| {
        let mut observed = Observed::new(
            "unemu-test-core 1\nclock 1000000\nsound 48000 1000\n",
            Arc::default(),
        );
        observed.audio_frames = worker_frames;
        let session = Session::<dyn Machine>::new(Box::new(observed), DisplayId(0), warnings)?;
        session.audio.configure_for_test(48_000);
        session.audio.activate_for_test();
        Ok(session)
    });
    harness.advance(17);
    assert_eq!(frames.load(Ordering::SeqCst), 816);
    harness.command(SessionCommand::ToggleMute);
    harness.advance(34);
    assert_eq!(frames.load(Ordering::SeqCst), 816);
    harness.command(SessionCommand::ToggleMute);
    harness.command(SessionCommand::DiscardAudio);
    harness.advance(51);
    assert_eq!(frames.load(Ordering::SeqCst), 1632);
    harness.session.finish().result.unwrap();
}

#[test]
fn a_window_that_only_takes_pictures_does_not_drive_execution() {
    struct AutoClock {
        now: AtomicU64,
        remaining: AtomicU64,
    }
    impl Clock for AutoClock {
        fn now(&self) -> Duration {
            Duration::from_nanos(self.now.load(Ordering::SeqCst))
        }
        fn spent(&self, _: Duration) -> Duration {
            Duration::ZERO
        }
        fn wait(
            &self,
            receiver: &CommandReceiver,
            deadline: Option<Duration>,
        ) -> Option<SessionCommand> {
            if self
                .remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                self.now
                    .store(deadline.unwrap().as_nanos() as u64, Ordering::SeqCst);
                None
            } else {
                Some(receiver.recv().unwrap_or(SessionCommand::Finish))
            }
        }
    }
    let (wake, wakes) = mpsc::channel();
    let session = ThreadedSession::spawn_with_clock(
        |warnings| Session::new(scripted(SCRIPT), DisplayId(0), warnings),
        move || {
            let _ = wake.send(());
        },
        || AutoClock {
            now: AtomicU64::new(0),
            remaining: AtomicU64::new(4),
        },
    )
    .unwrap();
    let mut latest = None;
    for _ in 0..6 {
        wakes.recv_timeout(TIMEOUT).unwrap();
        if let Some(update) = session.take_update() {
            latest = Some(update);
        }
    }
    let latest = latest.unwrap();
    assert_eq!(latest.snapshot.ticks, Ticks(66_666));
    assert!(latest.picture.replacement().serial > 0);
    session.finish().result.unwrap();
}

#[test]
fn taking_an_update_never_waits_for_a_busy_producer() {
    let harness = Harness::script(SCRIPT);
    let producer = lock(&harness.session.latest);
    assert!(harness.session.take_update().is_none());
    drop(producer);
    assert!(harness.session.take_update().is_some());
    harness.session.finish().result.unwrap();
}

#[test]
fn opening_refused_audio_reports_a_warning_and_keeps_emulation_running() {
    let harness = Harness::new(|warnings| {
        let mut session = Session::new(scripted(SCRIPT), DisplayId(0), warnings)?;
        session.audio.refuse_device("scripted device refusal");
        Ok(session)
    });
    harness.command(SessionCommand::OpenAudio);
    let update = harness.advance(17);
    assert!(update.warnings.contains("scripted device refusal"));
    assert!(update.snapshot.running);
    assert!(update.snapshot.error.is_none());
    harness.session.finish().result.unwrap();
}

impl PictureUpdate {
    fn replacement(self) -> PublishedPicture {
        match self {
            Self::Replace(picture) => picture,
            other => panic!("expected replacement, got {other:?}"),
        }
    }
}

fn expected_picture(millis: u64) -> PublishedPicture {
    let mut session = Session::new(scripted(SCRIPT), DisplayId(0), &mut Vec::new()).unwrap();
    session.resync(Duration::ZERO);
    for step in (17..=millis).step_by(17) {
        session.advance_fully(Duration::from_millis(step)).unwrap();
    }
    // The first worker advance also observes the initial picture at zero.
    if millis == 0 {
        session.advance_fully(Duration::ZERO).unwrap();
    }
    let picture = session.picture().unwrap();
    PublishedPicture {
        width: picture.width,
        height: picture.height,
        pixels: Arc::from(picture.pixels.as_slice()),
        aspect: picture.aspect,
        serial: picture.serial,
        visible: picture.visible,
    }
}

// Each wait is observed before the test releases either commands or a deadline.
// This also permits a complete backlog to be queued before the worker sees it.
enum Permit {
    Commands,
    Deadline,
}

struct GatedClock {
    now: Arc<AtomicU64>,
    waiting: Sender<Option<Duration>>,
    permits: Receiver<Permit>,
}
impl Clock for GatedClock {
    fn now(&self) -> Duration {
        Duration::from_nanos(self.now.load(Ordering::SeqCst))
    }
    fn spent(&self, _: Duration) -> Duration {
        Duration::ZERO
    }
    fn wait(
        &self,
        receiver: &CommandReceiver,
        deadline: Option<Duration>,
    ) -> Option<SessionCommand> {
        self.waiting.send(deadline).unwrap();
        match self.permits.recv().unwrap() {
            Permit::Commands => Some(receiver.recv().unwrap_or(SessionCommand::Finish)),
            Permit::Deadline => {
                self.now.store(
                    deadline
                        .expect("driver must schedule an autonomous advance")
                        .as_nanos() as u64,
                    Ordering::SeqCst,
                );
                None
            }
        }
    }
}
struct GatedHarness {
    session: Option<ThreadedSession>,
    permits: Sender<Permit>,
    waits: Receiver<Option<Duration>>,
    wakes: Receiver<()>,
    deadline: Option<Duration>,
}
impl GatedHarness {
    fn new(
        factory: impl FnOnce(&mut Vec<u8>) -> Result<Session, Box<dyn Error>> + Send + 'static,
    ) -> Self {
        let (permits, allowed) = mpsc::channel();
        let (waiting, waits) = mpsc::channel();
        let (wake, wakes) = mpsc::channel();
        let session = ThreadedSession::spawn_with_clock(
            factory,
            move || {
                let _ = wake.send(());
            },
            move || GatedClock {
                now: Arc::default(),
                waiting,
                permits: allowed,
            },
        )
        .unwrap();
        let deadline = waits.recv_timeout(TIMEOUT).unwrap();
        Self {
            session: Some(session),
            permits,
            waits,
            wakes,
            deadline,
        }
    }
    fn session(&self) -> &ThreadedSession {
        self.session.as_ref().unwrap()
    }
    fn step(&mut self, permit: Permit) {
        self.permits.send(permit).unwrap();
        self.deadline = self.waits.recv_timeout(TIMEOUT).unwrap();
    }
    fn command(&mut self, command: SessionCommand) {
        self.session().send(command).unwrap();
        self.step(Permit::Commands);
    }
    fn finish(mut self) -> FinishReport {
        self.permits.send(Permit::Commands).unwrap();
        self.session.take().unwrap().finish()
    }
}
impl Drop for GatedHarness {
    fn drop(&mut self) {
        // Allow teardown to drain a backlog even when an assertion failed.
        for _ in 0..8 {
            let _ = self.permits.send(Permit::Commands);
        }
    }
}

#[test]
fn load_ready_after_halt_restores_autonomous_deadlines_and_orders_immediate_input() {
    for stopped in [None, Some(false), Some(true)] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let worker_calls = calls.clone();
        let mut harness = GatedHarness::new(move |warnings| {
            Session::new(
                Box::new(Observed::new(
                    &format!("{SCRIPT}at 20000 halt\n"),
                    worker_calls,
                )),
                DisplayId(0),
                warnings,
            )
        });
        let saved = harness
            .session()
            .request(SessionCommand::SaveState)
            .unwrap();
        harness.step(Permit::Commands);
        let saved = saved.recv_timeout(TIMEOUT).unwrap().unwrap();
        harness.step(Permit::Deadline);
        harness.step(Permit::Deadline);
        assert!(harness.session().take_update().unwrap().snapshot.halted);
        assert_eq!(harness.deadline, None);
        // Observe the halted machine once more so pacing retires its last deadline.
        harness.command(SessionCommand::Snapshot(mpsc::channel().0));
        if let Some(occluded) = stopped {
            harness.command(if occluded {
                SessionCommand::Occluded(true)
            } else {
                SessionCommand::Paused(true)
            });
        }
        let loaded = harness
            .session()
            .request(|reply| SessionCommand::LoadState(saved, reply))
            .unwrap();
        harness
            .session()
            .send(SessionCommand::Key(KeyCode::KeyA, Pressed))
            .unwrap();
        harness.step(Permit::Commands);
        loaded.recv_timeout(TIMEOUT).unwrap().unwrap();
        assert!(harness.session().take_update().unwrap().snapshot.running);
        if let Some(occluded) = stopped {
            assert_eq!(harness.deadline, None);
            harness.command(if occluded {
                SessionCommand::Occluded(false)
            } else {
                SessionCommand::Paused(false)
            });
        }
        assert!(harness.deadline.is_some(), "load must restore a deadline");
        harness.step(Permit::Deadline);
        let update = harness.session().take_update().unwrap();
        assert!(update.snapshot.ticks.0 > 0);
        assert!(update.warnings.contains("Pressed"));
        harness.finish().result.unwrap();
        let calls = lock(&calls);
        let load = calls.iter().position(|call| *call == Call::Load).unwrap();
        let key = calls
            .iter()
            .position(|call| {
                *call == Call::Input(InputEvent::key(PortId(0), Key::A, KeyState::Pressed))
            })
            .unwrap();
        assert!(load < key);
    }
}

#[test]
fn load_before_the_first_picture_clears_displayed_and_pending_pictures() {
    for take_before_load in [false, true] {
        let mut harness = GatedHarness::new(|warnings| {
            Session::new(
                Box::new(
                    ScriptedMachine::new(Rc::new(MemoryStorage::new())).without_initial_picture(),
                ),
                DisplayId(0),
                warnings,
            )
        });
        let saved = harness
            .session()
            .request(SessionCommand::SaveState)
            .unwrap();
        harness.step(Permit::Commands);
        let saved = saved.recv_timeout(TIMEOUT).unwrap().unwrap();
        harness.step(Permit::Deadline);
        if take_before_load {
            assert!(matches!(
                harness.session().take_update().unwrap().picture,
                PictureUpdate::Replace(_)
            ));
        }
        harness.command(SessionCommand::Paused(true));
        let loaded = harness
            .session()
            .request(|reply| SessionCommand::LoadState(saved, reply))
            .unwrap();
        harness.step(Permit::Commands);
        loaded.recv_timeout(TIMEOUT).unwrap().unwrap();
        let update = harness.session().take_update().unwrap();
        assert_eq!(update.picture, PictureUpdate::Clear);
        assert_eq!(update.snapshot.ticks, Ticks(0));
        assert!(update.snapshot.running && update.snapshot.paused);
        assert_eq!(harness.deadline, None);
        harness.command(SessionCommand::Paused(false));
        harness.step(Permit::Deadline);
        assert!(matches!(
            harness.session().take_update().unwrap().picture,
            PictureUpdate::Replace(_)
        ));
        harness.finish().result.unwrap();
    }
}

#[test]
fn automatic_finish_error_is_preserved_and_never_retried_by_finish_or_drop() {
    for explicit in [false, true] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let worker_calls = calls.clone();
        let harness = Harness::new(move |warnings| {
            let mut observed = Observed::new(&format!("{SCRIPT}at 1000 power-off\n"), worker_calls);
            observed.fail_finish = true;
            Session::new(Box::new(observed), DisplayId(0), warnings)
        });
        let first = harness.advance(17).snapshot.error.unwrap();
        assert!(matches!(&first, ThreadError::Contract(error) if error.kind == ErrorKind::Storage));
        if explicit {
            assert_eq!(harness.session.finish().result, Err(first));
        } else {
            drop(harness.session);
        }
        assert_eq!(
            lock(&calls)
                .iter()
                .filter(|call| **call == Call::Finish)
                .count(),
            1
        );
    }
}

#[test]
fn automatic_finish_panic_is_published_and_never_retried() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let worker_calls = calls.clone();
    let harness = Harness::new(move |warnings| {
        let mut observed = Observed::new(&format!("{SCRIPT}at 1000 power-off\n"), worker_calls);
        observed.panic_finish = true;
        Session::new(Box::new(observed), DisplayId(0), warnings)
    });
    harness.session.take_update();
    harness.now.store(17_000_000, Ordering::SeqCst);
    harness
        .session
        .send(SessionCommand::Snapshot(mpsc::channel().0))
        .unwrap();
    harness.wakes.recv_timeout(TIMEOUT).unwrap();
    let error = harness
        .session
        .take_update()
        .unwrap()
        .snapshot
        .error
        .unwrap();
    assert!(matches!(&error, ThreadError::Panic(text) if text.contains("scripted finish panic")));
    assert_eq!(harness.session.finish().result, Err(error));
    assert_eq!(
        lock(&calls)
            .iter()
            .filter(|call| **call == Call::Finish)
            .count(),
        1
    );
}

#[test]
fn unchanged_pixels_are_shared_while_metadata_is_refreshed() {
    let metadata = Arc::new(AtomicU64::new(0));
    let mut observed = Observed::new(SCRIPT, Arc::default());
    observed.metadata = metadata.clone();
    let mut session = Session::new(
        Box::new(observed) as Box<dyn Machine>,
        DisplayId(0),
        &mut Vec::new(),
    )
    .unwrap();
    let (waiting, _) = mpsc::channel();
    let mut driver = Driver::new(
        ManualClock {
            now: Arc::default(),
            waits: waiting,
            spent: AtomicU64::new(0),
            slice_step: Arc::default(),
        },
        &session,
    );
    let publication = Mutex::new(Publication::default());
    session.advance_fully(Duration::ZERO).unwrap();
    driver.publish(&mut session, &publication, &mut Vec::new(), true, false);
    let before = lock(&publication)
        .update
        .take()
        .unwrap()
        .picture
        .replacement();
    metadata.store(1, Ordering::SeqCst);
    session.advance_fully(Duration::ZERO).unwrap();
    driver.publish(&mut session, &publication, &mut Vec::new(), true, false);
    let after = lock(&publication)
        .update
        .take()
        .unwrap()
        .picture
        .replacement();
    assert!(Arc::ptr_eq(&before.pixels, &after.pixels));
    assert_eq!(driver.picture_copies, 1);
    assert_eq!(after.serial, before.serial);
    assert_eq!(after.aspect, (16, 9));
    assert_eq!(after.visible, unemu_core_api::FrameArea::new(1, 0, 2, 2));
}

#[test]
fn initially_occluded_session_has_no_deadline_or_idle_publications() {
    let mut harness = GatedHarness::new(|warnings| {
        let mut session = Session::new(scripted(SCRIPT), DisplayId(0), warnings)?;
        session.occlusion_changed(true, Duration::ZERO);
        Ok(session)
    });
    assert_eq!(harness.deadline, None);
    let initial = harness.session().take_update().unwrap();
    assert!(initial.snapshot.occluded);
    assert_eq!(initial.snapshot.ticks, Ticks(0));
    // Only the startup publication wakes the host before an incoming command.
    assert_eq!(harness.wakes.try_iter().count(), 1);
    assert!(harness.session().take_update().is_none());
    harness.command(SessionCommand::Occluded(false));
    assert!(harness.deadline.is_some());
    harness.step(Permit::Deadline);
    assert!(harness.session().take_update().unwrap().snapshot.ticks.0 > 0);
    harness.finish().result.unwrap();
}

#[test]
fn motion_coalesces_only_adjacent_commands_and_preserves_every_boundary() {
    let (sender, receiver) = command_channel();
    let mut boundaries = vec![
        SessionCommand::Key(KeyCode::KeyA, Pressed),
        SessionCommand::GuestKey(KeyCode::KeyA, Released),
        SessionCommand::MouseButton(MouseButton::Left, Released),
        SessionCommand::Reset(ResetKind::Soft, mpsc::channel().0),
        SessionCommand::LoadState(vec![], mpsc::channel().0),
        SessionCommand::Media(SlotId(0), MediaAction::Eject),
        SessionCommand::Finish,
    ];
    let count = boundaries.len();
    for boundary in boundaries.drain(..) {
        sender.send(SessionCommand::MouseMotion(1.0, -2.0)).unwrap();
        sender.send(SessionCommand::MouseMotion(3.0, -4.0)).unwrap();
        sender.send(boundary).unwrap();
        sender
            .send(SessionCommand::PointerAt(Some((1, 2))))
            .unwrap();
        sender.send(SessionCommand::PointerAt(None)).unwrap();
        sender
            .send(SessionCommand::PointerAt(Some((3, 4))))
            .unwrap();
    }
    assert_eq!(lock(&receiver.0.state).queue.len(), count * 3);
    for index in 0..count {
        assert!(matches!(
            receiver.try_recv().unwrap(),
            SessionCommand::MouseMotion(4.0, -6.0)
        ));
        let boundary = receiver.try_recv().unwrap();
        assert!(match index {
            0 => matches!(boundary, SessionCommand::Key(_, Pressed)),
            1 => matches!(boundary, SessionCommand::GuestKey(_, Released)),
            2 => matches!(boundary, SessionCommand::MouseButton(_, Released)),
            3 => matches!(boundary, SessionCommand::Reset(..)),
            4 => matches!(boundary, SessionCommand::LoadState(..)),
            5 => matches!(boundary, SessionCommand::Media(..)),
            6 => matches!(boundary, SessionCommand::Finish),
            _ => unreachable!(),
        });
        assert!(matches!(
            receiver.try_recv().unwrap(),
            SessionCommand::PointerAt(Some((3, 4)))
        ));
    }
}

#[test]
fn command_backlog_yields_to_advance_at_the_batch_limit_without_losing_releases() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let worker_calls = calls.clone();
    let mut harness = GatedHarness::new(move |warnings| {
        Session::new(
            Box::new(Observed::new(SCRIPT, worker_calls)),
            DisplayId(0),
            warnings,
        )
    });
    for _ in 0..300 {
        harness
            .session()
            .send(SessionCommand::GuestKey(KeyCode::KeyA, Pressed))
            .unwrap();
        harness
            .session()
            .send(SessionCommand::GuestKey(KeyCode::KeyA, Released))
            .unwrap();
    }
    harness.step(Permit::Deadline);
    let first = harness.session().take_update().unwrap();
    assert!(first.snapshot.ticks.0 > 0);
    assert_eq!(
        lock(&calls)
            .iter()
            .filter(|call| matches!(call, Call::Input(_)))
            .count(),
        256
    );
    harness.step(Permit::Commands);
    harness.step(Permit::Commands);
    harness.finish().result.unwrap();
    let inputs: Vec<_> = lock(&calls)
        .iter()
        .filter_map(|call| match call {
            Call::Input(event) => Some(event.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(inputs.len(), 600);
    for pair in inputs.as_chunks::<2>().0 {
        assert_eq!(
            pair,
            &[
                InputEvent::key(PortId(0), Key::A, KeyState::Pressed),
                InputEvent::key(PortId(0), Key::A, KeyState::Released)
            ]
        );
    }
}

#[test]
fn input_sent_during_advance_is_applied_at_the_next_boundary() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let worker_calls = calls.clone();
    let (entered, running) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let harness = Harness::new(move |warnings| {
        let mut observed = Observed::new(SCRIPT, worker_calls);
        observed.run_gate = Some((entered, proceed));
        Session::new(Box::new(observed), DisplayId(0), warnings)
    });
    harness.now.store(17_000_000, Ordering::SeqCst);
    harness
        .session
        .send(SessionCommand::Snapshot(mpsc::channel().0))
        .unwrap();
    running.recv_timeout(TIMEOUT).unwrap();
    harness
        .session
        .send(SessionCommand::GuestKey(KeyCode::KeyA, Pressed))
        .unwrap();
    assert!(!lock(&calls)
        .iter()
        .any(|call| matches!(call, Call::Input(_))));
    release.send(()).unwrap();
    harness.waits.recv_timeout(TIMEOUT).unwrap();
    harness.waits.recv_timeout(TIMEOUT).unwrap();
    let before = harness.session.take_update().unwrap();
    assert_eq!(before.snapshot.ticks, Ticks(17_000));
    assert!(!before.warnings.contains("Pressed"));
    assert!(lock(&calls)
        .iter()
        .any(|call| matches!(call, Call::Input(_))));
    let after = harness.advance(34);
    assert!(after.warnings.contains("Pressed"));
    harness.session.finish().result.unwrap();
}

#[test]
fn frame_timeline_window_selects_due_pictures_and_shares_legacy_pixels() {
    let harness = Harness::script(
        "unemu-test-core 1\nclock 1000000\nframe 10000\npicture 16 16\nframe-stops\n",
    );
    let legacy = harness.advance(40).picture.replacement();
    let pending = harness
        .session
        .take_picture_at(Duration::from_millis(49))
        .unwrap();
    assert_eq!(pending.picture, PictureUpdate::Keep);
    assert_eq!(pending.next_due, Some(Duration::from_millis(50)));
    assert_eq!(pending.virtual_time, None);
    assert_eq!(pending.present_at, None);
    assert_eq!(pending.skipped, 0);
    let first = harness
        .session
        .take_picture_at(Duration::from_millis(50))
        .unwrap();
    assert_eq!(first.picture.replacement().serial, 2);
    assert_eq!(first.next_due, Some(Duration::from_millis(60)));
    assert_eq!(first.virtual_time, Some(Ticks(10_000)));
    assert_eq!(first.present_at, Some(Duration::from_millis(50)));
    assert_eq!(first.skipped, 0);
    let newest = harness
        .session
        .take_picture_at(Duration::from_millis(80))
        .unwrap();
    let newest_picture = newest.picture.replacement();
    assert_eq!(newest_picture.serial, 5);
    assert!(Arc::ptr_eq(&legacy.pixels, &newest_picture.pixels));
    assert_eq!(newest.next_due, None);
    assert_eq!(newest.virtual_time, Some(Ticks(40_000)));
    assert_eq!(newest.present_at, Some(Duration::from_millis(80)));
    assert_eq!(newest.skipped, 2);
    assert_eq!(
        harness
            .session
            .take_picture_at(Duration::from_millis(81))
            .unwrap()
            .picture,
        PictureUpdate::Keep
    );
    // The slot cannot make the window wait, even if its producer owns the lock.
    let _guard = lock(&harness.session.latest);
    assert!(harness.session.take_picture_at(Duration::MAX).is_none());
}

#[test]
fn frame_timeline_late_publication_is_due_immediately() {
    let harness = Harness::script("unemu-test-core 1\nclock 1000000\nframe 10000\nframe-stops\n");
    harness.advance(20);
    let late = harness
        .session
        .take_picture_at(Duration::from_millis(200))
        .unwrap();
    assert_eq!(late.picture.replacement().serial, 3);
    assert_eq!(late.next_due, None);
    assert_eq!(late.virtual_time, Some(Ticks(20_000)));
    assert_eq!(late.present_at, Some(Duration::from_millis(60)));
    assert_eq!(late.skipped, 1);
}

#[test]
fn frame_timeline_skip_counts_survive_publication_and_status_takes() {
    let harness = Harness::script("unemu-test-core 1\nclock 1000000\nframe 100\nframe-stops\n");
    harness.advance(20);
    harness.advance(40);
    let selected = harness.session.take_picture_at(Duration::MAX).unwrap();
    assert_eq!(selected.virtual_time, Some(Ticks(40_000)));
    assert_eq!(selected.present_at, Some(Duration::from_millis(80)));
    assert_eq!(selected.picture.replacement().serial, 401);
    assert_eq!(selected.skipped, 399);
    assert_eq!(
        harness
            .session
            .take_picture_at(Duration::MAX)
            .unwrap()
            .skipped,
        0
    );
}

#[test]
fn frame_timeline_latest_picture_fallback_has_no_timing() {
    let harness = Harness::script("unemu-test-core 1\nclock 1000000\nframe 10000\n");
    harness.advance(20);
    let selected = harness.session.take_picture_at(Duration::MAX).unwrap();
    assert_eq!(selected.picture.replacement().serial, 3);
    assert_eq!(selected.virtual_time, None);
    assert_eq!(selected.present_at, None);
    assert_eq!(selected.next_due, None);
    assert_eq!(selected.skipped, 0);
}

#[test]
fn frame_timeline_pause_occlusion_speed_load_and_reset_invalidate_publication() {
    let harness = Harness::script("unemu-test-core 1\nclock 1000000\nframe 10000\nframe-stops\nresets soft,hard\nsaved-state\n");
    let saved_picture = harness.advance(20).picture.replacement();
    let saved = harness.request(SessionCommand::SaveState).unwrap();
    harness.command(SessionCommand::Paused(true));
    let paused = harness
        .session
        .take_picture_at(Duration::from_secs(1))
        .unwrap();
    assert_eq!(paused.picture, PictureUpdate::Keep);
    assert_eq!(paused.next_due, None);
    assert_eq!(paused.skipped, 2);
    harness.command(SessionCommand::Occluded(true));
    harness.command(SessionCommand::Paused(false));
    assert_eq!(harness.snapshot().ticks, Ticks(20_000));
    harness.command(SessionCommand::Occluded(false));
    harness.advance(40);
    harness.command(SessionCommand::Speed(Speed::Unlimited));
    let fast = harness
        .session
        .take_picture_at(Duration::from_millis(40))
        .unwrap();
    assert!(matches!(fast.picture, PictureUpdate::Replace(_)));
    assert_eq!(fast.next_due, None);
    assert_eq!(fast.virtual_time, None);
    assert_eq!(fast.present_at, None);
    assert_eq!(fast.skipped, 2);
    harness.command(SessionCommand::Speed(Speed::Normal));
    harness
        .request(|reply| SessionCommand::LoadState(saved, reply))
        .unwrap();
    let loaded = harness
        .session
        .take_picture_at(Duration::from_millis(40))
        .unwrap();
    assert_eq!(loaded.picture.replacement().pixels, saved_picture.pixels);
    assert_eq!(loaded.next_due, None);
    harness.advance(60);
    harness
        .request(|reply| SessionCommand::Reset(ResetKind::Soft, reply))
        .unwrap();
    let reset = harness
        .session
        .take_picture_at(Duration::from_secs(1))
        .unwrap();
    assert_eq!(reset.picture, PictureUpdate::Keep);
    assert_eq!(reset.next_due, None);
}

#[test]
fn fix_round_quadruple_seventy_hertz_keeps_changing_on_a_sixty_hertz_window() {
    let harness =
        Harness::script("unemu-test-core 1\nclock 420000\nframe 6000\npicture 4 3\nframe-stops\n");
    harness.command(SessionCommand::Speed(Speed::Quadruple));
    harness.session.take_picture_at(Duration::ZERO).unwrap();
    let mut previous = 1;
    for refresh in 1..=180u64 {
        let now = Duration::from_nanos((refresh * 1_000_000_000).div_ceil(60));
        harness.now.store(now.as_nanos() as u64, Ordering::SeqCst);
        harness.command(SessionCommand::Snapshot(mpsc::channel().0));
        let selected = harness.session.take_picture_at(now).unwrap();
        if refresh > 4 {
            let next = selected.picture.replacement().serial;
            assert!(next > previous, "picture froze at refresh {refresh}");
            previous = next;
        }
    }
    harness.session.finish().result.unwrap();
}

fn batched_load_then_invalidate(clear: bool, one_batch: bool) {
    let script =
        "unemu-test-core 1\nclock 1000000\nframe 10000\npicture 4 3\nframe-stops\nsaved-state\n";
    let mut harness = GatedHarness::new(move |warnings| {
        let machine = if clear {
            Box::new(ScriptedMachine::new(Rc::new(MemoryStorage::new())).without_initial_picture())
                as Box<dyn Machine>
        } else {
            scripted(script)
        };
        Session::new(machine, DisplayId(0), warnings)
    });
    let saved = harness
        .session()
        .request(SessionCommand::SaveState)
        .unwrap();
    harness.step(Permit::Commands);
    let empty = saved.recv_timeout(TIMEOUT).unwrap().unwrap();
    harness.step(Permit::Deadline);
    let saved = harness
        .session()
        .request(SessionCommand::SaveState)
        .unwrap();
    harness.step(Permit::Commands);
    let pictured = saved.recv_timeout(TIMEOUT).unwrap().unwrap();
    let original = harness
        .session()
        .take_update()
        .unwrap()
        .picture
        .replacement();
    harness.step(Permit::Deadline);
    harness.session().take_picture_at(Duration::MAX).unwrap();
    let loaded = harness
        .session()
        .request(|reply| SessionCommand::LoadState(if clear { empty } else { pictured }, reply))
        .unwrap();
    if !one_batch {
        harness.step(Permit::Commands);
    }
    harness
        .session()
        .send(if clear {
            SessionCommand::Speed(Speed::Double)
        } else {
            SessionCommand::Paused(true)
        })
        .unwrap();
    harness.step(Permit::Commands);
    loaded.recv_timeout(TIMEOUT).unwrap().unwrap();
    let selected = harness
        .session()
        .take_picture_at(Duration::from_millis(40))
        .unwrap();
    if clear {
        assert_eq!(selected.picture, PictureUpdate::Clear);
    } else {
        assert_eq!(selected.picture.replacement().pixels, original.pixels);
    }
    assert_eq!(selected.next_due, None);
    assert_eq!(selected.virtual_time, None);
    assert_eq!(selected.present_at, None);
    harness.finish().result.unwrap();
}

#[test]
fn fix_round_batched_load_and_pause_preserves_replace() {
    for one_batch in [true, false] {
        batched_load_then_invalidate(false, one_batch);
    }
}
#[test]
fn fix_round_batched_empty_load_and_speed_preserves_clear() {
    for one_batch in [true, false] {
        batched_load_then_invalidate(true, one_batch);
    }
}

#[test]
fn fix_round_seventy_hertz_retraces_with_thirty_game_pictures_on_sixty_hertz_window() {
    let harness = Harness::new(|warnings| {
        let mut machine = Observed::new(
            "unemu-test-core 1\nclock 420000\nframe 6000\npicture 4 3\nframe-stops\n",
            Arc::default(),
        );
        machine.game_pixels = Some([0; 12]);
        Session::new(Box::new(machine), DisplayId(0), warnings)
    });
    let mut shown = 0;
    let mut pictures = Vec::new();
    for refresh in 1..=180u64 {
        let now = Duration::from_nanos((refresh * 1_000_000_000).div_ceil(60));
        harness.now.store(now.as_nanos() as u64, Ordering::SeqCst);
        harness.command(SessionCommand::Snapshot(mpsc::channel().0));
        let presentation = harness.session.take_picture_at(now).unwrap();
        if let PictureUpdate::Replace(picture) = presentation.picture {
            shown = u64::from(picture.pixels[0]);
            assert!(picture
                .pixels
                .iter()
                .all(|&pixel| u64::from(pixel) == shown));
        }
        let retrace = now
            .saturating_sub(crate::presentation::PRESENTATION_LATENCY)
            .as_nanos()
            * 70
            / 1_000_000_000;
        assert_eq!(u128::from(shown), retrace * 3 / 7, "refresh {refresh}");
        pictures.push(shown);
    }
    for game in 1..=85 {
        let duration = pictures.iter().filter(|&&picture| picture == game).count();
        assert_eq!(
            duration, 2,
            "every changed picture occupies two refreshes: {game}"
        );
    }
    let durations: Vec<_> = (1..=12)
        .map(|game| pictures.iter().filter(|&&picture| picture == game).count())
        .collect();
    assert_eq!(durations, [2; 12]);
    harness.session.finish().result.unwrap();
}
