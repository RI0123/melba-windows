//! The worker against a daemon answering on a private pipe.
use super::*;
use crate::pipe_bus::private_service;
use melba_ipc::rpc::{self, Request};
use serde_json::{Value, json};
use std::sync::Mutex;

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

fn fake_daemon(service: &str) -> Calls {
    let calls = Calls::default();
    let log = calls.clone();
    let server = melba_ipc::Server::bind(service).unwrap();
    std::thread::spawn(move || {
        rpc::serve(server, move |request| match request {
            Request::Properties => Ok(json!({
                "PlaybackStatus": "Playing",
                "Position": 61_000_000,
                "LoopStatus": "Track",
                "Shuffle": true,
                "Volume": 0.5,
                "Metadata": {
                    "mpris:trackid": "/org/mpris/MediaPlayer2/melba/Track/3",
                    "mpris:length": 180_000_000,
                    "xesam:url": "stream:202",
                    "xesam:title": "Second",
                    "xesam:artist": ["Artist"],
                    "melba:idx": 1,
                    "melba:queue": ["stream:101", "stream:202", "stream:303"],
                    "melba:titles": ["First", "Second", "Third"],
                    "melba:artists": ["Artist", "Artist", "Artist"],
                    "melba:artUrls": ["", "", ""],
                    "melba:nextIndices": [2, 0],
                    "melba:daemonVersion": env!("CARGO_PKG_VERSION"),
                },
            })),
            Request::Call { method, args } => {
                let refused = method == "MelbaPlayQueued";
                let answer = match method.as_str() {
                    "MelbaAudioDevices" => {
                        json!(json!({ "current": "auto", "devices": [] }).to_string())
                    }
                    _ => Value::Null,
                };
                log.lock().unwrap().push((method, args));
                if refused {
                    return Err(rpc::Error::invalid_args("queue selection out of range"));
                }
                Ok(answer)
            }
            Request::Set { property, value } => {
                log.lock().unwrap().push((property, value));
                Ok(Value::Null)
            }
        })
    });
    calls
}

fn worker(events: Sender<Event>) -> DaemonWorker {
    DaemonWorker::new(
        events,
        crate::backend::Waker::default(),
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        crate::settings::ProxyConfig::Off,
        DaemonDirs::default(),
    )
}

#[test]
fn state_and_commands_cross_the_pipe() {
    let (service, _turn) = private_service();
    let (events, received) = std::sync::mpsc::channel();
    let mut worker = worker(events);
    assert!(!worker.daemon_available());
    assert!(worker.mpris_owner().is_none());

    let calls = fake_daemon(&service);
    assert!(worker.daemon_available());
    assert!(worker.mpris_owner().is_some());
    assert!(worker.poll_daemon());
    let local = &worker.local;
    assert_eq!(local.playback, Playback::Playing);
    assert_eq!(local.position_ms, 61_000);
    assert_eq!(local.repeat, RepeatMode::Track);
    assert!(local.shuffle);
    let track = local.track.as_ref().unwrap();
    assert_eq!(track.uri, "melba:track:202");
    assert_eq!(track.duration_ms, 180_000);
    assert_eq!(track.artists[0].name, "Artist");
    assert_eq!(worker.queue_uris.len(), 3);
    assert_eq!(worker.queue_next, Some(vec![2, 0]));

    worker.handle_player(PlayerCommand::Load(LoadSpec {
        uris: vec!["melba:track:101".into(), "melba:track:202".into()],
        offset_index: Some(1),
        position_ms: 500,
        play: true,
        ..Default::default()
    }));
    worker.handle_player(PlayerCommand::Seek(9_000));
    worker.handle_player(PlayerCommand::Shuffle(false));
    worker.handle_player(PlayerCommand::Toggle);
    assert!(worker.call_string("MelbaAudioDevices", ()).is_ok());
    assert_eq!(
        *calls.lock().unwrap(),
        [
            (
                "MelbaLoadQueue".into(),
                json!([["stream:101", "stream:202"], 1, 500, true])
            ),
            (
                "SetPosition".into(),
                json!(["/org/mpris/MediaPlayer2/melba/Track/3", 9_000_000])
            ),
            ("Shuffle".into(), json!(false)),
            ("PlayPause".into(), Value::Null),
            ("MelbaAudioDevices".into(), Value::Null),
        ]
    );
    // The daemon's refusal reaches the person as the same words as on a bus.
    worker.handle_player(PlayerCommand::PlayQueued {
        index: 9,
        uri: "melba:track:101".into(),
    });
    assert!(received.try_iter().any(|event| matches!(
        event,
        Event::Error(message) if message == "The queue selection is no longer valid."
    )));
}

/// The app forgets its player when signed out, so each sign-in must offer it
/// again, and a daemon that starts late must still be offered.
#[test]
fn every_sign_in_offers_the_player_again() {
    let (service, _turn) = private_service();
    let (events, received) = std::sync::mpsc::channel();
    let mut worker = worker(events);
    let offers = || {
        received
            .try_iter()
            .filter_map(|event| match event {
                Event::Playback(LocalPlayback::Ready { .. }) => Some(true),
                Event::Playback(_) => Some(false),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    worker.announce_playback();
    worker.announce_playback();
    assert_eq!(offers(), [false], "no daemon yet, said once");

    let _calls = fake_daemon(&service);
    assert!(worker.poll_daemon());
    worker.announce_playback();
    worker.announce_playback();
    assert_eq!(offers(), [true], "a late daemon, said once");

    let command = std::process::Command::new("melba-test-no-such-program");
    let (auth_events, _auth) = tokio::sync::mpsc::unbounded_channel();
    worker.sign_in = Some(crate::daemon_sign_in::SignIn::start(
        0,
        false,
        command,
        auth_events,
    ));
    worker.authentication_event(0, melba_auth::Event::Complete);
    worker.announce_playback();
    assert_eq!(offers(), [true], "signed in: offered again");
}
