//! The thread that owns the WASAPI client and feeds it from the ring.

use crate::device::{self, Com};
use crate::pcm::{OpenFailure, Request, State};
use crate::ring::{Ring, Want};
use crate::Error;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
    AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_E_UNSUPPORTED_FORMAT,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};

/// Shared-mode device buffer, in 100 ns units.
const SHARED_BUFFER: i64 = 1_000_000;
/// How often a stream on `default` checks whether the default moved.
const FOLLOW_DEFAULT: Duration = Duration::from_secs(1);

struct Event(HANDLE);

impl Event {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: an unnamed auto-reset event, closed in Drop.
        unsafe { CreateEventW(None, false, false, None) }.map(Self)
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Client {
    // Field order is drop order: the interfaces go before the event they signal.
    render: IAudioRenderClient,
    audio: IAudioClient,
    ready: Event,
    frames: u32,
    exclusive: bool,
    endpoint: String,
}

impl Client {
    fn open(
        enumerator: &IMMDeviceEnumerator,
        name: &str,
        request: Request,
    ) -> Result<Self, OpenFailure> {
        let exclusive = name.starts_with("hw:");
        let device = device::find(enumerator, name).map_err(OpenFailure::Other)?;
        let endpoint = device::id_of(&device).map_err(OpenFailure::Other)?;
        let format = device::wave_format(
            request.rate,
            request.channels,
            request.format,
            request.valid_bits,
        );
        let wave = std::ptr::from_ref(&format).cast();
        let other = |context| move |e: windows::core::Error| classify(context, &e);
        // SAFETY: COM calls on interfaces owned by this function; `format`
        // outlives every use of `wave`.
        unsafe {
            let mut audio: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(other("activate"))?;
            if exclusive {
                if !device::takes_exclusively(&audio, &format) {
                    return Err(OpenFailure::Unsupported(format!(
                        "{:?} ({} bit) at {} Hz, {} channels",
                        request.format, request.valid_bits, request.rate, request.channels
                    )));
                }
                let mut period = 0i64;
                audio
                    .GetDevicePeriod(Some(&mut period), None)
                    .map_err(other("device period"))?;
                let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
                if let Err(e) = audio.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    flags,
                    period,
                    period,
                    wave,
                    None,
                ) {
                    if e.code() != AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                        return Err(classify("initialize", &e));
                    }
                    // The documented retry: a new client, with the period the
                    // failed one says the hardware can align to.
                    let aligned = audio.GetBufferSize().map_err(other("buffer size"))?;
                    let period =
                        (10_000_000.0 * f64::from(aligned) / f64::from(request.rate) + 0.5) as i64;
                    audio = device
                        .Activate(CLSCTX_ALL, None)
                        .map_err(other("activate"))?;
                    audio
                        .Initialize(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            flags,
                            period,
                            period,
                            wave,
                            None,
                        )
                        .map_err(other("initialize"))?;
                }
            } else {
                audio
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        SHARED_BUFFER,
                        0,
                        wave,
                        None,
                    )
                    .map_err(other("initialize"))?;
            }
            let ready = Event::new().map_err(other("event"))?;
            audio
                .SetEventHandle(ready.0)
                .map_err(other("event handle"))?;
            let frames = audio.GetBufferSize().map_err(other("buffer size"))?;
            let render = audio.GetService().map_err(other("render service"))?;
            Ok(Self {
                render,
                audio,
                ready,
                frames,
                exclusive,
                endpoint,
            })
        }
    }

    /// Hand the device its next samples. Returns the real frames written and
    /// the frames that should have been there but were not.
    fn fill(&self, ring: &Ring) -> windows::core::Result<(u32, u32, u32)> {
        // SAFETY: the pointer from GetBuffer covers exactly `room` frames
        // until the matching ReleaseBuffer, and is used only in between.
        unsafe {
            // An exclusive event-driven stream swaps whole buffers.
            let padding = if self.exclusive {
                0
            } else {
                self.audio.GetCurrentPadding()?
            };
            let room = self.frames.saturating_sub(padding);
            if room == 0 {
                return Ok((padding, 0, 0));
            }
            let wanted = if self.exclusive {
                room
            } else {
                let queued = ring.lock().bytes.len() / ring.frame_bytes;
                room.min(u32::try_from(queued).unwrap_or(u32::MAX))
            };
            if wanted == 0 {
                return Ok((padding, 0, room));
            }
            let data = self.render.GetBuffer(wanted)?;
            let out = std::slice::from_raw_parts_mut(data, wanted as usize * ring.frame_bytes);
            out.fill(0);
            let real = ring.take(out) as u32;
            self.render.ReleaseBuffer(wanted, 0)?;
            Ok((padding, real, room - real))
        }
    }
}

fn classify(context: &'static str, e: &windows::core::Error) -> OpenFailure {
    match e.code() {
        AUDCLNT_E_DEVICE_IN_USE => OpenFailure::Busy(e.message()),
        AUDCLNT_E_UNSUPPORTED_FORMAT | AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED => {
            OpenFailure::Unsupported(e.message())
        }
        _ => OpenFailure::Other(Error::win(context, e)),
    }
}

/// Open the device on its own thread and keep feeding it. Returns the device
/// buffer size once the device has accepted the format.
pub(crate) fn spawn(
    name: &str,
    request: Request,
    ring: Arc<Ring>,
) -> Result<(std::thread::JoinHandle<()>, u32), OpenFailure> {
    if name == "null" {
        return spawn_null(request, ring);
    }
    let (opened, result) = mpsc::channel();
    let name = name.to_owned();
    let thread = std::thread::Builder::new()
        .name("melba-wasapi".into())
        .spawn(move || {
            let com = match Com::enter() {
                Ok(com) => com,
                Err(e) => {
                    let _ = opened.send(Err(OpenFailure::Other(e)));
                    return;
                }
            };
            let client = device::enumerator()
                .map_err(OpenFailure::Other)
                .and_then(|list| Client::open(&list, &name, request).map(|c| (list, c)));
            match client {
                Ok((list, client)) => {
                    let _ = opened.send(Ok(client.frames));
                    run(&list, client, &name, request, &ring);
                }
                Err(e) => {
                    let _ = opened.send(Err(e));
                }
            }
            drop(com);
        })
        .map_err(|e| OpenFailure::Other(Error::new("audio thread", e.to_string())))?;
    match result.recv() {
        Ok(Ok(frames)) => Ok((thread, frames)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => Err(OpenFailure::Other(Error::new(
            "audio thread",
            "ended before opening the device",
        ))),
    }
}

/// Frames the simulated device takes at a time.
const NULL_PERIOD: u32 = 256;

/// `null` consumes audio at the requested rate and plays it nowhere, so the
/// playback loop can be exercised on a machine without a sound card.
fn spawn_null(
    request: Request,
    ring: Arc<Ring>,
) -> Result<(std::thread::JoinHandle<()>, u32), OpenFailure> {
    let period = Duration::from_secs_f64(f64::from(NULL_PERIOD) / f64::from(request.rate.max(1)));
    std::thread::Builder::new()
        .name("melba-null".into())
        .spawn(move || {
            let mut out = vec![0u8; NULL_PERIOD as usize * ring.frame_bytes];
            loop {
                {
                    let mut inner = ring.lock();
                    while matches!(inner.want, Want::Idle | Want::Hold) {
                        inner = ring.changed.wait(inner).unwrap_or_else(|e| e.into_inner());
                    }
                    if inner.want == Want::Close {
                        return;
                    }
                }
                ring.take(&mut out);
                std::thread::sleep(period);
            }
        })
        .map(|thread| (thread, NULL_PERIOD))
        .map_err(|e| OpenFailure::Other(Error::new("audio thread", e.to_string())))
}

/// Raise this thread above ordinary work while audio depends on it.
struct Priority(Option<HANDLE>);

impl Priority {
    fn raise() -> Self {
        let mut task = 0;
        // SAFETY: a constant task name; reverted on this same thread in Drop.
        Self(unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }.ok())
    }
}

impl Drop for Priority {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            // SAFETY: the handle came from AvSetMmThreadCharacteristicsW.
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

fn run(list: &IMMDeviceEnumerator, mut client: Client, name: &str, request: Request, ring: &Ring) {
    let _priority = Priority::raise();
    let mut checked_default = Instant::now();
    loop {
        match session(list, &client, ring, &mut checked_default) {
            Ok(End::Closed) => return,
            Ok(End::DefaultMoved) => {}
            Err(e) if client.exclusive => {
                ring.fail(format!("the audio device was lost: {}", e.message()));
                wait_for_close(ring);
                return;
            }
            Err(_) => {}
        }
        // Shared output follows the system default: a headset that is plugged
        // in or out moves the stream instead of ending the track. Windows
        // converts the format, so any new default accepts this request.
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        client = loop {
            if ring.lock().want == Want::Close {
                return;
            }
            match Client::open(list, name, request) {
                Ok(next) => break next,
                Err(e) if Instant::now() >= deadline => {
                    ring.fail(format!("no audio output: {e:?}"));
                    wait_for_close(ring);
                    return;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
    }
}

fn wait_for_close(ring: &Ring) {
    let mut inner = ring.lock();
    while inner.want != Want::Close {
        inner = ring.changed.wait(inner).unwrap_or_else(|e| e.into_inner());
    }
}

enum End {
    Closed,
    DefaultMoved,
}

fn session(
    list: &IMMDeviceEnumerator,
    client: &Client,
    ring: &Ring,
    checked_default: &mut Instant,
) -> windows::core::Result<End> {
    let mut playing = false;
    let mut flushed = ring.lock().flushes;
    // An exclusive device holds this buffer and the one before it.
    let mut previous = 0u32;
    loop {
        let (want, flushes) = {
            let mut inner = ring.lock();
            // Nothing to feed: sleep until the writer changes its mind.
            while !playing
                && flushed == inner.flushes
                && matches!(inner.want, Want::Idle | Want::Hold)
            {
                let (next, wait) = ring
                    .changed
                    .wait_timeout(inner, FOLLOW_DEFAULT)
                    .unwrap_or_else(|e| e.into_inner());
                inner = next;
                if wait.timed_out() {
                    break;
                }
            }
            (inner.want, inner.flushes)
        };
        // SAFETY: Start/Stop/Reset are called from the one thread that owns
        // the client, and Reset only while it is stopped.
        unsafe {
            if want == Want::Close {
                if playing {
                    let _ = client.audio.Stop();
                }
                return Ok(End::Closed);
            }
            if playing && (want != Want::Run || flushes != flushed) {
                client.audio.Stop()?;
                playing = false;
            }
            if flushes != flushed {
                client.audio.Reset()?;
                flushed = flushes;
                previous = 0;
            }
            if want == Want::Run && !playing {
                // The first buffer is in place before the clock starts.
                let (_, real, _) = client.fill(ring)?;
                publish(ring, flushed, u64::from(real + previous));
                previous = real;
                client.audio.Start()?;
                playing = true;
            }
        }
        if !client.exclusive && checked_default.elapsed() >= FOLLOW_DEFAULT {
            *checked_default = Instant::now();
            let now = device::find(list, "default").and_then(|d| device::id_of(&d));
            if now.is_ok_and(|id| id != client.endpoint) {
                return Ok(End::DefaultMoved);
            }
        }
        if !playing {
            continue;
        }
        // SAFETY: the event is alive for as long as the client.
        unsafe { WaitForSingleObject(client.ready.0, 200) };
        if ring.lock().want != Want::Run {
            continue;
        }
        let (padding, real, missing) = client.fill(ring)?;
        let held = if client.exclusive {
            real + previous
        } else {
            padding + real
        };
        publish(ring, flushed, u64::from(held));
        // Dry means the listener hears a gap, not merely that the writer is
        // behind: nothing real is left in the device either.
        if held == 0 && missing > 0 {
            let mut inner = ring.lock();
            if inner.want == Want::Run && inner.state == State::Running && inner.flushes == flushed
            {
                inner.underrun = true;
                ring.changed.notify_all();
            }
        }
        previous = real;
    }
}

/// Record what the device holds, unless a flush has already discarded it.
fn publish(ring: &Ring, flushed: u64, frames: u64) {
    let mut inner = ring.lock();
    if inner.flushes == flushed {
        inner.in_device = frames;
        ring.changed.notify_all();
    }
}
