use crate::{ButtonSpec, DeviceProfile, DictationButton};

/// Turns raw input reports into press/release transitions for one device.
///
/// Byte indexes follow the convention documented in [`crate::profile`].
#[derive(Debug, Clone)]
pub struct Decoder {
    specs: Vec<ButtonSpec>,
    pressed: Vec<bool>,
}

impl Decoder {
    pub fn new(profile: &DeviceProfile) -> Self {
        Self {
            specs: profile.buttons.clone(),
            pressed: vec![false; profile.buttons.len()],
        }
    }

    /// Feed one input report; returns only changes since the previous report
    /// (the first report is compared against "everything released"). A button
    /// whose byte lies beyond the end of `report` is skipped and keeps its state.
    pub fn feed(&mut self, report: &[u8]) -> Vec<(DictationButton, bool)> {
        let mut out = Vec::new();
        for (spec, state) in self.specs.iter().zip(self.pressed.iter_mut()) {
            let Some(byte) = report.get(spec.byte) else {
                continue;
            };
            let now = byte & spec.mask != 0;
            if now != *state {
                *state = now;
                out.push((spec.button, now));
            }
        }
        out
    }
}
