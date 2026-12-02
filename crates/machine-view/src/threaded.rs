// SPDX-License-Identifier: AGPL-3.0-or-later
//! A dedicated host thread for a session whose machine need not be `Send`.
//!
//! See `docs/threaded-session.md` for adoption, boundary timing and shutdown.

use crate::{
    pacing::{self, Speed},
    pads::PadBindings,
    presentation::{Presentation, Timeline},
    Session,
};
use std::{
    any::Any,
    collections::VecDeque,
    error::Error,
    fmt,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc, Condvar, Mutex, MutexGuard, TryLockError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use unemu_core_api::{DisplayId, MediaAction, Rate, ResetKind, SlotId, Ticks};
use winit::{
    event::{ElementState, MouseButton},
    keyboard::KeyCode,
};

/// Errors are copied on the owning thread; non-`Send` error objects stay there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadError {
    Contract(unemu_core_api::Error),
    Host(String),
    Panic(String),
    Disconnected,
}

impl fmt::Display for ThreadError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Contract(error) => error.fmt(out),
            Self::Host(text) => out.write_str(text),
            Self::Panic(text) => write!(out, "emulation thread panicked: {text}"),
            Self::Disconnected => out.write_str("emulation thread disconnected"),
        }
    }
}

impl Error for ThreadError {}

impl ThreadError {
    fn from_error(error: &(dyn Error + 'static)) -> Self {
        error.downcast_ref::<unemu_core_api::Error>().map_or_else(
            || Self::Host(error.to_string()),
            |error| Self::Contract(error.clone()),
        )
    }

    fn panic(payload: Box<dyn Any + Send>) -> Self {
        let text = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
            })
            .unwrap_or_else(|| "non-text panic payload".to_owned());
        Self::Panic(text)
    }
}

/// A one-shot asynchronous answer. A dropped receiver never stops the worker.
pub type Reply<T> = Sender<Result<T, ThreadError>>;

/// Commands are handled in channel order between advances, at run boundaries.
/// Use [`ThreadedSession::request`] to construct commands that need an answer.
pub enum SessionCommand {
    Key(KeyCode, ElementState),
    GuestKey(KeyCode, ElementState),
    Focus(bool),
    PointerInside(bool),
    PointerAt(Option<(u16, u16)>),
    MouseButton(MouseButton, ElementState),
    MouseMotion(f64, f64),
    ReleasePointer,
    RecapturePointer,
    PadBindings(PadBindings),
    /// Includes insert, next and eject, queued as in `Session::media_events`.
    Media(SlotId, MediaAction),
    ApplyMedia(Reply<()>),
    Reset(ResetKind, Reply<()>),
    ResetHalted(Reply<()>),
    Speed(Speed),
    FastForward(bool),
    Occluded(bool),
    /// Pause releases input and pending audio; resume re-anchors pacing.
    Paused(bool),
    Resync,
    OpenAudio,
    DiscardAudio,
    ToggleMute,
    SaveState(Reply<Vec<u8>>),
    LoadState(Vec<u8>, Reply<()>),
    /// Also acts as a barrier after all earlier commands.
    Snapshot(Reply<SessionSnapshot>),
    Finish,
}

/// Machine queries copied at a completed boundary, without machine references.
#[derive(Clone, Debug)]
pub struct SessionSnapshot {
    pub display: DisplayId,
    pub clock: Rate,
    pub has_audio: bool,
    pub ticks: Ticks,
    pub steps: u64,
    pub elapsed: Duration,
    pub running: bool,
    pub halted: bool,
    pub paused: bool,
    pub occluded: bool,
    pub takes_media: bool,
    pub awaits_reset: bool,
    pub resets: &'static [ResetKind],
    pub saves_state: bool,
    pub state_identity: Option<String>,
    pub selected_speed: Speed,
    pub effective_speed: Speed,
    pub speed_status: String,
    pub pad_bindings: PadBindings,
    pub aims: bool,
    /// The window applies cursor grab/visibility changes; the worker owns no window.
    pub pointer_captured: bool,
    pub audio_status: String,
    pub error: Option<ThreadError>,
    pub finished: bool,
}

/// A finished picture with shared immutable pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedPicture {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<[u32]>,
    pub aspect: (u32, u32),
    pub serial: u64,
    pub visible: unemu_core_api::FrameArea,
}

/// The host applies this operation to its cached picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PictureUpdate {
    Keep,
    Replace(PublishedPicture),
    Clear,
}

/// Latest state and picture, with diagnostics and activity retained until taken.
#[derive(Clone, Debug)]
pub struct SessionUpdate {
    pub snapshot: SessionSnapshot,
    pub picture: PictureUpdate,
    pub slot_activity: Vec<SlotId>,
    pub warnings: String,
}

/// The result of `Session::finish`, including its warnings and untaken diagnostics.
#[derive(Debug)]
pub struct FinishReport {
    pub result: Result<(), ThreadError>,
    pub warnings: String,
}

/// Owns the worker, never the machine. Dropping stops and joins the worker.
pub struct ThreadedSession {
    commands: CommandSender,
    latest: Arc<Mutex<Publication>>,
    worker: Option<JoinHandle<FinishReport>>,
    epoch: Instant,
}

impl ThreadedSession {
    /// Build the machine and session on their owning thread. The factory can
    /// configure speed and audio, and writes construction diagnostics to `warnings`.
    /// Keep `Session::window` unset: the host applies pointer capture on its window.
    /// `wake` should enqueue an event and return promptly; it also signals errors.
    pub fn spawn<F, W>(factory: F, wake: W) -> Result<Self, ThreadError>
    where
        F: FnOnce(&mut Vec<u8>) -> Result<Session, Box<dyn Error>> + Send + 'static,
        W: Fn() + Send + 'static,
    {
        let epoch = Instant::now();
        let mut session = Self::spawn_with_clock(factory, wake, move || HostClock(epoch))?;
        session.epoch = epoch;
        Ok(session)
    }

    fn spawn_with_clock<F, W, C, MakeClock>(
        factory: F,
        wake: W,
        clock: MakeClock,
    ) -> Result<Self, ThreadError>
    where
        F: FnOnce(&mut Vec<u8>) -> Result<Session, Box<dyn Error>> + Send + 'static,
        W: Fn() + Send + 'static,
        C: Clock,
        MakeClock: FnOnce() -> C + Send + 'static,
    {
        let (commands, receiver) = command_channel();
        let (ready, construction) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new(Publication::default()));
        let published = latest.clone();
        let worker = thread::Builder::new()
            .name("emulation".to_owned())
            .spawn(move || {
                let mut warnings = Vec::new();
                set_interactive_qos(&mut warnings);
                let built = catch_unwind(AssertUnwindSafe(|| factory(&mut warnings)));
                let mut session = match built {
                    Ok(Ok(session)) => session,
                    result => {
                        let error = match result {
                            Ok(Err(error)) => ThreadError::from_error(error.as_ref()),
                            Err(payload) => ThreadError::panic(payload),
                            Ok(Ok(_)) => unreachable!(),
                        };
                        let _ = ready.send(Err(error.clone()));
                        return FinishReport {
                            result: Err(error),
                            warnings: text(&warnings),
                        };
                    }
                };
                let result = catch_unwind(AssertUnwindSafe(|| {
                    session.enable_frame_timeline();
                    let mut driver = Driver::new(clock(), &session);
                    driver.publish(&mut session, &published, &mut warnings, false, false);
                    let _ = ready.send(Ok(()));
                    // No lock is held while a host callback runs or the machine advances.
                    wake();
                    driver.run(&mut session, receiver, &published, &mut warnings, &wake)
                }));
                let report = match result {
                    Ok(report) => report,
                    Err(payload) => {
                        let error = ThreadError::panic(payload);
                        publish_error(&published, error.clone());
                        let _ = catch_unwind(AssertUnwindSafe(&wake));
                        if !session.finish_started {
                            let _ =
                                catch_unwind(AssertUnwindSafe(|| session.finish(&mut warnings)));
                        }
                        FinishReport {
                            result: Err(error),
                            warnings: text(&warnings),
                        }
                    }
                };
                match catch_unwind(AssertUnwindSafe(|| drop(session))) {
                    Ok(()) => report,
                    Err(payload) => {
                        let error = ThreadError::panic(payload);
                        publish_error(&published, error.clone());
                        let _ = catch_unwind(AssertUnwindSafe(&wake));
                        FinishReport {
                            result: Err(error),
                            warnings: report.warnings,
                        }
                    }
                }
            })
            .map_err(|error| ThreadError::Host(error.to_string()))?;
        match construction.recv() {
            Ok(Ok(())) => Ok(Self {
                commands,
                latest,
                worker: Some(worker),
                epoch: Instant::now(),
            }),
            result => {
                let joined = worker.join();
                Err(match result {
                    Ok(Err(error)) => error,
                    _ => match joined {
                        Ok(report) => report.result.err().unwrap_or(ThreadError::Disconnected),
                        Err(payload) => ThreadError::panic(payload),
                    },
                })
            }
        }
    }

    /// Enqueue without waiting for execution or presentation.
    pub fn send(&self, command: SessionCommand) -> Result<(), ThreadError> {
        self.commands
            .send(command)
            .map_err(|_| ThreadError::Disconnected)
    }

    /// Return a reply receiver; the window can poll it with `try_recv`.
    pub fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> SessionCommand,
    ) -> Result<Receiver<Result<T, ThreadError>>, ThreadError> {
        let (reply, receiver) = mpsc::channel();
        self.send(command(reply))?;
        Ok(receiver)
    }

    /// Take the latest update without waiting for the producer's lock.
    /// A busy slot is retried on the next host event; the wake callback is a hint.
    pub fn take_update(&self) -> Option<SessionUpdate> {
        match self.latest.try_lock() {
            Ok(mut latest) => latest.update.take(),
            Err(TryLockError::Poisoned(error)) => error.into_inner().update.take(),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Elapsed time in the same host epoch as picture deadlines. A host can
    /// use this at redraw and add a deadline's remaining duration to its own
    /// monotonic instant when scheduling a wake.
    pub fn elapsed(&self) -> Duration {
        self.epoch.elapsed()
    }

    /// Select the newest picture due at `now`, without waiting for the worker.
    /// Use [`Self::elapsed`] for the host time domain. `None` means the slot
    /// is busy: keep the current texture and retry on the next host event or
    /// display refresh. Taking status with [`Self::take_update`] does not
    /// consume timeline pictures; timeline hosts ignore its legacy picture.
    pub fn take_picture_at(&self, now: Duration) -> Option<Presentation> {
        match self.latest.try_lock() {
            Ok(mut latest) => Some(latest.timeline.take_at(now)),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner().timeline.take_at(now)),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Stop, finish once on the worker, and join. This is the explicit blocking path.
    pub fn finish(mut self) -> FinishReport {
        let _ = self.send(SessionCommand::Finish);
        self.join()
    }

    fn join(&mut self) -> FinishReport {
        match self.worker.take().map(JoinHandle::join) {
            Some(Ok(mut report)) => {
                if let Some(update) = lock(&self.latest).update.take() {
                    report.warnings.insert_str(0, &update.warnings);
                }
                report
            }
            Some(Err(payload)) => FinishReport {
                result: Err(ThreadError::panic(payload)),
                warnings: String::new(),
            },
            None => FinishReport {
                result: Ok(()),
                warnings: String::new(),
            },
        }
    }
}

impl Drop for ThreadedSession {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.send(SessionCommand::Finish);
            let _ = self.join();
        }
    }
}

fn publish_error(published: &Mutex<Publication>, error: ThreadError) {
    // A panic may have invalidated machine queries. Preserve the last snapshot.
    let mut slot = lock(published);
    if slot.update.is_none() {
        slot.update = slot.snapshot.clone().map(|snapshot| SessionUpdate {
            snapshot,
            picture: PictureUpdate::Keep,
            slot_activity: Vec::new(),
            warnings: String::new(),
        });
    }
    if let Some(update) = slot.update.as_mut() {
        update.snapshot.error = Some(error);
        update.snapshot.running = false;
        update.snapshot.finished = true;
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[derive(Default)]
struct Publication {
    update: Option<SessionUpdate>,
    snapshot: Option<SessionSnapshot>,
    timeline: Timeline,
}

// Motion can arrive at device rate while a core call is in progress. Coalescing
// at enqueue bounds each adjacent motion burst without losing ordering barriers.
#[derive(Default)]
struct CommandState {
    queue: VecDeque<SessionCommand>,
    disconnected: bool,
}

#[derive(Default)]
struct CommandQueue {
    state: Mutex<CommandState>,
    ready: Condvar,
}

struct CommandSender(Arc<CommandQueue>);
struct CommandReceiver(Arc<CommandQueue>);

fn command_channel() -> (CommandSender, CommandReceiver) {
    let queue = Arc::new(CommandQueue::default());
    (CommandSender(queue.clone()), CommandReceiver(queue))
}

impl CommandSender {
    fn send(&self, command: SessionCommand) -> Result<(), ThreadError> {
        let mut state = lock(&self.0.state);
        if state.disconnected {
            return Err(ThreadError::Disconnected);
        }
        match (state.queue.back_mut(), command) {
            (Some(SessionCommand::MouseMotion(x, y)), SessionCommand::MouseMotion(dx, dy)) => {
                *x += dx;
                *y += dy;
            }
            (Some(SessionCommand::PointerAt(previous)), SessionCommand::PointerAt(position)) => {
                *previous = position;
            }
            (_, command) => state.queue.push_back(command),
        }
        self.0.ready.notify_one();
        Ok(())
    }
}

impl Drop for CommandSender {
    fn drop(&mut self) {
        lock(&self.0.state).disconnected = true;
        self.0.ready.notify_one();
    }
}

impl Drop for CommandReceiver {
    fn drop(&mut self) {
        lock(&self.0.state).disconnected = true;
    }
}

impl CommandReceiver {
    fn try_recv(&self) -> Result<SessionCommand, mpsc::TryRecvError> {
        let mut state = lock(&self.0.state);
        state.queue.pop_front().ok_or(if state.disconnected {
            mpsc::TryRecvError::Disconnected
        } else {
            mpsc::TryRecvError::Empty
        })
    }

    fn recv(&self) -> Result<SessionCommand, mpsc::RecvError> {
        let mut state = lock(&self.0.state);
        loop {
            if let Some(command) = state.queue.pop_front() {
                return Ok(command);
            }
            if state.disconnected {
                return Err(mpsc::RecvError);
            }
            state = self
                .0
                .ready
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<SessionCommand, mpsc::RecvTimeoutError> {
        let started = Instant::now();
        let mut state = lock(&self.0.state);
        loop {
            if let Some(command) = state.queue.pop_front() {
                return Ok(command);
            }
            if state.disconnected {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
            (state, _) = self
                .0
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
}

trait Clock {
    fn now(&self) -> Duration;
    fn spent(&self, start: Duration) -> Duration {
        self.now().saturating_sub(start)
    }
    fn wait(
        &self,
        receiver: &CommandReceiver,
        deadline: Option<Duration>,
    ) -> Option<SessionCommand>;
}

struct HostClock(Instant);
impl Clock for HostClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
    fn wait(
        &self,
        receiver: &CommandReceiver,
        deadline: Option<Duration>,
    ) -> Option<SessionCommand> {
        match deadline {
            Some(deadline) => match receiver.recv_timeout(deadline.saturating_sub(self.now())) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(SessionCommand::Finish),
            },
            None => Some(receiver.recv().unwrap_or(SessionCommand::Finish)),
        }
    }
}

struct Driver<C> {
    clock: C,
    paused: bool,
    occluded: bool,
    error: Option<ThreadError>,
    snapshot: SessionSnapshot,
    picture: Option<PublishedPicture>,
    finish_result: Option<Result<(), ThreadError>>,
    #[cfg(test)]
    picture_copies: usize,
}

impl<C: Clock> Driver<C> {
    fn new(clock: C, session: &Session) -> Self {
        let occluded = session.occluded_since.is_some();
        let snapshot = Self::snapshot(session, clock.now(), false, occluded, None, false);
        Self {
            clock,
            paused: false,
            occluded,
            error: None,
            snapshot,
            picture: None,
            finish_result: None,
            #[cfg(test)]
            picture_copies: 0,
        }
    }

    fn snapshot(
        session: &Session,
        elapsed: Duration,
        paused: bool,
        occluded: bool,
        error: Option<ThreadError>,
        finished: bool,
    ) -> SessionSnapshot {
        SessionSnapshot {
            display: session.display(),
            clock: session.machine().description().clock,
            has_audio: session.machine().description().audio.is_some(),
            ticks: session.machine().now(),
            steps: session.machine().steps(),
            elapsed,
            running: session.running,
            halted: session.halted,
            paused,
            occluded,
            takes_media: session.takes_media(),
            awaits_reset: session.awaits_reset(),
            resets: session.resets(),
            saves_state: session.saves_state(),
            state_identity: session.state_identity(),
            selected_speed: session.pacing.selected(),
            effective_speed: session.pacing.effective(),
            speed_status: session.speed_status(),
            pad_bindings: session.pad_bindings().clone(),
            aims: session.aims(),
            pointer_captured: session.mouse.captured(),
            audio_status: session.audio.status_text().to_owned(),
            error,
            finished,
        }
    }

    fn publish(
        &mut self,
        session: &mut Session,
        latest: &Mutex<Publication>,
        warnings: &mut Vec<u8>,
        picture: bool,
        finished: bool,
    ) {
        self.snapshot = Self::snapshot(
            session,
            self.clock.now(),
            self.paused,
            self.occluded,
            self.error.clone(),
            finished,
        );
        let picture = if picture {
            match session.shared_picture() {
                None => {
                    self.picture = None;
                    PictureUpdate::Clear
                }
                Some(picture) => {
                    #[cfg(test)]
                    if self
                        .picture
                        .as_ref()
                        .is_none_or(|previous| !Arc::ptr_eq(&previous.pixels, &picture.pixels))
                    {
                        self.picture_copies += 1;
                    }
                    self.picture = Some(picture.clone());
                    PictureUpdate::Replace(picture)
                }
            }
        } else {
            PictureUpdate::Keep
        };
        // Move only shared handles while publishing; pixel copies happen above.
        let frames = std::mem::take(&mut session.timeline.frames);
        let skipped = std::mem::take(&mut session.timeline.skipped);
        let generation = session.timeline.generation;
        let immediate = session.timeline.immediate.take();
        let activity = session.take_slot_activity();
        let diagnostic = text(warnings);
        warnings.clear();
        let mut slot = lock(latest);
        if slot.timeline.generation != generation {
            slot.timeline.reset();
            slot.timeline.generation = generation;
        }
        if let Some(immediate) = immediate {
            slot.timeline.discard_frames();
            slot.timeline.immediate = Some(immediate);
        }
        slot.timeline.skipped = slot.timeline.skipped.saturating_add(skipped);
        for frame in frames {
            slot.timeline.push(frame);
        }
        slot.snapshot = Some(self.snapshot.clone());
        if let Some(update) = slot.update.as_mut() {
            update.snapshot = self.snapshot.clone();
            if !matches!(picture, PictureUpdate::Keep) {
                update.picture = picture;
            }
            update.warnings.push_str(&diagnostic);
            for id in activity {
                if !update.slot_activity.contains(&id) {
                    update.slot_activity.push(id);
                }
            }
        } else {
            slot.update = Some(SessionUpdate {
                snapshot: self.snapshot.clone(),
                picture,
                slot_activity: activity,
                warnings: diagnostic,
            });
        }
    }

    fn fail(&mut self, session: &mut Session, error: ThreadError) {
        self.error = Some(error);
        session.host_failed = true;
        session.running = false;
        session.next_paint = None;
    }

    fn run(
        &mut self,
        session: &mut Session,
        receiver: CommandReceiver,
        latest: &Mutex<Publication>,
        warnings: &mut Vec<u8>,
        wake: &impl Fn(),
    ) -> FinishReport {
        session.resync(self.clock.now());
        session.next_paint = (!self.occluded).then(|| self.clock.now());
        let mut pending = None;
        loop {
            let mut changed = false;
            let mut picture = false;
            // Bound a batch so a busy input producer cannot starve emulation.
            for _ in 0..256 {
                let command = pending.take().or_else(|| receiver.try_recv().ok());
                let Some(command) = command else {
                    break;
                };
                changed = true;
                if matches!(command, SessionCommand::Finish) {
                    session.release_pointer();
                    session.audio.discard_pending();
                    let result = self.finish_result.clone().unwrap_or_else(|| {
                        session
                            .finish(warnings)
                            .map_err(|error| ThreadError::from_error(error.as_ref()))
                    });
                    if let Err(error) = &result {
                        self.error = Some(error.clone());
                    }
                    self.publish(session, latest, warnings, picture, true);
                    wake();
                    return FinishReport {
                        result,
                        warnings: String::new(),
                    };
                }
                if self.error.is_some() {
                    self.reject(command);
                    continue;
                }
                picture |= self.command(session, command, warnings);
                if let Some(error) = &session.error {
                    self.fail(session, ThreadError::from_error(error.as_ref()));
                }
            }
            let now = self.clock.now();
            let live = session.running && !self.paused && !self.occluded && self.error.is_none();
            let (advance, deadline) = pacing::wake(now, session.next_paint, live);
            session.next_paint = deadline;
            if advance {
                let result = session
                    .advance_with_slice_clock(now, warnings, || self.clock.spent(now))
                    .map_err(|error| ThreadError::from_error(error.as_ref()));
                if session.finish_started && self.finish_result.is_none() {
                    self.finish_result = Some(result.clone());
                }
                if let Err(error) = result {
                    self.fail(session, error);
                } else if let Some(error) = &session.error {
                    self.fail(session, ThreadError::from_error(error.as_ref()));
                }
                picture = true;
                changed = true;
            }
            if changed {
                self.publish(session, latest, warnings, picture, false);
                wake();
            }
            pending = self.clock.wait(
                &receiver,
                if live && self.error.is_none() && session.running {
                    session.next_paint
                } else {
                    None
                },
            );
        }
    }

    fn reject(&self, command: SessionCommand) {
        let error = self.error.clone().unwrap_or(ThreadError::Disconnected);
        match command {
            SessionCommand::ApplyMedia(reply)
            | SessionCommand::Reset(_, reply)
            | SessionCommand::ResetHalted(reply)
            | SessionCommand::LoadState(_, reply) => {
                let _ = reply.send(Err(error));
            }
            SessionCommand::SaveState(reply) => {
                let _ = reply.send(Err(error));
            }
            SessionCommand::Snapshot(reply) => {
                let mut snapshot = self.snapshot.clone();
                snapshot.error = Some(error);
                snapshot.running = false;
                let _ = reply.send(Ok(snapshot));
            }
            _ => {}
        }
    }

    fn command(
        &mut self,
        session: &mut Session,
        command: SessionCommand,
        warnings: &mut Vec<u8>,
    ) -> bool {
        use SessionCommand::*;
        let now = self.clock.now();
        match command {
            Key(key, state) => session.key_event(key, state),
            GuestKey(key, state) => session.guest_key(key, state),
            Focus(focused) => session.focus_changed(focused),
            PointerInside(inside) => session.mouse.pointer_inside(inside),
            PointerAt(position) => session.pointer_at(position),
            MouseButton(button, state) => session.mouse_button(button, state),
            MouseMotion(dx, dy) => session.mouse_motion(dx, dy),
            ReleasePointer => session.release_pointer(),
            RecapturePointer => session.recapture_pointer(),
            PadBindings(bindings) => session.set_pad_bindings(bindings),
            Media(slot, action) => session.media_events.push((slot, action)),
            ApplyMedia(reply) => {
                let _ = reply.send(session.apply_media_events().map_err(ThreadError::Contract));
            }
            Reset(kind, reply) => {
                let result = session
                    .reset(kind, now, warnings)
                    .map_err(ThreadError::Contract);
                if result.is_ok() {
                    session.next_paint = Some(now);
                }
                let _ = reply.send(result);
            }
            ResetHalted(reply) => {
                let was_halted = session.awaits_reset();
                let result = session
                    .reset_halted(warnings)
                    .map_err(|error| ThreadError::from_error(error.as_ref()));
                if result.is_ok() && was_halted {
                    session.resync(now);
                    session.next_paint = Some(now);
                }
                let _ = reply.send(result);
            }
            Speed(speed) => session.select_speed(speed, now),
            FastForward(held) => session.hold_fast_forward(held, now),
            Occluded(occluded) => {
                self.occluded = occluded;
                session.occlusion_changed(self.paused || self.occluded, now);
            }
            Paused(paused) => {
                self.paused = paused;
                if paused {
                    session.focus_changed(false);
                    session.audio.discard_pending();
                }
                session.occlusion_changed(self.paused || self.occluded, now);
            }
            Resync => session.resync(now),
            OpenAudio => session.audio.open(warnings),
            DiscardAudio => session.audio.discard_pending(),
            ToggleMute => session.audio.toggle_mute(),
            SaveState(reply) => {
                let mut bytes = Vec::new();
                let result = session
                    .save_state(&mut bytes)
                    .map(|()| bytes)
                    .map_err(ThreadError::Contract);
                let _ = reply.send(result);
            }
            LoadState(bytes, reply) => {
                let result = session
                    .load_state(&mut bytes.as_slice(), now)
                    .map_err(ThreadError::Contract);
                let loaded = result.is_ok();
                if loaded {
                    // A loaded timeline can reuse a serial for different pixels.
                    self.picture = None;
                    session.next_paint =
                        (!self.paused && !self.occluded && session.running).then_some(now);
                }
                let _ = reply.send(result);
                return loaded;
            }
            Snapshot(reply) => {
                let _ = reply.send(Ok(Self::snapshot(
                    session,
                    now,
                    self.paused,
                    self.occluded,
                    self.error.clone(),
                    false,
                )));
            }
            Finish => {}
        }
        false
    }
}

#[cfg(target_os = "macos")]
fn set_interactive_qos(warnings: &mut Vec<u8>) {
    use std::io::Write;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(
            class: std::ffi::c_uint,
            relative_priority: std::ffi::c_int,
        ) -> std::ffi::c_int;
    }
    // Darwin's sys/qos.h defines this class. QoS changes scheduling, never guest time.
    const QOS_CLASS_USER_INTERACTIVE: std::ffi::c_uint = 0x21;
    // SAFETY: this changes only the calling thread, with a valid class and priority.
    let result = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
    if result != 0 {
        let _ = writeln!(warnings, "cannot set emulation thread QoS: {result}");
    }
}

#[cfg(not(target_os = "macos"))]
fn set_interactive_qos(_: &mut Vec<u8>) {}

#[cfg(test)]
mod tests;
