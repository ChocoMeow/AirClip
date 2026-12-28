//! Data-driven full-match detection from already-captured frames.
//! Supports per-game HUD pixel regions and/or Windows.Media.Ocr keyword rules configured in `games.toml`
//! (or the Settings UI), without opening any handle to the game process.

mod detector;
#[cfg(windows)]
mod ocr;
mod probe;
mod rule;
#[cfg(test)]
mod tests;

pub use detector::{Action, Detector};
#[cfg(test)]
pub use probe::health_bar_present;
pub use probe::Probe;
pub use rule::{MatchMode, MatchRule, Roi, SampleFrame};
