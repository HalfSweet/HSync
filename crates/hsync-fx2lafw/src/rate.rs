//! Sample rates, and the start command that sets each one.
//!
//! The firmware samples once per pass through a GPIF waveform of delay states and one sampling
//! state (`gpif_acquisition_prepare()` in `gpif-acquisition.c`): `delay_high` delay states of
//! 256 interface clocks, one of `delay_low` clocks when that is not zero, and the sampling
//! state's one clock. A sample therefore takes `256 * delay_high + delay_low + 1` clocks of
//! the 30 or 48 MHz interface clock, and the firmware refuses `delay_high` of 6 or more. That a
//! delay of 0 lasts 256 clocks is the GPIF's rule (EZ-USB technical reference manual, GPIF
//! waveform descriptors); the captures of a known clock in `tests/` agree with it.

use crate::protocol::StartCommand;

/// `CMD_START_FLAGS_CLK_48MHZ`: the 48 MHz interface clock rather than 30 MHz.
const CLOCK_48MHZ: u8 = 1 << 6;
/// `CMD_START_FLAGS_SAMPLE_16BIT` is not set: one byte per sample, channels D0–D7.
const SAMPLE_8BIT: u8 = 0;
/// The firmware refuses `delay_high` from this value up.
const MAX_DELAY_HIGH: u64 = 6;

/// The rates offered, ascending. Each is an exact division of one of the interface clocks
/// within the firmware's longest waveform; 24 MHz is the fastest the 8-channel stream keeps up
/// at on USB 2.0, the clones' rating.
pub const SAMPLERATES: &[u64] = &[
    20_000, 25_000, 50_000, 100_000, 200_000, 250_000, 500_000, 1_000_000, 2_000_000, 3_000_000,
    4_000_000, 5_000_000, 6_000_000, 8_000_000, 10_000_000, 12_000_000, 15_000_000, 16_000_000,
    24_000_000,
];

/// The fastest rate offered.
pub const MAX_SAMPLERATE: u64 = 24_000_000;

/// The start command sampling 8 channels at exactly `samplerate`, on the 48 MHz clock when it
/// divides it and on the 30 MHz one otherwise; `None` when neither can.
pub fn start_command(samplerate: u64) -> Option<StartCommand> {
    [(48_000_000, CLOCK_48MHZ), (30_000_000, 0)]
        .into_iter()
        .find_map(|(clock, flag)| {
            if samplerate == 0 || samplerate > MAX_SAMPLERATE || clock % samplerate != 0 {
                return None;
            }
            let delay = clock / samplerate - 1;
            let delay_high = delay / 256;
            (delay_high < MAX_DELAY_HIGH).then_some(StartCommand {
                flags: flag | SAMPLE_8BIT,
                delay_high: delay_high as u8,
                delay_low: (delay % 256) as u8,
            })
        })
}

/// The rate a start command samples at, from the waveform it builds.
pub fn samplerate_of(command: StartCommand) -> u64 {
    let clock = if command.flags & CLOCK_48MHZ != 0 {
        48_000_000
    } else {
        30_000_000
    };
    let clocks = 256 * u64::from(command.delay_high) + u64::from(command.delay_low) + 1;
    clock / clocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_rate_is_set_exactly() {
        for &rate in SAMPLERATES {
            let command = start_command(rate).expect("an offered rate has a command");
            assert_eq!(samplerate_of(command), rate, "{rate}");
            assert!(u64::from(command.delay_high) < MAX_DELAY_HIGH, "{rate}");
        }
        assert!(SAMPLERATES.is_sorted());
        assert_eq!(SAMPLERATES.last(), Some(&MAX_SAMPLERATE));
    }

    #[test]
    fn encodes_the_waveform_delays_of_known_rates() {
        let command = |flags, delay_high, delay_low| {
            Some(StartCommand {
                flags,
                delay_high,
                delay_low,
            })
        };
        // 48 MHz / 2: one delay clock and the sampling clock.
        assert_eq!(start_command(24_000_000), command(0x40, 0, 1));
        assert_eq!(start_command(1_000_000), command(0x40, 0, 47));
        // 48 MHz / 960 = 959 delay clocks: three of 256 and 191.
        assert_eq!(start_command(50_000), command(0x40, 3, 191));
        // Neither 5 MHz nor 20 kHz divides 48 MHz within the waveform; both divide 30 MHz.
        assert_eq!(start_command(5_000_000), command(0x00, 0, 5));
        assert_eq!(start_command(20_000), command(0x00, 5, 219));
    }

    #[test]
    fn refuses_rates_neither_clock_reaches() {
        for rate in [0, 7_000_000, 20_000_000, 30_000_000, 48_000_000, 10_000, 1] {
            assert_eq!(start_command(rate), None, "{rate}");
        }
    }
}
