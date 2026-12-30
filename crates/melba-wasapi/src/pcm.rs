//! The `alsa::pcm` calls `melbad` makes, over a WASAPI render thread.

use crate::render;
use crate::ring::Ring;
use crate::{Error, Result};
use std::marker::PhantomData;
use std::sync::Arc;

/// Sample layouts. The names (and so their `Debug` text, which `melbad` stores
/// in its receipts) match the alsa crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    S16LE,
    /// 24 significant bits in the low three bytes. WASAPI has no such layout;
    /// the variant exists so shared code can name it.
    S24LE,
    /// Packed, three bytes per sample.
    S243LE,
    /// Left-justified: 24-bit audio occupies the top three bytes.
    S32LE,
    FloatLE,
}

impl Format {
    pub fn bytes(self) -> usize {
        match self {
            Format::S16LE => 2,
            Format::S243LE => 3,
            Format::S24LE | Format::S32LE | Format::FloatLE => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Setup,
    Prepared,
    Running,
    XRun,
    Paused,
    Suspended,
    Disconnected,
}

/// What a device agreed to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiated {
    pub rate: u32,
    pub channels: u32,
    pub format: Format,
    /// Significant bits the device takes, not the container width.
    pub valid_bits: u32,
    pub buffer_frames: u32,
    pub period_frames: u32,
}

/// The exact stream a caller asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub rate: u32,
    pub channels: u32,
    pub format: Format,
    pub valid_bits: u32,
    /// Queue depth between the decoder and the device.
    pub buffer_frames: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenFailure {
    /// Another program holds the device exclusively.
    Busy(String),
    /// The device exists and does not take this format.
    Unsupported(String),
    Other(Error),
}

struct Stream {
    ring: Arc<Ring>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.ring.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// An open output stream.
pub struct PCM {
    stream: Stream,
    format: Format,
    buffer_frames: u64,
}

impl PCM {
    /// Open `default` in shared mode, or `hw:<endpoint id>` exclusively.
    pub fn open(
        device: &str,
        request: Request,
    ) -> std::result::Result<(Self, Negotiated), OpenFailure> {
        let frame = request.format.bytes() * request.channels.max(1) as usize;
        let ring = Arc::new(Ring::new(
            frame,
            u64::from(request.buffer_frames),
            u64::from(request.rate) / 10,
        ));
        let (thread, device_frames) = render::spawn(device, request, ring.clone())?;
        let buffer_frames = u64::from(request.buffer_frames) + 2 * u64::from(device_frames);
        Ok((
            Self {
                stream: Stream {
                    ring,
                    thread: Some(thread),
                },
                format: request.format,
                buffer_frames,
            },
            Negotiated {
                rate: request.rate,
                channels: request.channels,
                format: request.format,
                valid_bits: request.valid_bits,
                buffer_frames: buffer_frames as u32,
                period_frames: device_frames,
            },
        ))
    }

    pub fn state(&self) -> State {
        let inner = self.stream.ring.lock();
        if inner.underrun && inner.failure.is_none() && !inner.bytes.is_empty() {
            return State::XRun;
        }
        inner.state
    }

    /// Frames written and not yet heard.
    pub fn delay(&self) -> Result<i64> {
        self.alive("delay")?;
        Ok(self.stream.ring.delay() as i64)
    }

    /// Frames that can be written without waiting.
    pub fn avail(&self) -> Result<i64> {
        self.alive("avail")?;
        Ok(self.buffer_frames.saturating_sub(self.stream.ring.delay()) as i64)
    }

    pub fn start(&self) -> Result<()> {
        self.alive("start")?;
        self.stream.ring.start();
        Ok(())
    }

    pub fn pause(&self, on: bool) -> Result<()> {
        self.alive("pause")?;
        self.stream
            .ring
            .hold(on)
            .map_err(|why| Error::new("pause", why))
    }

    /// Stop now and discard what has not been heard.
    pub fn drop(&self) -> Result<()> {
        self.stream.ring.flush(State::Setup);
        self.alive("drop")
    }

    pub fn prepare(&self) -> Result<()> {
        self.stream.ring.flush(State::Prepared);
        self.alive("prepare")
    }

    /// Play what is queued to the end, then stop.
    pub fn drain(&self) -> Result<()> {
        if self.state() == State::Prepared && self.stream.ring.delay() > 0 {
            self.start()?;
        }
        while self.state() == State::Running && self.stream.ring.delay() > 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.drop()
    }

    /// Continue after an underrun. A device that is gone cannot be recovered.
    pub fn try_recover(&self, error: Error, _silent: bool) -> Result<()> {
        let mut inner = self.stream.ring.lock();
        if inner.underrun
            && inner.failure.is_none()
            && matches!(inner.state, State::Running | State::Prepared)
        {
            inner.underrun = false;
            return Ok(());
        }
        Err(error)
    }

    pub fn io_i16(&self) -> Result<IO<'_, i16>> {
        self.io_of(Format::S16LE)
    }

    pub fn io_i32(&self) -> Result<IO<'_, i32>> {
        self.io_of(Format::S32LE)
    }

    pub fn io_bytes(&self) -> IO<'_, u8> {
        IO {
            pcm: self,
            sample: PhantomData,
        }
    }

    fn io_of<T>(&self, format: Format) -> Result<IO<'_, T>> {
        if self.format != format {
            return Err(Error::new(
                "io",
                format!("the stream is {:?}, not {format:?}", self.format),
            ));
        }
        Ok(IO {
            pcm: self,
            sample: PhantomData,
        })
    }

    fn alive(&self, context: &'static str) -> Result<()> {
        match &self.stream.ring.lock().failure {
            Some(why) => Err(Error::new(context, why.clone())),
            None => Ok(()),
        }
    }
}

/// Only `io_i16`, `io_i32` and `io_bytes` create one, so `T` is always one of
/// those sample types.
pub struct IO<'a, T> {
    pcm: &'a PCM,
    sample: PhantomData<T>,
}

impl<T: Copy> IO<'_, T> {
    /// Queue whole frames, waiting for room; returns the frames accepted.
    pub fn writei(&self, samples: &[T]) -> Result<usize> {
        // SAFETY: T is u8, i16 or i32 (see `IO`): no padding, every byte is
        // initialized, and u8 has no alignment requirement. Windows targets
        // are little-endian, which is the layout every Format names.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                samples.as_ptr().cast::<u8>(),
                std::mem::size_of_val(samples),
            )
        };
        self.pcm
            .stream
            .ring
            .write(bytes)
            .map_err(|why| Error::new("write", why))
    }
}
