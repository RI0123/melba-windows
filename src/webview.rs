//! Apple's own web player, in WebView2.
//!
//! On Windows the daemon neither decrypts nor decodes subscription tracks. It
//! opens music.apple.com with the user's sign-in and drives the MusicKit
//! instance that page creates; keys, licences and audio stay between the page
//! and Apple. The page's session is the sign-in window's: both use one
//! profile directory.
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;
use tao::event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::platform::windows::{EventLoopBuilderExtWindows, WindowBuilderExtWindows};
use tao::window::WindowBuilder;
use wry::{NewWindowResponse, WebContext, WebViewBuilder, WebViewBuilderExtWindows};

pub const SITE: &str = "https://music.apple.com";

/// Every process sharing a profile must pass the same switches, or WebView2
/// refuses the second one. The feature list is wry's own minus SmartScreen,
/// which stays on, plus the media-key handling that would otherwise put a
/// second, unnamed player beside Melba in the system media controls.
const SWITCHES: &str = "--disable-features=msWebOOUI,msPdfOOUI,HardwareMediaKeyHandling \
                        --autoplay-policy=no-user-gesture-required";

pub(crate) fn event_loop<T: 'static>() -> EventLoop<T> {
    EventLoopBuilder::with_user_event()
        .with_any_thread(true)
        .build()
}

pub(crate) fn context() -> Result<WebContext, String> {
    let profile: PathBuf = crate::config::xdg_dir("XDG_DATA_HOME", ".local/share")
        .ok_or("no private directory for the Apple Music page")?
        .join("melba")
        .join("webview");
    crate::os::private_dir(&profile)?;
    Ok(WebContext::new(Some(profile)))
}

pub(crate) fn page(context: &mut WebContext) -> WebViewBuilder<'_> {
    WebViewBuilder::new_with_web_context(context)
        .with_additional_browser_args(SWITCHES)
        .with_url(SITE)
        // Apple's sign-in opens a window that reports back to its opener.
        .with_new_window_req_handler(|_, _| NewWindowResponse::Allow)
}

/// The process that started process `id`.
fn parent_of(id: u32) -> Option<u32> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: the snapshot is owned here, and the entry is plain data whose
    // size is filled in as the calls require.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
        while more != 0 {
            if entry.th32ProcessID == id {
                return Some(entry.th32ParentProcessID);
            }
            more = Process32NextW(snapshot.as_raw_handle(), &mut entry);
        }
    }
    None
}

/// End the page's own processes with this one, however this one ends. They
/// outlive a host that is killed (cancelling sign-in does that) and would keep
/// the profile, and the music, going with nobody left to stop them.
///
/// Pages on one profile share those processes, whichever of player and sign-in
/// came first; the second leaves them to the one that started them.
pub(crate) fn end_with_us(view: &wry::WebView) -> Result<(), String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::OnceLock;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };
    use wry::WebViewExtWindows;

    // Held until the process is gone: the system then closes the handle,
    // which is what ends the job.
    static JOB: OnceLock<Option<OwnedHandle>> = OnceLock::new();
    let owned = |handle: windows_sys::Win32::Foundation::HANDLE| {
        // SAFETY: a non-null handle just returned to us, and to nobody else.
        (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
    };
    let failed = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());

    let job = JOB
        .get_or_init(|| {
            // SAFETY: no name and default security; the limits struct is plain
            // data that outlives the call.
            unsafe {
                let job = owned(CreateJobObjectW(std::ptr::null(), std::ptr::null()))?;
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&limits).cast(),
                    std::mem::size_of_val(&limits) as u32,
                );
                (set != 0).then_some(job)
            }
        })
        .as_ref()
        .ok_or_else(|| failed("job"))?;
    let mut id = 0;
    // SAFETY: `id` is a valid place for the result.
    unsafe { view.webview().BrowserProcessId(&mut id) }
        .map_err(|e| format!("browser process: {e}"))?;
    if parent_of(id) != Some(std::process::id()) {
        return Ok(());
    }
    // SAFETY: plain calls on handles owned here.
    unsafe {
        let browser = owned(OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, id))
            .ok_or_else(|| failed("browser process"))?;
        if AssignProcessToJobObject(job.as_raw_handle(), browser.as_raw_handle()) == 0 {
            return Err(failed("job"));
        }
    }
    Ok(())
}

/// The installed WebView2 runtime, for `melbad doctor`.
pub fn runtime() -> Result<String, String> {
    wry::webview_version()
        .map(|version| format!("WebView2 {version}"))
        .map_err(|_| "the Microsoft Edge WebView2 runtime is not installed".into())
}

/// `MusicKit.PlaybackStates`, as far as the daemon tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageState {
    Playing,
    Paused,
    Finished,
    /// Loading, seeking or buffering.
    Busy,
    /// Still carrying out the latest command; the position is not yet its.
    Working,
}

impl PageState {
    fn from_code(code: u8) -> Self {
        match code {
            2 => Self::Playing,
            0 | 3 | 4 => Self::Paused,
            5 | 10 => Self::Finished,
            _ => Self::Busy,
        }
    }
}

/// What the page last said about the command it carried out last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub state: PageState,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub error: Option<String>,
}

/// The player as the playback loop sees it.
pub trait MusicPage {
    /// Start `song` at `at_ms`, replacing whatever plays.
    fn open(&mut self, song: &str, at_ms: u64, volume: f64) -> Result<(), String>;
    fn pause(&mut self);
    fn resume(&mut self);
    fn seek(&mut self, ms: u64);
    fn volume(&mut self, volume: f64);
    fn stop(&mut self);
    /// The next report about the latest command. `Ok(None)` when none came in
    /// time; an error means the page cannot play.
    fn poll(&mut self, timeout: Duration) -> Result<Option<Report>, String>;
}

#[derive(Deserialize)]
struct Message {
    /// The command this describes; 0 announces a freshly loaded page.
    seq: u64,
    #[serde(default)]
    working: bool,
    #[serde(default)]
    state: u8,
    #[serde(default)]
    position: f64,
    #[serde(default)]
    duration: f64,
    #[serde(default)]
    authorized: bool,
    #[serde(default)]
    error: Option<String>,
}

enum Ask {
    Run(String),
    Reload,
    Quit,
}

/// Runs in Apple's page. Only playback state crosses to the daemon: never a
/// token, and of an error only its code.
const SCRIPT: &str = r#"
(() => {
    if (location.origin !== "https://music.apple.com" || window.__melba) return;
    let kit = null, seq = 0, working = false, error = null, ended = false;
    const post = (message) => window.ipc.postMessage(JSON.stringify(message));
    const code = (e) => String((e && (e.errorCode || e.name)) || "unknown").slice(0, 80);
    const nap = (ms) => new Promise((done) => setTimeout(done, ms));
    // MusicKit counts whole seconds; the clock fills in between them.
    let second = 0, part = 0, looked = 0, moving = false;
    const position = () => {
        const now = performance.now(), current = kit.currentPlaybackTime || 0;
        if (current !== second) { second = current; part = 0; }
        else if (moving) part = Math.min(part + now - looked, 999);
        looked = now;
        moving = kit.playbackState === 2;
        return second * 1000 + part;
    };
    const report = () => {
        if (!kit || !seq) return;
        post({
            seq, working, error,
            state: ended ? 5 : kit.playbackState,
            position: position(),
            duration: (kit.currentPlaybackDuration || 0) * 1000,
            authorized: !!kit.isAuthorized,
        });
    };
    // Commands only state what is wanted; one loop brings the player there, a
    // step at a time. MusicKit drops a call made while another is settling: it
    // leaves the seeking state a moment after a seek resolves, and undoes a
    // pause made in between.
    let song = null, seekTo = null, playing = false, volume = 1, busy = false;
    // Ends the wait for a track that a newer choice has replaced.
    let replaced = () => {};
    const settled = async () => {
        for (let i = 0; i < 40 && kit.playbackState === 6; i++) await nap(25);
        await nap(50);
    };
    // Loading and buffering count as playing: another play() would start over.
    const playingNow = () => ![0, 3, 4, 5, 10].includes(kit.playbackState);
    const load = async (id, at, current) => {
        kit.autoplayEnabled = false;
        kit.repeatMode = 0;
        kit.shuffleMode = 0;
        // Silent until the start position is reached.
        kit.volume = at > 0 ? 0 : volume;
        await kit.setQueue({ song: id, startPlaying: false });
        if (!current()) return;
        ended = false;
        await kit.play();
    };
    const step = async () => {
        if (song !== null) {
            const id = song;
            song = null;
            if (!kit.isAuthorized) { playing = false; seekTo = null; return; }
            let current = true;
            const newer = new Promise((done) => { replaced = () => { current = false; done(); }; });
            await Promise.race([load(id, seekTo, () => current), newer]);
        } else if (seekTo !== null) {
            const at = seekTo;
            seekTo = null;
            ended = false;
            await kit.seekToTime(at / 1000);
            await settled();
        } else if (!ended && playing !== playingNow()) {
            if (playing) await kit.play(); else await kit.pause();
            await settled();
        }
    };
    const reached = () => song === null && seekTo === null
        && (ended || playing === playingNow());
    const converge = async () => {
        if (busy) return;
        busy = true;
        try {
            for (let i = 0; i === 0 || (i < 20 && !reached()); i++) await step();
        } catch (e) {
            error = code(e);
            song = seekTo = null;
        }
        if (kit.volume !== volume) kit.volume = volume;
        busy = working = false;
        report();
    };
    const want = (n, change) => {
        seq = n; working = true; error = null;
        change();
        converge();
    };
    window.__melba = {
        open: (n, id, at, level) => want(n, () => {
            replaced();
            song = id; seekTo = at > 0 ? at : null; playing = true; volume = level;
        }),
        pause: (n) => want(n, () => { playing = false; }),
        resume: (n) => want(n, () => { playing = true; }),
        seek: (n, ms) => want(n, () => { seekTo = ms; }),
        volume: (level) => { volume = level; if (kit && !busy) kit.volume = level; },
        stop: () => {
            replaced();
            seq = 0; song = seekTo = null; playing = false; working = false;
            kit.stop();
        },
    };
    const find = () => {
        try { kit = window.MusicKit && MusicKit.getInstance && MusicKit.getInstance(); } catch (e) {}
        if (!kit) return setTimeout(find, 100);
        kit.addEventListener("playbackStateDidChange", (e) => {
            // Completion is followed at once by an ordinary stop.
            if (e.state === 5 || e.state === 10) ended = true;
            report();
        });
        kit.addEventListener("playbackTimeDidChange", report);
        kit.addEventListener("mediaPlaybackError", (e) => { error = code(e); report(); });
        setInterval(report, 250);
        post({ seq: 0 });
    };
    find();
})();
"#;

/// A hidden window holding the page, on a thread of its own.
pub struct MusicPlayer {
    ask: EventLoopProxy<Ask>,
    messages: Receiver<Message>,
    seq: u64,
    ready: bool,
    /// The track to open once the page is ready, kept to repeat after a reload.
    opening: Option<(String, u64, f64)>,
    reloaded: bool,
    /// The sign-in the page was loaded with.
    account: Option<String>,
}

impl MusicPlayer {
    pub fn start() -> Result<Self, String> {
        let (started, result) = mpsc::channel();
        let (sender, messages) = mpsc::channel();
        std::thread::Builder::new()
            .name("melba-webview".into())
            .spawn(move || run(started, sender))
            .map_err(|e| e.to_string())?;
        let ask = result
            .recv()
            .map_err(|_| "the Apple Music page ended before it opened")??;
        Ok(Self {
            ask,
            messages,
            seq: 0,
            ready: false,
            opening: None,
            reloaded: false,
            account: crate::auth::get(),
        })
    }

    fn run(&self, script: String) {
        let _ = self.ask.send_event(Ask::Run(script));
    }

    fn command(&mut self, name: &str, arguments: &str) {
        self.seq += 1;
        self.run(format!("__melba.{name}({}{arguments})", self.seq));
    }

    fn reload(&mut self) {
        self.ready = false;
        self.account = crate::auth::get();
        let _ = self.ask.send_event(Ask::Reload);
    }

    fn send_open(&mut self) {
        let Some((song, at, volume)) = self.opening.clone() else {
            return;
        };
        let song = serde_json::Value::from(song);
        self.command("open", &format!(",{song},{at},{volume}"));
    }

    fn receive(&mut self, message: Message) -> Result<Option<Report>, String> {
        if message.seq == 0 {
            self.ready = true;
            self.send_open();
            return Ok(None);
        }
        if message.seq != self.seq {
            return Ok(None);
        }
        if message.working {
            return Ok(Some(Report {
                state: PageState::Working,
                position_ms: 0,
                duration_ms: 0,
                error: None,
            }));
        }
        if !message.authorized {
            // The page may predate a sign-in made in another window.
            if !self.reloaded && self.opening.is_some() {
                self.reloaded = true;
                self.reload();
                return Ok(None);
            }
            return Err("not signed in — run `melbad auth open`".into());
        }
        self.opening = None;
        let ms = |value: f64| value.max(0.0) as u64;
        Ok(Some(Report {
            state: PageState::from_code(message.state),
            position_ms: ms(message.position),
            duration_ms: ms(message.duration),
            error: message.error,
        }))
    }
}

impl Drop for MusicPlayer {
    fn drop(&mut self) {
        let _ = self.ask.send_event(Ask::Quit);
    }
}

impl MusicPage for MusicPlayer {
    fn open(&mut self, song: &str, at_ms: u64, volume: f64) -> Result<(), String> {
        let account = crate::auth::get();
        if account.is_none() {
            return Err("not signed in — run `melbad auth open`".into());
        }
        self.opening = Some((song.to_owned(), at_ms, volume));
        self.reloaded = false;
        if account != self.account {
            self.reload();
        } else if self.ready {
            self.send_open();
        }
        Ok(())
    }

    fn pause(&mut self) {
        self.command("pause", "");
    }
    fn resume(&mut self) {
        self.command("resume", "");
    }
    fn seek(&mut self, ms: u64) {
        self.command("seek", &format!(",{ms}"));
    }
    fn volume(&mut self, volume: f64) {
        self.run(format!("__melba.volume({volume})"));
    }
    fn stop(&mut self) {
        self.opening = None;
        if self.ready {
            self.seq += 1;
            self.run("__melba.stop()".into());
        }
    }

    fn poll(&mut self, timeout: Duration) -> Result<Option<Report>, String> {
        match self.messages.recv_timeout(timeout) {
            Ok(message) => self.receive(message),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err("the Apple Music page closed".into()),
        }
    }
}

fn run(
    started: mpsc::Sender<Result<EventLoopProxy<Ask>, String>>,
    messages: mpsc::Sender<Message>,
) {
    let mut events: EventLoop<Ask> = event_loop();
    let built = (|| {
        let window = WindowBuilder::new()
            .with_title("Melba")
            .with_visible(false)
            .with_skip_taskbar(true)
            .build(&events)
            .map_err(|e| format!("window: {e}"))?;
        let mut context = context()?;
        let view = page(&mut context)
            .with_initialization_script(SCRIPT)
            .with_ipc_handler(move |request| {
                // Any page can post here; only Apple's own is believed.
                let uri = request.uri();
                if uri.scheme_str() != Some("https") || uri.host() != Some("music.apple.com") {
                    return;
                }
                if let Ok(message) = serde_json::from_str(request.body()) {
                    let _ = messages.send(message);
                }
            })
            .build(&window)
            .map_err(|e| format!("Apple Music page: {e}"))?;
        end_with_us(&view)?;
        Ok((window, context, view))
    })();
    let (_window, _context, view) = match built {
        Ok(parts) => {
            let _ = started.send(Ok(events.create_proxy()));
            parts
        }
        Err(e) => {
            let _ = started.send(Err(e));
            return;
        }
    };
    events.run_return(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        if let tao::event::Event::UserEvent(ask) = event {
            match ask {
                Ask::Run(script) => {
                    let _ = view.evaluate_script(&script);
                }
                Ask::Reload => {
                    let _ = view.load_url(SITE);
                }
                Ask::Quit => *flow = ControlFlow::Exit,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens the real page, needs the network and no account:
    /// `cargo test --lib apples_page -- --ignored`.
    #[test]
    #[ignore = "opens music.apple.com"]
    fn apples_page_offers_a_player() {
        let player = MusicPlayer::start().unwrap();
        let first = player
            .messages
            .recv_timeout(Duration::from_secs(45))
            .expect("the page never created its player");
        assert_eq!(first.seq, 0);
    }

    /// The daemon's own commands on the real page, with the preview it gives
    /// anyone. Muted: `MELBA_TEST_SONGS=<id>,<id> cargo test --lib
    /// apples_player -- --ignored`.
    #[test]
    #[ignore = "plays a preview on music.apple.com"]
    fn apples_player_obeys_every_command_unseen() {
        let songs = std::env::var("MELBA_TEST_SONGS").expect("two song ids");
        let (first, second) = songs.split_once(',').expect("two song ids");
        let mut player = MusicPlayer::start().unwrap();
        // Previews play without a sign-in; only the script asks for one.
        player.run(
            "(function f() { if (!window.__melba || !window.MusicKit) return setTimeout(f, 50); \
             try { Object.defineProperty(MusicKit.getInstance(), 'isAuthorized', \
             { get: () => true }); } catch (e) { setTimeout(f, 50); } })()"
                .into(),
        );
        fn open(player: &mut MusicPlayer, song: &str, at: u64) {
            player.opening = Some((song.into(), at, 0.0));
            if player.ready {
                player.send_open();
            }
        }
        fn next(player: &mut MusicPlayer, what: &str, wanted: impl Fn(&Report) -> bool) -> Report {
            let deadline = std::time::Instant::now() + Duration::from_secs(12);
            let mut last = None;
            while std::time::Instant::now() < deadline {
                if let Some(report) = player.poll(Duration::from_millis(500)).unwrap() {
                    if wanted(&report) {
                        println!("{what}: {report:?}");
                        return report;
                    }
                    last = Some(report);
                }
            }
            panic!("{what}: last report was {last:?}");
        }
        let playing = |r: &Report| r.state == PageState::Playing;
        let paused = |r: &Report| r.state == PageState::Paused;
        open(&mut player, first, 10_000);
        let start = next(&mut player, "opened at 10 s", playing);
        assert!((10_000..12_000).contains(&start.position_ms));
        next(&mut player, "advancing", |r| r.position_ms > 11_500);
        // Nothing between these: each must survive the one before it.
        player.seek(20_000);
        player.pause();
        let held = next(&mut player, "sought and paused", paused);
        assert!((20_000..21_000).contains(&held.position_ms));
        player.seek(40_000);
        let held = next(&mut player, "sought while paused", |r| {
            r.position_ms >= 39_000
        });
        assert_eq!(held.state, PageState::Paused);
        player.resume();
        player.pause();
        player.resume();
        next(&mut player, "resumed", |r| {
            playing(r) && r.position_ms > 40_500
        });
        open(&mut player, first, 0);
        open(&mut player, second, 0);
        let other = next(&mut player, "replaced", |r| {
            playing(r) && r.position_ms > 300
        });
        assert!(other.position_ms < 3_000);
        player.stop();
        open(&mut player, first, 0);
        let again = next(&mut player, "reopened after a stop", playing);
        player.seek(again.duration_ms - 2_000);
        next(&mut player, "finished", |r| r.state == PageState::Finished);
    }
}
