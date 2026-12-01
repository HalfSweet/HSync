//! Signal profiling, lossless transition extraction, glitch scanning and cross-channel timing
//! queries over a [`LogicCapture`].
//!
//! Every function here returns structured measurements without natural-language text so that
//! both graphical tools and command-line or agent clients can build on the same primitives.

use std::ops::Range;

use hsync_core::{ChannelIndex, SampleIndex};
use serde::{Deserialize, Serialize};

use crate::capture::LogicCapture;
use crate::channel::ChannelData;

/// Default maximum number of edges inspected per channel when building pulse statistics.
pub const DEFAULT_PROFILE_EDGE_LIMIT: usize = 65_536;

/// Default maximum number of activity bursts reported per channel.
pub const DEFAULT_MAX_BURSTS: usize = 32;

/// High-level state of a logic channel over an inspected range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChannelActivity {
    /// The inspected range holds no samples.
    Empty,
    /// Every sample in the range is low (`0`).
    ConstantLow,
    /// Every sample in the range is high (`1`).
    ConstantHigh,
    /// The channel transitions at least once in the range.
    Active,
}

/// Summary statistics for a set of pulse widths or periods, measured in samples.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PulseDistribution {
    /// Number of intervals included in the distribution.
    pub count: u64,
    pub min: SampleIndex,
    pub p5: SampleIndex,
    pub median: SampleIndex,
    pub p95: SampleIndex,
    pub max: SampleIndex,
    pub mean: f64,
    /// Whether the channel had more edges than the profiling limit allowed.
    pub sampled: bool,
}

/// A contiguous stretch of transitions separated from neighbouring bursts by an idle gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BurstInterval {
    /// Sample of the first edge in the burst.
    pub start: SampleIndex,
    /// Sample of the last edge in the burst.
    pub end: SampleIndex,
    /// Number of edges inside the burst.
    pub edges: u64,
}

/// Profiling summary of one logic channel over a sample range.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelProfile {
    pub channel: ChannelIndex,
    pub activity: ChannelActivity,
    pub initial_level: Option<bool>,
    pub final_level: Option<bool>,
    pub rising: u64,
    pub falling: u64,
    pub first_edge: Option<SampleIndex>,
    pub last_edge: Option<SampleIndex>,
    /// Fraction of samples in the inspected range that are high (`0.0..=1.0`).
    pub duty_cycle_high: Option<f64>,
    pub high_pulses: Option<PulseDistribution>,
    pub low_pulses: Option<PulseDistribution>,
    pub periods: Option<PulseDistribution>,
    /// Estimated clock or repeat frequency in Hz from the median rising-to-rising period.
    pub estimated_frequency_hz: Option<f64>,
    /// Estimated bit rate in Hz from the short-pulse width (p5 of all complete pulses).
    pub estimated_min_bit_hz: Option<f64>,
    /// Idle gap threshold in samples used to split activity bursts.
    pub burst_gap_samples: Option<SampleIndex>,
    pub bursts: Vec<BurstInterval>,
    /// Whether more bursts existed beyond the configured burst or edge limit.
    pub bursts_truncated: bool,
}

/// Profiling summary of one analog channel over a sample range.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalogProfile {
    pub channel: ChannelIndex,
    pub sample_count: u64,
    pub min_volts: f32,
    pub max_volts: f32,
    pub mean_volts: f64,
}

/// One row of a lossless multi-channel transition listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransitionRow {
    pub sample: SampleIndex,
    /// Samples elapsed since the previous row; `None` for the initial state row at `from`.
    pub delta: Option<SampleIndex>,
    /// Levels of the requested channels at `sample`, in the caller's channel order.
    pub levels: Vec<bool>,
    /// Channels among the requested set that changed at `sample` (empty for the initial row).
    pub changed: Vec<ChannelIndex>,
}

/// A narrow pulse whose width does not exceed a configured glitch threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlitchHit {
    pub start: SampleIndex,
    pub end: SampleIndex,
    pub width: SampleIndex,
    pub high: bool,
}

/// Direction of an edge matched by cross-channel timing measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EdgeKind {
    Rise,
    Fall,
    Both,
}

/// One measured delay from a reference edge on channel A to the next matching edge on channel B.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EdgeDeltaHit {
    pub from_sample: SampleIndex,
    pub to_sample: SampleIndex,
    pub delta: SampleIndex,
}

/// Summary statistics and sample hits for cross-channel edge-to-edge timing measurements.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EdgeDeltaSummary {
    pub count: u64,
    pub min: Option<SampleIndex>,
    pub p5: Option<SampleIndex>,
    pub median: Option<SampleIndex>,
    pub p95: Option<SampleIndex>,
    pub max: Option<SampleIndex>,
    pub mean: Option<f64>,
    pub hits: Vec<EdgeDeltaHit>,
    pub truncated: bool,
}

/// Options controlling channel profiling cost and burst grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileOptions {
    /// Maximum edges sampled for pulse distributions and burst splitting.
    pub max_edges: usize,
    /// Explicit idle gap in samples to split bursts; `None` picks an adaptive gap.
    pub burst_gap: Option<SampleIndex>,
    /// Maximum number of burst intervals returned.
    pub max_bursts: usize,
}

impl Default for ProfileOptions {
    fn default() -> Self {
        Self {
            max_edges: DEFAULT_PROFILE_EDGE_LIMIT,
            burst_gap: None,
            max_bursts: DEFAULT_MAX_BURSTS,
        }
    }
}

fn summarize_distribution(
    mut values: Vec<SampleIndex>,
    sampled: bool,
) -> Option<PulseDistribution> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let count = values.len() as u64;
    let sum: u128 = values.iter().map(|&v| u128::from(v)).sum();
    let mean = sum as f64 / count as f64;
    let at = |num: usize, den: usize| -> SampleIndex {
        let index = ((values.len() - 1) * num) / den;
        values[index]
    };
    Some(PulseDistribution {
        count,
        min: values[0],
        p5: at(5, 100),
        median: at(50, 100),
        p95: at(95, 100),
        max: *values.last().expect("non-empty"),
        mean,
        sampled,
    })
}

fn count_ones_range(data: &ChannelData, from: SampleIndex, to: SampleIndex) -> u64 {
    let to = to.min(data.len());
    if from >= to {
        return 0;
    }
    let first_word = (from / 64) as usize;
    let last_word = ((to - 1) / 64) as usize;
    let start_mask = !0u64 << (from % 64);
    let end_bits = to % 64;
    let end_mask = if end_bits == 0 {
        !0u64
    } else {
        (1u64 << end_bits) - 1
    };
    if first_word == last_word {
        return u64::from((data.word(first_word) & start_mask & end_mask).count_ones());
    }
    let mut ones = u64::from((data.word(first_word) & start_mask).count_ones());
    for word in (first_word + 1)..last_word {
        ones += u64::from(data.word(word).count_ones());
    }
    ones += u64::from((data.word(last_word) & end_mask).count_ones());
    ones
}

fn matches_edge(kind: EdgeKind, rising: bool) -> bool {
    match kind {
        EdgeKind::Rise => rising,
        EdgeKind::Fall => !rising,
        EdgeKind::Both => true,
    }
}

fn next_matching_edge(
    data: &ChannelData,
    from: SampleIndex,
    to: SampleIndex,
    kind: EdgeKind,
) -> Option<SampleIndex> {
    let to = to.min(data.len());
    if from >= to {
        return None;
    }
    let mut cursor = from;
    while let Some(edge) = data.next_change(cursor) {
        if edge >= to {
            return None;
        }
        let rising = data.sample(edge);
        if matches_edge(kind, rising) {
            return Some(edge);
        }
        cursor = edge;
    }
    None
}

impl ChannelData {
    /// Profiles this channel over `range`, clamped to its length.
    pub fn profile(
        &self,
        channel: ChannelIndex,
        samplerate: u64,
        range: Range<SampleIndex>,
        options: ProfileOptions,
    ) -> ChannelProfile {
        let to = range.end.min(self.len());
        let from = range.start.min(to);
        if from >= to {
            return ChannelProfile {
                channel,
                activity: ChannelActivity::Empty,
                initial_level: None,
                final_level: None,
                rising: 0,
                falling: 0,
                first_edge: None,
                last_edge: None,
                duty_cycle_high: None,
                high_pulses: None,
                low_pulses: None,
                periods: None,
                estimated_frequency_hz: None,
                estimated_min_bit_hz: None,
                burst_gap_samples: None,
                bursts: Vec::new(),
                bursts_truncated: false,
            };
        }

        let initial = self.sample(from);
        let final_level = self.sample(to - 1);
        let counts = self.count_edges(from, to);
        let total_edges = counts.rising + counts.falling;
        let ones = count_ones_range(self, from, to);
        let duty_cycle_high = Some(ones as f64 / (to - from) as f64);

        if total_edges == 0 {
            return ChannelProfile {
                channel,
                activity: if initial {
                    ChannelActivity::ConstantHigh
                } else {
                    ChannelActivity::ConstantLow
                },
                initial_level: Some(initial),
                final_level: Some(final_level),
                rising: 0,
                falling: 0,
                first_edge: None,
                last_edge: None,
                duty_cycle_high,
                high_pulses: None,
                low_pulses: None,
                periods: None,
                estimated_frequency_hz: None,
                estimated_min_bit_hz: None,
                burst_gap_samples: None,
                bursts: Vec::new(),
                bursts_truncated: false,
            };
        }

        let first_edge = self.next_change(from).filter(|&edge| edge < to);
        let last_edge = self
            .prev_change(to - 1)
            .map(|at| at + 1)
            .filter(|&edge| edge > from && edge < to);

        let cap = options.max_edges.max(2);
        let mut edges: Vec<(SampleIndex, bool)> = Vec::with_capacity(cap.min(total_edges as usize));
        let mut cursor = from;
        let mut sampled = false;
        while let Some(edge) = self.next_change(cursor) {
            if edge >= to {
                break;
            }
            if edges.len() >= cap {
                sampled = true;
                break;
            }
            edges.push((edge, self.sample(edge)));
            cursor = edge;
        }

        let mut high_widths = Vec::new();
        let mut low_widths = Vec::new();
        let mut all_widths = Vec::new();
        let mut periods = Vec::new();
        let mut prev_rise: Option<SampleIndex> = None;

        for (index, &(edge, level)) in edges.iter().enumerate() {
            if level {
                if let Some(prev) = prev_rise {
                    periods.push(edge - prev);
                }
                prev_rise = Some(edge);
            }
            if index + 1 < edges.len() {
                let width = edges[index + 1].0 - edge;
                all_widths.push(width);
                if level {
                    high_widths.push(width);
                } else {
                    low_widths.push(width);
                }
            }
        }

        let high_pulses = summarize_distribution(high_widths, sampled);
        let low_pulses = summarize_distribution(low_widths, sampled);
        let period_dist = summarize_distribution(periods, sampled);
        let all_dist = summarize_distribution(all_widths, sampled);

        let estimated_frequency_hz = (samplerate > 0)
            .then_some(period_dist.as_ref())
            .flatten()
            .filter(|dist| dist.median > 0)
            .map(|dist| samplerate as f64 / dist.median as f64);

        let estimated_min_bit_hz = (samplerate > 0)
            .then_some(all_dist.as_ref())
            .flatten()
            .filter(|dist| dist.p5 > 0)
            .map(|dist| samplerate as f64 / dist.p5 as f64);

        let burst_gap = options.burst_gap.or_else(|| {
            let base = period_dist
                .as_ref()
                .map(|dist| dist.median)
                .or_else(|| all_dist.as_ref().map(|dist| dist.median))
                .unwrap_or(1);
            Some(base.saturating_mul(16).max(16))
        });

        let mut bursts = Vec::new();
        let mut bursts_truncated = sampled;
        if let (Some(gap), Some(&(first, _))) = (burst_gap, edges.first()) {
            let mut current = BurstInterval {
                start: first,
                end: first,
                edges: 1,
            };
            for &(edge, _) in edges.iter().skip(1) {
                if edge.saturating_sub(current.end) > gap {
                    if bursts.len() + 1 >= options.max_bursts.max(1) {
                        bursts.push(current);
                        bursts_truncated = true;
                        current.edges = 0;
                        break;
                    }
                    bursts.push(current);
                    current = BurstInterval {
                        start: edge,
                        end: edge,
                        edges: 1,
                    };
                } else {
                    current.end = edge;
                    current.edges += 1;
                }
            }
            if current.edges > 0 {
                bursts.push(current);
            }
        }

        ChannelProfile {
            channel,
            activity: ChannelActivity::Active,
            initial_level: Some(initial),
            final_level: Some(final_level),
            rising: counts.rising,
            falling: counts.falling,
            first_edge,
            last_edge,
            duty_cycle_high,
            high_pulses,
            low_pulses,
            periods: period_dist,
            estimated_frequency_hz,
            estimated_min_bit_hz,
            burst_gap_samples: burst_gap,
            bursts,
            bursts_truncated,
        }
    }

    /// Finds complete pulses inside `range` whose width is at most `max_width` samples.
    /// Returns the matching hits (at most `limit`) and whether more exist.
    pub fn find_glitches(
        &self,
        range: Range<SampleIndex>,
        max_width: SampleIndex,
        limit: usize,
    ) -> (Vec<GlitchHit>, bool) {
        let to = range.end.min(self.len());
        let from = range.start.min(to);
        if from >= to || max_width == 0 || limit == 0 {
            return (Vec::new(), false);
        }
        let Some(mut start) = self.next_change(from).filter(|&edge| edge < to) else {
            return (Vec::new(), false);
        };
        let mut hits = Vec::new();
        while let Some(end) = self.next_change(start) {
            if end >= to {
                break;
            }
            let width = end - start;
            if width <= max_width {
                if hits.len() >= limit {
                    return (hits, true);
                }
                hits.push(GlitchHit {
                    start,
                    end,
                    width,
                    high: self.sample(start),
                });
            }
            start = end;
        }
        (hits, false)
    }
}

impl LogicCapture {
    /// Profiles logic channel `channel` over `range`.
    pub fn profile_channel(
        &self,
        channel: ChannelIndex,
        range: Range<SampleIndex>,
        options: ProfileOptions,
    ) -> Option<ChannelProfile> {
        let data = self.channel(channel)?;
        Some(data.profile(channel, self.samplerate(), range, options))
    }

    /// Profiles analog channel `channel` over `range`.
    pub fn profile_analog(
        &self,
        channel: ChannelIndex,
        range: Range<SampleIndex>,
    ) -> Option<AnalogProfile> {
        let data = self.analog_channel(channel)?;
        let to = range.end.min(data.len());
        let from = range.start.min(to);
        if from >= to {
            return Some(AnalogProfile {
                channel,
                sample_count: 0,
                min_volts: 0.0,
                max_volts: 0.0,
                mean_volts: 0.0,
            });
        }
        let (min_volts, max_volts) = data.volt_extent(from, to)?;
        let count = to - from;
        // Sample at most 65_536 evenly spaced points for the mean so multi-million-sample captures
        // stay instantaneous while min/max remain exact via AnalogData's block summaries.
        let step = (count / 65_536).max(1);
        let mut sum = 0.0f64;
        let mut taken = 0u64;
        let mut at = from;
        while at < to {
            sum += f64::from(data.volts(at));
            taken += 1;
            at += step;
        }
        Some(AnalogProfile {
            channel,
            sample_count: count,
            min_volts,
            max_volts,
            mean_volts: if taken > 0 { sum / taken as f64 } else { 0.0 },
        })
    }

    /// Extracts lossless multi-channel transitions over `range` for `channels`, starting with the
    /// initial state at `range.start` and then every sample where any listed channel changes.
    ///
    /// Returns at most `limit` rows and whether more transitions occur before `range.end`.
    pub fn transitions(
        &self,
        channels: &[ChannelIndex],
        range: Range<SampleIndex>,
        limit: usize,
    ) -> Option<(Vec<TransitionRow>, bool)> {
        let to = range.end.min(self.len());
        let from = range.start.min(to);
        let data: Vec<(ChannelIndex, &ChannelData)> = channels
            .iter()
            .map(|&ch| Some((ch, self.channel(ch)?)))
            .collect::<Option<Vec<_>>>()?;
        if from >= to || data.is_empty() || limit == 0 {
            return Some((Vec::new(), false));
        }

        let mut levels: Vec<bool> = data.iter().map(|(_, ch)| ch.sample(from)).collect();
        let mut next: Vec<Option<SampleIndex>> = data
            .iter()
            .map(|(_, ch)| ch.next_change(from).filter(|&at| at < to))
            .collect();

        let mut rows = Vec::with_capacity(limit.min(256));
        rows.push(TransitionRow {
            sample: from,
            delta: None,
            levels: levels.clone(),
            changed: Vec::new(),
        });

        let mut prev_sample = from;
        while let Some(at) = next.iter().flatten().copied().min() {
            if rows.len() >= limit {
                return Some((rows, true));
            }
            let mut changed = Vec::new();
            for i in 0..data.len() {
                if next[i] == Some(at) {
                    levels[i] = !levels[i];
                    changed.push(data[i].0);
                    next[i] = data[i].1.next_change(at).filter(|&t| t < to);
                }
            }
            rows.push(TransitionRow {
                sample: at,
                delta: Some(at - prev_sample),
                levels: levels.clone(),
                changed,
            });
            prev_sample = at;
        }

        Some((rows, false))
    }

    /// Visits, in order, the delay from each `from_edge` on `from_edge.0` inside `range` to the
    /// first subsequent `to_edge` on `to_edge.0` (at or after the reference edge, within `range`
    /// and optional `max_delta`), until `visit` returns `false`. Every pair is visited, however
    /// many there are; `None` when either channel is missing.
    pub fn for_each_edge_delta(
        &self,
        from_edge: (ChannelIndex, EdgeKind),
        to_edge: (ChannelIndex, EdgeKind),
        range: Range<SampleIndex>,
        max_delta: Option<SampleIndex>,
        mut visit: impl FnMut(EdgeDeltaHit) -> bool,
    ) -> Option<()> {
        let (ch_a, edge_a) = from_edge;
        let (ch_b, edge_b) = to_edge;
        let data_a = self.channel(ch_a)?;
        let data_b = self.channel(ch_b)?;
        let to = range.end.min(self.len());
        let from = range.start.min(to);
        let mut cursor = from;
        while let Some(sample_a) = next_matching_edge(data_a, cursor, to, edge_a) {
            cursor = sample_a;
            let search_end = max_delta
                .map(|max| sample_a.saturating_add(max).saturating_add(1).min(to))
                .unwrap_or(to);
            // Check whether `ch_b` also has a matching edge at `sample_a` itself (0-sample delta).
            let same_sample = sample_a > 0 && {
                let now = data_b.sample(sample_a);
                let prev = data_b.sample(sample_a - 1);
                now != prev && matches_edge(edge_b, now)
            };
            let target = if same_sample && ch_a != ch_b {
                Some(sample_a)
            } else {
                next_matching_edge(data_b, sample_a, search_end, edge_b)
            };
            if let Some(sample_b) = target
                && !visit(EdgeDeltaHit {
                    from_sample: sample_a,
                    to_sample: sample_b,
                    delta: sample_b - sample_a,
                })
            {
                break;
            }
        }
        Some(())
    }

    /// Measures delays from each `from_edge` on `from_edge.0` inside `range` to the first
    /// subsequent `to_edge` on `to_edge.0` (at or after the reference edge, within `range` and
    /// optional `max_delta`). At most [`DEFAULT_PROFILE_EDGE_LIMIT`] pairs are measured; use
    /// [`Self::for_each_edge_delta`] to look at every one.
    pub fn measure_edge_deltas(
        &self,
        from_edge: (ChannelIndex, EdgeKind),
        to_edge: (ChannelIndex, EdgeKind),
        range: Range<SampleIndex>,
        max_delta: Option<SampleIndex>,
        limit: usize,
    ) -> Option<EdgeDeltaSummary> {
        let mut deltas = Vec::new();
        let mut hits = Vec::new();
        let mut truncated = false;
        let cap = DEFAULT_PROFILE_EDGE_LIMIT;
        self.for_each_edge_delta(from_edge, to_edge, range, max_delta, |hit| {
            if deltas.len() >= cap {
                truncated = true;
                return false;
            }
            deltas.push(hit.delta);
            if hits.len() < limit {
                hits.push(hit);
            } else {
                truncated = true;
            }
            true
        })?;

        let dist = summarize_distribution(deltas, truncated);
        Some(EdgeDeltaSummary {
            count: dist.as_ref().map_or(0, |d| d.count),
            min: dist.as_ref().map(|d| d.min),
            p5: dist.as_ref().map(|d| d.p5),
            median: dist.as_ref().map(|d| d.median),
            p95: dist.as_ref().map(|d| d.p95),
            max: dist.as_ref().map(|d| d.max),
            mean: dist.as_ref().map(|d| d.mean),
            hits,
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture_from_bits(samplerate: u64, signals: &[&str]) -> LogicCapture {
        let mut capture = LogicCapture::new(samplerate, 0..signals.len() as ChannelIndex);
        for (index, bits) in signals.iter().enumerate() {
            let bools: Vec<bool> = bits.bytes().map(|b| b == b'1').collect();
            let words: Vec<u64> = bools
                .chunks(64)
                .map(|chunk| {
                    chunk
                        .iter()
                        .enumerate()
                        .fold(0u64, |word, (bit, &high)| word | (u64::from(high) << bit))
                })
                .collect();
            let ch = capture
                .channel_mut(index as ChannelIndex)
                .expect("channel exists");
            ch.append_words(&words);
            ch.truncate(bools.len() as SampleIndex);
        }
        capture
    }

    #[test]
    fn profiles_constant_and_clock_channels() {
        // Channel 0: constant low, Channel 1: constant high, Channel 2: 50% square wave period 10
        let clock = "0000011111".repeat(10);
        let zeros = "0".repeat(100);
        let ones = "1".repeat(100);
        let capture = capture_from_bits(1_000_000, &[&zeros, &ones, &clock]);

        let p0 = capture
            .profile_channel(0, 0..100, ProfileOptions::default())
            .expect("ch0");
        assert_eq!(p0.activity, ChannelActivity::ConstantLow);
        assert_eq!(p0.duty_cycle_high, Some(0.0));
        assert_eq!(p0.rising, 0);

        let p1 = capture
            .profile_channel(1, 0..100, ProfileOptions::default())
            .expect("ch1");
        assert_eq!(p1.activity, ChannelActivity::ConstantHigh);
        assert_eq!(p1.duty_cycle_high, Some(1.0));

        let p2 = capture
            .profile_channel(2, 0..100, ProfileOptions::default())
            .expect("ch2");
        assert_eq!(p2.activity, ChannelActivity::Active);
        assert_eq!(p2.rising, 10);
        assert_eq!(p2.falling, 9);
        assert_eq!(p2.first_edge, Some(5));
        assert_eq!(p2.last_edge, Some(95));
        assert_eq!(p2.duty_cycle_high, Some(0.5));
        assert_eq!(p2.high_pulses.as_ref().expect("high").median, 5);
        assert_eq!(p2.low_pulses.as_ref().expect("low").median, 5);
        assert_eq!(p2.periods.as_ref().expect("periods").median, 10);
        assert_eq!(p2.estimated_frequency_hz, Some(100_000.0));
        assert_eq!(p2.bursts.len(), 1);
    }

    #[test]
    fn splits_activity_bursts_across_idle_gaps() {
        // Two short bursts separated by 60 idle samples
        let mut bits = String::new();
        bits.push_str("0000");
        bits.push_str("101010");
        bits.push_str(&"0".repeat(60));
        bits.push_str("101010");
        bits.push_str("0000");
        let capture = capture_from_bits(1_000_000, &[&bits]);
        let profile = capture
            .profile_channel(
                0,
                0..capture.len(),
                ProfileOptions {
                    burst_gap: Some(10),
                    ..ProfileOptions::default()
                },
            )
            .expect("profile");
        assert_eq!(profile.bursts.len(), 2);
        assert_eq!(profile.bursts[0].start, 4);
        assert_eq!(profile.bursts[0].end, 9);
        assert_eq!(profile.bursts[1].start, 70);
        assert_eq!(profile.bursts[1].end, 75);
    }

    #[test]
    fn extracts_transitions_glitches_and_cross_channel_deltas() {
        // Ch0: CS falls at 2, rises at 15; Ch1: CLK rises at 5, 9, glitch pulse of width 1 at 12..13
        let ch0 = "110000000000000111";
        let ch1 = "000001100110100000";
        let capture = capture_from_bits(1_000_000, &[ch0, ch1]);

        let (rows, truncated) = capture
            .transitions(&[0, 1], 0..capture.len(), 20)
            .expect("transitions");
        assert!(!truncated);
        assert_eq!(rows[0].sample, 0);
        assert_eq!(rows[0].delta, None);
        assert_eq!(rows[0].levels, vec![true, false]);
        assert_eq!(rows[1].sample, 2);
        assert_eq!(rows[1].delta, Some(2));
        assert_eq!(rows[1].changed, vec![0]);

        let (glitches, more) =
            capture
                .channel(1)
                .expect("ch1")
                .find_glitches(0..capture.len(), 1, 10);
        assert!(!more);
        assert_eq!(
            glitches,
            vec![
                GlitchHit {
                    start: 11,
                    end: 12,
                    width: 1,
                    high: false
                },
                GlitchHit {
                    start: 12,
                    end: 13,
                    width: 1,
                    high: true
                },
            ]
        );

        let deltas = capture
            .measure_edge_deltas(
                (0, EdgeKind::Fall),
                (1, EdgeKind::Rise),
                0..capture.len(),
                None,
                10,
            )
            .expect("deltas");
        assert_eq!(deltas.count, 1);
        assert_eq!(deltas.min, Some(3));
        assert_eq!(
            deltas.hits,
            vec![EdgeDeltaHit {
                from_sample: 2,
                to_sample: 5,
                delta: 3
            }]
        );
    }

    #[test]
    fn for_each_edge_delta_visits_every_pair_past_the_profile_cap() {
        // 2,188 words of one-sample high pulses (bits 1010…, 70,016 pulses), then one
        // 12-sample pulse.
        let mut words = vec![0x5555_5555_5555_5555u64; 2_188];
        words.push(0x0000_0000_0000_FFF0);
        let mut capture = LogicCapture::new(1_000_000, [0]);
        capture
            .channel_mut(0)
            .expect("channel")
            .append_words(&words);
        let len = capture.len();
        let rise = (0, EdgeKind::Rise);
        let fall = (0, EdgeKind::Fall);

        let mut count = 0u64;
        let mut widest = 0u64;
        capture
            .for_each_edge_delta(rise, fall, 0..len, None, |hit| {
                count += 1;
                widest = widest.max(hit.delta);
                true
            })
            .expect("channel exists");
        // The first pulse starts at sample 0, which is no edge; the wide one makes up for it.
        assert_eq!(count, 2_188 * 32);
        assert_eq!(widest, 12);

        // The capped summary stops short of the wide pulse.
        let capped = capture
            .measure_edge_deltas(rise, fall, 0..len, None, 5)
            .expect("channel exists");
        assert_eq!(capped.count, DEFAULT_PROFILE_EDGE_LIMIT as u64);
        assert!(capped.truncated);
        assert_eq!(capped.max, Some(1));

        // The visitor stops when asked, and a missing channel is `None`.
        let mut visited = 0;
        capture.for_each_edge_delta(rise, fall, 0..len, None, |_| {
            visited += 1;
            visited < 3
        });
        assert_eq!(visited, 3);
        assert!(
            capture
                .for_each_edge_delta((9, EdgeKind::Rise), fall, 0..len, None, |_| true)
                .is_none()
        );
    }
}
