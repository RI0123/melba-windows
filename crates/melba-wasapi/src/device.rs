//! Finding playback devices and describing formats to them.

use crate::pcm::Format;
use crate::{Error, Result};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_EXCLUSIVE, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// The rates worth asking a device about, slowest first.
const RATES: [u32; 8] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];

/// COM for the current thread, for as long as this value lives.
pub(crate) struct Com(bool);

impl Com {
    pub fn enter() -> Result<Self> {
        // SAFETY: balanced by CoUninitialize in Drop on the same thread; the
        // value is neither Send nor stored beyond the calling function.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            // Already initialized differently: usable, and not ours to undo.
            return Ok(Self(false));
        }
        hr.ok().map_err(|e| Error::win("COM", &e))?;
        Ok(Self(true))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: pairs with the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

pub(crate) fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: plain COM activation; callers hold a `Com`.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| Error::win("audio devices", &e))
}

/// `default` or `hw:<endpoint id>` to a device.
pub(crate) fn find(enumerator: &IMMDeviceEnumerator, device: &str) -> Result<IMMDevice> {
    // SAFETY: the id buffer is NUL-terminated and outlives the call.
    unsafe {
        match device.strip_prefix("hw:") {
            None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole),
            Some(id) => {
                let wide: Vec<u16> = id.encode_utf16().chain([0]).collect();
                enumerator.GetDevice(PCWSTR(wide.as_ptr()))
            }
        }
    }
    .map_err(|e| Error::win("open device", &e))
}

pub(crate) fn id_of(device: &IMMDevice) -> Result<String> {
    // SAFETY: GetId allocates a NUL-terminated string this function frees.
    unsafe {
        let id = device.GetId().map_err(|e| Error::win("device id", &e))?;
        let text = id.to_string();
        CoTaskMemFree(Some(id.0 as *const _));
        text.map_err(|_| Error::new("device id", "not valid UTF-16"))
    }
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: the property value is owned and cleared by its Drop.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let name = value.to_string();
        (!name.is_empty()).then_some(name)
    }
}

/// The WASAPI description of a stream.
pub(crate) fn wave_format(
    rate: u32,
    channels: u32,
    format: Format,
    valid_bits: u32,
) -> WAVEFORMATEXTENSIBLE {
    let block = format.bytes() as u16 * channels as u16;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: channels as u16,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: format.bytes() as u16 * 8,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid_bits as u16,
        },
        dwChannelMask: channel_mask(channels),
        SubFormat: if format == Format::FloatLE {
            KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else {
            KSDATAFORMAT_SUBTYPE_PCM
        },
    }
}

/// Speaker positions for the usual layouts, in WAVE channel order.
fn channel_mask(channels: u32) -> u32 {
    match channels {
        1 => 0x4,   // centre
        2 => 0x3,   // left, right
        4 => 0x33,  // front and back pairs
        6 => 0x3F,  // 5.1
        8 => 0x63F, // 7.1
        _ => 0,
    }
}

pub(crate) fn takes_exclusively(client: &IAudioClient, format: &WAVEFORMATEXTENSIBLE) -> bool {
    // SAFETY: WAVEFORMATEXTENSIBLE starts with the WAVEFORMATEX whose cbSize
    // announces the rest. Exclusive mode takes no closest-match pointer.
    unsafe {
        client.IsFormatSupported(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            std::ptr::from_ref(format).cast(),
            None,
        )
    }
    .is_ok()
}

/// One playback device and the exclusive stereo range it accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// `hw:<endpoint id>`, stable across restarts and re-plugging.
    pub device: String,
    pub name: String,
    pub rate_min: u32,
    pub rate_max: u32,
    pub channels_min: u32,
    pub channels_max: u32,
    /// Why the device cannot be used exclusively; empty when it can.
    pub note: String,
}

/// `hw:<endpoint id>` of the device the user chose as the system default.
pub fn default_endpoint() -> Result<String> {
    let _com = Com::enter()?;
    Ok(format!("hw:{}", id_of(&find(&enumerator()?, "default")?)?))
}

/// Every active playback device.
pub fn endpoints() -> Result<Vec<Endpoint>> {
    let _com = Com::enter()?;
    let enumerator = enumerator()?;
    // SAFETY: plain COM calls on objects owned here.
    let (list, count) = unsafe {
        let list = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| Error::win("list devices", &e))?;
        let count = list
            .GetCount()
            .map_err(|e| Error::win("list devices", &e))?;
        (list, count)
    };
    let mut out = Vec::new();
    for index in 0..count {
        // SAFETY: index is below the collection's count.
        let Ok(device) = (unsafe { list.Item(index) }) else {
            continue;
        };
        let Ok(id) = id_of(&device) else { continue };
        let mut endpoint = Endpoint {
            device: format!("hw:{id}"),
            name: friendly_name(&device).unwrap_or_else(|| "?".into()),
            rate_min: 0,
            rate_max: 0,
            channels_min: 0,
            channels_max: 0,
            note: String::new(),
        };
        // SAFETY: activation of a documented interface on a live device.
        match unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
            Ok(client) => {
                let stereo: Vec<u32> = RATES
                    .into_iter()
                    .filter(|&rate| {
                        candidates(16)
                            .iter()
                            .chain(candidates(24))
                            .any(|&(format, bits)| {
                                takes_exclusively(&client, &wave_format(rate, 2, format, bits))
                            })
                    })
                    .collect();
                if let (Some(&min), Some(&max)) = (stereo.first(), stereo.last()) {
                    endpoint.rate_min = min;
                    endpoint.rate_max = max;
                    endpoint.channels_min = 2;
                    endpoint.channels_max = 2;
                } else {
                    endpoint.note = "exclusive mode is unavailable".into();
                }
            }
            Err(e) => endpoint.note = e.message(),
        }
        out.push(endpoint);
    }
    Ok(out)
}

/// Layouts able to carry `bits`-deep audio unchanged, best first, with the
/// significant bits to announce for each.
pub fn candidates(bits: u32) -> &'static [(Format, u32)] {
    match bits {
        0..=16 => &[(Format::S16LE, 16)],
        17..=24 => &[
            (Format::S32LE, 24),
            (Format::S243LE, 24),
            (Format::S32LE, 32),
        ],
        _ => &[(Format::S32LE, 32)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_24_bit_stream_is_described_by_container_and_significant_bits() {
        let wide = wave_format(96_000, 2, Format::S32LE, 24);
        let (block, bits, rate) = (
            wide.Format.nBlockAlign,
            wide.Format.wBitsPerSample,
            wide.Format.nAvgBytesPerSec,
        );
        assert_eq!((block, bits, rate), (8, 32, 768_000));
        // SAFETY: every member of the union is a u16.
        let valid = unsafe { wide.Samples.wValidBitsPerSample };
        assert_eq!(valid, 24);
        let packed = wave_format(44_100, 2, Format::S243LE, 24);
        let (block, bits) = (packed.Format.nBlockAlign, packed.Format.wBitsPerSample);
        assert_eq!((block, bits), (6, 24));
    }

    #[test]
    fn no_candidate_drops_source_bits() {
        for bits in [16, 20, 24, 32] {
            for (format, valid) in candidates(bits) {
                assert!(*valid >= bits, "{format:?} at {bits}");
                assert!(format.bytes() as u32 * 8 >= *valid);
            }
        }
    }
}
