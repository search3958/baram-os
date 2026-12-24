//! # baram-lkpi
//!
//! A minimal **LinuxKPI-style compatibility shim** for BaramOS.
//!
//! The crate is `no_std` (+ `alloc`) and exports a stable `C ABI`
//! (`cabi` module) so a future Linux-style driver port (e1000 → WiFi → DRM)
//! can be compiled against a small, documented surface instead of the whole
//! kernel. Everything here is written from scratch against the *documented*
//! behaviour of the Linux kernel APIs (names and semantics only); no Linux
//! source, header, or derived code is included. See `docs/baram-lkpi.md` for
//! the GPL boundary policy and the driver bring-up plan.
//!
//! ## Core surface
//!
//! | Module | What it provides |
//! |---|---|
//! | [`mem`] | `kmalloc`/`kzalloc`/`kfree` with recorded sizes and safe double/invalid free handling |
//! | [`log`] | `printk` with a replaceable log hook and a small no-alloc ring buffer |
//! | [`sync`] | spinlock and mutex (atomic, minimal) |
//! | [`mmio`] | `ioremap`/`iounmap` + `ioread32`/`iowrite32` (and 8/16/64-bit) |
//! | [`dma`] | `dma_alloc_coherent`/`dma_free_coherent` with a hookable backend |
//! | [`pci`] | `pci_dev` / `pci_register_driver` registry, id matching, probe/remove |
//! | [`timer`] | tick-driven timer list |
//! | [`workqueue`] | deferred work queue drained by the kernel loop |
//! | [`net`] | `net_device` / `sk_buff` skeleton + loopback device |
//! | [`drm`] | 2D framebuffer / blit descriptors (`drm_fb_desc`, `drm_blit_desc`) |
//! | [`http`] | HTTP/1.1 request & response codec for loopback tests |
//! | [`cabi`] | C ABI exports (`baram_lkpi_*`) |
//!
//! ## Example flow (exercised by `tests/driver_probe.rs`)
//!
//! 1. A mock PCI device appears (`pci::add_device`).
//! 2. `pci_register_driver` matches the driver's id table and calls its
//!    `probe`.
//! 3. `probe` calls `kmalloc`, allocates and frees an `sk_buff`, and registers
//!    a DRM 2D blit descriptor.
//! 4. Stats confirm zero leaked bytes and the expected protocol counters.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod cabi;
pub mod dma;
#[cfg(feature = "http")]
pub mod http;
pub mod log;
pub mod mem;
pub mod mmio;
pub mod net;
pub mod pci;
pub mod sync;
pub mod timer;
pub mod workqueue;

pub mod drm;

pub use mem::KMemStats;
pub use pci::{PciDriver, PciDeviceId, PciError};

/// Serialises unit tests that share global registries (net/rx queue).
#[cfg(test)]
pub(crate) static TEST_LOCK: sync::SpinLock<()> = sync::SpinLock::new(());

/// Linux kernel errno-style result values used across the shim.
pub mod errno {
    pub const EINVAL: i32 = -22;
    pub const ENOMEM: i32 = -12;
    pub const ENODEV: i32 = -19;
    pub const EBUSY: i32 = -16;
    pub const EIO: i32 = -5;
    pub const ENOSYS: i32 = -38;
    pub const ENOBUFS: i32 = -105;
    pub const ENOTSUPP: i32 = -95;
    pub const EEXIST: i32 = -17;
}
