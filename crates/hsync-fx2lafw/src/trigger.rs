//! The simple trigger, matched by the host on the samples as they arrive, for the firmware has
//! none: conditions on any of D0–D7, all of which must hold at the same sample. Edges compare
//! a sample with the one before it, so the capture's first sample makes none.

use std::collections::VecDeque;

use hsync_core::{ChannelIndex, TriggerCondition};

/// The most samples kept from before the trigger: 64 MiB. A larger share of a long capture
/// keeps this much, and the trigger mark says where the trigger fell.
pub const MAX_PRE_SAMPLES: u64 = 64 << 20;

/// Conditions as bit masks over a sample byte, bit `n` for D`n`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Trigger {
    high: u8,
    low: u8,
    rise: u8,
    fall: u8,
    either: u8,
}

impl Trigger {
    /// The trigger of `conditions` on the channels set in `enabled`, or `Err` with the first
    /// channel the device does not have; `Ok(None)` when no condition takes part. Conditions
    /// on disabled channels are left out, as the other drivers do: they are not captured, so
    /// the user could not see what the capture waits for.
    pub fn new(
        conditions: &[(ChannelIndex, TriggerCondition)],
        enabled: u8,
    ) -> Result<Option<Self>, ChannelIndex> {
        let mut trigger = Self::default();
        for &(channel, condition) in conditions {
            let bit = 1u8
                .checked_shl(u32::from(channel))
                .filter(|_| channel < 8)
                .ok_or(channel)?;
            if condition == TriggerCondition::None || enabled & bit == 0 {
                continue;
            }
            match condition {
                TriggerCondition::High => trigger.high |= bit,
                TriggerCondition::Low => trigger.low |= bit,
                TriggerCondition::Rise => trigger.rise |= bit,
                TriggerCondition::Fall => trigger.fall |= bit,
                TriggerCondition::Both => trigger.either |= bit,
                TriggerCondition::None => {}
            }
        }
        Ok((trigger != Self::default()).then_some(trigger))
    }

    fn has_edges(&self) -> bool {
        self.rise | self.fall | self.either != 0
    }

    /// Whether `sample`, after `previous` (none for the first), meets every condition.
    pub fn fires(&self, previous: Option<u8>, sample: u8) -> bool {
        if sample & self.high != self.high || !sample & self.low != self.low {
            return false;
        }
        let Some(previous) = previous else {
            return !self.has_edges();
        };
        let rose = !previous & sample;
        let fell = previous & !sample;
        rose & self.rise == self.rise
            && fell & self.fall == self.fall
            && (previous ^ sample) & self.either == self.either
    }
}

/// Waits for the trigger, keeping the samples that will come before it.
#[derive(Debug)]
pub struct Waiting {
    trigger: Trigger,
    /// Samples kept from before the trigger.
    pre: usize,
    history: VecDeque<u8>,
    previous: Option<u8>,
}

impl Waiting {
    /// Waits for `trigger` with `pre` samples before it, at most [`MAX_PRE_SAMPLES`].
    pub fn new(trigger: Trigger, pre: u64) -> Self {
        let pre = usize::try_from(pre.min(MAX_PRE_SAMPLES)).unwrap_or(usize::MAX);
        Self {
            trigger,
            pre,
            history: VecDeque::with_capacity(pre),
            previous: None,
        }
    }

    /// The samples kept before the trigger.
    pub fn pre(&self) -> usize {
        self.pre
    }

    /// Looks for the trigger in the next samples. It is armed once the history is full, so
    /// that the capture always has `pre` samples before it. On a match, hands over the history,
    /// without copying it, and says where in `samples` the trigger fell; otherwise keeps the
    /// newest of them.
    pub fn scan(&mut self, samples: &[u8]) -> Option<(VecDeque<u8>, usize)> {
        for (index, &sample) in samples.iter().enumerate() {
            let armed = self.history.len() + index >= self.pre;
            let previous = if index == 0 {
                self.previous
            } else {
                Some(samples[index - 1])
            };
            if armed && self.trigger.fires(previous, sample) {
                self.keep(&samples[..index]);
                return Some((std::mem::take(&mut self.history), index));
            }
        }
        self.keep(samples);
        self.previous = samples.last().copied().or(self.previous);
        None
    }

    fn keep(&mut self, samples: &[u8]) {
        let samples = &samples[samples.len().saturating_sub(self.pre)..];
        self.history.extend(samples);
        let excess = self.history.len().saturating_sub(self.pre);
        self.history.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TriggerCondition::{Both, Fall, High, Low, None as Off, Rise};

    fn trigger(conditions: &[(ChannelIndex, TriggerCondition)]) -> Trigger {
        Trigger::new(conditions, 0xff)
            .expect("channels")
            .expect("a condition")
    }

    /// Where a trigger fires in `samples`, sample by sample from the definition.
    fn naive(trigger: &Trigger, samples: &[u8], pre: usize) -> Option<usize> {
        (pre..samples.len()).find(|&index| {
            trigger.fires(
                index.checked_sub(1).map(|before| samples[before]),
                samples[index],
            )
        })
    }

    #[test]
    fn matches_each_condition() {
        assert!(trigger(&[(0, High)]).fires(None, 0b01));
        assert!(!trigger(&[(0, High)]).fires(None, 0b10));
        assert!(trigger(&[(1, Low)]).fires(None, 0b01));
        assert!(trigger(&[(1, Rise)]).fires(Some(0b00), 0b10));
        assert!(!trigger(&[(1, Rise)]).fires(Some(0b10), 0b10));
        assert!(
            !trigger(&[(1, Rise)]).fires(None, 0b10),
            "no edge at the first sample"
        );
        assert!(trigger(&[(7, Fall)]).fires(Some(0x80), 0x00));
        assert!(trigger(&[(3, Both)]).fires(Some(0x08), 0x00));
        assert!(trigger(&[(3, Both)]).fires(Some(0x00), 0x08));
        assert!(!trigger(&[(3, Both)]).fires(Some(0x08), 0x08));
    }

    #[test]
    fn needs_every_condition_at_the_same_sample() {
        let scl_rises_while_sda_low = trigger(&[(0, Rise), (1, Low), (2, Off)]);
        assert!(scl_rises_while_sda_low.fires(Some(0b00), 0b01));
        assert!(!scl_rises_while_sda_low.fires(Some(0b00), 0b11));
        assert!(!scl_rises_while_sda_low.fires(Some(0b01), 0b01));
    }

    #[test]
    fn has_no_trigger_without_conditions_and_refuses_channels_it_lacks() {
        assert_eq!(Trigger::new(&[], 0xff), Ok(None));
        assert_eq!(Trigger::new(&[(5, Off)], 0xff), Ok(None));
        assert_eq!(Trigger::new(&[(0, High), (8, Rise)], 0xff), Err(8));
        assert_eq!(Trigger::new(&[(8, Off)], 0xff), Err(8));
    }

    #[test]
    fn leaves_out_conditions_on_disabled_channels() {
        let d0_only = Trigger::new(&[(0, Rise), (3, Rise)], 0b0000_0001);
        assert_eq!(d0_only, Ok(Some(trigger(&[(0, Rise)]))));
        assert_eq!(Trigger::new(&[(3, Rise)], 0b1111_0111), Ok(None));
        // A channel the device lacks is refused whether or not anything is enabled.
        assert_eq!(Trigger::new(&[(9, Rise)], 0), Err(9));
    }

    #[test]
    fn finds_the_trigger_where_the_definition_does_however_the_samples_are_cut() {
        let mut state = 1u64;
        let samples: Vec<u8> = (0..20_000)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                // Mostly quiet, so that triggers fire late.
                if (state >> 60) == 0 {
                    (state >> 40) as u8
                } else {
                    0
                }
            })
            .collect();
        let triggers = [
            trigger(&[(0, Rise)]),
            trigger(&[(5, Fall), (2, High)]),
            trigger(&[(1, Both), (6, Low)]),
            trigger(&[(7, High)]),
        ];
        for trigger in &triggers {
            for pre in [0, 1, 63, 1000, 19_999] {
                let expected = naive(trigger, &samples, pre);
                for cut in [1, 7, 512, 4096, 20_000] {
                    let mut waiting = Waiting::new(*trigger, pre as u64);
                    let mut seen = 0;
                    let mut found = None;
                    for piece in samples.chunks(cut) {
                        if let Some((history, index)) = waiting.scan(piece) {
                            let at = seen + index;
                            assert_eq!(history, &samples[at - pre..at], "history");
                            found = Some(at);
                            break;
                        }
                        seen += piece.len();
                    }
                    assert_eq!(found, expected, "{trigger:?} pre {pre} cut {cut}");
                }
            }
        }
    }

    #[test]
    fn caps_the_history() {
        assert_eq!(
            Waiting::new(trigger(&[(0, High)]), u64::MAX).pre() as u64,
            MAX_PRE_SAMPLES
        );
    }
}
