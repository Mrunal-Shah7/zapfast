//! What the window and the backend both name. It lives outside `app` so that
//! the core-only build, which has no window, has it too.

use std::path::Path;

/// Messages loaded per page of a chat's history.
pub const PAGE: usize = 60;

/// What names a staged attachment. It is handed out when the attachment is
/// staged and never changes afterwards, so work that finishes later can say
/// which attachment it belongs to instead of which place in the strip it sat
/// in when the work started.
pub type AttachmentId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
/// A display-name mention selected in the composer and captured with a send.
pub struct ComposerMention {
    pub(crate) id: String,
    pub(crate) name: String,
}

/// Whether a file can go as a view-once photo: JPEG, PNG or WebP.
pub fn is_view_once_photo_file(path: &Path) -> bool {
    mime_guess2::from_path(path)
        .first_raw()
        .is_some_and(|mime| matches!(mime, "image/jpeg" | "image/png" | "image/webp"))
}
