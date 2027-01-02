mod audio;
mod cli;
mod cover;
mod decoder;
mod info;
mod ipc;
mod mp4;
mod ui;
mod view;

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use cpal::traits::StreamTrait;
use rtrb::Producer;

use crate::audio::{AudioOutput, AudioResampler, PlaybackState, remap_channels};
use crate::cli::{Args, CoverMode, GraphicsMode, OutputVerbosity, Playlist, TopCommand};
#[cfg(not(feature = "cover-window"))]
use crate::cover::CoverArt;
use crate::cover::terminal::TerminalGraphics;
use crate::decoder::{DecodeEvent, TrackDecoder, clamp_seek_target};
use crate::ipc::{IpcAction, IpcEnvelope, IpcResponse, IpcServer, SharedPlayerState};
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

enum DecodeControl {
    Seek(f64),
    Stop,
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
    volume: u16,
    muted: bool,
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
    let shared_state = Arc::new(RwLock::new(SharedPlayerState::new(
        opts.initial_volume,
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
        volume: opts.initial_volume,
        muted: false,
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
        match player.play_track(&path, &mut playlist, start_at) {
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
    /// Play one track until it ends, or a key, an IPC request or a signal moves on.
    fn play_track(
        &mut self,
        path: &Path,
        playlist: &mut Playlist,
        start_secs: Option<f64>,
    ) -> Result<TrackOutcome, String> {
        let mut decoder = TrackDecoder::open(path)?;
        let track_info = decoder.info.clone();

        let need_cover_now = self.cover_mode.shows_cover(self.screen.mode());
        let mut cover_art = if need_cover_now {
            cover::load_cover_art(path, track_info.embedded_cover.as_ref())
        } else {
            None
        };
        let mut cover_loaded = need_cover_now;

        let (audio_stream, ao_info, state, producer) =
            AudioOutput::open(track_info.sample_rate, self.volume)?.into_parts();
        state.set_muted(self.muted);

        // Handle initial --start seek before spawning the decode thread.
        if let Some(start) = start_secs
            && start > 0.0
        {
            match decoder.seek(start) {
                Ok(actual) => state.set_position_secs(actual),
                Err(err) => self
                    .screen
                    .warn(&format!("plim: start seek ignored ({err})")),
            }
        }

        // Publish active track & audio device metadata to shared IPC state.
        if let Ok(mut g) = self.shared_state.write() {
            g.audio_backend = ao_info.host_name.clone();
            g.audio_device = ao_info.device_name.clone();
            g.path = path.to_string_lossy().into_owned();
            g.title = track_info.tags.title.clone();
            g.artist = track_info.tags.artist.clone();
            g.album = track_info.tags.album.clone();
            g.duration_secs = track_info.duration_secs;
            g.track_index = playlist.index();
            g.track_count = playlist.len();
            g.queue_paths = playlist.tracks().to_vec();
            g.playback = Some(Arc::clone(&state));
        }

        let initial_title = ui::format_titlebar(
            path,
            &track_info,
            playlist.index(),
            playlist.len(),
            state.position_secs(),
            track_info.duration_secs,
            state.is_paused(),
        );

        let mut cover_displayed = match self.cover_mode {
            CoverMode::Terminal if need_cover_now => cover_art
                .as_ref()
                .map(|art| cover::terminal::render_inline(art, self.terminal_graphics))
                .unwrap_or(false),
            CoverMode::Window => {
                if let Some(handle) = &self.window {
                    handle.set_cover(initial_title.clone(), cover_art.clone());
                    cover_art.is_some()
                } else {
                    false
                }
            }
            _ => false,
        };

        self.screen.header(&TrackHeader {
            path,
            info: &track_info,
            index: playlist.index(),
            total: playlist.len(),
            cover: cover_art.as_ref(),
            cover_displayed,
            ao: &ao_info,
        });

        let resampler = AudioResampler::new(
            track_info.sample_rate,
            ao_info.sample_rate,
            ao_info.channels,
        )?;

        let (ctrl_tx, ctrl_rx) = mpsc::channel::<DecodeControl>();
        let decode_state = Arc::clone(&state);
        let in_channels = track_info.channels;
        let out_channels = ao_info.channels;

        let decode_thread = thread::spawn(move || -> Option<String> {
            decode_loop(
                decoder,
                resampler,
                producer,
                decode_state,
                in_channels,
                out_channels,
                ctrl_rx,
            )
        });

        self.screen.start_track(
            ui::track_short_label(path, &track_info),
            playlist.index(),
            playlist.len(),
        );
        let mut last_title = String::new();
        let mut was_foreground = self
            .terminal_guard
            .as_ref()
            .map(|g| g.is_foreground_active())
            .unwrap_or(false);

        // Drain any stale keyboard commands queued right at a track boundary, except Quit.
        let mut outcome = None;
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            if cmd == Command::Quit {
                outcome = Some(TrackOutcome::Quit);
                break;
            }
        }

        if outcome.is_none() {
            loop {
                // A terminating signal, or a panic on any thread (such as the decoder), stops
                // the player here so the terminal and the socket are restored on the way out.
                if ui::pending_shutdown().is_some() {
                    outcome = Some(TrackOutcome::Quit);
                    break;
                }

                let is_fg = if let Some(guard) = self.terminal_guard.as_mut() {
                    let fg = guard.sync_foreground();
                    if fg != was_foreground {
                        self.fg_input_enabled.store(fg, Ordering::Release);
                        if fg {
                            self.screen.invalidate();
                            last_title.clear();
                        } else {
                            self.screen.hide_help();
                        }
                        was_foreground = fg;
                    }
                    fg
                } else {
                    false
                };

                let pos = state.position_secs();
                let paused = state.is_paused();
                self.screen.update(pos, track_info.duration_secs, paused);

                let title = ui::format_titlebar(
                    path,
                    &track_info,
                    playlist.index(),
                    playlist.len(),
                    pos,
                    track_info.duration_secs,
                    paused,
                );
                if title != last_title {
                    if is_fg {
                        self.screen.set_title(&title);
                    }
                    if let Some(handle) = &self.window {
                        handle.set_title(title.clone());
                    }
                    last_title = title;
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
                    if let Some(ipc_outcome) = handle_ipc_action(
                        env,
                        playlist,
                        &state,
                        &ctrl_tx,
                        &self.shared_state,
                        &mut self.screen,
                        track_info.duration_secs,
                    ) {
                        outcome = Some(ipc_outcome);
                        break;
                    }
                }
                if outcome.is_some() {
                    break;
                }

                if state.is_finished() {
                    if let Some(dur) = track_info.duration_secs {
                        self.screen.update(dur, Some(dur), false);
                        let final_title = ui::format_titlebar(
                            path,
                            &track_info,
                            playlist.index(),
                            playlist.len(),
                            dur,
                            Some(dur),
                            false,
                        );
                        if final_title != last_title {
                            if is_fg {
                                self.screen.set_title(&final_title);
                            }
                            if let Some(handle) = &self.window {
                                handle.set_title(final_title);
                            }
                        }
                    }
                    outcome = Some(TrackOutcome::Finished);
                    break;
                }

                match self.cmd_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(Command::TogglePause) => {
                        state.toggle_pause();
                    }
                    Ok(Command::Seek(delta)) => {
                        let target = clamp_seek_target(
                            state.position_secs() + delta,
                            track_info.duration_secs,
                        );
                        let _ = ctrl_tx.send(DecodeControl::Seek(target));
                    }
                    Ok(Command::VolumeDelta(delta)) => {
                        let new_vol = state.adjust_volume(delta);
                        self.screen.show_transient(format!("Volume: {new_vol}%"));
                    }
                    Ok(Command::ToggleMute) => {
                        let now_muted = state.toggle_mute();
                        self.screen.show_transient(if now_muted {
                            "Mute: yes"
                        } else {
                            "Mute: no"
                        });
                    }
                    Ok(Command::CycleView) => {
                        if let Some(next_mode) = self.screen.cycle_view() {
                            if self.cover_mode == CoverMode::Terminal
                                && self.cover_mode.shows_cover(next_mode)
                            {
                                if !cover_loaded {
                                    cover_art = cover::load_cover_art(
                                        path,
                                        track_info.embedded_cover.as_ref(),
                                    );
                                    cover_loaded = true;
                                }
                                cover_displayed = cover_art
                                    .as_ref()
                                    .map(|art| {
                                        cover::terminal::render_inline(art, self.terminal_graphics)
                                    })
                                    .unwrap_or(false);
                            }
                            self.screen.header(&TrackHeader {
                                path,
                                info: &track_info,
                                index: playlist.index(),
                                total: playlist.len(),
                                cover: cover_art.as_ref(),
                                cover_displayed,
                                ao: &ao_info,
                            });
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
                            let _ = audio_stream.pause();
                            ui::raise_sigtstp();
                            let _ = audio_stream.play();

                            let fg_now = guard.sync_foreground();
                            self.fg_input_enabled.store(fg_now, Ordering::Release);
                            was_foreground = fg_now;
                            if fg_now {
                                self.screen.invalidate();
                                last_title.clear();
                            }
                        }
                    }
                    Ok(Command::Escape) => {
                        if self.screen.is_help_visible() {
                            self.screen.hide_help();
                        } else {
                            outcome = Some(TrackOutcome::Quit);
                            break;
                        }
                    }
                    Ok(Command::NextTrack) => {
                        outcome = Some(TrackOutcome::Next);
                        break;
                    }
                    Ok(Command::PrevTrack) => {
                        outcome = Some(TrackOutcome::Prev);
                        break;
                    }
                    Ok(Command::Quit) => {
                        outcome = Some(TrackOutcome::Quit);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        outcome = Some(TrackOutcome::Quit);
                        break;
                    }
                }
            }
        }

        self.volume = state.volume();
        self.muted = state.is_muted();

        if let Ok(mut g) = self.shared_state.write() {
            g.fallback_volume = self.volume;
            g.fallback_muted = self.muted;
            g.playback = None;
        }

        let _ = ctrl_tx.send(DecodeControl::Stop);
        let decode_error = decode_thread.join().ok().flatten();
        drop(audio_stream);
        self.screen.finish();
        if let Some(err) = decode_error {
            self.screen.warn(&format!(
                "plim: '{}' stopped early: {err}",
                ui::file_name(path)
            ));
        }

        Ok(outcome.unwrap_or(TrackOutcome::Quit))
    }
}

fn handle_ipc_action(
    env: IpcEnvelope,
    playlist: &mut Playlist,
    state: &Arc<PlaybackState>,
    ctrl_tx: &Sender<DecodeControl>,
    shared_state: &Arc<RwLock<SharedPlayerState>>,
    screen: &mut Screen,
    duration_secs: Option<f64>,
) -> Option<TrackOutcome> {
    let snapshot_resp = |shared: &Arc<RwLock<SharedPlayerState>>| match shared.read() {
        Ok(g) => IpcResponse::ok_status(g.snapshot()),
        Err(_) => IpcResponse::err("player state unavailable"),
    };

    match env.action {
        IpcAction::Pause => {
            state.set_paused(true);
            let _ = env.reply.send(snapshot_resp(shared_state));
            None
        }
        IpcAction::Resume => {
            state.set_paused(false);
            let _ = env.reply.send(snapshot_resp(shared_state));
            None
        }
        IpcAction::TogglePause => {
            state.toggle_pause();
            let _ = env.reply.send(snapshot_resp(shared_state));
            None
        }
        IpcAction::SeekDelta(delta) => {
            let target = clamp_seek_target(state.position_secs() + delta, duration_secs);
            let _ = ctrl_tx.send(DecodeControl::Seek(target));
            let _ = env
                .reply
                .send(IpcResponse::ok_message(format!("seeking to {target:.2}s")));
            None
        }
        IpcAction::SeekAbsolute(pos) => {
            let target = clamp_seek_target(pos, duration_secs);
            let _ = ctrl_tx.send(DecodeControl::Seek(target));
            let _ = env
                .reply
                .send(IpcResponse::ok_message(format!("seeking to {target:.2}s")));
            None
        }
        IpcAction::SetVolume(vol) => {
            let new_vol = state.set_volume(vol);
            screen.show_transient(format!("Volume: {new_vol}%"));
            let _ = env.reply.send(snapshot_resp(shared_state));
            None
        }
        IpcAction::VolumeDelta(delta) => {
            let new_vol = state.adjust_volume(delta);
            screen.show_transient(format!("Volume: {new_vol}%"));
            let _ = env.reply.send(snapshot_resp(shared_state));
            None
        }
        IpcAction::SetMute(opt) => {
            let now_muted = match opt {
                Some(m) => {
                    state.set_muted(m);
                    m
                }
                None => state.toggle_mute(),
            };
            screen.show_transient(if now_muted { "Mute: yes" } else { "Mute: no" });
            let _ = env.reply.send(snapshot_resp(shared_state));
            None
        }
        IpcAction::NextTrack => {
            let _ = env.reply.send(IpcResponse::ok_message("next"));
            Some(TrackOutcome::Next)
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
            playlist.append(new_tracks);
            sync_shared_queue(shared_state, playlist);
            screen.set_total_tracks(playlist.len());
            let resp = match shared_state.read() {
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

fn decode_loop(
    mut decoder: TrackDecoder,
    mut resampler: AudioResampler,
    mut producer: Producer<f32>,
    state: Arc<PlaybackState>,
    in_channels: usize,
    out_channels: usize,
    ctrl_rx: Receiver<DecodeControl>,
) -> Option<String> {
    let mut decoded_buf = Vec::with_capacity(8192);
    let mut mapped_buf = Vec::with_capacity(8192);
    let mut resampled_buf = Vec::with_capacity(8192);
    let mut eof = false;
    // The error that ended decoding early, reported once the track is over.
    let mut error = None;

    loop {
        if let Some(action) = drain_control(&ctrl_rx) {
            match action {
                DecodeControl::Stop => break,
                DecodeControl::Seek(target) => {
                    perform_seek(&mut decoder, &mut resampler, &state, target);
                    eof = false;
                    continue;
                }
            }
        }

        if eof {
            match ctrl_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(DecodeControl::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(DecodeControl::Seek(target)) => {
                    perform_seek(&mut decoder, &mut resampler, &state, target);
                    eof = false;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            continue;
        }

        if producer.slots() < out_channels * 1024 {
            match ctrl_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(DecodeControl::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(DecodeControl::Seek(target)) => {
                    perform_seek(&mut decoder, &mut resampler, &state, target);
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            continue;
        }

        match decoder.decode_next(&mut decoded_buf) {
            Ok(DecodeEvent::Samples { .. }) => {
                remap_channels(&decoded_buf, in_channels, out_channels, &mut mapped_buf);
                if let Err(err) = resampler.process(&mapped_buf, &mut resampled_buf) {
                    error = Some(err);
                    state.signal_eof();
                    eof = true;
                    continue;
                }
                if !push_samples(
                    &mut producer,
                    &resampled_buf,
                    &ctrl_rx,
                    &mut decoder,
                    &mut resampler,
                    &state,
                ) {
                    break;
                }
            }
            Ok(DecodeEvent::Eof) => {
                if resampler.flush(&mut resampled_buf).is_ok()
                    && !resampled_buf.is_empty()
                    && !push_samples(
                        &mut producer,
                        &resampled_buf,
                        &ctrl_rx,
                        &mut decoder,
                        &mut resampler,
                        &state,
                    )
                {
                    break;
                }
                state.signal_eof();
                eof = true;
            }
            Err(err) => {
                error = Some(err);
                state.signal_eof();
                eof = true;
            }
        }
    }
    error
}

fn drain_control(ctrl_rx: &Receiver<DecodeControl>) -> Option<DecodeControl> {
    let mut latest = None;
    while let Ok(msg) = ctrl_rx.try_recv() {
        match msg {
            DecodeControl::Stop => return Some(DecodeControl::Stop),
            DecodeControl::Seek(t) => latest = Some(DecodeControl::Seek(t)),
        }
    }
    latest
}

fn perform_seek(
    decoder: &mut TrackDecoder,
    resampler: &mut AudioResampler,
    state: &PlaybackState,
    target_secs: f64,
) {
    state.request_flush();
    let deadline = Instant::now() + Duration::from_millis(60);
    while state.is_flush_pending() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }

    if let Ok(actual) = decoder.seek(target_secs) {
        resampler.reset();
        state.set_position_secs(actual);
    }
}

fn push_samples(
    producer: &mut Producer<f32>,
    samples: &[f32],
    ctrl_rx: &Receiver<DecodeControl>,
    decoder: &mut TrackDecoder,
    resampler: &mut AudioResampler,
    state: &PlaybackState,
) -> bool {
    let mut offset = 0usize;
    while offset < samples.len() {
        if let Some(action) = drain_control(ctrl_rx) {
            match action {
                DecodeControl::Stop => return false,
                DecodeControl::Seek(target) => {
                    perform_seek(decoder, resampler, state, target);
                    return true;
                }
            }
        }

        let avail = producer.slots();
        if avail == 0 {
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        let to_write = avail.min(samples.len() - offset);
        if let Ok(mut chunk) = producer.write_chunk(to_write) {
            let (first, second) = chunk.as_mut_slices();
            let first_len = first.len();
            first.copy_from_slice(&samples[offset..offset + first_len]);
            if !second.is_empty() {
                second.copy_from_slice(&samples[offset + first_len..offset + to_write]);
            }
            chunk.commit_all();
            offset += to_write;
        }
    }
    true
}
