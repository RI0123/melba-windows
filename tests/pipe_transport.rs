//! Exercise the daemon's real pipe receiver and decoder on Windows, without an
//! account or hardware. The cases mirror tests/transport.rs.
#![cfg(windows)]
use melba_ipc::rpc::Remote;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A daemon with its own directories and its own pipe, so no test reaches the
/// user's player or another test's.
struct Daemon {
    child: Child,
    root: PathBuf,
    service: String,
    remote: Remote,
}

fn isolated(command: &mut Command, root: &Path, service: &str) {
    for (variable, directory) in [
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
    ] {
        command.env(variable, root.join(directory));
    }
    command
        .env("MELBA_IPC_SERVICE", service)
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .stdin(Stdio::null());
}

fn scratch() -> (PathBuf, String) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "melba-pipe-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let root = std::env::temp_dir().join(&name);
    std::fs::create_dir_all(root.join("state/melba")).unwrap();
    (root, name)
}

impl Daemon {
    fn start_in((root, service): (PathBuf, String), arguments: &[&str]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_melbad"));
        isolated(&mut command, &root, &service);
        let child = command
            .args(["serve", "--device", "null"])
            .args(arguments)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let remote = Remote::to(service.clone(), Duration::from_secs(2));
        Self {
            child,
            root,
            service,
            remote,
        }
    }

    fn start(arguments: &[&str]) -> Self {
        Self::start_in(scratch(), arguments)
    }

    fn call(&self, method: &str, arguments: Value) {
        self.remote
            .call(method, arguments)
            .unwrap_or_else(|e| panic!("{method}: {e}"));
    }

    fn load(&self, queue: &[String], index: u32, position_ms: u32, play: bool) {
        self.call("MelbaLoadQueue", json!([queue, index, position_ms, play]));
    }

    #[track_caller]
    fn wait(&self, predicate: impl Fn(&Now) -> bool) -> Now {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let now = self.remote.properties().map(Now);
            match &now {
                Ok(state) if predicate(state) => return now.unwrap(),
                _ if Instant::now() >= deadline => {
                    panic!("daemon did not reach the expected state: {now:?}")
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn cli(&self, arguments: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_melbad"));
        isolated(&mut command, &self.root, &self.service);
        command.args(arguments).output().unwrap()
    }

    fn exit_status(&mut self, within: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "melbad did not exit");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[derive(Debug)]
struct Now(Value);

impl Now {
    fn status(&self) -> &str {
        self.0["PlaybackStatus"].as_str().unwrap()
    }
    fn position_ms(&self) -> i64 {
        self.0["Position"].as_i64().unwrap() / 1000
    }
    fn meta(&self, key: &str) -> &Value {
        &self.0["Metadata"][key]
    }
    fn index(&self) -> u64 {
        self.meta("melba:idx").as_u64().unwrap()
    }
    fn rate(&self) -> u64 {
        self.meta("melba:sampleRate").as_u64().unwrap_or(0)
    }
    fn at(&self, status: &str, index: u64) -> bool {
        self.status() == status && self.index() == index
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name)
}

fn queue() -> Vec<String> {
    ["44k-16bit-art.m4a", "96k-24bit.m4a", "48k-mono-aac.m4a"]
        .iter()
        .map(|name| melba_core::track_uri(&fixture(name).to_string_lossy()))
        .collect()
}

#[test]
fn a_queue_load_keeps_its_selection_and_pause_across_skips() {
    let daemon = Daemon::start(&[]);
    daemon.wait(|now| now.status() == "Stopped");
    let queue = queue();
    daemon.load(&queue, 1, 0, false);
    let selected = daemon.wait(|now| now.at("Paused", 1) && now.rate() == 96_000);
    assert_eq!(selected.meta("xesam:url"), &json!(queue[1]));
    let paths = json!([
        fixture("44k-16bit-art.m4a"),
        fixture("96k-24bit.m4a"),
        fixture("48k-mono-aac.m4a")
    ]);
    assert_eq!(selected.meta("melba:queue"), &paths);
    daemon.call("Next", Value::Null);
    daemon.wait(|now| now.at("Paused", 2) && now.rate() == 48_000);
    daemon.call("Previous", Value::Null);
    daemon.wait(|now| now.at("Paused", 1) && now.rate() == 96_000);
    daemon.load(&queue[..1], 0, 120, false);
    daemon.wait(|now| now.at("Paused", 0) && now.position_ms() == 120);
    for bad in [
        json!([queue, 99, 0, true]),
        json!([["https://invalid.example/not-audio"], 0, 0, true]),
    ] {
        assert!(daemon.remote.call("MelbaLoadQueue", bad).is_err());
    }
    let after = daemon.wait(|_| true);
    assert_eq!(
        after.meta("melba:queue").as_array().unwrap().len(),
        1,
        "invalid loads must not partially change the queue"
    );
}

#[test]
fn previous_skips_sources_that_never_opened() {
    let daemon = Daemon::start(&[]);
    daemon.wait(|now| now.status() == "Stopped");
    let mut queue = queue();
    queue[1] = melba_core::track_uri(&daemon.root.join("missing.m4a").to_string_lossy());
    daemon.load(&queue, 0, 0, false);
    daemon.wait(|now| now.at("Paused", 0) && now.rate() == 44_100);
    daemon.call("Next", Value::Null);
    daemon.wait(|now| now.at("Paused", 2) && now.rate() == 48_000);
    daemon.call("Previous", Value::Null);
    daemon.wait(|now| now.at("Paused", 0) && now.rate() == 44_100);
}

#[test]
fn shuffled_previous_retraces_what_was_played() {
    let daemon = Daemon::start(&[]);
    daemon.wait(|now| now.status() == "Stopped");
    daemon.remote.set("Shuffle", true).unwrap();
    daemon.load(&queue(), 2, 0, false);
    let first = daemon.wait(|now| now.at("Paused", 2) && now.rate() == 48_000);
    let planned = first.meta("melba:nextIndices")[0].as_u64().unwrap();
    daemon.call("Next", Value::Null);
    daemon.wait(|now| now.at("Paused", planned));
    daemon.call("Previous", Value::Null);
    daemon.wait(|now| now.at("Paused", 2));
}

#[test]
fn playback_advances_seeks_and_ends() {
    let daemon = Daemon::start(&[]);
    daemon.wait(|now| now.status() == "Stopped");
    let long = daemon.root.join("silence.wav");
    std::fs::write(&long, silence(20)).unwrap();
    let uri = melba_core::track_uri(&long.to_string_lossy());
    daemon.load(&[uri], 0, 0, true);
    let playing = daemon.wait(|now| now.status() == "Playing" && now.position_ms() > 200);
    daemon.wait(|now| now.position_ms() > playing.position_ms() + 200);
    daemon.call("Pause", Value::Null);
    let paused = daemon.wait(|now| now.status() == "Paused");
    std::thread::sleep(Duration::from_millis(200));
    let still = daemon.wait(|_| true);
    assert!((still.position_ms() - paused.position_ms()).abs() < 100);
    let track = paused.meta("mpris:trackid").clone();
    daemon.call("SetPosition", json!([track, 19_000_000]));
    daemon.wait(|now| now.position_ms() >= 19_000);
    daemon.call("Play", Value::Null);
    daemon.wait(|now| now.status() == "Stopped" && now.index() == 1);
}

/// 44.1 kHz stereo 16-bit silence.
fn silence(seconds: u32) -> Vec<u8> {
    let data = 44_100 * 4 * seconds;
    let mut wav = Vec::with_capacity(data as usize + 44);
    wav.extend(b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(44_100u32.to_le_bytes());
    wav.extend((44_100u32 * 4).to_le_bytes());
    wav.extend(4u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data.to_le_bytes());
    wav.resize(data as usize + 44, 0);
    wav
}

#[test]
fn the_command_line_controls_the_running_daemon() {
    let mut daemon = Daemon::start(&[]);
    daemon.wait(|now| now.status() == "Stopped");
    let second = Daemon::start_in((daemon.root.clone(), daemon.service.clone()), &[]);
    let mut second = std::mem::ManuallyDrop::new(second);
    assert!(
        !second.exit_status(Duration::from_secs(5)).success(),
        "a second daemon must refuse to share the pipe"
    );
    daemon.load(&queue(), 1, 0, false);
    daemon.wait(|now| now.at("Paused", 1));
    let output = daemon.cli(&["now"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(text.contains("96k-24bit"), "{text}");
    let output = daemon.cli(&["ctl", "volume", "0.5"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(daemon.wait(|_| true).0["Volume"], 0.5);
    let output = daemon.cli(&["ctl", "quit"]);
    assert!(output.status.success(), "{output:?}");
    assert!(daemon.exit_status(Duration::from_secs(5)).success());
}

#[test]
fn exit_with_frontends_keeps_the_daemon_until_the_last_lease_drops() {
    let place = scratch();
    let lease = || melba_core::FrontendLease::acquire_in(&place.0.join("state/melba")).unwrap();
    let (desktop, terminal) = (lease(), lease());
    let mut daemon = Daemon::start_in(place.clone(), &["--paused", "--exit-with-frontends"]);
    daemon.wait(|_| true);
    drop(terminal);
    std::thread::sleep(Duration::from_millis(700));
    daemon.call("MelbaQuitIfIdle", Value::Null);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        daemon.child.try_wait().unwrap().is_none(),
        "melbad must stay while a frontend holds a lease"
    );
    drop(desktop);
    let _ = daemon.remote.call("MelbaQuitIfIdle", Value::Null);
    assert!(daemon.exit_status(Duration::from_secs(4)).success());
}
