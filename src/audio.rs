use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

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

/// Pause, mute and volume: what the listener has set, whatever is playing. Read by the audio
/// callback, so lock-free.
pub struct Controls {
    paused: AtomicBool,
    muted: AtomicBool,
    volume_pct: AtomicU16,
}

impl Controls {
    pub fn new(initial_volume: u16) -> Self {
        Self {
            paused: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            volume_pct: AtomicU16::new(initial_volume.min(150)),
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
}

/// How far one track has been decoded and heard, in samples of its ring buffer. The audio callback
/// uses only the atomics; the player and the feeder also share `place`.
pub struct TrackClock {
    /// Its first sample has gone to the device.
    started: AtomicBool,
    /// All of it is in its ring buffer.
    eof_reached: AtomicBool,
    /// Samples the feeder has put in.
    written: AtomicU64,
    /// Samples the audio callback has taken out.
    heard: AtomicU64,
    /// The callback leaves out what comes before this sample: it is from before a seek.
    skip_to: AtomicU64,
    /// Where the callback last found the track at its end, with nothing lined up behind it.
    ended_at: AtomicU64,
    place: Mutex<Place>,
    samples_per_sec: f64,
    /// What ended the track early.
    error: OnceLock<String>,
}

/// Which position in the track the samples in the ring buffer belong to.
#[derive(Default)]
struct Place {
    /// This sample is the one at `secs`, and the others follow it.
    sample: u64,
    secs: f64,
    /// Seeks the feeder hasn't carried out yet, and where the last of them goes.
    seeks: usize,
    target: f64,
}

impl TrackClock {
    fn new(output: &OutputInfo) -> Self {
        Self {
            started: AtomicBool::new(false),
            eof_reached: AtomicBool::new(false),
            written: AtomicU64::new(0),
            heard: AtomicU64::new(0),
            skip_to: AtomicU64::new(0),
            ended_at: AtomicU64::new(u64::MAX),
            place: Mutex::default(),
            samples_per_sec: f64::from(output.sample_rate) * output.channels as f64,
            error: OnceLock::new(),
        }
    }

    fn place(&self) -> MutexGuard<'_, Place> {
        self.place.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn add_written(&self, samples: usize) {
        self.written.fetch_add(samples as u64, Ordering::Release);
    }

    /// The next sample to be written is from this position in the track.
    pub fn place_next(&self, secs: f64) {
        let mut place = self.place();
        place.sample = self.written.load(Ordering::Acquire);
        place.secs = secs.max(0.0);
    }

    pub fn position_secs(&self) -> f64 {
        let place = self.place();
        if place.seeks > 0 {
            return place.target;
        }
        let samples = self
            .heard
            .load(Ordering::Acquire)
            .saturating_sub(place.sample);
        place.secs + samples as f64 / self.samples_per_sec
    }

    /// From now on the track is at `target`, and not at its end, while the feeder gets there.
    pub fn ask_seek(&self, target: f64) {
        let mut place = self.place();
        place.seeks += 1;
        place.target = target;
        self.eof_reached.store(false, Ordering::Release);
    }

    /// The feeder has carried out this many seeks. What is in the ring buffer is not wanted any
    /// more if it `landed` somewhere.
    pub fn end_seeks(&self, seeks: usize, landed: Option<f64>) {
        if let Some(secs) = landed {
            self.place_next(secs);
            let written = self.written.load(Ordering::Acquire);
            self.skip_to.store(written, Ordering::Release);
        }
        self.place().seeks -= seeks;
    }

    #[cfg(test)]
    pub fn is_seeking(&self) -> bool {
        self.place().seeks > 0
    }

    /// All of the track has been written, unless a seek has been asked for by now.
    pub fn signal_eof(&self) {
        let place = self.place();
        if place.seeks == 0 {
            self.eof_reached.store(true, Ordering::Release);
        }
    }

    pub fn is_decoded(&self) -> bool {
        self.eof_reached.load(Ordering::Acquire)
    }

    pub fn has_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// It has been heard to its end, and nothing was lined up behind it.
    pub fn is_finished(&self) -> bool {
        self.is_decoded()
            && self.ended_at.load(Ordering::Acquire) == self.written.load(Ordering::Acquire)
    }

    pub fn set_error(&self, error: String) {
        let _ = self.error.set(error);
    }

    pub fn error(&self) -> Option<&str> {
        self.error.get().map(String::as_str)
    }
}

/// The listening end of one track: its samples, waiting to be heard.
pub struct Segment {
    consumer: Consumer<f32>,
    clock: Arc<TrackClock>,
}

impl Segment {
    /// How many samples from before a seek are still in front.
    fn outdated(&self) -> usize {
        let skip_to = self.clock.skip_to.load(Ordering::Acquire);
        skip_to.saturating_sub(self.clock.heard.load(Ordering::Relaxed)) as usize
    }

    fn skip_outdated(&mut self) {
        let outdated = self.outdated();
        if let Ok(chunk) = self.consumer.read_chunk(outdated) {
            chunk.commit_all();
            self.clock
                .heard
                .fetch_add(outdated as u64, Ordering::Release);
        }
    }
}

/// The track to go on with when the current one has been heard to its end.
type NextSegment = Arc<Mutex<Option<Segment>>>;

/// The lined-up track is being put in or taken out at this moment.
struct Busy;

/// Fills the device's buffers: one track's samples, and the next track's right behind them.
pub struct Mixer {
    current: Segment,
    next: NextSegment,
    controls: Arc<Controls>,
    channels: usize,
    smoothed_gain: f32,
}

impl Mixer {
    /// Runs in the audio callback, so it never blocks, and frees no memory: a track's ring buffer
    /// and clock are also held by the feeder and the player, which let go of them only after
    /// `has_started` says that the next track has taken over.
    pub fn fill<T: SizedSample + FromSample<f32>>(&mut self, data: &mut [T]) {
        self.current.skip_outdated();

        let mut written = 0;
        while !self.controls.is_paused() {
            written += self.read_current(&mut data[written..]);
            // Ask for the end before looking for samples: it is signaled behind the last one.
            let decoded = self.current.clock.is_decoded();
            if !decoded || self.current.consumer.slots() >= self.channels {
                break;
            }
            match self.take_next() {
                Ok(Some(next)) => {
                    self.current = next;
                    self.current.clock.started.store(true, Ordering::Release);
                }
                Ok(None) => {
                    let clock = &self.current.clock;
                    let heard = clock.heard.load(Ordering::Relaxed);
                    clock.ended_at.store(heard, Ordering::Release);
                    break;
                }
                Err(Busy) => break,
            }
        }

        for sample in &mut data[written..] {
            *sample = T::from_sample(0.0);
        }
    }

    /// The lined-up track. The player locks it only to put a track in or take it out, so a short
    /// wait outlasts that. Should it not, whether there is a track is for the next buffer to ask.
    fn take_next(&self) -> Result<Option<Segment>, Busy> {
        for _ in 0..1000 {
            match self.next.try_lock() {
                Ok(mut next) => return Ok(next.take()),
                Err(TryLockError::Poisoned(next)) => return Ok(next.into_inner().take()),
                Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
            }
        }
        Err(Busy)
    }

    /// The next buffer can be filled without waiting for the feeder.
    #[cfg(test)]
    pub fn is_fed(&self, samples: usize) -> bool {
        let fed =
            |s: &Segment| s.clock.is_decoded() || s.consumer.slots() >= samples + s.outdated();
        let next = self.next.lock().unwrap();
        fed(&self.current) && (!self.current.clock.is_decoded() || next.as_ref().is_none_or(fed))
    }

    /// Returns how many samples it wrote: fewer than asked when the decoder is behind or done.
    fn read_current<T: SizedSample + FromSample<f32>>(&mut self, data: &mut [T]) -> usize {
        let target_gain = self.controls.effective_gain();
        let to_read = self.current.consumer.slots().min(data.len());
        // Ensure we consume whole frames so channel alignment never drifts.
        let aligned = (to_read / self.channels) * self.channels;
        let Ok(chunk) = self.current.consumer.read_chunk(aligned) else {
            return 0;
        };
        let (first, second) = chunk.as_slices();
        for (out, &s) in data.iter_mut().zip(first.iter().chain(second)) {
            // Fast per-sample gain smoothing eliminates zipper clicks on volume/mute changes.
            self.smoothed_gain += (target_gain - self.smoothed_gain) * 0.01;
            *out = T::from_sample(soft_clip(s * self.smoothed_gain));
        }
        chunk.commit_all();
        self.current
            .clock
            .heard
            .fetch_add(aligned as u64, Ordering::Release);
        aligned
    }
}

/// An audio output that stays open from one track to the next.
pub struct AudioOutput {
    pub info: OutputInfo,
    next: NextSegment,
    /// Whether a track of this sample rate would open the output just as it is open now.
    suits: Arc<dyn Fn(u32) -> bool + Send + Sync>,
}

impl AudioOutput {
    /// The output and what fills its buffers, playing `first`.
    pub fn new(
        info: OutputInfo,
        controls: Arc<Controls>,
        suits: impl Fn(u32) -> bool + Send + Sync + 'static,
    ) -> (Self, Mixer, Producer<f32>, Arc<TrackClock>) {
        let next = NextSegment::default();
        let (segment, producer, clock) = new_segment(&info);
        let mixer = Mixer {
            current: segment,
            next: Arc::clone(&next),
            smoothed_gain: controls.effective_gain(),
            controls,
            channels: info.channels,
        };
        let suits = Arc::new(suits);
        (Self { info, next, suits }, mixer, producer, clock)
    }

    pub fn suits(&self) -> Arc<dyn Fn(u32) -> bool + Send + Sync> {
        Arc::clone(&self.suits)
    }

    /// Line a track up behind the current one. Its samples go into the returned ring buffer.
    pub fn line_up(&self) -> (Producer<f32>, Arc<TrackClock>) {
        let (segment, producer, clock) = new_segment(&self.info);
        *self.next.lock().unwrap_or_else(PoisonError::into_inner) = Some(segment);
        (producer, clock)
    }

    /// Take the lined-up track back. Returns `false` when it is too late: it is being heard.
    pub fn withdraw(&self) -> bool {
        let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
        next.take().is_some()
    }
}

/// A track's own ring buffer and clock: ~0.4s (rounded up to a frame multiple).
fn new_segment(info: &OutputInfo) -> (Segment, Producer<f32>, Arc<TrackClock>) {
    let ring_frames = ((info.sample_rate as usize) * 2 / 5).max(4096);
    let (producer, consumer) = RingBuffer::<f32>::new(ring_frames * info.channels);
    let clock = Arc::new(TrackClock::new(info));
    let segment = Segment {
        consumer,
        clock: Arc::clone(&clock),
    };
    (segment, producer, clock)
}

/// What opening the default output for a track comes down to.
struct OutputChoice {
    device: cpal::Device,
    device_id: Option<cpal::DeviceId>,
    /// Try to match the track's native sample rate if supported by the output device to avoid
    /// resampling; otherwise fall back to the device's default output configuration.
    config: StreamConfig,
    format: SampleFormat,
}

impl OutputChoice {
    fn for_rate(preferred_sample_rate: u32) -> Result<Self, String> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| "no default audio output device available".to_string())?;
        let (config, format) = choose_output_config(&device, preferred_sample_rate)?;
        Ok(Self {
            device_id: device.id().ok(),
            device,
            config,
            format,
        })
    }
}

/// Open the system's default output for a track of this sample rate, and start it.
pub fn open_output(
    preferred_sample_rate: u32,
    controls: Arc<Controls>,
) -> Result<(Stream, AudioOutput, Producer<f32>, Arc<TrackClock>), String> {
    let OutputChoice {
        device,
        device_id,
        config,
        format,
    } = OutputChoice::for_rate(preferred_sample_rate)?;
    let info = OutputInfo {
        host_name: cpal::default_host().id().name().to_ascii_lowercase(),
        device_name: device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "default".to_string()),
        sample_rate: config.sample_rate,
        channels: usize::from(config.channels),
    };

    let suits = move |sample_rate| {
        // The same rate gets the same answer, unless the default device is another one by now.
        // Only another rate takes a look at the device, which some of ALSA's refuse while open.
        if sample_rate == preferred_sample_rate {
            let device = cpal::default_host().default_output_device();
            return device.is_some_and(|device| device.id().ok() == device_id);
        }
        OutputChoice::for_rate(sample_rate).is_ok_and(|choice| {
            choice.device_id == device_id
                && choice.config.sample_rate == config.sample_rate
                && choice.config.channels == config.channels
                && choice.format == format
        })
    };
    let (output, mixer, producer, clock) = AudioOutput::new(info, controls, suits);

    let stream = match format {
        SampleFormat::F32 => build_stream::<f32>(&device, &config, mixer),
        SampleFormat::I16 => build_stream::<i16>(&device, &config, mixer),
        SampleFormat::U16 => build_stream::<u16>(&device, &config, mixer),
        SampleFormat::I32 => build_stream::<i32>(&device, &config, mixer),
        SampleFormat::F64 => build_stream::<f64>(&device, &config, mixer),
        other => Err(format!("unsupported output sample format: {other:?}")),
    }?;
    stream
        .play()
        .map_err(|e| format!("failed to start audio playback stream: {e}"))?;
    Ok((stream, output, producer, clock))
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

fn build_stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut mixer: Mixer,
) -> Result<Stream, String> {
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

    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _| mixer.fill(data),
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

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Resampling stage wrapping `rubato::Fft` (or zero-overhead pass-through when rates match).
///
/// What comes out lines up with what went in: the resampler's own delay is left out at the
/// start, and `owed` says how much of the input is still inside. Around the input it hears the
/// first and the last frame held, not silence, which would dent the sound at both ends and click
/// where another track meets it.
pub struct AudioResampler {
    channels: usize,
    in_rate: u32,
    out_rate: u32,
    resampler: Option<Fft<f32>>,
    pending_in: Vec<f32>,
    /// Output frames of the resampler's delay still to leave out.
    skip: usize,
    last_frame: Vec<f32>,
    frames_in: u64,
    frames_out: u64,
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

        let mut this = Self {
            channels,
            in_rate,
            out_rate,
            resampler,
            pending_in: Vec::new(),
            skip: 0,
            last_frame: Vec::new(),
            frames_in: 0,
            frames_out: 0,
        };
        this.reset();
        Ok(this)
    }

    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn reset(&mut self) {
        self.pending_in.clear();
        self.last_frame.clear();
        self.frames_in = 0;
        self.frames_out = 0;
        if let Some(r) = &mut self.resampler {
            r.reset();
            self.skip = r.output_delay();
        }
    }

    /// Output frames that belong to the input so far and haven't come out yet.
    pub fn owed(&self) -> usize {
        if self.resampler.is_none() {
            return 0;
        }
        let due = (self.frames_in * u64::from(self.out_rate)).div_ceil(u64::from(self.in_rate));
        due.saturating_sub(self.frames_out) as usize
    }

    /// Feed interleaved samples (already in output channel layout); the resampled samples
    /// replace the contents of `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<(), String> {
        out.clear();
        let Some(resampler) = &mut self.resampler else {
            out.extend_from_slice(input);
            return Ok(());
        };

        if self.last_frame.is_empty() && input.len() >= self.channels {
            // As many frames as the delay covers, rounded up to a whole number of output frames.
            let common = gcd(self.in_rate, self.out_rate);
            let (unit_in, unit_out) = (self.in_rate / common, self.out_rate / common);
            let units = self.skip.div_ceil(unit_out as usize);
            let held = input[..self.channels].repeat(units * unit_in as usize);
            self.pending_in.extend_from_slice(&held);
            self.skip += units * unit_out as usize;
        }
        if let Some(start) = input.len().checked_sub(self.channels) {
            self.last_frame.clear();
            self.last_frame.extend_from_slice(&input[start..]);
        }
        self.pending_in.extend_from_slice(input);
        self.frames_in += (input.len() / self.channels) as u64;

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

        let skipped = self.skip.min(out.len() / self.channels);
        out.drain(..skipped * self.channels);
        self.skip -= skipped;
        self.frames_out += (out.len() / self.channels) as u64;
        Ok(())
    }

    /// Get out what is owed when no more input follows, and start afresh.
    pub fn drain(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        out.clear();
        let owed = self.owed() * self.channels;
        let held = self.last_frame.repeat(1024);
        let mut piece = Vec::new();
        while out.len() < owed {
            self.process(&held, &mut piece)?;
            out.extend_from_slice(&piece);
        }
        out.truncate(owed);
        self.reset();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_and_mute_state() {
        let state = Controls::new(100);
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
    fn a_locked_next_track_is_still_the_next_one() {
        let info = OutputInfo {
            host_name: String::new(),
            device_name: String::new(),
            sample_rate: 48_000,
            channels: 1,
        };
        let (output, mut mixer, mut producer, clock) =
            AudioOutput::new(info, Arc::new(Controls::new(100)), |_| true);
        let (mut next_producer, next_clock) = output.line_up();
        producer.push(0.25).unwrap();
        clock.add_written(1);
        clock.signal_eof();
        next_producer.push(0.5).unwrap();

        let mut buffer = [0.0f32; 2];
        let lock = output.next.lock().unwrap();
        mixer.fill(&mut buffer);
        drop(lock);
        assert!(!clock.is_finished() && !next_clock.has_started());
        mixer.fill(&mut buffer);
        assert!(next_clock.has_started());
        assert_eq!(buffer, [0.5, 0.0]);
    }

    #[test]
    fn resampled_audio_keeps_its_length_and_place() {
        let tone =
            |rate: f64| move |i: usize| (i as f64 * 440.0 * std::f64::consts::TAU / rate).sin();
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (96_000, 48_000)] {
            let mut resampler = AudioResampler::new(from, to, 1).unwrap();
            let frames = from as usize / 7;
            let input: Vec<f32> = (0..frames)
                .map(tone(from.into()))
                .map(|s| s as f32)
                .collect();
            let (mut out, mut tail) = (Vec::new(), Vec::new());
            resampler.process(&input, &mut out).unwrap();
            resampler.drain(&mut tail).unwrap();
            out.extend_from_slice(&tail);

            let wanted = (frames * to as usize).div_ceil(from as usize);
            assert_eq!(out.len(), wanted, "{from} -> {to}");
            for (i, &s) in out.iter().enumerate() {
                let off = (f64::from(s) - tone(to.into())(i)).abs();
                let at_an_end = i < 300 || i >= wanted - 300;
                let limit = if at_an_end { 0.05 } else { 0.001 };
                assert!(off < limit, "{from} -> {to}: sample {i} is off by {off}");
            }
        }
    }
}
