//! The queue between the decoding thread and the render thread, and the stream
//! state both of them see. No WASAPI here, so the accounting is testable
//! without a sound device.

use crate::pcm::State;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// What the writer asks the render thread to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    /// Device stopped and flushed.
    Idle,
    /// Device playing.
    Run,
    /// Device stopped with its queued samples kept.
    Hold,
    /// Close the device and end the thread.
    Close,
}

pub(crate) struct Inner {
    pub bytes: VecDeque<u8>,
    pub state: State,
    pub want: Want,
    /// Bumped by `flush`, so the render thread also discards what the device
    /// already holds even if playback restarts before it looks.
    pub flushes: u64,
    /// Real (non-silence) frames handed to the device and not yet played.
    pub in_device: u64,
    /// The device ran dry while it should have been playing.
    pub underrun: bool,
    pub failure: Option<String>,
}

pub(crate) struct Ring {
    inner: Mutex<Inner>,
    pub changed: Condvar,
    pub frame_bytes: usize,
    pub capacity_frames: u64,
    /// Queue this much before starting, so the first period is not a gap.
    pub start_frames: u64,
}

impl Ring {
    pub fn new(frame_bytes: usize, capacity_frames: u64, start_frames: u64) -> Self {
        Self {
            inner: Mutex::new(Inner {
                bytes: VecDeque::new(),
                state: State::Prepared,
                want: Want::Idle,
                flushes: 0,
                in_device: 0,
                underrun: false,
                failure: None,
            }),
            changed: Condvar::new(),
            frame_bytes: frame_bytes.max(1),
            capacity_frames: capacity_frames.max(1),
            start_frames: start_frames.clamp(1, capacity_frames.max(1)),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn queued(&self, inner: &Inner) -> u64 {
        (inner.bytes.len() / self.frame_bytes) as u64
    }

    /// Frames written and not yet heard.
    pub fn delay(&self) -> u64 {
        let inner = self.lock();
        self.queued(&inner) + inner.in_device
    }

    /// Block until at least one frame fits, then queue as many as fit.
    pub fn write(&self, data: &[u8]) -> Result<usize, String> {
        let frames = data.len() / self.frame_bytes;
        if frames == 0 {
            return Ok(0);
        }
        let mut inner = self.lock();
        loop {
            if let Some(why) = &inner.failure {
                return Err(why.clone());
            }
            if inner.underrun {
                return Err("the device ran out of samples".into());
            }
            if !matches!(inner.state, State::Prepared | State::Running) {
                return Err(format!("stream is {:?}", inner.state));
            }
            let room = self.capacity_frames.saturating_sub(self.queued(&inner)) as usize;
            if room > 0 {
                let take = room.min(frames);
                inner.bytes.extend(&data[..take * self.frame_bytes]);
                if inner.state == State::Prepared && self.queued(&inner) >= self.start_frames {
                    inner.state = State::Running;
                    inner.want = Want::Run;
                    self.changed.notify_all();
                }
                return Ok(take);
            }
            // The timeout only guards against a render thread that died
            // without reporting; normal progress always notifies.
            let (next, wait) = self
                .changed
                .wait_timeout(inner, Duration::from_secs(5))
                .unwrap_or_else(|e| e.into_inner());
            inner = next;
            if wait.timed_out() && self.queued(&inner) >= self.capacity_frames {
                return Err("the audio device stopped accepting samples".into());
            }
        }
    }

    /// Move up to `out.len()` bytes into `out`; returns the frames moved.
    pub fn take(&self, out: &mut [u8]) -> usize {
        let mut inner = self.lock();
        let frames = (out.len() / self.frame_bytes).min(inner.bytes.len() / self.frame_bytes);
        let bytes = frames * self.frame_bytes;
        let (head, tail) = inner.bytes.as_slices();
        let first = head.len().min(bytes);
        out[..first].copy_from_slice(&head[..first]);
        out[first..bytes].copy_from_slice(&tail[..bytes - first]);
        inner.bytes.drain(..bytes);
        if frames > 0 {
            self.changed.notify_all();
        }
        frames
    }

    pub fn start(&self) {
        let mut inner = self.lock();
        inner.state = State::Running;
        inner.want = Want::Run;
        self.changed.notify_all();
    }

    pub fn hold(&self, on: bool) -> Result<(), String> {
        let mut inner = self.lock();
        match (on, inner.state) {
            (true, State::Running) => {
                inner.state = State::Paused;
                inner.want = Want::Hold;
            }
            (false, State::Paused) => {
                inner.state = State::Running;
                inner.want = Want::Run;
            }
            // Pausing before the first samples start: nothing plays, and the
            // queued start is what must be held back.
            (true, State::Prepared) => {
                inner.state = State::Paused;
                inner.want = Want::Hold;
            }
            (_, state) => return Err(format!("cannot change pause while {state:?}")),
        }
        self.changed.notify_all();
        Ok(())
    }

    /// Discard everything unplayed and stop.
    pub fn flush(&self, state: State) {
        let mut inner = self.lock();
        inner.bytes.clear();
        inner.in_device = 0;
        inner.underrun = false;
        inner.flushes += 1;
        inner.want = Want::Idle;
        if inner.failure.is_none() {
            inner.state = state;
        }
        self.changed.notify_all();
    }

    pub fn close(&self) {
        self.lock().want = Want::Close;
        self.changed.notify_all();
    }

    pub fn fail(&self, why: String) {
        let mut inner = self.lock();
        inner.failure = Some(why);
        inner.state = State::Disconnected;
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_starts_only_once_the_prebuffer_is_filled() {
        let ring = Ring::new(4, 100, 10);
        assert_eq!(ring.write(&[0; 4 * 9]), Ok(9));
        assert_eq!(ring.lock().state, State::Prepared);
        assert_eq!(ring.write(&[0; 4]), Ok(1));
        assert_eq!(ring.lock().state, State::Running);
        assert_eq!(ring.lock().want, Want::Run);
    }

    #[test]
    fn a_write_takes_only_what_fits_and_delay_counts_the_device_too() {
        let ring = Ring::new(2, 8, 8);
        assert_eq!(ring.write(&[1; 2 * 20]), Ok(8));
        ring.lock().in_device = 5;
        assert_eq!(ring.delay(), 13);
    }

    #[test]
    fn samples_come_out_in_order_across_the_wrap() {
        let ring = Ring::new(1, 6, 1);
        ring.write(&[1, 2, 3, 4, 5, 6]).unwrap();
        let mut out = [0; 4];
        assert_eq!(ring.take(&mut out), 4);
        assert_eq!(out, [1, 2, 3, 4]);
        ring.write(&[7, 8, 9, 10]).unwrap();
        let mut out = [0; 8];
        assert_eq!(ring.take(&mut out), 6);
        assert_eq!(&out[..6], &[5, 6, 7, 8, 9, 10]);
    }

    #[test]
    fn a_blocked_writer_continues_when_the_device_drains() {
        let ring = std::sync::Arc::new(Ring::new(1, 4, 1));
        ring.write(&[0; 4]).unwrap();
        let writer = ring.clone();
        let handle = std::thread::spawn(move || writer.write(&[9, 9]));
        std::thread::sleep(Duration::from_millis(30));
        ring.take(&mut [0; 2]);
        assert_eq!(handle.join().unwrap(), Ok(2));
    }

    #[test]
    fn a_blocked_writer_is_released_by_stop() {
        let ring = std::sync::Arc::new(Ring::new(1, 4, 1));
        ring.write(&[0; 4]).unwrap();
        let writer = ring.clone();
        let handle = std::thread::spawn(move || writer.write(&[9]));
        std::thread::sleep(Duration::from_millis(30));
        ring.flush(State::Setup);
        assert!(handle.join().unwrap().is_err());
        assert_eq!(ring.delay(), 0);
    }

    #[test]
    fn pause_keeps_the_queue_and_resume_continues_it() {
        let ring = Ring::new(1, 8, 2);
        ring.write(&[1, 2, 3]).unwrap();
        ring.hold(true).unwrap();
        assert_eq!(ring.delay(), 3);
        assert!(
            ring.write(&[4]).is_err(),
            "a paused stream takes no samples"
        );
        ring.hold(false).unwrap();
        assert_eq!(ring.write(&[4]), Ok(1));
        assert!(ring.hold(false).is_err(), "it is not paused any more");
    }

    #[test]
    fn a_lost_device_stays_lost() {
        let ring = Ring::new(1, 8, 2);
        ring.fail("unplugged".into());
        ring.flush(State::Prepared);
        assert_eq!(ring.lock().state, State::Disconnected);
        assert_eq!(ring.write(&[1]), Err("unplugged".into()));
    }
}
