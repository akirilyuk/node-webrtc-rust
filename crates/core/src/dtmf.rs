//! RFC 4733 telephone-event (DTMF) helpers: payload parse/build, digit mapping, and the
//! receive-side per-tone dedupe.

use std::time::Duration;

/// Clock rate of `telephone-event` (RFC 4733 §2.1 for the 8 kHz variant used with G.711).
pub const TELEPHONE_EVENT_CLOCK_RATE: u32 = 8_000;
/// Samples per 20 ms packet at [`TELEPHONE_EVENT_CLOCK_RATE`].
pub const DTMF_SAMPLES_PER_PACKET: u32 = 160;
/// Packet interval while an event is sent.
pub const DTMF_PACKET_INTERVAL: Duration = Duration::from_millis(20);
/// Number of end-bit packets sent per event (RFC 4733 §2.5.1.4).
pub const DTMF_END_PACKETS: usize = 3;
/// Pause inserted by `,` in a digit string.
pub const DTMF_COMMA_PAUSE: Duration = Duration::from_millis(500);
/// Longest digit string accepted by the sender (commas included).
pub const DTMF_MAX_DIGITS: usize = 32;
/// Volume field of sent events: power level in -dBm0 (RFC 4733 §2.3.1.2).
pub const DTMF_VOLUME: u8 = 10;

/// Decoded 4-byte telephone-event payload (RFC 4733 §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfPayload {
    pub event: u8,
    pub end: bool,
    pub volume: u8,
    /// Duration so far in `telephone-event` clock units.
    pub duration: u16,
}

impl DtmfPayload {
    /// Parses the first four bytes of an RTP payload; `None` when shorter.
    pub fn parse(payload: &[u8]) -> Option<Self> {
        let b = payload.get(..4)?;
        Some(Self {
            event: b[0],
            end: b[1] & 0x80 != 0,
            volume: b[1] & 0x3F,
            duration: u16::from_be_bytes([b[2], b[3]]),
        })
    }

    /// Serializes to the 4-byte wire form.
    pub fn to_bytes(self) -> [u8; 4] {
        let d = self.duration.to_be_bytes();
        [
            self.event,
            (u8::from(self.end) << 7) | (self.volume & 0x3F),
            d[0],
            d[1],
        ]
    }
}

/// One received tone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfDigit {
    pub digit: char,
    /// RTP timestamp shared by every packet of the tone.
    pub rtp_timestamp: u32,
}

/// Event code to digit: 0-9, `*` (10), `#` (11), `A`-`D` (12-15). Other events (flash,
/// tones) are not digits.
pub fn digit_for_event(event: u8) -> Option<char> {
    match event {
        0..=9 => Some((b'0' + event) as char),
        10 => Some('*'),
        11 => Some('#'),
        12..=15 => Some((b'A' + (event - 12)) as char),
        _ => None,
    }
}

/// Digit to event code; `None` for anything outside `0-9*#A-D`.
pub fn event_for_digit(digit: char) -> Option<u8> {
    match digit {
        '0'..='9' => Some(digit as u8 - b'0'),
        '*' => Some(10),
        '#' => Some(11),
        'A'..='D' => Some(12 + (digit as u8 - b'A')),
        _ => None,
    }
}

/// Turns telephone-event packets into one digit per tone.
///
/// A tone is many packets sharing one RTP timestamp (progress packets, then the end packet,
/// usually sent three times). The digit is reported on the first packet seen for a new
/// timestamp, so a lost end packet does not lose the digit and repeats never duplicate it.
#[derive(Debug, Default)]
pub struct DtmfReceiver {
    /// Timestamps of the most recent tones; a late packet of an earlier tone is not new.
    recent: std::collections::VecDeque<u32>,
}

/// Tones remembered for dedupe.
const DTMF_RECENT_TONES: usize = 8;

impl DtmfReceiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one telephone-event packet; returns the digit when it starts a new tone.
    pub fn on_packet(&mut self, rtp_timestamp: u32, payload: &[u8]) -> Option<DtmfDigit> {
        let parsed = DtmfPayload::parse(payload)?;
        let digit = digit_for_event(parsed.event)?;
        if self.recent.contains(&rtp_timestamp) {
            return None;
        }
        if self.recent.len() == DTMF_RECENT_TONES {
            self.recent.pop_front();
        }
        self.recent.push_back(rtp_timestamp);
        Some(DtmfDigit {
            digit,
            rtp_timestamp,
        })
    }
}

/// One step of a parsed digit string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtmfStep {
    Digit(u8),
    Pause,
}

/// Parses a digit string (`0-9*#A-D`, `,` = pause). `None` when empty, longer than
/// [`DTMF_MAX_DIGITS`], or containing any other character.
pub fn parse_digit_string(digits: &str) -> Option<Vec<DtmfStep>> {
    if digits.is_empty() || digits.chars().count() > DTMF_MAX_DIGITS {
        return None;
    }
    digits
        .chars()
        .map(|c| {
            if c == ',' {
                Some(DtmfStep::Pause)
            } else {
                event_for_digit(c).map(DtmfStep::Digit)
            }
        })
        .collect()
}

/// Outcome of a send request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtmfSendResult {
    Sent,
    InvalidDigits,
    /// No telephone-event/8000 negotiated, or the negotiated audio codec is not G.711.
    Unsupported,
}

impl DtmfSendResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::InvalidDigits => "invalid_digits",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Timing of a send request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfOptions {
    /// Tone length, clamped to 40..=5000 ms and rounded up to whole 20 ms packets.
    pub duration_ms: u32,
    /// Silence between steps, clamped to 0..=5000 ms.
    pub gap_ms: u32,
}

impl Default for DtmfOptions {
    fn default() -> Self {
        Self {
            duration_ms: 100,
            gap_ms: 70,
        }
    }
}

impl DtmfOptions {
    pub(crate) fn clamped(self) -> Self {
        Self {
            duration_ms: self.duration_ms.clamp(40, 5_000),
            gap_ms: self.gap_ms.min(5_000),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(event: u8, end: bool, duration: u16) -> [u8; 4] {
        DtmfPayload {
            event,
            end,
            volume: DTMF_VOLUME,
            duration,
        }
        .to_bytes()
    }

    #[test]
    fn payload_roundtrip_and_fields() {
        let bytes = pl(11, true, 800);
        let p = DtmfPayload::parse(&bytes).unwrap();
        assert_eq!((p.event, p.end, p.volume, p.duration), (11, true, 10, 800));
        assert_eq!(bytes[1], 0x80 | 10);
        assert!(DtmfPayload::parse(&[1, 2, 3]).is_none());
    }

    #[test]
    fn digit_mapping_roundtrips() {
        for c in "0123456789*#ABCD".chars() {
            assert_eq!(digit_for_event(event_for_digit(c).unwrap()), Some(c));
        }
        assert_eq!(event_for_digit('x'), None);
        assert_eq!(event_for_digit('a'), None);
        assert_eq!(digit_for_event(16), None);
    }

    #[test]
    fn three_end_repeats_report_each_tone_once() {
        let mut rx = DtmfReceiver::new();
        let mut got = Vec::new();
        for (i, event) in [1u8, 2, 3, 11].into_iter().enumerate() {
            let ts = 1000 + i as u32 * 4000;
            for d in [160u16, 320] {
                got.extend(rx.on_packet(ts, &pl(event, false, d)));
            }
            for _ in 0..3 {
                got.extend(rx.on_packet(ts, &pl(event, true, 480)));
            }
        }
        let digits: String = got.iter().map(|d| d.digit).collect();
        assert_eq!(digits, "123#");
    }

    #[test]
    fn lost_progress_packets_still_report_the_tone() {
        let mut rx = DtmfReceiver::new();
        assert_eq!(rx.on_packet(5, &pl(5, true, 480)).unwrap().digit, '5');
        assert!(rx.on_packet(5, &pl(5, true, 480)).is_none());
    }

    #[test]
    fn late_packet_of_an_earlier_tone_is_not_a_new_tone() {
        let mut rx = DtmfReceiver::new();
        assert!(rx.on_packet(1000, &pl(1, false, 160)).is_some());
        assert!(rx.on_packet(2000, &pl(2, false, 160)).is_some());
        assert!(rx.on_packet(1000, &pl(1, true, 480)).is_none());
    }

    #[test]
    fn same_digit_twice_with_new_timestamps_is_two_tones() {
        let mut rx = DtmfReceiver::new();
        assert!(rx.on_packet(10, &pl(1, true, 160)).is_some());
        assert!(rx.on_packet(2000, &pl(1, true, 160)).is_some());
    }

    #[test]
    fn non_digit_events_and_short_payloads_are_ignored() {
        let mut rx = DtmfReceiver::new();
        assert!(rx.on_packet(1, &pl(16, false, 160)).is_none());
        assert!(rx.on_packet(2, &[1, 2]).is_none());
        // The ignored packets did not consume the timestamp.
        assert!(rx.on_packet(2, &pl(1, false, 160)).is_some());
    }

    #[test]
    fn digit_string_parsing() {
        assert_eq!(
            parse_digit_string("1,#"),
            Some(vec![
                DtmfStep::Digit(1),
                DtmfStep::Pause,
                DtmfStep::Digit(11)
            ])
        );
        assert!(parse_digit_string("").is_none());
        assert!(parse_digit_string("12x").is_none());
        assert!(parse_digit_string("1a").is_none());
        assert!(parse_digit_string(&"1".repeat(32)).is_some());
        assert!(parse_digit_string(&"1".repeat(33)).is_none());
    }
}
