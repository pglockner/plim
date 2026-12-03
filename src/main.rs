mod audio;
mod cli;
mod cover;
mod decoder;
mod ui;

use std::io::{self, IsTerminal};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use rtrb::Producer;

use crate::audio::{AudioOutput, AudioResampler, PlaybackState, remap_channels};
use crate::cli::{Args, CoverMode, OutputVerbosity, Playlist};
#[cfg(not(feature = "cover-window"))]
use crate::cover::CoverArt;
use crate::decoder::{DecodeEvent, TrackDecoder, clamp_seek_target};
use crate::ui::{Command, StatusLine, TerminalGuard};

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
    Quit,
}

fn main() -> ExitCode {
    ui::install_panic_hook();
    let args = Args::parse();

    let tracks = match cli::resolve_inputs(&args.inputs) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("plim: {err}");
            return ExitCode::FAILURE;
        }
    };

    let playlist = Playlist::new(tracks, args.shuffle, args.loop_playback);
    let cover_mode = args.effective_cover_mode();
    let verbosity = args.output_verbosity();
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();

    if cover_mode == CoverMode::Window {
        #[cfg(feature = "cover-window")]
        {
            match cover::window::create_event_loop() {
                Ok((event_loop, window_handle)) => {
                    let worker_cmd_tx = cmd_tx.clone();
                    let worker_window = window_handle.clone();
                    let player_thread = thread::spawn(move || {
                        let code = run_player(
                            playlist,
                            args.volume,
                            args.start,
                            cover_mode,
                            verbosity,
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
                    return run_player(
                        playlist,
                        args.volume,
                        args.start,
                        CoverMode::None,
                        verbosity,
                        cmd_tx,
                        cmd_rx,
                        None,
                    );
                }
            }
        }

        #[cfg(not(feature = "cover-window"))]
        {
            eprintln!(
                "plim: warning: built without 'cover-window' feature (continuing without cover window)"
            );
            return run_player(
                playlist,
                args.volume,
                args.start,
                CoverMode::None,
                verbosity,
                cmd_tx,
                cmd_rx,
                None,
            );
        }
    }

    run_player(
        playlist,
        args.volume,
        args.start,
        cover_mode,
        verbosity,
        cmd_tx,
        cmd_rx,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_player(
    mut playlist: Playlist,
    initial_volume: u16,
    initial_start: Option<f64>,
    cover_mode: CoverMode,
    verbosity: OutputVerbosity,
    cmd_tx: Sender<Command>,
    cmd_rx: Receiver<Command>,
    window_handle: Option<CoverWindowHandle>,
) -> ExitCode {
    let mut terminal_guard = TerminalGuard::enter();
    let stop_input = Arc::new(AtomicBool::new(false));
    let fg_input_enabled = Arc::new(AtomicBool::new(terminal_guard.is_foreground_active()));

    // Spawn stdin reader whenever stdin is a TTY (even if launched in background with `&`),
    // gating actual reads on `fg_input_enabled && is_foreground_tty()` so background processes
    // never trigger SIGTTIN and seamlessly resume keyboard control on `fg`.
    let input_thread = if io::stdin().is_terminal() {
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
                        // Immediately stop touching stdin before SIGTSTP / `bg` takes effect.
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

    let mut volume = initial_volume;
    let mut muted = false;
    let mut pending_start = initial_start;
    let mut any_played = false;
    let mut track_count = 0usize;

    ui::print_app_banner(verbosity);

    while let Some(path) = playlist.current().map(Path::to_path_buf) {
        if track_count > 0
            && verbosity != OutputVerbosity::SuperMinimal
            && (!io::stdout().is_terminal() || ui::is_foreground_tty())
        {
            ui::write_line("");
        }
        track_count += 1;

        let start_at = pending_start.take();
        match play_track(
            &path,
            playlist.index(),
            playlist.len(),
            cover_mode,
            verbosity,
            &mut volume,
            &mut muted,
            start_at,
            &cmd_rx,
            window_handle.as_ref(),
            &mut terminal_guard,
            &fg_input_enabled,
        ) {
            Ok(outcome) => {
                any_played = true;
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
                    TrackOutcome::Quit => break,
                }
            }
            Err(err) => {
                ui::write_warning(&format!("plim: {err}"));
                if !playlist.advance_next() {
                    break;
                }
            }
        }
    }

    // In super-minimal mode, commit the single line cleanly once at program exit.
    if verbosity == OutputVerbosity::SuperMinimal
        && any_played
        && (!io::stdout().is_terminal() || ui::is_foreground_tty())
    {
        ui::write_line("");
    }

    stop_input.store(true, Ordering::Relaxed);
    if let Some(handle) = input_thread {
        let _ = handle.join();
    }
    drop(terminal_guard);

    if any_played {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[allow(clippy::too_many_arguments)]
fn play_track(
    path: &Path,
    track_idx: usize,
    total_tracks: usize,
    cover_mode: CoverMode,
    verbosity: OutputVerbosity,
    volume: &mut u16,
    muted: &mut bool,
    start_secs: Option<f64>,
    cmd_rx: &Receiver<Command>,
    window_handle: Option<&CoverWindowHandle>,
    terminal_guard: &mut TerminalGuard,
    fg_input_enabled: &Arc<AtomicBool>,
) -> Result<TrackOutcome, String> {
    let mut decoder = TrackDecoder::open(path)?;
    let track_info = decoder.info.clone();

    let cover_art = if cover_mode == CoverMode::None {
        None
    } else {
        cover::load_cover_art(path, track_info.embedded_cover.as_ref())
    };

    let (audio_stream, ao_info, state, producer) =
        AudioOutput::open(track_info.sample_rate, *volume)?.into_parts();
    state.set_muted(*muted);

    // Handle initial --start seek before spawning the decode thread.
    if let Some(start) = start_secs
        && start > 0.0
    {
        match decoder.seek(start) {
            Ok(actual) => state.set_position_secs(actual),
            Err(err) => ui::write_warning(&format!("plim: start seek ignored ({err})")),
        }
    }

    let initial_title = ui::format_titlebar(
        path,
        &track_info,
        state.position_secs(),
        track_info.duration_secs,
    );

    // Display cover art according to selected mode.
    match cover_mode {
        CoverMode::Terminal => {
            if let Some(art) = &cover_art {
                cover::terminal::render_inline(art);
            }
        }
        CoverMode::Window => {
            if let Some(handle) = window_handle {
                handle.set_cover(initial_title.clone(), cover_art.clone());
            }
        }
        CoverMode::None => {}
    }

    if !io::stdout().is_terminal() || ui::is_foreground_tty() {
        ui::print_track_header(
            path,
            track_idx,
            total_tracks,
            &track_info,
            cover_art.as_ref(),
            &ao_info,
            verbosity,
        );
    }

    let resampler = AudioResampler::new(
        track_info.sample_rate,
        ao_info.sample_rate,
        ao_info.channels,
    )?;

    let (ctrl_tx, ctrl_rx) = mpsc::channel::<DecodeControl>();
    let decode_state = Arc::clone(&state);
    let in_channels = track_info.channels;
    let out_channels = ao_info.channels;

    let decode_thread = thread::spawn(move || {
        decode_loop(
            decoder,
            resampler,
            producer,
            decode_state,
            in_channels,
            out_channels,
            ctrl_rx,
        );
    });

    let short_label = ui::track_short_label(path, &track_info);
    let mut status = StatusLine::new(verbosity, short_label, track_idx, total_tracks);
    let osd_duration = Duration::from_millis(1500);
    let mut last_title = String::new();
    let mut was_foreground = terminal_guard.is_foreground_active();

    // Drain any stale commands queued right at a track boundary, except Quit.
    let mut outcome = None;
    while let Ok(cmd) = cmd_rx.try_recv() {
        if cmd == Command::Quit {
            outcome = Some(TrackOutcome::Quit);
            break;
        }
    }

    if outcome.is_none() {
        loop {
            // Re-sync terminal raw mode if the process moved between background (`&`/`bg`) and foreground (`fg`).
            let is_fg = terminal_guard.sync_foreground();
            if is_fg != was_foreground {
                fg_input_enabled.store(is_fg, Ordering::Release);
                if is_fg {
                    status.invalidate();
                    last_title.clear();
                } else {
                    status.hide_help();
                }
                was_foreground = is_fg;
            }

            let pos = state.position_secs();
            status.update(pos, track_info.duration_secs, state.is_paused());

            let title = ui::format_titlebar(path, &track_info, pos, track_info.duration_secs);
            if title != last_title {
                if is_fg {
                    ui::set_terminal_title(&title);
                }
                if let Some(handle) = window_handle {
                    handle.set_title(title.clone());
                }
                last_title = title;
            }

            if state.is_finished() {
                if let Some(dur) = track_info.duration_secs {
                    status.update(dur, Some(dur), false);
                    let final_title = ui::format_titlebar(path, &track_info, dur, Some(dur));
                    if final_title != last_title {
                        if is_fg {
                            ui::set_terminal_title(&final_title);
                        }
                        if let Some(handle) = window_handle {
                            handle.set_title(final_title);
                        }
                    }
                }
                outcome = Some(TrackOutcome::Finished);
                break;
            }

            match cmd_rx.recv_timeout(Duration::from_millis(40)) {
                Ok(Command::TogglePause) => {
                    state.toggle_pause();
                }
                Ok(Command::Seek(delta)) => {
                    let target =
                        clamp_seek_target(state.position_secs() + delta, track_info.duration_secs);
                    let _ = ctrl_tx.send(DecodeControl::Seek(target));
                }
                Ok(Command::VolumeDelta(delta)) => {
                    let new_vol = state.adjust_volume(delta);
                    status.show_transient(format!("Volume: {new_vol}%"), osd_duration);
                }
                Ok(Command::ToggleMute) => {
                    let now_muted = state.toggle_mute();
                    status.show_transient(
                        if now_muted { "Mute: yes" } else { "Mute: no" },
                        osd_duration,
                    );
                }
                Ok(Command::ToggleHelp) => {
                    status.toggle_help();
                }
                Ok(Command::Suspend) => {
                    // Cleanly leave raw mode, print a newline, and stop via SIGTSTP.
                    // On `bg`, we stay out of raw mode and keep playing in the background.
                    // On `fg`, we transparently re-attach raw mode, titlebar, and live status.
                    status.hide_help();
                    status.finish(true);
                    terminal_guard.suspend();
                    fg_input_enabled.store(false, Ordering::Release);
                    ui::raise_sigtstp();

                    let fg_now = terminal_guard.sync_foreground();
                    fg_input_enabled.store(fg_now, Ordering::Release);
                    was_foreground = fg_now;
                    if fg_now {
                        status.invalidate();
                        last_title.clear();
                    }
                }
                Ok(Command::Escape) => {
                    if status.is_help_visible() {
                        status.hide_help();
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

    *volume = state.volume();
    *muted = state.is_muted();

    let _ = ctrl_tx.send(DecodeControl::Stop);
    let _ = decode_thread.join();
    drop(audio_stream);
    status.finish(verbosity != OutputVerbosity::SuperMinimal);

    Ok(outcome.unwrap_or(TrackOutcome::Quit))
}

fn decode_loop(
    mut decoder: TrackDecoder,
    mut resampler: AudioResampler,
    mut producer: Producer<f32>,
    state: Arc<PlaybackState>,
    in_channels: usize,
    out_channels: usize,
    ctrl_rx: Receiver<DecodeControl>,
) {
    let mut decoded_buf = Vec::with_capacity(8192);
    let mut mapped_buf = Vec::with_capacity(8192);
    let mut resampled_buf = Vec::with_capacity(8192);
    let mut eof = false;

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
                if resampler.process(&mapped_buf, &mut resampled_buf).is_err() {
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
            Err(_) => {
                state.signal_eof();
                eof = true;
            }
        }
    }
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
