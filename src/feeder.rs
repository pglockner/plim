//! The thread that decodes: it keeps the current track's ring buffer full and, once all of that
//! track is in there, goes on with the next one, so that the two meet without a break.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use rtrb::Producer;

use crate::audio::{AudioResampler, OutputInfo, TrackClock, remap_channels};
use crate::decoder::{DecodeEvent, TrackDecoder};

pub enum FeedControl {
    /// Go to a position in the current track, which has no next track lined up.
    Seek(f64),
    /// Go on with this track after the current one.
    Next(Box<Source>),
    /// Forget the next track. It hasn't been heard.
    DropNext,
    Stop,
}

/// One track on its way from its file to its ring buffer.
pub struct Source {
    decoder: TrackDecoder,
    producer: Producer<f32>,
    clock: Arc<TrackClock>,
    /// Samples for the output that haven't found room in the ring buffer yet.
    ready: Vec<f32>,
    /// The next decoded samples say where in the track they are: after a start or a seek they
    /// needn't be the ones asked for.
    unplaced: bool,
    /// The file has nothing more to decode.
    read: bool,
    /// Output samples that are still inside the resampler then.
    tail: usize,
}

impl Source {
    pub fn new(decoder: TrackDecoder, producer: Producer<f32>, clock: Arc<TrackClock>) -> Self {
        Self {
            decoder,
            producer,
            clock,
            ready: Vec::new(),
            unplaced: true,
            read: false,
            tail: 0,
        }
    }

    /// Move samples into the ring buffer, as many as fit.
    fn write(&mut self) {
        let fitting = self.producer.slots().min(self.ready.len());
        if let Ok(mut chunk) = self.producer.write_chunk(fitting) {
            let (first, second) = chunk.as_mut_slices();
            let (to_first, to_second) = self.ready[..fitting].split_at(first.len());
            first.copy_from_slice(to_first);
            second.copy_from_slice(to_second);
            chunk.commit_all();
            self.ready.drain(..fitting);
            self.clock.add_written(fitting);
        }
    }

    /// Less than a quarter of the ring buffer is left to hear.
    fn runs_low(&self) -> bool {
        let size = self.producer.buffer().capacity();
        size - self.producer.slots() < size / 4
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Which {
    Current,
    Next,
}

pub struct Feeder {
    current: Source,
    next: Option<Source>,
    resampler: AudioResampler,
    out_rate: u32,
    out_channels: usize,
    decoded: Vec<f32>,
    mapped: Vec<f32>,
    resampled: Vec<f32>,
}

impl Feeder {
    pub fn new(current: Source, output: &OutputInfo) -> Result<Self, String> {
        let in_rate = current.decoder.info.sample_rate;
        Ok(Self {
            current,
            next: None,
            resampler: AudioResampler::new(in_rate, output.sample_rate, output.channels)?,
            out_rate: output.sample_rate,
            out_channels: output.channels,
            decoded: Vec::new(),
            mapped: Vec::new(),
            resampled: Vec::new(),
        })
    }

    /// Feed until told to stop.
    pub fn run(mut self, controls: &Receiver<FeedControl>) {
        loop {
            let pause = if self.step() {
                Duration::ZERO
            } else {
                Duration::from_millis(5)
            };
            let mut message = controls.recv_timeout(pause);
            // Of several seeks in a row only the last one counts.
            let (mut seeks, mut target) = (0, 0.0);
            loop {
                match message {
                    Ok(FeedControl::Seek(to)) => (seeks, target) = (seeks + 1, to),
                    Ok(FeedControl::Next(source)) => {
                        self.follow();
                        self.next = Some(*source);
                    }
                    Ok(FeedControl::DropNext) => self.drop_next(),
                    Ok(FeedControl::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => break,
                }
                message = controls.recv_timeout(Duration::ZERO);
            }
            if seeks > 0 {
                self.seek(seeks, target);
            }
        }
    }

    /// Once the next track is being heard, it is the current one.
    fn follow(&mut self) {
        if let Some(next) = self.next.take_if(|next| next.clock.has_started()) {
            self.current = next;
        }
    }

    /// Forget the next track. What has gone into the resampler behind the current one is left out
    /// there too.
    fn drop_next(&mut self) {
        self.follow();
        if self.next.take().is_some_and(|next| !next.unplaced) {
            self.drain();
        }
    }

    /// Do one piece of work. Returns `false` when there is none for now.
    fn step(&mut self) -> bool {
        self.follow();
        if !self.current.clock.is_decoded() {
            return self.feed(Which::Current);
        }
        match &self.next {
            Some(next) if !next.clock.is_decoded() => self.feed(Which::Next),
            _ => false,
        }
    }

    fn feed(&mut self, which: Which) -> bool {
        let Some(source) = self.source(which) else {
            return false;
        };
        source.write();
        if !source.ready.is_empty() {
            return false;
        }
        if !source.read {
            self.decode(which);
        } else if source.tail == 0 {
            source.clock.signal_eof();
        } else if which == Which::Next {
            // Its end waits for the track after it, which is not known before it is heard.
            return false;
        } else if self.next_runs_on() {
            self.decode(Which::Next);
        } else if self.next.is_some() || self.current.runs_low() {
            self.drain();
        } else {
            return false;
        }
        true
    }

    fn source(&mut self, which: Which) -> Option<&mut Source> {
        match which {
            Which::Current => Some(&mut self.current),
            Which::Next => self.next.as_mut(),
        }
    }

    /// The next track goes through the resampler right behind the current one, as if they were
    /// one file.
    fn next_runs_on(&self) -> bool {
        self.next.as_ref().is_some_and(|next| {
            !next.read && next.decoder.info.sample_rate == self.resampler.in_rate()
        })
    }

    /// Decode one packet of a track and convert it for the output.
    fn decode(&mut self, which: Which) {
        let source = match which {
            Which::Current => &mut self.current,
            Which::Next => match &mut self.next {
                Some(next) => next,
                None => return,
            },
        };
        let (in_rate, in_channels) = (
            source.decoder.info.sample_rate,
            source.decoder.info.channels,
        );
        let result = match source.decoder.decode_next(&mut self.decoded) {
            Ok(DecodeEvent::Samples { timestamp_secs }) => {
                if std::mem::take(&mut source.unplaced) {
                    source.clock.place_next(timestamp_secs);
                }
                let (decoded, mapped) = (&self.decoded, &mut self.mapped);
                remap_channels(decoded, in_channels, self.out_channels, mapped);
                self.use_resampler(in_rate)
                    .and_then(|()| self.resampler.process(&self.mapped, &mut self.resampled))
                    .map(|()| true)
            }
            Ok(DecodeEvent::Eof) => Ok(false),
            Err(err) => Err(err),
        };
        match result {
            Ok(true) => self.hand_out(which),
            Ok(false) => self.end(which),
            Err(err) => {
                if let Some(source) = self.source(which) {
                    source.clock.set_error(err);
                }
                self.end(which);
            }
        }
    }

    fn use_resampler(&mut self, in_rate: u32) -> Result<(), String> {
        if self.resampler.in_rate() != in_rate {
            self.resampler = AudioResampler::new(in_rate, self.out_rate, self.out_channels)?;
        }
        Ok(())
    }

    /// The file has been read to its end; some of it may still be inside the resampler.
    fn end(&mut self, which: Which) {
        let mut tail = self.resampler.owed() * self.out_channels;
        if which == Which::Next {
            tail = tail.saturating_sub(self.current.tail);
        }
        if let Some(source) = self.source(which) {
            source.read = true;
            source.tail = tail;
        }
    }

    /// Give out what the resampler returned for a packet of this track: first the samples that
    /// still belong to the track before it. Those of a next track that was dropped are nobody's.
    fn hand_out(&mut self, which: Which) {
        let samples = &self.resampled;
        if which == Which::Current {
            self.current.ready.extend_from_slice(samples);
            return;
        }
        let (before, own) = samples.split_at(self.current.tail.min(samples.len()));
        self.current.ready.extend_from_slice(before);
        self.current.tail -= before.len();
        if let Some(next) = &mut self.next {
            next.ready.extend_from_slice(own);
        }
    }

    /// Nothing runs on behind the current track: get the rest out of the resampler.
    fn drain(&mut self) {
        if let Err(err) = self.resampler.drain(&mut self.resampled) {
            self.current.clock.set_error(err);
            self.resampled.clear();
        }
        self.hand_out(Which::Next);
        self.current.tail = 0;
        if let Some(next) = &mut self.next {
            next.tail = 0;
        }
    }

    /// Carry out the last of these many seeks.
    fn seek(&mut self, seeks: usize, target_secs: f64) {
        self.follow();
        let current = &mut self.current;
        let landed = current.decoder.seek(target_secs).ok();
        if landed.is_some() {
            current.ready.clear();
            current.unplaced = true;
            current.read = false;
            current.tail = 0;
            self.resampler.reset();
        }
        current.clock.end_seeks(seeks, landed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AudioOutput, Controls};
    use crate::session::tests::{cut_tone, remove, tone};

    #[test]
    fn a_dropped_track_leaves_nothing_in_the_resampler() {
        let files = cut_tone("dropped", 44_100, &[10_000, 9_000]);
        let open = |i: usize, (producer, clock)| {
            Source::new(TrackDecoder::open(&files[i]).unwrap(), producer, clock)
        };
        // The first track is to follow itself, until the second one takes its place: after so many
        // steps, from before the end of the first is decoded to when much of its copy is.
        for steps in 0..40 {
            let info = OutputInfo {
                host_name: String::new(),
                device_name: String::new(),
                sample_rate: 48_000,
                channels: 1,
            };
            let (output, mut mixer, producer, clock) =
                AudioOutput::new(info, Arc::new(Controls::new(100)), |_| true);
            let mut feeder = Feeder::new(open(0, (producer, clock)), &output.info).unwrap();
            feeder.next = Some(open(0, output.line_up()));
            for _ in 0..steps {
                feeder.step();
            }
            assert!(output.withdraw());
            feeder.drop_next();
            feeder.next = Some(open(1, output.line_up()));

            let mut heard = Vec::new();
            for _ in 0..50 {
                while feeder.step() {}
                let mut buffer = [0.0f32; 512];
                mixer.fill(&mut buffer);
                heard.extend(buffer);
            }
            let (join, end) = (10_885, 20_681);
            let played = feeder.current.clock.position_secs() * 48_000.0;
            assert_eq!(played.round() as usize, end - join);
            for (i, s) in heard.iter().enumerate() {
                let wanted = if i < end { tone(i, 48_000) } else { 0.0 };
                // The last samples before the join may have been resampled towards the copy.
                let limit = if i.abs_diff(join) < 20 { 0.5 } else { 0.05 };
                assert!(
                    (s - wanted).abs() < limit,
                    "{steps} steps, sample {i}: {s}, not {wanted}"
                );
            }
        }
        remove(&files);
    }
}
