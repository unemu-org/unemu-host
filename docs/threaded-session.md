# A session on its own host thread

`machine_view::ThreadedSession` runs the existing public `Session` on a
named `emulation` thread. A window forwards commands and presents completed
pictures. It no longer calls `advance`, reads the machine, or chooses a
wake deadline. The synchronous `Session` API and its behavior are unchanged.

## Ownership and startup

`ThreadedSession::spawn(factory, wake)` accepts a `Send + 'static` factory
that receives a diagnostic byte buffer and returns `Result<Session,
Box<dyn Error>>`. Build the machine **inside** this closure, then construct
and configure its session there. Capture configuration or content identifiers,
not an already constructed machine. Neither `Machine` nor `Session` needs
`Send`; the machine, its storage handles, audio producer and session are
created, used, finished and dropped on the emulation thread. Construction
errors and panics return through `spawn` after joining the failed worker.

For example, with a host-provided `create_machine` function and a winit
user-event proxy:

```rust,ignore
use machine_view::{Session, ThreadedSession};
use machine_view::pacing::Speed;
use machine_view::threaded::SessionCommand;
use std::time::Duration;

let threaded = ThreadedSession::spawn(
    move |warnings| {
        let machine = create_machine(configuration)?;
        let display = machine.description().displays[0].id;
        let mut session = Session::new(machine, display, warnings)?;
        session.select_speed(Speed::Normal, Duration::ZERO);
        Ok(session)
    },
    move || { let _ = proxy.send_event(UserEvent::SessionUpdate); },
)?;
threaded.send(SessionCommand::OpenAudio)?;
```

Keep `Session::window` unset. The worker does not need a window type, and
`wake` only needs to enqueue a host event and return promptly. The host can
start occluded in its factory if it must wait for a surface before running.
The driver preserves that initial occlusion and has no advance deadline until
un-occlusion. A window may open audio later with `OpenAudio`; tests never open a device.

## Commands and replies

`send(SessionCommand)` enqueues without waiting for the worker. Commands
from this handle are processed in FIFO order in batches of at most 256,
so a busy input producer still leaves time to emulate. Adjacent relative
pointer motions are summed at enqueue; adjacent absolute positions retain
only the last position. Every other command is an ordering boundary, including
keys, button presses and releases, media, load, reset and finish. Releases
are never discarded. The queue stays unbounded for these other commands:
they arrive at user rate, and dropping them could leave controls held or
lose a state/media operation. Coalescing at enqueue limits device-rate motion
bursts even while a core call is in progress. The command set is:

| Area | Commands |
| --- | --- |
| Keys and pads | `Key`, `GuestKey`, `Focus`, `PadBindings` |
| Pointer | `PointerInside`, `PointerAt`, `MouseButton`, `MouseMotion`, `ReleasePointer`, `RecapturePointer` |
| Media | `Media(slot, action)` with `Insert`, `Next` or `Eject`; `ApplyMedia` |
| Reset | `Reset(kind, reply)`, `ResetHalted` |
| Pacing | `Speed`, `FastForward`, `Paused`, `Occluded`, `Resync` |
| Audio | `OpenAudio`, `DiscardAudio`, `ToggleMute` |
| State | `SaveState`, `LoadState` |
| Observation and shutdown | `Snapshot`, `Finish` (normally use `finish()`) |

Use `request` for a one-shot reply receiver, and poll that receiver with
`try_recv` from the window. Blocking for a reply is unnecessary during
normal presentation:

```rust,ignore
let save_reply = threaded.request(SessionCommand::SaveState)?;
let load_reply = threaded.request(|reply| SessionCommand::LoadState(bytes, reply))?;
let reset_reply = threaded.request(|reply| SessionCommand::Reset(kind, reply))?;
let query_reply = threaded.request(SessionCommand::Snapshot)?;
```

A save reply owns its bytes; a load command owns its bytes. File I/O belongs
to the host around these calls. Reset, media application and state refusals
return through their reply channels. Dropping a reply receiver is harmless.
`Snapshot` is also an ordering barrier: its answer reflects all earlier
commands, before any advance later in that batch.

Snapshots include `takes_media`, `awaits_reset`, reset kinds, `saves_state`,
`state_identity`, tick and step counters, elapsed host time, selected and
effective speeds, pad bindings, pointer capture, audio status, stopped/error
state and completion. They contain owned data and no machine references.
Drive activity is accumulated in updates until the host takes it.

## Pictures and window work

On a user event, call `take_update()`. It returns an owned update containing
the latest snapshot, a `PictureUpdate`, accumulated warnings and drive
activity. Apply the picture operation to the window's cache:

- `Keep`: retain the cached picture.
- `Replace(PublishedPicture)`: replace it with this completed picture.
- `Clear`: discard it, including any displayed texture. A successful load
  can restore a state from before the first completed picture.

A clear also replaces a picture still pending in the slot. Upload and paint
using serial, dimensions and metadata as with `Session::picture()`.
`PublishedPicture` shares immutable pixels through `Arc<[u32]>`. Publications
with unchanged serial and dimensions reuse those pixels while refreshing
aspect and visible-area metadata. A successful load invalidates the reuse
cache because another timeline can reuse a serial for different pixels.

There is one pending update slot. New completed pictures replace older
pending pictures; warnings and drive activity accumulate instead of being
lost. Slow presentation never queues a backlog of frames. Pixel copying and
machine queries happen before taking the slot's mutex. The window uses
`try_lock`, so `take_update` returns immediately if the slot is busy. A wake
is a hint: the host may also retry on another event. Each publication
unlocks before calling `wake`, so its wake can observe the published data.
A retained snapshot allows a panic to publish an error even if the previous
update was already taken.

Pointer policy remains in Session. Apply changes in `pointer_captured` to
the window's cursor grab and visibility on the window thread. On a failed
grab, send `ReleasePointer`, and withhold further pointer events until that
release has been processed. `PointerInside` supplies the presence gate for
the initial capture click. On resume, forward the current focus with `Focus`;
`Paused(true)` releases held input and discards queued audio. Occlusion and
pause are independent: clearing one cannot resume a session held by the
other. Hosts can retain their existing policy of releasing the pointer and
discarding audio when occluded by sending those commands as well.

## Pacing, sound and determinism

The worker owns a monotonic clock and the 60 Hz presentation deadline. It
calls `Session::advance_with_slice_clock` with elapsed time and a slice
clock, then waits on the command channel until the next deadline. Commands
interrupt this wait. A stopped, paused or occluded session waits for commands
without polling. Deadlines are computed from the epoch, not by accumulating
rounded frame durations.

Session still chooses virtual targets and one-millisecond guest chunks.
Normal, double, quadruple and unlimited speed, held fast-forward, the slice
budget and the 50 ms scaled catch-up cap retain their existing policy.
Debt beyond the cap is discarded once. Resume, load and halted reset
re-anchor pacing so time spent waiting is not caught up. Unlimited mode
ends each advance at its slice-clock budget and still yields between paints.
Unit tests inject both elapsed time and slice measurements without sleeping.

Host time is used only for host pacing. No host duration, scheduling
priority or thread handle enters `Machine::run` or any other core call.
The core remains deterministic for the same sequence of calls and virtual
boundaries. Input arriving during an advance now waits in the command
channel until that advance finishes, then reaches Session between runs.
This is the same kind of input boundary as the synchronous API, but the
exact virtual timestamp can differ: the window and emulation thread are
scheduled independently. Input does not interrupt the middle of a slice
or a core step. Media commands retain Session's queue semantics: pending
media apply before the next run or reset, or on `ApplyMedia`; a snapshot
barrier does not flush that queue. A host recording a deterministic replay
must record the applied virtual boundary, rather than host event time.

Session drains audio at the same run boundaries into its bounded playback
ring. The stream and producer stay on the worker; cpal's callback consumes
completed samples. Audio never paces the machine. Speed muting, user mute,
load/pause discard and recoverable device failure diagnostics retain
Session's behavior.

On macOS the worker calls
`pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0)` before
construction. A small target-gated FFI declaration avoids a new dependency;
the class value comes from Darwin's `sys/qos.h`. Failure is a diagnostic,
not a guest event. Other platforms do nothing. QoS requests host scheduling
priority; it does not promise a particular CPU or eliminate host contention.

## Errors and shutdown

Advance errors and Session's guest/input errors stop further emulation and
appear in the next update's `snapshot.error`. A contract error retains its
kind and diagnostics; other errors carry their text. The worker remains
available for inspection and shutdown, and rejects subsequent mutating
commands with replies when applicable. Panics are caught, published with
a wake, and followed by best-effort finish and worker exit unless finish
already started. This requires
unwinding; a process configured to abort on panic cannot report a panic.

Call `threaded.finish()` on close. It sends `Finish`, finishes the Session
on the worker and joins it. Its `FinishReport` returns the finish result and
finish warnings plus any diagnostics the host has not taken. A failed finish
is returned without retrying it. Automatic finalization inside advance is
tracked too: its first result is retained, and neither shutdown nor panic
cleanup repeats a started finish. Dropping the handle also stops, finishes
and joins; callers needing the result should use `finish` explicitly.
Joining waits for an in-progress core call to return; the contract provides
no way to cancel a core stuck inside `run`.
