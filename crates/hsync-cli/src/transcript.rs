//! Protocol-aware compact transcript formatting for decoded event streams.
//!
//! Reduces token consumption by 5-10x compared to raw event-by-event JSON while preserving
//! exact sample/time coordinates, row index ranges and error markers.

use std::collections::{BTreeMap, BTreeSet};

use hsync_core::SampleIndex;
use hsync_session::{CatalogEntry, EventRole, EventRow};
use serde::Serialize;
use serde_json::Value;

use crate::units::{Timestamp, format_samples_time};

/// One compact transcript entry covering one or more raw [`EventRow`]s.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptLine {
    pub start: Timestamp,
    pub end: Timestamp,
    pub row_range: (u32, u32),
    pub error: bool,
    pub text: String,
}

/// The fields of a stream's events, by kind, whose numbers measure or count something rather
/// than being a word the bus carried.
#[derive(Debug, Clone, Default)]
pub struct Measured(BTreeMap<String, BTreeSet<String>>);

impl Measured {
    /// Those of the events of `schema`, as `catalog` describes them.
    pub fn of(catalog: &[CatalogEntry], schema: &str) -> Self {
        let mut fields: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let events = catalog
            .iter()
            .filter(|entry| entry.outputs.iter().any(|port| port.schema == schema))
            .flat_map(|entry| &entry.events);
        for event in events {
            fields.entry(event.kind.clone()).or_default().extend(
                event
                    .fields
                    .iter()
                    .filter(|field| field.quantity.is_some())
                    .map(|field| field.name.clone()),
            );
        }
        Self(fields)
    }

    fn has(&self, kind: &str, field: &str) -> bool {
        self.0
            .get(kind)
            .is_some_and(|fields| fields.contains(field))
    }
}

/// Formats `rows` from a stream with `schema` (e.g. `i2c.events`, `spi.events`, `uart.events`,
/// `can.events`) into compact transcript lines, returning at most `limit` lines and whether
/// more lines would follow. Fields that are `measured` show in decimal, whatever their name.
pub fn build_transcript(
    schema: &str,
    measured: &Measured,
    rows: &[EventRow],
    samplerate: u64,
    trigger_sample: Option<SampleIndex>,
    limit: usize,
) -> (Vec<TranscriptLine>, bool) {
    let lines = match schema {
        "i2c.events" => fold_i2c(rows, measured, samplerate, trigger_sample),
        "spi.events" => fold_spi(rows, measured, samplerate, trigger_sample),
        "uart.events" => fold_uart(rows, measured, samplerate, trigger_sample),
        "can.events" => fold_can(rows, measured, samplerate, trigger_sample),
        _ => fold_generic(rows, measured, samplerate, trigger_sample),
    };
    if lines.len() > limit {
        (lines.into_iter().take(limit).collect(), true)
    } else {
        (lines, false)
    }
}

/// Renders one [`TranscriptLine`] for human-readable output.
pub fn render_transcript_line(line: &TranscriptLine, samplerate: u64) -> String {
    let start = format_samples_time(line.start.sample, samplerate);
    let end = format_samples_time(line.end.sample, samplerate);
    let tag = if line.error { " [ERROR]" } else { "" };
    if line.start.sample == line.end.sample {
        format!("[{start}] {}{tag}", line.text)
    } else {
        format!("[{start}..{end}] {}{tag}", line.text)
    }
}

fn make_line(
    span: (SampleIndex, SampleIndex),
    row_range: (u32, u32),
    error: bool,
    text: String,
    samplerate: u64,
    trigger: Option<SampleIndex>,
) -> TranscriptLine {
    TranscriptLine {
        start: Timestamp::of(span.0, samplerate, trigger),
        end: Timestamp::of(span.1, samplerate, trigger),
        row_range,
        error,
        text,
    }
}

fn fold_i2c(
    rows: &[EventRow],
    measured: &Measured,
    samplerate: u64,
    trigger: Option<SampleIndex>,
) -> Vec<TranscriptLine> {
    struct Tx {
        start: SampleIndex,
        end: SampleIndex,
        first_row: u32,
        last_row: u32,
        dir: Option<String>,
        addr: Option<u64>,
        addr_ack: Option<bool>,
        bytes: Vec<(u64, Option<bool>)>,
        ended: Option<String>,
        error: bool,
        notes: Vec<String>,
    }

    impl Tx {
        fn flush(self, samplerate: u64, trigger: Option<SampleIndex>) -> TranscriptLine {
            let mut text = String::new();
            match (&self.dir, self.addr) {
                (Some(dir), Some(addr)) => {
                    let op = if dir.eq_ignore_ascii_case("read") {
                        "R"
                    } else {
                        "W"
                    };
                    text.push_str(&format!("{op} 0x{addr:02X}"));
                    if self.addr_ack == Some(false) {
                        text.push_str(" (ADDR NACK)");
                    }
                }
                _ => text.push_str("I2C"),
            }
            if !self.bytes.is_empty() {
                text.push_str(": ");
                let hex: Vec<String> = self
                    .bytes
                    .iter()
                    .map(|(b, ack)| match ack {
                        Some(false) => format!("{b:02X}!NACK"),
                        _ => format!("{b:02X}"),
                    })
                    .collect();
                text.push_str(&hex.join(" "));
            }
            if let Some(end) = self.ended
                && end != "stop"
            {
                text.push_str(&format!(" [{end}]"));
            }
            if !self.notes.is_empty() {
                text.push_str(&format!(" ({})", self.notes.join("; ")));
            }
            make_line(
                (self.start, self.end),
                (self.first_row, self.last_row),
                self.error,
                text,
                samplerate,
                trigger,
            )
        }
    }

    let mut out = Vec::new();
    let mut cur: Option<Tx> = None;

    for row in rows {
        let is_err = row.role == EventRole::Error;
        match row.kind.as_str() {
            "begin" | "start" | "repeated-start" | "restart" => {
                if let Some(prev) = cur.take() {
                    out.push(prev.flush(samplerate, trigger));
                }
                cur = Some(Tx {
                    start: row.start,
                    end: row.end,
                    first_row: row.index,
                    last_row: row.index,
                    dir: None,
                    addr: None,
                    addr_ack: None,
                    bytes: Vec::new(),
                    ended: None,
                    error: is_err,
                    notes: Vec::new(),
                });
            }
            "address" => {
                let tx = cur.get_or_insert_with(|| Tx {
                    start: row.start,
                    end: row.end,
                    first_row: row.index,
                    last_row: row.index,
                    dir: None,
                    addr: None,
                    addr_ack: None,
                    bytes: Vec::new(),
                    ended: None,
                    error: false,
                    notes: Vec::new(),
                });
                tx.end = tx.end.max(row.end);
                tx.last_row = row.index;
                tx.error |= is_err;
                tx.addr = row.payload.get("address").and_then(Value::as_u64);
                tx.dir = row
                    .payload
                    .get("direction")
                    .or_else(|| row.payload.get("read"))
                    .map(|v| match v {
                        Value::Bool(true) => "read".into(),
                        Value::Bool(false) => "write".into(),
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    });
                tx.addr_ack = row
                    .payload
                    .get("ack")
                    .or_else(|| row.payload.get("acked"))
                    .and_then(Value::as_bool);
            }
            "data" | "byte" => {
                let tx = cur.get_or_insert_with(|| Tx {
                    start: row.start,
                    end: row.end,
                    first_row: row.index,
                    last_row: row.index,
                    dir: None,
                    addr: None,
                    addr_ack: None,
                    bytes: Vec::new(),
                    ended: None,
                    error: false,
                    notes: Vec::new(),
                });
                tx.end = tx.end.max(row.end);
                tx.last_row = row.index;
                tx.error |= is_err;
                if let Some(byte) = row
                    .payload
                    .get("byte")
                    .or_else(|| row.payload.get("data"))
                    .or_else(|| row.payload.get("value"))
                    .and_then(Value::as_u64)
                {
                    let ack = row
                        .payload
                        .get("ack")
                        .or_else(|| row.payload.get("acked"))
                        .and_then(Value::as_bool);
                    tx.bytes.push((byte, ack));
                }
            }
            "end" | "stop" => {
                if let Some(mut tx) = cur.take() {
                    tx.end = tx.end.max(row.end);
                    tx.last_row = row.index;
                    tx.error |= is_err;
                    let reason = row
                        .payload
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("stop");
                    tx.ended = Some(reason.to_owned());
                    out.push(tx.flush(samplerate, trigger));
                } else {
                    out.push(format_generic_row(row, measured, samplerate, trigger));
                }
            }
            _ => {
                if let Some(tx) = cur.as_mut() {
                    tx.end = tx.end.max(row.end);
                    tx.last_row = row.index;
                    tx.error |= is_err;
                    tx.notes.push(compact_event_text(row, measured));
                } else {
                    out.push(format_generic_row(row, measured, samplerate, trigger));
                }
            }
        }
    }
    if let Some(tx) = cur {
        out.push(tx.flush(samplerate, trigger));
    }
    out
}

fn fold_spi(
    rows: &[EventRow],
    measured: &Measured,
    samplerate: u64,
    trigger: Option<SampleIndex>,
) -> Vec<TranscriptLine> {
    struct Tx {
        start: SampleIndex,
        end: SampleIndex,
        first_row: u32,
        last_row: u32,
        tx_id: Option<u64>,
        mosi: Vec<u64>,
        miso: Vec<u64>,
        error: bool,
        notes: Vec<String>,
    }

    impl Tx {
        fn flush(self, samplerate: u64, trigger: Option<SampleIndex>) -> TranscriptLine {
            let count = self.mosi.len().max(self.miso.len());
            let mut text = match self.tx_id {
                Some(id) => format!("SPI tx#{id} ({count}W)"),
                None => format!("SPI ({count}W)"),
            };
            if !self.mosi.is_empty() {
                text.push_str(" MOSI:");
                for b in self.mosi.iter().take(32) {
                    text.push_str(&format!(" {b:02X}"));
                }
                if self.mosi.len() > 32 {
                    text.push_str(&format!(" ...(+{})", self.mosi.len() - 32));
                }
            }
            if !self.miso.is_empty() {
                text.push_str(" | MISO:");
                for b in self.miso.iter().take(32) {
                    text.push_str(&format!(" {b:02X}"));
                }
                if self.miso.len() > 32 {
                    text.push_str(&format!(" ...(+{})", self.miso.len() - 32));
                }
            }
            if !self.notes.is_empty() {
                text.push_str(&format!(" ({})", self.notes.join("; ")));
            }
            make_line(
                (self.start, self.end),
                (self.first_row, self.last_row),
                self.error,
                text,
                samplerate,
                trigger,
            )
        }
    }

    let mut out = Vec::new();
    let mut cur: Option<Tx> = None;

    for row in rows {
        let is_err = row.role == EventRole::Error;
        match row.kind.as_str() {
            "begin" => {
                if let Some(prev) = cur.take() {
                    out.push(prev.flush(samplerate, trigger));
                }
                cur = Some(Tx {
                    start: row.start,
                    end: row.end,
                    first_row: row.index,
                    last_row: row.index,
                    tx_id: row.payload.get("tx").and_then(Value::as_u64),
                    mosi: Vec::new(),
                    miso: Vec::new(),
                    error: is_err,
                    notes: Vec::new(),
                });
            }
            "word" => {
                let tx = cur.get_or_insert_with(|| Tx {
                    start: row.start,
                    end: row.end,
                    first_row: row.index,
                    last_row: row.index,
                    tx_id: row.payload.get("tx").and_then(Value::as_u64),
                    mosi: Vec::new(),
                    miso: Vec::new(),
                    error: false,
                    notes: Vec::new(),
                });
                tx.end = tx.end.max(row.end);
                tx.last_row = row.index;
                tx.error |= is_err;
                if let Some(v) = row.payload.get("mosi").and_then(Value::as_u64) {
                    tx.mosi.push(v);
                }
                if let Some(v) = row.payload.get("miso").and_then(Value::as_u64) {
                    tx.miso.push(v);
                }
            }
            "end" => {
                if let Some(mut tx) = cur.take() {
                    tx.end = tx.end.max(row.end);
                    tx.last_row = row.index;
                    tx.error |= is_err;
                    if let Some(reason) = row.payload.get("reason").and_then(Value::as_str)
                        && !matches!(reason, "complete" | "cs-release" | "eof")
                    {
                        tx.notes.push(format!("end={reason}"));
                    }
                    out.push(tx.flush(samplerate, trigger));
                } else {
                    out.push(format_generic_row(row, measured, samplerate, trigger));
                }
            }
            _ => {
                if let Some(tx) = cur.as_mut() {
                    tx.end = tx.end.max(row.end);
                    tx.last_row = row.index;
                    tx.error |= is_err;
                    tx.notes.push(compact_event_text(row, measured));
                } else {
                    out.push(format_generic_row(row, measured, samplerate, trigger));
                }
            }
        }
    }
    if let Some(tx) = cur {
        out.push(tx.flush(samplerate, trigger));
    }
    out
}

fn fold_uart(
    rows: &[EventRow],
    measured: &Measured,
    samplerate: u64,
    trigger: Option<SampleIndex>,
) -> Vec<TranscriptLine> {
    struct Chunk {
        start: SampleIndex,
        end: SampleIndex,
        first_row: u32,
        last_row: u32,
        bytes: Vec<u8>,
        avg_width: u64,
    }

    impl Chunk {
        fn flush(self, samplerate: u64, trigger: Option<SampleIndex>) -> TranscriptLine {
            let printable = self
                .bytes
                .iter()
                .all(|&b| matches!(b, 0x20..=0x7E | b'\r' | b'\n' | b'\t'));
            let hex: Vec<String> = self.bytes.iter().map(|b| format!("{b:02X}")).collect();
            let text = if printable && !self.bytes.is_empty() {
                let escaped = String::from_utf8_lossy(&self.bytes)
                    .replace('\r', "\\r")
                    .replace('\n', "\\n")
                    .replace('\t', "\\t");
                format!(
                    "UART ({}B) \"{escaped}\" [{}]",
                    self.bytes.len(),
                    hex.join(" ")
                )
            } else {
                format!("UART ({}B) [{}]", self.bytes.len(), hex.join(" "))
            };
            make_line(
                (self.start, self.end),
                (self.first_row, self.last_row),
                false,
                text,
                samplerate,
                trigger,
            )
        }
    }

    let mut out = Vec::new();
    let mut cur: Option<Chunk> = None;

    for row in rows {
        let is_err = row.role == EventRole::Error;
        let is_ok_byte = !is_err
            && row.kind == "frame"
            && row
                .payload
                .get("value")
                .and_then(Value::as_u64)
                .is_some_and(|v| v <= 0xFF);
        if is_ok_byte {
            let byte = row
                .payload
                .get("value")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u8;
            let width = row.end.saturating_sub(row.start).max(1);
            let split = cur.as_ref().is_some_and(|chunk| {
                chunk.bytes.len() >= 32
                    || row.start.saturating_sub(chunk.end) > chunk.avg_width.saturating_mul(4)
            });
            if split && let Some(prev) = cur.take() {
                out.push(prev.flush(samplerate, trigger));
            }
            match cur.as_mut() {
                Some(chunk) => {
                    chunk.end = chunk.end.max(row.end);
                    chunk.last_row = row.index;
                    chunk.bytes.push(byte);
                }
                None => {
                    cur = Some(Chunk {
                        start: row.start,
                        end: row.end,
                        first_row: row.index,
                        last_row: row.index,
                        bytes: vec![byte],
                        avg_width: width,
                    });
                }
            }
            if byte == b'\n'
                && let Some(prev) = cur.take()
            {
                out.push(prev.flush(samplerate, trigger));
            }
        } else {
            if let Some(prev) = cur.take() {
                out.push(prev.flush(samplerate, trigger));
            }
            out.push(format_generic_row(row, measured, samplerate, trigger));
        }
    }
    if let Some(prev) = cur {
        out.push(prev.flush(samplerate, trigger));
    }
    out
}

fn fold_can(
    rows: &[EventRow],
    measured: &Measured,
    samplerate: u64,
    trigger: Option<SampleIndex>,
) -> Vec<TranscriptLine> {
    struct Frame {
        start: SampleIndex,
        end: SampleIndex,
        first_row: u32,
        last_row: u32,
        id: Option<u64>,
        extended: bool,
        fd: bool,
        dlc: Option<u64>,
        data: Vec<u64>,
        crc_ok: Option<bool>,
        acked: Option<bool>,
        error: bool,
        notes: Vec<String>,
    }

    impl Frame {
        fn flush(self, samplerate: u64, trigger: Option<SampleIndex>) -> TranscriptLine {
            let kind = if self.fd { "CAN-FD" } else { "CAN" };
            let mut text = kind.to_owned();
            if let Some(id) = self.id {
                if self.extended {
                    text.push_str(&format!(" ID=0x{id:08X} (ext)"));
                } else {
                    text.push_str(&format!(" ID=0x{id:03X}"));
                }
            }
            if let Some(dlc) = self.dlc {
                text.push_str(&format!(" DLC={dlc}"));
            }
            if !self.data.is_empty() {
                let hex: Vec<String> = self.data.iter().map(|b| format!("{b:02X}")).collect();
                text.push_str(&format!(" [{}]", hex.join(" ")));
            }
            if let Some(ok) = self.crc_ok {
                text.push_str(if ok { " CRC=ok" } else { " CRC=BAD" });
            }
            if let Some(ack) = self.acked {
                text.push_str(if ack { " ACK" } else { " NO-ACK" });
            }
            if !self.notes.is_empty() {
                text.push_str(&format!(" ({})", self.notes.join("; ")));
            }
            make_line(
                (self.start, self.end),
                (self.first_row, self.last_row),
                self.error,
                text,
                samplerate,
                trigger,
            )
        }
    }

    let mut out = Vec::new();
    let mut cur: Option<Frame> = None;

    for row in rows {
        let is_err = row.role == EventRole::Error;
        match row.kind.as_str() {
            "begin" => {
                if let Some(prev) = cur.take() {
                    out.push(prev.flush(samplerate, trigger));
                }
                cur = Some(Frame {
                    start: row.start,
                    end: row.end,
                    first_row: row.index,
                    last_row: row.index,
                    id: None,
                    extended: false,
                    fd: false,
                    dlc: None,
                    data: Vec::new(),
                    crc_ok: None,
                    acked: None,
                    error: is_err,
                    notes: Vec::new(),
                });
            }
            "id" => {
                let f = cur.get_or_insert_with(|| Frame {
                    start: row.start,
                    end: row.end,
                    first_row: row.index,
                    last_row: row.index,
                    id: None,
                    extended: false,
                    fd: false,
                    dlc: None,
                    data: Vec::new(),
                    crc_ok: None,
                    acked: None,
                    error: false,
                    notes: Vec::new(),
                });
                f.end = f.end.max(row.end);
                f.last_row = row.index;
                f.error |= is_err;
                f.id = row.payload.get("id").and_then(Value::as_u64);
                f.extended = row
                    .payload
                    .get("extended")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            "control" => {
                if let Some(f) = cur.as_mut() {
                    f.end = f.end.max(row.end);
                    f.last_row = row.index;
                    f.error |= is_err;
                    f.fd = row
                        .payload
                        .get("fd")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    f.dlc = row.payload.get("dlc").and_then(Value::as_u64);
                }
            }
            "data" => {
                if let Some(f) = cur.as_mut() {
                    f.end = f.end.max(row.end);
                    f.last_row = row.index;
                    f.error |= is_err;
                    if let Some(bytes) = row.payload.get("bytes").and_then(Value::as_array) {
                        f.data.extend(bytes.iter().filter_map(Value::as_u64));
                    }
                }
            }
            "crc" => {
                if let Some(f) = cur.as_mut() {
                    f.end = f.end.max(row.end);
                    f.last_row = row.index;
                    f.error |= is_err;
                    f.crc_ok = row.payload.get("ok").and_then(Value::as_bool);
                }
            }
            "ack" => {
                if let Some(f) = cur.as_mut() {
                    f.end = f.end.max(row.end);
                    f.last_row = row.index;
                    f.error |= is_err;
                    f.acked = row.payload.get("acked").and_then(Value::as_bool);
                }
            }
            "end" => {
                if let Some(mut f) = cur.take() {
                    f.end = f.end.max(row.end);
                    f.last_row = row.index;
                    f.error |= is_err;
                    if let Some(reason) = row.payload.get("reason").and_then(Value::as_str)
                        && !matches!(reason, "complete" | "eof")
                    {
                        f.notes.push(format!("end={reason}"));
                    }
                    out.push(f.flush(samplerate, trigger));
                } else {
                    out.push(format_generic_row(row, measured, samplerate, trigger));
                }
            }
            _ => {
                if let Some(f) = cur.as_mut() {
                    f.end = f.end.max(row.end);
                    f.last_row = row.index;
                    f.error |= is_err;
                    f.notes.push(compact_event_text(row, measured));
                } else {
                    out.push(format_generic_row(row, measured, samplerate, trigger));
                }
            }
        }
    }
    if let Some(f) = cur {
        out.push(f.flush(samplerate, trigger));
    }
    out
}

fn fold_generic(
    rows: &[EventRow],
    measured: &Measured,
    samplerate: u64,
    trigger: Option<SampleIndex>,
) -> Vec<TranscriptLine> {
    rows.iter()
        .map(|row| format_generic_row(row, measured, samplerate, trigger))
        .collect()
}

fn format_generic_row(
    row: &EventRow,
    measured: &Measured,
    samplerate: u64,
    trigger: Option<SampleIndex>,
) -> TranscriptLine {
    make_line(
        (row.start, row.end),
        (row.index, row.index),
        row.role == EventRole::Error,
        compact_event_text(row, measured),
        samplerate,
        trigger,
    )
}

/// Formats one [`EventRow`] as a concise single-line key=value representation.
pub fn compact_event_text(row: &EventRow, measured: &Measured) -> String {
    let mut parts = vec![row.kind.clone()];
    if let Some(map) = row.payload.as_object() {
        for (k, v) in map {
            if k == "kind" || v.is_null() {
                continue;
            }
            let value = match v {
                Value::Number(n) if measured.has(&row.kind, k) => n.to_string(),
                _ => format_compact_value(k, v),
            };
            parts.push(format!("{k}={value}"));
        }
    }
    parts.join(" ")
}

/// A value by its field's name: the words of a bus in hex.
fn format_compact_value(key: &str, value: &Value) -> String {
    match value {
        Value::Array(items)
            if items
                .iter()
                .all(|item| item.as_u64().is_some_and(|n| n <= 0xFF))
                && !items.is_empty() =>
        {
            let hex: Vec<String> = items
                .iter()
                .take(24)
                .filter_map(Value::as_u64)
                .map(|b| format!("{b:02X}"))
                .collect();
            if items.len() > 24 {
                format!("[{} ...+{}]", hex.join(" "), items.len() - 24)
            } else {
                format!("[{}]", hex.join(" "))
            }
        }
        Value::Number(n)
            if matches!(
                key,
                "address" | "byte" | "value" | "mosi" | "miso" | "id" | "code" | "command"
            ) && (n.is_u64() || n.is_i64()) =>
        {
            let sign = if n.is_u64() { "" } else { "-" };
            let magnitude = n
                .as_u64()
                .or_else(|| n.as_i64().map(i64::unsigned_abs))
                .unwrap_or(0);
            format!("{sign}0x{magnitude:02X}")
        }
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
