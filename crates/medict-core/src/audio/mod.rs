//! Microphone capture, voice activity detection and long-form chunking.

pub mod manager;
pub mod playback;
pub mod stream_router;
pub mod toolkit;

pub use manager::{
    create_detector, create_smoothed_detector, list_input_devices, recording_notice_code,
    AudioDevice, AudioRecordingManager, RecordingReadiness, RecordingState, VadBackend,
    DEFAULT_VAD_BACKEND,
};
pub use stream_router::StreamRouter;
