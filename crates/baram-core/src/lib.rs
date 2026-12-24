#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod color;
pub mod config;
pub mod key_event;
pub mod layer;
pub mod parallel;
pub mod screen;
pub mod subsystem;

pub use color::Color;
pub use key_event::KeyEvent;
pub use layer::LayerSystem;
#[cfg(any(feature = "uefi", feature = "esp32s3"))]
pub use screen::{FramebufferInfo, PixelFormat, Screen};
