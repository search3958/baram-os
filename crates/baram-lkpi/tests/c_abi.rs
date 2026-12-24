//! Mock C ABI round-trip test.
//!
//! The shim symbols are declared here in an `extern "C"` block (exactly as a
//! C driver would) and a mock driver written against only that C surface is
//! driven through the full lifecycle:
//!
//! `baram_lkpi_pci_add_device` → `baram_lkpi_pci_register_driver` → C probe
//! → `baram_lkpi_kmalloc` → `baram_lkpi_skb_alloc`/`put_data`/`free`
//! → `baram_lkpi_drm_register_fb` / `baram_lkpi_drm_submit_blit`
//! → `baram_lkpi_kfree` → stats.

use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

// ---- C ABI declarations (no Rust types from the crate: mirrors C headers) ----

#[repr(C)]
struct CPciId {
    vendor: u16,
    device: u16,
    class: u32,
    class_mask: u32,
    driver_data: usize,
}

#[repr(C)]
struct CPciDev {
    id: u32,
    bus: u8,
    slot: u8,
    func: u8,
    revision: u8,
    vendor_id: u16,
    device_id: u16,
    class_code: u32,
    irq: u32,
    bar_addr: [u64; 6],
    bar_size: [u64; 6],
    driver_name: *const c_char,
    probe_status: i32,
    driver_data: usize,
    drvdata: *mut c_void,
    command: u16,
}

#[repr(C)]
struct CPciDriver {
    name: *const c_char,
    ids: *const CPciId,
    id_count: usize,
    probe: Option<unsafe extern "C" fn(*mut CPciDev) -> c_int>,
    remove: Option<unsafe extern "C" fn(*mut CPciDev)>,
}

unsafe impl Sync for CPciDriver {}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CKMemStats {
    allocations: u64,
    frees: u64,
    live_bytes: u64,
    peak_bytes: u64,
    live_blocks: u64,
    invalid_frees: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CDrmFb {
    addr: u64,
    width: u16,
    height: u16,
    stride: u32,
    format: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CDrmBlit {
    src: CDrmFb,
    dst: CDrmFb,
    src_x: i16,
    src_y: i16,
    dst_x: i16,
    dst_y: i16,
    width: u16,
    height: u16,
    op: u32,
    color: u32,
}

#[repr(C)]
struct CDrmDevice {
    id: u32,
    name: [u8; 16],
    fb: CDrmFb,
    fb_valid: bool,
    software_blit: bool,
    blits_submitted: u64,
    blits_executed: u64,
    last_error: c_int,
}

extern "C" {
    fn baram_lkpi_kmalloc(size: usize) -> *mut u8;
    fn baram_lkpi_kfree(ptr: *mut u8) -> bool;
    fn baram_lkpi_mem_stats(out: *mut CKMemStats) -> bool;
    fn baram_lkpi_printk(ptr: *const u8, len: usize) -> bool;
    fn baram_lkpi_ioremap(phys: usize, size: usize) -> *mut u8;
    fn baram_lkpi_iounmap(virt: *mut u8) -> bool;
    fn baram_lkpi_iowrite32(addr: *mut u32, value: u32);
    fn baram_lkpi_ioread32(addr: *const u32) -> u32;
    fn baram_lkpi_skb_alloc(size: usize) -> *mut c_void;
    fn baram_lkpi_skb_put_data(skb: *mut c_void, data: *const u8, len: usize) -> bool;
    fn baram_lkpi_skb_len(skb: *const c_void) -> usize;
    fn baram_lkpi_skb_data(skb: *const c_void) -> *const u8;
    fn baram_lkpi_skb_free(skb: *mut c_void);
    fn baram_lkpi_netdev_loopback() -> *mut c_void;
    fn baram_lkpi_netdev_xmit(dev: *mut c_void, skb: *mut c_void) -> c_int;
    fn baram_lkpi_net_rx_pop(dev_id_out: *mut u32, skb_out: *mut *mut c_void) -> bool;
    fn baram_lkpi_pci_add_device(dev: *mut CPciDev) -> *mut CPciDev;
    fn baram_lkpi_pci_register_driver(driver: *const CPciDriver) -> c_int;
    fn baram_lkpi_drm_register_device(dev: *mut CDrmDevice) -> *mut CDrmDevice;
    fn baram_lkpi_drm_register_fb(dev: *mut CDrmDevice, fb: *const CDrmFb) -> c_int;
    fn baram_lkpi_drm_submit_blit(dev: *mut CDrmDevice, desc: *const CDrmBlit) -> c_int;
    fn baram_lkpi_drm_take_blit(dev: *mut CDrmDevice, out: *mut CDrmBlit) -> bool;
    fn baram_lkpi_drm_queued_blits() -> usize;
    fn baram_lkpi_pci_device_count() -> usize;
}

static TEST_LOCK: Mutex<()> = Mutex::new(());

static NAME: &[u8] = b"c-mock-driver\0";
static IDS: [CPciId; 1] = [CPciId {
    vendor: 0x8086,
    device: 0x100E,
    class: 0,
    class_mask: 0,
    driver_data: 0xC0DE,
}];
static DRIVER: CPciDriver = CPciDriver {
    name: NAME.as_ptr() as *const c_char,
    ids: IDS.as_ptr(),
    id_count: 1,
    probe: Some(c_probe),
    remove: None,
};

static PROBE_CALLS: AtomicU32 = AtomicU32::new(0);
static KMALLOC_MAGIC: AtomicUsize = AtomicUsize::new(0);
static SKB_LEN: AtomicUsize = AtomicUsize::new(0);
static DRM_DEV: AtomicUsize = AtomicUsize::new(0);
static DST: Mutex<[u32; 16 * 8]> = Mutex::new([0; 16 * 8]);

unsafe extern "C" fn c_probe(dev: *mut CPciDev) -> c_int {
    PROBE_CALLS.fetch_add(1, Ordering::SeqCst);
    if (*dev).driver_data != 0xC0DE {
        return -22;
    }
    // kmalloc + pattern
    let buf = baram_lkpi_kmalloc(128);
    if buf.is_null() {
        return -12;
    }
    for i in 0..16 {
        *buf.add(i * 8) = i as u8 * 5 + 1;
    }
    let mut sum = 0usize;
    for i in 0..16 {
        sum += *buf.add(i * 8) as usize;
    }
    KMALLOC_MAGIC.store(sum, Ordering::SeqCst);

    // sk_buff via C ABI
    let skb = baram_lkpi_skb_alloc(64);
    if skb.is_null() {
        return -12;
    }
    let msg = b"C-ABI skb payload";
    if !baram_lkpi_skb_put_data(skb, msg.as_ptr(), msg.len()) {
        return -105;
    }
    SKB_LEN.store(baram_lkpi_skb_len(skb), Ordering::SeqCst);
    let data = baram_lkpi_skb_data(skb);
    let slice = core::slice::from_raw_parts(data, msg.len());
    if slice != msg {
        return -5;
    }
    baram_lkpi_skb_free(skb);

    // DRM 2D descriptor via C ABI
    let drm_dev = DRM_DEV.load(Ordering::SeqCst) as *mut CDrmDevice;
    let dst_ptr = DST.lock().unwrap().as_mut_ptr() as u64;
    let fb = CDrmFb {
        addr: dst_ptr,
        width: 16,
        height: 8,
        stride: 16 * 4,
        format: 1,
    };
    if baram_lkpi_drm_register_fb(drm_dev, &fb) != 0 {
        return -22;
    }
    let blit = CDrmBlit {
        src: fb,
        dst: fb,
        src_x: 0,
        src_y: 0,
        dst_x: 1,
        dst_y: 2,
        width: 4,
        height: 3,
        op: 1, // fill
        color: 0xffaa5500,
    };
    if baram_lkpi_drm_submit_blit(drm_dev, &blit) != 0 {
        return -22;
    }
    if baram_lkpi_kfree(buf) {
        0
    } else {
        -5
    }
}

#[test]
fn c_abi_mock_driver_flow() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Keep every exported symbol in the link even though this test only
    // reaches them through the extern "C" declarations above.
    assert!(baram_lkpi::cabi::keep_all_cabi_symbols_linked() >= 50);

    // Register DRM device with software blit.
    let mut drm = CDrmDevice {
        id: 0,
        name: [0; 16],
        fb: CDrmFb::default(),
        fb_valid: false,
        software_blit: true,
        blits_submitted: 0,
        blits_executed: 0,
        last_error: 0,
    };
    drm.name[..6].copy_from_slice(b"c-drm\0");
    let drm_ptr = unsafe { baram_lkpi_drm_register_device(&mut drm) };
    assert!(!drm_ptr.is_null());
    DRM_DEV.store(drm_ptr as usize, Ordering::SeqCst);

    let mut stats_before = CKMemStats::default();
    assert!(unsafe { baram_lkpi_mem_stats(&mut stats_before) });

    // Add device first, then register driver (probe happens on registration).
    let mut dev = CPciDev {
        id: 0,
        bus: 0,
        slot: 3,
        func: 0,
        revision: 0,
        vendor_id: 0x8086,
        device_id: 0x100E,
        class_code: 0x02_00_00,
        irq: 9,
        bar_addr: [0; 6],
        bar_size: [0; 6],
        driver_name: core::ptr::null(),
        probe_status: 0,
        driver_data: 0,
        drvdata: core::ptr::null_mut(),
        command: 0,
    };
    let dev_ptr = unsafe { baram_lkpi_pci_add_device(&mut dev) };
    assert!(!dev_ptr.is_null());
    assert_eq!(unsafe { baram_lkpi_pci_device_count() }, 1);

    let rc = unsafe { baram_lkpi_pci_register_driver(&DRIVER) };
    assert_eq!(rc, 0);
    assert_eq!(PROBE_CALLS.load(Ordering::SeqCst), 1);
    let driver_name = unsafe { (*dev_ptr).driver_name };
    assert!(!driver_name.is_null());
    let bound = unsafe { core::ffi::CStr::from_ptr(driver_name) }
        .to_str()
        .unwrap();
    assert_eq!(bound, "c-mock-driver");
    assert_eq!(unsafe { (*dev_ptr).probe_status }, 0);

    // kmalloc pattern survived and was freed.
    let expected: usize = (0..16).map(|i| i * 5 + 1).sum();
    assert_eq!(KMALLOC_MAGIC.load(Ordering::SeqCst), expected);
    let mut stats_after = CKMemStats::default();
    assert!(unsafe { baram_lkpi_mem_stats(&mut stats_after) });
    assert_eq!(stats_after.live_blocks, stats_before.live_blocks);
    assert!(stats_after.allocations >= stats_before.allocations + 1);
    assert!(stats_after.frees >= stats_before.frees + 1);

    // sk_buff payload length
    assert_eq!(SKB_LEN.load(Ordering::SeqCst), b"C-ABI skb payload".len());

    // DRM blit queued + software execution happened.
    assert_eq!(unsafe { baram_lkpi_drm_queued_blits() }, 1);
    let mut out = CDrmBlit::default();
    assert!(unsafe { baram_lkpi_drm_take_blit(drm_ptr, &mut out) });
    assert_eq!(out.op, 1);
    assert_eq!(out.color, 0xffaa5500);
    {
        let dst = DST.lock().unwrap();
        assert_eq!(dst[2 * 16 + 1], 0xffaa5500);
        assert_eq!(dst[4 * 16 + 4], 0xffaa5500);
        assert_eq!(dst[0], 0);
    }

    // MMIO + printk + loopback via C ABI still work.
    let mut reg = 0u32;
    let mapped = unsafe { baram_lkpi_ioremap(&mut reg as *mut u32 as usize, 4) };
    assert!(!mapped.is_null());
    unsafe {
        baram_lkpi_iowrite32(mapped as *mut u32, 0x1234_5678);
        assert_eq!(baram_lkpi_ioread32(mapped as *const u32), 0x1234_5678);
        assert!(baram_lkpi_iounmap(mapped));
    }
    let msg = b"c-abi printk";
    assert!(unsafe { baram_lkpi_printk(msg.as_ptr(), msg.len()) });

    let lo = unsafe { baram_lkpi_netdev_loopback() };
    assert!(!lo.is_null());
    let skb = unsafe { baram_lkpi_skb_alloc(32) };
    assert!(!skb.is_null());
    let payload = b"loopback via c abi";
    assert!(unsafe { baram_lkpi_skb_put_data(skb, payload.as_ptr(), payload.len()) });
    assert_eq!(unsafe { baram_lkpi_netdev_xmit(lo, skb) }, 0);
    let mut dev_id = 0u32;
    let mut rx: *mut c_void = core::ptr::null_mut();
    assert!(unsafe { baram_lkpi_net_rx_pop(&mut dev_id, &mut rx) });
    assert!(!rx.is_null());
    assert_eq!(unsafe { baram_lkpi_skb_len(rx) }, payload.len());
    unsafe { baram_lkpi_skb_free(rx) };
}
