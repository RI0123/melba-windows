//! Output devices through WASAPI: enumeration and exact-format open.
use super::{buffer_frames, DeviceCap, Granted, OpenError, SourceFormat, PERIOD_FRAMES};
use alsa::device::{candidates, default_endpoint, endpoints};
use alsa::pcm::{OpenFailure, Request, PCM};

/// Playback devices and the stereo rates each accepts in exclusive mode.
pub fn list_devices() -> Vec<DeviceCap> {
    endpoints()
        .unwrap_or_default()
        .into_iter()
        .map(|endpoint| DeviceCap {
            device: endpoint.device,
            card_name: endpoint.name,
            rate_min: endpoint.rate_min,
            rate_max: endpoint.rate_max,
            ch_min: endpoint.channels_min,
            ch_max: endpoint.channels_max,
            openable: endpoint.note.is_empty(),
            note: endpoint.note,
        })
        .collect()
}

/// An exclusive open already takes the device from programs sharing it, so
/// there is no session server to ask first.
pub fn release_for_takeover(_device: &str) -> Result<(), String> {
    Ok(())
}

/// Open `device` demanding exactly `src.rate`/`src.channels` and a layout able
/// to carry `src.bits` without truncation. `hw:` devices are opened in
/// exclusive mode; `default` is shared, where Windows mixes and may resample.
pub fn open_exact(device: &str, src: &SourceFormat) -> Result<(PCM, Granted), OpenError> {
    let mut refused = String::new();
    for &(format, valid_bits) in candidates(src.bits) {
        let request = Request {
            rate: src.rate,
            channels: src.channels,
            format,
            valid_bits,
            buffer_frames: buffer_frames(src.rate, PERIOD_FRAMES),
        };
        match PCM::open(device, request) {
            Ok((pcm, got)) => {
                return Ok((
                    pcm,
                    Granted {
                        device: device.to_string(),
                        rate: got.rate,
                        format: format!("{:?}", got.format),
                        msbits: got.valid_bits,
                        channels: got.channels,
                        buffer_frames: got.buffer_frames,
                        period_frames: got.period_frames,
                    },
                ))
            }
            Err(OpenFailure::Busy(why)) => {
                return Err(OpenError::Busy(format!("{device}: {why}")));
            }
            Err(OpenFailure::Unsupported(why)) => refused = why,
            Err(OpenFailure::Other(error)) => {
                return Err(OpenError::Rejected {
                    device: device.to_string(),
                    why: error.to_string(),
                })
            }
        }
    }
    Err(OpenError::Rejected {
        device: device.into(),
        why: format!(
            "no format carries {}bit @ {}Hz x{}ch ({refused})",
            src.bits, src.rate, src.channels
        ),
    })
}

/// The system's default device, exclusively and at the source format; shared
/// when it cannot be had that way.
///
/// Windows has a default the user chose, so `auto` never moves the sound to
/// another device to earn a better verdict. The shared fallback reports
/// SHARED, and `--require-bitperfect` still refuses it.
pub fn open_auto(src: &SourceFormat) -> Result<(PCM, Granted), OpenError> {
    let exclusive = match default_endpoint() {
        Ok(device) => open_exact(&device, src),
        Err(error) => {
            return Err(OpenError::NoDevice {
                tried: vec![error.to_string()],
            })
        }
    };
    exclusive.or_else(|first| {
        open_exact("default", src).map_err(|second| OpenError::NoDevice {
            tried: vec![format!("{first:?}"), format!("{second:?}")],
        })
    })
}
