//! The signal that the time is over.

use tokio::sync::watch;

/// Tells a tool that the run is out of time. A tool looks at it before each change it makes.
#[derive(Debug, Clone)]
pub struct AbortSignal(watch::Receiver<bool>);

impl AbortSignal {
    /// A signal and what sets it off. A run makes its own; this is for tests of tools.
    #[must_use]
    pub fn new() -> (Aborter, Self) {
        let (set, seen) = watch::channel(false);
        (Aborter(set), AbortSignal(seen))
    }

    /// Whether the time is over.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        *self.0.borrow()
    }

    /// Ends when the time is over, and never when the run ends before that.
    pub async fn aborted(&self) {
        let mut seen = self.0.clone();
        if seen.wait_for(|over| *over).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Sets off an [`AbortSignal`].
#[derive(Debug)]
pub struct Aborter(watch::Sender<bool>);

impl Aborter {
    /// Says that the time is over.
    pub fn abort(&self) {
        self.0.send_replace(true);
    }
}
