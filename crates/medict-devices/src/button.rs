use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// `"{vid:04x}:{pid:04x}:{serial|path}"`.
pub type DeviceId = String;

/// A logical dictation button. The string form (see `Display`/`FromStr`) is the
/// variant name and is what settings and TOML profiles store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum DictationButton {
    Record,
    Stop,
    Play,
    Rewind,
    FastForward,
    EndOfLetter,
    Insert,
    F1,
    F2,
    F3,
    F4,
    Trigger,
    Other(u8),
}

const NAMED: [(&str, DictationButton); 12] = [
    ("Record", DictationButton::Record),
    ("Stop", DictationButton::Stop),
    ("Play", DictationButton::Play),
    ("Rewind", DictationButton::Rewind),
    ("FastForward", DictationButton::FastForward),
    ("EndOfLetter", DictationButton::EndOfLetter),
    ("Insert", DictationButton::Insert),
    ("F1", DictationButton::F1),
    ("F2", DictationButton::F2),
    ("F3", DictationButton::F3),
    ("F4", DictationButton::F4),
    ("Trigger", DictationButton::Trigger),
];

impl fmt::Display for DictationButton {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let DictationButton::Other(n) = self {
            return write!(f, "Other({n})");
        }
        match NAMED.iter().find(|(_, b)| b == self) {
            Some((name, _)) => f.write_str(name),
            None => Err(fmt::Error),
        }
    }
}

impl FromStr for DictationButton {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some((_, b)) = NAMED.iter().find(|(name, _)| *name == s) {
            return Ok(*b);
        }
        if let Some(inner) = s.strip_prefix("Other(").and_then(|r| r.strip_suffix(')')) {
            return inner
                .trim()
                .parse::<u8>()
                .map(DictationButton::Other)
                .map_err(|e| format!("invalid Other index {inner:?}: {e}"));
        }
        Err(format!("unknown dictation button {s:?}"))
    }
}

impl TryFrom<String> for DictationButton {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl From<DictationButton> for String {
    fn from(b: DictationButton) -> String {
        b.to_string()
    }
}

/// Indicator state a device LED can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Led {
    Off,
    Record,
    Standby,
    Insert,
}

/// Identity of a connected device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: DeviceId,
    pub name: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent {
    Connected(DeviceInfo),
    Disconnected(DeviceId),
    Button {
        device: DeviceId,
        button: DictationButton,
        pressed: bool,
    },
    /// Only emitted in diagnostic mode.
    RawReport {
        device: DeviceId,
        bytes: Vec<u8>,
    },
}
