// SPDX-License-Identifier: AGPL-3.0-or-later
//! Selection of completed pictures using host time, independent of execution.

use crate::threaded::{PictureUpdate, PublishedPicture};
use std::{collections::VecDeque, time::Duration};
use unemu_core_api::Ticks;

/// A typical 20 ms host slice plus one 60–70 Hz guest frame, with margin.
/// Slower or overloaded hosts may publish late; those frames are due at once.
pub const PRESENTATION_LATENCY: Duration = Duration::from_millis(40);
/// Bounds memory and stale work even when the window stops consuming pictures.
pub const FRAME_QUEUE_CAPACITY: usize = 8;

/// A picture captured at a guest frame boundary, with its host presentation time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPicture {
    pub virtual_time: Ticks,
    /// Elapsed host time in the session's pacing epoch; `None` means immediate.
    pub present_at: Option<Duration>,
    pub picture: PublishedPicture,
}

/// Apply `picture` now and look again at `next_due`, or on the next host event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Presentation {
    /// Operation to apply to the host's cached picture.
    pub picture: PictureUpdate,
    /// Elapsed host time when the next queued picture becomes eligible.
    pub next_due: Option<Duration>,
    /// Guest virtual time of the selected queued picture; `None` for `Keep`,
    /// immediate operations and latest-picture fallbacks.
    pub virtual_time: Option<Ticks>,
    /// Selected queued picture's scheduled elapsed host time, even if late;
    /// `None` for `Keep`, immediate operations and latest-picture fallbacks.
    pub present_at: Option<Duration>,
    /// Queued frames removed without being returned since the previous take,
    /// including overflow, pass-over and invalidation. Saturates at `u32::MAX`.
    /// Every take resets this count, including one returning `Keep`.
    pub skipped: u32,
}

impl Presentation {
    /// Construct a presentation without queued-frame timing or skipped frames.
    pub fn new(picture: PictureUpdate, next_due: Option<Duration>) -> Self {
        Self {
            picture,
            next_due,
            virtual_time: None,
            present_at: None,
            skipped: 0,
        }
    }
}

#[derive(Default)]
pub(crate) struct Timeline {
    pub frames: VecDeque<QueuedPicture>,
    pub generation: u64,
    pub immediate: Option<PictureUpdate>,
    pub skipped: u32,
}

impl Timeline {
    pub fn reset(&mut self) {
        self.discard_frames();
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn discard_frames(&mut self) {
        self.skipped = self.skipped.saturating_add(self.frames.len() as u32);
        self.frames.clear();
    }

    pub fn push(&mut self, frame: QueuedPicture) {
        let Some(deadline) = frame.present_at else {
            self.discard_frames();
            self.immediate = Some(PictureUpdate::Replace(frame.picture));
            return;
        };
        self.frames.push_back(frame);
        if self.frames.len() <= FRAME_QUEUE_CAPACITY {
            return;
        }
        self.skipped = self.skipped.saturating_add(1);
        // The newest deadline minus latency is the producer's presentation
        // frontier. Keep its newest due picture, even when the window is late.
        let frontier = deadline.saturating_sub(PRESENTATION_LATENCY);
        if self.frames[1].present_at.is_some_and(|due| due <= frontier) {
            self.frames.pop_front();
            return;
        }
        // High speeds can fill the queue before any picture is due. Thin the
        // densest interior interval, preserving the next deadline and newest
        // picture instead of repeatedly evicting every picture before its turn.
        let index = (1..self.frames.len() - 1)
            .min_by_key(|&index| {
                self.frames[index + 1]
                    .present_at
                    .unwrap()
                    .saturating_sub(self.frames[index - 1].present_at.unwrap())
            })
            .unwrap();
        self.frames.remove(index);
    }

    pub fn take_at(&mut self, now: Duration) -> Presentation {
        let mut presentation =
            Presentation::new(self.immediate.take().unwrap_or(PictureUpdate::Keep), None);
        while self
            .frames
            .front()
            .is_some_and(|frame| frame.present_at.is_none_or(|instant| instant <= now))
        {
            let frame = self.frames.pop_front().unwrap();
            if presentation.virtual_time.is_some() {
                self.skipped = self.skipped.saturating_add(1);
            }
            presentation.virtual_time = Some(frame.virtual_time);
            presentation.present_at = frame.present_at;
            presentation.picture = PictureUpdate::Replace(frame.picture);
        }
        presentation.next_due = self.frames.front().and_then(|frame| frame.present_at);
        presentation.skipped = std::mem::take(&mut self.skipped);
        presentation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(millis: u64) -> QueuedPicture {
        QueuedPicture {
            virtual_time: Ticks(millis * 1_000),
            present_at: Some(Duration::from_millis(millis)),
            picture: PublishedPicture {
                width: 1,
                height: 1,
                pixels: vec![0].into(),
                aspect: (1, 1),
                serial: 1,
                visible: unemu_core_api::FrameArea::new(0, 0, 1, 1),
            },
        }
    }

    #[test]
    fn selected_frame_reports_its_timing_and_only_unreturned_due_frames() {
        let mut timeline = Timeline::default();
        for millis in [10, 20, 30, 40] {
            timeline.push(frame(millis));
        }
        let selected = timeline.take_at(Duration::from_millis(30));
        assert_eq!(selected.virtual_time, Some(Ticks(30_000)));
        assert_eq!(selected.present_at, Some(Duration::from_millis(30)));
        assert_eq!(selected.next_due, Some(Duration::from_millis(40)));
        assert_eq!(selected.skipped, 2);
        let pending = timeline.take_at(Duration::from_millis(35));
        assert_eq!(pending.picture, PictureUpdate::Keep);
        assert_eq!(pending.virtual_time, None);
        assert_eq!(pending.present_at, None);
        assert_eq!(pending.next_due, Some(Duration::from_millis(40)));
        assert_eq!(pending.skipped, 0);
        let last = timeline.take_at(Duration::from_millis(40));
        assert_eq!(last.virtual_time, Some(Ticks(40_000)));
        assert_eq!(last.present_at, Some(Duration::from_millis(40)));
        assert_eq!(last.skipped, 0);
    }

    #[test]
    fn overflow_counts_front_eviction_and_interior_thinning_once_per_take() {
        for spacing in [1, 100] {
            let mut timeline = Timeline::default();
            for index in 1..=10 {
                timeline.push(frame(index * spacing));
            }
            let pending = timeline.take_at(Duration::ZERO);
            assert_eq!(pending.picture, PictureUpdate::Keep);
            assert_eq!(pending.skipped, 2);
            let selected = timeline.take_at(Duration::MAX);
            assert_eq!(selected.virtual_time, Some(Ticks(10 * spacing * 1_000)));
            assert_eq!(
                selected.present_at,
                Some(Duration::from_millis(10 * spacing))
            );
            assert_eq!(selected.skipped, 7);
            assert_eq!(timeline.take_at(Duration::MAX).skipped, 0);
        }
    }

    #[test]
    fn immediate_operations_have_no_timing_and_count_discarded_frames() {
        let mut timeline = Timeline::default();
        timeline.push(frame(10));
        timeline.push(frame(20));
        let mut immediate = frame(30);
        immediate.present_at = None;
        timeline.push(immediate.clone());
        let selected = timeline.take_at(Duration::ZERO);
        assert_eq!(selected.picture, PictureUpdate::Replace(immediate.picture));
        assert_eq!(selected.virtual_time, None);
        assert_eq!(selected.present_at, None);
        assert_eq!(selected.skipped, 2);

        timeline.push(frame(40));
        timeline.reset();
        timeline.immediate = Some(PictureUpdate::Clear);
        let cleared = timeline.take_at(Duration::MAX);
        assert_eq!(cleared.picture, PictureUpdate::Clear);
        assert_eq!(cleared.virtual_time, None);
        assert_eq!(cleared.present_at, None);
        assert_eq!(cleared.skipped, 1);
        assert_eq!(timeline.take_at(Duration::MAX).skipped, 0);
    }

    #[test]
    fn presentation_constructor_leaves_diagnostics_empty() {
        let presentation = Presentation::new(PictureUpdate::Clear, Some(Duration::from_secs(1)));
        assert_eq!(presentation.picture, PictureUpdate::Clear);
        assert_eq!(presentation.next_due, Some(Duration::from_secs(1)));
        assert_eq!(presentation.virtual_time, None);
        assert_eq!(presentation.present_at, None);
        assert_eq!(presentation.skipped, 0);
    }
}
