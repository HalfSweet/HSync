//! Live software protocol-event early stop ("protocol trigger") powered by `uiharu`'s
//! streaming decode engine during active captures.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hsync_core::SampleIndex;
use hsync_session::{
    DecodeSet, DecodeState, DecoderStatus, EventFilter, EventRole, EventRow, LiveStatus,
    SettledWindow,
};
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
    /// Stop at a stream's Nth decoded event, or at its Nth event matching `query` and
    /// `where_exprs` when either is given.
    pub after_events: Option<u64>,
    /// Restrict matching to the exposed stream of this name, or to the streams of the decoder
    /// with this label.
    pub stream: Option<String>,
    /// Keep recording for this duration after the matching event before stopping (none when
    /// `None`).
    pub post_trigger: Option<Duration>,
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
    /// Events the stream had decoded by the look that matched (with `--stop-after-events` and
    /// no filter: the target), including any a looping capture has since dropped.
    pub event_count: u64,
    /// With `--stop-after-events` and an event filter: the matching events counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_event: Option<TimedEventRow>,
    /// The matched event's samples were dropped from the front of a looping capture after it
    /// matched, so the saved capture no longer holds it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub evicted_from_buffer: bool,
    /// Where the matched event is, to find it again once the capture has ended.
    #[serde(skip)]
    anchor: Option<HitAnchor>,
}

/// The matched event of a [`ProtocolStopHit`] in the stores' ticks, which a looping capture's
/// dropped samples do not move.
#[derive(Debug, Clone)]
struct HitAnchor {
    decoder: u32,
    stream: u32,
    row: EventRow,
}

/// How far the matcher has read one stream, and what it counted on the way.
#[derive(Debug, Default, Clone, Copy)]
struct StreamCursor {
    /// The store tick the next look starts from (see [`DecodeSet::settled_since`]).
    from: u64,
    /// Events the stream has decoded so far, those a looping capture dropped included.
    events: u64,
    /// Of those, the events matching the event filter (counted only with `after_events`).
    matches: u64,
}

/// Compiled matcher evaluated incrementally against a live [`DecodeSet`]: each look reads
/// only the events that have settled since the previous one, so its cost does not grow with
/// the length of the capture, and counts survive a looping capture dropping its oldest events.
#[derive(Debug)]
pub struct ProtocolStopMatcher {
    on_error: bool,
    errors: EventFilter,
    event_filter: Option<EventFilter>,
    after_events: Option<u64>,
    stream: Option<String>,
    post_trigger: Duration,
    cursors: BTreeMap<(u32, u32), StreamCursor>,
}

impl ProtocolStopMatcher {
    /// Compiles `spec`, validating Needle queries and `--where` field predicates upfront.
    /// `--stop-stream` and `--post-trigger` only qualify a condition, so either one without a
    /// condition is a usage error, as is a count of 0.
    pub fn compile(spec: ProtocolStopSpec) -> Result<Option<Self>, CliError> {
        if spec.after_events == Some(0) {
            return Err(CliError::usage(
                "--stop-after-events (stopAfterEvents) must be at least 1",
            ));
        }
        if !spec.is_active() {
            if spec.stream.is_some() || spec.post_trigger.is_some() {
                return Err(CliError::usage(
                    "--stop-stream and --post-trigger (stopStream, postTrigger) need a protocol stop condition",
                )
                .with_hint(
                    "Add --stop-on-error, --stop-on-event, --stop-where or --stop-after-events (stopOnError, stopOnEvent, stopWhere, stopAfterEvents).",
                ));
            }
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
            errors: EventFilter {
                roles: vec![EventRole::Error],
                ..EventFilter::default()
            },
            event_filter,
            after_events: spec.after_events,
            stream: spec.stream,
            post_trigger: spec.post_trigger.unwrap_or(Duration::ZERO),
            cursors: BTreeMap::new(),
        }))
    }

    /// Trailing recording window after the protocol condition matches.
    pub fn post_trigger(&self) -> Duration {
        self.post_trigger
    }

    /// Whether the condition looks at stream `stream` of decoder `dec`.
    fn watches(&self, dec: &DecoderStatus, stream: &str) -> bool {
        self.stream.as_deref().is_none_or(|want| {
            want.eq_ignore_ascii_case(stream) || want.eq_ignore_ascii_case(&dec.label)
        })
    }

    /// Reads the events that have settled in `decoding` since the last look and returns the
    /// first hit among them, if any. Rows are timed at `samplerate` from `trigger_sample`.
    ///
    /// Fails when the condition can never be met: no decoder that could match is running (the
    /// decoder's own error, such as missing channels), or `--stop-stream` names no stream.
    pub fn check(
        &mut self,
        decoding: &DecodeSet,
        samplerate: u64,
        trigger_sample: Option<SampleIndex>,
    ) -> Result<Option<ProtocolStopHit>, CliError> {
        let statuses = decoding.statuses();
        let watched: Vec<&DecoderStatus> = statuses
            .iter()
            .filter(|dec| dec.streams.iter().any(|st| self.watches(dec, &st.name)))
            .collect();
        if watched.is_empty() {
            return Err(self.unmatchable(&statuses));
        }
        for dec in &watched {
            for st in &dec.streams {
                if !self.watches(dec, &st.name) {
                    continue;
                }
                let cursor = self.cursors.entry((dec.index, st.index)).or_default();
                let Some(window) = decoding.settled_since(dec.index, st.index, cursor.from) else {
                    continue;
                };
                let events_before = cursor.events;
                let events_now = events_before.saturating_add(window.events as u64);
                let matches_before = cursor.matches;
                cursor.from = window.starts.end;
                cursor.events = events_now;

                let nth = |filter: &EventFilter, skip: u64| {
                    let skip = u32::try_from(skip).unwrap_or(u32::MAX);
                    nth_match_in(decoding, dec.index, st.index, &window, filter, skip)
                };
                let mut match_count = None;
                let found = if self.on_error
                    && let (Some(row), _) = nth(&self.errors, 0)
                {
                    Some(("error", events_now, row))
                } else if let Some(filter) = &self.event_filter {
                    match self.after_events {
                        None => nth(filter, 0).0.map(|row| ("event", events_now, row)),
                        // The target-th match: pass over the ones still missing before it.
                        Some(target) => {
                            let need = target.saturating_sub(matches_before).max(1);
                            let (row, seen) = nth(filter, need - 1);
                            let matches_now = matches_before.saturating_add(u64::from(seen));
                            if let Some(cursor) = self.cursors.get_mut(&(dec.index, st.index)) {
                                cursor.matches = matches_now;
                            }
                            row.map(|row| {
                                match_count = Some(matches_now);
                                ("eventCount", events_now, row)
                            })
                        }
                    }
                } else if let Some(target) = self.after_events
                    && events_now >= target
                {
                    // The target-th event of the stream lies in this window.
                    let skip = target.saturating_sub(events_before).saturating_sub(1);
                    nth(&EventFilter::default(), skip)
                        .0
                        .map(|row| ("eventCount", target, row))
                } else {
                    None
                };
                if let Some((reason, event_count, row)) = found {
                    return Ok(Some(ProtocolStopHit {
                        reason: reason.into(),
                        stream: st.name.clone(),
                        event_count,
                        match_count,
                        matched_event: Some(timed_row(row.clone(), samplerate, trigger_sample)),
                        evicted_from_buffer: false,
                        anchor: Some(HitAnchor {
                            decoder: dec.index,
                            stream: st.index,
                            row: EventRow {
                                start: row.start.saturating_add(window.dropped),
                                end: row.end.saturating_add(window.dropped),
                                ..row
                            },
                        }),
                    }));
                }
            }
        }
        // What has settled has been read: a decoder that stopped will add nothing more.
        if let Some(failed) = watched.iter().find_map(|dec| {
            (dec.state == DecodeState::Failed)
                .then_some(dec.error.as_ref())
                .flatten()
        }) && watched.iter().all(|dec| dec.state == DecodeState::Failed)
        {
            return Err(CliError::from_ui_error(failed));
        }
        Ok(None)
    }

    /// Why no stream the condition watches exists: a decoder that could not start, a
    /// `--stop-stream` naming no stream, or no decoder at all.
    fn unmatchable(&self, statuses: &[DecoderStatus]) -> CliError {
        if let Some(error) = statuses.iter().find_map(|dec| dec.error.as_ref()) {
            return CliError::from_ui_error(error);
        }
        let names: Vec<String> = statuses
            .iter()
            .flat_map(|dec| dec.streams.iter().map(|st| st.name.clone()))
            .collect();
        match &self.stream {
            Some(want) => CliError::config(
                "cli.unknownStopStream",
                format!("no decoded stream or decoder is named '{want}'"),
                Some(if names.is_empty() {
                    "Attach a decoder with --decoder or --graph.".into()
                } else {
                    format!("Decoded streams: {}.", names.join(", "))
                }),
            ),
            None => CliError::config(
                "cli.stopRequiresDecoder",
                "the protocol stop condition has no decoded stream to watch",
                Some("Attach a decoder with --decoder or --graph.".into()),
            ),
        }
    }
}

/// The first row of stream `stream` of decoder `index` starting in `window` that matches
/// `filter` after passing over `skip` matches, and the number of matches seen: all of them
/// in the window when there is no such row.
fn nth_match_in(
    decoding: &DecodeSet,
    index: u32,
    stream: u32,
    window: &SettledWindow,
    filter: &EventFilter,
    skip: u32,
) -> (Option<EventRow>, u32) {
    let mut found = None;
    let seen = decoding
        .for_each_match_starting(index, stream, window.starts.clone(), filter, skip, |row| {
            found = Some(row);
            false
        })
        .unwrap_or(0);
    (found, seen)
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
    /// The condition can never be met (see [`ProtocolStopMatcher::check`]).
    failure: Option<CliError>,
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
            failure: None,
        }
    }

    /// Looks for a hit; true once the post-trigger window after the hit has passed, or at once
    /// when the condition can never be met.
    pub fn poll(&mut self, status: &LiveStatus) -> bool {
        if self.failure.is_some() {
            return true;
        }
        if self.hit.is_none() {
            match self
                .matcher
                .check(&self.decoding, self.samplerate, status.trigger_sample)
            {
                Ok(Some(hit)) => {
                    self.hit = Some(hit);
                    self.hit_at = Some(Instant::now());
                }
                Ok(None) => {}
                Err(error) => {
                    self.failure = Some(error);
                    return true;
                }
            }
        }
        self.hit_at
            .is_some_and(|at| at.elapsed() >= self.matcher.post_trigger())
    }

    /// After the capture has ended and its decoders have finished: reads the events that
    /// settled last when nothing has matched yet, and returns the hit, if any, placed in the
    /// final capture (at `samplerate`, triggered at `trigger_sample`). A hit whose event a
    /// looping capture has since dropped stays the hit, marked `evictedFromBuffer`. Fails when
    /// the condition could never be met.
    pub fn finish(
        mut self,
        samplerate: u64,
        trigger_sample: Option<SampleIndex>,
    ) -> Result<Option<ProtocolStopHit>, CliError> {
        if let Some(error) = self.failure.take() {
            return Err(error);
        }
        let mut hit = match self.hit.take() {
            Some(hit) => hit,
            None => match self
                .matcher
                .check(&self.decoding, samplerate, trigger_sample)?
            {
                Some(hit) => hit,
                None => return Ok(None),
            },
        };
        if let Some(anchor) = &hit.anchor {
            match relocate(&self.decoding, anchor) {
                Some(row) => {
                    hit.matched_event = Some(timed_row(row, samplerate, trigger_sample));
                }
                None => hit.evicted_from_buffer = true,
            }
        }
        Ok(Some(hit))
    }

    /// Judges the stop once its capture has ended, as `latest` reports, and its decoders have
    /// finished. The capture's own device error comes first: a failed or unplugged device is
    /// what to report, not the match it kept from happening. Then the hit, as [`Self::finish`]
    /// places it; a stop that never matched fails with `unmet` (a trigger timeout).
    pub fn judge(
        self,
        latest: &LiveStatus,
        samplerate: u64,
        trigger_sample: Option<SampleIndex>,
        unmet: impl FnOnce() -> CliError,
    ) -> Result<ProtocolStopHit, CliError> {
        if let Some(error) = &latest.error {
            return Err(CliError::from_ui_error(error));
        }
        self.finish(samplerate, trigger_sample)?.ok_or_else(unmet)
    }
}

/// The anchored event as a row of the capture as it is now, or `None` when the capture has
/// dropped the samples it started on.
fn relocate(decoding: &DecodeSet, anchor: &HitAnchor) -> Option<EventRow> {
    let dropped = decoding
        .settled_since(anchor.decoder, anchor.stream, u64::MAX)?
        .dropped;
    if anchor.row.start < dropped {
        return None;
    }
    let mut found = None;
    decoding.for_each_match_starting(
        anchor.decoder,
        anchor.stream,
        anchor.row.start..anchor.row.start.saturating_add(1),
        &EventFilter::default(),
        0,
        |row| {
            let same = row.end.saturating_add(dropped) == anchor.row.end
                && row.kind == anchor.row.kind
                && row.payload == anchor.row.payload;
            if same {
                found = Some(row);
            }
            !same
        },
    )?;
    found
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use hsync_core::UiError;
    use hsync_session::{EndKind, LivePhase, Workspace};

    use super::*;
    use crate::pipeline::parse_decoder_spec;

    /// The Demo protocol capture with its decoders run to the end: I²C (45 events), UART (47),
    /// SPI and CAN.
    fn protocol_capture() -> (Workspace, u64, Arc<DecodeSet>) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../src-tauri/resources/demo/protocol.dsl");
        let mut workspace = Workspace::new();
        let summary = workspace.open_demo(&path).expect("opens protocol.dsl");
        let decoding = workspace.decoding(summary.id).expect("decoders");
        decoding.wait();
        (workspace, summary.id, decoding)
    }

    fn matcher(spec: ProtocolStopSpec) -> ProtocolStopMatcher {
        ProtocolStopMatcher::compile(spec)
            .expect("valid spec")
            .expect("active spec")
    }

    fn ended(error: Option<UiError>) -> LiveStatus {
        LiveStatus {
            capture_id: 1,
            phase: LivePhase::Ended,
            samples: 0,
            limit: 0,
            trigger_sample: None,
            hardware_triggered: false,
            hardware_samples: None,
            overflow: false,
            dropped: 0,
            end: Some(if error.is_some() {
                EndKind::Detached
            } else {
                EndKind::Completed
            }),
            error,
        }
    }

    #[test]
    fn options_that_cannot_take_effect_are_usage_errors() {
        for spec in [
            ProtocolStopSpec {
                on_error: true,
                after_events: Some(0),
                ..ProtocolStopSpec::default()
            },
            ProtocolStopSpec {
                stream: Some("i2c".into()),
                ..ProtocolStopSpec::default()
            },
            ProtocolStopSpec {
                post_trigger: Some(Duration::from_millis(5)),
                ..ProtocolStopSpec::default()
            },
        ] {
            let err = ProtocolStopMatcher::compile(spec.clone()).expect_err("rejected");
            assert_eq!(err.code(), "cli.usage", "{spec:?}");
        }
        assert!(
            ProtocolStopMatcher::compile(ProtocolStopSpec::default())
                .expect("no condition")
                .is_none()
        );
    }

    #[test]
    fn after_events_stops_at_the_nth_event_and_counts_each_once() {
        let (_workspace, _, decoding) = protocol_capture();
        let mut fifth = matcher(ProtocolStopSpec {
            after_events: Some(5),
            stream: Some("uart".into()),
            ..ProtocolStopSpec::default()
        });
        let hit = fifth
            .check(&decoding, 1, None)
            .expect("checks")
            .expect("the fifth UART event");
        assert_eq!((hit.reason.as_str(), hit.event_count), ("eventCount", 5));
        assert_eq!(hit.matched_event.expect("row").index, 4);

        // Events already read are not counted again: 47 never reaches 48.
        let mut beyond = matcher(ProtocolStopSpec {
            after_events: Some(48),
            stream: Some("uart".into()),
            ..ProtocolStopSpec::default()
        });
        for _ in 0..3 {
            assert!(beyond.check(&decoding, 1, None).expect("checks").is_none());
        }
    }

    #[test]
    fn after_events_with_a_filter_stops_at_the_nth_match() {
        let (_workspace, _, decoding) = protocol_capture();
        let filter = EventFilter {
            fields: vec![parse_where_expr("address=0x62").expect("where")],
            ..EventFilter::default()
        };
        let third = decoding
            .filter(0, 0, &filter, 2, 1)
            .and_then(|page| page.rows.into_iter().next())
            .expect("a third match");

        let mut nth = matcher(ProtocolStopSpec {
            where_exprs: vec!["address=0x62".into()],
            after_events: Some(3),
            stream: Some("i2c".into()),
            ..ProtocolStopSpec::default()
        });
        let hit = nth
            .check(&decoding, 1, None)
            .expect("checks")
            .expect("the third match");
        assert_eq!(hit.reason, "eventCount");
        assert_eq!(hit.match_count, Some(3));
        assert_eq!(hit.matched_event.expect("row").index, third.index);
    }

    #[test]
    fn a_condition_that_can_never_match_fails_the_check() {
        let (mut workspace, id, decoding) = protocol_capture();
        let mut unknown = matcher(ProtocolStopSpec {
            on_error: true,
            stream: Some("nosuch".into()),
            ..ProtocolStopSpec::default()
        });
        let err = unknown.check(&decoding, 1, None).expect_err("unknown");
        assert_eq!(err.code(), "cli.unknownStopStream");

        // A decoder label selects its streams like a stream name.
        let mut by_label = matcher(ProtocolStopSpec {
            on_error: true,
            stream: Some("i²c".into()),
            ..ProtocolStopSpec::default()
        });
        assert!(
            by_label
                .check(&decoding, 1, None)
                .expect("checks")
                .is_none()
        );

        let entry =
            parse_decoder_spec("i2c(scl=40,sda=41)", &workspace.catalog(), &BTreeMap::new())
                .expect("decoder spec");
        workspace
            .set_decoders(
                id,
                serde_json::to_value(vec![entry]).expect("entries as JSON"),
            )
            .expect("sets decoders");
        let missing = workspace.decoding(id).expect("decoders");
        let mut on_error = matcher(ProtocolStopSpec {
            on_error: true,
            ..ProtocolStopSpec::default()
        });
        let err = on_error.check(&missing, 1, None).expect_err("cannot start");
        assert_eq!(err.code(), "error.decode.missingChannels");
    }

    #[test]
    fn judge_reports_the_device_error_before_an_unmet_stop() {
        let (_workspace, _, decoding) = protocol_capture();
        let never = || {
            ProtocolWatch::new(
                matcher(ProtocolStopSpec {
                    query: Some("zz never zz".into()),
                    ..ProtocolStopSpec::default()
                }),
                Arc::clone(&decoding),
                1,
            )
        };
        let unmet = || CliError::trigger_timeout(10, None);

        let detached = never()
            .judge(
                &ended(Some(UiError::new("error.device.detached"))),
                1,
                None,
                unmet,
            )
            .expect_err("device error");
        assert_eq!(detached.code(), "error.device.detached");

        let missed = never()
            .judge(&ended(None), 1, None, unmet)
            .expect_err("unmet stop");
        assert_eq!(missed.code(), "cli.triggerTimeout");
    }

    #[test]
    fn finish_keeps_the_hit_and_places_it_in_the_final_capture() {
        let (_workspace, _, decoding) = protocol_capture();
        let first = decoding
            .filter(
                0,
                0,
                &EventFilter {
                    needle: Needle::parse("address 0x62"),
                    ..EventFilter::default()
                },
                0,
                1,
            )
            .and_then(|page| page.rows.into_iter().next())
            .expect("a match");
        let mut watch = ProtocolWatch::new(
            matcher(ProtocolStopSpec {
                query: Some("address 0x62".into()),
                ..ProtocolStopSpec::default()
            }),
            Arc::clone(&decoding),
            1,
        );
        // No post-trigger window: the first look that finds the hit asks to stop.
        assert!(watch.poll(&ended(None)));
        let hit = watch
            .finish(1, None)
            .expect("finishes")
            .expect("keeps the hit");
        assert!(!hit.evicted_from_buffer);
        let row = hit.matched_event.expect("row");
        assert_eq!((row.index, row.start.sample), (first.index, first.start));
    }
}
