//! Dictation microphone profiles and HID report decoding.
//!
//! Pure data + logic: no HID I/O lives here (the live monitor is a separate
//! layer). Devices are described by TOML profiles (`devices/*.toml`) and
//! [`Decoder`] turns raw input reports into button press/release transitions.

mod button;
mod decode;
mod led;
mod monitor;
mod profile;

pub use button::{DeviceEvent, DeviceId, DeviceInfo, DictationButton};
pub use decode::Decoder;
pub use led::Led;
pub use monitor::{DeviceMonitor, HidApiBackend, HidBackend, HidHandle, RawDevice};
pub use profile::{builtin_profiles, load_profiles, ButtonSpec, DeviceProfile, LedSpec};
