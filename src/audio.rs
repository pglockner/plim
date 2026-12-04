use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};

/// Cap on distinct stream error messages printed per output stream.
const MAX_REPORTED_STREAM_ERRORS: usize = 8;

#[derive(Debug, Clone)]
pub struct OutputInfo {
    pub host_name: String,
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: usize,
}

impl OutputInfo {
    pub fn channel_layout_name(&self) -> &'static str {
        match self.channels {
            1 => "mono",
            2 => "stereo",
            4 => "quad",
            6 => "5.1",
            8 => "7.1",
            _ => "multi",
        }
    }
}

/// Shared lock-free playback control state accessed by UI, decoder thread, and audio callback.
pub struct PlaybackState {
    paused: AtomicBool,
    muted: AtomicBool,
    volume_pct: AtomicU16,
    flush_requested: AtomicBool,
    eof_reached: AtomicBool,
    playback_finished: AtomicBool,
    /// Base track timestamp in microseconds (updated on track start or seek).
    base_time_us: AtomicU64,
    /// Number of output frames actually rendered since `base_time_us`.
    played_frames: AtomicU64,
    output_sample_rate: u32,
}

impl PlaybackState {
    pub fn new(initial_volume: u16, output_sample_rate: u32) -> Self {
        Self {
            paused: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            volume_pct: AtomicU16::new(initial_volume.min(150)),
            flush_requested: AtomicBool::new(false),
            eof_reached: AtomicBool::new(false),
            playback_finished: AtomicBool::new(false),
            base_time_us: AtomicU64::new(0),
            played_frames: AtomicU64::new(0),
            output_sample_rate: output_sample_rate.max(1),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn toggle_pause(&self) -> bool {
        let prev = self.paused.fetch_xor(true, Ordering::AcqRel);
        !prev
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn toggle_mute(&self) -> bool {
        let prev = self.muted.fetch_xor(true, Ordering::AcqRel);
        !prev
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn volume(&self) -> u16 {
        self.volume_pct.load(Ordering::Relaxed)
    }

    pub fn set_volume(&self, vol: u16) -> u16 {
        let clamped = vol.min(150);
        self.volume_pct.store(clamped, Ordering::Release);
        clamped
    }

    pub fn adjust_volume(&self, delta: i32) -> u16 {
        loop {
            let cur = self.volume_pct.load(Ordering::Relaxed);
            let next = (i32::from(cur) + delta).clamp(0, 150) as u16;
            if self
                .volume_pct
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }

    /// Compute linear amplitude gain from volume percentage (0-150%) and mute state.
    pub fn effective_gain(&self) -> f32 {
        if self.is_muted() {
            return 0.0;
        }
        let v = self.volume() as f32 / 100.0;
        // Perceptual squared curve: 100% -> 1.0, 50% -> 0.25 (-12 dB), 150% -> 2.25 (+7 dB).
        v * v
    }

    pub fn set_position_secs(&self, secs: f64) {
        let us = (secs.max(0.0) * 1_000_000.0).round() as u64;
        self.base_time_us.store(us, Ordering::Release);
        self.played_frames.store(0, Ordering::Release);
    }

    pub fn position_secs(&self) -> f64 {
        let base_us = self.base_time_us.load(Ordering::Acquire);
        let frames = self.played_frames.load(Ordering::Acquire);
        (base_us as f64 / 1_000_000.0) + (frames as f64 / self.output_sample_rate as f64)
    }

    pub fn request_flush(&self) {
        self.eof_reached.store(false, Ordering::Release);
        self.playback_finished.store(false, Ordering::Release);
        self.flush_requested.store(true, Ordering::Release);
    }

    pub fn is_flush_pending(&self) -> bool {
        self.flush_requested.load(Ordering::Acquire)
    }

    pub fn signal_eof(&self) {
        self.eof_reached.store(true, Ordering::Release);
    }

    pub fn is_finished(&self) -> bool {
        self.playback_finished.load(Ordering::Acquire)
    }
}

/// Active cpal output stream and sample producer endpoint.
pub struct AudioOutput {
    stream: Stream,
    pub info: OutputInfo,
    pub state: Arc<PlaybackState>,
    pub producer: Producer<f32>,
}

impl AudioOutput {
    pub fn into_parts(self) -> (Stream, OutputInfo, Arc<PlaybackState>, Producer<f32>) {
        (self.stream, self.info, self.state, self.producer)
    }

    pub fn open(preferred_sample_rate: u32, initial_volume: u16) -> Result<Self, String> {
        let host = cpal::default_host();
        let host_name = host.id().name().to_ascii_lowercase();

        let device = host
            .default_output_device()
            .ok_or_else(|| "no default audio output device available".to_string())?;
        let device_name = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "default".to_string());

        // Try to match the track's native sample rate if supported by the output device to avoid
        // resampling; otherwise fall back to the device's default output configuration.
        let (stream_config, sample_format) = choose_output_config(&device, preferred_sample_rate)?;

        let out_rate = stream_config.sample_rate;
        let out_channels = usize::from(stream_config.channels);

        // ~0.4s lock-free ring buffer (rounded up to a frame multiple).
        let ring_frames = ((out_rate as usize) * 2 / 5).max(4096);
        let ring_samples = ring_frames * out_channels;
        let (producer, consumer) = RingBuffer::<f32>::new(ring_samples);

        let state = Arc::new(PlaybackState::new(initial_volume, out_rate));
        let cb_state = Arc::clone(&state);

        // Distinct error messages already shown for this stream.
        let mut reported: Vec<String> = Vec::new();
        let err_fn = move |err: cpal::Error| {
            // Transient xruns, automatic output reroutes (e.g. AirPods connect), and realtime
            // priority refusals are non-fatal — don't spam the terminal or background shell.
            if matches!(
                err.kind(),
                cpal::ErrorKind::Xrun
                    | cpal::ErrorKind::DeviceChanged
                    | cpal::ErrorKind::RealtimeDenied
            ) {
                return;
            }
            if !crate::ui::is_foreground_tty() {
                return;
            }
            // Backends may retry a failing call in a tight loop (e.g. older ALSA pulse plugins
            // return EIO from snd_pcm_avail_delay until PulseAudio has timing data, fixed upstream
            // in alsa-plugins#67), so report each distinct error once per stream, not per retry.
            let msg = err.to_string();
            if reported.len() >= MAX_REPORTED_STREAM_ERRORS || reported.contains(&msg) {
                return;
            }
            eprintln!("\r\nAudio stream error: {msg}");
            reported.push(msg);
        };

        let stream = match sample_format {
            SampleFormat::F32 => build_stream::<f32>(
                &device,
                &stream_config,
                consumer,
                cb_state,
                out_channels,
                err_fn,
            )?,
            SampleFormat::I16 => build_stream::<i16>(
                &device,
                &stream_config,
                consumer,
                cb_state,
                out_channels,
                err_fn,
            )?,
            SampleFormat::U16 => build_stream::<u16>(
                &device,
                &stream_config,
                consumer,
                cb_state,
                out_channels,
                err_fn,
            )?,
            SampleFormat::I32 => build_stream::<i32>(
                &device,
                &stream_config,
                consumer,
                cb_state,
                out_channels,
                err_fn,
            )?,
            SampleFormat::F64 => build_stream::<f64>(
                &device,
                &stream_config,
                consumer,
                cb_state,
                out_channels,
                err_fn,
            )?,
            other => {
                return Err(format!("unsupported output sample format: {other:?}"));
            }
        };

        stream
            .play()
            .map_err(|e| format!("failed to start audio playback stream: {e}"))?;

        let info = OutputInfo {
            host_name,
            device_name,
            sample_rate: out_rate,
            channels: out_channels,
        };

        Ok(Self {
            stream,
            info,
            state,
            producer,
        })
    }
}

fn choose_output_config(
    device: &cpal::Device,
    preferred_sample_rate: u32,
) -> Result<(StreamConfig, SampleFormat), String> {
    let default_cfg = device
        .default_output_config()
        .map_err(|e| format!("failed to query default output config: {e}"))?;

    let default_format = default_cfg.sample_format();
    let default_channels = default_cfg.channels();

    // If the device supports the track's exact sample rate with the default channel count and
    // sample format, select it so we bypass resampling cleanly.
    if let Ok(supported_ranges) = device.supported_output_configs() {
        for range in supported_ranges {
            if range.channels() == default_channels
                && range.sample_format() == default_format
                && preferred_sample_rate >= range.min_sample_rate()
                && preferred_sample_rate <= range.max_sample_rate()
            {
                let cfg = range.with_sample_rate(preferred_sample_rate);
                return Ok((cfg.into(), default_format));
            }
        }
    }

    Ok((default_cfg.into(), default_format))
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut consumer: Consumer<f32>,
    state: Arc<PlaybackState>,
    channels: usize,
    err_fn: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let mut smoothed_gain = state.effective_gain();

    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _| {
                // Handle seek flush immediately inside the audio callback.
                if state.flush_requested.swap(false, Ordering::AcqRel) {
                    let avail = consumer.slots();
                    if avail > 0
                        && let Ok(chunk) = consumer.read_chunk(avail)
                    {
                        chunk.commit_all();
                    }
                }

                if state.is_paused() {
                    for sample in data.iter_mut() {
                        *sample = T::from_sample(0.0);
                    }
                    return;
                }

                let target_gain = state.effective_gain();
                let available = consumer.slots();
                let to_read = available.min(data.len());
                // Ensure we consume whole frames so channel alignment never drifts.
                let aligned = (to_read / channels) * channels;

                let mut written = 0usize;
                if aligned > 0
                    && let Ok(chunk) = consumer.read_chunk(aligned)
                {
                    let (first, second) = chunk.as_slices();
                    for &s in first.iter().chain(second.iter()) {
                        // Fast per-sample gain smoothing eliminates zipper clicks on volume/mute changes.
                        smoothed_gain += (target_gain - smoothed_gain) * 0.01;
                        let amplified = soft_clip(s * smoothed_gain);
                        data[written] = T::from_sample(amplified);
                        written += 1;
                    }
                    chunk.commit_all();
                    state
                        .played_frames
                        .fetch_add((written / channels) as u64, Ordering::Relaxed);
                }

                for sample in &mut data[written..] {
                    *sample = T::from_sample(0.0);
                }

                if state.eof_reached.load(Ordering::Acquire) && consumer.slots() < channels {
                    state.playback_finished.store(true, Ordering::Release);
                }
            },
            err_fn,
            None,
        )
        .map_err(|e| format!("failed to create audio output stream: {e}"))
}

/// Soft limiter for >100% volume boost so peaks saturate gently instead of hard-clipping.
#[inline]
fn soft_clip(x: f32) -> f32 {
    if x.abs() <= 0.95 {
        x
    } else {
        x.signum() * (0.95 + 0.05 * ((x.abs() - 0.95) / 0.05).tanh())
    }
}

/// Remap interleaved `f32` samples from `in_channels` to `out_channels`.
pub fn remap_channels(
    input: &[f32],
    in_channels: usize,
    out_channels: usize,
    output: &mut Vec<f32>,
) {
    output.clear();
    if in_channels == 0 || out_channels == 0 || input.is_empty() {
        return;
    }
    if in_channels == out_channels {
        output.extend_from_slice(input);
        return;
    }

    let frames = input.len() / in_channels;
    output.reserve(frames * out_channels);

    match (in_channels, out_channels) {
        (1, 2) => {
            for &s in &input[..frames] {
                output.push(s);
                output.push(s);
            }
        }
        (2, 1) => {
            for frame in input.as_chunks::<2>().0 {
                output.push(0.5 * (frame[0] + frame[1]));
            }
        }
        (6, 2) => {
            // Standard 5.1 (FL, FR, FC, LFE, RL, RR) downmix to stereo.
            const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;
            for frame in input.as_chunks::<6>().0 {
                let l = (frame[0] + INV_SQRT2 * frame[2] + INV_SQRT2 * frame[4]) * 0.6;
                let r = (frame[1] + INV_SQRT2 * frame[2] + INV_SQRT2 * frame[5]) * 0.6;
                output.push(l);
                output.push(r);
            }
        }
        (n, 1) => {
            let scale = 1.0 / n as f32;
            for frame in input.chunks_exact(n) {
                let sum: f32 = frame.iter().copied().sum();
                output.push(sum * scale);
            }
        }
        (1, m) => {
            for &s in &input[..frames] {
                output.push(s);
                if m >= 2 {
                    output.push(s);
                }
                for _ in 2..m {
                    output.push(0.0);
                }
            }
        }
        (n, m) => {
            for frame in input.chunks_exact(n) {
                for ch in 0..m {
                    output.push(frame.get(ch).copied().unwrap_or(0.0));
                }
            }
        }
    }
}

/// Resampling stage wrapping `rubato::Fft` (or zero-overhead pass-through when rates match).
pub struct AudioResampler {
    channels: usize,
    resampler: Option<Fft<f32>>,
    pending_in: Vec<f32>,
}

impl AudioResampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: usize) -> Result<Self, String> {
        let resampler = if in_rate == out_rate {
            None
        } else {
            let fft = Fft::<f32>::new(
                in_rate as usize,
                out_rate as usize,
                1024,
                channels,
                FixedSync::Input,
            )
            .map_err(|e| {
                format!("failed to initialize resampler ({in_rate}Hz -> {out_rate}Hz): {e}")
            })?;
            Some(fft)
        };

        Ok(Self {
            channels,
            resampler,
            pending_in: Vec::new(),
        })
    }

    pub fn reset(&mut self) {
        self.pending_in.clear();
        if let Some(r) = &mut self.resampler {
            r.reset();
        }
    }

    /// Feed interleaved samples (already in output channel layout) and append resampled samples to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<(), String> {
        out.clear();
        let Some(resampler) = &mut self.resampler else {
            out.extend_from_slice(input);
            return Ok(());
        };

        self.pending_in.extend_from_slice(input);

        let chunk_frames = resampler.input_frames_next();
        let chunk_samples = chunk_frames * self.channels;

        let mut consumed = 0usize;
        while self.pending_in.len() - consumed >= chunk_samples {
            let slice = &self.pending_in[consumed..consumed + chunk_samples];
            let adapter = InterleavedSlice::new(slice, self.channels, chunk_frames)
                .map_err(|e| format!("resampler buffer error: {e}"))?;
            let resampled = resampler
                .process(&adapter, None)
                .map_err(|e| format!("resampling error: {e}"))?;
            out.extend_from_slice(resampled.take_data().as_slice());
            consumed += chunk_samples;
        }

        if consumed > 0 {
            self.pending_in.drain(..consumed);
        }

        Ok(())
    }

    /// Flush remaining buffered samples at end of track.
    pub fn flush(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        out.clear();
        let Some(resampler) = &mut self.resampler else {
            return Ok(());
        };

        if self.pending_in.is_empty() {
            return Ok(());
        }

        let rem_frames = self.pending_in.len() / self.channels;
        if rem_frames == 0 {
            self.pending_in.clear();
            return Ok(());
        }

        let needed_frames = resampler.input_frames_next();
        self.pending_in.resize(needed_frames * self.channels, 0.0);
        let adapter = InterleavedSlice::new(&self.pending_in, self.channels, needed_frames)
            .map_err(|e| format!("resampler flush buffer error: {e}"))?;
        let indexing = Indexing {
            partial_len: Some(rem_frames),
            ..Default::default()
        };
        let resampled = resampler
            .process(&adapter, Some(&indexing))
            .map_err(|e| format!("resampling flush error: {e}"))?;
        out.extend_from_slice(resampled.take_data().as_slice());
        self.pending_in.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_and_mute_state() {
        let state = PlaybackState::new(100, 48_000);
        assert_eq!(state.volume(), 100);
        assert!((state.effective_gain() - 1.0).abs() < 1e-6);

        assert_eq!(state.adjust_volume(10), 110);
        assert_eq!(state.adjust_volume(100), 150); // clamped at 150
        assert_eq!(state.adjust_volume(-200), 0); // clamped at 0

        state.adjust_volume(100);
        assert!(state.toggle_mute());
        assert_eq!(state.effective_gain(), 0.0);
        assert!(!state.toggle_mute());
        assert!((state.effective_gain() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn channel_remapping_mono_to_stereo_and_back() {
        let mut stereo = Vec::new();
        remap_channels(&[0.25, -0.5], 1, 2, &mut stereo);
        assert_eq!(stereo, vec![0.25, 0.25, -0.5, -0.5]);

        let mut mono = Vec::new();
        remap_channels(&[0.2, 0.6, -0.4, 0.4], 2, 1, &mut mono);
        assert!((mono[0] - 0.4).abs() < 1e-6);
        assert!(mono[1].abs() < 1e-6);
    }

    #[test]
    fn resampler_44100_to_48000_produces_expected_length() {
        let mut resampler = AudioResampler::new(44_100, 48_000, 2).unwrap();
        let input_frames = 4410; // 0.1s at 44.1kHz
        let mut input = Vec::with_capacity(input_frames * 2);
        for i in 0..input_frames {
            let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 44_100.0)).sin();
            input.push(s);
            input.push(s);
        }

        let mut out = Vec::new();
        resampler.process(&input, &mut out).unwrap();
        let mut tail = Vec::new();
        resampler.flush(&mut tail).unwrap();
        out.extend_from_slice(&tail);

        let out_frames = out.len() / 2;
        // 0.1s at 48kHz is ~4800 frames (with FFT chunk alignment)
        assert!(
            (4000..=6000).contains(&out_frames),
            "unexpected resampled frame count: {out_frames}"
        );
    }
}
