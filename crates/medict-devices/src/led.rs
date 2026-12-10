use serde::{Deserialize, Serialize};

/// Indicator state a device LED can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Led {
    Off,
    Record,
    Standby,
    Insert,
}
