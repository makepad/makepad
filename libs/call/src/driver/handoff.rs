use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

/// One owned box passed between two threads. Each operation is a single atomic.
pub(crate) struct Handoff<T> {
    ptr: AtomicPtr<T>,
}

// SAFETY: the slot owns the box it holds. Each operation moves ownership in or out
// whole, so only the thread holding the box can access T.
unsafe impl<T: Send> Send for Handoff<T> {}
unsafe impl<T: Send> Sync for Handoff<T> {}

impl<T> Handoff<T> {
    pub(crate) fn new() -> Self {
        Self { ptr: AtomicPtr::new(ptr::null_mut()) }
    }

    pub(crate) fn swap(&self, value: Option<Box<T>>) -> Option<Box<T>> {
        let new = value.map_or(ptr::null_mut(), Box::into_raw);
        let old = self.ptr.swap(new, Ordering::AcqRel);
        // SAFETY: the swap transferred the slot's previous box to us.
        unsafe { Self::take_box(old) }
    }

    /// Install the box only if the slot is empty, returning it on failure.
    pub(crate) fn offer(&self, value: Box<T>) -> Result<(), Box<T>> {
        let new = Box::into_raw(value);
        match self.ptr.compare_exchange(ptr::null_mut(), new, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Ok(()),
            // SAFETY: the failed exchange left ownership of new with us.
            Err(_) => Err(unsafe { Box::from_raw(new) }),
        }
    }

    /// Replace the expected box. Success returns the previous box, failure returns the proposed one.
    pub(crate) fn replace(&self, expected: *const T, new: Option<Box<T>>) -> Result<Option<Box<T>>, Option<Box<T>>> {
        let new = new.map_or(ptr::null_mut(), Box::into_raw);
        match self.ptr.compare_exchange(expected.cast_mut(), new, Ordering::AcqRel, Ordering::Acquire) {
            // SAFETY: success transferred old to us. On failure we still own new.
            Ok(old) => Ok(unsafe { Self::take_box(old) }),
            Err(_) => Err(unsafe { Self::take_box(new) }),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ptr.load(Ordering::Acquire).is_null()
    }

    /// ptr must be null or a Box::into_raw pointer owned by the caller.
    unsafe fn take_box(ptr: *mut T) -> Option<Box<T>> {
        if ptr.is_null() { None } else { Some(unsafe { Box::from_raw(ptr) }) }
    }
}

impl<T> Drop for Handoff<T> {
    fn drop(&mut self) {
        if !self.is_empty() {
            // SAFETY: we have exclusive access and the slot still owns this box.
            drop(unsafe { Box::from_raw(*self.ptr.get_mut()) });
        }
    }
}
