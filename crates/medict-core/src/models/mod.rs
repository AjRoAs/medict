//! Model catalog, downloads and on-disk management.

pub mod catalog;
pub mod gguf_meta;
pub mod model;
pub mod model_capabilities;

pub use model::{DownloadProgress, ModelInfo, ModelManager};
