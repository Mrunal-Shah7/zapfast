//! The core-only build's `app`: only what the backend and the model name
//! through it. The desktop build's `app` re-exports the same items.

pub use crate::shared::{AttachmentId, ComposerMention, PAGE};

/// Attachments are staged by the embedding app, not here.
pub enum Pending {}

impl Pending {
    pub fn is_view_once_photo_file(path: &std::path::Path) -> bool {
        crate::shared::is_view_once_photo_file(path)
    }
}
