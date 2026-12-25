use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The time since this process first asked, which is what `voice_core` reckons in.
pub fn now() -> Duration {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed()
}
