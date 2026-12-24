//! Minimal atomic spinlock / mutex primitives.
//!
//! The UEFI boot environment is single-core at the point the shim is used
//! (AP dispatch is explicit, see `baram-core::parallel`), so the locks only
//! need to guarantee mutual exclusion against interrupt handlers or
//! re-entrant calls. Both primitives are spin-based and non-reentrant;
//! ownership is recorded in a debug-friendly `owner` field.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Generic spinlock protecting `T`.
pub struct SpinLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Send for SpinLock<T> {}
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }

    pub fn try_lock(&self) -> Option<SpinGuard<'_, T>> {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(SpinGuard { lock: self })
        } else {
            None
        }
    }

    pub fn lock(&self) -> SpinGuard<'_, T> {
        loop {
            if let Some(guard) = self.try_lock() {
                return guard;
            }
            core::hint::spin_loop();
        }
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }
}

pub struct SpinGuard<'a, T> {
    lock: &'a SpinLock<T>,
}

impl<T> Deref for SpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

/// Minimal mutex: spin wait with owner tracking (0 = unlocked).
pub struct Mutex<T> {
    locked: AtomicBool,
    owner: AtomicU64,
    waiters: AtomicU32,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Send for Mutex<T> {}
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            owner: AtomicU64::new(0),
            waiters: AtomicU32::new(0),
            data: UnsafeCell::new(data),
        }
    }

    /// Lock with `owner` recorded for diagnostics. Owner 0 is reserved for
    /// "unlocked".
    pub fn lock_as(&self, owner: u64) -> MutexGuard<'_, T> {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.owner.store(owner.max(1), Ordering::Relaxed);
            return MutexGuard { lock: self };
        }
        self.waiters.fetch_add(1, Ordering::Relaxed);
        loop {
            if self
                .locked
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                self.owner.store(owner.max(1), Ordering::Relaxed);
                self.waiters.fetch_sub(1, Ordering::Relaxed);
                return MutexGuard { lock: self };
            }
            core::hint::spin_loop();
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.lock_as(1)
    }

    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.owner.store(1, Ordering::Relaxed);
            Some(MutexGuard { lock: self })
        } else {
            None
        }
    }

    pub fn owner(&self) -> u64 {
        self.owner.load(Ordering::Relaxed)
    }

    pub fn waiter_count(&self) -> u32 {
        self.waiters.load(Ordering::Relaxed)
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }
}

pub struct MutexGuard<'a, T> {
    lock: &'a Mutex<T>,
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.owner.store(0, Ordering::Relaxed);
        self.lock.locked.store(false, Ordering::Release);
    }
}

/// C ABI spinlock (`baram_lkpi_spinlock`).
#[repr(C)]
pub struct RawSpinLock {
    locked: AtomicU32,
}

impl RawSpinLock {
    pub const fn new() -> Self {
        Self {
            locked: AtomicU32::new(0),
        }
    }
}

impl Default for RawSpinLock {
    fn default() -> Self {
        Self::new()
    }
}

/// C ABI mutex (`baram_lkpi_mutex`): locked word, owner tag, waiter count.
#[repr(C)]
pub struct RawMutex {
    locked: AtomicU32,
    owner: AtomicU64,
    waiters: AtomicU32,
}

impl RawMutex {
    pub const fn new() -> Self {
        Self {
            locked: AtomicU32::new(0),
            owner: AtomicU64::new(0),
            waiters: AtomicU32::new(0),
        }
    }
}

impl Default for RawMutex {
    fn default() -> Self {
        Self::new()
    }
}

pub unsafe fn raw_spin_lock_init(lock: *mut RawSpinLock) {
    if !lock.is_null() {
        (*lock).locked.store(0, Ordering::Relaxed);
    }
}

pub unsafe fn raw_spin_lock(lock: *mut RawSpinLock) {
    if lock.is_null() {
        return;
    }
    loop {
        if (*lock)
            .locked
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
        core::hint::spin_loop();
    }
}

pub unsafe fn raw_spin_unlock(lock: *mut RawSpinLock) {
    if !lock.is_null() {
        (*lock).locked.store(0, Ordering::Release);
    }
}

pub unsafe fn raw_mutex_init(mutex: *mut RawMutex) {
    if !mutex.is_null() {
        (*mutex).locked.store(0, Ordering::Relaxed);
        (*mutex).owner.store(0, Ordering::Relaxed);
        (*mutex).waiters.store(0, Ordering::Relaxed);
    }
}

pub unsafe fn raw_mutex_lock(mutex: *mut RawMutex, owner: u64) {
    if mutex.is_null() {
        return;
    }
    if (*mutex)
        .locked
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
    {
        (*mutex).owner.store(owner.max(1), Ordering::Relaxed);
        return;
    }
    (*mutex).waiters.fetch_add(1, Ordering::Relaxed);
    loop {
        if (*mutex)
            .locked
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            (*mutex).owner.store(owner.max(1), Ordering::Relaxed);
            (*mutex).waiters.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        core::hint::spin_loop();
    }
}

pub unsafe fn raw_mutex_unlock(mutex: *mut RawMutex) {
    if !mutex.is_null() {
        (*mutex).owner.store(0, Ordering::Relaxed);
        (*mutex).locked.store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spinlock_serialises_access() {
        let lock = SpinLock::new(0u32);
        {
            let mut g = lock.lock();
            *g += 1;
            assert!(lock.try_lock().is_none());
        }
        assert!(lock.try_lock().is_some());
        assert_eq!(*lock.lock(), 1);
    }

    #[test]
    fn mutex_tracks_owner() {
        let m = Mutex::new(5u32);
        {
            let g = m.lock_as(7);
            assert_eq!(m.owner(), 7);
            assert_eq!(*g, 5);
            assert!(m.try_lock().is_none());
        }
        assert_eq!(m.owner(), 0);
        let mut g = m.lock();
        *g = 6;
        drop(g);
        assert_eq!(*m.lock(), 6);
    }

    #[test]
    fn raw_locks_work_from_c_layout() {
        let mut raw = RawSpinLock::new();
        unsafe {
            raw_spin_lock_init(&mut raw);
            raw_spin_lock(&mut raw);
            assert_eq!(raw.locked.load(Ordering::Relaxed), 1);
            raw_spin_unlock(&mut raw);
            assert_eq!(raw.locked.load(Ordering::Relaxed), 0);
        }
        let mut m = RawMutex::new();
        unsafe {
            raw_mutex_init(&mut m);
            raw_mutex_lock(&mut m, 42);
            assert_eq!(m.owner.load(Ordering::Relaxed), 42);
            raw_mutex_unlock(&mut m);
            assert_eq!(m.owner.load(Ordering::Relaxed), 0);
        }
    }
}
