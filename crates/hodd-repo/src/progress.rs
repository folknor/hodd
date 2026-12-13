//! Progress reporting inherited from rustic. hodd shows no progress: the only
//! implementation logs titles at `debug!`. Backup diagnostics do not travel here; they go
//! through [`crate::BackupDiagnostics`].

use std::sync::Arc;

use log::debug;

/// A progress used to indicate/update the status of something which is being processed
#[derive(Debug, Clone)]
pub struct Progress(Arc<dyn RusticProgress>);

impl Progress {
    /// Create a new `Progress` from a suitable trait implementation
    pub fn new<P: RusticProgress>(p: P) -> Self {
        Self(Arc::new(p))
    }

    /// Set total length for this progress
    pub fn set_length(&self, len: u64) {
        self.0.set_length(len);
    }

    /// Set title for this progress
    pub fn set_title(&self, title: &str) {
        self.0.set_title(title);
    }

    /// Advance progress by given increment
    pub fn inc(&self, inc: u64) {
        self.0.inc(inc);
    }

    /// Finish the progress
    pub fn finish(&self) {
        self.0.finish();
    }
}

/// Trait to report progress information for any rustic action which supports that.
pub trait RusticProgress: Send + Sync + 'static + std::fmt::Debug {
    /// Set total length for this progress
    fn set_length(&self, len: u64);

    /// Set title for this progress
    fn set_title(&self, title: &str);

    /// Advance progress by given increment
    fn inc(&self, inc: u64);

    /// Finish the progress
    fn finish(&self);
}

/// Trait to start progress information for any rustic action which supports that.
pub trait ProgressBars: std::fmt::Debug + Send + Sync + 'static {
    /// Start a new progress titled `prefix`.
    fn progress(&self, prefix: &str) -> Progress;
}

/// A dummy struct which shows no progress but only logs titles and end of a progress.
#[derive(Clone, Copy, Debug)]
pub struct NoProgress;

impl RusticProgress for NoProgress {
    fn set_length(&self, _len: u64) {}
    fn set_title(&self, title: &str) {
        debug!("{title}");
    }
    fn inc(&self, _inc: u64) {}
    fn finish(&self) {}
}

/// Don't show progress bars, only log rudimentary progress information.
#[derive(Clone, Copy, Debug)]
pub struct NoProgressBars;

impl ProgressBars for NoProgressBars {
    fn progress(&self, prefix: &str) -> Progress {
        if !prefix.is_empty() {
            debug!("{prefix}");
        }
        Progress::new(NoProgress)
    }
}
