//! Frame generation: the vendored V3.5 library (`third_party/frame-gen-ritz`) behind safe Rust types.
//!
//! * [`Viewer`]: the library recorded on somebody else's Vulkan device (the client's wgpu device), for the watching side.
//! * [`Pacer`]: which real frames and which `t` to synthesise at each present tick (the library's `pacing.h`, Smoothness priority).
//! * [`Sender`]: a Vulkan device of its own that imports NV12 DMA-BUFs and runs only the motion search, giving a [`Field`] per frame pair.
//! * [`Field`]: the motion data that crosses the network, as plain data. The packet codec maps it one to one.
//!
//! Linux only: on every other target this crate is an empty library.
//!
//! # Rules that hold for everything here
//! * One queue. All command buffers a [`Viewer`] records into must be submitted to ONE queue in recording order (the library's internal buffers are
//!   ordered only by barriers inside them).
//! * Retirement. Before [`Viewer::resize`] or dropping a `Viewer`, every command buffer that used it must have finished executing.
//! * Image layout. Every image view handed to the library is `VK_IMAGE_LAYOUT_GENERAL` when the recorded work runs; `prev` / `curr` have SAMPLED usage,
//!   `out` has STORAGE usage; all are `R8G8B8A8_UNORM` (never `_SRGB`) views of the size the `Viewer` was created or resized to.
//! * Nothing here panics on a failure: errors are values ([`Error`]).
#![cfg_attr(not(target_os = "linux"), allow(unused))]

#[cfg(target_os = "linux")]
mod error;
#[cfg(target_os = "linux")]
mod exit;
#[cfg(target_os = "linux")]
mod ffi;
#[cfg(target_os = "linux")]
mod field;
#[cfg(target_os = "linux")]
mod pacer;
#[cfg(target_os = "linux")]
mod sender;
#[cfg(target_os = "linux")]
mod ui;
#[cfg(target_os = "linux")]
mod viewer;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod gpu;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod testutil;

#[cfg(target_os = "linux")]
pub use error::Error;
#[cfg(target_os = "linux")]
pub use exit::DriverWork;
#[cfg(target_os = "linux")]
pub use field::{Block, Camera, Field};
#[cfg(target_os = "linux")]
pub use pacer::{Decision, Pacer, PacerInputs, PacerMode, Report};
#[cfg(target_os = "linux")]
pub use sender::{DmabufNv12, DmabufPlane, GpuSelector, Sender, SenderConfig};
#[cfg(target_os = "linux")]
pub use ui::{UiSource, ui_stride};
#[cfg(target_os = "linux")]
pub use viewer::{Viewer, ViewerTimings};
