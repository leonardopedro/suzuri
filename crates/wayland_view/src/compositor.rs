// Derived from emthin (`../emthin/emthin-android/src/wayland.rs`), licensed
// under GNU General Public License v3.0 (`GPL-3.0`). See
// `crates/zed/android/EMTHIN_NOTICE.md`.

use gpui::RenderImage;
use image::Frame;
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

const MAX_SHM_POOL_BYTES: usize = 1024 * 1024 * 1024;
const MAX_SHM_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_WIRE_MSG_SIZE: usize = 64 * 1024;
const DEFAULT_CONFIGURE_WIDTH: i32 = 800;
const DEFAULT_CONFIGURE_HEIGHT: i32 = 600;

const WL_SHM_FORMAT_ARGB8888: u32 = 0;
const WL_SHM_FORMAT_XRGB8888: u32 = 1;
const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;
const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;

pub const LINUX_BTN_LEFT: u32 = 0x110;
pub const LINUX_BTN_RIGHT: u32 = 0x111;
pub const LINUX_BTN_MIDDLE: u32 = 0x112;

/// Unique identifier for a mapped Wayland `xdg_toplevel` window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WaylandWindowId {
    pub client_id: u64,
    pub toplevel_id: u32,
}

/// Latest pixel buffer committed by a client surface over `wl_shm`.
pub struct CommittedShmFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub wl_format: u32,
    pub pixels: Vec<u8>,
}

impl CommittedShmFrame {
    /// Converts the committed Wayland SHM buffer into a premultiplied BGRA
    /// `RenderImage` ready for GPUI rendering.
    pub fn to_render_image(&self) -> Option<Arc<RenderImage>> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let width = self.width as usize;
        let height = self.height as usize;
        let stride = self.stride as usize;
        let row_bytes = width.checked_mul(4)?;
        if stride < row_bytes {
            return None;
        }
        let needed = stride.checked_mul(height)?;
        if self.pixels.len() < needed {
            return None;
        }

        let mut bgra = Vec::with_capacity(row_bytes.checked_mul(height)?);
        match self.wl_format {
            WL_SHM_FORMAT_ARGB8888 => {
                // Wayland ARGB8888 on little-endian hosts is already [B, G, R, A].
                for row in 0..height {
                    let start = row * stride;
                    bgra.extend_from_slice(&self.pixels[start..start + row_bytes]);
                }
            }
            WL_SHM_FORMAT_XRGB8888 => {
                for row in 0..height {
                    let start = row * stride;
                    for pixel in self.pixels[start..start + row_bytes].chunks_exact(4) {
                        bgra.push(pixel[0]);
                        bgra.push(pixel[1]);
                        bgra.push(pixel[2]);
                        bgra.push(255);
                    }
                }
            }
            DRM_FORMAT_ABGR8888 => {
                for row in 0..height {
                    let start = row * stride;
                    for pixel in self.pixels[start..start + row_bytes].chunks_exact(4) {
                        bgra.push(pixel[2]);
                        bgra.push(pixel[1]);
                        bgra.push(pixel[0]);
                        bgra.push(pixel[3]);
                    }
                }
            }
            DRM_FORMAT_XBGR8888 => {
                for row in 0..height {
                    let start = row * stride;
                    for pixel in self.pixels[start..start + row_bytes].chunks_exact(4) {
                        bgra.push(pixel[2]);
                        bgra.push(pixel[1]);
                        bgra.push(pixel[0]);
                        bgra.push(255);
                    }
                }
            }
            _ => return None,
        }

        let image_buffer =
            image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(self.width, self.height, bgra)?;
        Some(Arc::new(RenderImage::new(SmallVec::from_elem(
            Frame::new(image_buffer),
            1,
        ))))
    }
}

/// Lifecycle and frame events emitted by the embedded Wayland compositor.
#[derive(Clone, Debug)]
pub enum CompositorEvent {
    ToplevelCreated {
        window_id: WaylandWindowId,
        title: String,
        app_id: String,
    },
    ToplevelUpdated {
        window_id: WaylandWindowId,
        title: String,
        app_id: String,
    },
    FrameReady(WaylandWindowId),
    ToplevelClosed {
        window_id: WaylandWindowId,
    },
}

fn encode_message(object_id: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
    let size = 8 + payload.len();
    let mut output = Vec::with_capacity(size);
    output.extend_from_slice(&object_id.to_le_bytes());
    output.extend_from_slice(&(((size as u32) << 16) | opcode as u32).to_le_bytes());
    output.extend_from_slice(payload);
    output
}

fn push_u32(buffer: &mut Vec<u8>, value: u32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn push_i32(buffer: &mut Vec<u8>, value: i32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn push_string(buffer: &mut Vec<u8>, text: &str) {
    let length = (text.len() + 1) as u32;
    buffer.extend_from_slice(&length.to_le_bytes());
    buffer.extend_from_slice(text.as_bytes());
    buffer.push(0);
    while !buffer.len().is_multiple_of(4) {
        buffer.push(0);
    }
}

fn push_array(buffer: &mut Vec<u8>, data: &[u8]) {
    buffer.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buffer.extend_from_slice(data);
    while !buffer.len().is_multiple_of(4) {
        buffer.push(0);
    }
}

fn read_u32(data: &[u8], offset: &mut usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(*offset..*offset + 4)?.try_into().ok()?;
    *offset += 4;
    Some(u32::from_le_bytes(bytes))
}

fn read_i32(data: &[u8], offset: &mut usize) -> Option<i32> {
    let bytes: [u8; 4] = data.get(*offset..*offset + 4)?.try_into().ok()?;
    *offset += 4;
    Some(i32::from_le_bytes(bytes))
}

fn read_string(data: &[u8], offset: &mut usize) -> Option<String> {
    let length = read_u32(data, offset)? as usize;
    if length == 0 || *offset + length > data.len() {
        return None;
    }
    let raw = &data[*offset..*offset + length];
    let padded = (length + 3) & !3;
    *offset = (*offset + padded).min(data.len());
    let text = std::str::from_utf8(&raw[..length - 1]).ok()?;
    Some(text.to_string())
}

fn fixed_from_f64(value: f64) -> i32 {
    (value * 256.0).round() as i32
}

fn send_with_fds(fd: RawFd, data: &[u8], fds: &[RawFd]) -> std::io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    let control_size = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) };
    let mut control_buffer = vec![0u8; control_size as usize];
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    if !fds.is_empty() {
        header.msg_control = control_buffer.as_mut_ptr() as *mut libc::c_void;
        header.msg_controllen = control_buffer.len() as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&header);
            if !cmsg.is_null() {
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
                std::ptr::copy_nonoverlapping(
                    fds.as_ptr(),
                    libc::CMSG_DATA(cmsg) as *mut RawFd,
                    fds.len(),
                );
            }
        }
    }
    #[cfg(target_os = "macos")]
    let flags = 0;
    #[cfg(not(target_os = "macos"))]
    let flags = libc::MSG_NOSIGNAL;

    let sent = unsafe { libc::sendmsg(fd, &header, flags) };
    if sent < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(sent as usize)
    }
}

fn recv_with_fds(
    fd: RawFd,
    buffer: &mut [u8],
    incoming_fds: &mut VecDeque<OwnedFd>,
) -> std::io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr() as *mut libc::c_void,
        iov_len: buffer.len(),
    };
    let mut control_buffer = [0u8; 512];
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control_buffer.as_mut_ptr() as *mut libc::c_void;
    header.msg_controllen = control_buffer.len() as _;

    #[cfg(target_os = "macos")]
    let flags = 0;
    #[cfg(not(target_os = "macos"))]
    let flags = libc::MSG_CMSG_CLOEXEC;

    let received = unsafe { libc::recvmsg(fd, &mut header, flags) };
    if received < 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let header_len = libc::CMSG_LEN(0) as usize;
                let data_len = ((*cmsg).cmsg_len as usize).saturating_sub(header_len);
                let count = data_len / std::mem::size_of::<RawFd>();
                let ptr = libc::CMSG_DATA(cmsg) as *const RawFd;
                for index in 0..count {
                    let raw = std::ptr::read_unaligned(ptr.add(index));
                    if raw >= 0 {
                        incoming_fds.push_back(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
    }
    Ok(received as usize)
}

const US_QWERTY_XKB_KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "evdev" {
    minimum = 8;
    maximum = 255;
    <ESC> = 9;
    <AE01> = 10; <AE02> = 11; <AE03> = 12; <AE04> = 13; <AE05> = 14;
    <AE06> = 15; <AE07> = 16; <AE08> = 17; <AE09> = 18; <AE10> = 19;
    <AE11> = 20; <AE12> = 21; <BKSP> = 22; <TAB> = 23;
    <AD01> = 24; <AD02> = 25; <AD03> = 26; <AD04> = 27; <AD05> = 28;
    <AD06> = 29; <AD07> = 30; <AD08> = 31; <AD09> = 32; <AD10> = 33;
    <AD11> = 34; <AD12> = 35; <RTRN> = 36; <LCTL> = 37;
    <AC01> = 38; <AC02> = 39; <AC03> = 40; <AC04> = 41; <AC05> = 42;
    <AC06> = 43; <AC07> = 44; <AC08> = 45; <AC09> = 46; <AC10> = 47;
    <AC11> = 48; <TLDE> = 49; <LFSH> = 50; <BKSL> = 51;
    <AB01> = 52; <AB02> = 53; <AB03> = 54; <AB04> = 55; <AB05> = 56;
    <AB06> = 57; <AB07> = 58; <AB08> = 59; <AB09> = 60; <AB10> = 61;
    <RTSH> = 62; <LALT> = 64; <SPCE> = 65; <CAPS> = 66;
    <FK01> = 67; <FK02> = 68; <FK03> = 69; <FK04> = 70; <FK05> = 71; <FK06> = 72;
    <FK07> = 73; <FK08> = 74; <FK09> = 75; <FK10> = 76; <FK11> = 95; <FK12> = 96;
    <RCTL> = 105; <RALT> = 108;
    <HOME> = 110; <UP> = 111; <PGUP> = 112; <LEFT> = 113; <RGHT> = 114;
    <END> = 115; <DOWN> = 116; <PGDN> = 117; <INS> = 118; <DELE> = 119;
    <LWIN> = 133; <RWIN> = 134;
};
xkb_types "minimal" {
    virtual_modifiers Alt, Super;
    type "ONE_LEVEL" {
        modifiers = none;
        level_name[Level1] = "Any";
    };
    type "TWO_LEVEL" {
        modifiers = Shift;
        map[Shift] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Shift";
    };
    type "ALPHABETIC" {
        modifiers = Shift + Lock;
        map[Shift] = Level2;
        map[Lock] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Caps";
    };
};
xkb_compatibility "minimal" {
    interpret.repeat = False;
    interpret Shift_L { action = SetMods(modifiers=Shift); };
    interpret Shift_R { action = SetMods(modifiers=Shift); };
    interpret Control_L { action = SetMods(modifiers=Control); };
    interpret Control_R { action = SetMods(modifiers=Control); };
    interpret Alt_L { action = SetMods(modifiers=Mod1); };
    interpret Alt_R { action = SetMods(modifiers=Mod1); };
    interpret Super_L { action = SetMods(modifiers=Mod4); };
    interpret Super_R { action = SetMods(modifiers=Mod4); };
    interpret Caps_Lock { action = LockMods(modifiers=Lock); };
    interpret Any + Any { action = NoAction(); };
};
xkb_symbols "us" {
    name[Group1] = "English (US)";
    key <ESC> { [ Escape ] };
    key <AE01> { [ 1, exclam ] };
    key <AE02> { [ 2, at ] };
    key <AE03> { [ 3, numbersign ] };
    key <AE04> { [ 4, dollar ] };
    key <AE05> { [ 5, percent ] };
    key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] };
    key <AE08> { [ 8, asterisk ] };
    key <AE09> { [ 9, parenleft ] };
    key <AE10> { [ 0, parenright ] };
    key <AE11> { [ minus, underscore ] };
    key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] };
    key <TAB>  { [ Tab, ISO_Left_Tab ] };
    key <AD01> { [ q, Q ] }; key <AD02> { [ w, W ] }; key <AD03> { [ e, E ] };
    key <AD04> { [ r, R ] }; key <AD05> { [ t, T ] }; key <AD06> { [ y, Y ] };
    key <AD07> { [ u, U ] }; key <AD08> { [ i, I ] }; key <AD09> { [ o, O ] };
    key <AD10> { [ p, P ] }; key <AD11> { [ bracketleft, braceleft ] };
    key <AD12> { [ bracketright, braceright ] };
    key <RTRN> { [ Return ] };
    key <LCTL> { [ Control_L ] };
    key <AC01> { [ a, A ] }; key <AC02> { [ s, S ] }; key <AC03> { [ d, D ] };
    key <AC04> { [ f, F ] }; key <AC05> { [ g, G ] }; key <AC06> { [ h, H ] };
    key <AC07> { [ j, J ] }; key <AC08> { [ k, K ] }; key <AC09> { [ l, L ] };
    key <AC10> { [ semicolon, colon ] };
    key <AC11> { [ apostrophe, quotedbl ] };
    key <TLDE> { [ grave, asciitilde ] };
    key <LFSH> { [ Shift_L ] };
    key <BKSL> { [ backslash, bar ] };
    key <AB01> { [ z, Z ] }; key <AB02> { [ x, X ] }; key <AB03> { [ c, C ] };
    key <AB04> { [ v, V ] }; key <AB05> { [ b, B ] }; key <AB06> { [ n, N ] };
    key <AB07> { [ m, M ] };
    key <AB08> { [ comma, less ] };
    key <AB09> { [ period, greater ] };
    key <AB10> { [ slash, question ] };
    key <RTSH> { [ Shift_R ] };
    key <LALT> { [ Alt_L ] };
    key <SPCE> { [ space ] };
    key <CAPS> { [ Caps_Lock ] };
    key <FK01> { [ F1 ] }; key <FK02> { [ F2 ] }; key <FK03> { [ F3 ] };
    key <FK04> { [ F4 ] }; key <FK05> { [ F5 ] }; key <FK06> { [ F6 ] };
    key <FK07> { [ F7 ] }; key <FK08> { [ F8 ] }; key <FK09> { [ F9 ] };
    key <FK10> { [ F10 ] }; key <FK11> { [ F11 ] }; key <FK12> { [ F12 ] };
    key <RCTL> { [ Control_R ] };
    key <RALT> { [ Alt_R ] };
    key <HOME> { [ Home ] }; key <UP> { [ Up ] }; key <PGUP> { [ Prior ] };
    key <LEFT> { [ Left ] }; key <RGHT> { [ Right ] }; key <END> { [ End ] };
    key <DOWN> { [ Down ] }; key <PGDN> { [ Next ] }; key <INS> { [ Insert ] };
    key <DELE> { [ Delete ] };
    key <LWIN> { [ Super_L ] }; key <RWIN> { [ Super_R ] };
    modifier_map Shift { Shift_L, Shift_R };
    modifier_map Lock { Caps_Lock };
    modifier_map Control { Control_L, Control_R };
    modifier_map Mod1 { Alt_L, Alt_R };
    modifier_map Mod4 { Super_L, Super_R };
};
};
"#;

fn write_all_and_rewind(fd: RawFd, data: &[u8]) -> bool {
    let mut written = 0usize;
    while written < data.len() {
        let remaining = &data[written..];
        let result = unsafe { libc::write(fd, remaining.as_ptr().cast(), remaining.len()) };
        if result <= 0 {
            return false;
        }
        written += result as usize;
    }
    unsafe { libc::lseek(fd, 0, libc::SEEK_SET) == 0 }
}

fn create_xkb_keymap_fd(socket_dir: &Path) -> Option<(OwnedFd, u32)> {
    let mut bytes = Vec::with_capacity(US_QWERTY_XKB_KEYMAP.len() + 1);
    bytes.extend_from_slice(US_QWERTY_XKB_KEYMAP.as_bytes());
    bytes.push(0);

    let name = CString::new("suzuri-wl-keymap").ok()?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let memfd = unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC) };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let memfd = -1;

    if memfd >= 0 {
        let fd = unsafe { OwnedFd::from_raw_fd(memfd as RawFd) };
        if write_all_and_rewind(fd.as_raw_fd(), &bytes) {
            return Some((fd, bytes.len() as u32));
        }
    }

    let fallback_path = socket_dir.join(format!(".suzuri-wl-keymap-{}", std::process::id()));
    let c_path = CString::new(fallback_path.to_str()?).ok()?;
    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o600,
        )
    };
    if raw_fd < 0 {
        return None;
    }
    unsafe {
        libc::unlink(c_path.as_ptr());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    if write_all_and_rewind(fd.as_raw_fd(), &bytes) {
        Some((fd, bytes.len() as u32))
    } else {
        None
    }
}

struct WakeSignal {
    fd: OwnedFd,
}

impl WakeSignal {
    fn new() -> std::io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let raw = -1;
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn notify(&self) {
        let value: u64 = 1;
        unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                (&value as *const u64).cast(),
                std::mem::size_of::<u64>(),
            );
        }
    }
}

fn drain_wake_fd(fd: RawFd) {
    let mut value: u64 = 0;
    loop {
        let read = unsafe {
            libc::read(
                fd,
                (&mut value as *mut u64).cast(),
                std::mem::size_of::<u64>(),
            )
        };
        if read <= 0 {
            break;
        }
    }
}

#[derive(Clone, Debug)]
enum ObjectKind {
    Display,
    Registry,
    Compositor,
    Subcompositor,
    Subsurface,
    Region,
    Surface,
    Shm,
    ShmPool,
    Buffer,
    DataDeviceManager,
    DataSource,
    DataDevice,
    XdgWmBase,
    XdgPositioner,
    XdgSurface,
    XdgToplevel,
    XdgPopup,
    XdgDecorationManager,
    XdgToplevelDecoration,
    Seat,
    Pointer,
    Keyboard,
    Touch,
    Output,
    PrimarySelectionDeviceManager,
    PrimarySelectionSource,
    PrimarySelectionDevice,
    XdgActivation,
    XdgActivationToken,
    WpViewporter,
    WpViewport,
    WpFractionalScaleManager,
    WpFractionalScale,
    WpCursorShapeManager,
    WpCursorShapeDevice,
    XdgToplevelIconManager,
    XdgToplevelIcon,
    ZwpTextInputManager,
    ZwpTextInput,
}

struct ShmPoolData {
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: `ShmPoolData` exclusively owns its read-only mmap region and fd and is protected by `Mutex`.
unsafe impl Send for ShmPoolData {}

impl ShmPoolData {
    fn map(fd: OwnedFd, size: usize) -> Result<Self, String> {
        if size == 0 || size > MAX_SHM_POOL_BYTES {
            return Err("wl_shm_pool size out of range".to_string());
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err("mmap(wl_shm_pool) failed".to_string());
        }
        Ok(Self {
            fd,
            ptr: ptr as *mut u8,
            len: size,
        })
    }

    fn resize(&mut self, new_size: usize) -> Result<(), String> {
        if new_size == 0 || new_size > MAX_SHM_POOL_BYTES {
            return Err("wl_shm_pool resize out of range".to_string());
        }
        if new_size <= self.len {
            return Ok(());
        }
        let next_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                new_size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                self.fd.as_raw_fd(),
                0,
            )
        };
        if next_ptr == libc::MAP_FAILED {
            return Err("mmap(wl_shm_pool resize) failed".to_string());
        }
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
        self.ptr = next_ptr as *mut u8;
        self.len = new_size;
        Ok(())
    }

    fn copy_rect(&self, offset: usize, stride: usize, height: usize) -> Option<Vec<u8>> {
        let frame_bytes = stride.checked_mul(height)?;
        if frame_bytes > MAX_SHM_FRAME_BYTES {
            return None;
        }
        let end = offset.checked_add(frame_bytes)?;
        if end > self.len {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(self.ptr.add(offset), frame_bytes) };
        Some(slice.to_vec())
    }
}

impl Drop for ShmPoolData {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
    }
}

struct ShmBufferSpec {
    pool: Arc<Mutex<ShmPoolData>>,
    offset: usize,
    width: u32,
    height: u32,
    stride: u32,
    wl_format: u32,
}

#[derive(Default)]
struct SurfaceState {
    pending_buffer: Option<u32>,
    pending_frame_callbacks: Vec<u32>,
    committed: Option<Arc<CommittedShmFrame>>,
    frame_seq: u64,
}

struct XdgToplevelState {
    xdg_surface_id: u32,
    wl_surface_id: u32,
    title: String,
    app_id: String,
    announced: bool,
    last_configured: Option<(i32, i32)>,
}

struct OutPacket {
    data: Vec<u8>,
    fds: Vec<OwnedFd>,
}

#[derive(Default)]
struct TextInputState {
    entered_surface: Option<u32>,
    enabled: bool,
    pending_enabled: bool,
    commit_serial: u32,
}

struct ClientConnection {
    id: u64,
    socket_dir: PathBuf,
    stream: UnixStream,
    in_buffer: Vec<u8>,
    in_fds: VecDeque<OwnedFd>,
    out_queue: VecDeque<OutPacket>,
    objects: HashMap<u32, ObjectKind>,
    pools: HashMap<u32, Arc<Mutex<ShmPoolData>>>,
    buffers: HashMap<u32, ShmBufferSpec>,
    surfaces: HashMap<u32, SurfaceState>,
    xdg_surfaces: HashMap<u32, u32>,
    toplevels: HashMap<u32, XdgToplevelState>,
    pointers: Vec<u32>,
    keyboards: Vec<u32>,
    touches: Vec<u32>,
    outputs: Vec<u32>,
    text_inputs: HashMap<u32, TextInputState>,
    focused_surface: Option<u32>,
    serial: u32,
    closed: bool,
}

impl ClientConnection {
    fn new(id: u64, stream: UnixStream, socket_dir: PathBuf) -> Self {
        let mut objects = HashMap::new();
        objects.insert(1, ObjectKind::Display);
        Self {
            id,
            socket_dir,
            stream,
            in_buffer: Vec::with_capacity(4096),
            in_fds: VecDeque::new(),
            out_queue: VecDeque::new(),
            objects,
            pools: HashMap::new(),
            buffers: HashMap::new(),
            surfaces: HashMap::new(),
            xdg_surfaces: HashMap::new(),
            toplevels: HashMap::new(),
            pointers: Vec::new(),
            keyboards: Vec::new(),
            touches: Vec::new(),
            outputs: Vec::new(),
            text_inputs: HashMap::new(),
            focused_surface: None,
            serial: 1,
            closed: false,
        }
    }

    fn destroy_object(&mut self, object_id: u32) {
        self.objects.remove(&object_id);
        let mut delete_payload = Vec::new();
        push_u32(&mut delete_payload, object_id);
        self.send(1, 1, &delete_payload);
    }

    fn next_serial(&mut self) -> u32 {
        let serial = self.serial;
        self.serial = self.serial.wrapping_add(1).max(1);
        serial
    }

    fn send(&mut self, object_id: u32, opcode: u16, payload: &[u8]) {
        self.send_with_fds(object_id, opcode, payload, Vec::new());
    }

    fn send_with_fds(&mut self, object_id: u32, opcode: u16, payload: &[u8], fds: Vec<OwnedFd>) {
        let encoded = encode_message(object_id, opcode, payload);
        if fds.is_empty()
            && let Some(last) = self.out_queue.back_mut()
            && last.fds.is_empty()
        {
            last.data.extend_from_slice(&encoded);
            return;
        }
        self.out_queue.push_back(OutPacket { data: encoded, fds });
    }

    fn has_pending_output(&self) -> bool {
        !self.out_queue.is_empty()
    }

    fn flush_output(&mut self) {
        if self.closed {
            return;
        }
        while let Some(front) = self.out_queue.front_mut() {
            let raw_fds: Vec<RawFd> = front.fds.iter().map(AsRawFd::as_raw_fd).collect();
            match send_with_fds(self.stream.as_raw_fd(), &front.data, &raw_fds) {
                Ok(0) => {
                    self.closed = true;
                    break;
                }
                Ok(written) => {
                    if written >= front.data.len() {
                        self.out_queue.pop_front();
                    } else {
                        front.data.drain(..written);
                        front.fds.clear();
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.closed = true;
                    break;
                }
            }
        }
    }

    fn send_configure(&mut self, toplevel_id: u32, width: i32, height: i32) {
        let Some(toplevel) = self.toplevels.get(&toplevel_id) else {
            return;
        };
        let xdg_surface_id = toplevel.xdg_surface_id;
        let mut toplevel_payload = Vec::new();
        push_i32(&mut toplevel_payload, width);
        push_i32(&mut toplevel_payload, height);
        // State 4 = XDG_TOPLEVEL_STATE_ACTIVATED.
        push_array(&mut toplevel_payload, &4u32.to_le_bytes());
        self.send(toplevel_id, 0, &toplevel_payload);

        let serial = self.next_serial();
        let mut surface_payload = Vec::new();
        push_u32(&mut surface_payload, serial);
        self.send(xdg_surface_id, 0, &surface_payload);

        if let Some(toplevel) = self.toplevels.get_mut(&toplevel_id) {
            toplevel.last_configured = Some((width, height));
        }
    }

    fn read_and_dispatch(
        &mut self,
        emitted_events: &mut Vec<CompositorEvent>,
        pending_frame_events: &mut HashSet<WaylandWindowId>,
    ) {
        let mut scratch = [0u8; 8192];
        loop {
            match recv_with_fds(self.stream.as_raw_fd(), &mut scratch, &mut self.in_fds) {
                Ok(0) => {
                    self.closed = true;
                    break;
                }
                Ok(read_bytes) => {
                    self.in_buffer.extend_from_slice(&scratch[..read_bytes]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.closed = true;
                    break;
                }
            }
        }

        while self.in_buffer.len() >= 8 && !self.closed {
            let Some(object_bytes) = self.in_buffer.get(0..4).and_then(|slice| slice.try_into().ok())
            else {
                break;
            };
            let Some(header_bytes) = self.in_buffer.get(4..8).and_then(|slice| slice.try_into().ok())
            else {
                break;
            };
            let object_id = u32::from_le_bytes(object_bytes);
            let word1 = u32::from_le_bytes(header_bytes);
            let size = (word1 >> 16) as usize;
            let opcode = (word1 & 0xffff) as u16;
            if !(8..=MAX_WIRE_MSG_SIZE).contains(&size) {
                self.closed = true;
                break;
            }
            if self.in_buffer.len() < size {
                break;
            }
            let payload = self.in_buffer[8..size].to_vec();
            self.in_buffer.drain(..size);
            self.handle_message(
                object_id,
                opcode,
                &payload,
                emitted_events,
                pending_frame_events,
            );
        }
    }

    fn handle_message(
        &mut self,
        object_id: u32,
        opcode: u16,
        payload: &[u8],
        emitted_events: &mut Vec<CompositorEvent>,
        pending_frame_events: &mut HashSet<WaylandWindowId>,
    ) {
        let Some(kind) = self.objects.get(&object_id).cloned() else {
            return;
        };
        let mut offset = 0usize;
        match kind {
            ObjectKind::Display => match opcode {
                0 => {
                    let Some(callback_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    let serial = self.next_serial();
                    let mut done_payload = Vec::new();
                    push_u32(&mut done_payload, serial);
                    self.send(callback_id, 0, &done_payload);
                    let mut delete_payload = Vec::new();
                    push_u32(&mut delete_payload, callback_id);
                    self.send(1, 1, &delete_payload);
                }
                1 => {
                    let Some(registry_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    self.objects.insert(registry_id, ObjectKind::Registry);
                    let globals: &[(u32, &str, u32)] = &[
                        (1, "wl_compositor", 4),
                        (2, "wl_shm", 1),
                        (3, "xdg_wm_base", 2),
                        (4, "wl_seat", 5),
                        (5, "wl_output", 2),
                        (6, "wl_subcompositor", 1),
                        (7, "wl_data_device_manager", 3),
                        (8, "zxdg_decoration_manager_v1", 1),
                        (9, "zwp_primary_selection_device_manager_v1", 1),
                        (10, "xdg_activation_v1", 1),
                        (11, "wp_viewporter", 1),
                        (12, "wp_fractional_scale_manager_v1", 1),
                        (13, "wp_cursor_shape_manager_v1", 1),
                        (14, "xdg_toplevel_icon_manager_v1", 1),
                        (15, "zwp_text_input_manager_v3", 1),
                    ];
                    for &(name, interface, version) in globals {
                        let mut global_payload = Vec::new();
                        push_u32(&mut global_payload, name);
                        push_string(&mut global_payload, interface);
                        push_u32(&mut global_payload, version);
                        self.send(registry_id, 0, &global_payload);
                    }
                }
                _ => {}
            },
            ObjectKind::Registry => {
                if opcode == 0 {
                    let Some(name) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    let Some(interface) = read_string(payload, &mut offset) else {
                        return;
                    };
                    let Some(_version) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    let Some(new_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    match (name, interface.as_str()) {
                        (1, "wl_compositor") => {
                            self.objects.insert(new_id, ObjectKind::Compositor);
                        }
                        (2, "wl_shm") => {
                            self.objects.insert(new_id, ObjectKind::Shm);
                            for format in [
                                WL_SHM_FORMAT_ARGB8888,
                                WL_SHM_FORMAT_XRGB8888,
                                DRM_FORMAT_ABGR8888,
                                DRM_FORMAT_XBGR8888,
                            ] {
                                let mut format_payload = Vec::new();
                                push_u32(&mut format_payload, format);
                                self.send(new_id, 0, &format_payload);
                            }
                        }
                        (3, "xdg_wm_base") => {
                            self.objects.insert(new_id, ObjectKind::XdgWmBase);
                        }
                        (4, "wl_seat") => {
                            self.objects.insert(new_id, ObjectKind::Seat);
                            let mut capabilities = Vec::new();
                            // Pointer (1) | Keyboard (2) | Touch (4).
                            push_u32(&mut capabilities, 7);
                            self.send(new_id, 0, &capabilities);
                            let mut seat_name = Vec::new();
                            push_string(&mut seat_name, "seat0");
                            self.send(new_id, 1, &seat_name);
                        }
                        (5, "wl_output") => {
                            self.objects.insert(new_id, ObjectKind::Output);
                            self.outputs.push(new_id);
                            let mut geometry = Vec::new();
                            push_i32(&mut geometry, 0);
                            push_i32(&mut geometry, 0);
                            push_i32(&mut geometry, 200);
                            push_i32(&mut geometry, 125);
                            push_i32(&mut geometry, 0);
                            push_string(&mut geometry, "suzuri");
                            push_string(&mut geometry, "wayland-tab");
                            push_i32(&mut geometry, 0);
                            self.send(new_id, 0, &geometry);

                            let mut mode = Vec::new();
                            push_u32(&mut mode, 3);
                            push_i32(&mut mode, 1280);
                            push_i32(&mut mode, 800);
                            push_i32(&mut mode, 60_000);
                            self.send(new_id, 1, &mode);

                            let mut scale = Vec::new();
                            push_i32(&mut scale, 1);
                            self.send(new_id, 3, &scale);
                            self.send(new_id, 2, &[]);

                            let surface_ids: Vec<u32> = self.surfaces.keys().copied().collect();
                            for surface_id in surface_ids {
                                let mut enter_payload = Vec::new();
                                push_u32(&mut enter_payload, new_id);
                                self.send(surface_id, 0, &enter_payload);
                            }
                        }
                        (6, "wl_subcompositor") => {
                            self.objects.insert(new_id, ObjectKind::Subcompositor);
                        }
                        (7, "wl_data_device_manager") => {
                            self.objects.insert(new_id, ObjectKind::DataDeviceManager);
                        }
                        (8, "zxdg_decoration_manager_v1") => {
                            self.objects.insert(new_id, ObjectKind::XdgDecorationManager);
                        }
                        (9, "zwp_primary_selection_device_manager_v1") => {
                            self.objects
                                .insert(new_id, ObjectKind::PrimarySelectionDeviceManager);
                        }
                        (10, "xdg_activation_v1") => {
                            self.objects.insert(new_id, ObjectKind::XdgActivation);
                        }
                        (11, "wp_viewporter") => {
                            self.objects.insert(new_id, ObjectKind::WpViewporter);
                        }
                        (12, "wp_fractional_scale_manager_v1") => {
                            self.objects
                                .insert(new_id, ObjectKind::WpFractionalScaleManager);
                        }
                        (13, "wp_cursor_shape_manager_v1") => {
                            self.objects.insert(new_id, ObjectKind::WpCursorShapeManager);
                        }
                        (14, "xdg_toplevel_icon_manager_v1") => {
                            self.objects
                                .insert(new_id, ObjectKind::XdgToplevelIconManager);
                            self.send(new_id, 1, &[]);
                        }
                        (15, "zwp_text_input_manager_v3") => {
                            self.objects.insert(new_id, ObjectKind::ZwpTextInputManager);
                        }
                        _ => {}
                    }
                }
            }
            ObjectKind::Compositor => match opcode {
                0 => {
                    let Some(surface_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    self.objects.insert(surface_id, ObjectKind::Surface);
                    self.surfaces.insert(surface_id, SurfaceState::default());
                    let output_ids = self.outputs.clone();
                    for output_id in output_ids {
                        let mut enter_payload = Vec::new();
                        push_u32(&mut enter_payload, output_id);
                        self.send(surface_id, 0, &enter_payload);
                    }
                }
                1 => {
                    let Some(region_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    self.objects.insert(region_id, ObjectKind::Region);
                }
                _ => {}
            },
            ObjectKind::Subcompositor => match opcode {
                0 => self.destroy_object(object_id),
                1 => {
                    if let Some(subsurface_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(subsurface_id, ObjectKind::Subsurface);
                    }
                }
                _ => {}
            },
            ObjectKind::Subsurface => {
                if opcode == 0 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::Region => {
                if opcode == 0 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::Shm => {
                if opcode == 0 {
                    let Some(pool_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    let Some(size) = read_i32(payload, &mut offset) else {
                        return;
                    };
                    let Some(fd) = self.in_fds.pop_front() else {
                        return;
                    };
                    match ShmPoolData::map(fd, size.max(0) as usize) {
                        Ok(pool) => {
                            self.objects.insert(pool_id, ObjectKind::ShmPool);
                            self.pools.insert(pool_id, Arc::new(Mutex::new(pool)));
                        }
                        Err(error) => {
                            log::warn!("wayland_view: ignoring wl_shm.create_pool: {error}");
                        }
                    }
                }
            }
            ObjectKind::ShmPool => match opcode {
                0 => {
                    let Some(buffer_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    let Some(buf_offset) = read_i32(payload, &mut offset) else {
                        return;
                    };
                    let Some(width) = read_i32(payload, &mut offset) else {
                        return;
                    };
                    let Some(height) = read_i32(payload, &mut offset) else {
                        return;
                    };
                    let Some(stride) = read_i32(payload, &mut offset) else {
                        return;
                    };
                    let Some(wl_format) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    if buf_offset >= 0
                        && width > 0
                        && height > 0
                        && stride >= width * 4
                        && let Some(pool) = self.pools.get(&object_id).cloned()
                    {
                        self.objects.insert(buffer_id, ObjectKind::Buffer);
                        self.buffers.insert(
                            buffer_id,
                            ShmBufferSpec {
                                pool,
                                offset: buf_offset as usize,
                                width: width as u32,
                                height: height as u32,
                                stride: stride as u32,
                                wl_format,
                            },
                        );
                    }
                }
                1 => {
                    self.pools.remove(&object_id);
                    self.destroy_object(object_id);
                }
                2 => {
                    let Some(new_size) = read_i32(payload, &mut offset) else {
                        return;
                    };
                    if let Some(pool) = self.pools.get(&object_id)
                        && let Ok(mut pool) = pool.lock()
                        && let Err(error) = pool.resize(new_size.max(0) as usize)
                    {
                        log::warn!("wayland_view: wl_shm_pool.resize failed: {error}");
                    }
                }
                _ => {}
            },
            ObjectKind::Buffer => {
                if opcode == 0 {
                    self.buffers.remove(&object_id);
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::DataDeviceManager => match opcode {
                0 => {
                    if let Some(source_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(source_id, ObjectKind::DataSource);
                    }
                }
                1 => {
                    if let Some(device_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(device_id, ObjectKind::DataDevice);
                    }
                }
                _ => {}
            },
            ObjectKind::DataSource => {
                if opcode == 1 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::DataDevice => {
                if opcode == 2 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::Surface => match opcode {
                0 => {
                    self.surfaces.remove(&object_id);
                    if self.focused_surface == Some(object_id) {
                        self.focused_surface = None;
                    }
                    for state in self.text_inputs.values_mut() {
                        if state.entered_surface == Some(object_id) {
                            state.entered_surface = None;
                            state.enabled = false;
                            state.pending_enabled = false;
                        }
                    }
                    self.destroy_object(object_id);
                }
                1 => {
                    let Some(buffer_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    if let Some(surface) = self.surfaces.get_mut(&object_id) {
                        surface.pending_buffer = if buffer_id == 0 {
                            None
                        } else {
                            Some(buffer_id)
                        };
                    }
                }
                3 => {
                    let Some(callback_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    if let Some(surface) = self.surfaces.get_mut(&object_id) {
                        surface.pending_frame_callbacks.push(callback_id);
                    }
                }
                6 => {
                    self.commit_surface(object_id, emitted_events, pending_frame_events);
                }
                _ => {}
            },
            ObjectKind::XdgWmBase => match opcode {
                0 => {
                    self.destroy_object(object_id);
                }
                1 => {
                    if let Some(positioner_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(positioner_id, ObjectKind::XdgPositioner);
                    }
                }
                2 => {
                    let Some(xdg_surface_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    let Some(wl_surface_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    self.objects.insert(xdg_surface_id, ObjectKind::XdgSurface);
                    self.xdg_surfaces.insert(xdg_surface_id, wl_surface_id);
                }
                _ => {}
            },
            ObjectKind::XdgPositioner | ObjectKind::XdgPopup => {
                if opcode == 0 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::XdgSurface => match opcode {
                0 => {
                    self.xdg_surfaces.remove(&object_id);
                    self.destroy_object(object_id);
                }
                1 => {
                    let Some(toplevel_id) = read_u32(payload, &mut offset) else {
                        return;
                    };
                    let wl_surface_id = self.xdg_surfaces.get(&object_id).copied().unwrap_or(0);
                    self.objects.insert(toplevel_id, ObjectKind::XdgToplevel);
                    self.toplevels.insert(
                        toplevel_id,
                        XdgToplevelState {
                            xdg_surface_id: object_id,
                            wl_surface_id,
                            title: String::new(),
                            app_id: String::new(),
                            announced: false,
                            last_configured: None,
                        },
                    );
                }
                2 => {
                    if let Some(popup_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(popup_id, ObjectKind::XdgPopup);
                    }
                }
                _ => {}
            },
            ObjectKind::XdgDecorationManager => match opcode {
                0 => self.destroy_object(object_id),
                1 => {
                    if let Some(decoration_id) = read_u32(payload, &mut offset) {
                        self.objects
                            .insert(decoration_id, ObjectKind::XdgToplevelDecoration);
                        // 2 = ZXDG_TOPLEVEL_DECORATION_V1_MODE_SERVER_SIDE.
                        self.send(decoration_id, 0, &2u32.to_le_bytes());
                    }
                }
                _ => {}
            },
            ObjectKind::XdgToplevelDecoration => match opcode {
                0 => self.destroy_object(object_id),
                1 | 2 => {
                    self.send(object_id, 0, &2u32.to_le_bytes());
                }
                _ => {}
            },
            ObjectKind::XdgToplevel => match opcode {
                0 => {
                    if let Some(removed) = self.toplevels.remove(&object_id)
                        && removed.announced
                    {
                        emitted_events.push(CompositorEvent::ToplevelClosed {
                            window_id: WaylandWindowId {
                                client_id: self.id,
                                toplevel_id: object_id,
                            },
                        });
                    }
                    self.destroy_object(object_id);
                }
                2 => {
                    if let Some(title) = read_string(payload, &mut offset)
                        && let Some(toplevel) = self.toplevels.get_mut(&object_id)
                        && toplevel.title != title
                    {
                        toplevel.title = title;
                        if toplevel.announced {
                            emitted_events.push(CompositorEvent::ToplevelUpdated {
                                window_id: WaylandWindowId {
                                    client_id: self.id,
                                    toplevel_id: object_id,
                                },
                                title: toplevel.title.clone(),
                                app_id: toplevel.app_id.clone(),
                            });
                        }
                    }
                }
                3 => {
                    if let Some(app_id) = read_string(payload, &mut offset)
                        && let Some(toplevel) = self.toplevels.get_mut(&object_id)
                        && toplevel.app_id != app_id
                    {
                        toplevel.app_id = app_id;
                        if toplevel.announced {
                            emitted_events.push(CompositorEvent::ToplevelUpdated {
                                window_id: WaylandWindowId {
                                    client_id: self.id,
                                    toplevel_id: object_id,
                                },
                                title: toplevel.title.clone(),
                                app_id: toplevel.app_id.clone(),
                            });
                        }
                    }
                }
                _ => {}
            },
            ObjectKind::Seat => match opcode {
                0 => {
                    if let Some(pointer_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(pointer_id, ObjectKind::Pointer);
                        self.pointers.push(pointer_id);
                    }
                }
                1 => {
                    if let Some(keyboard_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(keyboard_id, ObjectKind::Keyboard);
                        self.keyboards.push(keyboard_id);
                        if let Some((keymap_fd, keymap_size)) =
                            create_xkb_keymap_fd(&self.socket_dir)
                        {
                            let mut keymap_payload = Vec::new();
                            // format = 1 (WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1).
                            push_u32(&mut keymap_payload, 1);
                            push_u32(&mut keymap_payload, keymap_size);
                            self.send_with_fds(
                                keyboard_id,
                                0,
                                &keymap_payload,
                                vec![keymap_fd],
                            );
                        }
                        let mut repeat_payload = Vec::new();
                        push_i32(&mut repeat_payload, 30);
                        push_i32(&mut repeat_payload, 400);
                        self.send(keyboard_id, 5, &repeat_payload);
                    }
                }
                2 => {
                    if let Some(touch_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(touch_id, ObjectKind::Touch);
                        self.touches.push(touch_id);
                    }
                }
                3 => {
                    self.destroy_object(object_id);
                }
                _ => {}
            },
            ObjectKind::Pointer => {
                // Opcode 0 is set_cursor; opcode 1 is release.
                if opcode == 1 {
                    self.pointers.retain(|id| *id != object_id);
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::Keyboard => {
                if opcode == 0 {
                    self.keyboards.retain(|id| *id != object_id);
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::Touch => {
                if opcode == 0 {
                    self.touches.retain(|id| *id != object_id);
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::Output => {
                if opcode == 0 {
                    self.outputs.retain(|id| *id != object_id);
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::PrimarySelectionDeviceManager => match opcode {
                0 => {
                    if let Some(source_id) = read_u32(payload, &mut offset) {
                        self.objects
                            .insert(source_id, ObjectKind::PrimarySelectionSource);
                    }
                }
                1 => {
                    if let Some(device_id) = read_u32(payload, &mut offset) {
                        self.objects
                            .insert(device_id, ObjectKind::PrimarySelectionDevice);
                    }
                }
                2 => self.destroy_object(object_id),
                _ => {}
            },
            ObjectKind::PrimarySelectionSource | ObjectKind::PrimarySelectionDevice => {
                if opcode == 1 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::XdgActivation => match opcode {
                0 => self.destroy_object(object_id),
                1 => {
                    if let Some(token_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(token_id, ObjectKind::XdgActivationToken);
                    }
                }
                _ => {}
            },
            ObjectKind::XdgActivationToken => match opcode {
                3 => {
                    let token = format!("suzuri-activation-{}", self.next_serial());
                    let mut done_payload = Vec::new();
                    push_string(&mut done_payload, &token);
                    self.send(object_id, 0, &done_payload);
                }
                4 => self.destroy_object(object_id),
                _ => {}
            },
            ObjectKind::WpViewporter => match opcode {
                0 => self.destroy_object(object_id),
                1 => {
                    if let Some(viewport_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(viewport_id, ObjectKind::WpViewport);
                    }
                }
                _ => {}
            },
            ObjectKind::WpViewport => {
                if opcode == 0 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::WpFractionalScaleManager => match opcode {
                0 => self.destroy_object(object_id),
                1 => {
                    if let Some(scale_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(scale_id, ObjectKind::WpFractionalScale);
                        // 120 corresponds to scale 1.0 (120 / 120) matching wl_output.scale(1).
                        self.send(scale_id, 0, &120u32.to_le_bytes());
                    }
                }
                _ => {}
            },
            ObjectKind::WpFractionalScale => {
                if opcode == 0 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::WpCursorShapeManager => match opcode {
                0 => self.destroy_object(object_id),
                1 | 2 => {
                    if let Some(device_id) = read_u32(payload, &mut offset) {
                        self.objects
                            .insert(device_id, ObjectKind::WpCursorShapeDevice);
                    }
                }
                _ => {}
            },
            ObjectKind::WpCursorShapeDevice => {
                if opcode == 0 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::XdgToplevelIconManager => match opcode {
                0 => self.destroy_object(object_id),
                1 => {
                    if let Some(icon_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(icon_id, ObjectKind::XdgToplevelIcon);
                    }
                }
                _ => {}
            },
            ObjectKind::XdgToplevelIcon => {
                if opcode == 0 {
                    self.destroy_object(object_id);
                }
            }
            ObjectKind::ZwpTextInputManager => match opcode {
                0 => self.destroy_object(object_id),
                1 => {
                    if let Some(text_input_id) = read_u32(payload, &mut offset) {
                        self.objects.insert(text_input_id, ObjectKind::ZwpTextInput);
                        let mut state = TextInputState::default();
                        if let Some(surface_id) = self.focused_surface {
                            state.entered_surface = Some(surface_id);
                            self.send(text_input_id, 0, &surface_id.to_le_bytes());
                        }
                        self.text_inputs.insert(text_input_id, state);
                    }
                }
                _ => {}
            },
            ObjectKind::ZwpTextInput => match opcode {
                0 => {
                    self.text_inputs.remove(&object_id);
                    self.destroy_object(object_id);
                }
                1 => {
                    if let Some(state) = self.text_inputs.get_mut(&object_id) {
                        state.pending_enabled = true;
                    }
                }
                2 => {
                    if let Some(state) = self.text_inputs.get_mut(&object_id) {
                        state.pending_enabled = false;
                    }
                }
                7 => {
                    if let Some(state) = self.text_inputs.get_mut(&object_id) {
                        state.enabled = state.pending_enabled;
                        state.commit_serial = state.commit_serial.wrapping_add(1);
                    }
                }
                _ => {}
            },
        }
    }

    fn commit_surface(
        &mut self,
        surface_id: u32,
        emitted_events: &mut Vec<CompositorEvent>,
        pending_frame_events: &mut HashSet<WaylandWindowId>,
    ) {
        let Some(surface) = self.surfaces.get_mut(&surface_id) else {
            return;
        };
        let buffer_id = surface.pending_buffer.take();
        let frame_callbacks = std::mem::take(&mut surface.pending_frame_callbacks);

        let mut committed_frame = None;
        let mut release_buffer_id = None;
        if let Some(buffer_id) = buffer_id
            && let Some(spec) = self.buffers.get(&buffer_id)
            && let Ok(pool) = spec.pool.lock()
            && let Some(pixels) = pool.copy_rect(spec.offset, spec.stride as usize, spec.height as usize)
        {
            committed_frame = Some(Arc::new(CommittedShmFrame {
                width: spec.width,
                height: spec.height,
                stride: spec.stride,
                wl_format: spec.wl_format,
                pixels,
            }));
            release_buffer_id = Some(buffer_id);
        }

        if let Some(frame) = committed_frame
            && let Some(surface) = self.surfaces.get_mut(&surface_id)
        {
            surface.committed = Some(frame);
            surface.frame_seq = surface.frame_seq.saturating_add(1);
        }

        if let Some(buffer_id) = release_buffer_id {
            self.send(buffer_id, 0, &[]);
        }
        for callback_id in frame_callbacks {
            let mut done_payload = Vec::new();
            push_u32(&mut done_payload, 1);
            self.send(callback_id, 0, &done_payload);
            let mut delete_payload = Vec::new();
            push_u32(&mut delete_payload, callback_id);
            self.send(1, 1, &delete_payload);
        }

        let mut unannounced_toplevels = Vec::new();
        let mut updated_frame_windows = Vec::new();
        let has_committed_frame = self
            .surfaces
            .get(&surface_id)
            .is_some_and(|surface| surface.frame_seq > 0);
        for (&toplevel_id, toplevel) in &mut self.toplevels {
            if toplevel.wl_surface_id != surface_id {
                continue;
            }
            let window_id = WaylandWindowId {
                client_id: self.id,
                toplevel_id,
            };
            if !toplevel.announced {
                toplevel.announced = true;
                unannounced_toplevels.push((
                    toplevel_id,
                    window_id,
                    toplevel.title.clone(),
                    toplevel.app_id.clone(),
                    toplevel.last_configured.is_none(),
                ));
            }
            if has_committed_frame && release_buffer_id.is_some() {
                updated_frame_windows.push(window_id);
            }
        }

        for (toplevel_id, window_id, title, app_id, needs_initial_configure) in unannounced_toplevels {
            if needs_initial_configure {
                self.send_configure(toplevel_id, DEFAULT_CONFIGURE_WIDTH, DEFAULT_CONFIGURE_HEIGHT);
            }
            emitted_events.push(CompositorEvent::ToplevelCreated {
                window_id,
                title,
                app_id,
            });
        }

        for window_id in updated_frame_windows {
            pending_frame_events.insert(window_id);
        }
    }
}

struct CompositorShared {
    socket_path: PathBuf,
    clients: Vec<ClientConnection>,
    next_client_id: u64,
    started_at: Instant,
}

impl CompositorShared {
    fn timestamp_ms(&self) -> u32 {
        self.started_at.elapsed().as_millis() as u32
    }

    fn client_mut(&mut self, client_id: u64) -> Option<&mut ClientConnection> {
        self.clients.iter_mut().find(|client| client.id == client_id)
    }
}

/// Pure-Rust embedded Wayland compositor over a Unix domain socket.
pub struct WaylandCompositor {
    shared: Arc<Mutex<CompositorShared>>,
    wake_signal: Option<WakeSignal>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WaylandCompositor {
    /// Starts listening for Wayland clients on `socket_path` and returns a
    /// handle paired with an async event stream for GPUI foreground delivery.
    pub fn start(
        socket_path: &Path,
    ) -> Result<(Arc<Self>, async_channel::Receiver<CompositorEvent>), String> {
        if socket_path.exists()
            && let Err(error) = std::fs::remove_file(socket_path)
        {
            return Err(format!(
                "remove stale socket {}: {error}",
                socket_path.display()
            ));
        }
        if let Some(parent) = socket_path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return Err(format!(
                "create socket directory {}: {error}",
                parent.display()
            ));
        }
        let listener = UnixListener::bind(socket_path)
            .map_err(|error| format!("bind {}: {error}", socket_path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("set_nonblocking: {error}"))?;

        let wake_signal = WakeSignal::new().ok();
        let (events_tx, events_rx) = async_channel::unbounded();
        let shared = Arc::new(Mutex::new(CompositorShared {
            socket_path: socket_path.to_path_buf(),
            clients: Vec::new(),
            next_client_id: 1,
            started_at: Instant::now(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let shared_thread = Arc::clone(&shared);
        let stop_thread = Arc::clone(&stop);
        let wake_fd = wake_signal.as_ref().map(WakeSignal::raw_fd);

        let thread = thread::Builder::new()
            .name("suzuri-wayland".to_string())
            .spawn(move || {
                run_compositor_loop(listener, wake_fd, shared_thread, stop_thread, events_tx);
            })
            .map_err(|error| format!("spawn wayland thread: {error}"))?;

        Ok((
            Arc::new(Self {
                shared,
                wake_signal,
                stop,
                thread: Some(thread),
            }),
            events_rx,
        ))
    }

    pub fn latest_frame(
        &self,
        window_id: WaylandWindowId,
    ) -> Option<(u64, Arc<CommittedShmFrame>)> {
        let shared = self.shared.lock().ok()?;
        let client = shared
            .clients
            .iter()
            .find(|client| client.id == window_id.client_id)?;
        let toplevel = client.toplevels.get(&window_id.toplevel_id)?;
        let surface = client.surfaces.get(&toplevel.wl_surface_id)?;
        let frame = surface.committed.clone()?;
        Some((surface.frame_seq, frame))
    }

    pub fn configure(&self, window_id: WaylandWindowId, width: i32, height: i32) {
        let width = width.max(1);
        let height = height.max(1);
        if let Ok(mut shared) = self.shared.lock()
            && let Some(client) = shared.client_mut(window_id.client_id)
        {
            if let Some(toplevel) = client.toplevels.get(&window_id.toplevel_id)
                && toplevel.last_configured == Some((width, height))
            {
                return;
            }
            client.send_configure(window_id.toplevel_id, width, height);
            client.flush_output();
            self.wake_compositor();
        }
    }

    pub fn request_close(&self, window_id: WaylandWindowId) {
        if let Ok(mut shared) = self.shared.lock()
            && let Some(client) = shared.client_mut(window_id.client_id)
            && client.toplevels.contains_key(&window_id.toplevel_id)
        {
            client.send(window_id.toplevel_id, 1, &[]);
            client.flush_output();
            self.wake_compositor();
        }
    }

    pub fn send_pointer_enter(&self, window_id: WaylandWindowId, x: f64, y: f64) {
        if let Ok(mut shared) = self.shared.lock()
            && let Some(client) = shared.client_mut(window_id.client_id)
            && let Some(surface_id) = client
                .toplevels
                .get(&window_id.toplevel_id)
                .map(|toplevel| toplevel.wl_surface_id)
        {
            let serial = client.next_serial();
            let fx = fixed_from_f64(x);
            let fy = fixed_from_f64(y);
            let pointers = client.pointers.clone();
            for pointer_id in pointers {
                let mut payload = Vec::new();
                push_u32(&mut payload, serial);
                push_u32(&mut payload, surface_id);
                push_i32(&mut payload, fx);
                push_i32(&mut payload, fy);
                client.send(pointer_id, 0, &payload);
                client.send(pointer_id, 5, &[]);
            }
            client.flush_output();
            self.wake_compositor();
        }
    }

    pub fn send_pointer_leave(&self, window_id: WaylandWindowId) {
        if let Ok(mut shared) = self.shared.lock()
            && let Some(client) = shared.client_mut(window_id.client_id)
            && let Some(surface_id) = client
                .toplevels
                .get(&window_id.toplevel_id)
                .map(|toplevel| toplevel.wl_surface_id)
        {
            let serial = client.next_serial();
            let pointers = client.pointers.clone();
            for pointer_id in pointers {
                let mut payload = Vec::new();
                push_u32(&mut payload, serial);
                push_u32(&mut payload, surface_id);
                client.send(pointer_id, 1, &payload);
                client.send(pointer_id, 5, &[]);
            }
            client.flush_output();
            self.wake_compositor();
        }
    }

    pub fn send_pointer_motion(&self, window_id: WaylandWindowId, x: f64, y: f64) {
        if let Ok(mut shared) = self.shared.lock() {
            let timestamp = shared.timestamp_ms();
            if let Some(client) = shared.client_mut(window_id.client_id) {
                let fx = fixed_from_f64(x);
                let fy = fixed_from_f64(y);
                let pointers = client.pointers.clone();
                if !pointers.is_empty() {
                    for pointer_id in pointers {
                        let mut payload = Vec::new();
                        push_u32(&mut payload, timestamp);
                        push_i32(&mut payload, fx);
                        push_i32(&mut payload, fy);
                        client.send(pointer_id, 2, &payload);
                        client.send(pointer_id, 5, &[]);
                    }
                } else {
                    let touches = client.touches.clone();
                    for touch_id in touches {
                        let mut payload = Vec::new();
                        push_u32(&mut payload, timestamp);
                        push_i32(&mut payload, 0);
                        push_i32(&mut payload, fx);
                        push_i32(&mut payload, fy);
                        client.send(touch_id, 2, &payload);
                        client.send(touch_id, 3, &[]);
                    }
                }
                client.flush_output();
                self.wake_compositor();
            }
        }
    }

    pub fn send_pointer_button(
        &self,
        window_id: WaylandWindowId,
        button: u32,
        pressed: bool,
        x: f64,
        y: f64,
    ) {
        if let Ok(mut shared) = self.shared.lock() {
            let timestamp = shared.timestamp_ms();
            if let Some(client) = shared.client_mut(window_id.client_id) {
                let serial = client.next_serial();
                let pointers = client.pointers.clone();
                if !pointers.is_empty() {
                    let state = u32::from(pressed);
                    for pointer_id in pointers {
                        let mut payload = Vec::new();
                        push_u32(&mut payload, serial);
                        push_u32(&mut payload, timestamp);
                        push_u32(&mut payload, button);
                        push_u32(&mut payload, state);
                        client.send(pointer_id, 3, &payload);
                        client.send(pointer_id, 5, &[]);
                    }
                } else if let Some(surface_id) = client
                    .toplevels
                    .get(&window_id.toplevel_id)
                    .map(|toplevel| toplevel.wl_surface_id)
                {
                    let fx = fixed_from_f64(x);
                    let fy = fixed_from_f64(y);
                    let touches = client.touches.clone();
                    for touch_id in touches {
                        if pressed {
                            let mut payload = Vec::new();
                            push_u32(&mut payload, serial);
                            push_u32(&mut payload, timestamp);
                            push_u32(&mut payload, surface_id);
                            push_i32(&mut payload, 0);
                            push_i32(&mut payload, fx);
                            push_i32(&mut payload, fy);
                            client.send(touch_id, 0, &payload);
                        } else {
                            let mut payload = Vec::new();
                            push_u32(&mut payload, serial);
                            push_u32(&mut payload, timestamp);
                            push_i32(&mut payload, 0);
                            client.send(touch_id, 1, &payload);
                        }
                        client.send(touch_id, 3, &[]);
                    }
                }
                client.flush_output();
                self.wake_compositor();
            }
        }
    }

    pub fn send_pointer_axis(&self, window_id: WaylandWindowId, horizontal: f64, vertical: f64) {
        if let Ok(mut shared) = self.shared.lock() {
            let timestamp = shared.timestamp_ms();
            if let Some(client) = shared.client_mut(window_id.client_id) {
                let pointers = client.pointers.clone();
                if pointers.is_empty() {
                    return;
                }
                for pointer_id in pointers {
                    let mut sent_axis = false;
                    if vertical.abs() > f64::EPSILON {
                        let mut payload = Vec::new();
                        push_u32(&mut payload, timestamp);
                        push_u32(&mut payload, 0);
                        push_i32(&mut payload, fixed_from_f64(vertical));
                        client.send(pointer_id, 4, &payload);
                        sent_axis = true;
                    }
                    if horizontal.abs() > f64::EPSILON {
                        let mut payload = Vec::new();
                        push_u32(&mut payload, timestamp);
                        push_u32(&mut payload, 1);
                        push_i32(&mut payload, fixed_from_f64(horizontal));
                        client.send(pointer_id, 4, &payload);
                        sent_axis = true;
                    }
                    if sent_axis {
                        client.send(pointer_id, 5, &[]);
                    }
                }
                client.flush_output();
                self.wake_compositor();
            }
        }
    }

    pub fn send_keyboard_enter(&self, window_id: WaylandWindowId) {
        if let Ok(mut shared) = self.shared.lock()
            && let Some(client) = shared.client_mut(window_id.client_id)
            && let Some(surface_id) = client
                .toplevels
                .get(&window_id.toplevel_id)
                .map(|toplevel| toplevel.wl_surface_id)
        {
            client.focused_surface = Some(surface_id);
            let serial = client.next_serial();
            let keyboards = client.keyboards.clone();
            for keyboard_id in keyboards {
                let mut payload = Vec::new();
                push_u32(&mut payload, serial);
                push_u32(&mut payload, surface_id);
                push_array(&mut payload, &[]);
                client.send(keyboard_id, 1, &payload);
            }
            let text_input_ids: Vec<u32> = client.text_inputs.keys().copied().collect();
            for text_input_id in text_input_ids {
                if let Some(state) = client.text_inputs.get_mut(&text_input_id)
                    && state.entered_surface != Some(surface_id)
                {
                    state.entered_surface = Some(surface_id);
                    client.send(text_input_id, 0, &surface_id.to_le_bytes());
                }
            }
            client.flush_output();
            self.wake_compositor();
        }
    }

    pub fn send_keyboard_leave(&self, window_id: WaylandWindowId) {
        if let Ok(mut shared) = self.shared.lock()
            && let Some(client) = shared.client_mut(window_id.client_id)
            && let Some(surface_id) = client
                .toplevels
                .get(&window_id.toplevel_id)
                .map(|toplevel| toplevel.wl_surface_id)
        {
            if client.focused_surface == Some(surface_id) {
                client.focused_surface = None;
            }
            let serial = client.next_serial();
            let keyboards = client.keyboards.clone();
            for keyboard_id in keyboards {
                let mut payload = Vec::new();
                push_u32(&mut payload, serial);
                push_u32(&mut payload, surface_id);
                client.send(keyboard_id, 2, &payload);
            }
            let text_input_ids: Vec<u32> = client.text_inputs.keys().copied().collect();
            for text_input_id in text_input_ids {
                if let Some(state) = client.text_inputs.get_mut(&text_input_id)
                    && state.entered_surface == Some(surface_id)
                {
                    state.entered_surface = None;
                    state.enabled = false;
                    state.pending_enabled = false;
                    client.send(text_input_id, 1, &surface_id.to_le_bytes());
                }
            }
            client.flush_output();
            self.wake_compositor();
        }
    }

    pub fn send_text_input_commit(&self, window_id: WaylandWindowId, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let Ok(mut shared) = self.shared.lock() else {
            return false;
        };
        let Some(client) = shared.client_mut(window_id.client_id) else {
            return false;
        };
        let Some(surface_id) = client
            .toplevels
            .get(&window_id.toplevel_id)
            .map(|toplevel| toplevel.wl_surface_id)
        else {
            return false;
        };
        let active_inputs: Vec<(u32, u32)> = client
            .text_inputs
            .iter()
            .filter_map(|(&id, state)| {
                (state.enabled && state.entered_surface == Some(surface_id))
                    .then_some((id, state.commit_serial))
            })
            .collect();
        if active_inputs.is_empty() {
            return false;
        }
        for (text_input_id, serial) in active_inputs {
            let mut commit_payload = Vec::new();
            push_string(&mut commit_payload, text);
            client.send(text_input_id, 3, &commit_payload);
            client.send(text_input_id, 5, &serial.to_le_bytes());
        }
        client.flush_output();
        self.wake_compositor();
        true
    }

    pub fn send_keyboard_key(
        &self,
        window_id: WaylandWindowId,
        linux_keycode: u32,
        pressed: bool,
        depressed_modifiers: u32,
    ) {
        if let Ok(mut shared) = self.shared.lock() {
            let timestamp = shared.timestamp_ms();
            if let Some(client) = shared.client_mut(window_id.client_id) {
                let mod_serial = client.next_serial();
                let key_serial = client.next_serial();
                let state = u32::from(pressed);
                let keyboards = client.keyboards.clone();
                for keyboard_id in keyboards {
                    let mut mod_payload = Vec::new();
                    push_u32(&mut mod_payload, mod_serial);
                    push_u32(&mut mod_payload, depressed_modifiers);
                    push_u32(&mut mod_payload, 0);
                    push_u32(&mut mod_payload, 0);
                    push_u32(&mut mod_payload, 0);
                    client.send(keyboard_id, 4, &mod_payload);

                    let mut key_payload = Vec::new();
                    push_u32(&mut key_payload, key_serial);
                    push_u32(&mut key_payload, timestamp);
                    push_u32(&mut key_payload, linux_keycode);
                    push_u32(&mut key_payload, state);
                    client.send(keyboard_id, 3, &key_payload);
                }
                client.flush_output();
                self.wake_compositor();
            }
        }
    }

    fn wake_compositor(&self) {
        if let Some(wake) = &self.wake_signal {
            wake.notify();
        }
    }
}

impl Drop for WaylandCompositor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake_compositor();
        if let Some(handle) = self.thread.take()
            && handle.join().is_err()
        {
            log::warn!("wayland_view: compositor thread panicked on shutdown");
        }
        if let Ok(shared) = self.shared.lock()
            && shared.socket_path.exists()
            && let Err(error) = std::fs::remove_file(&shared.socket_path)
        {
            log::debug!(
                "wayland_view: failed to remove socket {}: {error}",
                shared.socket_path.display()
            );
        }
    }
}

fn run_compositor_loop(
    listener: UnixListener,
    wake_fd: Option<RawFd>,
    shared: Arc<Mutex<CompositorShared>>,
    stop: Arc<AtomicBool>,
    events_tx: async_channel::Sender<CompositorEvent>,
) {
    while !stop.load(Ordering::Relaxed) {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if let Err(error) = stream.set_nonblocking(true) {
                        log::warn!("wayland_view: set_nonblocking on client failed: {error}");
                        continue;
                    }
                    if let Ok(mut guard) = shared.lock() {
                        let client_id = guard.next_client_id;
                        guard.next_client_id += 1;
                        let socket_dir = guard
                            .socket_path
                            .parent()
                            .unwrap_or_else(|| Path::new("/tmp"))
                            .to_path_buf();
                        guard
                            .clients
                            .push(ClientConnection::new(client_id, stream, socket_dir));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    log::warn!("wayland_view: listener accept error: {error}");
                    break;
                }
            }
        }

        let mut poll_fds = Vec::new();
        poll_fds.push(libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(fd) = wake_fd {
            poll_fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let mut has_clients = false;
        if let Ok(mut guard) = shared.lock() {
            has_clients = !guard.clients.is_empty();
            for client in &mut guard.clients {
                client.flush_output();
                poll_fds.push(libc::pollfd {
                    fd: client.stream.as_raw_fd(),
                    events: libc::POLLIN
                        | if client.has_pending_output() {
                            libc::POLLOUT
                        } else {
                            0
                        },
                    revents: 0,
                });
            }
        }

        // Without a client there is nothing to dispatch, so the compositor blocks
        // until one connects instead of waking on a timer. On Android the editor
        // renders its own window straight to the native surface, and this thread
        // must stay idle (no wakeups) unless a Wayland app is actually running.
        // A missing wake fd cannot interrupt the block, so keep the old timeout.
        let timeout_ms = if wake_fd.is_none() {
            15
        } else if has_clients {
            100
        } else {
            -1
        };
        unsafe {
            libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as libc::nfds_t, timeout_ms);
        }

        if let Some(fd) = wake_fd {
            drain_wake_fd(fd);
        }

        if !has_clients {
            continue;
        }

        let mut emitted = Vec::new();
        let mut frame_updates = HashSet::new();
        if let Ok(mut guard) = shared.lock() {
            for client in &mut guard.clients {
                client.read_and_dispatch(&mut emitted, &mut frame_updates);
                client.flush_output();
            }
            for client in &guard.clients {
                if client.closed {
                    for (&toplevel_id, toplevel) in &client.toplevels {
                        if toplevel.announced {
                            emitted.push(CompositorEvent::ToplevelClosed {
                                window_id: WaylandWindowId {
                                    client_id: client.id,
                                    toplevel_id,
                                },
                            });
                        }
                    }
                }
            }
            guard.clients.retain(|client| !client.closed);
        }

        for event in emitted {
            if events_tx.send_blocking(event).is_err() {
                return;
            }
        }
        for window_id in frame_updates {
            if events_tx
                .send_blocking(CompositorEvent::FrameReady(window_id))
                .is_err()
            {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn create_test_memfd(bytes: &[u8]) -> OwnedFd {
        static NEXT_MEMFD_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "suzuri-wl-test-shm-{}-{}-{}",
            std::process::id(),
            NEXT_MEMFD_ID.fetch_add(1, Ordering::Relaxed),
            bytes.len()
        ));
        std::fs::write(&path, bytes).expect("write shm backing file");
        let c_path = CString::new(path.to_str().expect("utf8 path")).expect("cstring");
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        assert!(fd >= 0);
        let _ = std::fs::remove_file(&path);
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Reads pending client events until an `xdg_toplevel.configure` for
    /// `toplevel_id` arrives and returns its size. A timeout yields `None`,
    /// which is how a suppressed (deduplicated) configure shows up.
    fn recv_toplevel_configure(
        stream: &UnixStream,
        in_buffer: &mut Vec<u8>,
        in_fds: &mut VecDeque<OwnedFd>,
        toplevel_id: u32,
    ) -> Option<(i32, i32)> {
        loop {
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().ok()?);
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().ok()?);
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if size < 8 || in_buffer.len() < size {
                    break;
                }
                let payload = in_buffer[8..size].to_vec();
                in_buffer.drain(..size);
                if obj == toplevel_id && opcode == 0 {
                    let mut offset = 0;
                    let width = read_i32(&payload, &mut offset)?;
                    let height = read_i32(&payload, &mut offset)?;
                    return Some((width, height));
                }
            }
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, in_fds).ok()?;
            if read == 0 {
                return None;
            }
            in_buffer.extend_from_slice(&tmp[..read]);
        }
    }

    #[test]
    fn wire_codec_round_trips_strings_and_padding() {
        let mut payload = Vec::new();
        push_u32(&mut payload, 42);
        push_string(&mut payload, "wl_shm");
        push_i32(&mut payload, -7);
        let message = encode_message(9, 3, &payload);
        let header_word = u32::from_le_bytes(message[4..8].try_into().unwrap());
        assert_eq!((header_word >> 16) as usize, message.len());
        assert_eq!(message.len() % 4, 0);
        let mut offset = 8;
        assert_eq!(read_u32(&message, &mut offset), Some(42));
        assert_eq!(read_string(&message, &mut offset).as_deref(), Some("wl_shm"));
        assert_eq!(read_i32(&message, &mut offset), Some(-7));
    }

    #[test]
    fn shm_format_conversion_to_bgra_render_image() {
        // Test ABGR8888 ([R, G, B, A]) -> premultiplied BGRA ([B, G, R, A]) with stride padding.
        let frame = CommittedShmFrame {
            width: 2,
            height: 1,
            stride: 12,
            wl_format: DRM_FORMAT_ABGR8888,
            pixels: vec![
                10, 20, 30, 255, // pixel 0: R=10, G=20, B=30, A=255
                40, 50, 60, 128, // pixel 1: R=40, G=50, B=60, A=128
                99, 99, 99, 99, // stride padding ignored
            ],
        };
        let image = frame.to_render_image().expect("render image");
        assert_eq!(
            image.size(0),
            gpui::size(gpui::DevicePixels(2), gpui::DevicePixels(1))
        );
        assert_eq!(
            image.as_bytes(0).expect("bytes"),
            &[30, 20, 10, 255, 60, 50, 40, 128]
        );
    }

    #[test]
    fn compositor_emits_lifecycle_events_and_frames_over_unix_socket() {
        let dir = std::env::temp_dir().join(format!("suzuri-wl-comp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let socket_path = dir.join("wayland-0");
        let (compositor, events_rx) =
            WaylandCompositor::start(&socket_path).expect("start compositor");

        let stream = UnixStream::connect(&socket_path).expect("connect to wayland socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");

        let mut out = Vec::new();
        let mut reg_payload = Vec::new();
        push_u32(&mut reg_payload, 2);
        out.extend_from_slice(&encode_message(1, 1, &reg_payload));
        let mut sync_payload = Vec::new();
        push_u32(&mut sync_payload, 3);
        out.extend_from_slice(&encode_message(1, 0, &sync_payload));
        send_with_fds(stream.as_raw_fd(), &out, &[]).expect("send registry + sync");

        let mut globals = HashMap::new();
        let mut in_buffer = Vec::new();
        let mut in_fds = VecDeque::new();
        let mut synced = false;
        while !synced {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv");
            assert!(read > 0);
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                let payload = in_buffer[8..size].to_vec();
                in_buffer.drain(..size);
                if obj == 2 && opcode == 0 {
                    let mut off = 0;
                    if let (Some(name), Some(iface), Some(ver)) = (
                        read_u32(&payload, &mut off),
                        read_string(&payload, &mut off),
                        read_u32(&payload, &mut off),
                    ) {
                        globals.insert(iface, (name, ver));
                    }
                } else if obj == 3 && opcode == 0 {
                    synced = true;
                }
            }
        }

        let mut setup = Vec::new();
        for (iface, new_id) in [("wl_compositor", 4u32), ("wl_shm", 5), ("xdg_wm_base", 6)] {
            let (name, ver) = globals[iface];
            let mut p = Vec::new();
            push_u32(&mut p, name);
            push_string(&mut p, iface);
            push_u32(&mut p, ver);
            push_u32(&mut p, new_id);
            setup.extend_from_slice(&encode_message(2, 0, &p));
        }
        setup.extend_from_slice(&encode_message(4, 0, &7u32.to_le_bytes()));
        let mut get_xdg = Vec::new();
        push_u32(&mut get_xdg, 8);
        push_u32(&mut get_xdg, 7);
        setup.extend_from_slice(&encode_message(6, 2, &get_xdg));
        setup.extend_from_slice(&encode_message(8, 1, &9u32.to_le_bytes()));
        let mut title = Vec::new();
        push_string(&mut title, "Demo Window");
        setup.extend_from_slice(&encode_message(9, 2, &title));
        let mut app_id = Vec::new();
        push_string(&mut app_id, "demo-app");
        setup.extend_from_slice(&encode_message(9, 3, &app_id));
        setup.extend_from_slice(&encode_message(7, 6, &[]));
        send_with_fds(stream.as_raw_fd(), &setup, &[]).expect("send surface setup");

        let created = events_rx.recv_blocking().expect("ToplevelCreated");
        let window_id = match created {
            CompositorEvent::ToplevelCreated {
                window_id,
                title,
                app_id,
            } => {
                assert_eq!(title, "Demo Window");
                assert_eq!(app_id, "demo-app");
                window_id
            }
            other => panic!("expected ToplevelCreated, got {other:?}"),
        };

        // Wait for initial configure on client socket.
        let mut configured = false;
        while !configured {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv cfg");
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                in_buffer.drain(..size);
                if obj == 8 && opcode == 0 {
                    configured = true;
                }
            }
        }

        // A block resize calls `configure`, and the client must see the new
        // size on its toplevel. The same size twice sends nothing, so a
        // redraw that does not resize cannot make the client re-layout.
        compositor.configure(window_id, 321, 123);
        assert_eq!(
            recv_toplevel_configure(&stream, &mut in_buffer, &mut in_fds, 9),
            Some((321, 123))
        );
        compositor.configure(window_id, 321, 123);
        assert_eq!(
            recv_toplevel_configure(&stream, &mut in_buffer, &mut in_fds, 9),
            None
        );

        let shm_bytes = vec![0x80u8; 4 * 4 * 4];
        let shm_fd = create_test_memfd(&shm_bytes);
        let mut pool_payload = Vec::new();
        push_u32(&mut pool_payload, 10);
        push_i32(&mut pool_payload, shm_bytes.len() as i32);
        send_with_fds(
            stream.as_raw_fd(),
            &encode_message(5, 0, &pool_payload),
            &[shm_fd.as_raw_fd()],
        )
        .expect("create_pool");

        let mut frame_cmds = Vec::new();
        let mut buf_payload = Vec::new();
        push_u32(&mut buf_payload, 11);
        push_i32(&mut buf_payload, 0);
        push_i32(&mut buf_payload, 4);
        push_i32(&mut buf_payload, 4);
        push_i32(&mut buf_payload, 16);
        push_u32(&mut buf_payload, WL_SHM_FORMAT_ARGB8888);
        frame_cmds.extend_from_slice(&encode_message(10, 0, &buf_payload));
        let mut attach_payload = Vec::new();
        push_u32(&mut attach_payload, 11);
        push_i32(&mut attach_payload, 0);
        push_i32(&mut attach_payload, 0);
        frame_cmds.extend_from_slice(&encode_message(7, 1, &attach_payload));
        frame_cmds.extend_from_slice(&encode_message(7, 6, &[]));
        send_with_fds(stream.as_raw_fd(), &frame_cmds, &[]).expect("commit frame");

        match events_rx.recv_blocking().expect("FrameReady") {
            CompositorEvent::FrameReady(id) => assert_eq!(id, window_id),
            other => panic!("expected FrameReady, got {other:?}"),
        }
        let (seq, frame) = compositor.latest_frame(window_id).expect("latest_frame");
        assert_eq!(seq, 1);
        assert!(frame.to_render_image().is_some());

        compositor.request_close(window_id);
        let mut got_close = false;
        while !got_close {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv close");
            assert!(read > 0);
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                in_buffer.drain(..size);
                if obj == 9 && opcode == 1 {
                    got_close = true;
                }
            }
        }

        drop(stream);
        match events_rx.recv_blocking().expect("ToplevelClosed") {
            CompositorEvent::ToplevelClosed { window_id: closed } => {
                assert_eq!(closed, window_id);
            }
            other => panic!("expected ToplevelClosed, got {other:?}"),
        }

        drop(compositor);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compositor_supports_foot_globals_decorations_post_destroy_shm_and_set_cursor() {
        let dir = std::env::temp_dir().join(format!("suzuri-wl-foot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let socket_path = dir.join("wayland-0");
        let (compositor, events_rx) =
            WaylandCompositor::start(&socket_path).expect("start compositor");

        let stream = UnixStream::connect(&socket_path).expect("connect to wayland socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");

        let mut out = Vec::new();
        let mut reg_payload = Vec::new();
        push_u32(&mut reg_payload, 2);
        out.extend_from_slice(&encode_message(1, 1, &reg_payload));
        let mut sync_payload = Vec::new();
        push_u32(&mut sync_payload, 3);
        out.extend_from_slice(&encode_message(1, 0, &sync_payload));
        send_with_fds(stream.as_raw_fd(), &out, &[]).expect("send registry + sync");

        let mut globals = HashMap::new();
        let mut in_buffer = Vec::new();
        let mut in_fds = VecDeque::new();
        let mut synced = false;
        while !synced {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv");
            assert!(read > 0);
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                let payload = in_buffer[8..size].to_vec();
                in_buffer.drain(..size);
                if obj == 2 && opcode == 0 {
                    let mut off = 0;
                    if let (Some(name), Some(iface), Some(ver)) = (
                        read_u32(&payload, &mut off),
                        read_string(&payload, &mut off),
                        read_u32(&payload, &mut off),
                    ) {
                        globals.insert(iface, (name, ver));
                    }
                } else if obj == 3 && opcode == 0 {
                    synced = true;
                }
            }
        }

        for required in [
            "wl_compositor",
            "wl_shm",
            "xdg_wm_base",
            "wl_seat",
            "wl_output",
            "wl_subcompositor",
            "wl_data_device_manager",
            "zxdg_decoration_manager_v1",
        ] {
            assert!(globals.contains_key(required), "missing global {required}");
        }

        let mut setup = Vec::new();
        for (iface, new_id) in [
            ("wl_compositor", 4u32),
            ("wl_shm", 5),
            ("xdg_wm_base", 6),
            ("wl_seat", 7),
            ("wl_subcompositor", 8),
            ("wl_data_device_manager", 9),
            ("zxdg_decoration_manager_v1", 10),
        ] {
            let (name, ver) = globals[iface];
            let mut payload = Vec::new();
            push_u32(&mut payload, name);
            push_string(&mut payload, iface);
            push_u32(&mut payload, ver);
            push_u32(&mut payload, new_id);
            setup.extend_from_slice(&encode_message(2, 0, &payload));
        }
        setup.extend_from_slice(&encode_message(4, 0, &11u32.to_le_bytes()));
        let mut get_xdg = Vec::new();
        push_u32(&mut get_xdg, 12);
        push_u32(&mut get_xdg, 11);
        setup.extend_from_slice(&encode_message(6, 2, &get_xdg));
        setup.extend_from_slice(&encode_message(12, 1, &13u32.to_le_bytes()));
        let mut get_deco = Vec::new();
        push_u32(&mut get_deco, 14);
        push_u32(&mut get_deco, 13);
        setup.extend_from_slice(&encode_message(10, 1, &get_deco));
        // Bind pointer (15) and call set_cursor (opcode 0), which must not destroy the pointer.
        setup.extend_from_slice(&encode_message(7, 0, &15u32.to_le_bytes()));
        let mut set_cursor = Vec::new();
        push_u32(&mut set_cursor, 1);
        push_u32(&mut set_cursor, 0);
        push_i32(&mut set_cursor, 0);
        push_i32(&mut set_cursor, 0);
        setup.extend_from_slice(&encode_message(15, 0, &set_cursor));
        // Bind keyboard (16).
        setup.extend_from_slice(&encode_message(7, 1, &16u32.to_le_bytes()));
        setup.extend_from_slice(&encode_message(11, 6, &[]));
        let mut title = Vec::new();
        push_string(&mut title, "foot");
        setup.extend_from_slice(&encode_message(13, 2, &title));
        send_with_fds(stream.as_raw_fd(), &setup, &[]).expect("send setup");

        let window_id = match events_rx.recv_blocking().expect("ToplevelCreated") {
            CompositorEvent::ToplevelCreated { window_id, .. } => window_id,
            other => panic!("expected ToplevelCreated, got {other:?}"),
        };

        let mut got_decoration_configure = false;
        let mut got_xkb_keymap = false;
        while !got_decoration_configure || !got_xkb_keymap {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv events");
            assert!(read > 0);
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                let payload = in_buffer[8..size].to_vec();
                in_buffer.drain(..size);
                if obj == 14 && opcode == 0 {
                    let mut off = 0;
                    assert_eq!(read_u32(&payload, &mut off), Some(2));
                    got_decoration_configure = true;
                } else if obj == 16 && opcode == 0 {
                    let mut off = 0;
                    assert_eq!(read_u32(&payload, &mut off), Some(1));
                    let keymap_size = read_u32(&payload, &mut off).expect("keymap size");
                    assert!(keymap_size > 100);
                    assert!(in_fds.pop_front().is_some());
                    got_xkb_keymap = true;
                }
            }
        }

        // Verify pointer object 15 was not destroyed by set_cursor.
        {
            let guard = compositor.shared.lock().expect("lock");
            assert_eq!(guard.clients[0].pointers, vec![15]);
        }

        // Destroy wl_shm_pool BEFORE attaching and committing the buffer.
        let shm_bytes = vec![0x7fu8; 4 * 4 * 4];
        let shm_fd = create_test_memfd(&shm_bytes);
        let mut pool_payload = Vec::new();
        push_u32(&mut pool_payload, 17);
        push_i32(&mut pool_payload, shm_bytes.len() as i32);
        send_with_fds(
            stream.as_raw_fd(),
            &encode_message(5, 0, &pool_payload),
            &[shm_fd.as_raw_fd()],
        )
        .expect("create_pool");

        let mut frame_cmds = Vec::new();
        let mut buf_payload = Vec::new();
        push_u32(&mut buf_payload, 18);
        push_i32(&mut buf_payload, 0);
        push_i32(&mut buf_payload, 4);
        push_i32(&mut buf_payload, 4);
        push_i32(&mut buf_payload, 16);
        push_u32(&mut buf_payload, WL_SHM_FORMAT_ARGB8888);
        frame_cmds.extend_from_slice(&encode_message(17, 0, &buf_payload));
        frame_cmds.extend_from_slice(&encode_message(17, 1, &[])); // wl_shm_pool.destroy
        let mut attach_payload = Vec::new();
        push_u32(&mut attach_payload, 18);
        push_i32(&mut attach_payload, 0);
        push_i32(&mut attach_payload, 0);
        frame_cmds.extend_from_slice(&encode_message(11, 1, &attach_payload));
        frame_cmds.extend_from_slice(&encode_message(11, 6, &[]));
        send_with_fds(stream.as_raw_fd(), &frame_cmds, &[]).expect("commit after pool destroy");

        // Drain possible ToplevelUpdated before FrameReady.
        loop {
            match events_rx.recv_blocking().expect("event") {
                CompositorEvent::FrameReady(id) => {
                    assert_eq!(id, window_id);
                    break;
                }
                CompositorEvent::ToplevelUpdated { .. } => {}
                other => panic!("unexpected event {other:?}"),
            }
        }
        let (_, frame) = compositor.latest_frame(window_id).expect("latest_frame");
        assert_eq!(frame.pixels, shm_bytes);

        drop(stream);
        drop(compositor);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sparse_512mb_shm_pool_copies_high_offset_frame() {
        let pool_size: usize = 512 * 1024 * 1024;
        let offset: usize = 128 * 1024 * 1024;
        let path = std::env::temp_dir().join(format!("suzuri-wl-sparse-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("create sparse file");
        let _ = std::fs::remove_file(&path);
        file.set_len(pool_size as u64).expect("set sparse length");

        let expected = [0x11u8, 0x22, 0x33, 0xff, 0x44, 0x55, 0x66, 0xff];
        let written = unsafe {
            libc::pwrite(
                file.as_raw_fd(),
                expected.as_ptr().cast(),
                expected.len(),
                offset as libc::off_t,
            )
        };
        assert_eq!(written, expected.len() as isize);

        let pool = ShmPoolData::map(file.into(), pool_size).expect("map 512 MiB sparse pool");
        let copied = pool.copy_rect(offset, 4, 2).expect("copy frame");
        assert_eq!(copied, expected);
        assert!(pool.copy_rect(0, 16 * 1024, 5000).is_none());
    }

    #[test]
    fn compositor_implements_auxiliary_foot_protocols_and_text_input() {
        let dir = std::env::temp_dir().join(format!("suzuri-wl-aux-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let socket_path = dir.join("wayland-0");
        let (compositor, events_rx) =
            WaylandCompositor::start(&socket_path).expect("start compositor");

        let stream = UnixStream::connect(&socket_path).expect("connect to wayland socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");

        let mut out = Vec::new();
        out.extend_from_slice(&encode_message(1, 1, &2u32.to_le_bytes()));
        out.extend_from_slice(&encode_message(1, 0, &3u32.to_le_bytes()));
        send_with_fds(stream.as_raw_fd(), &out, &[]).expect("send registry + sync");

        let mut globals = HashMap::new();
        let mut in_buffer = Vec::new();
        let mut in_fds = VecDeque::new();
        let mut synced = false;
        while !synced {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv");
            assert!(read > 0);
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                let payload = in_buffer[8..size].to_vec();
                in_buffer.drain(..size);
                if obj == 2 && opcode == 0 {
                    let mut off = 0;
                    if let (Some(name), Some(iface), Some(ver)) = (
                        read_u32(&payload, &mut off),
                        read_string(&payload, &mut off),
                        read_u32(&payload, &mut off),
                    ) {
                        globals.insert(iface, (name, ver));
                    }
                } else if obj == 3 && opcode == 0 {
                    synced = true;
                }
            }
        }

        for required in [
            "zwp_primary_selection_device_manager_v1",
            "xdg_activation_v1",
            "wp_viewporter",
            "wp_fractional_scale_manager_v1",
            "wp_cursor_shape_manager_v1",
            "xdg_toplevel_icon_manager_v1",
            "zwp_text_input_manager_v3",
        ] {
            assert!(globals.contains_key(required), "missing global {required}");
        }

        let mut setup = Vec::new();
        for (iface, new_id) in [
            ("wl_compositor", 4u32),
            ("xdg_wm_base", 5),
            ("wl_seat", 6),
            ("zwp_primary_selection_device_manager_v1", 7),
            ("xdg_activation_v1", 8),
            ("wp_viewporter", 9),
            ("wp_fractional_scale_manager_v1", 10),
            ("wp_cursor_shape_manager_v1", 11),
            ("xdg_toplevel_icon_manager_v1", 12),
            ("zwp_text_input_manager_v3", 13),
        ] {
            let (name, ver) = globals[iface];
            let mut payload = Vec::new();
            push_u32(&mut payload, name);
            push_string(&mut payload, iface);
            push_u32(&mut payload, ver);
            push_u32(&mut payload, new_id);
            setup.extend_from_slice(&encode_message(2, 0, &payload));
        }

        // Create wl_surface (14), xdg_surface (15), xdg_toplevel (16).
        setup.extend_from_slice(&encode_message(4, 0, &14u32.to_le_bytes()));
        let mut get_xdg = Vec::new();
        push_u32(&mut get_xdg, 15);
        push_u32(&mut get_xdg, 14);
        setup.extend_from_slice(&encode_message(5, 2, &get_xdg));
        setup.extend_from_slice(&encode_message(15, 1, &16u32.to_le_bytes()));

        // Exercise xdg_activation_v1 token request + commit.
        setup.extend_from_slice(&encode_message(8, 1, &17u32.to_le_bytes()));
        setup.extend_from_slice(&encode_message(17, 3, &[]));

        // Exercise wp_fractional_scale_manager_v1.get_fractional_scale.
        let mut get_frac = Vec::new();
        push_u32(&mut get_frac, 18);
        push_u32(&mut get_frac, 14);
        setup.extend_from_slice(&encode_message(10, 1, &get_frac));

        // Bind zwp_text_input_v3 (19).
        let mut get_ti = Vec::new();
        push_u32(&mut get_ti, 19);
        push_u32(&mut get_ti, 6);
        setup.extend_from_slice(&encode_message(13, 1, &get_ti));

        // Commit surface so toplevel is announced.
        setup.extend_from_slice(&encode_message(14, 6, &[]));
        send_with_fds(stream.as_raw_fd(), &setup, &[]).expect("send setup");

        let window_id = match events_rx.recv_blocking().expect("ToplevelCreated") {
            CompositorEvent::ToplevelCreated { window_id, .. } => window_id,
            other => panic!("expected ToplevelCreated, got {other:?}"),
        };

        let mut got_icon_done = false;
        let mut got_activation_token = false;
        let mut got_fractional_scale = false;
        while !got_icon_done || !got_activation_token || !got_fractional_scale {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv");
            assert!(read > 0);
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                let payload = in_buffer[8..size].to_vec();
                in_buffer.drain(..size);
                if obj == 12 && opcode == 1 {
                    got_icon_done = true;
                } else if obj == 17 && opcode == 0 {
                    let mut off = 0;
                    let token = read_string(&payload, &mut off).expect("activation token");
                    assert!(!token.is_empty());
                    got_activation_token = true;
                } else if obj == 18 && opcode == 0 {
                    let mut off = 0;
                    assert_eq!(read_u32(&payload, &mut off), Some(120));
                    got_fractional_scale = true;
                }
            }
        }

        // Before enter/enable, send_text_input_commit returns false.
        assert!(!compositor.send_text_input_commit(window_id, "hello"));

        // Enter surface, then client sends enable + commit on text input (19).
        compositor.send_keyboard_enter(window_id);
        let mut ti_enable = Vec::new();
        ti_enable.extend_from_slice(&encode_message(19, 1, &[]));
        ti_enable.extend_from_slice(&encode_message(19, 7, &[]));
        ti_enable.extend_from_slice(&encode_message(1, 0, &20u32.to_le_bytes()));
        send_with_fds(stream.as_raw_fd(), &ti_enable, &[]).expect("enable text input");

        let mut got_ti_enter = false;
        let mut ti_synced = false;
        while !got_ti_enter || !ti_synced {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv ti");
            assert!(read > 0);
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                let payload = in_buffer[8..size].to_vec();
                in_buffer.drain(..size);
                if obj == 19 && opcode == 0 {
                    let mut off = 0;
                    assert_eq!(read_u32(&payload, &mut off), Some(14));
                    got_ti_enter = true;
                } else if obj == 20 && opcode == 0 {
                    ti_synced = true;
                }
            }
        }

        assert!(compositor.send_text_input_commit(window_id, "hello 世界"));
        let mut committed_text = None;
        let mut done_serial = None;
        while committed_text.is_none() || done_serial.is_none() {
            let mut tmp = [0u8; 4096];
            let read = recv_with_fds(stream.as_raw_fd(), &mut tmp, &mut in_fds).expect("recv commit");
            assert!(read > 0);
            in_buffer.extend_from_slice(&tmp[..read]);
            while in_buffer.len() >= 8 {
                let obj = u32::from_le_bytes(in_buffer[0..4].try_into().unwrap());
                let word = u32::from_le_bytes(in_buffer[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = (word & 0xffff) as u16;
                if in_buffer.len() < size {
                    break;
                }
                let payload = in_buffer[8..size].to_vec();
                in_buffer.drain(..size);
                if obj == 19 && opcode == 3 {
                    let mut off = 0;
                    committed_text = read_string(&payload, &mut off);
                } else if obj == 19 && opcode == 5 {
                    let mut off = 0;
                    done_serial = read_u32(&payload, &mut off);
                }
            }
        }
        assert_eq!(committed_text.as_deref(), Some("hello 世界"));
        assert_eq!(done_serial, Some(1));

        // Leave disables text input until re-enabled.
        compositor.send_keyboard_leave(window_id);
        assert!(!compositor.send_text_input_commit(window_id, "after leave"));

        drop(stream);
        drop(compositor);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
