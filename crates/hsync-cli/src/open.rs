//! Opening any supported capture or simulator waveform file into a [`Workspace`].

use std::collections::BTreeMap;
use std::path::Path;

use hsync_core::ChannelIndex;
use hsync_session::{CaptureSummary, ImportRequest, Workspace, read_waveform_file};

use crate::error::CliError;

/// Maximum signals auto-imported from a VCD/FST/GHW waveform file unless overridden.
const DEFAULT_WAVEFORM_SIGNAL_LIMIT: usize = 64;

/// Opens `.hsync`, `.dsl`, `.vcd`, `.fst`, or `.ghw` into `workspace`.
pub fn open_capture_file(
    workspace: &mut Workspace,
    path: &Path,
) -> Result<CaptureSummary, CliError> {
    if !path.exists() {
        return Err(CliError::runtime(
            "error.file.notFound",
            format!("file not found: {}", path.display()),
            false,
            None,
        ));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase);
    if matches!(ext.as_deref(), Some("vcd" | "fst" | "ghw")) {
        let mut waveform = read_waveform_file(path, &mut |_| {})
            .map_err(|err| CliError::from_ui_error(&hsync_core::UiError::from(&err)))?;
        let summary = waveform.summary();
        let signals: Vec<u32> = summary
            .items
            .iter()
            .filter(|item| item.kind == hsync_session::WaveformItemKind::Logic)
            .filter_map(|item| item.signal)
            .take(DEFAULT_WAVEFORM_SIGNAL_LIMIT)
            .collect();
        if signals.is_empty() {
            return Err(CliError::config(
                "error.file.noSignal",
                format!("waveform {} contains no digital signals", path.display()),
                None,
            ));
        }
        let imported = waveform
            .import(
                &ImportRequest {
                    signals,
                    samplerate: None,
                },
                &mut |_| true,
            )
            .map_err(|err| CliError::from_ui_error(&hsync_core::UiError::from(&err)))?;
        return workspace.open_imported(path, imported).map_err(Into::into);
    }
    workspace.open_file(path).map_err(Into::into)
}

/// Builds a map of channel index -> channel name from a [`CaptureSummary`].
pub fn channel_name_map(summary: &CaptureSummary) -> BTreeMap<ChannelIndex, String> {
    summary
        .channels
        .iter()
        .map(|ch| (ch.index, ch.name.clone()))
        .collect()
}
