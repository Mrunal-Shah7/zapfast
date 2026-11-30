//! The core-only build's [`Waker`]: the embedding app says how to wake it.

use std::sync::Arc;

/// Wakes whoever reads the backend's events. Without a callback, waking does
/// nothing, as the desktop's does with no window.
#[derive(Clone, Default)]
pub struct Waker {
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Waker {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            wake: Some(Arc::new(wake)),
        }
    }

    pub fn wake(&self) {
        if let Some(wake) = &self.wake {
            wake();
        }
    }
}

impl std::fmt::Debug for Waker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Waker")
            .field("set", &self.wake.is_some())
            .finish()
    }
}
