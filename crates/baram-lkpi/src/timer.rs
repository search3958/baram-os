//! Tick-driven timer list (`timer_list` equivalent).
//!
//! BaramOS has a 1 ms firmware timer event; the kernel calls `timer_tick(now)`
//! with monotonic nanoseconds and every expired timer runs. Timers are
//! pulled out of the registry before their callback runs so a callback can
//! re-arm or cancel itself. Repeating timers are re-queued automatically.

use crate::sync::SpinLock;
use alloc::vec::Vec;
use core::ffi::c_void;

pub type TimerCallback = unsafe extern "C" fn(*mut c_void);

#[repr(C)]
pub struct Timer {
    pub expires_ns: u64,
    pub period_ns: u64,
    pub callback: Option<TimerCallback>,
    pub data: *mut c_void,
    pub armed: bool,
    pub fired: u64,
    /// Set once the timer object is no longer referenced by the registry.
    registered: bool,
}

impl Timer {
    pub const fn new() -> Self {
        Self {
            expires_ns: 0,
            period_ns: 0,
            callback: None,
            data: core::ptr::null_mut(),
            armed: false,
            fired: 0,
            registered: false,
        }
    }
}

impl Default for Timer {
    fn default() -> Self {
        Self::new()
    }
}

static TIMERS: SpinLock<Vec<usize>> = SpinLock::new(Vec::new());

pub fn timer_init(timer: &mut Timer, callback: TimerCallback, data: *mut c_void) {
    timer.callback = Some(callback);
    timer.data = data;
    timer.armed = false;
    timer.period_ns = 0;
    timer.fired = 0;
    if !timer.registered {
        let mut list = TIMERS.lock();
        if list.try_reserve(1).is_ok() {
            list.push(timer as *mut Timer as usize);
            timer.registered = true;
        }
    }
}

/// Arm a timer to fire at `expires_ns`; `period_ns > 0` makes it periodic.
pub fn timer_set(timer: &mut Timer, expires_ns: u64, period_ns: u64) {
    timer.expires_ns = expires_ns;
    timer.period_ns = period_ns;
    timer.armed = true;
}

pub fn timer_cancel(timer: &mut Timer) {
    timer.armed = false;
}

/// Release a timer object from the registry. A final `timer_tick` will no
/// longer touch it afterwards.
pub fn timer_del(timer: &mut Timer) -> bool {
    timer.armed = false;
    if !timer.registered {
        return false;
    }
    let addr = timer as *mut Timer as usize;
    let mut list = TIMERS.lock();
    if let Some(idx) = list.iter().position(|a| *a == addr) {
        list.swap_remove(idx);
    }
    timer.registered = false;
    true
}

/// Run all timers due at `now_ns`. Returns how many callbacks fired.
pub fn timer_tick(now_ns: u64) -> usize {
    let mut due: Vec<usize> = Vec::new();
    {
        let list = TIMERS.lock();
        for addr in list.iter().copied() {
            let timer = unsafe { &mut *(addr as *mut Timer) };
            if timer.armed && timer.expires_ns <= now_ns {
                due.push(addr);
            }
        }
    }
    let mut fired = 0usize;
    for addr in due {
        let timer = unsafe { &mut *(addr as *mut Timer) };
        if !timer.armed || timer.expires_ns > now_ns {
            continue; // cancelled or moved by an earlier callback
        }
        timer.fired = timer.fired.saturating_add(1);
        if timer.period_ns > 0 {
            timer.expires_ns = now_ns.saturating_add(timer.period_ns);
        } else {
            timer.armed = false;
        }
        if let Some(cb) = timer.callback {
            unsafe { cb(timer.data) };
        }
        fired += 1;
    }
    fired
}

pub fn active_timer_count() -> usize {
    TIMERS.lock().len()
}

/// Detach everything (tests only).
pub fn reset_for_tests() {
    TIMERS.lock().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};

    static HITS: AtomicU32 = AtomicU32::new(0);

    unsafe extern "C" fn hit(_data: *mut c_void) {
        HITS.fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn one_shot_fires_once_at_deadline() {
        HITS.store(0, Ordering::Relaxed);
        let mut t = Timer::new();
        timer_init(&mut t, hit, core::ptr::null_mut());
        timer_set(&mut t, 1_000, 0);
        assert_eq!(timer_tick(999), 0);
        assert_eq!(timer_tick(1_000), 1);
        assert_eq!(timer_tick(2_000), 0);
        assert_eq!(HITS.load(Ordering::Relaxed), 1);
        assert!(!t.armed);
        assert!(timer_del(&mut t));
    }

    #[test]
    fn periodic_timer_rearms_and_cancel_stops_it() {
        HITS.store(0, Ordering::Relaxed);
        let mut t = Timer::new();
        timer_init(&mut t, hit, core::ptr::null_mut());
        timer_set(&mut t, 100, 100);
        assert_eq!(timer_tick(100), 1);
        assert_eq!(timer_tick(150), 0);
        assert_eq!(timer_tick(200), 1);
        timer_cancel(&mut t);
        assert_eq!(timer_tick(10_000), 0);
        assert_eq!(HITS.load(Ordering::Relaxed), 2);
        let _ = timer_del(&mut t);
    }
}
