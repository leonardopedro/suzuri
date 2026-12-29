//! Bounded length-prefixed frame transport for live L9/L10/L12 byte streams.
//!
//! A worker connects a stream to a document block by giving the host the read
//! end of a pipe or socket. One reader thread blocks in `poll` on that
//! descriptor plus a stop pipe, so an idle worker costs no wakeups. Frames are
//! `[u32 big-endian length][payload]`; a length above `MAX_STREAM_FRAME_BYTES`
//! fails closed and ends the stream. Only frame bytes cross the boundary, so
//! no raw GPU or window handle can arrive through this transport.

use std::sync::{Arc, Mutex};

/// Bytes of the big-endian frame length prefix.
pub const FRAME_HEADER_BYTES: usize = 4;
/// Largest frame payload the host accepts. Matches the protocol caps.
pub const MAX_STREAM_FRAME_BYTES: usize = 64 * 1024;

/// Document block renderer a stream feeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamTarget {
    L10,
    L12,
}

/// One event sent from a stream reader thread back to the host loop.
pub enum StreamEvent {
    Frame {
        target: StreamTarget,
        key: usize,
        payload: Vec<u8>,
    },
    Closed {
        target: StreamTarget,
        key: usize,
        error: Option<String>,
    },
}

/// Shared event queue stream readers push to and the host drains.
pub type StreamQueue = Arc<Mutex<Vec<StreamEvent>>>;

/// Callback a reader invokes after it queues an event, so the platform loop
/// wakes from `poll_events`.
pub type WakeHook = Arc<dyn Fn() + Send + Sync>;

/// Incremental decoder for the length-prefixed frame format.
#[derive(Default)]
pub struct FrameDecoder {
    pending: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append freshly read bytes to the pending buffer.
    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// Take the next complete frame. Returns `Ok(None)` when more bytes are
    /// needed and `Err` when the length prefix is over the cap.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, String> {
        if self.pending.len() < FRAME_HEADER_BYTES {
            return Ok(None);
        }
        let mut prefix = [0u8; FRAME_HEADER_BYTES];
        if let Some(head) = self.pending.get(..FRAME_HEADER_BYTES) {
            prefix.copy_from_slice(head);
        }
        let length = u32::from_be_bytes(prefix) as usize;
        if length > MAX_STREAM_FRAME_BYTES {
            self.pending.clear();
            return Err(format!(
                "composer: stream frame of {length} bytes exceeds the {MAX_STREAM_FRAME_BYTES}-byte cap"
            ));
        }
        let end = FRAME_HEADER_BYTES.saturating_add(length);
        if self.pending.len() < end {
            return Ok(None);
        }
        let payload = self
            .pending
            .get(FRAME_HEADER_BYTES..end)
            .map(<[u8]>::to_vec);
        self.pending.drain(..end);
        match payload {
            Some(payload) => Ok(Some(payload)),
            None => Err("composer: stream frame slice is out of range".to_string()),
        }
    }

    /// Bytes held for an incomplete frame.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// Close a descriptor the host has taken ownership of.
#[cfg(unix)]
pub fn close_descriptor(fd: std::os::fd::RawFd) {
    if fd >= 0 {
        unsafe { libc::close(fd) };
    }
}

/// Close a descriptor the host has taken ownership of.
#[cfg(not(unix))]
pub fn close_descriptor(_fd: std::os::fd::RawFd) {}

/// Prefix `payload` with its big-endian length for tests and hosts that write
/// framed streams.
pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, String> {
    let length = u32::try_from(payload.len()).map_err(|_| {
        format!(
            "composer: stream payload of {} bytes exceeds the u32 length prefix",
            payload.len()
        )
    })?;
    let mut frame = Vec::with_capacity(FRAME_HEADER_BYTES + payload.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

#[cfg(unix)]
mod sys {
    use std::io;
    use std::os::fd::RawFd;
    use std::thread::JoinHandle;

    use super::{FrameDecoder, StreamEvent, StreamQueue, StreamTarget, WakeHook};

    /// Owns a descriptor so a failed thread spawn still closes it.
    struct OwnedFd(libc::c_int);

    impl OwnedFd {
        fn raw(&self) -> libc::c_int {
            self.0
        }
    }

    impl Drop for OwnedFd {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe { libc::close(self.0) };
            }
        }
    }

    /// One live stream attached to a document block. Dropping it stops the
    /// reader and closes the stream descriptor.
    pub struct StreamSession {
        stop_write: OwnedFd,
        reader: Option<JoinHandle<()>>,
    }

    impl StreamSession {
        /// Take ownership of `read_fd` and start the reader thread that sends
        /// complete frames to `queue`. The descriptor is closed before an
        /// error returns.
        pub fn spawn(
            target: StreamTarget,
            key: usize,
            read_fd: RawFd,
            queue: StreamQueue,
            wake: Option<WakeHook>,
        ) -> Result<Self, String> {
            let mut pipe = [0 as libc::c_int; 2];
            if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                return Err(format!(
                    "composer: cannot create stream stop pipe: {}",
                    io::Error::last_os_error()
                ));
            }
            let (stop_read, stop_write) = match (pipe.first().copied(), pipe.get(1).copied()) {
                (Some(read), Some(write)) => (OwnedFd(read), OwnedFd(write)),
                _ => {
                    return Err("composer: stream stop pipe returned no descriptors".to_string());
                }
            };
            let read_fd = OwnedFd(read_fd);
            let builder = std::thread::Builder::new().name(format!("composer-stream-{key}"));
            let reader =
                builder.spawn(move || read_loop(target, key, read_fd, stop_read, queue, wake));
            match reader {
                Ok(handle) => Ok(Self {
                    stop_write,
                    reader: Some(handle),
                }),
                Err(error) => Err(format!("composer: cannot start stream reader: {error}")),
            }
        }
    }

    impl Drop for StreamSession {
        fn drop(&mut self) {
            let stop = [1u8];
            unsafe { libc::write(self.stop_write.raw(), stop.as_ptr().cast(), 1) };
            if let Some(reader) = self.reader.take() {
                if reader.join().is_err() {
                    log::warn!("composer: the stream reader thread panicked");
                }
            }
        }
    }

    fn read_loop(
        target: StreamTarget,
        key: usize,
        read_fd: OwnedFd,
        stop_read: OwnedFd,
        queue: StreamQueue,
        wake: Option<WakeHook>,
    ) {
        let mut decoder = FrameDecoder::new();
        let mut buffer = [0u8; 4096];
        let mut failure: Option<String> = None;
        loop {
            let mut poll_fds = [
                libc::pollfd {
                    fd: read_fd.raw(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_read.raw(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let count = poll_fds.len() as libc::nfds_t;
            let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), count, -1) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                failure = Some(format!(
                    "composer: stream poll failed: {}",
                    io::Error::last_os_error()
                ));
                break;
            }
            let stop_revents = poll_fds.get(1).map_or(0, |fd| fd.revents);
            if stop_revents != 0 {
                break;
            }
            let read_revents = poll_fds.first().map_or(0, |fd| fd.revents);
            if read_revents == 0 {
                continue;
            }
            let count = unsafe { libc::read(read_fd.raw(), buffer.as_mut_ptr().cast(), buffer.len()) };
            if count > 0 {
                let length = count as usize;
                if let Some(bytes) = buffer.get(..length) {
                    decoder.push(bytes);
                }
                let mut failed = false;
                loop {
                    match decoder.next_frame() {
                        Ok(Some(payload)) => {
                            push_event(
                                &queue,
                                StreamEvent::Frame {
                                    target,
                                    key,
                                    payload,
                                },
                            );
                            if let Some(wake) = &wake {
                                wake();
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            failure = Some(error);
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    break;
                }
                continue;
            }
            if count == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            failure = Some(format!("composer: stream read failed: {error}"));
            break;
        }
        push_event(
            &queue,
            StreamEvent::Closed {
                target,
                key,
                error: failure,
            },
        );
        if let Some(wake) = &wake {
            wake();
        }
    }

    fn push_event(queue: &StreamQueue, event: StreamEvent) {
        match queue.lock() {
            Ok(mut queued) => queued.push(event),
            Err(_) => log::error!("composer: the stream event queue is poisoned"),
        }
    }
}

#[cfg(unix)]
pub use sys::StreamSession;

#[cfg(not(unix))]
pub struct StreamSession;

#[cfg(not(unix))]
impl StreamSession {
    pub fn spawn(
        _target: StreamTarget,
        _key: usize,
        _read_fd: std::os::fd::RawFd,
        _queue: StreamQueue,
        _wake: Option<WakeHook>,
    ) -> Result<Self, String> {
        Err("composer: live streams need a Unix host".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_decoder_reassembles_split_frames_and_refuses_oversized_ones() {
        let mut decoder = FrameDecoder::new();
        let first = encode_frame(b"hello").expect("encode first");
        let second = encode_frame(b"world").expect("encode second");
        let mut joined = Vec::new();
        joined.extend_from_slice(&first);
        joined.extend_from_slice(&second);

        // A partial header yields nothing yet.
        decoder.push(&joined[..2]);
        assert!(decoder.next_frame().expect("partial header").is_none());
        // A partial payload yields nothing yet.
        decoder.push(&joined[2..FRAME_HEADER_BYTES + 3]);
        assert!(decoder.next_frame().expect("partial payload").is_none());
        decoder.push(&joined[FRAME_HEADER_BYTES + 3..]);
        assert_eq!(decoder.next_frame().expect("first").as_deref(), Some(&b"hello"[..]));
        assert_eq!(decoder.next_frame().expect("second").as_deref(), Some(&b"world"[..]));
        assert!(decoder.next_frame().expect("drained").is_none());
        assert_eq!(decoder.pending_len(), 0);

        // A declared length over the cap fails closed and clears the buffer.
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&((MAX_STREAM_FRAME_BYTES + 1) as u32).to_be_bytes());
        decoder.push(&oversized);
        let error = decoder.next_frame().expect_err("oversized frame");
        assert!(error.contains("exceeds the"));
        assert_eq!(decoder.pending_len(), 0);
    }
}
