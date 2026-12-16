//! Device profiles: data describing how to read a dictation microphone.
//!
//! # Byte-index convention
//!
//! `ButtonSpec::byte` indexes the buffer exactly as hidapi's `read()` returns
//! it. hidapi strips the report-ID byte for devices that use *unnumbered*
//! reports (all built-in devices do), and keeps it as byte 0 for devices with
//! numbered reports. So for the built-in profiles byte 0 is the first payload
//! byte. A profile for a numbered-report device must count the ID as byte 0.
//!
//! `LedSpec::report` is the buffer passed to hidapi's `write()`: the first
//! byte is the report ID (`0x00` for unnumbered reports), followed by the data.

use crate::{DictationButton, Led};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ButtonSpec {
    pub button: DictationButton,
    pub byte: usize,
    pub mask: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedSpec {
    pub led: Led,
    pub report: Vec<u8>,
    /// The device can't blink by itself: the monitor alternates this report
    /// with the `Off` one.
    #[serde(default)]
    pub blink: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub name: String,
    pub vendor_id: u16,
    #[serde(default)]
    pub product_ids: Vec<u16>,
    #[serde(default)]
    pub usage_page: Option<u16>,
    #[serde(default)]
    pub buttons: Vec<ButtonSpec>,
    #[serde(default)]
    pub leds: Vec<LedSpec>,
    /// `true` only once validated against real hardware.
    #[serde(default)]
    pub verified: bool,
}

const BUILTIN: [&str; 5] = [
    include_str!("../devices/speechmike-iii.toml"),
    include_str!("../devices/speechmike-premium.toml"),
    include_str!("../devices/speechone.toml"),
    include_str!("../devices/powermic-ii.toml"),
    include_str!("../devices/powermic-4.toml"),
];

/// Profiles shipped with the app. Panics only if an embedded file is invalid,
/// which the `builtin_profiles_parse` test rules out.
pub fn builtin_profiles() -> Vec<DeviceProfile> {
    BUILTIN
        .iter()
        .map(|src| toml::from_str(src).expect("embedded device profile must be valid TOML"))
        .collect()
}

/// Builtin profiles merged with the user's `*.toml` files in `dir`. A user
/// profile replaces any builtin (or earlier user) entry with the same VID+PID.
/// Invalid files are skipped and returned as `(path, error)`; a missing
/// directory is not an error.
pub fn load_profiles(dir: &Path) -> (Vec<DeviceProfile>, Vec<(PathBuf, String)>) {
    let mut profiles = builtin_profiles();
    let mut errors = Vec::new();

    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("toml"))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();

    for path in files {
        let parsed = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|s| toml::from_str::<DeviceProfile>(&s).map_err(|e| e.to_string()));
        match parsed {
            Ok(user) => {
                for existing in &mut profiles {
                    if existing.vendor_id == user.vendor_id {
                        existing
                            .product_ids
                            .retain(|p| !user.product_ids.contains(p));
                    }
                }
                profiles.retain(|p| !p.product_ids.is_empty());
                profiles.push(user);
            }
            Err(e) => errors.push((path, e)),
        }
    }
    (profiles, errors)
}
