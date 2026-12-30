//! Output devices through ALSA: enumeration, exact-format open, and the
//! hand-off from the session audio server.
use super::{
    auto_candidates, buffer_frames, fmt_for_depth, fmt_msbits, DeviceCap, Granted, OpenError,
    SourceFormat, PERIOD_FRAMES,
};
use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};

/// List PCM playback devices with capability bounds read from hw params.
/// Opening a device fails (Busy) when PipeWire or another client holds it —
/// that is reported, not hidden.
pub fn list_devices() -> Vec<DeviceCap> {
    let mut out = Vec::new();
    for card in alsa::card::Iter::new().filter_map(|c| c.ok()) {
        let card_id = card.get_index();
        let cname = card.get_name().unwrap_or_else(|_| "?".into());
        for dev in 0..16i32 {
            let name = format!("hw:{card_id},{dev}");
            // Probe via non-blocking open; Busy is honest signal.
            match PCM::new(&name, Direction::Playback, true) {
                Ok(pcm) => match HwParams::any(&pcm) {
                    Ok(hwp) => {
                        let rmin = hwp.get_rate_min().unwrap_or(0);
                        let rmax = hwp.get_rate_max().unwrap_or(0);
                        let cmin = hwp.get_channels_min().unwrap_or(0);
                        let cmax = hwp.get_channels_max().unwrap_or(0);
                        out.push(DeviceCap {
                            device: name.clone(),
                            card_name: cname.clone(),
                            rate_min: rmin,
                            rate_max: rmax,
                            ch_min: cmin,
                            ch_max: cmax,
                            openable: true,
                            note: String::new(),
                        });
                    }
                    Err(e) => out.push(DeviceCap {
                        device: name.clone(),
                        card_name: cname.clone(),
                        rate_min: 0,
                        rate_max: 0,
                        ch_min: 0,
                        ch_max: 0,
                        openable: false,
                        note: format!("hwparams: {e}"),
                    }),
                },
                Err(e) => out.push(DeviceCap {
                    device: name,
                    card_name: cname.clone(),
                    rate_min: 0,
                    rate_max: 0,
                    ch_min: 0,
                    ch_max: 0,
                    openable: false,
                    note: e.to_string(),
                }),
            }
        }
    }
    out
}

/// ALSA's Rust HwParams wrapper lacks snd_pcm_hw_params_get_sbits(). Read
/// the *committed* PCM hardware setup instead: snd_pcm_dump_hw_setup prints
/// the driver-reported `msbits : N` for this exact PCM handle. Do not infer
/// the hardware's usable precision from its S32_LE container width.
fn parse_hw_msbits(dump: &str) -> Option<u32> {
    dump.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim() != "msbits" {
            return None;
        }
        value
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&n| (1..=32).contains(&n))
    })
}

fn negotiated_msbits(pcm: &PCM, fmt: Format) -> u32 {
    let Ok(mut output) = alsa::Output::buffer_open() else {
        return 0;
    };
    if pcm.dump_hw_setup(&mut output).is_err() {
        return 0;
    }
    // Any change to the dump spelling must fail closed (0), not grant
    // BITPERFECT based solely on the selected format.
    parse_hw_msbits(&output.to_string())
        .unwrap_or(0)
        .min(fmt_msbits(fmt))
}

/// Ask the session audio server to release the ALSA card behind `device`.
///
/// WirePlumber owns `org.freedesktop.ReserveDevice1.AudioN` while it holds
/// the card. `RequestRelease` is its cooperative hand-off: it closes the
/// PCM and lets an exclusive `hw:` client open it. Only a busy device is
/// disturbed; a free device, `auto`, and `default` are left alone.
pub fn release_for_takeover(device: &str) -> Result<(), String> {
    if device == "auto" || device == "default" {
        return Ok(());
    }
    let Some(rest) = device.strip_prefix("hw:") else {
        return Ok(());
    };
    let Some((card, _)) = rest.split_once(',') else {
        return Err("invalid hardware device".into());
    };
    let card: u32 = card.parse().map_err(|_| "invalid hardware card")?;
    match PCM::new(device, Direction::Playback, true) {
        Ok(pcm) => {
            drop(pcm);
            return Ok(());
        }
        Err(error) if error.errno() == nix::errno::Errno::EBUSY as i32 => {}
        Err(error) => return Err(format!("{device}: {error}")),
    }
    let service = format!("org.freedesktop.ReserveDevice1.Audio{card}");
    let path = format!("/org/freedesktop/ReserveDevice1/Audio{card}");
    let connection = dbus::blocking::Connection::new_session()
        .map_err(|error| format!("session bus: {error}"))?;
    let proxy = connection.with_proxy(service, path, std::time::Duration::from_secs(2));
    let (released,): (bool,) = proxy
        .method_call(
            "org.freedesktop.ReserveDevice1",
            "RequestRelease",
            (100i32,),
        )
        .map_err(|error| format!("audio server did not release {device}: {error}"))?;
    if released {
        Ok(())
    } else {
        Err(format!("audio server declined to release {device}"))
    }
}

/// Open `device` for playback demanding exactly `src.rate`/`src.channels` and a
/// format able to carry `src.bits` without truncation. Returns granted params
/// read back from the kernel — the caller compares them to the source.
pub fn open_exact(device: &str, src: &SourceFormat) -> Result<(PCM, Granted), OpenError> {
    let mut busy = false;
    for &fmt in fmt_for_depth(src.bits) {
        let pcm = match PCM::new(device, Direction::Playback, false) {
            Ok(p) => p,
            Err(e) if e.errno() == nix::errno::Errno::EBUSY as i32 => {
                busy = true;
                continue;
            }
            Err(e) => {
                return Err(OpenError::Rejected {
                    device: device.to_string(),
                    why: format!("open: {e}"),
                })
            }
        };
        let hwp = match HwParams::any(&pcm) {
            Ok(h) => h,
            Err(e) => {
                return Err(OpenError::Rejected {
                    device: device.into(),
                    why: format!("hwp.any: {e}"),
                })
            }
        };
        // Restrict everything to exactly what the source is.
        if hwp.set_access(Access::RWInterleaved).is_err() {
            continue;
        }
        if hwp.set_format(fmt).is_err() {
            continue;
        }
        if hwp.set_rate(src.rate, ValueOr::Nearest).is_err() {
            continue;
        }
        if hwp.set_channels(src.channels).is_err() {
            continue;
        }
        if hwp
            .set_period_size(i64::from(PERIOD_FRAMES), ValueOr::Nearest)
            .is_err()
        {
            continue;
        }
        if hwp
            .set_buffer_size_near(i64::from(buffer_frames(src.rate, PERIOD_FRAMES)))
            .is_err()
        {
            continue;
        }
        if pcm.hw_params(&hwp).is_err() {
            continue;
        }
        // Read back what the kernel actually granted (hwp is now committed).
        let granted = Granted {
            device: device.to_string(),
            rate: hwp.get_rate().unwrap_or(0),
            format: format!("{:?}", hwp.get_format().unwrap_or(Format::Unknown)),
            msbits: negotiated_msbits(&pcm, fmt),
            channels: hwp.get_channels().unwrap_or(0),
            buffer_frames: hwp.get_buffer_size().unwrap_or(0) as u32,
            period_frames: hwp.get_period_size().unwrap_or(0) as u32,
        };
        if granted.rate != src.rate || granted.channels != src.channels {
            // Nearest resolved to something else -> try next format.
            continue;
        }
        let _ = pcm.prepare();
        drop(hwp);
        return Ok((pcm, granted));
    }
    if busy {
        return Err(OpenError::Busy(format!("{device}: held by another client")));
    }
    Err(OpenError::Rejected {
        device: device.into(),
        why: format!(
            "no format carries {}bit @ {}Hz x{}ch",
            src.bits, src.rate, src.channels
        ),
    })
}

/// Try each playback device until one opens at the exact source format.
pub fn open_auto(src: &SourceFormat) -> Result<(PCM, Granted), OpenError> {
    let candidates = auto_candidates(&list_devices(), src);
    if candidates.is_empty() {
        return Err(OpenError::NoDevice {
            tried: vec![format!(
                "no openable hw device carries {}bit {}Hz x{}ch",
                src.bits, src.rate, src.channels
            )],
        });
    }
    let mut tried = Vec::new();
    for d in candidates {
        match open_exact(&d.device, src) {
            Ok(ok) => return Ok(ok),
            Err(OpenError::Busy(m)) | Err(OpenError::Rejected { why: m, .. }) => {
                tried.push(format!("{} ({})", d.device, m))
            }
            Err(e) => return Err(e),
        }
    }
    Err(OpenError::NoDevice { tried })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msbits_comes_from_the_alsa_pcm_setup_and_fails_closed() {
        assert_eq!(
            parse_hw_msbits(" format : S32_LE\n msbits : 24\n"),
            Some(24)
        );
        assert_eq!(
            parse_hw_msbits(" format : S32_LE\n msbits : 32\n"),
            Some(32)
        );
        assert_eq!(parse_hw_msbits(" format : S32_LE\n"), None);
        assert_eq!(parse_hw_msbits(" msbits : 0\n"), None);
        assert_eq!(parse_hw_msbits(" msbits : potato\n"), None);
        // Older/other alsa-lib releases align the field name to a column.
        assert_eq!(
            parse_hw_msbits("  format       : S32_LE\n  msbits       : 24\n"),
            Some(24)
        );
        assert_eq!(parse_hw_msbits("  msbits       : 16\n"), Some(16));
        assert_eq!(parse_hw_msbits("some_msbits : 32\n"), None);
    }
}
