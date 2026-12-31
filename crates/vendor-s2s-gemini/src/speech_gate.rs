//! Finds the end of agent speech in a stream that never pauses.
//!
//! `gemini-live-duplex-1` sends a "continuous 24 kHz audio stream without `output.interrupted`"
//! (https://aistudio.google.com/docs/live-api/live-interactions): between two answers it streams
//! silence. Passed on, that silence keeps the playback queue filled and the agent speaking for
//! ever. The gate drops it and passes audio on again when the model speaks.

use std::collections::VecDeque;

use node_webrtc_rust_speech::s2s::S2sOutput;

/// Highest sample of a silent chunk. Measured on the live stream (2026-12-29): near zero before the
/// first answer, noise with a peak of at most 64 afterwards; speech peaks above 2000.
const SILENCE_PEAK: u16 = 200;
/// Silence passed on after speech while no model transcript is open. The longest pause measured
/// inside an answer was 360 ms.
const HANGOVER_US: u64 = 400_000;
/// The same while the model's transcript is still open. `output.transcript.stop` arrived 0.2 to
/// 1.7 s after the last word; ending the speech before it would split the answer in two.
const OPEN_TRANSCRIPT_HANGOVER_US: u64 = 3_000_000;
/// Dropped audio that is sent after all when speech starts, so a soft first sound is not cut.
const PRE_ROLL_US: u64 = 100_000;

#[derive(Default)]
pub(crate) struct SpeechGate {
    /// Audio is passed on.
    open: bool,
    /// Silence since the last chunk with speech.
    silent_us: u64,
    /// The newest dropped chunks with their duration.
    held: VecDeque<(S2sOutput, u64)>,
}

impl SpeechGate {
    /// Takes one output of the vendor's audio stream, returns what the agent gets.
    /// `in_transcript`: the model's transcript is still open.
    pub fn push(&mut self, out: S2sOutput, in_transcript: bool) -> Vec<S2sOutput> {
        let S2sOutput::Audio {
            pcm, sample_rate, ..
        } = &out
        else {
            return vec![out];
        };
        let silent = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .all(|b| i16::from_le_bytes(*b).unsigned_abs() <= SILENCE_PEAK);
        let us = pcm.len() as u64 / 2 * 1_000_000 / u64::from((*sample_rate).max(1));
        if !silent {
            self.open = true;
            self.silent_us = 0;
            let mut all: Vec<_> = self.held.drain(..).map(|(o, _)| o).collect();
            all.push(out);
            return all;
        }
        if self.open {
            self.silent_us += us;
            let limit = if in_transcript {
                OPEN_TRANSCRIPT_HANGOVER_US
            } else {
                HANGOVER_US
            };
            if self.silent_us <= limit {
                return vec![out];
            }
            self.open = false;
        }
        self.held.push_back((out, us));
        while self.held.len() > 1 && self.held.iter().map(|(_, us)| us).sum::<u64>() > PRE_ROLL_US {
            self.held.pop_front();
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    /// 40 ms at 24 kHz, every sample `level`.
    fn chunk(level: i16) -> S2sOutput {
        S2sOutput::Audio {
            pcm: Bytes::from(level.to_le_bytes().repeat(960)),
            sample_rate: 24000,
            output_index: None,
        }
    }

    fn run(gate: &mut SpeechGate, level: i16, chunks: usize, in_transcript: bool) -> usize {
        (0..chunks)
            .map(|_| gate.push(chunk(level), in_transcript).len())
            .sum()
    }

    #[test]
    fn silence_before_the_first_speech_is_dropped() {
        let mut g = SpeechGate::default();
        assert_eq!(run(&mut g, 0, 50, false), 0);
        assert_eq!(run(&mut g, -64, 50, false), 0);
    }

    #[test]
    fn silence_ends_after_the_hangover() {
        let mut g = SpeechGate::default();
        assert_eq!(run(&mut g, 3000, 5, false), 5);
        assert_eq!(run(&mut g, 60, 50, false), 10);
    }

    #[test]
    fn a_pause_up_to_the_hangover_is_kept() {
        let mut g = SpeechGate::default();
        assert_eq!(run(&mut g, 3000, 5, false), 5);
        assert_eq!(run(&mut g, 60, 10, false), 10);
        assert_eq!(run(&mut g, -3000, 5, false), 5);
        assert_eq!(run(&mut g, 60, 50, false), 10);
    }

    #[test]
    fn speech_starts_with_the_pre_roll() {
        let mut g = SpeechGate::default();
        run(&mut g, 60, 48, false);
        run(&mut g, 61, 1, false);
        run(&mut g, 62, 1, false);
        assert_eq!(
            g.push(chunk(3000), false),
            vec![chunk(61), chunk(62), chunk(3000)]
        );
        assert_eq!(g.push(chunk(3000), false), vec![chunk(3000)]);
    }

    #[test]
    fn a_long_silent_chunk_is_kept_as_pre_roll() {
        let long = S2sOutput::Audio {
            pcm: Bytes::from(60i16.to_le_bytes().repeat(4800)),
            sample_rate: 24000,
            output_index: None,
        };
        let mut g = SpeechGate::default();
        assert!(g.push(long.clone(), false).is_empty());
        assert_eq!(g.push(chunk(3000), false), vec![long, chunk(3000)]);
    }

    #[test]
    fn an_open_transcript_keeps_the_speech_open_for_a_bounded_time() {
        let mut g = SpeechGate::default();
        run(&mut g, 3000, 1, true);
        assert_eq!(run(&mut g, 60, 40, true), 40);
        // The transcript stops: more than the hangover is silent already.
        assert_eq!(run(&mut g, 60, 5, false), 0);
        run(&mut g, 3000, 1, true);
        assert_eq!(run(&mut g, 60, 500, true), 75);
    }
}
