mod audio;
mod cli;
mod cover;
mod decoder;
mod feeder;
mod info;
mod ipc;
mod mp4;
mod session;
mod ui;
mod view;

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use cpal::Stream;
use cpal::traits::StreamTrait;

use crate::audio::{Controls, open_output};
use crate::cli::{Args, CoverMode, GraphicsMode, OutputVerbosity, Playlist, TopCommand};
#[cfg(not(feature = "cover-window"))]
use crate::cover::CoverArt;
use crate::cover::terminal::TerminalGraphics;
use crate::ipc::{IpcAction, IpcEnvelope, IpcResponse, IpcServer, SharedPlayerState};
use crate::session::{OpenedTrack, Session, Track};
use crate::ui::{Command, Screen, TerminalGuard};
use crate::view::TrackHeader;

#[cfg(feature = "cover-window")]
use crate::cover::window::CoverWindowHandle;

#[cfg(not(feature = "cover-window"))]
#[derive(Clone)]
struct CoverWindowHandle;

#[cfg(not(feature = "cover-window"))]
impl CoverWindowHandle {
    fn set_cover(&self, _title: String, _cover: Option<CoverArt>) {}
    fn set_title(&self, _title: String) {}
}

enum TrackOutcome {
    Finished,
    Next,
    Prev,
    Jump(usize),
    Load(Vec<PathBuf>),
    Quit,
}

struct PlayerOptions {
    initial_volume: u16,
    initial_start: Option<f64>,
    cover_mode: CoverMode,
    graphics: Option<GraphicsMode>,
    verbosity: OutputVerbosity,
    ipc_socket: Option<PathBuf>,
    no_ipc: bool,
    stdio_ipc: bool,
}

/// What lasts from one track to the next while the queue plays.
struct Player {
    cover_mode: CoverMode,
    terminal_graphics: TerminalGraphics,
    screen: Screen,
    /// The window title as last set.
    last_title: String,
    controls: Arc<Controls>,
    cmd_rx: Receiver<Command>,
    ipc_rx: Receiver<IpcEnvelope>,
    shared_state: Arc<RwLock<SharedPlayerState>>,
    window: Option<CoverWindowHandle>,
    terminal_guard: Option<TerminalGuard>,
    /// Lets the key-reading thread read keys only while plim is the foreground job.
    fg_input_enabled: Arc<AtomicBool>,
}

fn main() -> ExitCode {
    ui::install_panic_hook();
    let args = Args::parse();

    if args.info && args.command.is_some() {
        Args::command()
            .error(
                ErrorKind::ArgumentConflict,
                "--info cannot be used with 'ctl'",
            )
            .exit();
    }

    if let Some(TopCommand::Ctl(ctl)) = &args.command {
        return match ipc::run_ctl(ctl) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                ui::write_warning(&format!("plim ctl: {err}"));
                ExitCode::FAILURE
            }
        };
    }

    if args.inputs.is_empty() {
        eprintln!("plim: missing <INPUT> (run 'plim --help' for usage)");
        return ExitCode::FAILURE;
    }

    if args.info {
        let term = view::Term::detect();
        return match info::run(
            &args.inputs,
            &mut io::stdout().lock(),
            &mut io::stderr(),
            term,
        ) {
            Ok(true) => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        };
    }

    let found = match cli::resolve_inputs(&args.inputs) {
        Ok(found) => found,
        Err(err) => {
            ui::write_warning(&format!("plim: {err}"));
            return ExitCode::FAILURE;
        }
    };
    if !args.stdio_ipc {
        for note in found.skip_notices() {
            ui::write_warning(&note);
        }
    }

    let playlist = Playlist::new(found.tracks, args.shuffle, args.loop_playback);
    let cover_mode = args.cover_mode();
    let verbosity = args.output_verbosity();

    let opts = PlayerOptions {
        initial_volume: args.volume,
        initial_start: args.start,
        cover_mode,
        graphics: args.graphics_mode(),
        verbosity,
        ipc_socket: args.ipc,
        no_ipc: args.no_ipc,
        stdio_ipc: args.stdio_ipc,
    };

    ui::install_signal_handlers();
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();

    if opts.cover_mode == CoverMode::Window {
        #[cfg(feature = "cover-window")]
        {
            match cover::window::create_event_loop() {
                Ok((event_loop, window_handle)) => {
                    let worker_cmd_tx = cmd_tx.clone();
                    let worker_window = window_handle.clone();
                    let player_thread = thread::spawn(move || {
                        let code = run_player(
                            playlist,
                            opts,
                            worker_cmd_tx,
                            cmd_rx,
                            Some(worker_window.clone()),
                        );
                        worker_window.close();
                        code
                    });

                    if let Err(err) = cover::window::run_event_loop(event_loop, cmd_tx) {
                        ui::write_warning(&format!("plim: {err}"));
                    }

                    return player_thread.join().unwrap_or(ExitCode::FAILURE);
                }
                Err(err) => {
                    eprintln!("plim: warning: {err} (continuing without cover window)");
                    let mut fallback_opts = opts;
                    fallback_opts.cover_mode = CoverMode::None;
                    return run_player(playlist, fallback_opts, cmd_tx, cmd_rx, None);
                }
            }
        }

        #[cfg(not(feature = "cover-window"))]
        {
            eprintln!(
                "plim: warning: built without 'cover-window' feature (continuing without cover window)"
            );
            let mut fallback_opts = opts;
            fallback_opts.cover_mode = CoverMode::None;
            return run_player(playlist, fallback_opts, cmd_tx, cmd_rx, None);
        }
    }

    run_player(playlist, opts, cmd_tx, cmd_rx, None)
}

fn run_player(
    mut playlist: Playlist,
    opts: PlayerOptions,
    cmd_tx: Sender<Command>,
    cmd_rx: Receiver<Command>,
    window_handle: Option<CoverWindowHandle>,
) -> ExitCode {
    let controls = Arc::new(Controls::new(opts.initial_volume));
    let shared_state = Arc::new(RwLock::new(SharedPlayerState::new(
        Arc::clone(&controls),
        playlist.is_looping(),
        playlist.tracks().to_vec(),
    )));
    let (ipc_tx, ipc_rx) = mpsc::channel::<IpcEnvelope>();

    // Start local Unix socket IPC:
    // - Explicit `--ipc=<PATH>` is fatal if bind fails.
    // - The default per-PID socket never prevents playback (read-only sandboxes, unsafe runtime
    //   dir): a refusal is reported in one line and playback continues without it.
    let _ipc_server = if opts.no_ipc {
        None
    } else if let Some(explicit) = opts.ipc_socket.clone() {
        match IpcServer::start(Some(explicit), Arc::clone(&shared_state), ipc_tx.clone()) {
            Ok(srv) => Some(srv),
            Err(err) => {
                ui::write_warning(&format!("plim: {err}"));
                return ExitCode::FAILURE;
            }
        }
    } else if !opts.stdio_ipc && cfg!(unix) {
        match IpcServer::start(None, Arc::clone(&shared_state), ipc_tx.clone()) {
            Ok(srv) => Some(srv),
            Err(err) => {
                ui::write_warning(&format!(
                    "plim: control socket off: {err} (--no-ipc hides this)"
                ));
                None
            }
        }
    } else {
        None
    };

    let stop_stdio = Arc::new(AtomicBool::new(false));
    let _stdio_thread = if opts.stdio_ipc {
        Some(ipc::spawn_stdio_ipc(
            Arc::clone(&shared_state),
            ipc_tx.clone(),
            Arc::clone(&stop_stdio),
        ))
    } else {
        None
    };

    // In `--stdio-ipc` mode, keep stdout strictly clean for JSON-lines responses and skip raw mode.
    let terminal_guard = if opts.stdio_ipc {
        None
    } else {
        Some(TerminalGuard::enter())
    };

    let stop_input = Arc::new(AtomicBool::new(false));
    let initial_fg = terminal_guard
        .as_ref()
        .map(|g| g.is_foreground_active())
        .unwrap_or(false);
    let fg_input_enabled = Arc::new(AtomicBool::new(initial_fg));

    // Choose the inline image protocol once, before the input thread starts reading stdin, so a
    // `--graphics=probe` query (Kitty graphics + DA1) cannot race keyboard input. This also runs
    // in the minimal and single-line views, which draw no art at start: `v` can switch to the
    // normal view later, when stdin already belongs to the input thread.
    let terminal_graphics = opts.graphics.map_or(TerminalGraphics::None, |mode| {
        cover::terminal::choose_protocol(mode, initial_fg)
    });

    let input_thread = if !opts.stdio_ipc && io::stdin().is_terminal() {
        let stop_flag = Arc::clone(&stop_input);
        let fg_flag = Arc::clone(&fg_input_enabled);
        Some(thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                if !fg_flag.load(Ordering::Acquire) || !ui::is_foreground_tty() {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                if let Some(cmd) = ui::poll_terminal_command(Duration::from_millis(50)) {
                    if cmd == Command::Suspend {
                        fg_flag.store(false, Ordering::Release);
                    }
                    let is_quit = cmd == Command::Quit;
                    if cmd_tx.send(cmd).is_err() || is_quit {
                        break;
                    }
                }
            }
        }))
    } else {
        None
    };

    let mut player = Player {
        cover_mode: opts.cover_mode,
        terminal_graphics,
        screen: Screen::new(opts.verbosity, opts.stdio_ipc),
        last_title: String::new(),
        controls,
        cmd_rx,
        ipc_rx,
        shared_state,
        window: window_handle,
        terminal_guard,
        fg_input_enabled,
    };
    let mut pending_start = opts.initial_start;
    let mut any_played = false;
    let mut track_count = 0usize;
    let mut failures_in_a_row = 0usize;

    player.screen.banner();

    while let Some(path) = playlist.current().map(Path::to_path_buf) {
        if ui::pending_shutdown().is_some() {
            break;
        }
        if track_count > 0 {
            player.screen.track_divider();
        }
        track_count += 1;

        let start_at = pending_start.take();
        match player.play(&path, &mut playlist, start_at) {
            Ok(outcome) => {
                any_played = true;
                failures_in_a_row = 0;
                match outcome {
                    TrackOutcome::Finished | TrackOutcome::Next => {
                        if !playlist.advance_next() {
                            break;
                        }
                    }
                    TrackOutcome::Prev => {
                        if !playlist.move_prev() {
                            break;
                        }
                    }
                    TrackOutcome::Jump(idx) => {
                        if playlist.jump(idx).is_err() {
                            break;
                        }
                    }
                    TrackOutcome::Load(new_tracks) => {
                        playlist.replace(new_tracks);
                        sync_shared_queue(&player.shared_state, &playlist);
                    }
                    TrackOutcome::Quit => break,
                }
            }
            Err(err) => {
                player
                    .screen
                    .warn(&format!("plim: skipping '{}': {err}", ui::file_name(&path)));
                // With --loop, a queue where nothing plays would otherwise spin forever.
                failures_in_a_row += 1;
                if failures_in_a_row >= playlist.len() || !playlist.advance_next() {
                    break;
                }
            }
        }
    }

    stop_stdio.store(true, Ordering::Relaxed);
    stop_input.store(true, Ordering::Relaxed);
    if let Some(handle) = input_thread {
        let _ = handle.join();
    }
    drop(player.terminal_guard.take());

    if let Some(shutdown) = ui::pending_shutdown() {
        return ExitCode::from(shutdown.exit_code());
    }
    if any_played {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn sync_shared_queue(shared: &Arc<RwLock<SharedPlayerState>>, playlist: &Playlist) {
    if let Ok(mut g) = shared.write() {
        g.track_index = playlist.index();
        g.track_count = playlist.len();
        g.queue_paths = playlist.tracks().to_vec();
    }
}

impl Player {
    /// Play a track, and the ones behind it for as long as the output can stay open, until the
    /// last of them ends, or a key, an IPC request or a signal moves on.
    fn play(
        &mut self,
        path: &Path,
        playlist: &mut Playlist,
        start_secs: Option<f64>,
    ) -> Result<TrackOutcome, String> {
        let mut opened = OpenedTrack::open(path, playlist.index(), self.wants_cover())?;
        let (stream, output, producer, clock) =
            open_output(opened.decoder.info.sample_rate, Arc::clone(&self.controls))?;

        // Handle initial --start seek before anything is decoded.
        if let Some(start) = start_secs
            && start > 0.0
        {
            match opened.decoder.seek(start) {
                Ok(actual) => clock.place_next(actual),
                Err(err) => self
                    .screen
                    .warn(&format!("plim: start seek ignored ({err})")),
            }
        }

        let mut session = Session::start(output, opened, producer, clock)?;
        self.present(&mut session, playlist);
        let outcome = self.play_session(&mut session, &stream, playlist);

        drop(stream);
        self.controls.set_paused(false);
        if let Ok(mut g) = self.shared_state.write() {
            g.clock = None;
        }
        let track = session.stop();
        self.finish_track(&track);
        Ok(outcome)
    }

    fn play_session(
        &mut self,
        session: &mut Session,
        stream: &Stream,
        playlist: &mut Playlist,
    ) -> TrackOutcome {
        let mut was_foreground = self
            .terminal_guard
            .as_ref()
            .map(|g| g.is_foreground_active())
            .unwrap_or(false);

        // Drain any stale keyboard commands queued while the output was opened, except Quit.
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            if cmd == Command::Quit {
                return TrackOutcome::Quit;
            }
        }

        loop {
            // A terminating signal, or a panic on any thread (such as the decoder), stops
            // the player here so the terminal and the socket are restored on the way out.
            if ui::pending_shutdown().is_some() {
                return TrackOutcome::Quit;
            }

            if let Some(guard) = self.terminal_guard.as_mut() {
                let fg = guard.sync_foreground();
                if fg != was_foreground {
                    self.fg_input_enabled.store(fg, Ordering::Release);
                    if fg {
                        self.screen.invalidate();
                        self.last_title.clear();
                    } else {
                        self.screen.hide_help();
                    }
                    was_foreground = fg;
                }
            }

            // Process any incoming IPC control messages with low latency.
            while let Ok(env) = self.ipc_rx.try_recv() {
                if !env.notes.is_empty() {
                    // End the live status line first so each note gets a row of its own.
                    self.screen.finish();
                    for note in &env.notes {
                        self.screen.warn(note);
                    }
                }
                if let Some(outcome) = self.handle_ipc_action(env, session, playlist) {
                    return outcome;
                }
            }

            self.follow_next(session, playlist);

            let clock = &session.track.clock;
            let (pos, paused) = (clock.position_secs(), self.controls.is_paused());
            self.show_progress(&session.track, playlist, pos, paused);

            if session.track.clock.is_finished() && session.withdraw_next() {
                self.show_end(&session.track, playlist);
                return TrackOutcome::Finished;
            }
            session.look_ahead(playlist, self.wants_cover());

            match self.cmd_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(Command::TogglePause) => {
                    self.controls.toggle_pause();
                }
                Ok(Command::Seek(delta)) => {
                    self.seek(session, playlist, |pos| pos + delta);
                }
                Ok(Command::VolumeDelta(delta)) => {
                    let new_vol = self.controls.adjust_volume(delta);
                    self.screen.show_transient(format!("Volume: {new_vol}%"));
                }
                Ok(Command::ToggleMute) => {
                    let now_muted = self.controls.toggle_mute();
                    self.screen
                        .show_transient(if now_muted { "Mute: yes" } else { "Mute: no" });
                }
                Ok(Command::CycleView) => {
                    if self.screen.cycle_view().is_some() {
                        self.show_header(session, playlist);
                    }
                }
                Ok(Command::ToggleHelp) => {
                    self.screen.toggle_help();
                }
                Ok(Command::Suspend) => {
                    if let Some(guard) = self.terminal_guard.as_mut() {
                        self.screen.finish();
                        guard.suspend();
                        self.fg_input_enabled.store(false, Ordering::Release);
                        // Pause the underlying OS audio stream before stopping the process
                        // so CoreAudio/ALSA doesn't hit an xrun while suspended.
                        let _ = stream.pause();
                        ui::raise_sigtstp();
                        let _ = stream.play();

                        let fg_now = guard.sync_foreground();
                        self.fg_input_enabled.store(fg_now, Ordering::Release);
                        was_foreground = fg_now;
                        if fg_now {
                            self.screen.invalidate();
                            self.last_title.clear();
                        }
                    }
                }
                Ok(Command::Escape) => {
                    if self.screen.is_help_visible() {
                        self.screen.hide_help();
                    } else {
                        return TrackOutcome::Quit;
                    }
                }
                // Pressed as the next track began by itself: that is the one asked for.
                Ok(Command::NextTrack) if session.next_is_heard() => {}
                Ok(Command::NextTrack) => return TrackOutcome::Next,
                Ok(Command::PrevTrack) => return TrackOutcome::Prev,
                Ok(Command::Quit) => return TrackOutcome::Quit,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return TrackOutcome::Quit,
            }
        }
    }

    /// Change over to the next track once it is being heard.
    fn follow_next(&mut self, session: &mut Session, playlist: &mut Playlist) {
        if let Some(ended) = session.follow() {
            self.show_end(&ended, playlist);
            self.finish_track(&ended);
            let _ = playlist.jump(session.track.index);
            self.screen.track_divider();
            self.present(session, playlist);
        }
    }

    /// Seek to a place worked out from the current one. Returns the place.
    fn seek(
        &mut self,
        session: &mut Session,
        playlist: &mut Playlist,
        target: impl Fn(f64) -> f64,
    ) -> f64 {
        // If the next track is already being heard, the seek applies to it.
        if !session.withdraw_next() {
            self.follow_next(session, playlist);
        }
        session.seek(target(session.track.clock.position_secs()))
    }

    fn wants_cover(&self) -> bool {
        self.cover_mode.shows_cover(self.screen.mode())
    }

    /// Show a track that starts: to IPC clients, in the terminal and in the cover window.
    fn present(&mut self, session: &mut Session, playlist: &Playlist) {
        let (track, ao) = (&session.track, &session.output.info);
        if let Ok(mut g) = self.shared_state.write() {
            g.audio_backend = ao.host_name.clone();
            g.audio_device = ao.device_name.clone();
            g.path = track.path.to_string_lossy().into_owned();
            g.title = track.info.tags.title.clone();
            g.artist = track.info.tags.artist.clone();
            g.album = track.info.tags.album.clone();
            g.duration_secs = track.info.duration_secs;
            g.track_index = playlist.index();
            g.track_count = playlist.len();
            g.queue_paths = playlist.tracks().to_vec();
            g.clock = Some(Arc::clone(&track.clock));
        }

        if self.cover_mode == CoverMode::Window
            && let Some(window) = self.window.clone()
        {
            let position = session.track.clock.position_secs();
            let title = titlebar(&session.track, playlist, position, false);
            window.set_cover(title, session.track.load_cover().cloned());
        }
        self.show_header(session, playlist);
        self.screen.start_track(
            ui::track_short_label(&session.track.path, &session.track.info),
            playlist.index(),
            playlist.len(),
        );
        self.last_title.clear();
    }

    /// The header in the current view, with the cover where that view shows it.
    fn show_header(&mut self, session: &mut Session, playlist: &Playlist) {
        let wants_cover = self.wants_cover();
        let Session { track, output, .. } = session;
        let cover = if wants_cover {
            track.load_cover()
        } else {
            None
        };
        let cover_displayed = match self.cover_mode {
            CoverMode::Terminal => {
                cover.is_some_and(|art| cover::terminal::render_inline(art, self.terminal_graphics))
            }
            CoverMode::Window => self.window.is_some() && cover.is_some(),
            CoverMode::None => false,
        };
        self.screen.header(&TrackHeader {
            path: &track.path,
            info: &track.info,
            index: playlist.index(),
            total: playlist.len(),
            cover: track.cover.as_ref().and_then(Option::as_ref),
            cover_displayed,
            ao: &output.info,
        });
    }

    /// Bring the progress line and the window title up to date.
    fn show_progress(&mut self, track: &Track, playlist: &Playlist, pos: f64, paused: bool) {
        self.screen.update(pos, track.info.duration_secs, paused);
        let title = titlebar(track, playlist, pos, paused);
        if title != self.last_title {
            let guard = self.terminal_guard.as_ref();
            if guard.is_some_and(TerminalGuard::is_foreground_active) {
                self.screen.set_title(&title);
            }
            if let Some(handle) = &self.window {
                handle.set_title(title.clone());
            }
            self.last_title = title;
        }
    }

    /// A track that has been heard to its end is shown there, one that broke off where it did.
    fn show_end(&mut self, track: &Track, playlist: &Playlist) {
        let heard = track.clock.position_secs();
        if let Some(dur) = track.info.duration_secs {
            let broke_off = track.clock.error().is_some() || dur - heard > 1.0;
            let end = if broke_off { heard } else { dur };
            self.show_progress(track, playlist, end, false);
        }
    }

    /// End a track's output, with what went wrong in it.
    fn finish_track(&mut self, track: &Track) {
        self.screen.finish();
        if let Some(err) = track.clock.error() {
            self.screen.warn(&format!(
                "plim: '{}' stopped early: {err}",
                ui::file_name(&track.path)
            ));
        }
    }

    fn handle_ipc_action(
        &mut self,
        env: IpcEnvelope,
        session: &mut Session,
        playlist: &mut Playlist,
    ) -> Option<TrackOutcome> {
        let snapshot_resp = |shared: &Arc<RwLock<SharedPlayerState>>| match shared.read() {
            Ok(g) => IpcResponse::ok_status(g.snapshot()),
            Err(_) => IpcResponse::err("player state unavailable"),
        };

        match env.action {
            IpcAction::Pause => {
                self.controls.set_paused(true);
                let _ = env.reply.send(snapshot_resp(&self.shared_state));
                None
            }
            IpcAction::Resume => {
                self.controls.set_paused(false);
                let _ = env.reply.send(snapshot_resp(&self.shared_state));
                None
            }
            IpcAction::TogglePause => {
                self.controls.toggle_pause();
                let _ = env.reply.send(snapshot_resp(&self.shared_state));
                None
            }
            IpcAction::SeekDelta(delta) => {
                let target = self.seek(session, playlist, |pos| pos + delta);
                let _ = env
                    .reply
                    .send(IpcResponse::ok_message(format!("seeking to {target:.2}s")));
                None
            }
            IpcAction::SeekAbsolute(pos) => {
                let target = self.seek(session, playlist, |_| pos);
                let _ = env
                    .reply
                    .send(IpcResponse::ok_message(format!("seeking to {target:.2}s")));
                None
            }
            IpcAction::SetVolume(vol) => {
                let new_vol = self.controls.set_volume(vol);
                self.screen.show_transient(format!("Volume: {new_vol}%"));
                let _ = env.reply.send(snapshot_resp(&self.shared_state));
                None
            }
            IpcAction::VolumeDelta(delta) => {
                let new_vol = self.controls.adjust_volume(delta);
                self.screen.show_transient(format!("Volume: {new_vol}%"));
                let _ = env.reply.send(snapshot_resp(&self.shared_state));
                None
            }
            IpcAction::SetMute(opt) => {
                let now_muted = match opt {
                    Some(m) => {
                        self.controls.set_muted(m);
                        m
                    }
                    None => self.controls.toggle_mute(),
                };
                self.screen
                    .show_transient(if now_muted { "Mute: yes" } else { "Mute: no" });
                let _ = env.reply.send(snapshot_resp(&self.shared_state));
                None
            }
            IpcAction::NextTrack => {
                let _ = env.reply.send(IpcResponse::ok_message("next"));
                // Asked as the next track began by itself: that is the one asked for.
                (!session.next_is_heard()).then_some(TrackOutcome::Next)
            }
            IpcAction::PrevTrack => {
                let _ = env.reply.send(IpcResponse::ok_message("prev"));
                Some(TrackOutcome::Prev)
            }
            IpcAction::Jump(idx) => {
                if idx >= playlist.len() {
                    let _ = env.reply.send(IpcResponse::err(format!(
                        "track index {idx} out of range (queue length is {})",
                        playlist.len()
                    )));
                    None
                } else {
                    let _ = env
                        .reply
                        .send(IpcResponse::ok_message(format!("jumping to track {idx}")));
                    Some(TrackOutcome::Jump(idx))
                }
            }
            IpcAction::Append(new_tracks) => {
                let next = playlist.peek_next().map(|(index, _)| index);
                playlist.append(new_tracks);
                // At the end of a queue that loops, another track is next from now on.
                if playlist.peek_next().map(|(index, _)| index) != next && !session.replace_next() {
                    self.follow_next(session, playlist);
                }
                sync_shared_queue(&self.shared_state, playlist);
                self.screen.set_total_tracks(playlist.len());
                let resp = match self.shared_state.read() {
                    Ok(g) => IpcResponse::ok_queue(g.queue_entries(), g.track_index, g.track_count),
                    Err(_) => IpcResponse::ok_message("appended"),
                };
                let _ = env.reply.send(resp);
                None
            }
            IpcAction::Load(new_tracks) => {
                let count = new_tracks.len();
                let _ = env
                    .reply
                    .send(IpcResponse::ok_message(format!("loaded {count} track(s)")));
                Some(TrackOutcome::Load(new_tracks))
            }
            IpcAction::Stop => {
                let _ = env.reply.send(IpcResponse::ok_message("stopping"));
                Some(TrackOutcome::Quit)
            }
        }
    }
}

fn titlebar(track: &Track, playlist: &Playlist, pos: f64, paused: bool) -> String {
    ui::format_titlebar(
        &track.path,
        &track.info,
        playlist.index(),
        playlist.len(),
        pos,
        track.info.duration_secs,
        paused,
    )
}
