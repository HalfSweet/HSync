//! Structured filtering and summarization over a decoded stream's [`Store`].

use std::collections::BTreeMap;
use std::ops::Range;

use hsync_core::SampleIndex;
use serde::Serialize;
use serde_json::Value;
use uiharu_core::TickRange;

use crate::roles::EventRole;
use crate::search::Needle;
use crate::store::{EventPage, EventRow, Store};

/// Comparison operator for a structured field filter on an event payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    /// Case-insensitive substring match against string values (or JSON text representation).
    Contains,
}

/// A predicate tested against one field of a decoded event's JSON payload.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldFilter {
    /// Dot-separated field path inside the event payload (e.g. `address` or `header.id`).
    pub field: String,
    pub op: FieldOp,
    pub value: Value,
}

impl FieldFilter {
    /// Evaluates this predicate against `payload`.
    pub fn matches(&self, payload: &Value) -> bool {
        let mut current = payload;
        for segment in self.field.split('.') {
            let next = match current {
                Value::Object(map) => map.get(segment),
                Value::Array(items) => segment.parse::<usize>().ok().and_then(|idx| items.get(idx)),
                _ => None,
            };
            let Some(next) = next else {
                return false;
            };
            current = next;
        }
        match self.op {
            FieldOp::Eq => values_equal(current, &self.value),
            FieldOp::Ne => !values_equal(current, &self.value),
            FieldOp::Gt => compare_numbers(current, &self.value).is_some_and(|ord| ord.is_gt()),
            FieldOp::Ge => compare_numbers(current, &self.value).is_some_and(|ord| ord.is_ge()),
            FieldOp::Lt => compare_numbers(current, &self.value).is_some_and(|ord| ord.is_lt()),
            FieldOp::Le => compare_numbers(current, &self.value).is_some_and(|ord| ord.is_le()),
            FieldOp::Contains => {
                let needle = match &self.value {
                    Value::String(s) => s.to_lowercase(),
                    other => other.to_string().to_lowercase(),
                };
                match current {
                    Value::String(s) => s.to_lowercase().contains(&needle),
                    other => other.to_string().to_lowercase().contains(&needle),
                }
            }
        }
    }
}

fn as_i128(value: &Value) -> Option<i128> {
    value
        .as_i64()
        .map(i128::from)
        .or_else(|| value.as_u64().map(i128::from))
}

fn values_equal(a: &Value, b: &Value) -> bool {
    if let (Some(x), Some(y)) = (as_i128(a), as_i128(b)) {
        return x == y;
    }
    if a == b {
        return true;
    }
    if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        return x == y;
    }
    if let (Value::String(x), Value::String(y)) = (a, b) {
        return x.eq_ignore_ascii_case(y);
    }
    false
}

fn compare_numbers(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    if let (Some(x), Some(y)) = (as_i128(a), as_i128(b)) {
        return Some(x.cmp(&y));
    }
    let x = a.as_f64()?;
    let y = b.as_f64()?;
    x.partial_cmp(&y)
}

/// Structured filter over events of a decoded stream.
#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    /// Only consider events overlapping this sample range.
    pub range: Option<Range<SampleIndex>>,
    /// Keep events whose `kind` matches any of these (case-insensitive); empty keeps all.
    pub kinds: Vec<String>,
    /// Keep events whose [`EventRole`] is in this list; empty keeps all.
    pub roles: Vec<EventRole>,
    /// Optional free-text / byte-sequence [`Needle`] query.
    pub needle: Option<Needle>,
    /// Field-level predicates; every predicate must match.
    pub fields: Vec<FieldFilter>,
}

impl EventFilter {
    /// Whether no filtering criterion is active.
    pub fn is_empty(&self) -> bool {
        self.range.is_none()
            && self.kinds.is_empty()
            && self.roles.is_empty()
            && self.needle.is_none()
            && self.fields.is_empty()
    }
}

/// Compact summary of a decoded stream: counts by kind and role, activity span, gaps and
/// leading error events.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSummary {
    pub total: u64,
    pub settled: SampleIndex,
    pub ended: bool,
    pub first_sample: Option<SampleIndex>,
    pub last_sample: Option<SampleIndex>,
    pub gaps: Vec<(SampleIndex, SampleIndex)>,
    pub by_kind: BTreeMap<String, u64>,
    pub by_role: BTreeMap<EventRole, u64>,
    pub error_count: u64,
    pub sample_errors: Vec<EventRow>,
}

impl Store {
    /// Summarizes all events held in this store, collecting up to `error_limit` leading error rows.
    pub fn summary(&self, error_limit: usize) -> StreamSummary {
        let mut by_kind: BTreeMap<String, u64> = BTreeMap::new();
        let mut by_role: BTreeMap<EventRole, u64> = BTreeMap::new();
        let mut error_count = 0u64;
        let mut sample_errors = Vec::new();
        let mut first_sample: Option<SampleIndex> = None;
        let mut last_sample: Option<SampleIndex> = None;

        for index in 0..self.len() {
            let Some((start, end, kind, role)) = self.entry_meta(index) else {
                continue;
            };
            first_sample = Some(first_sample.map_or(start, |cur| cur.min(start)));
            last_sample = Some(last_sample.map_or(end, |cur| cur.max(end)));
            *by_kind.entry(kind.to_owned()).or_insert(0) += 1;
            *by_role.entry(role).or_insert(0) += 1;
            if role == EventRole::Error {
                error_count += 1;
                if sample_errors.len() < error_limit
                    && let Some(row) = self.row(index)
                {
                    sample_errors.push(row);
                }
            }
        }

        StreamSummary {
            total: self.len() as u64,
            settled: self.settled().0,
            ended: self.ended().is_some(),
            first_sample,
            last_sample,
            gaps: self.gaps().iter().map(|g| (g.start.0, g.end.0)).collect(),
            by_kind,
            by_role,
            error_count,
            sample_errors,
        }
    }

    /// Indices of the events over `scope` (in store ticks), in store order.
    fn scope_indices(&self, scope: Option<TickRange>) -> Box<dyn Iterator<Item = usize> + '_> {
        match scope {
            Some(range) if range.start >= range.end => Box::new(std::iter::empty()),
            Some(range) => Box::new(self.overlapping(range)),
            None => Box::new(0..self.len()),
        }
    }

    /// Tests event `index` against `filter`'s kind, role, needle and field criteria (its range
    /// is applied through the scope).
    fn test_entry(&self, index: usize, filter: &EventFilter) -> EntryMatch {
        let Some((_, _, kind, role)) = self.entry_meta(index) else {
            return EntryMatch::No;
        };
        if !filter.roles.is_empty() && !filter.roles.contains(&role) {
            return EntryMatch::No;
        }
        if !filter.kinds.is_empty() && !filter.kinds.iter().any(|k| k.eq_ignore_ascii_case(kind)) {
            return EntryMatch::No;
        }
        if let Some(needle) = &filter.needle
            && !self.entry_matches_needle(index, needle)
        {
            return EntryMatch::No;
        }
        if filter.fields.is_empty() {
            return EntryMatch::Yes(None);
        }
        match self.row(index) {
            Some(row) if filter.fields.iter().all(|f| f.matches(&row.payload)) => {
                EntryMatch::Yes(Some(row))
            }
            _ => EntryMatch::No,
        }
    }

    /// Returns a page of events matching `filter` over `scope` (already shifted into store ticks).
    pub fn filter(
        &self,
        scope: Option<TickRange>,
        filter: &EventFilter,
        offset: usize,
        limit: usize,
    ) -> EventPage {
        let mut total = 0usize;
        let mut rows = Vec::with_capacity(limit.min(256));
        for index in self.scope_indices(scope) {
            let EntryMatch::Yes(row) = self.test_entry(index, filter) else {
                continue;
            };
            let matched = total;
            total += 1;
            if matched >= offset
                && rows.len() < limit
                && let Some(row) = row.or_else(|| self.row(index))
            {
                rows.push(row);
            }
        }

        EventPage {
            total: total as u32,
            offset: offset.min(total) as u32,
            rows,
        }
    }

    /// Visits, in store order, the events matching `filter` over `scope` (already shifted into
    /// store ticks), passing over the first `skip` matches, until `visit` returns `false`.
    /// Unlike [`Self::filter`] it neither counts the matches after the last one visited nor
    /// rescans the stream for each page, so reading every match costs one pass. Returns the
    /// number of matches seen, the skipped ones included.
    pub fn for_each_match(
        &self,
        scope: Option<TickRange>,
        filter: &EventFilter,
        skip: usize,
        visit: impl FnMut(EventRow) -> bool,
    ) -> usize {
        self.visit_matches(self.scope_indices(scope), filter, skip, visit)
    }

    /// Like [`Self::for_each_match`], over the events whose start lies in `starts` (store
    /// ticks; see [`Store::starting`]) rather than those overlapping a scope. The filter's range
    /// is not applied.
    pub fn for_each_match_starting(
        &self,
        starts: Range<u64>,
        filter: &EventFilter,
        skip: usize,
        visit: impl FnMut(EventRow) -> bool,
    ) -> usize {
        self.visit_matches(self.starting(starts), filter, skip, visit)
    }

    /// Visits the events at `indices` matching `filter`, passing over the first `skip`
    /// matches, until `visit` returns `false`; returns the matches seen.
    fn visit_matches(
        &self,
        indices: impl Iterator<Item = usize>,
        filter: &EventFilter,
        skip: usize,
        mut visit: impl FnMut(EventRow) -> bool,
    ) -> usize {
        let mut seen = 0usize;
        for index in indices {
            let EntryMatch::Yes(row) = self.test_entry(index, filter) else {
                continue;
            };
            seen += 1;
            if seen <= skip {
                continue;
            }
            if let Some(row) = row.or_else(|| self.row(index))
                && !visit(row)
            {
                break;
            }
        }
        seen
    }
}

/// Outcome of testing one event against an [`EventFilter`].
enum EntryMatch {
    No,
    /// It matches; the row is included when testing it had to build it.
    Yes(Option<EventRow>),
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use uiharu_core::{SchemaId, Tick, TickRange};
    use uiharu_registry::{EventKind, Role};

    use super::*;

    fn range(start: u64, end: u64) -> TickRange {
        TickRange::new(Tick(start), Tick(end))
    }

    #[test]
    fn summarizes_and_filters_events_by_role_kind_and_fields() {
        let events = vec![
            EventKind {
                kind: "address".into(),
                role: Role::Address,
                fields: vec!["address".into(), "acked".into()],
                error_when: vec![],
            },
            EventKind {
                kind: "data".into(),
                role: Role::Data,
                fields: vec!["byte".into()],
                error_when: vec![],
            },
            EventKind {
                kind: "error".into(),
                role: Role::Error,
                fields: vec!["reason".into()],
                error_when: vec![],
            },
        ];
        let mut store = Store::for_stream(SchemaId::new("i2c.events", 1), events);
        store.push_event(
            range(10, 20),
            &json!({ "kind": "address", "address": 80, "acked": true }),
        );
        store.push_event(range(20, 30), &json!({ "kind": "data", "byte": 0x4f }));
        store.push_event(
            range(30, 40),
            &json!({ "kind": "error", "reason": "nack-address" }),
        );
        store.push_end(Tick(50));

        let summary = store.summary(5);
        assert_eq!(summary.total, 3);
        assert_eq!(summary.error_count, 1);
        assert_eq!(summary.sample_errors.len(), 1);
        assert_eq!(summary.first_sample, Some(10));
        assert_eq!(summary.last_sample, Some(40));
        assert_eq!(summary.by_kind.get("address"), Some(&1));
        assert_eq!(summary.by_role.get(&EventRole::Error), Some(&1));

        let filter = EventFilter {
            fields: vec![FieldFilter {
                field: "address".into(),
                op: FieldOp::Eq,
                value: json!(80),
            }],
            ..EventFilter::default()
        };
        let page = store.filter(None, &filter, 0, 10);
        assert_eq!(page.total, 1);
        assert_eq!(page.rows[0].kind, "address");

        let err_filter = EventFilter {
            roles: vec![EventRole::Error],
            fields: vec![FieldFilter {
                field: "reason".into(),
                op: FieldOp::Contains,
                value: json!("nack"),
            }],
            ..EventFilter::default()
        };
        let page = store.filter(None, &err_filter, 0, 10);
        assert_eq!(page.total, 1);
        assert_eq!(page.rows[0].index, 2);

        // Empty range (start == end) must return zero rows even if an event spans across it.
        let empty_page = store.filter(Some(range(15, 15)), &EventFilter::default(), 0, 10);
        assert_eq!(empty_page.total, 0);
        assert!(empty_page.rows.is_empty());
    }

    #[test]
    fn field_filter_preserves_64bit_integer_precision_and_indexes_arrays() {
        let big_a = u64::MAX - 1;
        let big_b = u64::MAX;
        let payload = json!({
            "id": big_a,
            "bytes": [10, 20, 30],
        });

        let eq_same = FieldFilter {
            field: "id".into(),
            op: FieldOp::Eq,
            value: json!(big_a),
        };
        let eq_diff = FieldFilter {
            field: "id".into(),
            op: FieldOp::Eq,
            value: json!(big_b),
        };
        let lt_b = FieldFilter {
            field: "id".into(),
            op: FieldOp::Lt,
            value: json!(big_b),
        };
        let arr_elem = FieldFilter {
            field: "bytes.1".into(),
            op: FieldOp::Eq,
            value: json!(20),
        };
        assert!(eq_same.matches(&payload));
        assert!(!eq_diff.matches(&payload));
        assert!(lt_b.matches(&payload));
        assert!(arr_elem.matches(&payload));
    }

    #[test]
    fn for_each_match_visits_matches_once_with_skip_and_early_stop() {
        let events = vec![EventKind {
            kind: "data".into(),
            role: Role::Data,
            fields: vec!["byte".into()],
            error_when: vec![],
        }];
        let mut store = Store::for_stream(SchemaId::new("uart.events", 1), events);
        for i in 0..100u64 {
            store.push_event(
                range(i * 10, i * 10 + 10),
                &json!({ "kind": "data", "byte": i }),
            );
        }
        store.push_end(Tick(1000));
        let low = EventFilter {
            fields: vec![FieldFilter {
                field: "byte".into(),
                op: FieldOp::Lt,
                value: json!(50),
            }],
            ..EventFilter::default()
        };

        // Every match, in order, is the same as the rows of one big page.
        let mut all = Vec::new();
        let seen = store.for_each_match(None, &low, 0, |row| {
            all.push(row);
            true
        });
        assert_eq!(seen, 50);
        assert_eq!(all, store.filter(None, &low, 0, 1000).rows);

        // Skipping and stopping early match the corresponding page.
        let mut page = Vec::new();
        let seen = store.for_each_match(None, &low, 10, |row| {
            page.push(row);
            page.len() < 5
        });
        assert_eq!(seen, 15);
        assert_eq!(page, store.filter(None, &low, 10, 5).rows);

        // A skip past every match visits nothing and reports how many it passed over.
        let seen = store.for_each_match(None, &low, 80, |_| panic!("nothing to visit"));
        assert_eq!(seen, 50);

        // The scope limits the matches like the filter's range.
        let mut scoped = Vec::new();
        store.for_each_match(Some(range(100, 200)), &low, 0, |row| {
            scoped.push(row.index);
            true
        });
        assert_eq!(scoped, (10..20).collect::<Vec<_>>());
    }

    #[test]
    fn for_each_match_starting_reads_each_event_once_across_windows() {
        let events = vec![
            EventKind {
                kind: "data".into(),
                role: Role::Data,
                fields: vec!["byte".into()],
                error_when: vec![],
            },
            EventKind {
                kind: "frame".into(),
                role: Role::Data,
                fields: vec![],
                error_when: vec![],
            },
        ];
        let mut store = Store::for_stream(SchemaId::new("uart.events", 1), events);
        for i in 0..20u64 {
            store.push_event(
                range(i * 10, i * 10 + 10),
                &json!({ "kind": "data", "byte": i }),
            );
        }
        // A long event overlapping many later ones belongs to the window holding its start.
        store.push_event(range(55, 150), &json!({ "kind": "frame" }));
        let all = EventFilter::default();

        // Consecutive windows by start visit every event exactly once, in store order.
        let mut starts = Vec::new();
        for window in [0..60, 60..100, 100..u64::MAX] {
            store.for_each_match_starting(window, &all, 0, |row| {
                starts.push(row.start);
                true
            });
        }
        let mut expected: Vec<u64> = (0..20).map(|i| i * 10).collect();
        expected.insert(6, 55);
        assert_eq!(starts, expected);
        assert_eq!(store.starting(0..60).len(), 7);
        assert_eq!(store.starting(60..60).len(), 0);
        assert_eq!(store.starting(300..400), 21..21);

        // Skip and filter apply within the window; the count covers the matches seen.
        let low = EventFilter {
            fields: vec![FieldFilter {
                field: "byte".into(),
                op: FieldOp::Lt,
                value: json!(8),
            }],
            ..EventFilter::default()
        };
        let mut third = None;
        let seen = store.for_each_match_starting(0..u64::MAX, &low, 2, |row| {
            third = Some(row.payload["byte"].clone());
            false
        });
        assert_eq!((seen, third), (3, Some(json!(2))));
        let seen = store.for_each_match_starting(0..u64::MAX, &low, 100, |_| panic!("none"));
        assert_eq!(seen, 8);

        // Pruning the front does not move the windows, which are in store ticks.
        store.prune_before(Tick(40));
        let mut later = Vec::new();
        store.for_each_match_starting(60..100, &all, 0, |row| {
            later.push(row.start);
            true
        });
        assert_eq!(later, [60, 70, 80, 90]);
    }
}
