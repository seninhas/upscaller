//! The engine behind both front ends: the window app (`upscaler-gui`) and the command line
//! (`upscaler`).
//!
//! The flow is the same everywhere:
//! 1. [`tools::Tools::find`] finds FFmpeg, and what runs the AI method on this PC.
//! 2. [`gpu::detect`] names the graphics card and tests which NVENC encoders really work.
//! 3. [`media::Media::probe`] reads the chosen file.
//! 4. [`options::Offer::new`] works out what makes sense for that file on this card.
//! 5. [`job::run`] does the work, reporting [`job::Progress`] and stopping on cancel.

/// The app's name, in the window title and its folders under `%APPDATA%` and `%LOCALAPPDATA%`.
/// It was "Video Upscaler" before it did images; settings are still read from there once.
pub const APP_NAME: &str = "Upscaler";

pub mod animate;
pub mod chores;
pub mod client;
pub mod comfy;
pub mod config;
pub mod create;
pub mod edit;
pub mod estimate;
pub mod face;
pub mod fetch;
pub mod gallery_page;
pub mod ffmpeg;
pub mod follow;
pub mod gpu;
pub mod handover;
pub mod image;
pub mod ingest;
pub mod job;
pub mod library;
pub mod look;
pub mod make;
pub mod media;
pub mod models;
pub mod news;
pub mod notify;
pub mod onnx;
pub mod options;
pub mod picture;
pub mod power;
pub mod prefs;
pub mod preset;
pub mod preview;
pub mod queue;
pub mod report;
pub mod rewrite;
pub mod server;
pub mod share;
pub mod shell;
pub mod smooth;
pub mod studio;
pub mod tools;
pub mod track;
pub mod ui;
pub mod units;
pub mod upload;
pub mod video_edit;
pub mod vram;
pub mod wake;
pub mod watch;
