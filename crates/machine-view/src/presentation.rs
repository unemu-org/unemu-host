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
    pub picture: PictureUpdate,
    pub next_due: Option<Duration>,
}

#[derive(Default)]
pub(crate) struct Timeline {
    pub frames: VecDeque<QueuedPicture>,
    pub generation: u64,
    pub immediate: Option<PictureUpdate>,
}

impl Timeline {
    pub fn reset(&mut self) {
        self.frames.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn push(&mut self, frame: QueuedPicture) {
        let Some(deadline) = frame.present_at else {
            self.frames.clear();
            self.immediate = Some(PictureUpdate::Replace(frame.picture));
            return;
        };
        self.frames.push_back(frame);
        if self.frames.len() <= FRAME_QUEUE_CAPACITY {
            return;
        }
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
        let mut picture = self.immediate.take().unwrap_or(PictureUpdate::Keep);
        while self
            .frames
            .front()
            .is_some_and(|frame| frame.present_at.is_none_or(|instant| instant <= now))
        {
            picture = PictureUpdate::Replace(self.frames.pop_front().unwrap().picture);
        }
        Presentation {
            picture,
            next_due: self.frames.front().and_then(|frame| frame.present_at),
        }
    }
}
