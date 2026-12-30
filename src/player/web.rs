//! Playing a subscription track through Apple's web player (`crate::webview`).
//! The page owns the audio; this loop owns the queue, the commands and what
//! frontends are told, exactly as `play_controlled` does for a decoded source.
use super::*;
use crate::webview::{MusicPage, MusicPlayer, PageState, Report};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(50);
/// From asking for a track to hearing it, on a cold page and a slow network.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// The page reports four times a second. This long without one, it is gone.
const SILENCE: Duration = Duration::from_secs(20);
/// A pause nobody asked for here (another device took over the account) is
/// believed only once it has lasted; play and seek pass through the same state.
const FOREIGN_PAUSE: Duration = Duration::from_secs(1);

pub(super) struct Turn<'a> {
    pub shared: &'a Arc<Shared>,
    pub rx: &'a Commands,
    pub backwards: &'a mut bool,
    pub stopped: &'a mut bool,
}

impl Turn<'_> {
    /// Play the selected track to its end or until a command ends it.
    /// `Ok(None)`: a command changed the selection before anything was heard.
    /// An error means it never started, and leaves the fallback to the caller.
    pub fn play(
        &mut self,
        player: &mut Option<MusicPlayer>,
        orig: &str,
        id: &str,
    ) -> Result<Option<Flow>, String> {
        if let Some(outcome) = self.wait_until_wanted(orig, id) {
            return Ok(outcome);
        }
        let mut page = match player.take() {
            Some(page) => page,
            None => MusicPlayer::start()?,
        };
        let result = self.run(&mut page, orig, id);
        page.stop();
        // A page that failed is not trusted with the next track.
        if result.is_ok() {
            *player = Some(page);
        }
        result
    }

    /// While the player is paused before this track ever started, describe it
    /// without loading a browser page for it. `Some` ends the turn.
    fn wait_until_wanted(&mut self, orig: &str, id: &str) -> Option<Option<Flow>> {
        if !self.shared.start_paused.load(Ordering::SeqCst) {
            return None;
        }
        self.shared.set_state(PlayState::Paused);
        self.shared
            .set_exact_pos_ms(self.parked_seek().unwrap_or(0));
        let duration = crate::musickit::lookup_song(id)
            .ok()
            .and_then(|song| song["durationMs"].as_u64())
            .unwrap_or(0);
        self.describe(orig, duration);
        match wait_while_paused(self.shared, self.rx, self.backwards, None) {
            Paused::Resumed => None,
            Paused::Reselected => Some(None),
            Paused::Quit => Some(Some(Flow::Quit)),
        }
    }

    fn parked_seek(&self) -> Option<u64> {
        let here = *self.shared.idx.lock().unwrap_or_else(|e| e.into_inner());
        self.shared
            .pending_seek
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|(index, _)| *index == here)
            .map(|(_, ms)| ms)
    }

    /// Publish what plays. The page does not say which rate it was served, so
    /// none is claimed.
    fn describe(&self, orig: &str, dur_ms: u64) {
        *self.shared.source.lock().unwrap_or_else(|e| e.into_inner()) = Some(SourceFormat {
            path: orig.to_owned(),
            codec: "aac".into(),
            rate: 0,
            channels: 2,
            bits: 0,
            dur_ms,
        });
        self.shared.source_opened.store(true, Ordering::SeqCst);
        self.shared.dur_ms.store(dur_ms, Ordering::SeqCst);
    }

    fn volume(&self) -> f64 {
        f64::from_bits(self.shared.volume.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    /// Windows mixes the page's sound with everything else.
    fn publish_verdict(&self, volume: f64) {
        let verdict = if volume < 0.999 { "DSP" } else { "SHARED" };
        *self
            .shared
            .verdict
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = verdict.into();
    }

    fn run(
        &mut self,
        page: &mut dyn MusicPage,
        orig: &str,
        id: &str,
    ) -> Result<Option<Flow>, String> {
        let mut volume = self.volume();
        self.publish_verdict(volume);
        if require_block(self.shared) {
            return Ok(None);
        }
        let mut start = self.parked_seek().unwrap_or(0);
        page.open(id, start, volume)?;
        let asked = Instant::now();
        let first = loop {
            if source_commands(self.shared, self.rx, self.backwards, &None, self.stopped) {
                return Ok(None);
            }
            let sought = self.parked_seek().unwrap_or(0);
            if sought != start {
                start = sought;
                page.open(id, start, volume)?;
            }
            if let Some(report) = page.poll(TICK)? {
                if let Some(error) = report.error {
                    return Err(format!("Apple Music: {error}"));
                }
                if report.state == PageState::Playing {
                    break report;
                }
            }
            if asked.elapsed() > START_TIMEOUT {
                return Err("Apple Music did not start the track in time".into());
            }
        };
        *self
            .shared
            .pending_seek
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self.shared.sink.lock().unwrap_or_else(|e| e.into_inner()) = "default".into();
        self.describe(orig, first.duration_ms);
        self.shared.set_exact_pos_ms(first.position_ms);
        self.shared.play_seq.fetch_add(1, Ordering::SeqCst);
        self.shared.set_state(PlayState::Playing);
        *self.backwards = false;

        let mut clock = Clock::new(&first);
        let mut heard = Instant::now();
        let mut foreign_pause: Option<Instant> = None;
        // Pressed while the page was still loading.
        let mut command = self
            .shared
            .start_paused
            .swap(false, Ordering::SeqCst)
            .then_some(Cmd::Pause);
        loop {
            let next = match command.take() {
                Some(command) => Ok(command),
                None => self.rx.try_recv(),
            };
            match next {
                Ok(command) => {
                    if let Some(flow) = self.command(page, command, &mut clock) {
                        return Ok(Some(flow));
                    }
                    heard = Instant::now();
                    foreign_pause = None;
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Ok(Some(Flow::Quit)),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            let wanted = self.volume();
            if wanted != volume {
                volume = wanted;
                page.volume(volume);
                self.publish_verdict(volume);
                if require_block(self.shared) {
                    return Ok(Some(Flow::Reload));
                }
            }
            let playing = self.shared.play_state() == PlayState::Playing;
            match page.poll(TICK) {
                Ok(Some(report)) => {
                    heard = Instant::now();
                    if let Some(error) = report.error {
                        return Ok(Some(self.failed(&error)));
                    }
                    if report.duration_ms > 0 {
                        self.shared
                            .dur_ms
                            .store(report.duration_ms, Ordering::SeqCst);
                    }
                    match report.state {
                        // Its position is still the previous command's.
                        PageState::Working => continue,
                        PageState::Finished => return Ok(Some(Flow::Ended)),
                        PageState::Paused if playing => {
                            let since = *foreign_pause.get_or_insert_with(Instant::now);
                            if since.elapsed() >= FOREIGN_PAUSE {
                                self.shared.set_state(PlayState::Paused);
                            }
                        }
                        PageState::Playing => {
                            foreign_pause = None;
                            self.shared.set_state(PlayState::Playing);
                        }
                        _ => foreign_pause = None,
                    }
                    clock.observe(&report);
                }
                Ok(None) if playing && heard.elapsed() > SILENCE => {
                    return Ok(Some(self.failed("the page stopped responding")));
                }
                Ok(None) => {}
                Err(error) => return Ok(Some(self.failed(&error))),
            }
            self.shared.set_exact_pos_ms(clock.now());
        }
    }

    /// A track that breaks off midway is skipped, with the reason on show.
    fn failed(&self, error: &str) -> Flow {
        crate::diag::warn("web_playback_failed", &[("reason", error)]);
        *self
            .shared
            .verdict
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = format!("Apple Music: {error}");
        Flow::Ended
    }

    fn command(
        &mut self,
        page: &mut dyn MusicPage,
        command: Cmd,
        clock: &mut Clock,
    ) -> Option<Flow> {
        let shared = self.shared;
        let jump = |index: usize| {
            *shared.pending_idx.lock().unwrap_or_else(|e| e.into_inner()) = Some(index);
            Some(Flow::Ended)
        };
        match command {
            Cmd::Pause => {
                page.pause();
                clock.hold();
                shared.set_state(PlayState::Paused);
            }
            Cmd::Play | Cmd::Resume => {
                if shared.play_state() == PlayState::Paused {
                    page.resume();
                    shared.set_state(PlayState::Playing);
                }
            }
            Cmd::Stop => return Some(Flow::Stopped),
            Cmd::Quit => return Some(Flow::Quit),
            command @ (Cmd::Next | Cmd::Prev) => {
                if shared.play_state() == PlayState::Paused {
                    shared.start_paused.store(true, Ordering::SeqCst);
                }
                let mut backwards = false;
                drain_skips(
                    shared,
                    self.rx,
                    &mut backwards,
                    None,
                    SkipDirection::of(&command),
                );
                return Some(if backwards {
                    Flow::Previous
                } else {
                    Flow::Reload
                });
            }
            Cmd::Seek(mut ms) => {
                while let Some(later) = self.rx.take_seek() {
                    ms = later;
                }
                page.seek(ms);
                clock.set(ms);
                shared.set_exact_pos_ms(ms);
                shared.record_seeked(ms);
            }
            // The page follows the system's default output, whichever device
            // decoded sources are sent to.
            Cmd::SetDevice(device) => {
                *shared.device.lock().unwrap_or_else(|e| e.into_inner()) = device;
            }
            Cmd::Shuffle(on) => shared.shuffle.store(on, Ordering::SeqCst),
            Cmd::SetLoop(mode) => shared.repeat.store(mode, Ordering::SeqCst),
            Cmd::Enqueue(paths) => {
                shared
                    .queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(paths);
                persist_queue(shared);
            }
            Cmd::PlayNext(paths) => play_next_queue(shared, paths),
            Cmd::Reorder { from, to } => reorder_queue(shared, from, to),
            Cmd::Clear => clear_queue(shared),
            Cmd::OpenUri(path) => {
                let index = {
                    let mut queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                    queue.push(path);
                    queue.len() - 1
                };
                return jump(index);
            }
            Cmd::LoadTrack(index) if goto_valid(shared, index) => return jump(index),
            Cmd::LoadTrack(_) => {}
            Cmd::LoadQueue(load) => {
                if apply_queue_load(shared, load) {
                    return Some(Flow::Reload);
                }
            }
            Cmd::PlayQueued { row, uri } => {
                if select_queued(shared, row, &uri) {
                    return Some(Flow::Reload);
                }
            }
        }
        None
    }
}

/// The playing position between two reports.
struct Clock {
    ms: u64,
    /// When `ms` was true; `None` while the page is not advancing.
    at: Option<Instant>,
}

impl Clock {
    fn new(report: &Report) -> Self {
        let mut clock = Self { ms: 0, at: None };
        clock.observe(report);
        clock
    }
    fn observe(&mut self, report: &Report) {
        self.ms = report.position_ms;
        self.at = (report.state == PageState::Playing).then(Instant::now);
    }
    fn set(&mut self, ms: u64) {
        self.ms = ms;
        self.at = None;
    }
    fn hold(&mut self) {
        self.ms = self.now();
        self.at = None;
    }
    fn now(&self) -> u64 {
        // Reports are frequent, so a longer gap is a stall, not playback.
        self.ms
            + self
                .at
                .map_or(0, |at| at.elapsed().as_millis().min(1000) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A page that does as it is told, instantly.
    #[derive(Default)]
    struct Fake {
        log: Vec<String>,
        state: Option<PageState>,
        position: u64,
        error: Option<String>,
        /// Commands sent to the player once this many polls have happened.
        script: Vec<(usize, Cmd)>,
        polls: usize,
        pauses_itself_at: Option<usize>,
        ends_at: Option<usize>,
        /// What the player showed at each poll.
        shared: Option<Arc<Shared>>,
        states: Vec<PlayState>,
        tx: Option<mpsc::Sender<Cmd>>,
    }

    impl MusicPage for Fake {
        fn open(&mut self, song: &str, at_ms: u64, _: f64) -> Result<(), String> {
            self.log.push(format!("open {song} {at_ms}"));
            self.state = Some(PageState::Playing);
            self.position = at_ms;
            Ok(())
        }
        fn pause(&mut self) {
            self.log.push("pause".into());
            self.state = Some(PageState::Paused);
        }
        fn resume(&mut self) {
            self.log.push("resume".into());
            self.state = Some(PageState::Playing);
        }
        fn seek(&mut self, ms: u64) {
            self.log.push(format!("seek {ms}"));
            self.position = ms;
        }
        fn volume(&mut self, volume: f64) {
            self.log.push(format!("volume {volume}"));
        }
        fn stop(&mut self) {}
        fn poll(&mut self, _: Duration) -> Result<Option<Report>, String> {
            // Give the command thread a moment to pass on what was sent.
            std::thread::sleep(Duration::from_millis(20));
            self.polls += 1;
            self.states.push(self.shared.as_ref().unwrap().play_state());
            if self.pauses_itself_at == Some(self.polls) {
                self.state = Some(PageState::Paused);
            }
            if self.ends_at == Some(self.polls) {
                self.state = Some(PageState::Finished);
            }
            while self.script.first().is_some_and(|(at, _)| *at <= self.polls) {
                let (_, command) = self.script.remove(0);
                self.tx.as_ref().unwrap().send(command).unwrap();
            }
            assert!(self.polls < 500, "the turn never ended: {:?}", self.log);
            Ok(self.state.map(|state| Report {
                state,
                position_ms: self.position,
                duration_ms: 200_000,
                error: self.error.clone(),
            }))
        }
    }

    struct Outcome {
        shared: Arc<Shared>,
        flow: Result<Option<Flow>, String>,
        log: Vec<String>,
        states: Vec<PlayState>,
    }

    fn turn(prepare: impl FnOnce(&Shared, &mut Fake)) -> Outcome {
        let shared = Shared::new();
        *shared.queue.lock().unwrap_or_else(|e| e.into_inner()) =
            vec!["stream:1".into(), "stream:2".into()];
        let (tx, rx) = mpsc::channel();
        let mut page = Fake {
            tx: Some(tx.clone()),
            shared: Some(shared.clone()),
            ..Default::default()
        };
        prepare(&shared, &mut page);
        let rx = Commands::routed(shared.clone(), rx);
        let (mut backwards, mut stopped) = (false, false);
        let flow = Turn {
            shared: &shared,
            rx: &rx,
            backwards: &mut backwards,
            stopped: &mut stopped,
        }
        .run(&mut page, "stream:1", "1");
        let log = std::mem::take(&mut page.log);
        let states = std::mem::take(&mut page.states);
        // The command thread ends with its last sender.
        drop((page, tx));
        Outcome {
            shared,
            flow,
            log,
            states,
        }
    }

    #[test]
    fn a_track_starts_where_it_was_parked_and_reports_the_shared_mixer() {
        let done = turn(|shared, page| {
            *shared
                .pending_seek
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((0, 42_000));
            page.script = vec![(5, Cmd::Stop)];
        });
        assert!(done.flow == Ok(Some(Flow::Stopped)));
        assert_eq!(done.log, ["open 1 42000"]);
        assert_eq!(
            *done
                .shared
                .verdict
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            "SHARED"
        );
        assert_eq!(
            *done.shared.sink.lock().unwrap_or_else(|e| e.into_inner()),
            "default"
        );
        assert_eq!(done.shared.dur_ms.load(Ordering::SeqCst), 200_000);
        assert!(done.shared.audible_pos_ms() >= 42_000);
        assert_eq!(done.shared.play_seq.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn transport_commands_reach_the_page_in_order() {
        let done = turn(|_, page| {
            page.script = vec![
                (3, Cmd::Pause),
                (6, Cmd::Resume),
                (9, Cmd::Seek(90_000)),
                (12, Cmd::SetDevice("default".into())),
                (15, Cmd::Next),
            ];
        });
        assert!(done.flow == Ok(Some(Flow::Reload)));
        assert_eq!(done.log, ["open 1 0", "pause", "resume", "seek 90000"]);
        assert_eq!(
            *done.shared.idx.lock().unwrap_or_else(|e| e.into_inner()),
            1,
            "Next moved the cursor"
        );
        assert_eq!(
            *done.shared.device.lock().unwrap_or_else(|e| e.into_inner()),
            "default"
        );
    }

    #[test]
    fn a_track_that_never_starts_is_left_to_the_fallback() {
        let done = turn(|_, page| page.error = Some("CONTENT_UNAVAILABLE".into()));
        assert!(
            matches!(&done.flow, Err(e) if e.contains("CONTENT_UNAVAILABLE")),
            "playback must not be reported"
        );
        assert_eq!(done.shared.play_seq.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn requiring_bitperfect_output_refuses_the_page() {
        let done = turn(|shared, _| shared.require_bitperfect.store(true, Ordering::SeqCst));
        assert!(done.flow == Ok(None));
        assert!(done.log.is_empty(), "nothing may play: {:?}", done.log);
        assert!(done.shared.bitperfect_blocked.load(Ordering::SeqCst));
    }

    #[test]
    fn a_pause_made_elsewhere_is_shown_once_it_lasts() {
        let done = turn(|_, page| {
            page.pauses_itself_at = Some(5);
            // Polls are 20 ms apart; a second passes before the check.
            page.script = vec![(20, Cmd::Seek(7)), (90, Cmd::Stop)];
        });
        assert!(done.flow == Ok(Some(Flow::Stopped)));
        assert_eq!(done.states[10], PlayState::Playing, "a passing state");
        assert_eq!(done.states[85], PlayState::Paused);
    }

    #[test]
    fn the_end_of_a_track_moves_on_and_attenuation_is_reported() {
        let done = turn(|shared, page| {
            shared.volume.store(0.5f64.to_bits(), Ordering::SeqCst);
            page.ends_at = Some(4);
        });
        assert!(done.flow == Ok(Some(Flow::Ended)));
        assert_eq!(
            *done
                .shared
                .verdict
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            "DSP"
        );
    }
}
