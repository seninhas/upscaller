//! Coordinates graphics memory (VRAM) between the app's heavy GPU users:
//! - Full video upscaling (`job::run`: NVENC / CUDA / TensorRT-RTX)
//! - Tiled AI picture upscaling (`onnx::KEPT`)
//! - AI video previews (`onnx::PREVIEW`)
//! - AI picture editing (`edit::SERVER`: ComfyUI holding ~11 GB for Qwen-Image-2.1)
//!
//! On a 16 GB RTX 5070 Ti, running a 4K TensorRT/NVENC job while ComfyUI still has Qwen-Image
//! loaded risks OOM or severe PCIe paging. Claiming a workload here unloads the competing
//! resident models before starting, without restarting ComfyUI's Python process.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    Idle,
    VideoUpscale,
    PictureAi,
    Edit,
}

static OWNER: Mutex<Workload> = Mutex::new(Workload::Idle);
static UPSCALE_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static EDIT_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Decisions made when switching from `current` to `next`. Pure so it can be unit-tested
/// without a GPU or ComfyUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub release_onnx: bool,
    pub free_comfy: bool,
}

pub fn transition(current: Workload, next: Workload) -> Transition {
    match (current, next) {
        (_, Workload::VideoUpscale) => Transition { release_onnx: true, free_comfy: true },
        (_, Workload::PictureAi) => Transition { release_onnx: false, free_comfy: true },
        (_, Workload::Edit) => Transition { release_onnx: true, free_comfy: false },
        (_, Workload::Idle) => Transition { release_onnx: false, free_comfy: false },
    }
}

/// Held for the duration of a video upscale so background AI previews stay out of its way.
pub struct UpscaleLease;

impl Drop for UpscaleLease {
    fn drop(&mut self) {
        if UPSCALE_ACTIVE.fetch_sub(1, Ordering::AcqRel) == 1
            && let Ok(mut owner) = OWNER.lock()
            && *owner == Workload::VideoUpscale
        {
            *owner = Workload::Idle;
        }
    }
}

/// Held while an AI edit runs in ComfyUI.
pub struct EditLease;

impl Drop for EditLease {
    fn drop(&mut self) {
        EDIT_ACTIVE.store(false, Ordering::Release);
    }
}

/// Prepares the card for a full video upscale job: releases cached ONNX sessions and asks
/// ComfyUI to unload its models from VRAM.
pub fn claim_video_upscale() -> UpscaleLease {
    let t = {
        let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
        let t = transition(*owner, Workload::VideoUpscale);
        *owner = Workload::VideoUpscale;
        t
    };
    UPSCALE_ACTIVE.fetch_add(1, Ordering::AcqRel);
    if t.release_onnx {
        crate::onnx::release_kept();
    }
    if t.free_comfy {
        crate::edit::free_vram();
    }
    UpscaleLease
}

/// Prepares the card for AI picture upscaling: asks ComfyUI to unload its models from VRAM
/// while keeping the cached ONNX tile session warm across batches of pictures.
pub fn claim_picture_ai() {
    let t = {
        let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
        let t = transition(*owner, Workload::PictureAi);
        *owner = Workload::PictureAi;
        t
    };
    if t.free_comfy {
        crate::edit::free_vram();
    }
}

/// Prepares the card for a ComfyUI AI edit: releases cached ONNX tile and preview sessions.
pub fn claim_edit() -> EditLease {
    let t = {
        let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
        let t = transition(*owner, Workload::Edit);
        *owner = Workload::Edit;
        t
    };
    EDIT_ACTIVE.store(true, Ordering::Release);
    if t.release_onnx {
        crate::onnx::release_kept();
    }
    EditLease
}

/// Whether a heavy video upscale or AI edit currently owns the GPU (used to defer automatic
/// background AI previews until the card is free).
pub fn is_busy() -> bool {
    UPSCALE_ACTIVE.load(Ordering::Acquire) > 0 || EDIT_ACTIVE.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_workloads_unloads_competing_models() {
        assert_eq!(transition(Workload::Edit, Workload::VideoUpscale), Transition { release_onnx: true, free_comfy: true });
        assert_eq!(transition(Workload::Edit, Workload::PictureAi), Transition { release_onnx: false, free_comfy: true });
        assert_eq!(transition(Workload::PictureAi, Workload::Edit), Transition { release_onnx: true, free_comfy: false });
        assert_eq!(transition(Workload::Idle, Workload::Edit), Transition { release_onnx: true, free_comfy: false });
    }

    #[test]
    fn upscale_lease_marks_gpu_busy_until_dropped() {
        assert!(!is_busy());
        {
            let _lease = claim_video_upscale();
            assert!(is_busy());
        }
        assert!(!is_busy());
    }
}
