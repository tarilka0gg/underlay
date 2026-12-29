//! Big buffers kept from one frame to the next. Video draws a new picture
//! every 16 ms: fresh multi-megabyte allocations each time cost page faults
//! and zeroing in the kernel (a fifth of the drawing time at full screen).
//! [`crate::Samples`] and [`crate::Frame`] give their buffers back when
//! dropped; small ones (thumbnails) are not kept.

use std::sync::Mutex;

/// Buffers smaller than this are left to the allocator.
const MIN_BYTES: usize = 1 << 20;
/// No single buffer is kept above this: one unusually large frame or terminal
/// should not pin tens of megabytes for the rest of the process. Full-screen
/// layers (around 12-18 MB at 4K) stay under it and are still reused.
const MAX_BYTES: usize = 32 << 20;
/// Buffers kept per kind: frames are drawn one after another, and each
/// kept buffer stays in RAM (a full-screen layer is 12 MB).
const KEEP: usize = 1;

pub(crate) static BYTES: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
pub(crate) static FLOATS: Mutex<Vec<Vec<f32>>> = Mutex::new(Vec::new());
pub(crate) static PIXELS: Mutex<Vec<Vec<[u8; 4]>>> = Mutex::new(Vec::new());

/// A kept buffer of about `n` items, with what it held.
fn kept<T>(pool: &Mutex<Vec<Vec<T>>>, n: usize) -> Option<Vec<T>> {
    let bytes = n.saturating_mul(size_of::<T>());
    if !(MIN_BYTES..=MAX_BYTES).contains(&bytes) {
        return None;
    }
    let mut kept = pool.lock().unwrap_or_else(|e| e.into_inner());
    let i = kept.iter().position(|v| v.capacity() >= n && v.capacity() <= n * 2)?;
    Some(kept.swap_remove(i))
}

/// `n` zeroed items, from a kept buffer when there is one.
pub(crate) fn take<T: Copy + Default>(pool: &Mutex<Vec<Vec<T>>>, n: usize) -> Vec<T> {
    let Some(mut v) = kept(pool, n) else {
        // zeroed pages from the system, untouched until written
        return vec![T::default(); n];
    };
    v.clear();
    v.resize(n, T::default());
    v
}

/// `n` items with whatever a kept buffer held (zeros when new): for a
/// caller that writes every item, so clearing first would be wasted.
pub(crate) fn take_dirty<T: Copy + Default>(pool: &Mutex<Vec<Vec<T>>>, n: usize) -> Vec<T> {
    let Some(mut v) = kept(pool, n) else {
        return vec![T::default(); n];
    };
    v.resize(n, T::default());
    v
}

/// Keep `v` for a later [`take`] if it is big enough and not too big. The
/// newest stay: after a resize an old size fits no request any more, and
/// kept forever it left every later frame to the allocator.
pub(crate) fn give<T>(pool: &Mutex<Vec<Vec<T>>>, v: Vec<T>) {
    let bytes = v.capacity().saturating_mul(size_of::<T>());
    if !(MIN_BYTES..=MAX_BYTES).contains(&bytes) {
        return;
    }
    let mut kept = pool.lock().unwrap_or_else(|e| e.into_inner());
    let old = (kept.len() >= KEEP).then(|| kept.remove(0));
    kept.push(v);
    // freed without the lock
    drop(kept);
    drop(old);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_buffers_come_back_zeroed_small_ones_are_not_kept() {
        static P: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        let mut v = take(&P, 3 << 20);
        v[5] = 7;
        let ptr = v.as_ptr();
        give(&P, v);
        let again = take(&P, 3 << 20);
        assert_eq!(again.as_ptr(), ptr, "reused");
        assert!(again.iter().all(|b| *b == 0));
        give(&P, vec![1u8; 100]);
        assert!(P.lock().unwrap().is_empty(), "small: not kept");
        // a request under half its size does not take a big buffer
        give(&P, again);
        let small = take(&P, 1 << 20);
        assert_ne!(small.as_ptr(), ptr);
    }

    #[test]
    fn a_bigger_window_gets_its_buffers_kept_too() {
        static P: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        // a small window's frame, then the frames of a big one
        let small = take(&P, 1 << 20);
        give(&P, small);
        let big = take(&P, 8 << 20);
        let ptr = big.as_ptr();
        give(&P, big);
        let again = take(&P, 8 << 20);
        assert_eq!(again.as_ptr(), ptr, "the last size is the one to keep");
        assert!(P.lock().unwrap().len() <= KEEP);
    }
}
