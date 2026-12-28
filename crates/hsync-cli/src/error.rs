//! Machine-readable CLI errors with English messages, retryability and actionable recovery hints.
//!
//! Library crates (`hsync-session`, `hsync-driver`, `hsync-fileio`) emit i18n keys (`UiError`);
//! this module translates those keys for CLI and agent callers without putting natural language
//! into the library crates.

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::process::ExitCode;
use std::sync::Arc;

use hsync_core::UiError;
use hsync_session::SessionError;
use serde::Serialize;
use serde_json::Value;

/// High-level exit classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Invalid arguments, syntax, pipeline description or hardware setting (exit code 2).
    Usage,
    /// Operational, I/O or hardware failure (exit code 1).
    Runtime,
    /// Capture armed but trigger never fired within the timeout (exit code 3).
    TriggerTimeout,
    /// One or more declarative assertions failed (exit code 4).
    AssertionFailed,
}

impl ErrorKind {
    /// Exit code returned to the calling shell or agent.
    pub fn exit_code(self) -> ExitCode {
        match self {
            Self::Runtime => ExitCode::from(1),
            Self::Usage => ExitCode::from(2),
            Self::TriggerTimeout => ExitCode::from(3),
            Self::AssertionFailed => ExitCode::from(4),
        }
    }
}

/// What every CLI error reports: a machine code, an English message, its parameters, whether a
/// retry may help, an optional recovery hint and the underlying error, if any.
#[derive(Debug, Clone, Serialize, thiserror::Error)]
#[serde(rename_all = "camelCase")]
#[error("[{code}] {message}")]
pub struct ErrorDetails {
    code: String,
    message: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    params: BTreeMap<String, Value>,
    retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(skip)]
    #[source]
    source: Option<Arc<dyn StdError + Send + Sync>>,
}

impl ErrorDetails {
    fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            params: BTreeMap::new(),
            retryable,
            hint: None,
            source: None,
        }
    }
}

/// Structured CLI error, rendered as readable stderr text or as JSON (`--json`, MCP). The
/// variant decides the exit code; serialized, every variant is the same
/// `{code, message, params?, retryable, hint?}` object.
#[derive(Debug, Clone, Serialize, thiserror::Error)]
#[serde(untagged)]
pub enum CliError {
    /// Invalid arguments, syntax, pipeline description or hardware setting (exit code 2).
    #[error(transparent)]
    Usage(Box<ErrorDetails>),
    /// Operational, I/O or hardware failure (exit code 1).
    #[error(transparent)]
    Runtime(Box<ErrorDetails>),
    /// A capture was armed but its trigger never fired within the timeout (exit code 3).
    #[error(transparent)]
    TriggerTimeout(Box<ErrorDetails>),
    /// One or more declarative assertions failed (exit code 4).
    #[error(transparent)]
    AssertionFailed(Box<ErrorDetails>),
}

impl CliError {
    fn of_kind(kind: ErrorKind, details: ErrorDetails) -> Self {
        let details = Box::new(details);
        match kind {
            ErrorKind::Usage => Self::Usage(details),
            ErrorKind::Runtime => Self::Runtime(details),
            ErrorKind::TriggerTimeout => Self::TriggerTimeout(details),
            ErrorKind::AssertionFailed => Self::AssertionFailed(details),
        }
    }

    /// Usage or argument error (exit code 2).
    pub fn usage(message: impl Into<String>) -> Self {
        Self::Usage(Box::new(ErrorDetails::new("cli.usage", message, false)))
    }

    /// Configuration / validation error with a specific machine code and recovery hint.
    pub fn config(
        code: impl Into<String>,
        message: impl Into<String>,
        hint: impl Into<Option<String>>,
    ) -> Self {
        Self::Usage(Box::new(ErrorDetails {
            hint: hint.into(),
            ..ErrorDetails::new(code, message, false)
        }))
    }

    /// Runtime / I/O / operational error (exit code 1).
    pub fn runtime(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        hint: impl Into<Option<String>>,
    ) -> Self {
        Self::Runtime(Box::new(ErrorDetails {
            hint: hint.into(),
            ..ErrorDetails::new(code, message, retryable)
        }))
    }

    /// Trigger timeout error (exit code 3).
    pub fn trigger_timeout(timeout_ms: u64, hint: impl Into<Option<String>>) -> Self {
        Self::TriggerTimeout(Box::new(ErrorDetails {
            hint: hint.into(),
            ..ErrorDetails::new(
                "cli.triggerTimeout",
                format!("trigger did not fire within {timeout_ms} ms"),
                true,
            )
        }))
        .with_param("timeoutMs", timeout_ms)
    }

    /// Assertion failure (exit code 4).
    pub fn assertion_failed(failed_count: usize) -> Self {
        Self::AssertionFailed(Box::new(ErrorDetails::new(
            "cli.assertionFailed",
            format!("{failed_count} assertion(s) failed"),
            false,
        )))
        .with_param("failedCount", failed_count)
    }

    /// Translates a [`UiError`] into a [`CliError`] with English text and recovery guidance.
    pub fn from_ui_error(error: &UiError) -> Self {
        let (kind, template, retryable, hint) = describe_ui_code(&error.code);
        let message = interpolate(template, &error.code, &error.params);
        let hint = hint.map(|h| interpolate(h, &error.code, &error.params));
        Self::of_kind(
            kind,
            ErrorDetails {
                params: error.params.clone(),
                hint,
                ..ErrorDetails::new(error.code.clone(), message, retryable)
            },
        )
    }

    fn details(&self) -> &ErrorDetails {
        match self {
            Self::Usage(details)
            | Self::Runtime(details)
            | Self::TriggerTimeout(details)
            | Self::AssertionFailed(details) => details,
        }
    }

    fn details_mut(&mut self) -> &mut ErrorDetails {
        match self {
            Self::Usage(details)
            | Self::Runtime(details)
            | Self::TriggerTimeout(details)
            | Self::AssertionFailed(details) => details,
        }
    }

    /// The exit classification of this error.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Usage(_) => ErrorKind::Usage,
            Self::Runtime(_) => ErrorKind::Runtime,
            Self::TriggerTimeout(_) => ErrorKind::TriggerTimeout,
            Self::AssertionFailed(_) => ErrorKind::AssertionFailed,
        }
    }

    /// Exit code returned to the calling shell or agent.
    pub fn exit_code(&self) -> ExitCode {
        self.kind().exit_code()
    }

    /// Machine-readable code (`cli.*` or a library i18n key such as `error.device.usb`).
    pub fn code(&self) -> &str {
        &self.details().code
    }

    /// English description of what went wrong.
    pub fn message(&self) -> &str {
        &self.details().message
    }

    /// Actionable recovery hint, if any.
    pub fn hint(&self) -> Option<&str> {
        self.details().hint.as_deref()
    }

    /// Adds or replaces the parameter `key`.
    #[must_use]
    pub fn with_param(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.details_mut().params.insert(key.into(), value.into());
        self
    }

    /// Replaces the recovery hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.details_mut().hint = Some(hint.into());
        self
    }

    /// Records `source` as the underlying cause (see [`std::error::Error::source`]).
    #[must_use]
    pub fn with_source(mut self, source: impl StdError + Send + Sync + 'static) -> Self {
        self.details_mut().source = Some(Arc::new(source));
        self
    }

    /// Emits this error to stderr, as JSON when `json` is true.
    pub fn print(&self, json: bool) {
        if json {
            let envelope = serde_json::json!({ "error": self });
            eprintln!("{envelope}");
        } else {
            eprintln!("error [{}]: {}", self.code(), self.message());
            if let Some(hint) = self.hint() {
                eprintln!("hint: {hint}");
            }
        }
    }
}

impl From<SessionError> for CliError {
    fn from(error: SessionError) -> Self {
        let ui = UiError::from(&error);
        Self::from_ui_error(&ui).with_source(error)
    }
}

impl From<std::io::Error> for CliError {
    fn from(error: std::io::Error) -> Self {
        Self::runtime("error.file.io", format!("I/O error: {error}"), false, None)
            .with_source(error)
    }
}

fn interpolate(template: &str, code: &str, params: &BTreeMap<String, Value>) -> String {
    let mut out = template.replace("{code}", code);
    for (key, value) in params {
        let placeholder = format!("{{{key}}}");
        let text = match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        out = out.replace(&placeholder, &text);
    }
    out
}

fn describe_ui_code(code: &str) -> (ErrorKind, &'static str, bool, Option<&'static str>) {
    match code {
        "error.session.noCapture" => (
            ErrorKind::Usage,
            "No capture is open",
            false,
            Some("Provide a capture file path (.hsync, .dsl, .vcd, .fst, .ghw)."),
        ),
        "error.session.staleCapture" => {
            (ErrorKind::Runtime, "The capture was replaced", true, None)
        }
        "error.session.unknownChannel" => (
            ErrorKind::Usage,
            "The capture has no channel {channel}",
            false,
            Some("Run `hsync-cli inspect <file>` to list available channel indices and names."),
        ),
        "error.session.invalidRange" => (
            ErrorKind::Usage,
            "Invalid sample range",
            false,
            Some("Ensure --from is less than --to and within the capture bounds."),
        ),
        "error.session.noDevice" => (
            ErrorKind::Runtime,
            "No device is open",
            false,
            Some("Run `hsync-cli devices` to list connected logic analyzers or use --demo."),
        ),
        "error.session.unknownDevice" => (
            ErrorKind::Usage,
            "Device {id} was not found",
            false,
            Some("Run `hsync-cli devices` to inspect current device IDs, or pass --demo."),
        ),
        "error.session.busy" => (
            ErrorKind::Runtime,
            "A capture is already running",
            true,
            Some("Wait for the active capture to finish or stop it first."),
        ),
        "error.session.nothingToExport" => (
            ErrorKind::Usage,
            "No channel matched the export request",
            false,
            Some("Verify --channels against `hsync-cli inspect <file>`."),
        ),
        "error.device.usb" => (
            ErrorKind::Runtime,
            "USB communication failed: {detail}",
            true,
            Some(
                "Check USB cable/permissions (`hsync-cli doctor`). On Linux, ensure udev rules grant access; on Windows, ensure WinUSB is installed.",
            ),
        ),
        "error.device.usbMemory" => (
            ErrorKind::Runtime,
            "Not enough memory for USB transfers",
            true,
            Some(
                "On Linux, raise /sys/module/usbcore/parameters/usbfs_memory_mb (e.g. 256 or 1024), or lower sample rate/duration.",
            ),
        ),
        "error.device.firmwareMissing" => (
            ErrorKind::Runtime,
            "Firmware file {file} is missing",
            false,
            Some(
                "Pass --firmware-dir <dir> or set HSYNC_FIRMWARE_DIR to the folder containing HSync device firmware. Run `hsync-cli doctor` to check.",
            ),
        ),
        "error.device.firmwareIncompatible" => (
            ErrorKind::Runtime,
            "Incompatible device firmware ({version})",
            false,
            Some("Update the analyzer firmware using the vendor's tool."),
        ),
        "error.device.restarting" => (
            ErrorKind::Runtime,
            "The device is restarting after firmware upload",
            true,
            Some("Retry the command in a few seconds once USB re-enumeration finishes."),
        ),
        "error.device.firmwareUpdate" => (
            ErrorKind::Runtime,
            "Update the device firmware with {tool} first",
            false,
            None,
        ),
        "error.device.fault" => (
            ErrorKind::Runtime,
            "The device reported a hardware fault",
            true,
            Some("Unplug the logic analyzer, plug it back in, and retry."),
        ),
        "error.device.busy" => (
            ErrorKind::Runtime,
            "Another program is using the USB device",
            true,
            Some(
                "Close HSync GUI, DSView, PulseView, or any other process holding the logic analyzer, then retry.",
            ),
        ),
        "error.device.noDriver" => (
            ErrorKind::Runtime,
            "No usable USB driver for the device",
            false,
            Some("On Windows, install the WinUSB driver for the device using Zadig."),
        ),
        "error.device.timeout" => (
            ErrorKind::Runtime,
            "The device did not respond in time: {detail}",
            true,
            Some("Check the USB connection and retry; if the device is stuck, replug it."),
        ),
        "error.device.protocol" => (
            ErrorKind::Runtime,
            "Unexpected response from device: {detail}",
            true,
            Some("Check USB cable quality and firmware version (`hsync-cli doctor`)."),
        ),
        "error.device.invalidRequest" => (
            ErrorKind::Usage,
            "The device rejected this setting: {detail}",
            false,
            Some(
                "Run `hsync-cli devices info <id>` to inspect allowed rate tiers, channels and option ranges.",
            ),
        ),
        "error.device.unsupported" => (
            ErrorKind::Usage,
            "This device is not supported by HSync",
            false,
            None,
        ),
        "error.device.overflow" => (
            ErrorKind::Runtime,
            "USB bandwidth exceeded during capture (overflow)",
            true,
            Some(
                "Lower --rate, enable fewer --channels, switch to --mode buffer (if supported), or use a faster USB 3 port.",
            ),
        ),
        "error.device.memoryFull" => (
            ErrorKind::Runtime,
            "Captured data exceeded device hardware memory",
            true,
            Some(
                "Reduce --duration/--samples, enable RLE (--option rle=true), or switch to --mode stream.",
            ),
        ),
        "error.device.rleOverrun" => (
            ErrorKind::Runtime,
            "Signals changed too quickly for RLE compression",
            true,
            Some("Reduce --duration/--samples to fit hardware memory, or switch to --mode stream."),
        ),
        "error.device.detached" | "error.device.lost" => (
            ErrorKind::Runtime,
            "The logic analyzer was disconnected during capture",
            true,
            Some("Check the USB cable and run `hsync-cli devices`."),
        ),
        "error.device.fx2lafw.overflow" => (
            ErrorKind::Runtime,
            "USB did not keep up, so the fx2lafw analyzer stopped sending samples",
            true,
            Some("Lower --rate, or move the analyzer to a USB port without other busy devices."),
        ),
        "error.device.fx2lafw.samplerate" => (
            ErrorKind::Usage,
            "The fx2lafw analyzer does not offer this sample rate",
            false,
            Some("Run `hsync-cli devices info <id>` to list its sample rates."),
        ),
        "error.device.fx2lafw.sampleLimit" => (
            ErrorKind::Usage,
            "Sample limit must be between {min} and {max} in steps of {step}",
            false,
            None,
        ),
        "error.device.fx2lafw.noChannels" => (
            ErrorKind::Usage,
            "Enable at least one channel before capturing",
            false,
            None,
        ),
        "error.device.fx2lafw.captureRunning" => (
            ErrorKind::Runtime,
            "An fx2lafw capture is already running",
            true,
            Some("Wait for the active capture to finish or stop it first."),
        ),
        "error.device.fx2lafw.option" => (
            ErrorKind::Usage,
            "Unsupported fx2lafw device option",
            false,
            Some("Run `hsync-cli devices info <id>` to inspect its options."),
        ),
        "error.device.fx2lafw.channel" => (
            ErrorKind::Usage,
            "Channel {channel} does not exist on this fx2lafw analyzer",
            false,
            None,
        ),
        "error.device.fx2lafw.triggerType" => (
            ErrorKind::Usage,
            "The fx2lafw analyzer supports simple edge and level triggers only",
            false,
            Some("Use --trigger CH=R|F|C|1|0 instead of --trigger-json."),
        ),
        "error.device.fx2lafw.captureThread" => (
            ErrorKind::Runtime,
            "Could not start the fx2lafw capture",
            true,
            None,
        ),
        "error.device.slogic.samplerate" => (
            ErrorKind::Usage,
            "Requested sample rate is unavailable for the enabled channels and USB link speed",
            false,
            Some(
                "Run `hsync-cli devices info <id>` to check rate tiers (fewer low channels allow higher rates).",
            ),
        ),
        "error.device.slogic.sampleLimit" => (
            ErrorKind::Usage,
            "Sample limit must be between {min} and {max} in steps of {step}",
            false,
            None,
        ),
        "error.device.slogic.threshold" => (
            ErrorKind::Usage,
            "SLogic threshold voltage must be between 0 and 6 V",
            false,
            None,
        ),
        "error.device.slogic.noChannels" => (
            ErrorKind::Usage,
            "Enable at least one channel before capturing",
            false,
            None,
        ),
        "error.device.slogic.triggerType" => (
            ErrorKind::Usage,
            "SLogic supports simple edge and level triggers only",
            false,
            Some("Use --trigger CH=R|F|C|1|0 instead of --trigger-json."),
        ),
        "error.device.slogic.triggerChannel" => (
            ErrorKind::Usage,
            "Trigger channel {channel} does not exist on this SLogic device",
            false,
            None,
        ),
        "error.device.slogic.captureRunning" => (
            ErrorKind::Runtime,
            "A SLogic capture is already running",
            true,
            Some("Wait for the active capture to finish or stop it first."),
        ),
        "error.device.slogic.option" => (
            ErrorKind::Usage,
            "Unsupported SLogic device option",
            false,
            Some("Run `hsync-cli devices info <id>` to inspect supported SLogic options."),
        ),
        "error.device.slogic.channel" => (
            ErrorKind::Usage,
            "Channel {channel} does not exist on this SLogic device",
            false,
            None,
        ),
        "error.file.cancelled" => (
            ErrorKind::Runtime,
            "File operation was cancelled",
            true,
            None,
        ),
        "error.file.unknownSignal" => (
            ErrorKind::Usage,
            "Waveform file has no signal named {signal}",
            false,
            None,
        ),
        "error.file.io" => (
            ErrorKind::Runtime,
            "File access failed: {detail}",
            false,
            None,
        ),
        "error.file.notCapture" => (
            ErrorKind::Usage,
            "File is not a recognized HSync (.hsync) or DSView (.dsl) capture",
            false,
            Some("Supported input formats: .hsync, .dsl, .vcd, .fst, .ghw."),
        ),
        "error.file.corrupt" => (
            ErrorKind::Runtime,
            "Capture file is damaged or malformed: {detail}",
            false,
            None,
        ),
        "error.file.unsupportedVersion" => (
            ErrorKind::Usage,
            "Unsupported capture file version {version}",
            false,
            None,
        ),
        "error.file.unsupportedMode" => (
            ErrorKind::Usage,
            "Oscilloscope (DSO) and DAQ captures are not supported",
            false,
            None,
        ),
        "error.file.notWaveform" => (
            ErrorKind::Usage,
            "File is not a valid VCD, FST, or GHW waveform",
            false,
            None,
        ),
        "error.file.waveform" => (
            ErrorKind::Runtime,
            "Failed to read waveform file: {detail}",
            false,
            None,
        ),
        "error.file.emptyWaveform" => (
            ErrorKind::Usage,
            "Waveform file contains no samples",
            false,
            None,
        ),
        "error.file.noSignal" => (
            ErrorKind::Usage,
            "No waveform signals selected for import",
            false,
            None,
        ),
        "error.file.tooManyChannels" => (
            ErrorKind::Usage,
            "Too many channels ({count}); maximum supported is {limit}",
            false,
            Some("Pass --channels to import a subset of signals."),
        ),
        "error.decode.missingChannels" => (
            ErrorKind::Usage,
            "Decoder requires channel(s) not present in capture: {channels}",
            false,
            Some(
                "Check channel indices with `hsync-cli inspect <file>` and map channels explicitly in --decoder.",
            ),
        ),
        "error.decode.invalid" => (
            ErrorKind::Usage,
            "Invalid decoder pipeline: {detail}",
            false,
            Some(
                "Run `hsync-cli catalog show <protocol>` to inspect valid configuration fields and port names.",
            ),
        ),
        "error.decode.failed" => (ErrorKind::Runtime, "Decoder failed: {detail}", false, None),
        "error.decode.module" => (
            ErrorKind::Usage,
            "Failed to load decoder IR module {path}: {detail}",
            false,
            Some("Ensure the file is valid uiharu IR JSON compiled from the TypeScript DSL."),
        ),
        "decode.import.unsupportedDecoder" => (
            ErrorKind::Usage,
            "Imported capture uses a decoder not supported by HSync",
            false,
            Some(
                "Attach a supported built-in decoder via --decoder or inspect `hsync-cli catalog`.",
            ),
        ),
        c if c.contains(".config.") => (
            ErrorKind::Usage,
            "Invalid decoder configuration ({code})",
            false,
            Some(
                "Run `hsync-cli catalog show <protocol>` to inspect valid configuration fields and ranges.",
            ),
        ),
        _ => (ErrorKind::Runtime, "Operation failed ({code})", false, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_ui_error_with_params_and_hint() {
        let ui = UiError::new("error.device.firmwareMissing").with("file", "DSLogicU2Pro16.bin");
        let err = CliError::from_ui_error(&ui);
        assert_eq!(err.code(), "error.device.firmwareMissing");
        assert!(err.message().contains("DSLogicU2Pro16.bin"));
        assert!(err.hint().is_some_and(|h| h.contains("HSYNC_FIRMWARE_DIR")));

        let cfg = UiError::new("decode.config.address");
        let cfg_err = CliError::from_ui_error(&cfg);
        assert_eq!(cfg_err.kind(), ErrorKind::Usage);
        assert!(cfg_err.message().contains("decode.config.address"));
        assert!(!cfg_err.message().contains("{code}"));

        let unk = UiError::new("error.custom.unexpected");
        let unk_err = CliError::from_ui_error(&unk);
        assert_eq!(unk_err.kind(), ErrorKind::Runtime);
        assert!(unk_err.message().contains("error.custom.unexpected"));
        assert!(!unk_err.message().contains("{code}"));
    }
}
