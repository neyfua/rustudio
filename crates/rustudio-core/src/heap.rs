//! Giving freed memory back to the system.
//!
//! glibc and Darwin's libmalloc keep freed pages/magazines cached in the
//! process: after a place load the thousands of small blocks behind it (the
//! file's property tables before they are shared, decoded images, asset bytes)
//! stayed in the process for good. On Linux the editor held the same 1.8 GB
//! with the compact property store as without it, where Windows fell by 1 GB;
//! on iOS the process kept 3.5+ GiB of Darwin malloc magazines mapped after
//! parsing large `.rbxl` files. `malloc_trim` (glibc) and
//! `malloc_zone_pressure_relief` (Darwin) return the free pages; they are
//! called when a lot was just freed.

/// Returns free heap pages to the system (glibc `malloc_trim` and Darwin
/// `malloc_zone_pressure_relief`; no-op elsewhere).
pub fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim only releases memory the allocator holds free.
        unsafe {
            libc::malloc_trim(0);
        }
    }
    #[cfg(any(target_os = "ios", target_os = "macos"))]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut core::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: Passing NULL relieves all registered Darwin malloc zones and
        // goal 0 requests releasing as many cached free magazines/pages as possible.
        unsafe {
            malloc_zone_pressure_relief(core::ptr::null_mut(), 0);
        }
    }
}

/// Runs [`trim`] on a background thread (at most one in flight at a time).
/// `malloc_trim(0)` and `malloc_zone_pressure_relief(NULL, 0)` walk allocator
/// arenas/zones synchronously and can stall the main thread for tens of ms
/// whenever a burst of asset loading settles.
fn trim_async() {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "ios", target_os = "macos"))]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static RUNNING: AtomicBool = AtomicBool::new(false);
        if RUNNING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("rustudio-heap-trim".into())
            .spawn(|| {
                trim();
                RUNNING.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            RUNNING.store(false, Ordering::Release);
        }
    }
}

/// Called every frame with whether assets are still loading: trims once,
/// a second after a burst of loading ends, off the calling thread.
pub fn settle(busy: bool) {
    use std::sync::Mutex;
    use crate::time::Instant;
    static STATE: Mutex<(bool, Option<Instant>)> = Mutex::new((false, None));
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if busy {
        *s = (true, None);
    } else if s.0 {
        match s.1 {
            None => s.1 = Some(Instant::now()),
            Some(t) if t.elapsed().as_secs_f32() >= 1.0 => {
                *s = (false, None);
                drop(s);
                trim_async();
            }
            Some(_) => {}
        }
    }
}
