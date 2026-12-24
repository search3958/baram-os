//! Minimal deferred work queue (`work_struct` equivalent).
//!
//! Drivers schedule deferred bottom-half work with `schedule_work()`; the
//! BaramOS main loop drains it via `run_pending_work()` (AP boot, IRQ
//! handler exit, idle tick). Scheduling is lock-free per item: a work that
//! is already queued is not queued twice (Linux `queue_work` returns
//! `false` in that case).

use crate::sync::SpinLock;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub type WorkFunc = unsafe extern "C" fn(*mut c_void);

#[repr(C)]
pub struct Work {
    pub func: Option<WorkFunc>,
    pub data: *mut c_void,
    pub pending: AtomicBool,
    pub runs: AtomicU32,
}

impl Work {
    pub const fn new() -> Self {
        Self {
            func: None,
            data: core::ptr::null_mut(),
            pending: AtomicBool::new(false),
            runs: AtomicU32::new(0),
        }
    }
}

impl Default for Work {
    fn default() -> Self {
        Self::new()
    }
}

static QUEUE: SpinLock<Vec<usize>> = SpinLock::new(Vec::new());

pub fn init_work(work: &mut Work, func: WorkFunc, data: *mut c_void) {
    work.func = Some(func);
    work.data = data;
    work.pending.store(false, Ordering::Release);
    work.runs.store(0, Ordering::Relaxed);
}

/// Queue `work` for execution. Returns `false` if it was already queued or
/// has no function.
pub fn schedule_work(work: &Work) -> bool {
    if work.func.is_none() {
        return false;
    }
    if work
        .pending
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let addr = work as *const Work as usize;
    let mut queue = QUEUE.lock();
    if queue.try_reserve(1).is_err() {
        work.pending.store(false, Ordering::Release);
        return false;
    }
    queue.push(addr);
    true
}

pub fn cancel_work(work: &Work) -> bool {
    work.pending.swap(false, Ordering::AcqRel)
}

/// Drain the queue on the calling thread. Work scheduled by a running
/// callback is executed in the same drain pass.
pub fn run_pending_work() -> usize {
    let mut executed = 0usize;
    let mut round = 0usize;
    loop {
        let batch: Vec<usize> = {
            let mut queue = QUEUE.lock();
            if queue.is_empty() {
                return executed;
            }
            core::mem::take(&mut *queue)
        };
        for addr in batch {
            let work = unsafe { &*(addr as *const Work) };
            if !work.pending.swap(false, Ordering::AcqRel) {
                continue; // cancelled before it ran
            }
            if let Some(func) = work.func {
                unsafe { func(work.data) };
                work.runs.fetch_add(1, Ordering::Relaxed);
                executed += 1;
            }
        }
        round += 1;
        if round >= 64 {
            return executed; // guard against self-requeueing loops
        }
    }
}

pub fn pending_work_count() -> usize {
    QUEUE.lock().len()
}

pub fn reset_for_tests() {
    QUEUE.lock().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU32;

    static RUNS: AtomicU32 = AtomicU32::new(0);

    unsafe extern "C" fn count_up(_data: *mut c_void) {
        RUNS.fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn scheduled_work_runs_once_and_double_schedule_is_rejected() {
        reset_for_tests();
        RUNS.store(0, Ordering::Relaxed);
        let mut work = Work::new();
        init_work(&mut work, count_up, core::ptr::null_mut());
        assert!(schedule_work(&work));
        assert!(!schedule_work(&work));
        assert_eq!(pending_work_count(), 1);
        assert_eq!(run_pending_work(), 1);
        assert_eq!(RUNS.load(Ordering::Relaxed), 1);
        assert_eq!(run_pending_work(), 0);
        assert_eq!(work.runs.load(Ordering::Relaxed), 1);
        // Now it can be scheduled again.
        assert!(schedule_work(&work));
        assert_eq!(run_pending_work(), 1);
        assert_eq!(RUNS.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn cancelled_work_does_not_run() {
        reset_for_tests();
        RUNS.store(0, Ordering::Relaxed);
        let mut work = Work::new();
        init_work(&mut work, count_up, core::ptr::null_mut());
        assert!(schedule_work(&work));
        assert!(cancel_work(&work));
        assert_eq!(run_pending_work(), 0);
        assert_eq!(RUNS.load(Ordering::Relaxed), 0);
    }
}
