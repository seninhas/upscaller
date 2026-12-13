//! The engine behind both front ends: the window app (`upscaler-gui`) and the command line
//! (`upscaler`).
//!
//! The flow is the same everywhere:
//! 1. [`tools::Tools::find`] finds FFmpeg, and what runs the AI method on this PC.
//! 2. [`gpu::detect`] names the graphics card and tests which NVENC encoders really work.
//! 3. [`media::Media::probe`] reads the chosen file.
//! 4. [`options::Offer::new`] works out what makes sense for that file on this card.
//! 5. [`job::run`] does the work, reporting [`job::Progress`] and stopping on cancel.

pub mod config;
pub mod estimate;
pub mod fetch;
pub mod gpu;
pub mod job;
pub mod media;
pub mod onnx;
pub mod options;
pub mod preview;
pub mod tools;
pub mod units;
pub mod watch;
