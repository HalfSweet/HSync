//! Live software protocol-event early stop ("protocol trigger") powered by `uiharu`'s
//! streaming decode engine during active captures.

use std::sync::Arc;
use std::time::{Duration, Instant};

use hsync_core::SampleIndex;
use hsync_session::{DecodeSet, EventFilter, LiveStatus};
use hsync_uiharu::Needle;
use serde::Serialize;

use crate::commands::decode::{TimedEventRow, parse_where_expr, timed_row};
use crate::error::CliError;

/// Declarative condition that stops a live capture once decoded traffic matches.
#[derive(Debug, Default, Clone)]
pub struct ProtocolStopSpec {
    /// Stop as soon as any decoded stream emits an `EventRole::Error` event.
    pub on_error: bool,
    /// Stop when a decoded event matches this Needle query (e.g. `address 0x62` or `0x4F 0x32`).
    pub query: Option<String>,
    /// Optional structured payload field predicates (`address=0x62`, `reason~=nack`).
    pub where_exprs: Vec<String>,
    /// Stop once a matching stream reaches at least this many decoded events.
    pub after_events: Option<u64>,
    /// Restrict matching to this exposed stream name.
    pub stream: Option<String>,
    /// Keep recording for this duration after the matching event before stopping.
    pub post_trigger: Duration,
}

impl ProtocolStopSpec {
    /// Whether any software protocol-stop predicate is active.
    pub fn is_active(&self) -> bool {
        self.on_error
            || self.query.is_some()
            || !self.where_exprs.is_empty()
            || self.after_events.is_some()
    }
}

/// Information reported when a live software protocol-event trigger fires.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolStopHit {
    pub reason: String,
    pub stream: String,
    pub event_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_event: Option<TimedEventRow>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub evicted_from_buffer: bool,
}

/// Compiled matcher evaluated incrementally against a live [`DecodeSet`].
#[derive(Debug)]
pub struct ProtocolStopMatcher {
    on_error: bool,
    event_filter: Option<EventFilter>,
    after_events: Option<u64>,
    stream: Option<String>,
    post_trigger: Duration,
}

impl ProtocolStopMatcher {
    /// Compiles `spec`, validating Needle queries and `--where` field predicates upfront.
    pub fn compile(spec: ProtocolStopSpec) -> Result<Option<Self>, CliError> {
        if !spec.is_active() {
            return Ok(None);
        }
        let needle = match spec.query {
            Some(ref q) => Some(Needle::parse(q).ok_or_else(|| {
                CliError::usage("protocol stop query (--stop-on-event) cannot be blank")
            })?),
            None => None,
        };
        let mut fields = Vec::new();
        for expr in &spec.where_exprs {
            fields.push(parse_where_expr(expr)?);
        }
        let event_filter = (needle.is_some() || !fields.is_empty()).then_some(EventFilter {
            needle,
            fields,
            ..EventFilter::default()
        });
        Ok(Some(Self {
            on_error: spec.on_error,
            event_filter,
            after_events: spec.after_events,
            stream: spec.stream,
            post_trigger: spec.post_trigger,
        }))
    }

    /// Trailing recording window after the protocol condition matches.
    pub fn post_trigger(&self) -> Duration {
        self.post_trigger
    }

    /// Evaluates the live [`DecodeSet`] and returns the first matching hit, if any.
    pub fn check(
        &self,
        decoding: &DecodeSet,
        samplerate: u64,
        trigger_sample: Option<SampleIndex>,
    ) -> Option<ProtocolStopHit> {
        for dec in decoding.statuses() {
            for st in dec.streams {
                if let Some(want) = &self.stream
                    && !want.eq_ignore_ascii_case(&st.name)
                {
                    continue;
                }
                if self.on_error
                    && let Some(sum) = decoding.summary(dec.index, st.index, 1)
                    && sum.error_count > 0
                {
                    return Some(ProtocolStopHit {
                        reason: "error".into(),
                        stream: st.name,
                        event_count: sum.total,
                        matched_event: sum
                            .sample_errors
                            .into_iter()
                            .next()
                            .map(|row| timed_row(row, samplerate, trigger_sample)),
                        evicted_from_buffer: false,
                    });
                }
                if let Some(filter) = &self.event_filter
                    && let Some(page) = decoding.filter(dec.index, st.index, filter, 0, 1)
                    && let Some(row) = page.rows.into_iter().next()
                {
                    return Some(ProtocolStopHit {
                        reason: "event".into(),
                        stream: st.name,
                        event_count: page.events,
                        matched_event: Some(timed_row(row, samplerate, trigger_sample)),
                        evicted_from_buffer: false,
                    });
                }
                if let Some(target) = self.after_events
                    && st.progress.events >= target
                {
                    return Some(ProtocolStopHit {
                        reason: "eventCount".into(),
                        stream: st.name,
                        event_count: st.progress.events,
                        matched_event: None,
                        evicted_from_buffer: false,
                    });
                }
            }
        }
        None
    }
}

/// A protocol stop following a live capture: polled through the capture loop's watch hook, it
/// remembers the first hit and asks for the capture to stop once the post-trigger window after
/// it has passed.
#[derive(Debug)]
pub struct ProtocolWatch {
    matcher: ProtocolStopMatcher,
    decoding: Arc<DecodeSet>,
    samplerate: u64,
    hit: Option<ProtocolStopHit>,
    hit_at: Option<Instant>,
}

impl ProtocolWatch {
    /// Watches `decoding`, the live decoders of a capture taken at `samplerate`.
    pub fn new(matcher: ProtocolStopMatcher, decoding: Arc<DecodeSet>, samplerate: u64) -> Self {
        Self {
            matcher,
            decoding,
            samplerate,
            hit: None,
            hit_at: None,
        }
    }

    /// Looks for a hit; true once the post-trigger window after the hit has passed.
    pub fn poll(&mut self, status: &LiveStatus) -> bool {
        if self.hit.is_none()
            && let Some(hit) =
                self.matcher
                    .check(&self.decoding, self.samplerate, status.trigger_sample)
        {
            self.hit = Some(hit);
            self.hit_at = Some(Instant::now());
        }
        self.hit_at
            .is_some_and(|at| at.elapsed() >= self.matcher.post_trigger())
    }

    /// After the capture has ended and its decoders have finished: checks once more against
    /// the final capture (at `samplerate`, triggered at `trigger_sample`) and returns the hit,
    /// if any.
    pub fn finish(
        self,
        samplerate: u64,
        trigger_sample: Option<SampleIndex>,
    ) -> Option<ProtocolStopHit> {
        let rechecked = self
            .matcher
            .check(&self.decoding, samplerate, trigger_sample);
        match (self.hit, rechecked) {
            (_, Some(fresh)) => Some(fresh),
            (Some(mut prior), None) => {
                prior.evicted_from_buffer = true;
                Some(prior)
            }
            (None, None) => None,
        }
    }
}
