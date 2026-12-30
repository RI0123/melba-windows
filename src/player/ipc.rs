//! The daemon's control surface on Windows: the MPRIS methods and properties,
//! by the same names and with the same meaning, over a per-user pipe. The
//! desktop app forwards them to the system media controls.
use super::*;
use melba_ipc::rpc::{self, Error, Request};
use melba_ipc::Server;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const FRONTEND_STARTUP_GRACE: Duration = Duration::from_secs(5);

/// Serve frontends until Quit. `tx` sends verbs into the playback thread.
pub fn serve(
    shared: Arc<Shared>,
    tx: Sender<Cmd>,
    rx: Receiver<Cmd>,
    device: String,
    paused: bool,
    require_bitperfect: bool,
    exit_with_frontends: bool,
) -> Result<(), String> {
    let server = Server::bind(&rpc::service()).map_err(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse => {
            "another `melbad serve` is running (use `melbad ctl quit` \
                                          to stop it)"
                .to_string()
        }
        _ => format!("control pipe: {e}"),
    })?;
    // Never open audio or restore playback before owning the control name.
    shared
        .require_bitperfect
        .store(require_bitperfect, Ordering::SeqCst);
    shared.start_paused.store(paused, Ordering::SeqCst);
    let playback = shared.clone();
    let (playback_done_tx, playback_done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        playback_thread(playback, rx, device);
        let _ = playback_done_tx.send(());
    });
    let control = Control {
        shared: shared.clone(),
        tx: Mutex::new(tx.clone()),
    };
    std::thread::spawn(move || rpc::serve(server, move |request| control.answer(request)));

    let lease_path = exit_with_frontends
        .then(melba_core::try_frontend_lease_path)
        .flatten();
    if exit_with_frontends && lease_path.is_none() {
        crate::diag::warn(
            "frontend_lease_unavailable",
            &[("reason", "no state directory for this user")],
        );
    }
    let started_at = Instant::now();
    let mut saw_frontend = false;
    while !shared.quit.load(Ordering::SeqCst) {
        if let Some(path) = lease_path.as_deref() {
            if melba_core::any_frontend_active_at(path) {
                saw_frontend = true;
            } else if saw_frontend || started_at.elapsed() >= FRONTEND_STARTUP_GRACE {
                shared.quit.store(true, Ordering::SeqCst);
                tx.send(Cmd::Quit).ok();
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    // Leaving `serve` ends the process, so the page's browser goes with it.
    let _ = playback_done_rx.recv_timeout(Duration::from_secs(2));
    Ok(())
}

struct Control {
    shared: Arc<Shared>,
    tx: Mutex<Sender<Cmd>>,
}

/// D-Bus checks a call against the method's signature; here serde does.
fn args<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|e| Error::new("InvalidSignature", e.to_string()))
}

impl Control {
    fn answer(&self, request: Request) -> Result<Value, Error> {
        match request {
            Request::Call { method, args } => self.call(&method, args),
            Request::Properties => Ok(self.properties()),
            Request::Set { property, value } => self.set(&property, value),
        }
    }

    fn send(&self, command: Cmd) -> Result<Value, Error> {
        self.tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(command)
            .map(|()| Value::Null)
            .map_err(|_| Error::failed("playback worker unavailable"))
    }

    fn entries(uris: &[String]) -> Vec<PathBuf> {
        uris.iter().filter_map(|uri| queue_entry(uri)).collect()
    }

    fn take_over(&self, device: &str) -> Result<(), Error> {
        let sink = self
            .shared
            .sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if device != sink && device.starts_with("hw:") {
            audio::release_for_takeover(device).map_err(Error::failed)?;
        }
        Ok(())
    }

    fn call(&self, method: &str, value: Value) -> Result<Value, Error> {
        let shared = &self.shared;
        match method {
            "Play" => self.send(Cmd::Play),
            "Pause" => self.send(Cmd::Pause),
            "PlayPause" => self.send(if shared.play_state() == PlayState::Playing {
                Cmd::Pause
            } else {
                Cmd::Play
            }),
            "Stop" => self.send(Cmd::Stop),
            "Next" => self.send(Cmd::Next),
            "Previous" => self.send(Cmd::Prev),
            "Seek" => {
                let (by_us,): (i64,) = args(value)?;
                let target = (shared.audible_pos_ms() as i64).saturating_add(by_us / 1000);
                self.send(Cmd::Seek(target.max(0) as u64))
            }
            "SetPosition" => {
                let (track, us): (String, i64) = args(value)?;
                // A controller that seeks a track already left must not move
                // the new one.
                if track != track_id(shared) {
                    return Ok(Value::Null);
                }
                self.send(Cmd::Seek((us / 1000).max(0) as u64))
            }
            "OpenUri" => {
                let (uri,): (String,) = args(value)?;
                if let Some(entry) = queue_entry(&uri) {
                    self.send(Cmd::OpenUri(entry))
                } else if crate::frontend::is_link(&uri) {
                    crate::frontend::forward(Some(&uri))
                        .map(|()| Value::Null)
                        .map_err(Error::failed)
                } else {
                    Err(Error::invalid_args("unsupported playback URI"))
                }
            }
            "MelbaLoadQueue" => {
                let (uris, index, position_ms, play): (Vec<String>, u32, u32, bool) = args(value)?;
                if index as usize >= uris.len() {
                    return Err(Error::invalid_args("queue selection out of range"));
                }
                let paths = Self::entries(&uris);
                if paths.len() != uris.len() {
                    return Err(Error::invalid_args("unsupported queue URI"));
                }
                self.send(Cmd::LoadQueue(QueueLoad {
                    paths,
                    index: index as usize,
                    position_ms,
                    play,
                }))
            }
            "MelbaPlayQueued" => {
                let (row, uri): (u32, String) = args(value)?;
                self.send(Cmd::PlayQueued {
                    row: row as usize,
                    uri,
                })
            }
            "MelbaGoTo" => {
                let (index,): (u32,) = args(value)?;
                self.send(Cmd::LoadTrack(index as usize))
            }
            "MelbaQueueReorder" => {
                let (from, to): (u32, u32) = args(value)?;
                self.send(Cmd::Reorder {
                    from: from as usize,
                    to: to as usize,
                })
            }
            "MelbaQueueClear" => self.send(Cmd::Clear),
            // Everything goes, the playing entry included; see the bus version.
            "MelbaQueueEmpty" => {
                shared
                    .queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                *shared.idx.lock().unwrap_or_else(|e| e.into_inner()) = 0;
                shared
                    .order
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset();
                clear_current_metadata(shared);
                self.send(Cmd::Stop)?;
                self.send(Cmd::Clear)
            }
            "MelbaEnqueue" | "MelbaPlayNext" => {
                let (uris,): (Vec<String>,) = args(value)?;
                let paths = Self::entries(&uris);
                if paths.is_empty() {
                    return Ok(Value::Null);
                }
                self.send(if method == "MelbaEnqueue" {
                    Cmd::Enqueue(paths)
                } else {
                    Cmd::PlayNext(paths)
                })
            }
            "MelbaAudioDevices" => {
                let current = shared
                    .device
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let payload = json!({ "current": current, "devices": audio::list_devices() });
                Ok(Value::String(payload.to_string()))
            }
            // The picker's choice is saved; `MelbaSetDevice` lasts for this run.
            "MelbaSetAudioDevice" | "MelbaSetDevice" => {
                let (device,): (String,) = args(value)?;
                self.take_over(&device)?;
                if method == "MelbaSetAudioDevice" {
                    crate::config::set_audio_device(&device).map_err(Error::invalid_args)?;
                }
                self.send(Cmd::SetDevice(device))
            }
            "MelbaStopManagedWrapper" => crate::wrapper::stop()
                .map(|()| Value::Null)
                .map_err(Error::failed),
            "MelbaQuitIfIdle" if melba_core::any_frontend_active() => Ok(Value::Null),
            "Quit" | "MelbaQuitIfIdle" => {
                shared.quit.store(true, Ordering::SeqCst);
                self.send(Cmd::Quit)
            }
            "Raise" => crate::frontend::forward(None)
                .map(|()| Value::Null)
                .map_err(Error::failed),
            _ => Err(Error::new("UnknownMethod", format!("no method {method}"))),
        }
    }

    fn properties(&self) -> Value {
        let shared = &self.shared;
        json!({
            "PlaybackStatus": player_status(shared),
            "Position": shared.audible_pos_ms() as i64 * 1000,
            "Metadata": metadata(shared),
            "LoopStatus": match shared.repeat.load(Ordering::SeqCst) {
                1 => "Playlist",
                2 => "Track",
                _ => "None",
            },
            "Shuffle": shared.shuffle.load(Ordering::SeqCst),
            "Volume": f64::from_bits(shared.volume.load(Ordering::SeqCst)),
            "CanGoNext": can_go_next(shared),
            "CanGoPrevious": can_go_previous(shared),
        })
    }

    fn set(&self, property: &str, value: Value) -> Result<Value, Error> {
        let shared = &self.shared;
        match property {
            "LoopStatus" => {
                let mode = match args::<String>(value)?.as_str() {
                    "Playlist" => 1,
                    "Track" => 2,
                    _ => 0,
                };
                shared.repeat.store(mode, Ordering::SeqCst);
            }
            "Shuffle" => shared.shuffle.store(args(value)?, Ordering::SeqCst),
            "Volume" => {
                let volume = args::<f64>(value)?.clamp(0.0, 1.0);
                shared.volume.store(volume.to_bits(), Ordering::SeqCst);
            }
            _ => {
                return Err(Error::new(
                    "UnknownProperty",
                    format!("no writable property {property}"),
                ))
            }
        }
        Ok(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn control() -> (Control, mpsc::Receiver<Cmd>) {
        let (tx, rx) = mpsc::channel();
        let shared = Shared::new();
        (
            Control {
                shared,
                tx: Mutex::new(tx),
            },
            rx,
        )
    }

    fn call(control: &Control, method: &str, value: Value) -> Result<Value, Error> {
        control.answer(Request::Call {
            method: method.into(),
            args: value,
        })
    }

    #[test]
    fn a_queue_load_is_checked_before_it_reaches_the_player() {
        let (control, rx) = control();
        for (bad, name) in [
            (json!([[], 0, 0, true]), "InvalidArgs"),
            (json!([["stream:1"], 1, 0, true]), "InvalidArgs"),
            (json!([["ftp://x"], 0, 0, true]), "InvalidArgs"),
            (json!([["stream:1"], -1, 0, true]), "InvalidSignature"),
            (Value::Null, "InvalidSignature"),
        ] {
            let error = call(&control, "MelbaLoadQueue", bad.clone()).unwrap_err();
            assert!(error.name.ends_with(name), "{bad}: {error}");
        }
        assert!(rx.try_recv().is_err(), "a refused load was still sent");
        let good = json!([["stream:1", "file:///C:/Music/a%20b.flac"], 1, 500, false]);
        call(&control, "MelbaLoadQueue", good).unwrap();
        let Cmd::LoadQueue(load) = rx.try_recv().unwrap() else {
            panic!("not a queue load");
        };
        assert_eq!(load.paths[1], PathBuf::from(r"C:\Music\a b.flac"));
        assert_eq!((load.index, load.position_ms, load.play), (1, 500, false));
    }

    #[test]
    fn a_seek_aimed_at_a_track_already_left_does_nothing() {
        let (control, rx) = control();
        let track = track_id(&control.shared);
        control.shared.play_seq.fetch_add(1, Ordering::SeqCst);
        call(&control, "SetPosition", json!([track, 5_000_000])).unwrap();
        assert!(rx.try_recv().is_err());
        let track = track_id(&control.shared);
        call(&control, "SetPosition", json!([track, 5_000_000])).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Cmd::Seek(5000))));
    }

    #[test]
    fn properties_carry_the_metadata_a_frontend_reads() {
        let (control, _rx) = control();
        *control
            .shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = vec![r"C:\Music\a b.flac".into()];
        let set = |property: &str, value: Value| {
            control.answer(Request::Set {
                property: property.into(),
                value,
            })
        };
        set("Volume", json!(7.5)).unwrap();
        set("LoopStatus", json!("Track")).unwrap();
        assert!(set("Position", json!(1)).is_err());
        let now = control.answer(Request::Properties).unwrap();
        assert_eq!(now["Volume"], 1.0);
        assert_eq!(now["LoopStatus"], "Track");
        assert_eq!(now["PlaybackStatus"], "Stopped");
        let meta = &now["Metadata"];
        assert_eq!(meta["xesam:url"], "file:///C:/Music/a%20b.flac");
        assert_eq!(meta["melba:queue"], json!([r"C:\Music\a b.flac"]));
        assert_eq!(meta["mpris:trackid"], track_id(&control.shared));
        assert_eq!(meta["melba:daemonVersion"], env!("CARGO_PKG_VERSION"));
    }
}
