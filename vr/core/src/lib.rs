//! The conversation's logic, which the overlay links and the page runs as WebAssembly. It holds no clock, no thread and
//! no model runtime: each caller passes the time as a `Duration` since an origin of its own, runs the model a module asks
//! for, and hands back what it answered.
pub mod action;
pub mod conversation;
pub mod hub;
pub mod identity;
#[cfg(target_arch = "wasm32")]
mod page;
pub mod playback;
pub mod speaker;
pub mod spectrum;
pub mod turn;
pub mod viseme;
pub mod wake;

/// The rate the speech models hear at, in samples a second.
pub const RATE: usize = 16_000;

/// The root-mean-square of `window`.
pub fn level(window: &[f32]) -> f32 {
    (window.iter().map(|sample| sample * sample).sum::<f32>() / window.len().max(1) as f32).sqrt()
}

pub fn floats(bytes: &[u8]) -> impl Iterator<Item = f32> + '_ {
    bytes.chunks_exact(4).map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap()))
}
