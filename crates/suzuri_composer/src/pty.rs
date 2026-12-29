//! Live PTY transport for `mode=pty` terminal blocks.
//!
//! The host opens a pseudo-terminal, forks a shell on the slave side, and
//! reads the master from one thread. The reader blocks in `poll` on the master
//! plus a stop pipe, so an idle shell costs no wakeups and the host loop stays
//! silent until the shell writes output.

use std::sync::{Arc, Mutex};

/// One event sent from a PTY reader thread back to the host loop.
pub enum PtyEvent {
    Output { key: usize, bytes: Vec<u8> },
    Exited { key: usize },
}

/// Shared event queue the reader threads push to and the host drains.
pub type PtyQueue = Arc<Mutex<Vec<PtyEvent>>>;

/// Callback the reader invokes after it queues an event, so the platform loop
/// wakes and paints the new output.
pub type WakeHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(unix)]
mod sys {
    use std::ffi::CString;
    use std::io;
    use std::thread::JoinHandle;

    use super::{PtyEvent, PtyQueue, WakeHook};

    // Bionic's `libc` crate does not export the pty ioctls. Linux uses these
    // asm-generic values on x86_64 and aarch64.
    const TIOCSPTLCK: libc::c_ulong = 0x4004_5431;
    const TIOCGPTN: libc::c_ulong = 0x8004_5430;

    /// A live pseudo-terminal attached to one terminal block.
    pub struct PtySession {
        master: libc::c_int,
        stop_write: libc::c_int,
        pid: libc::pid_t,
        reader: Option<JoinHandle<()>>,
    }

    /// The shell a `mode=pty` block runs when the user attaches it.
    pub fn shell_path() -> &'static str {
        if cfg!(target_os = "android") {
            "/system/bin/sh"
        } else {
            "/bin/sh"
        }
    }

    impl PtySession {
        /// Open a PTY of `cols x rows`, fork `program` on the slave, and start
        /// the reader thread that feeds `queue`.
        pub fn spawn(
            key: usize,
            cols: usize,
            rows: usize,
            program: &str,
            queue: PtyQueue,
            wake: Option<WakeHook>,
        ) -> Result<Self, String> {
            let program = CString::new(program)
                .map_err(|_| "composer: PTY program contains a NUL byte".to_string())?;
            let master = unsafe {
                libc::open(
                    c"/dev/ptmx".as_ptr(),
                    libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
                )
            };
            if master < 0 {
                return Err(format!(
                    "composer: cannot open /dev/ptmx: {}",
                    io::Error::last_os_error()
                ));
            }
            let setup = open_slave(master, cols, rows);
            let (slave, stop_read, stop_write) = match setup {
                Ok(parts) => parts,
                Err(error) => {
                    unsafe { libc::close(master) };
                    return Err(error);
                }
            };
            // SAFETY: `fork` duplicates the process; the child runs only
            // async-signal-safe libc calls before `exec`.
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                let error = io::Error::last_os_error();
                unsafe {
                    libc::close(master);
                    libc::close(slave);
                    libc::close(stop_read);
                    libc::close(stop_write);
                }
                return Err(format!("composer: cannot fork PTY shell: {error}"));
            }
            if pid == 0 {
                // Child. `setsid` makes the slave the controlling terminal so
                // interactive shells enable job control.
                unsafe {
                    libc::close(master);
                    libc::close(stop_read);
                    libc::close(stop_write);
                    libc::setsid();
                    libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                    libc::dup2(slave, 0);
                    libc::dup2(slave, 1);
                    libc::dup2(slave, 2);
                    if slave > 2 {
                        libc::close(slave);
                    }
                    libc::execl(
                        program.as_ptr(),
                        program.as_ptr(),
                        c"-i".as_ptr(),
                        std::ptr::null::<libc::c_char>(),
                    );
                    libc::_exit(127);
                }
            }
            unsafe { libc::close(slave) };
            let reader = std::thread::Builder::new()
                .name(format!("composer-pty-{key}"))
                .spawn(move || read_loop(key, master, stop_read, queue, wake));
            let reader = match reader {
                Ok(handle) => handle,
                Err(error) => {
                    unsafe {
                        libc::close(master);
                        libc::close(stop_read);
                        libc::close(stop_write);
                        libc::kill(pid, libc::SIGKILL);
                        let mut status: libc::c_int = 0;
                        libc::waitpid(pid, &mut status, 0);
                    }
                    return Err(format!("composer: cannot start PTY reader: {error}"));
                }
            };
            Ok(Self {
                master,
                stop_write,
                pid,
                reader: Some(reader),
            })
        }

        /// Write bytes to the terminal's input.
        pub fn write_input(&mut self, bytes: &[u8]) -> Result<usize, String> {
            if bytes.is_empty() {
                return Ok(0);
            }
            let mut written = 0usize;
            while written < bytes.len() {
                let Some(chunk) = bytes.get(written..) else {
                    break;
                };
                let count =
                    unsafe { libc::write(self.master, chunk.as_ptr().cast(), chunk.len()) };
                if count < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(format!("composer: PTY write failed: {error}"));
                }
                if count == 0 {
                    break;
                }
                written = written.saturating_add(count as usize);
            }
            Ok(written)
        }
    }

    fn open_slave(
        master: libc::c_int,
        cols: usize,
        rows: usize,
    ) -> Result<(libc::c_int, libc::c_int, libc::c_int), String> {
        let mut unlock: libc::c_int = 0;
        if unsafe { libc::ioctl(master, TIOCSPTLCK as _, &mut unlock) } != 0 {
            return Err(format!(
                "composer: cannot unlock PTY: {}",
                io::Error::last_os_error()
            ));
        }
        let mut number: libc::c_uint = 0;
        if unsafe { libc::ioctl(master, TIOCGPTN as _, &mut number) } != 0 {
            return Err(format!(
                "composer: cannot read PTY number: {}",
                io::Error::last_os_error()
            ));
        }
        let path = format!("/dev/pts/{number}\0");
        let slave = unsafe {
            libc::open(
                path.as_ptr().cast::<libc::c_char>(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if slave < 0 {
            return Err(format!(
                "composer: cannot open /dev/pts/{number}: {}",
                io::Error::last_os_error()
            ));
        }
        let size = libc::winsize {
            ws_row: rows.clamp(1, u16::MAX as usize) as u16,
            ws_col: cols.clamp(1, u16::MAX as usize) as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe { libc::ioctl(master, libc::TIOCSWINSZ as _, &size) } != 0 {
            let error = io::Error::last_os_error();
            unsafe { libc::close(slave) };
            return Err(format!("composer: cannot size PTY: {error}"));
        }
        let mut pipe = [0 as libc::c_int; 2];
        if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            let error = io::Error::last_os_error();
            unsafe { libc::close(slave) };
            return Err(format!("composer: cannot create PTY stop pipe: {error}"));
        }
        let (stop_read, stop_write) = match (pipe.first().copied(), pipe.get(1).copied()) {
            (Some(read), Some(write)) => (read, write),
            _ => {
                unsafe { libc::close(slave) };
                return Err("composer: PTY stop pipe returned no descriptors".to_string());
            }
        };
        Ok((slave, stop_read, stop_write))
    }

    fn read_loop(
        key: usize,
        master: libc::c_int,
        stop_read: libc::c_int,
        queue: PtyQueue,
        wake: Option<WakeHook>,
    ) {
        loop {
            let mut poll_fds = [
                libc::pollfd {
                    fd: master,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_read,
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
                break;
            }
            let stop_revents = poll_fds.get(1).map_or(0, |fd| fd.revents);
            if stop_revents != 0 {
                break;
            }
            let master_revents = poll_fds.first().map_or(0, |fd| fd.revents);
            if master_revents == 0 {
                continue;
            }
            let mut buffer = [0u8; 4096];
            let count =
                unsafe { libc::read(master, buffer.as_mut_ptr().cast(), buffer.len()) };
            if count > 0 {
                let length = count as usize;
                let Some(bytes) = buffer.get(..length).map(<[u8]>::to_vec) else {
                    break;
                };
                push_event(
                    &queue,
                    PtyEvent::Output {
                        key,
                        bytes,
                    },
                );
                if let Some(wake) = &wake {
                    wake();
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
            break;
        }
        push_event(&queue, PtyEvent::Exited { key });
        if let Some(wake) = &wake {
            wake();
        }
        unsafe { libc::close(stop_read) };
    }

    fn push_event(queue: &PtyQueue, event: PtyEvent) {
        match queue.lock() {
            Ok(mut queued) => queued.push(event),
            Err(_) => log::error!("composer: the terminal event queue is poisoned"),
        }
    }

    impl Drop for PtySession {
        fn drop(&mut self) {
            let stop = [1u8];
            unsafe { libc::write(self.stop_write, stop.as_ptr().cast(), 1) };
            if let Some(reader) = self.reader.take() {
                if reader.join().is_err() {
                    log::warn!("composer: the PTY reader thread panicked");
                }
            }
            unsafe { libc::close(self.stop_write) };
            unsafe { libc::close(self.master) };
            unsafe { libc::kill(self.pid, libc::SIGHUP) };
            let mut status: libc::c_int = 0;
            let reaped = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if reaped == 0 {
                unsafe { libc::kill(self.pid, libc::SIGKILL) };
                let killed = unsafe { libc::waitpid(self.pid, &mut status, 0) };
                if killed < 0 {
                    log::warn!(
                        "composer: cannot reap PTY shell: {}",
                        io::Error::last_os_error()
                    );
                }
            } else if reaped < 0 {
                log::warn!(
                    "composer: cannot reap PTY shell: {}",
                    io::Error::last_os_error()
                );
            }
        }
    }
}

#[cfg(unix)]
pub use sys::{PtySession, shell_path};

#[cfg(not(unix))]
pub fn shell_path() -> &'static str {
    ""
}

#[cfg(not(unix))]
pub struct PtySession;

#[cfg(not(unix))]
impl PtySession {
    pub fn spawn(
        _key: usize,
        _cols: usize,
        _rows: usize,
        _program: &str,
        _queue: PtyQueue,
        _wake: Option<WakeHook>,
    ) -> Result<Self, String> {
        Err("composer: PTY streams need a Unix host".to_string())
    }

    pub fn write_input(&mut self, _bytes: &[u8]) -> Result<usize, String> {
        Err("composer: PTY streams need a Unix host".to_string())
    }
}
