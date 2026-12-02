# A session on its own host thread

`machine_view::ThreadedSession` runs the existing public `Session` on a
named `emulation` thread. A window forwards commands and presents completed
pictures. It no longer calls `advance` or reads the machine. The worker
chooses emulation deadlines; the window chooses display refresh and picture
presentation deadlines. The synchronous latest-picture API remains available.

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

On a user event, call `take_update()` for the latest snapshot, accumulated
warnings and drive activity. Its `picture` field preserves the existing
latest-picture API for hosts that present each advance immediately:

- `Keep`: retain the cached picture.
- `Replace(PublishedPicture)`: replace it with this completed picture.
- `Clear`: discard it, including any displayed texture. A successful load
  can restore a state from before the first completed picture.

For even presentation, ignore that legacy `picture` field and instead call
`take_picture_at(now)` at each display refresh, with `now` obtained from
`threaded.elapsed()`. It returns `Some(Presentation { picture, next_due, .. })`.
Apply the picture operation above. `next_due` is the elapsed host time at
which the next queued picture becomes eligible, or `None` if no future
picture is queued. A busy publication slot returns `None` immediately:
keep the texture and retry on the next host event or display refresh. Taking
status updates never consumes the timeline, and selecting a timeline picture
never consumes status or diagnostics.

For timing diagnostics, `Presentation::virtual_time` and `present_at` identify
the selected queued picture's guest virtual time and scheduled elapsed host
time, even when selected late. Both are `None` for `Keep`, immediate Replace/Clear
operations and latest-picture fallbacks. `skipped` counts queued frames removed
without being returned since the previous take, including overflow, passing
over older due frames and timeline invalidation. Every take resets the count,
including `Keep`; the count saturates at `u32::MAX`.

With the timeline enabled, machines listing `features.frame_stops` run with
`stop_on_frame` at paced speeds. At every
`Stop::Frame` for the session's display, Session captures the completed
picture with `Machine::now()` and continues toward the same paced target.
Each boundary's host presentation time is its virtual time mapped through
the pacing anchor and effective speed, plus **40 ms**. This covers a typical
20 ms host slice plus a 60–70 Hz guest frame, with a small margin. It is a
fixed host presentation delay, independent of the window's refresh rate.
It does not guarantee timely publication during host stalls or a cadence
slower than this allowance. Late pictures are eligible immediately.

The selector takes the newest picture whose presentation time is at or
before `now`, retaining future pictures. Each queue holds at most **eight**
frames. On overflow, the newest deadline minus the latency marks the producer's
presentation frontier. Older due pictures can be discarded while preserving
the newest due one. If the next picture is still in the future, the queue
thins the densest interior interval, preserving both the next deadline and
the newest picture. Thus even a 400% / 70 Hz producer cannot continually
evict every picture before its presentation time. Memory stays bounded if
the window stops consuming. Thinning can skip intermediate pictures at high
rates; a stalled window may also skip pictures that became due in its absence.

A 70 Hz guest on a 60 Hz window necessarily skips some retraces. The regression
model for 30 fps game content repeats each picture across two or three 70 Hz
retraces: changes occur at retraces 3, 5, 7, 10, 12, 14, and so on. With the
40 ms latency and the tested clock phase, each changed picture appears for
exactly two 60 Hz window refreshes. This models changing game pictures within
a 70 Hz retrace stream, rather than reducing the retrace rate to 30 Hz.

Unlimited speed and held fast-forward run without frame stops and capture
only the final picture of each advance, without a deadline. Cores without
frame stops keep one immediate latest picture per advance. A halt, power-off
or guest error at a frame edge still publishes that final completed picture;
an already captured picture is not queued again. Pause and occlusion discard
timed pictures while retaining the window's current texture. Immediate
Replace/Clear operations are kept separately and survive deadline invalidation,
even when load and pause or a speed change share one command batch. Resume and explicit
resync clear the queue and re-anchor pacing. Speed changes discard old
deadlines and make the latest picture available immediately. Successful
reset discards queued pictures; a running reset retains its pacing anchor,
while a halted reset re-anchors on resume. Successful load discards the old
queue and immediately replaces or clears the picture, with a fresh pacing
anchor. Failed reset or load leaves the queue intact. When catch-up debt is
dropped, the old queue is discarded and new presentation times include the
discarded ticks, moving the timeline to the current host epoch.

`PublishedPicture` shares immutable pixels through `Arc<[u32]>`. Timeline
entries and the legacy publication share those same buffers, without another
pixel copy. Unchanged serial and dimensions reuse pixels while refreshing
aspect and visible-area metadata. A successful load invalidates the reuse
cache because another timeline can reuse a serial for different pixels.

Synchronous `Session::picture()` users retain the previous single core-to-Picture
copy per advance, without allocating shared pixels. Call
`Session::enable_frame_timeline()` before advancing to retain paced boundaries;
ThreadedSession enables it automatically. The first synchronous
`take_picture_at()` also enables it, sharing the latest picture immediately and
capturing boundaries on subsequent advances. Shared pixel buffers are allocated
only for timeline or threaded publication and reused by both receivers.

There is one pending status/latest-picture slot, plus the bounded timeline.
Warnings and drive activity accumulate until taken. Pixel copying and machine
queries happen before taking the slot's mutex; the window uses `try_lock`.
Each publication unlocks before calling `wake`, so its wake can observe the
published data. A retained snapshot allows a panic to publish an error even
if the previous update was already taken.

### Driving a window

Machine-view does not own the window or request its redraws. The host should
request a redraw on its display's refresh cadence (for example, derive the
period from winit's `current_monitor().refresh_rate_millihertz()` and use a
60 Hz fallback when unavailable). Recompute refresh deadlines from an epoch
rather than repeatedly adding a rounded period. On redraw, select the due
picture and paint the cached texture. A publication event should also arrange
a retry, since a picture may already be late.

Use winit's `ControlFlow::WaitUntil` for the earlier of the next display
refresh and the next picture deadline. The latter is a hint to look again;
keep requesting display refreshes even if no frame is queued. The worker's
wake callback must enqueue an event so new pictures can shorten the wait.
For example, the redraw-side selection is:

```rust,ignore
let now = threaded.elapsed();
if let Some(presentation) = threaded.take_picture_at(now) {
    match presentation.picture {
        PictureUpdate::Keep => {}
        PictureUpdate::Replace(picture) => texture.replace(picture),
        PictureUpdate::Clear => texture.clear(),
    }
    next_picture = presentation.next_due;
}
paint_cached_texture();
let deadline = next_picture.map_or(next_refresh, |due| due.min(next_refresh));
event_loop.set_control_flow(ControlFlow::WaitUntil(
    Instant::now() + deadline.saturating_sub(threaded.elapsed()),
));
```

Here `next_refresh` and `next_picture` use the elapsed host epoch returned by
`threaded.elapsed()`. When the timer fires, request a redraw and advance the
refresh deadline if it is due. A synchronous host uses
`Session::take_picture_at(elapsed)` with the same elapsed clock it supplies
to `advance`; `Session::queued_pictures()` exposes waiting boundaries and
presentation times for inspection. `Session::picture()` always remains the
latest completed picture, independent of selection.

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

The worker owns a monotonic clock and the 60 Hz emulation-advance deadline. It
calls `Session::advance_with_slice_clock` with elapsed time and a slice
clock, then waits on the command channel until the next deadline. Commands
interrupt this wait. A stopped, paused or occluded session waits for commands
without polling. Deadlines are computed from the epoch, not by accumulating
rounded frame durations.

Session still chooses virtual targets and at most one-millisecond guest chunks.
Frame stops add observation boundaries within those chunks, without passing
host time to the core.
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
