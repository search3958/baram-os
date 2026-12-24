//! C ABI exports for LinuxKPI-style drivers (`baram_lkpi_*`).
//!
//! Every function is `#[no_mangle] extern "C"` so a compiled C/asm driver
//! object or another Rust crate can link against the shim. The integration
//! test `tests/c_abi.rs` declares these symbols in an `extern "C"` block to
//! prove the names and calling convention are exported.

use crate::dma;
use crate::drm::{self, DrmBlitDesc, DrmDevice, DrmFbDesc};
use crate::log::{self, PrintkHook};
use crate::mem;
use crate::mmio;
use crate::net::{self, NetDevice, NetXmitFn, SkBuff};
use crate::pci::{self, PciDevice, PciDriver};
use crate::sync::{self, RawMutex, RawSpinLock};
use crate::timer::{self, Timer, TimerCallback};
use crate::workqueue::{self, Work, WorkFunc};
use core::ffi::{c_char, c_int, c_void};
use core::ptr;

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn baram_lkpi_kmalloc(size: usize) -> *mut u8 {
    mem::kmalloc(size)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_kzalloc(size: usize) -> *mut u8 {
    mem::kzalloc(size)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_kfree(ptr: *mut u8) -> bool {
    mem::kfree(ptr)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_krealloc(ptr: *mut u8, new_size: usize) -> *mut u8 {
    mem::krealloc(ptr, new_size)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_ksize(ptr: *const u8) -> usize {
    mem::ksize(ptr).unwrap_or(0)
}

/// Copy the allocator statistics into `out`. Returns false for a null out.
#[no_mangle]
pub extern "C" fn baram_lkpi_mem_stats(out: *mut mem::KMemStats) -> bool {
    if out.is_null() {
        return false;
    }
    unsafe {
        *out = mem::stats();
    }
    true
}

// ---------------------------------------------------------------------------
// printk
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn baram_lkpi_printk(ptr: *const u8, len: usize) -> bool {
    if ptr.is_null() {
        return false;
    }
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    let text = core::str::from_utf8(bytes).unwrap_or("<non-utf8 printk>");
    log::printk_str(text);
    true
}

static mut C_PRINTK_HOOK: Option<extern "C" fn(*const u8, usize)> = None;

fn c_printk_bridge(s: &str) {
    let hook = unsafe { C_PRINTK_HOOK };
    if let Some(hook) = hook {
        hook(s.as_ptr(), s.len());
    }
}

/// Register a C log hook (`void hook(const uint8_t *msg, size_t len)`).
/// Passing NULL clears the hook.
#[no_mangle]
pub extern "C" fn baram_lkpi_register_printk_hook(
    hook: Option<extern "C" fn(*const u8, usize)>,
) -> bool {
    unsafe {
        C_PRINTK_HOOK = hook;
    }
    if hook.is_some() {
        let previous: Option<PrintkHook> = log::register_printk_hook(Some(c_printk_bridge));
        previous.is_some()
    } else {
        let _ = log::register_printk_hook(None);
        false
    }
}

// ---------------------------------------------------------------------------
// Locks
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn baram_lkpi_spinlock_init(lock: *mut RawSpinLock) {
    unsafe { sync::raw_spin_lock_init(lock) };
}

#[no_mangle]
pub extern "C" fn baram_lkpi_spin_lock(lock: *mut RawSpinLock) {
    unsafe { sync::raw_spin_lock(lock) };
}

#[no_mangle]
pub extern "C" fn baram_lkpi_spin_unlock(lock: *mut RawSpinLock) {
    unsafe { sync::raw_spin_unlock(lock) };
}

#[no_mangle]
pub extern "C" fn baram_lkpi_mutex_init(mutex: *mut RawMutex) {
    unsafe { sync::raw_mutex_init(mutex) };
}

#[no_mangle]
pub extern "C" fn baram_lkpi_mutex_lock(mutex: *mut RawMutex, owner: u64) {
    unsafe { sync::raw_mutex_lock(mutex, owner) };
}

#[no_mangle]
pub extern "C" fn baram_lkpi_mutex_unlock(mutex: *mut RawMutex) {
    unsafe { sync::raw_mutex_unlock(mutex) };
}

// ---------------------------------------------------------------------------
// MMIO
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn baram_lkpi_ioremap(phys: usize, size: usize) -> *mut u8 {
    mmio::ioremap(phys, size)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_iounmap(virt: *mut u8) -> bool {
    mmio::iounmap(virt)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_ioread8(addr: *const u8) -> u8 {
    unsafe { mmio::ioread8(addr) }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_ioread16(addr: *const u16) -> u16 {
    unsafe { mmio::ioread16(addr) }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_ioread32(addr: *const u32) -> u32 {
    unsafe { mmio::ioread32(addr) }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_iowrite8(addr: *mut u8, value: u8) {
    unsafe { mmio::iowrite8(addr, value) }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_iowrite16(addr: *mut u16, value: u16) {
    unsafe { mmio::iowrite16(addr, value) }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_iowrite32(addr: *mut u32, value: u32) {
    unsafe { mmio::iowrite32(addr, value) }
}

// ---------------------------------------------------------------------------
// DMA
// ---------------------------------------------------------------------------

/// Allocate a coherent buffer; the DMA address is stored in `dma_out`.
#[no_mangle]
pub extern "C" fn baram_lkpi_dma_alloc_coherent(
    dev: *mut PciDevice,
    size: usize,
    dma_out: *mut u64,
) -> *mut u8 {
    let (cpu, dma) = dma::dma_alloc_coherent(dev, size);
    if !dma_out.is_null() {
        unsafe { *dma_out = dma };
    }
    cpu
}

#[no_mangle]
pub extern "C" fn baram_lkpi_dma_free_coherent(
    dev: *mut PciDevice,
    cpu: *mut u8,
    dma: u64,
    size: usize,
) -> bool {
    dma::dma_free_coherent(dev, cpu, dma, size)
}

// ---------------------------------------------------------------------------
// PCI
// ---------------------------------------------------------------------------

/// Register a static C `pci_driver`; existing matching devices are probed.
/// Returns 0 on success or a negative errno.
#[no_mangle]
pub extern "C" fn baram_lkpi_pci_register_driver(driver: *const PciDriver) -> c_int {
    if driver.is_null() {
        return crate::errno::EINVAL;
    }
    // Drivers are expected to be static; the pointer is kept for the
    // lifetime of the registration.
    let driver: &'static PciDriver = unsafe { &*driver };
    match pci::register_driver(driver) {
        Ok(()) => 0,
        Err(pci::PciError::AlreadyRegistered) => crate::errno::EEXIST,
        Err(pci::PciError::TableFull) => crate::errno::ENOMEM,
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_pci_unregister_driver(name: *const c_char) -> bool {
    if name.is_null() {
        return false;
    }
    let name = unsafe { core::ffi::CStr::from_ptr(name) }
        .to_str()
        .unwrap_or("");
    pci::unregister_driver(name)
}

/// Add a device described by a caller-filled `PciDevice` (copied by value).
#[no_mangle]
pub extern "C" fn baram_lkpi_pci_add_device(dev: *mut PciDevice) -> *mut PciDevice {
    if dev.is_null() {
        return ptr::null_mut();
    }
    let copy = unsafe { ptr::read(dev) };
    match pci::add_device(copy) {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_pci_remove_device(dev: *mut PciDevice) -> bool {
    pci::remove_device(dev)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_pci_enable_device(dev: *mut PciDevice) -> c_int {
    pci::pci_enable_device(dev)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_pci_read_config32(dev: *const PciDevice, offset: u8) -> u32 {
    if dev.is_null() {
        return 0xFFFF_FFFF;
    }
    pci::pci_read_config32(unsafe { &*dev }, offset)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_pci_write_config32(dev: *mut PciDevice, offset: u8, value: u32) {
    if dev.is_null() {
        return;
    }
    pci::pci_write_config32(unsafe { &*dev }, offset, value);
}

// ---------------------------------------------------------------------------
// Timer / workqueue
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn baram_lkpi_timer_init(
    timer: *mut Timer,
    callback: TimerCallback,
    data: *mut c_void,
) {
    if timer.is_null() {
        return;
    }
    timer::timer_init(unsafe { &mut *timer }, callback, data);
}

#[no_mangle]
pub extern "C" fn baram_lkpi_timer_set(
    timer: *mut Timer,
    expires_ns: u64,
    period_ns: u64,
) -> bool {
    if timer.is_null() {
        return false;
    }
    timer::timer_set(unsafe { &mut *timer }, expires_ns, period_ns);
    true
}

#[no_mangle]
pub extern "C" fn baram_lkpi_timer_cancel(timer: *mut Timer) {
    if !timer.is_null() {
        timer::timer_cancel(unsafe { &mut *timer });
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_timer_tick(now_ns: u64) -> usize {
    timer::timer_tick(now_ns)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_work_init(work: *mut Work, func: WorkFunc, data: *mut c_void) {
    if work.is_null() {
        return;
    }
    workqueue::init_work(unsafe { &mut *work }, func, data);
}

#[no_mangle]
pub extern "C" fn baram_lkpi_schedule_work(work: *const Work) -> bool {
    if work.is_null() {
        return false;
    }
    workqueue::schedule_work(unsafe { &*work })
}

#[no_mangle]
pub extern "C" fn baram_lkpi_run_pending_work() -> usize {
    workqueue::run_pending_work()
}

// ---------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------

/// Allocate an empty `sk_buff`; release with `baram_lkpi_skb_free`.
#[no_mangle]
pub extern "C" fn baram_lkpi_skb_alloc(size: usize) -> *mut SkBuff {
    match SkBuff::alloc(size) {
        Some(skb) => alloc::boxed::Box::into_raw(alloc::boxed::Box::new(skb)),
        None => ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_skb_put_data(skb: *mut SkBuff, data: *const u8, len: usize) -> bool {
    if skb.is_null() || (data.is_null() && len != 0) {
        return false;
    }
    let bytes = if len == 0 {
        &[][..]
    } else {
        unsafe { core::slice::from_raw_parts(data, len) }
    };
    unsafe { (*skb).put_data(bytes) }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_skb_len(skb: *const SkBuff) -> usize {
    if skb.is_null() {
        0
    } else {
        unsafe { (*skb).len() }
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_skb_data(skb: *const SkBuff) -> *const u8 {
    if skb.is_null() {
        ptr::null()
    } else {
        unsafe { (*skb).data().as_ptr() }
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_skb_free(skb: *mut SkBuff) {
    if !skb.is_null() {
        unsafe { drop(alloc::boxed::Box::from_raw(skb)) };
    }
}

/// Register a network device from C. `xmit` may be NULL for a receive-only
/// interface. Returns the new device or NULL.
#[no_mangle]
pub extern "C" fn baram_lkpi_netdev_register(
    name: *const c_char,
    mtu: u32,
    xmit: Option<NetXmitFn>,
) -> *mut NetDevice {
    let dev = net::device_from_c_name(name, mtu, xmit);
    match net::register_netdev(dev) {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_netdev_loopback() -> *mut NetDevice {
    match net::create_loopback() {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_netdev_unregister(dev: *mut NetDevice) -> bool {
    net::unregister_netdev(dev)
}

/// Transmit an `sk_buff` allocated by `baram_lkpi_skb_alloc`. Ownership of
/// the buffer passes to the device (as with Linux `dev_queue_xmit`).
#[no_mangle]
pub extern "C" fn baram_lkpi_netdev_xmit(dev: *mut NetDevice, skb: *mut SkBuff) -> c_int {
    if dev.is_null() || skb.is_null() {
        return crate::errno::EINVAL;
    }
    let owned = unsafe { alloc::boxed::Box::from_raw(skb) };
    net::dev_queue_xmit(dev, *owned)
}

/// Pop one received `sk_buff` (boxed, free with `baram_lkpi_skb_free`).
#[no_mangle]
pub extern "C" fn baram_lkpi_net_rx_pop(dev_id_out: *mut u32, skb_out: *mut *mut SkBuff) -> bool {
    if skb_out.is_null() {
        return false;
    }
    match net::net_rx_pop() {
        Some((dev_id, skb)) => {
            if !dev_id_out.is_null() {
                unsafe { *dev_id_out = dev_id };
            }
            unsafe {
                *skb_out = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(skb));
            }
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// DRM 2D
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn baram_lkpi_drm_register_device(dev: *mut DrmDevice) -> *mut DrmDevice {
    if dev.is_null() {
        return ptr::null_mut();
    }
    let copy = unsafe { ptr::read(dev) };
    match drm::register_device(copy) {
        Ok(p) => p,
        Err(_) => ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_drm_unregister_device(dev: *mut DrmDevice) -> bool {
    drm::unregister_device(dev)
}

#[no_mangle]
pub extern "C" fn baram_lkpi_drm_register_fb(dev: *mut DrmDevice, fb: *const DrmFbDesc) -> c_int {
    if dev.is_null() || fb.is_null() {
        return crate::errno::EINVAL;
    }
    match drm::drm_register_fb(dev, unsafe { *fb }) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_drm_submit_blit(
    dev: *mut DrmDevice,
    desc: *const DrmBlitDesc,
) -> c_int {
    if dev.is_null() || desc.is_null() {
        return crate::errno::EINVAL;
    }
    match drm::drm_submit_blit(dev, unsafe { &*desc }) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_drm_take_blit(dev: *mut DrmDevice, out: *mut DrmBlitDesc) -> bool {
    if out.is_null() {
        return false;
    }
    match drm::drm_take_blit(dev) {
        Some(desc) => {
            unsafe { *out = desc };
            true
        }
        None => false,
    }
}

#[no_mangle]
pub extern "C" fn baram_lkpi_drm_queued_blits() -> usize {
    drm::queued_blit_count()
}

#[no_mangle]
pub extern "C" fn baram_lkpi_drm_device_count() -> usize {
    drm::device_count()
}

#[no_mangle]
pub extern "C" fn baram_lkpi_pci_device_count() -> usize {
    pci::device_count()
}

#[no_mangle]
pub extern "C" fn baram_lkpi_netdev_count() -> usize {
    net::netdev_count()
}

/// Reference every exported C ABI entry point from Rust. Calling this (and
/// black-boxing the result) forces the linker to keep all `#[no_mangle]`
/// symbols even when a C object is the only caller.
pub fn keep_all_cabi_symbols_linked() -> usize {
    let mut count = 0usize;
    macro_rules! keep {
        ($($f:path),* $(,)?) => {
            $(
                let p: *const () = $f as *const ();
                core::hint::black_box(p);
                count += 1;
            )*
        };
    }
    keep!(
        baram_lkpi_kmalloc,
        baram_lkpi_kzalloc,
        baram_lkpi_kfree,
        baram_lkpi_krealloc,
        baram_lkpi_ksize,
        baram_lkpi_mem_stats,
        baram_lkpi_printk,
        baram_lkpi_register_printk_hook,
        baram_lkpi_spinlock_init,
        baram_lkpi_spin_lock,
        baram_lkpi_spin_unlock,
        baram_lkpi_mutex_init,
        baram_lkpi_mutex_lock,
        baram_lkpi_mutex_unlock,
        baram_lkpi_ioremap,
        baram_lkpi_iounmap,
        baram_lkpi_ioread8,
        baram_lkpi_ioread16,
        baram_lkpi_ioread32,
        baram_lkpi_iowrite8,
        baram_lkpi_iowrite16,
        baram_lkpi_iowrite32,
        baram_lkpi_dma_alloc_coherent,
        baram_lkpi_dma_free_coherent,
        baram_lkpi_pci_register_driver,
        baram_lkpi_pci_unregister_driver,
        baram_lkpi_pci_add_device,
        baram_lkpi_pci_remove_device,
        baram_lkpi_pci_enable_device,
        baram_lkpi_pci_read_config32,
        baram_lkpi_pci_write_config32,
        baram_lkpi_timer_init,
        baram_lkpi_timer_set,
        baram_lkpi_timer_cancel,
        baram_lkpi_timer_tick,
        baram_lkpi_work_init,
        baram_lkpi_schedule_work,
        baram_lkpi_run_pending_work,
        baram_lkpi_skb_alloc,
        baram_lkpi_skb_put_data,
        baram_lkpi_skb_len,
        baram_lkpi_skb_data,
        baram_lkpi_skb_free,
        baram_lkpi_netdev_register,
        baram_lkpi_netdev_loopback,
        baram_lkpi_netdev_unregister,
        baram_lkpi_netdev_xmit,
        baram_lkpi_net_rx_pop,
        baram_lkpi_drm_register_device,
        baram_lkpi_drm_unregister_device,
        baram_lkpi_drm_register_fb,
        baram_lkpi_drm_submit_blit,
        baram_lkpi_drm_take_blit,
        baram_lkpi_drm_queued_blits,
        baram_lkpi_drm_device_count,
        baram_lkpi_pci_device_count,
        baram_lkpi_netdev_count,
    );
    count
}
