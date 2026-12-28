//! An open fx2lafw analyzer: its options, channels and captures.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::Sender;
use hsync_core::{ChannelIndex, UiError};
use hsync_driver::{
    Acquisition, CapturePlan, Choice, Device, DeviceInfo, DriverError, Label, OptionKey,
    OptionKind, OptionState, OptionValue, Packet, TriggerCaps,
};

use crate::acquisition::{self, Plan};
use crate::convert::GROUP;
use crate::protocol::{Link, Version};
use crate::rate::{self, SAMPLERATES};
use crate::trigger::Trigger;

/// Channels D0–D7. The clones label them 1–8.
pub const CHANNELS: u16 = 8;
/// The sample limit's step, and its smallest value: the session rounds limits up to it.
pub const MIN_SAMPLES: u64 = 1024;
/// The largest sample limit: what the host keeps of a capture, as with the SLogic.
pub const MAX_SAMPLES: u64 = 16 << 30;
/// The largest share of a capture before its trigger, in percent.
pub const MAX_TRIGGER_POSITION: u8 = 90;
const DEFAULT_SAMPLERATE: u64 = 1_000_000;
const DEFAULT_SAMPLES: u64 = 1 << 20;

/// What the next capture uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub samplerate: u64,
    pub samples: u64,
    /// Bit `n` enables D`n`.
    pub enabled: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            samplerate: DEFAULT_SAMPLERATE,
            samples: DEFAULT_SAMPLES,
            enabled: 0xff,
        }
    }
}

/// An analyzer running fx2lafw.
#[derive(Debug)]
pub struct Fx2lafwDevice {
    link: Link,
    info: DeviceInfo,
    settings: Settings,
    /// Set while a capture runs.
    busy: Arc<AtomicBool>,
}

impl Fx2lafwDevice {
    /// A device over `link`, whose firmware reported `version`.
    pub fn new(link: Link, version: Version, id: String) -> Self {
        Self {
            link,
            info: DeviceInfo {
                id,
                driver: crate::DRIVER_NAME.to_owned(),
                vendor: crate::VENDOR.to_owned(),
                model: crate::MODEL.to_owned(),
                firmware: Some(version.to_string()),
                usb_speed: Some("high".to_owned()),
                slow_port: false,
            },
            settings: Settings::default(),
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// What the next capture uses.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    fn ensure_idle(&self) -> Result<(), DriverError> {
        if self.busy.load(Ordering::Acquire) {
            return Err(DriverError::Localized(UiError::new(
                "error.device.fx2lafw.captureRunning",
            )));
        }
        Ok(())
    }

    /// The trigger of `plan` with the samples to keep before it; none for an instant capture
    /// or one without conditions on an enabled channel.
    fn trigger(&self, plan: &CapturePlan) -> Result<Option<(Trigger, u64)>, DriverError> {
        if plan.instant {
            return Ok(None);
        }
        if plan.advanced.is_some() {
            return Err(DriverError::Localized(UiError::new(
                "error.device.fx2lafw.triggerType",
            )));
        }
        let trigger = Trigger::new(&plan.triggers, self.settings.enabled).map_err(|channel| {
            DriverError::Localized(
                UiError::new("error.device.fx2lafw.channel").with("channel", channel),
            )
        })?;
        let position = u64::from(plan.trigger_position.min(MAX_TRIGGER_POSITION));
        Ok(trigger.map(|trigger| (trigger, self.settings.samples * position / 100)))
    }

    fn channel(channel: ChannelIndex) -> Result<u8, DriverError> {
        u8::try_from(channel)
            .ok()
            .filter(|&channel| u16::from(channel) < CHANNELS)
            .ok_or_else(|| {
                DriverError::Localized(
                    UiError::new("error.device.fx2lafw.channel").with("channel", channel),
                )
            })
    }
}

impl Device for Fx2lafwDevice {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn options(&self) -> Vec<OptionState> {
        vec![
            OptionState {
                key: OptionKey::OperationMode,
                kind: OptionKind::Choice {
                    choices: vec![Choice {
                        id: "stream".to_owned(),
                        label: Label::new("device.operationMode.stream"),
                    }],
                },
                value: OptionValue::Choice("stream".to_owned()),
                enabled: false,
            },
            OptionState {
                key: OptionKey::Samplerate,
                kind: OptionKind::Integers {
                    values: SAMPLERATES.to_vec(),
                },
                value: OptionValue::Integer(self.settings.samplerate),
                enabled: true,
            },
            OptionState {
                key: OptionKey::SampleLimit,
                kind: OptionKind::Range {
                    min: MIN_SAMPLES as f64,
                    max: MAX_SAMPLES as f64,
                    step: MIN_SAMPLES as f64,
                },
                value: OptionValue::Integer(self.settings.samples),
                enabled: true,
            },
        ]
    }

    fn set_option(&mut self, key: OptionKey, value: &OptionValue) -> Result<(), DriverError> {
        self.ensure_idle()?;
        match key {
            OptionKey::OperationMode if value.as_choice() == Some("stream") => {}
            OptionKey::Samplerate => {
                self.settings.samplerate = value
                    .as_integer()
                    .filter(|rate| SAMPLERATES.contains(rate))
                    .ok_or_else(|| {
                        DriverError::Localized(UiError::new("error.device.fx2lafw.samplerate"))
                    })?;
            }
            OptionKey::SampleLimit => {
                self.settings.samples = value
                    .as_integer()
                    .filter(|limit| {
                        (MIN_SAMPLES..=MAX_SAMPLES).contains(limit)
                            && limit.is_multiple_of(MIN_SAMPLES)
                    })
                    .ok_or_else(|| {
                        DriverError::Localized(
                            UiError::new("error.device.fx2lafw.sampleLimit")
                                .with("min", MIN_SAMPLES)
                                .with("max", MAX_SAMPLES)
                                .with("step", MIN_SAMPLES),
                        )
                    })?;
            }
            _ => {
                return Err(DriverError::Localized(UiError::new(
                    "error.device.fx2lafw.option",
                )));
            }
        }
        Ok(())
    }

    fn channel_count(&self) -> u16 {
        CHANNELS
    }

    /// Simple triggers, matched by the host, with up to 90 % of the capture before them.
    fn trigger_caps(&self) -> TriggerCaps {
        TriggerCaps {
            max_position: MAX_TRIGGER_POSITION,
            advanced: false,
            advanced_other_mode: false,
        }
    }

    fn enabled_channels(&self) -> Vec<ChannelIndex> {
        (0..CHANNELS)
            .filter(|&channel| self.settings.enabled >> channel & 1 != 0)
            .collect()
    }

    fn set_channel_enabled(
        &mut self,
        channel: ChannelIndex,
        enabled: bool,
    ) -> Result<(), DriverError> {
        self.ensure_idle()?;
        let bit = 1 << Self::channel(channel)?;
        if enabled {
            self.settings.enabled |= bit;
        } else {
            self.settings.enabled &= !bit;
        }
        Ok(())
    }

    fn start(
        &mut self,
        plan: CapturePlan,
        sink: Sender<Packet>,
    ) -> Result<Box<dyn Acquisition>, DriverError> {
        self.ensure_idle()?;
        let trigger = self.trigger(&plan)?;
        let channels: Vec<u8> = (0..CHANNELS as u8)
            .filter(|&channel| self.settings.enabled >> channel & 1 != 0)
            .collect();
        if channels.is_empty() {
            return Err(DriverError::Localized(UiError::new(
                "error.device.fx2lafw.noChannels",
            )));
        }
        debug_assert!(rate::start_command(self.settings.samplerate).is_some());
        debug_assert!(self.settings.samples.is_multiple_of(GROUP as u64));
        acquisition::start(
            &self.link,
            Plan {
                samplerate: self.settings.samplerate,
                samples: self.settings.samples,
                channels,
                trigger,
            },
            sink,
            self.busy.clone(),
        )
    }
}
