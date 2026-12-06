// Adapted from gpui-mobile (`src/android/frame_source.rs`), Copyright Balamurali Pandranki,
// licensed under Apache-2.0.

//! Vsync-paced, demand-driven frames for the Android run loop.
//!
//! The `AChoreographer` lives on its own thread rather than the main looper
//! because `android-activity` treats every looper source it did not register as
//! a spurious callback; a plain `ALooper_wake` is the signal it accepts cleanly.

use crate::frame_pacer::FramePacer;
use std::{
    cell::RefCell,
    ptr,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicPtr, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// Longest the loop blocks with nothing due; a missed wakeup costs at most
/// this much latency instead of a frozen app.
const IDLE_POLL_CAP: Duration = Duration::from_secs(1);

/// Refresh interval assumed when detecting overrun frames and spacing the clock fallback.
const REFRESH_INTERVAL: Duration = Duration::from_micros(16_667);

thread_local! {
    #[allow(clippy::missing_const_for_thread_local)]
    static PACER: RefCell<Option<FramePacer>> = const { RefCell::new(None) };
}

static MAIN_LOOPER: AtomicPtr<ndk_sys::ALooper> = AtomicPtr::new(ptr::null_mut());
static VSYNC_LOOPER: AtomicPtr<ndk_sys::ALooper> = AtomicPtr::new(ptr::null_mut());
static VSYNC_THREAD: OnceLock<bool> = OnceLock::new();
static POST_REQUESTED: AtomicBool = AtomicBool::new(false);
static FRAME_DUE: AtomicBool = AtomicBool::new(false);
static OFF_THREAD_DEMAND: AtomicBool = AtomicBool::new(false);

/// Installs the pacer on the calling thread, which must own an `ALooper`.
/// Idempotent; spawns the vsync thread on first use.
pub(super) fn install() {
    // SAFETY: plain query of the calling thread's looper.
    let looper = unsafe { ndk_sys::ALooper_forThread() };
    MAIN_LOOPER.store(looper, Ordering::Release);

    let has_choreographer = *VSYNC_THREAD.get_or_init(spawn_vsync_thread);
    PACER.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let pacer = if has_choreographer {
            FramePacer::with_vsync(
                Box::new(|| {
                    POST_REQUESTED.store(true, Ordering::Release);
                    wake_looper(&VSYNC_LOOPER);
                }),
                REFRESH_INTERVAL,
            )
        } else {
            log::warn!("gpui android: no AChoreographer available; pacing frames by clock");
            FramePacer::with_clock(REFRESH_INTERVAL)
        };
        *slot.borrow_mut() = Some(pacer);
    });
}

fn spawn_vsync_thread() -> bool {
    let (ready_sender, ready_receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("gpui-android-vsync".into())
        .spawn(move || vsync_thread(ready_sender));
    match spawned {
        Ok(_) => ready_receiver.recv().unwrap_or(false),
        Err(error) => {
            log::warn!("gpui android: could not spawn the vsync thread: {error}");
            false
        }
    }
}

fn vsync_thread(ready: mpsc::Sender<bool>) {
    // SAFETY: called once on this fresh thread; `AChoreographer_getInstance`
    // requires a prepared looper on the calling thread.
    let (looper, choreographer) = unsafe {
        let looper = ndk_sys::ALooper_prepare(0);
        let choreographer = if looper.is_null() {
            ptr::null_mut()
        } else {
            ndk_sys::AChoreographer_getInstance()
        };
        (looper, choreographer)
    };
    if choreographer.is_null() {
        if let Err(error) = ready.send(false) {
            log::debug!("gpui android: vsync init receiver dropped: {error}");
        }
        return;
    }
    VSYNC_LOOPER.store(looper, Ordering::Release);
    if let Err(error) = ready.send(true) {
        log::debug!("gpui android: vsync init receiver dropped: {error}");
        return;
    }

    loop {
        if POST_REQUESTED.swap(false, Ordering::AcqRel) {
            // SAFETY: the choreographer belongs to this thread and lives for the process.
            unsafe {
                ndk_sys::AChoreographer_postFrameCallback(
                    choreographer,
                    Some(on_vsync),
                    ptr::null_mut(),
                );
            }
        }
        // SAFETY: called only from the thread that owns this looper.
        unsafe {
            ndk_sys::ALooper_pollOnce(-1, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        }
    }
}

unsafe extern "C" fn on_vsync(
    _frame_time_nanos: std::os::raw::c_long,
    _data: *mut std::ffi::c_void,
) {
    FRAME_DUE.store(true, Ordering::Release);
    wake_looper(&MAIN_LOOPER);
}

fn wake_looper(looper: &AtomicPtr<ndk_sys::ALooper>) {
    let looper = looper.load(Ordering::Acquire);
    if !looper.is_null() {
        // SAFETY: `ALooper_wake` is safe to call from any thread.
        unsafe { ndk_sys::ALooper_wake(looper) };
    }
}

fn with_pacer<Result>(run: impl FnOnce(&FramePacer) -> Result) -> Option<Result> {
    PACER.with(|slot| {
        let slot = slot.borrow();
        let pacer = slot.as_ref()?;
        if FRAME_DUE.swap(false, Ordering::AcqRel) {
            pacer.on_vsync();
        }
        Some(run(pacer))
    })
}

/// Asks for a frame at the next vsync.
pub(super) fn schedule_frame() {
    if with_pacer(|pacer| pacer.schedule(Instant::now())).is_none() {
        OFF_THREAD_DEMAND.store(true, Ordering::Release);
        wake_looper(&MAIN_LOOPER);
    }
}

/// Re-posts the vsync callback after a surface swap or resume.
pub(super) fn resume() {
    if with_pacer(|pacer| pacer.resume(Instant::now())).is_none() {
        schedule_frame();
    }
}

/// Returns whether the loop should draw a frame now.
pub(super) fn take_frame() -> bool {
    if OFF_THREAD_DEMAND.swap(false, Ordering::AcqRel) {
        schedule_frame();
    }
    with_pacer(|pacer| pacer.take_frame(Instant::now())).unwrap_or(false)
}

/// How long the loop may block on its looper before a fallback frame or idle cap expires.
pub(super) fn poll_timeout(can_draw: bool) -> Duration {
    let now = Instant::now();
    let mut timeout = IDLE_POLL_CAP;
    if can_draw && let Some(Some(frame)) = with_pacer(|pacer| pacer.poll_timeout(now)) {
        timeout = timeout.min(frame);
    }
    // `poll_events` passes milliseconds to `ALooper_pollOnce`; round up so a
    // sub-millisecond remainder does not spin at 0 ms.
    Duration::from_millis(timeout.as_micros().div_ceil(1000) as u64)
}
