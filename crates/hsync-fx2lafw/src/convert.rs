//! The firmware's samples, one byte each with channel D`n` in bit `n`, re-cut into the cross
//! format of [`hsync_driver::Packet::Logic`]: per group of 64 samples, one little-endian `u64`
//! for each enabled channel in ascending order, bit `j` holding the group's sample `j`.

/// Samples in a group of the cross format.
pub const GROUP: usize = 64;

/// Transposes an 8×8 bit matrix: byte `r` bit `c` moves to byte `c` bit `r` (the three-step
/// swap of Hacker's Delight, §7-3). With samples as rows, each byte of the result holds one
/// channel's 8 samples.
fn transpose8(mut x: u64) -> u64 {
    let t = (x ^ (x >> 7)) & 0x00aa_00aa_00aa_00aa;
    x ^= t ^ (t << 7);
    let t = (x ^ (x >> 14)) & 0x0000_cccc_0000_cccc;
    x ^= t ^ (t << 14);
    let t = (x ^ (x >> 28)) & 0x0000_0000_f0f0_f0f0;
    x ^ t ^ (t << 28)
}

/// Converts a stream of samples cut anywhere into whole groups of the cross format.
#[derive(Debug, Clone)]
pub struct Converter {
    channels: Vec<u8>,
    pending: Vec<u8>,
}

impl Converter {
    /// Converts for the enabled `channels`, ascending, each below 8.
    pub fn new(channels: Vec<u8>) -> Self {
        debug_assert!(channels.is_sorted() && channels.iter().all(|&channel| channel < 8));
        Self {
            channels,
            pending: Vec::with_capacity(GROUP),
        }
    }

    /// Samples received and not yet in a whole group.
    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Appends the cross format of every group `samples` completes to `out`; a partial group
    /// at the end waits for the next call.
    pub fn push(&mut self, mut samples: &[u8], out: &mut Vec<u8>) {
        if !self.pending.is_empty() {
            let take = samples.len().min(GROUP - self.pending.len());
            self.pending.extend_from_slice(&samples[..take]);
            samples = &samples[take..];
            if self.pending.len() < GROUP {
                return;
            }
            let group = std::mem::take(&mut self.pending);
            self.group(&group, out);
            self.pending = group;
            self.pending.clear();
        }
        let (groups, rest) = samples.as_chunks::<GROUP>();
        out.reserve(groups.len() * self.channels.len() * 8);
        for group in groups {
            self.group(group, out);
        }
        self.pending.extend_from_slice(rest);
    }

    fn group(&self, group: &[u8], out: &mut Vec<u8>) {
        let mut words = [0u64; 8];
        for (eighth, samples) in group.as_chunks::<8>().0.iter().enumerate() {
            let channels = transpose8(u64::from_le_bytes(*samples));
            for (channel, word) in words.iter_mut().enumerate() {
                *word |= (channels >> (8 * channel) & 0xff) << (8 * eighth);
            }
        }
        for &channel in &self.channels {
            out.extend_from_slice(&words[usize::from(channel)].to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bit by bit, as the format is defined.
    fn naive(samples: &[u8], channels: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for group in samples.as_chunks::<GROUP>().0 {
            for &channel in channels {
                let word = group.iter().enumerate().fold(0u64, |word, (j, sample)| {
                    word | u64::from(sample >> channel & 1) << j
                });
                out.extend_from_slice(&word.to_le_bytes());
            }
        }
        out
    }

    /// A deterministic stream of every kind of byte.
    fn samples(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn transposes_like_the_definition() {
        for seed in 0..64 {
            let x = u64::from_le_bytes(samples(8, seed).try_into().expect("8 bytes"));
            let t = transpose8(x);
            for row in 0..8 {
                for column in 0..8 {
                    assert_eq!(
                        x >> (8 * row + column) & 1,
                        t >> (8 * column + row) & 1,
                        "{x:#018x} row {row} column {column}"
                    );
                }
            }
        }
    }

    #[test]
    fn matches_the_definition_for_any_channels_and_cuts() {
        let data = samples(GROUP * 37 + 19, 7);
        let channel_sets: [&[u8]; 5] = [&[0], &[1], &[0, 1], &[2, 5, 7], &[0, 1, 2, 3, 4, 5, 6, 7]];
        for channels in channel_sets {
            let expected = naive(&data, channels);
            for cut in [1, 7, 63, 64, 65, 500, 4096] {
                let mut converter = Converter::new(channels.to_vec());
                let mut out = Vec::new();
                for piece in data.chunks(cut) {
                    converter.push(piece, &mut out);
                }
                assert_eq!(out, expected, "channels {channels:?}, cut {cut}");
                assert_eq!(converter.pending(), 19);
            }
        }
    }

    #[test]
    fn puts_d0_in_bit_0_and_the_first_sample_in_bit_0_of_its_word() {
        let mut group = [0u8; GROUP];
        group[0] = 0b0000_0001; // D0 high at sample 0
        group[63] = 0b1000_0010; // D1 and D7 high at sample 63
        let mut out = Vec::new();
        Converter::new(vec![0, 1, 7]).push(&group, &mut out);
        let word = |index: usize| {
            u64::from_le_bytes(out[index * 8..index * 8 + 8].try_into().expect("a word"))
        };
        assert_eq!(word(0), 1);
        assert_eq!(word(1), 1 << 63);
        assert_eq!(word(2), 1 << 63);
    }
}
