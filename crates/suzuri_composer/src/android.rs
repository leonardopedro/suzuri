//! Android Tier-0 host entry.
//!
//! `android-activity` owns the activity lifecycle and delivers touch and key
//! events. Frames go through an `ANativeWindow` CPU blit: the host paints in
//! its own buffer and copies only damaged tiles into the locked window buffer.
//! When nothing changed, the loop blocks in `poll_events` and submits no
//! frame. The soft keyboard's Java `InputConnection` reaches this loop through
//! the queued [`InputCommand`]s below.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CString, c_char, c_void};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::Instant;

use android_activity::input::{InputEvent, KeyAction, MotionAction};
use android_activity::ndk::native_window::NativeWindow;
use android_activity::AndroidApp;

use crate::android_host::{
    key_character, map_key_event, MappedKey, TapCount, TapTracker, MULTI_TAP_SLOP_PX,
};
use crate::app::{ComposerHost, Key, OverlayPlane, Shortcut};
use crate::hwc::{CompositionBackend, select_backend};
use crate::tiles::Rect;
use crate::surface::PixelOrder;
use crate::view::Theme;

const WINDOW_FORMAT_RGBA_8888: i32 = 1;
const RTLD_LAZY: i32 = 1;
const AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM: u32 = 1;
const AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN: u64 = 3 << 4;
const AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE: u64 = 1 << 8;
const AHARDWAREBUFFER_USAGE_COMPOSER_OVERLAY: u64 = 1 << 11;
const ASURFACE_TRANSACTION_VISIBILITY_SHOW: i32 = 1;
const ASURFACE_TRANSACTION_TRANSPARENCY_OPAQUE: i32 = 2;

#[repr(C)]
struct NativeWindowBuffer {
    width: i32,
    height: i32,
    stride: i32,
    format: i32,
    bits: *mut c_void,
    reserved: [u32; 6],
}

#[link(name = "android")]
unsafe extern "C" {
    fn ANativeWindow_setBuffersGeometry(
        window: *mut c_void,
        width: i32,
        height: i32,
        format: i32,
    ) -> i32;
    fn ANativeWindow_lock(
        window: *mut c_void,
        buffer: *mut NativeWindowBuffer,
        dirty: *mut c_void,
    ) -> i32;
    fn ANativeWindow_unlockAndPost(window: *mut c_void) -> i32;
    fn ANativeWindow_fromSurface(env: *mut c_void, surface: *mut c_void) -> *mut c_void;
    fn ANativeWindow_release(window: *mut c_void);
}

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> i32;
    fn __system_property_get(name: *const c_char, value: *mut c_char) -> i32;
}

/// Read the device API level from the `ro.build.version.sdk` property.
fn device_api_level() -> u32 {
    // `__system_property_get` requires a `PROP_VALUE_MAX` (92-byte) buffer.
    let mut value = [0 as c_char; 92];
    let length = unsafe {
        __system_property_get(
            b"ro.build.version.sdk\0".as_ptr().cast(),
            value.as_mut_ptr(),
        )
    };
    if length <= 0 {
        return 0;
    }
    let length = (length as usize).min(value.len() - 1);
    let bytes: Vec<u8> = value[..length]
        .iter()
        .map(|byte| *byte as u8)
        .collect();
    String::from_utf8_lossy(&bytes)
        .trim()
        .parse::<u32>()
        .unwrap_or(0)
}

/// Android reports night mode through the activity configuration.
fn android_theme(app: &AndroidApp) -> Theme {
    match app.config().ui_mode_night() {
        android_activity::ndk::configuration::UiModeNight::Yes => Theme::Dark,
        _ => Theme::Light,
    }
}

#[repr(C)]
struct ARect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct HardwareBufferDesc {
    width: u32,
    height: u32,
    layers: u32,
    format: u32,
    usage: u64,
    stride: u32,
    rfu0: u32,
    rfu1: u64,
}

/// Resolved NDK entry points for the SurfaceControl overlay path. The
/// libraries stay open for as long as these pointers are used.
#[derive(Clone, Copy)]
struct SurfaceControlApi {
    create_from_window: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    control_release: unsafe extern "C" fn(*mut c_void),
    transaction_create: unsafe extern "C" fn() -> *mut c_void,
    transaction_delete: unsafe extern "C" fn(*mut c_void),
    transaction_reparent: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void),
    transaction_set_visibility: unsafe extern "C" fn(*mut c_void, *mut c_void, i32),
    transaction_set_geometry:
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const ARect, *const ARect, i32),
    transaction_set_buffer: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, i32),
    transaction_set_buffer_transparency: unsafe extern "C" fn(*mut c_void, *mut c_void, i32),
    transaction_set_z_order: unsafe extern "C" fn(*mut c_void, *mut c_void, i32),
    transaction_apply: unsafe extern "C" fn(*mut c_void),
    buffer_allocate:
        unsafe extern "C" fn(*const HardwareBufferDesc, *mut *mut c_void) -> i32,
    buffer_release: unsafe extern "C" fn(*mut c_void),
    buffer_describe: unsafe extern "C" fn(*const c_void, *mut HardwareBufferDesc),
    buffer_lock: unsafe extern "C" fn(*mut c_void, u64, i32, *const ARect, *mut *mut c_void) -> i32,
    buffer_unlock: unsafe extern "C" fn(*mut c_void, *mut i32) -> i32,
}

struct SurfaceControlLoader {
    api: SurfaceControlApi,
    handles: Vec<*mut c_void>,
}

impl Drop for SurfaceControlLoader {
    fn drop(&mut self) {
        for handle in self.handles.drain(..) {
            if unsafe { dlclose(handle) } != 0 {
                log::warn!("composer: dlclose failed while unloading HWC libraries");
            }
        }
    }
}

fn resolve_symbol<T: Copy>(handles: &[*mut c_void], name: &[u8]) -> Option<T> {
    for &handle in handles {
        let symbol = unsafe { dlsym(handle, name.as_ptr().cast()) };
        if !symbol.is_null() {
            // SAFETY: `symbol` is the address of a C function whose signature
            // matches `T`, and the library stays open in `handles`.
            return Some(unsafe { std::mem::transmute_copy(&symbol) });
        }
    }
    None
}

/// Resolve `ASurfaceControl`, `ASurfaceTransaction`, and `AHardwareBuffer`
/// symbols from `libandroid.so` and `libnativewindow.so`. The libraries may
/// exist on older devices without the API 29 symbols, so only the probe result
/// selects the backend. `ASurfaceControl_acquire` is not required because it
/// arrived in API 31; the host only uses API 29 functions.
fn load_surface_control_api() -> Option<SurfaceControlLoader> {
    let mut handles: Vec<*mut c_void> = Vec::new();
    for library in [b"libandroid.so\0".as_slice(), b"libnativewindow.so\0".as_slice()] {
        let handle = unsafe { dlopen(library.as_ptr().cast(), RTLD_LAZY) };
        if !handle.is_null() {
            handles.push(handle);
        }
    }
    if handles.is_empty() {
        return None;
    }
    let api = (|| -> Option<SurfaceControlApi> {
        Some(SurfaceControlApi {
            create_from_window: resolve_symbol(
                &handles,
                b"ASurfaceControl_createFromWindow\0",
            )?,
            control_release: resolve_symbol(&handles, b"ASurfaceControl_release\0")?,
            transaction_create: resolve_symbol(&handles, b"ASurfaceTransaction_create\0")?,
            transaction_delete: resolve_symbol(&handles, b"ASurfaceTransaction_delete\0")?,
            transaction_reparent: resolve_symbol(&handles, b"ASurfaceTransaction_reparent\0")?,
            transaction_set_visibility: resolve_symbol(
                &handles,
                b"ASurfaceTransaction_setVisibility\0",
            )?,
            transaction_set_geometry: resolve_symbol(
                &handles,
                b"ASurfaceTransaction_setGeometry\0",
            )?,
            transaction_set_buffer: resolve_symbol(
                &handles,
                b"ASurfaceTransaction_setBuffer\0",
            )?,
            transaction_set_buffer_transparency: resolve_symbol(
                &handles,
                b"ASurfaceTransaction_setBufferTransparency\0",
            )?,
            transaction_set_z_order: resolve_symbol(
                &handles,
                b"ASurfaceTransaction_setZOrder\0",
            )?,
            transaction_apply: resolve_symbol(&handles, b"ASurfaceTransaction_apply\0")?,
            buffer_allocate: resolve_symbol(&handles, b"AHardwareBuffer_allocate\0")?,
            buffer_release: resolve_symbol(&handles, b"AHardwareBuffer_release\0")?,
            buffer_describe: resolve_symbol(&handles, b"AHardwareBuffer_describe\0")?,
            buffer_lock: resolve_symbol(&handles, b"AHardwareBuffer_lock\0")?,
            buffer_unlock: resolve_symbol(&handles, b"AHardwareBuffer_unlock\0")?,
        })
    })();
    let Some(api) = api else {
        for handle in &handles {
            if unsafe { dlclose(*handle) } != 0 {
                log::warn!("composer: dlclose failed while probing HWC symbols");
            }
        }
        return None;
    };
    Some(SurfaceControlLoader { api, handles })
}

/// One SurfaceControl child layer that displays a terminal block body as a
/// host-owned overlay plane above the ANativeWindow frame.
struct OverlaySurface {
    control: *mut c_void,
    rect: Rect,
    width: u32,
    height: u32,
    z_order: i32,
}

impl OverlaySurface {
    fn create(
        api: &SurfaceControlApi,
        window: *mut c_void,
        plane: OverlayPlane,
        z_order: i32,
        pixels: &[u8],
    ) -> Result<Self, String> {
        let name = CString::new(format!("suzuri-terminal-{}", plane.key))
            .map_err(|error| format!("bad overlay name: {error}"))?;
        let control = unsafe { (api.create_from_window)(window, name.as_ptr()) };
        if control.is_null() {
            return Err("ASurfaceControl_createFromWindow returned null".to_string());
        }
        let overlay = Self {
            control,
            rect: plane.rect,
            width: plane.rect.width,
            height: plane.rect.height,
            z_order,
        };
        if let Err(error) = Self::fill_and_present(api, &overlay, pixels) {
            Self::destroy(api, &overlay);
            return Err(error);
        }
        Ok(overlay)
    }

    fn update(
        api: &SurfaceControlApi,
        overlay: &mut Self,
        plane: OverlayPlane,
        pixels: &[u8],
    ) -> Result<(), String> {
        overlay.rect = plane.rect;
        Self::fill_and_present(api, overlay, pixels)
    }

    fn destroy(api: &SurfaceControlApi, overlay: &Self) {
        let transaction = unsafe { (api.transaction_create)() };
        if !transaction.is_null() {
            unsafe {
                (api.transaction_reparent)(transaction, overlay.control, std::ptr::null_mut());
                (api.transaction_apply)(transaction);
                (api.transaction_delete)(transaction);
            }
        } else {
            log::warn!("composer: cannot create transaction to remove an overlay plane");
        }
        unsafe {
            (api.control_release)(overlay.control);
        }
    }

    fn fill_and_present(
        api: &SurfaceControlApi,
        overlay: &Self,
        pixels: &[u8],
    ) -> Result<(), String> {
        let width = overlay.width;
        let height = overlay.height;
        let expected = width as usize * height as usize * 4;
        if width == 0 || height == 0 || pixels.len() != expected {
            return Err(format!(
                "overlay {}x{} needs {expected} pixel bytes, got {}",
                overlay.width,
                overlay.height,
                pixels.len()
            ));
        }
        let desc = HardwareBufferDesc {
            width,
            height,
            layers: 1,
            format: AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
            usage: AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN
                | AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE
                | AHARDWAREBUFFER_USAGE_COMPOSER_OVERLAY,
            stride: 0,
            rfu0: 0,
            rfu1: 0,
        };
        let mut buffer: *mut c_void = std::ptr::null_mut();
        let status = unsafe { (api.buffer_allocate)(&desc, &mut buffer) };
        if status != 0 || buffer.is_null() {
            return Err(format!("AHardwareBuffer_allocate failed with status {status}"));
        }
        let result = (|| -> Result<(), String> {
            Self::write_pixels(api, buffer, width, height, pixels)?;
            Self::apply_buffer(api, overlay, buffer)
        })();
        unsafe {
            (api.buffer_release)(buffer);
        }
        result
    }

    fn write_pixels(
        api: &SurfaceControlApi,
        buffer: *mut c_void,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<(), String> {
        let mut address: *mut c_void = std::ptr::null_mut();
        let lock = unsafe {
            (api.buffer_lock)(
                buffer,
                AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN,
                -1,
                std::ptr::null(),
                &mut address,
            )
        };
        if lock != 0 || address.is_null() {
            return Err(format!("AHardwareBuffer_lock failed with status {lock}"));
        }
        let mut desc: HardwareBufferDesc = unsafe { std::mem::zeroed() };
        unsafe {
            (api.buffer_describe)(buffer, &mut desc);
        }
        let row_bytes = width as usize * 4;
        let stride_bytes = desc.stride as usize * 4;
        let mut failure = None;
        if desc.stride < width || stride_bytes == 0 {
            failure = Some(format!(
                "hardware buffer stride {} is smaller than {width}",
                desc.stride
            ));
        } else {
            // SAFETY: the buffer is locked for CPU writes and holds
            // `stride * height` pixels until unlock.
            let destination = unsafe {
                std::slice::from_raw_parts_mut(address.cast::<u8>(), stride_bytes * height as usize)
            };
            for row in 0..height as usize {
                let source = pixels.get(row * row_bytes..(row + 1) * row_bytes);
                let target = destination.get_mut(row * stride_bytes..row * stride_bytes + row_bytes);
                match (source, target) {
                    (Some(source), Some(target)) => target.copy_from_slice(source),
                    _ => {
                        failure = Some("overlay pixel rows do not fit the hardware buffer".to_string());
                        break;
                    }
                }
            }
        }
        let unlock = unsafe { (api.buffer_unlock)(buffer, std::ptr::null_mut()) };
        if unlock != 0 {
            return Err(format!("AHardwareBuffer_unlock failed with status {unlock}"));
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn apply_buffer(
        api: &SurfaceControlApi,
        overlay: &Self,
        buffer: *mut c_void,
    ) -> Result<(), String> {
        let transaction = unsafe { (api.transaction_create)() };
        if transaction.is_null() {
            return Err("ASurfaceTransaction_create returned null".to_string());
        }
        let width = overlay.width.min(i32::MAX as u32) as i32;
        let height = overlay.height.min(i32::MAX as u32) as i32;
        let source = ARect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let destination = ARect {
            left: overlay.rect.x,
            top: overlay.rect.y,
            right: overlay.rect.x.saturating_add(width),
            bottom: overlay.rect.y.saturating_add(height),
        };
        unsafe {
            (api.transaction_set_visibility)(
                transaction,
                overlay.control,
                ASURFACE_TRANSACTION_VISIBILITY_SHOW,
            );
            (api.transaction_set_z_order)(transaction, overlay.control, overlay.z_order);
            (api.transaction_set_buffer_transparency)(
                transaction,
                overlay.control,
                ASURFACE_TRANSACTION_TRANSPARENCY_OPAQUE,
            );
            (api.transaction_set_geometry)(
                transaction,
                overlay.control,
                &source,
                &destination,
                0,
            );
            (api.transaction_set_buffer)(transaction, overlay.control, buffer, -1);
            (api.transaction_apply)(transaction);
            (api.transaction_delete)(transaction);
        }
        Ok(())
    }
}

/// An edit queued from the Java soft keyboard or from a native key event on
/// another thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputCommand {
    Text(String),
    Backspace,
    DeleteForward,
    DeleteSurrounding { before: usize, after: usize },
    SetComposing(String),
    FinishComposing,
    Key {
        key_code: i32,
        meta_state: i32,
        character: Option<char>,
    },
}

static QUEUED: Mutex<VecDeque<InputCommand>> = Mutex::new(VecDeque::new());
static WAKER: std::sync::OnceLock<android_activity::AndroidAppWaker> = std::sync::OnceLock::new();
static IME_CONTEXT: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));
static TRIM_REQUESTED: AtomicBool = AtomicBool::new(false);
static OVERLAY_ANCHOR: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static OVERLAY_ANCHOR_CHANGED: AtomicBool = AtomicBool::new(false);
static OVERLAY_ANCHOR_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Mark that the Java activity was asked for a `SurfaceView` overlay anchor.
/// Until that surface arrives, overlay creation waits instead of falling back.
pub fn request_overlay_anchor() {
    OVERLAY_ANCHOR_REQUESTED.store(true, Ordering::Release);
}

/// Receive the Java `SurfaceView` surface used as the parent for
/// `ASurfaceControl_createFromWindow`. The NDK call fails on the
/// `NativeActivity` window on Android 13 (NDK issue 1983) but works on a
/// `SurfaceView` surface. A null surface clears the anchor while the
/// SurfaceView surface is recreated.
pub fn set_overlay_anchor_surface(env: *mut c_void, surface: *mut c_void) {
    let window = if surface.is_null() {
        std::ptr::null_mut()
    } else {
        // SAFETY: `env` is the calling thread's JNIEnv and `surface` is a
        // valid `android.view.Surface`. The returned window holds one
        // reference, released below when replaced or cleared.
        unsafe { ANativeWindow_fromSurface(env, surface) }
    };
    if !window.is_null() {
        log::info!("composer: overlay anchor surface ready");
    }
    let previous = OVERLAY_ANCHOR.swap(window, Ordering::AcqRel);
    if !previous.is_null() {
        unsafe { ANativeWindow_release(previous) };
    }
    if previous != window {
        OVERLAY_ANCHOR_CHANGED.store(true, Ordering::Release);
    }
    if let Some(waker) = WAKER.get() {
        waker.wake();
    }
}

/// Ask the run loop to drop retained caches after `Activity.onTrimMemory`.
pub fn request_trim_memory() {
    TRIM_REQUESTED.store(true, Ordering::Release);
    if let Some(waker) = WAKER.get() {
        waker.wake();
    }
}

fn queue(command: InputCommand) {
    match QUEUED.lock() {
        Ok(mut queued) => queued.push_back(command),
        Err(_) => {
            log::error!("composer: the input queue is poisoned");
            return;
        }
    }
    if let Some(waker) = WAKER.get() {
        waker.wake();
    }
}

pub fn queue_text(text: &str) {
    if !text.is_empty() {
        queue(InputCommand::Text(text.to_string()));
    }
}

pub fn queue_backspace() {
    queue(InputCommand::Backspace);
}

pub fn queue_delete_forward() {
    queue(InputCommand::DeleteForward);
}

/// Java passes UTF-16 lengths capped by the InputConnection methods.
pub fn queue_delete_surrounding(before: usize, after: usize) {
    queue(InputCommand::DeleteSurrounding {
        before: before.min(64),
        after: after.min(64),
    });
}

pub fn queue_set_composing(text: &str) {
    queue(InputCommand::SetComposing(text.to_string()));
}

pub fn queue_finish_composing() {
    queue(InputCommand::FinishComposing);
}

/// Only key-down events edit the document. `unicode_char` is the code point
/// the key types, as Java's `KeyEvent.getUnicodeChar` returns; `0` means none.
pub fn queue_key(key_code: i32, down: bool, meta_state: i32, unicode_char: i32) {
    if down {
        queue(InputCommand::Key {
            key_code,
            meta_state,
            character: key_character(unicode_char),
        });
    }
}

/// Text before the cursor, for the IME's surrounding-text queries.
pub fn text_before_cursor(max_chars: usize) -> String {
    match IME_CONTEXT.lock() {
        Ok(context) => {
            let (before, _) = &*context;
            let total = before.chars().count();
            before
                .chars()
                .skip(total.saturating_sub(max_chars))
                .collect()
        }
        Err(_) => {
            log::error!("composer: the IME context is poisoned");
            String::new()
        }
    }
}

/// Text after the cursor, for the IME's surrounding-text queries.
pub fn text_after_cursor(max_chars: usize) -> String {
    match IME_CONTEXT.lock() {
        Ok(context) => {
            let (_, after) = &*context;
            after.chars().take(max_chars).collect()
        }
        Err(_) => {
            log::error!("composer: the IME context is poisoned");
            String::new()
        }
    }
}

fn update_ime_context(host: &ComposerHost) {
    let text = host.document().text();
    let cursor = host.document().cursor().min(text.len());
    let before = text.get(..cursor).unwrap_or("").to_string();
    let after = text.get(cursor..).unwrap_or("").to_string();
    match IME_CONTEXT.lock() {
        Ok(mut context) => {
            *context = (before, after);
        }
        Err(_) => log::error!("composer: the IME context is poisoned"),
    }
}

/// Host callbacks the Android entry supplies: soft keyboard visibility and
/// system clipboard bridging.
#[derive(Clone, Copy, Default)]
pub struct PlatformHooks {
    pub ime: Option<fn(bool)>,
    pub read_clipboard: Option<fn() -> Option<String>>,
    pub write_clipboard: Option<fn(&str)>,
}

struct Runtime {
    host: ComposerHost,
    window: Option<NativeWindow>,
    path: PathBuf,
    taps: TapTracker,
    saved_revision: u64,
    failed_save_revision: Option<u64>,
    hooks: PlatformHooks,
    composing_chars: usize,
    drag_origin: Option<(i32, i32)>,
    dragging: bool,
    force_present: bool,
    quit: bool,
    started: Instant,
    surface_control: Option<SurfaceControlLoader>,
    overlays: BTreeMap<usize, OverlaySurface>,
    overlay_window: usize,
}

impl Runtime {
    fn drain_commands(&mut self) {
        loop {
            let command = match QUEUED.lock() {
                Ok(mut queued) => queued.pop_front(),
                Err(_) => {
                    log::error!("composer: the input queue is poisoned");
                    None
                }
            };
            let Some(command) = command else {
                break;
            };
            apply_command(self, command);
        }
        update_ime_context(&self.host);
    }

    fn drain_trim(&mut self) {
        if TRIM_REQUESTED.swap(false, Ordering::AcqRel) {
            self.host.trim_memory();
            self.release_overlays();
            log::debug!("composer: dropped cached formula bitmaps, scrollback, and overlay planes");
        }
    }

    fn drain_background(&mut self) {
        self.host.pump_terminal_output();
        self.host.pump_stream_output();
    }

    fn release_overlays(&mut self) {
        let overlays = std::mem::take(&mut self.overlays);
        if let Some(loader) = self.surface_control.as_ref() {
            for overlay in overlays.values() {
                OverlaySurface::destroy(&loader.api, overlay);
            }
        }
    }

    /// Reconcile the host's promoted terminal block planes with real
    /// `ASurfaceControl` child layers above the window frame.
    fn sync_overlays(&mut self, window: *mut c_void) {
        let Some(api) = self.surface_control.as_ref().map(|loader| loader.api) else {
            return;
        };
        let anchor = OVERLAY_ANCHOR.load(Ordering::Acquire);
        if anchor.is_null() && OVERLAY_ANCHOR_REQUESTED.load(Ordering::Acquire) {
            // The anchor surface is not ready yet or is being recreated; keep
            // the blocks in the CPU frame and wait for the wake-up.
            self.release_overlays();
            self.overlay_window = 0;
            return;
        }
        let parent = if anchor.is_null() { window } else { anchor };
        let window_key = parent as usize;
        if self.overlay_window != window_key {
            self.release_overlays();
            self.overlay_window = window_key;
        }
        let planes = self.host.overlay_planes();
        let stale: Vec<usize> = self
            .overlays
            .keys()
            .copied()
            .filter(|key| !planes.iter().any(|plane| plane.key == *key))
            .collect();
        for key in stale {
            if let Some(overlay) = self.overlays.remove(&key) {
                OverlaySurface::destroy(&api, &overlay);
            }
        }
        for (index, plane) in planes.into_iter().enumerate() {
            let Some(pixels) = self.host.surface().region_rgba(plane.rect) else {
                continue;
            };
            let needs_new = match self.overlays.get(&plane.key) {
                Some(overlay) => {
                    overlay.width != plane.rect.width || overlay.height != plane.rect.height
                }
                None => true,
            };
            if needs_new {
                if let Some(overlay) = self.overlays.remove(&plane.key) {
                    OverlaySurface::destroy(&api, &overlay);
                }
                let z_order = index.min(i32::MAX as usize) as i32;
                match OverlaySurface::create(&api, parent, plane, z_order, &pixels) {
                    Ok(overlay) => {
                        log::info!("composer: overlay plane shown for block {}", plane.key);
                        self.overlays.insert(plane.key, overlay);
                    }
                    Err(error) => {
                        // NativeActivity's window has no SurfaceControl handle
                        // on Android 13+, so createFromWindow returns null
                        // (NDK issue 1983). Fall back to CPU blit once instead
                        // of retrying and logging on every frame.
                        log::warn!(
                            "composer: overlay plane unavailable for block {} ({error}); using ANativeWindow CPU blit",
                            plane.key
                        );
                        self.release_overlays();
                        self.surface_control = None;
                        self.host
                            .set_composition_backend(CompositionBackend::NativeWindowBlit);
                        return;
                    }
                }
            } else if let Some(overlay) = self.overlays.get_mut(&plane.key)
                && let Err(error) = OverlaySurface::update(&api, overlay, plane, &pixels)
            {
                log::warn!(
                    "composer: cannot update overlay plane for block {}: {error}",
                    plane.key
                );
            }
        }
    }

    fn maybe_save(&mut self) {
        let revision = self.host.document().revision();
        if revision == self.saved_revision || self.failed_save_revision == Some(revision) {
            return;
        }
        match std::fs::write(&self.path, self.host.document().text()) {
            Ok(()) => {
                self.saved_revision = revision;
                self.failed_save_revision = None;
            }
            Err(error) => {
                log::error!("composer: cannot save {}: {error}", self.path.display());
                self.failed_save_revision = Some(revision);
            }
        }
    }

    fn sync_window(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let width = window.width().max(1) as u32;
        let height = window.height().max(1) as u32;
        let changed =
            width != self.host.surface().width() || height != self.host.surface().height();
        if changed {
            if let Err(error) = self.host.resize(width, height) {
                log::error!("composer: cannot resize surface: {error:?}");
                return;
            }
        }
        if changed || self.force_present {
            self.host.invalidate();
            self.force_present = false;
        }
    }

    fn present(&mut self) {
        self.sync_window();
        if OVERLAY_ANCHOR_CHANGED.swap(false, Ordering::AcqRel) {
            self.host.invalidate();
        }
        let Some(window) = self.window.clone() else {
            return;
        };
        if !self.host.render() && self.host.surface().is_idle() {
            return;
        }
        let raw = window.ptr().as_ptr().cast::<c_void>();
        let width = self.host.surface().width() as i32;
        let height = self.host.surface().height() as i32;
        let geometry = unsafe {
            ANativeWindow_setBuffersGeometry(raw, width, height, WINDOW_FORMAT_RGBA_8888)
        };
        if geometry != 0 {
            log::error!("composer: setBuffersGeometry failed: {geometry}");
            return;
        }
        let mut buffer: NativeWindowBuffer = unsafe { std::mem::zeroed() };
        let lock = unsafe { ANativeWindow_lock(raw, &mut buffer, std::ptr::null_mut()) };
        if lock != 0
            || buffer.bits.is_null()
            || buffer.stride <= 0
            || buffer.width <= 0
            || buffer.height <= 0
        {
            log::error!(
                "composer: window lock failed: status {lock}, stride {}, {}x{}",
                buffer.stride,
                buffer.width,
                buffer.height
            );
            return;
        }
        let stride_bytes = (buffer.stride as usize).saturating_mul(4);
        let length = stride_bytes.saturating_mul(buffer.height as usize);
        // SAFETY: `ANativeWindow_lock` provides a buffer of
        // `buffer.stride * buffer.height * 4` bytes until unlockAndPost.
        let window_slice =
            unsafe { std::slice::from_raw_parts_mut(buffer.bits.cast::<u8>(), length) };
        let mut presented = false;
        match self
            .host
            .present_with(window_slice, stride_bytes, PixelOrder::Rgba)
        {
            Ok(Some(frame)) => {
                presented = true;
                log::trace!(
                    "composer: present {} tiles, {} planes",
                    frame.tiles.len(),
                    self.host.active_plane_count()
                );
            }
            Ok(None) => {}
            Err(error) => log::error!("composer: present failed: {error:?}"),
        }
        let post = unsafe { ANativeWindow_unlockAndPost(raw) };
        if post != 0 {
            log::error!("composer: unlockAndPost failed: {post}");
        }
        if presented && post == 0 {
            self.sync_overlays(raw);
        }
    }

    fn handle_main(&mut self, event: android_activity::MainEvent<'_>, app: &AndroidApp) {
        match event {
            android_activity::MainEvent::InitWindow { .. } => {
                self.window = app.native_window();
                self.force_present = true;
            }
            android_activity::MainEvent::TerminateWindow { .. } => {
                self.release_overlays();
                self.overlay_window = 0;
                self.window = None;
            }
            android_activity::MainEvent::WindowResized { .. }
            | android_activity::MainEvent::ContentRectChanged { .. }
            | android_activity::MainEvent::InsetsChanged { .. } => {
                self.window = app.native_window();
                self.force_present = true;
            }
            android_activity::MainEvent::ConfigChanged { .. } => {
                if let Some(density) = app.config().density() {
                    self.host.set_display_density(density);
                }
                let theme = android_theme(app);
                if theme != self.host.theme() {
                    self.host.set_theme(theme);
                    self.force_present = true;
                }
            }
            android_activity::MainEvent::RedrawNeeded { .. } => {
                self.host.invalidate();
            }
            android_activity::MainEvent::GainedFocus
            | android_activity::MainEvent::Resume { .. } => {
                self.window = app.native_window();
                self.force_present = true;
                if let Some(hook) = self.hooks.ime {
                    hook(true);
                }
            }
            android_activity::MainEvent::Pause => self.maybe_save(),
            android_activity::MainEvent::Destroy => {
                self.maybe_save();
                self.host.shutdown_terminals();
                self.release_overlays();
                self.quit = true;
            }
            _ => {}
        }
    }
}

fn delete_composing(host: &mut ComposerHost, composing_chars: &mut usize) {
    for _ in 0..*composing_chars {
        host.handle_key(Key::Backspace, false);
    }
    *composing_chars = 0;
}

fn apply_mapped(runtime: &mut Runtime, mapped: Option<MappedKey>) -> bool {
    match mapped {
        Some(MappedKey::Key(key, shift)) => runtime.host.handle_key(key, shift),
        Some(MappedKey::Shortcut(shortcut)) => {
            if matches!(shortcut, Shortcut::Paste)
                && let Some(read) = runtime.hooks.read_clipboard
                && let Some(text) = read()
            {
                runtime.host.set_clipboard(text);
            }
            let had_selection = runtime.host.document().selected_text().is_some();
            let changed = runtime.host.handle_shortcut(shortcut);
            let clipboard_changed = match shortcut {
                Shortcut::Copy => had_selection,
                Shortcut::Cut => changed,
                _ => false,
            };
            if clipboard_changed
                && let Some(write) = runtime.hooks.write_clipboard
            {
                let clipboard = runtime.host.clipboard().to_string();
                if !clipboard.is_empty() {
                    write(&clipboard);
                }
            }
            changed
        }
        Some(MappedKey::Text(character)) => {
            let mut bytes = [0u8; 4];
            runtime
                .host
                .handle_text(character.encode_utf8(&mut bytes))
        }
        None => false,
    }
}

fn apply_command(runtime: &mut Runtime, command: InputCommand) {
    match command {
        InputCommand::Text(text) => {
            delete_composing(&mut runtime.host, &mut runtime.composing_chars);
            runtime.host.handle_text(&text);
        }
        InputCommand::SetComposing(text) => {
            delete_composing(&mut runtime.host, &mut runtime.composing_chars);
            runtime.composing_chars = text.chars().count();
            runtime.host.handle_text(&text);
        }
        InputCommand::FinishComposing => runtime.composing_chars = 0,
        InputCommand::Backspace => {
            runtime.composing_chars = 0;
            runtime.host.handle_key(Key::Backspace, false);
        }
        InputCommand::DeleteForward => {
            runtime.composing_chars = 0;
            runtime.host.handle_key(Key::Delete, false);
        }
        InputCommand::DeleteSurrounding { before, after } => {
            delete_composing(&mut runtime.host, &mut runtime.composing_chars);
            for _ in 0..before {
                runtime.host.handle_key(Key::Backspace, false);
            }
            for _ in 0..after {
                runtime.host.handle_key(Key::Delete, false);
            }
        }
        InputCommand::Key {
            key_code,
            meta_state,
            character,
        } => {
            runtime.composing_chars = 0;
            let mapped = map_key_event(key_code, meta_state, character);
            apply_mapped(runtime, mapped);
        }
    }
}

fn deliver_input(runtime: &mut Runtime, app: &AndroidApp) {
    let Ok(mut iterator) = app.input_events_iter() else {
        return;
    };
    loop {
        let more = iterator.next(|event| {
            if handle_input(runtime, event) {
                android_activity::InputStatus::Handled
            } else {
                android_activity::InputStatus::Unhandled
            }
        });
        if !more {
            break;
        }
    }
    update_ime_context(&runtime.host);
}

fn handle_input(runtime: &mut Runtime, event: &InputEvent<'_>) -> bool {
    match event {
        InputEvent::MotionEvent(motion) => handle_motion(runtime, motion),
        InputEvent::KeyEvent(key) => handle_key(runtime, key),
        _ => false,
    }
}

fn handle_motion(
    runtime: &mut Runtime,
    motion: &android_activity::input::MotionEvent<'_>,
) -> bool {
    if motion.pointer_count() == 0 {
        return false;
    }
    let pointer = motion.pointer_at_index(0);
    let x = pointer.x() as i32;
    let y = pointer.y() as i32;
    let now_ms = runtime.started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    match motion.action() {
        MotionAction::Down => {
            runtime.drag_origin = Some((x, y));
            runtime.dragging = false;
            runtime.host.pointer_down(x, y);
            if let Some(hook) = runtime.hooks.ime {
                hook(true);
            }
            true
        }
        MotionAction::Move => {
            if let Some((origin_x, origin_y)) = runtime.drag_origin {
                if !runtime.dragging
                    && ((x - origin_x).abs() > MULTI_TAP_SLOP_PX
                        || (y - origin_y).abs() > MULTI_TAP_SLOP_PX)
                {
                    runtime.dragging = true;
                    runtime.taps.cancel();
                }
                if runtime.dragging {
                    runtime.host.pointer_drag(x, y);
                }
            }
            true
        }
        MotionAction::Up => {
            runtime.host.pointer_up();
            runtime.drag_origin = None;
            if std::mem::take(&mut runtime.dragging) {
                return true;
            }
            match runtime.taps.register_tap(now_ms, x, y) {
                TapCount::Single => {}
                TapCount::Double => {
                    runtime.host.double_tap(x, y);
                }
                TapCount::Triple => {
                    runtime.host.triple_tap(x, y);
                }
            }
            true
        }
        MotionAction::Cancel => {
            runtime.host.pointer_up();
            runtime.drag_origin = None;
            runtime.dragging = false;
            runtime.taps.cancel();
            true
        }
        _ => false,
    }
}

fn handle_key(runtime: &mut Runtime, key: &android_activity::input::KeyEvent<'_>) -> bool {
    if key.action() != KeyAction::Down {
        return true;
    }
    let key_code: u32 = key.key_code().into();
    let meta_state = key.meta_state().0 as i32;
    runtime.composing_chars = 0;
    let mapped = map_key_event(key_code as i32, meta_state, None);
    apply_mapped(runtime, mapped)
}

/// Start the Tier-0 Composer loop. `ime_hook` asks the host activity to show
/// or hide the soft keyboard.
pub fn run(app: AndroidApp, ime_hook: Option<fn(bool)>) {
    run_with_hooks(
        app,
        PlatformHooks {
            ime: ime_hook,
            ..PlatformHooks::default()
        },
    );
}

/// Start the Tier-0 Composer loop with the full platform hook set.
pub fn run_with_hooks(app: AndroidApp, hooks: PlatformHooks) {
    let files_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp"));
    let path = files_dir.join("composer.md");
    let initial = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            log::error!("composer: cannot read {}: {error}", path.display());
            String::new()
        }
    };
    let api_level = device_api_level();
    let surface_control = load_surface_control_api();
    let backend = select_backend(api_level, surface_control.is_some());
    let theme = android_theme(&app);
    log::info!("composer: Android API {api_level}, backend {backend:?}, theme {theme:?}");
    let initial_window = app.native_window();
    let (width, height) = initial_window
        .as_ref()
        .map(|window| {
            (
                window.width().max(1) as u32,
                window.height().max(1) as u32,
            )
        })
        .unwrap_or((1, 1));
    let mut host = match ComposerHost::new(initial, width, height) {
        Ok(host) => host,
        Err(error) => {
            log::error!("composer: cannot create host: {error:?}");
            return;
        }
    };
    host.set_composition_backend(backend);
    host.set_theme(theme);
    if let Some(density) = app.config().density() {
        host.set_display_density(density);
    }
    if let Some(directory) = path.parent() {
        host.set_base_directory(directory.to_path_buf());
    }
    match host.load_loro_sidecar(&files_dir, &path) {
        Ok(true) => log::info!("composer: mounted prop:terminal marks from the .loro sidecar"),
        Ok(false) => {}
        Err(error) => log::warn!("composer: {error}"),
    }
    match WAKER.set(app.create_waker()) {
        Ok(()) => {}
        Err(_) => log::warn!("composer: the run-loop waker was already set"),
    }
    // PTY and stream reader threads wake the blocked `poll_events` call so
    // output paints without a timer or a polling loop.
    host.set_wake_hook(Some(Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker.wake();
        }
    })));
    let mut runtime = Runtime {
        host,
        window: initial_window,
        path,
        taps: TapTracker::new(),
        saved_revision: 0,
        failed_save_revision: None,
        hooks,
        composing_chars: 0,
        drag_origin: None,
        dragging: false,
        force_present: true,
        quit: false,
        started: Instant::now(),
        surface_control,
        overlays: BTreeMap::new(),
        overlay_window: 0,
    };
    update_ime_context(&runtime.host);
    runtime.sync_window();
    loop {
        runtime.drain_commands();
        runtime.drain_background();
        runtime.drain_trim();
        runtime.present();
        runtime.maybe_save();
        if runtime.quit {
            break;
        }
        app.poll_events(None, |event| {
            if let android_activity::PollEvent::Main(event) = event {
                runtime.handle_main(event, &app);
            }
        });
        runtime.drain_commands();
        runtime.drain_background();
        runtime.drain_trim();
        deliver_input(&mut runtime, &app);
    }
    runtime.maybe_save();
    runtime.host.shutdown_terminals();
    runtime.release_overlays();
    log::info!("composer: run loop returned");
}
