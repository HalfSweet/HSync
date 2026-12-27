//! Where the fx2lafw firmware is found: HSync's own firmware directory first, then where
//! sigrok installs `sigrok-firmware-fx2lafw`, so that `hsync-cli` run without HSync's firmware
//! directory still finds it on a system with sigrok's firmware.

use std::ffi::OsString;
use std::path::PathBuf;

use hsync_driver::{DriverError, FirmwareDir};

use crate::protocol::FIRMWARE_FILE;

/// The directories sigrok's firmware is installed in, in the order they are searched:
/// `sigrok-firmware` under the XDG data home and under each XDG data directory, which
/// default to `~/.local/share` and `/usr/local/share:/usr/share` (on NixOS the data
/// directories hold `/run/current-system/sw/share`). `env` reads an environment variable.
pub fn sigrok_dirs(env: impl Fn(&str) -> Option<OsString>) -> Vec<FirmwareDir> {
    let present = |name: &str| env(name).filter(|value| !value.is_empty());
    let mut roots = Vec::new();
    if let Some(home) = present("XDG_DATA_HOME") {
        roots.push(PathBuf::from(home));
    } else if let Some(home) = present("HOME") {
        roots.push(PathBuf::from(home).join(".local/share"));
    }
    let data_dirs =
        present("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    roots.extend(std::env::split_paths(&data_dirs));
    if cfg!(target_os = "macos") {
        roots.push(PathBuf::from("/opt/homebrew/share"));
    }
    let mut dirs: Vec<FirmwareDir> = Vec::new();
    for root in roots {
        let dir = root.join("sigrok-firmware");
        if !dirs.iter().any(|known| known.0 == dir) {
            dirs.push(FirmwareDir(dir));
        }
    }
    dirs
}

/// Reads [`FIRMWARE_FILE`] from the first of `dirs` that has it.
pub fn load(dirs: &[FirmwareDir]) -> Result<Vec<u8>, DriverError> {
    for dir in dirs {
        let path = dir.0.join(FIRMWARE_FILE);
        if path.is_file() {
            log::info!("loading the fx2lafw firmware from {}", path.display());
            return dir.load(FIRMWARE_FILE);
        }
    }
    log::warn!(
        "{FIRMWARE_FILE} is in none of {:?}",
        dirs.iter().map(|dir| &dir.0).collect::<Vec<_>>()
    );
    Err(DriverError::FirmwareMissing(FIRMWARE_FILE.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(vars: &[(&str, &str)]) -> Vec<PathBuf> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        sigrok_dirs(|name| {
            vars.iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.clone())
        })
        .into_iter()
        .map(|dir| dir.0)
        .filter(|dir| !dir.starts_with("/opt/homebrew"))
        .collect()
    }

    #[test]
    fn searches_the_xdg_data_home_then_the_data_dirs() {
        assert_eq!(
            dirs(&[
                ("HOME", "/home/u"),
                ("XDG_DATA_DIRS", "/run/current-system/sw/share:/usr/share"),
            ]),
            [
                "/home/u/.local/share/sigrok-firmware",
                "/run/current-system/sw/share/sigrok-firmware",
                "/usr/share/sigrok-firmware",
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            dirs(&[("XDG_DATA_HOME", "/data"), ("HOME", "/home/u")])[0],
            PathBuf::from("/data/sigrok-firmware")
        );
    }

    #[test]
    fn falls_back_to_the_xdg_defaults_and_lists_each_directory_once() {
        assert_eq!(
            dirs(&[("XDG_DATA_DIRS", ""), ("XDG_DATA_HOME", "/usr/share")]),
            [
                "/usr/share/sigrok-firmware",
                "/usr/local/share/sigrok-firmware"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn reports_the_firmware_missing_when_no_directory_has_it() {
        let dirs = [FirmwareDir(PathBuf::from("/nonexistent/hsync-fx2lafw"))];
        assert!(matches!(
            load(&dirs),
            Err(DriverError::FirmwareMissing(name)) if name == FIRMWARE_FILE
        ));
    }
}
