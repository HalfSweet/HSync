//! Discovery of external device firmware and demo capture files, and construction of the
//! shared [`DeviceManager`] across all supported analyzer families.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hsync_atklogic::AtkLogicDriver;
use hsync_demo::DemoDriver;
use hsync_driver::{DeviceManager, FirmwareDir};
use hsync_dslogic::DslogicDriver;
use hsync_fx2lafw::Fx2lafwDriver;
use hsync_pxlogic::PxlogicDriver;
use hsync_slogic::SlogicDriver;
use serde::Serialize;

/// Sentinel firmware files checked by `doctor` to determine per-family readiness.
const DSLOGIC_MARKERS: &[&str] = &[
    "DSLogic.fw",
    "DSLogicPro.fw",
    "DSLogic33.bin",
    "DSLogic50.bin",
    "DSLogicBasic.bin",
    "DSLogicPlus.bin",
    "DSLogicPlus-pgl12.bin",
    "DSLogicPlus-pgl12-2.bin",
    "DSLogicPro.bin",
    "DSLogicU2Basic.bin",
    "DSLogicU2Basic-pgl12.bin",
    "DSLogicU2Basic-pgl12-2.bin",
    "DSLogicU2Pro16.bin",
    "DSLogicU3Pro16.bin",
    "DSLogicU3Pro32.bin",
];
const PXLOGIC_MARKERS: &[&str] = &["SCI_LOGIC.bin", "hspi_ddr.bin", "hspi_ddr_RST.bin"];

/// Resolved resource locations used by the CLI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resources {
    pub firmware_dir: Option<PathBuf>,
    pub demo_file: Option<PathBuf>,
}

/// Readiness status of firmware for each hardware family.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FirmwareReadiness {
    pub dslogic: bool,
    pub pxlogic: bool,
    pub atklogic: bool,
    pub slogic: bool,
    /// Whether `fx2lafw-saleae-logic.fw` is in the firmware directory or where sigrok installs it.
    pub fx2lafw: bool,
    pub demo: bool,
    pub missing_files: Vec<String>,
}

impl Resources {
    /// Resolves firmware directory and demo capture path using CLI overrides, environment
    /// variables, standard installed bundle locations, and the development source tree.
    pub fn discover(firmware_override: Option<&str>, demo_override: Option<&str>) -> Self {
        let firmware_dir = discover_firmware_dir(firmware_override);
        let demo_file = discover_demo_file(demo_override, firmware_dir.as_deref());
        Self {
            firmware_dir,
            demo_file,
        }
    }

    /// Builds a [`DeviceManager`] registering Demo, DSLogic, ATK-Logic, PX-Logic, SLogic and
    /// fx2lafw.
    pub fn device_manager(&self) -> DeviceManager {
        let firmware = self
            .firmware_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("firmware"));
        DeviceManager::new(vec![
            Arc::new(DemoDriver::new(self.demo_file.clone())),
            Arc::new(DslogicDriver::new(FirmwareDir(firmware.clone()))),
            Arc::new(AtkLogicDriver::new()),
            Arc::new(PxlogicDriver::new(FirmwareDir(firmware.clone()))),
            Arc::new(SlogicDriver::new()),
            Arc::new(Fx2lafwDriver::new(FirmwareDir(firmware))),
        ])
    }

    /// Inspects which hardware families have their required host-side firmware files present.
    pub fn readiness(&self) -> FirmwareReadiness {
        let mut missing = Vec::new();
        let mut dslogic = true;
        for &name in DSLOGIC_MARKERS {
            let ok = self
                .firmware_dir
                .as_ref()
                .is_some_and(|dir| dir.join(name).is_file());
            if !ok {
                dslogic = false;
                missing.push(name.to_owned());
            }
        }
        let mut pxlogic = true;
        for &name in PXLOGIC_MARKERS {
            let ok = self
                .firmware_dir
                .as_ref()
                .is_some_and(|dir| dir.join(name).is_file());
            if !ok {
                pxlogic = false;
                missing.push(name.to_owned());
            }
        }
        let demo = self.demo_file.as_ref().is_some_and(|path| path.is_file());
        FirmwareReadiness {
            dslogic,
            pxlogic,
            // ATK-Logic and SLogic run on-device firmware and need no host-side files.
            atklogic: true,
            slogic: true,
            fx2lafw: self.fx2lafw_firmware().is_some(),
            demo,
            missing_files: missing,
        }
    }
}

impl Resources {
    /// Where the fx2lafw firmware would be read from.
    pub fn fx2lafw_firmware(&self) -> Option<PathBuf> {
        let dir = self
            .firmware_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("firmware"));
        Fx2lafwDriver::new(FirmwareDir(dir)).firmware_path()
    }
}

fn candidate_resource_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        roots.push(dir.to_path_buf());
        roots.push(dir.join("resources"));
        // macOS app bundle: HSync.app/Contents/MacOS/hsync-cli -> ../Resources
        if let Some(parent) = dir.parent() {
            roots.push(parent.join("Resources"));
            roots.push(parent.join("lib").join("HSync"));
            roots.push(parent.join("lib").join("hsync"));
            roots.push(parent.join("share").join("hsync"));
        }
    }
    if cfg!(target_os = "macos") {
        roots.push(PathBuf::from("/Applications/HSync.app/Contents/Resources"));
        if let Ok(home) = std::env::var("HOME") {
            roots.push(
                PathBuf::from(home)
                    .join("Applications")
                    .join("HSync.app")
                    .join("Contents")
                    .join("Resources"),
            );
        }
    } else if cfg!(target_os = "linux") {
        roots.push(PathBuf::from("/usr/lib/HSync"));
        roots.push(PathBuf::from("/usr/lib/hsync"));
        roots.push(PathBuf::from("/usr/share/hsync"));
    } else if cfg!(target_os = "windows")
        && let Ok(local) = std::env::var("LOCALAPPDATA")
    {
        roots.push(PathBuf::from(local).join("HSync"));
    }
    // Development workspace checkout fallback.
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.join("src-tauri").join("resources"));
    }
    let manifest_resources = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("src-tauri")
        .join("resources");
    roots.push(manifest_resources);
    roots
}

fn discover_firmware_dir(override_dir: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = override_dir {
        let dir = PathBuf::from(path);
        return Some(dir);
    }
    if let Ok(env_path) = std::env::var("HSYNC_FIRMWARE_DIR")
        && !env_path.trim().is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    for root in candidate_resource_roots() {
        let candidate = root.join("firmware");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

fn discover_demo_file(override_file: Option<&str>, firmware_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = override_file {
        return Some(PathBuf::from(path));
    }
    if let Ok(env_path) = std::env::var("HSYNC_DEMO_FILE")
        && !env_path.trim().is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    if let Some(fw) = firmware_dir
        && let Some(parent) = fw.parent()
    {
        let sibling = parent.join("demo").join("protocol.dsl");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    for root in candidate_resource_roots() {
        let candidate = root.join("demo").join("protocol.dsl");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
