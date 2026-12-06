//! Wayland drawing toolkit of the Victoria shell: layer surfaces with
//! fractional scale and viewporter, a double-buffered SHM canvas with partial
//! damage, on-demand font loading with a bounded glyph cache, and pointer
//! hit-testing.
//!
//! The Wayland stack (`wayland-client`, `wayland-protocols`, `calloop`) is used
//! exclusively through `smithay_client_toolkit::reexports`, so the dependency
//! graph holds exactly one copy of each.

pub mod input;
pub mod palette;
pub mod shm;
pub mod surface;
pub mod text;

pub use smithay_client_toolkit as sctk;
pub use tiny_skia;
