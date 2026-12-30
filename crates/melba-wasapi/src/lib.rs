//! WASAPI output for `melbad` on Windows.
//!
//! `melbad`'s playback loop is written against a handful of `alsa::pcm` calls:
//! write, delay, pause, drop, prepare. This crate offers those same calls on
//! top of WASAPI, so the loop is shared between platforms and only opening and
//! enumerating a device differ (`src/audio.rs`). On Windows `melbad` imports this
//! crate under the name `alsa`.
//!
//! Two kinds of output exist:
//! * `default` — shared mode on the system's default device. Windows mixes and
//!   may resample, so this is never bit-perfect.
//! * `hw:<endpoint id>` — exclusive mode on one device, in the source's exact
//!   format or not at all.
//!
//! `null` is a simulated device for tests.
#![cfg(windows)]

pub mod device;
pub mod pcm;
mod render;
mod ring;

/// Error from an output call. `errno` mirrors the alsa crate so shared code can
/// log it; it is an HRESULT here, not a POSIX number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    context: &'static str,
    code: i32,
    message: String,
}

impl Error {
    pub(crate) fn new(context: &'static str, message: impl Into<String>) -> Self {
        Self {
            context,
            code: 0,
            message: message.into(),
        }
    }

    pub(crate) fn win(context: &'static str, error: &windows::core::Error) -> Self {
        Self {
            context,
            code: error.code().0,
            message: error.message(),
        }
    }

    pub fn errno(&self) -> i32 {
        self.code
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.code == 0 {
            write!(f, "{}: {}", self.context, self.message)
        } else {
            write!(
                f,
                "{}: {} (0x{:08X})",
                self.context, self.message, self.code
            )
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
