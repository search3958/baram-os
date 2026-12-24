//! End-to-end host test for the LinuxKPI-style driver lifecycle:
//!
//! `pci_register_driver` → id-table match → `probe` → `kmalloc` →
//! `sk_buff` allocate/free → DRM 2D descriptor registration.

use baram_lkpi::drm::{
    self, DrmBlitDesc, DrmDevice, DrmFbDesc, DRM_BLIT_FILL, DRM_FORMAT_XRGB8888,
};
use baram_lkpi::mem;
use baram_lkpi::net::SkBuff;
use baram_lkpi::pci::{self, PciDevice, PciDeviceId, PciDriver};
use core::ffi::c_int;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

static TEST_LOCK: Mutex<()> = Mutex::new(());

static DRIVER_NAME: &[u8] = b"baram-mock-e1000\0";
static DRIVER_NAME_STR: &str = "baram-mock-e1000";

static IDS: [PciDeviceId; 2] = [
    PciDeviceId::vendor_device(0x8086, 0x100E, 0x100), // e1000
    PciDeviceId::class(0x02_00_00, 0xFF_FF_00, 0x200), // any Ethernet controller
];

static DRIVER: PciDriver = PciDriver {
    name: DRIVER_NAME.as_ptr() as *const core::ffi::c_char,
    ids: IDS.as_ptr(),
    id_count: IDS.len(),
    probe: Some(mock_probe),
    remove: Some(mock_remove),
};

static PROBE_CALLS: AtomicU32 = AtomicU32::new(0);
static REMOVE_CALLS: AtomicU32 = AtomicU32::new(0);
static SEEN_DRIVER_DATA: AtomicUsize = AtomicUsize::new(0);
static SKB_CHECKSUM: AtomicU32 = AtomicU32::new(0);
static KMALLOC_VALUE: AtomicU32 = AtomicU32::new(0);

// Backing store for the software DRM framebuffers (host memory is stable).
static mut DST_FB: [u32; 16 * 8] = [0; 16 * 8];
static mut SRC_FB: [u32; 8 * 8] = [0; 8 * 8];
static DRM_DEV_PTR: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn mock_probe(dev: *mut PciDevice) -> c_int {
    PROBE_CALLS.fetch_add(1, Ordering::SeqCst);
    let dev_ref = &*dev;
    SEEN_DRIVER_DATA.store(dev_ref.driver_data, Ordering::SeqCst);

    // 1) kmalloc: write a pattern, read it back, keep it until the end.
    let buf = mem::kmalloc(256);
    if buf.is_null() {
        return -12; // ENOMEM
    }
    let words = buf as *mut u32;
    for i in 0..64 {
        *words.add(i) = (i as u32).wrapping_mul(7) + 3;
    }
    let mut check = 0u32;
    for i in 0..64 {
        check = check.wrapping_add(*words.add(i));
    }
    KMALLOC_VALUE.store(check, Ordering::SeqCst);
    if mem::ksize(buf) != Some(256) {
        return -5;
    }

    // 2) sk_buff: allocate, fill, inspect, free.
    let mut skb = match SkBuff::alloc(128) {
        Some(s) => s,
        None => return -12,
    };
    let frame = b"e1000 probe frame 0123456789";
    if !skb.reserve(16) || !skb.put_data(frame) {
        return -105; // ENOBUFS
    }
    let sum = skb
        .data()
        .iter()
        .fold(0u32, |acc, b| acc.wrapping_add(*b as u32));
    SKB_CHECKSUM.store(sum, Ordering::SeqCst);
    if skb.len() != frame.len() {
        return -5;
    }
    drop(skb); // frees the sk_buff buffer

    // 3) DRM 2D: register framebuffer, submit a fill blit descriptor.
    let drm_dev = DRM_DEV_PTR.load(Ordering::SeqCst) as *mut DrmDevice;
    if drm_dev.is_null() {
        return -19; // ENODEV
    }
    let dst_fb = DrmFbDesc {
        addr: &raw const DST_FB as *const u32 as u64,
        width: 16,
        height: 8,
        stride: 16 * 4,
        format: DRM_FORMAT_XRGB8888,
    };
    if drm::drm_register_fb(drm_dev, dst_fb).is_err() {
        return -22;
    }
    let desc = DrmBlitDesc {
        src: dst_fb,
        dst: dst_fb,
        src_x: 0,
        src_y: 0,
        dst_x: 2,
        dst_y: 1,
        width: 6,
        height: 4,
        op: DRM_BLIT_FILL,
        color: 0xff33_66cc,
    };
    if drm::drm_submit_blit(drm_dev, &desc).is_err() {
        return -22;
    }

    // 4) release the kmalloc buffer and verify the allocator accepts it.
    if !mem::kfree(buf) {
        return -5;
    }
    0
}

unsafe extern "C" fn mock_remove(_dev: *mut PciDevice) {
    REMOVE_CALLS.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn pci_probe_flow_allocates_skb_and_registers_drm_blit() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Tests share one process: start from a clean driver/counter state.
    let _ = pci::unregister_driver(DRIVER_NAME_STR);
    PROBE_CALLS.store(0, Ordering::SeqCst);
    REMOVE_CALLS.store(0, Ordering::SeqCst);

    // DRM device with software blit execution enabled.
    let mut drm_meta = DrmDevice::new("lkpi-mock-gpu", 16, 8);
    drm_meta.software_blit = true;
    let drm_dev = drm::register_device(drm_meta).expect("register drm device");
    DRM_DEV_PTR.store(drm_dev as usize, Ordering::SeqCst);
    unsafe {
        for (i, p) in SRC_FB.iter_mut().enumerate() {
            *p = 0xff00_0000 | i as u32;
        }
    }

    let mem_before = mem::stats();
    let blits_before = drm::queued_blit_count();

    // 1. Register the driver first (no devices yet).
    pci::register_driver(&DRIVER).expect("register driver");
    assert_eq!(PROBE_CALLS.load(Ordering::SeqCst), 0);

    // 2. A non-matching device does not probe.
    let mut other = PciDevice::new(0x10de, 0x1234, 0x03_00_00);
    other.bus = 0;
    other.slot = 1;
    let other_ptr = pci::add_device(other).expect("add other device");
    assert!(!unsafe { (*other_ptr).is_bound() });
    assert_eq!(PROBE_CALLS.load(Ordering::SeqCst), 0);

    // 3. The e1000 appears -> driver matches by vendor/device -> probe runs.
    let mut dev = PciDevice::new(0x8086, 0x100E, 0x02_00_00);
    dev.bus = 0;
    dev.slot = 2;
    dev.func = 0;
    dev.irq = 11;
    let dev_ptr = pci::add_device(dev).expect("add e1000");
    let dev_ref = unsafe { &*dev_ptr };
    assert_eq!(PROBE_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(dev_ref.bound_driver(), Some(DRIVER_NAME_STR));
    assert_eq!(dev_ref.probe_status, 0);
    assert_eq!(SEEN_DRIVER_DATA.load(Ordering::SeqCst), 0x100);
    assert_eq!(pci::device_count(), 2);

    // kmalloc was exercised inside probe and its buffer was freed.
    let expected_kmalloc: u32 = (0..64).map(|i| i * 7 + 3).sum();
    assert_eq!(KMALLOC_VALUE.load(Ordering::SeqCst), expected_kmalloc);
    let mem_after = mem::stats();
    assert_eq!(mem_after.live_blocks, mem_before.live_blocks);
    assert_eq!(mem_after.live_bytes, mem_before.live_bytes);
    assert!(mem_after.allocations > mem_before.allocations);
    assert!(mem_after.frees > mem_before.frees);

    // sk_buff checksum reflects the bytes put into the buffer.
    let expected_checksum = b"e1000 probe frame 0123456789"
        .iter()
        .fold(0u32, |acc, b| acc.wrapping_add(*b as u32));
    assert_eq!(SKB_CHECKSUM.load(Ordering::SeqCst), expected_checksum);

    // DRM 2D descriptor was registered and produced a visible fill.
    assert_eq!(drm::queued_blit_count(), blits_before + 1);
    assert_eq!(unsafe { (*drm_dev).blits_submitted }, 1);
    assert_eq!(unsafe { (*drm_dev).blits_executed }, 1);
    assert_eq!(unsafe { DST_FB[1 * 16 + 2] }, 0xff33_66cc);
    assert_eq!(unsafe { DST_FB[4 * 16 + 7] }, 0xff33_66cc);
    assert_eq!(unsafe { DST_FB[0] }, 0);
    let taken = drm::drm_take_blit(drm_dev).expect("queued blit");
    assert_eq!(taken.op, DRM_BLIT_FILL);
    assert_eq!(taken.color, 0xff33_66cc);
    assert_eq!((taken.width, taken.height), (6, 4));

    // 4. Removing the device calls the driver's remove callback.
    assert!(pci::remove_device(dev_ptr));
    assert_eq!(REMOVE_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(pci::device_count(), 1);
    assert!(pci::remove_device(other_ptr));

    // 5. Unregistering the driver leaves no devices and no live DRM blits.
    assert!(pci::unregister_driver(DRIVER_NAME_STR));
    assert!(drm::unregister_device(drm_dev));
    assert_eq!(drm::device_count(), 0);
    assert_eq!(pci::device_count(), 0);
}

#[test]
fn driver_registered_after_device_probes_existing_devices() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Re-register DRM device for this flow (previous test may have run first).
    let mut drm_meta = DrmDevice::new("lkpi-mock-gpu-2", 16, 8);
    drm_meta.software_blit = true;
    let drm_dev = drm::register_device(drm_meta).expect("register drm device");
    DRM_DEV_PTR.store(drm_dev as usize, Ordering::SeqCst);

    // Ensure the driver is not registered.
    let _ = pci::unregister_driver(DRIVER_NAME_STR);
    PROBE_CALLS.store(0, Ordering::SeqCst);

    // Device appears first (class-code match: Ethernet controller class).
    let mut dev = PciDevice::new(0x1af4, 0x1041, 0x02_00_00);
    dev.bus = 0;
    dev.slot = 9;
    let dev_ptr = pci::add_device(dev).expect("add virtio-net like device");
    assert!(!unsafe { (*dev_ptr).is_bound() });

    // Driver registers afterwards -> existing device is probed via class id.
    pci::register_driver(&DRIVER).expect("register driver");
    assert_eq!(PROBE_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(SEEN_DRIVER_DATA.load(Ordering::SeqCst), 0x200);
    assert_eq!(
        unsafe { (*dev_ptr).bound_driver() },
        Some(DRIVER_NAME_STR)
    );

    // Drain the descriptor queued by this probe, then clean up.
    let mut drained = 0;
    while drm::drm_take_blit(drm_dev).is_some() {
        drained += 1;
    }
    assert!(drained >= 1);
    assert!(pci::remove_device(dev_ptr));
    assert!(pci::unregister_driver(DRIVER_NAME_STR));
    assert!(drm::unregister_device(drm_dev));
}
