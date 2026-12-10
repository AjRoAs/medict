//! Dictation microphone profiles and HID report decoding.
//!
//! Pure data + logic: no HID I/O lives here (the live monitor is a separate
//! layer). Devices are described by TOML profiles (`devices/*.toml`) and
//! [`Decoder`] turns raw input reports into button press/release transitions.

mod button;
mod decode;
mod profile;

pub use button::{DeviceEvent, DeviceId, DeviceInfo, DictationButton, Led};
pub use decode::Decoder;
pub use profile::{builtin_profiles, load_profiles, ButtonSpec, DeviceProfile, LedSpec};
