//! Shared by the UI integration test targets (`tests/<area>/main.rs`), which include it with
//! `#[path = "../common/mod.rs"] mod common;`: the [`support`] helpers and the GPU lock. Not every
//! target uses every helper.

pub mod support;

/// Tests that render pixels (`h.render()`) take this first, so only one wgpu device exists at a
/// time. Lavapipe crashes when another test creates its Vulkan instance meanwhile (segfault in
/// `vkCreateSampler` during a concurrent `vkCreateInstance`). On machines without a GPU, wgpu falls
/// back to Microsoft's WARP, whose ARM64 pixel-shader JIT crashes (access violation in
/// `d3d10warp!PixelJitProgram::ClassifyVars`) when two devices compile at once, as on GitHub's
/// Windows 11 ARM64 runner. Hold it for the whole test (declared before the harness, so it's
/// released after the device is dropped).
///
/// Both crashes are races between threads of one process, and so is the lock: it serializes the
/// tests of one target. That is all it needs to do. Plain `cargo test` runs the targets one after
/// another, and cargo-nextest gives every test a process of its own.
static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn gpu() -> std::sync::MutexGuard<'static, ()> {
    // A test that panicked while holding it leaves nothing to clean up.
    GPU.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
