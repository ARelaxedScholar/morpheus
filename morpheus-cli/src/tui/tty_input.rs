//! Level-triggered Unix TTY event reader for the Morpheus TUI.
//!
//! Why this exists instead of `crossterm::event::{poll, read}` on Unix:
//! - `crossterm 0.28`'s default Unix backend (`mio`) registers `STDIN_FILENO`
//!   with edge-triggered `epoll` (`EPOLLET`), reads into a fixed 1,024-byte
//!   buffer, and returns early on the first parsed event without draining the
//!   descriptor to `EAGAIN` (it cannot set `O_NONBLOCK` on `STDIN_FILENO`
//!   because stdin/stdout/stderr share the same open TTY file description).
//! - Whenever an external multiplexer or peer agent (e.g. `herdr pane send-text`
//!   followed by `herdr pane send-keys enter`, or a paste whose trailing `Enter`
//!   crosses a 1,024-byte read boundary) writes more than one 1,024-byte chunk
//!   per `EPOLLIN` edge, the remaining bytes (including `\r` / `Enter`) stay
//!   stranded in the kernel PTY buffer indefinitely until another TTY event
//!   (such as focusing/clicking the tab) triggers a fresh `EPOLLIN` edge.
//! - Using POSIX level-triggered `poll(2)` on the TTY fd plus a non-blocking
//!   `O_CLOEXEC` `SIGWINCH` self-pipe keeps `STDIN_FILENO` flags untouched
//!   while guaranteeing that unread kernel PTY bytes always report `POLLIN`
//!   (including on `poll(Duration::ZERO)` batch drains).

use crossterm::event::Event;
use std::io;
use std::time::Duration;

#[cfg(unix)]
mod unix {
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
        KeyboardEnhancementFlags, MediaKeyCode, ModifierKeyCode, MouseButton, MouseEvent,
        MouseEventKind,
    };
    use std::collections::VecDeque;
    use std::fs::OpenOptions;
    use std::io::{self, Write};
    use std::os::unix::io::{IntoRawFd, RawFd};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::time::{Duration, Instant};

    /// Read chunk size per `read(2)` syscall when `poll(2)` reports `POLLIN`.
    const TTY_READ_BUF_SIZE: usize = 16 * 1024;
    /// Upper bound on bytes drained in a single `drain_ready_tty_bytes` call so
    /// continuous synthetic input cannot starve render or termination checks.
    const MAX_SINGLE_DRAIN_BYTES: usize = 512 * 1024;
    /// Cap non-paste escape sequences so malformed bytes never wedge the buffer.
    const MAX_CSI_SEQ_BYTES: usize = 256;
    /// Cap unterminated bracketed-paste accumulation so corrupt streams cannot OOM.
    const MAX_BRACKETED_PASTE_BYTES: usize = 8 * 1024 * 1024;

    static WINCH_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handle_sigwinch(_sig: libc::c_int) {
        let fd = WINCH_WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            // SAFETY: `libc::write` on a valid non-blocking pipe fd is async-signal-safe.
            unsafe {
                let _ = libc::write(fd, b"W".as_ptr() as *const libc::c_void, 1);
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum InternalEvent {
        Event(Event),
        CursorPosition(u16, u16),
        KeyboardEnhancementFlags(KeyboardEnhancementFlags),
        PrimaryDeviceAttributes,
    }

    pub(super) struct UnixTtyEventReader {
        tty_fd: RawFd,
        close_tty_on_drop: bool,
        winch_read_fd: RawFd,
        winch_write_fd: RawFd,
        prev_sigwinch: Option<libc::sigaction>,
        install_sigwinch: bool,
        read_buf: Box<[u8; TTY_READ_BUF_SIZE]>,
        parser: EscapeParser,
        pending_events: VecDeque<Event>,
        eof_reached: bool,
    }

    impl UnixTtyEventReader {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: `isatty` is a pure descriptor check on `STDIN_FILENO`.
            let (tty_fd, close_tty_on_drop) = if unsafe { libc::isatty(libc::STDIN_FILENO) == 1 } {
                (libc::STDIN_FILENO, false)
            } else {
                let file = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
                let fd = file.into_raw_fd();
                set_cloexec(fd)?;
                (fd, true)
            };

            let (winch_read_fd, winch_write_fd) = create_nonblocking_cloexec_pipe()?;
            WINCH_WRITE_FD.store(winch_write_fd, Ordering::SeqCst);
            let prev_sigwinch = install_sigwinch_handler();

            Ok(Self {
                tty_fd,
                close_tty_on_drop,
                winch_read_fd,
                winch_write_fd,
                prev_sigwinch,
                install_sigwinch: true,
                read_buf: Box::new([0u8; TTY_READ_BUF_SIZE]),
                parser: EscapeParser::default(),
                pending_events: VecDeque::with_capacity(64),
                eof_reached: false,
            })
        }

        #[cfg(test)]
        pub(super) fn from_raw_fd_for_test(tty_fd: RawFd) -> io::Result<Self> {
            let (winch_read_fd, winch_write_fd) = create_nonblocking_cloexec_pipe()?;
            Ok(Self {
                tty_fd,
                close_tty_on_drop: false,
                winch_read_fd,
                winch_write_fd,
                prev_sigwinch: None,
                install_sigwinch: false,
                read_buf: Box::new([0u8; TTY_READ_BUF_SIZE]),
                parser: EscapeParser::default(),
                pending_events: VecDeque::with_capacity(64),
                eof_reached: false,
            })
        }

        /// Probe Kitty keyboard enhancement support (`CSI ? u` followed by DA1
        /// `CSI c`) on the same reader so any early user/multiplexer input that
        /// arrives during startup stays queued in `self.pending_events`.
        pub(super) fn query_keyboard_enhancement(&mut self, timeout: Duration) -> bool {
            const QUERY: &[u8] = b"\x1B[?u\x1B[c";
            let wrote = if self.close_tty_on_drop {
                write_all_fd(self.tty_fd, QUERY)
            } else if self.tty_fd == libc::STDIN_FILENO
                // SAFETY: `isatty` is a pure descriptor check on `STDOUT_FILENO`.
                && unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
            {
                let mut stdout = io::stdout();
                stdout.write_all(QUERY).and_then(|_| stdout.flush())
            } else {
                write_all_fd(self.tty_fd, QUERY)
            };
            if wrote.is_err() {
                return false;
            }

            let deadline = Instant::now() + timeout;
            let mut supported = None;
            while supported.is_none() {
                while let Some(ie) = self.parser.next_internal() {
                    match ie {
                        InternalEvent::KeyboardEnhancementFlags(_) => {
                            supported = Some(true);
                            break;
                        }
                        InternalEvent::PrimaryDeviceAttributes => {
                            // Terminals answer queries in FIFO order: receiving
                            // DA1 without a preceding `CSI ? flags u` means
                            // keyboard enhancement is unsupported.
                            return false;
                        }
                        InternalEvent::Event(ev) => self.pending_events.push_back(ev),
                        InternalEvent::CursorPosition(_, _) => {}
                    }
                }
                if supported.is_some() {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                let rem = deadline.saturating_duration_since(now);
                match self.poll_once_raw(rem) {
                    Ok(true) => {}
                    Ok(false) | Err(_) => {
                        if Instant::now() >= deadline {
                            return false;
                        }
                    }
                }
            }

            // Drain the trailing DA1 reply (`CSI ? ... c`) so it never leaks as
            // user input, preserving any real user events that arrive alongside it.
            let da_deadline = Instant::now() + Duration::from_millis(50);
            loop {
                while let Some(ie) = self.parser.next_internal() {
                    match ie {
                        InternalEvent::PrimaryDeviceAttributes => return true,
                        InternalEvent::Event(ev) => self.pending_events.push_back(ev),
                        InternalEvent::KeyboardEnhancementFlags(_)
                        | InternalEvent::CursorPosition(_, _) => {}
                    }
                }
                let now = Instant::now();
                if now >= da_deadline {
                    break;
                }
                match self.poll_once_raw(da_deadline.saturating_duration_since(now)) {
                    Ok(true) => {}
                    Ok(false) | Err(_) => break,
                }
            }
            true
        }

        pub(super) fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
            self.promote_parsed_events();
            if !self.pending_events.is_empty() {
                return Ok(true);
            }
            if self.eof_reached {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "tty closed"));
            }

            // Always perform at least one zero-timeout level-triggered kernel
            // check so `poll(Duration::ZERO)` drains multi-chunk pastes and
            // rapid multiplexer submissions in a single frame batch.
            if self.poll_once_raw(Duration::ZERO)? {
                self.promote_parsed_events();
                if !self.pending_events.is_empty() {
                    return Ok(true);
                }
                if self.eof_reached {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "tty closed"));
                }
            }
            if timeout.is_zero() {
                return Ok(false);
            }

            let deadline = Instant::now() + timeout;
            loop {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(false);
                }
                let rem = deadline.saturating_duration_since(now);
                let woke = self.poll_once_raw(rem)?;
                self.promote_parsed_events();
                if !self.pending_events.is_empty() {
                    return Ok(true);
                }
                if self.eof_reached {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "tty closed"));
                }
                if !woke {
                    return Ok(false);
                }
            }
        }

        pub(super) fn read(&mut self) -> io::Result<Event> {
            loop {
                self.promote_parsed_events();
                if let Some(ev) = self.pending_events.pop_front() {
                    return Ok(ev);
                }
                if self.eof_reached {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "tty closed"));
                }
                self.poll_blocking_raw()?;
            }
        }

        fn promote_parsed_events(&mut self) {
            while let Some(ie) = self.parser.next_internal() {
                if let InternalEvent::Event(ev) = ie {
                    self.pending_events.push_back(ev);
                }
            }
        }

        fn poll_once_raw(&mut self, timeout: Duration) -> io::Result<bool> {
            let timeout_ms = if timeout.is_zero() {
                0
            } else {
                timeout.as_millis().min(i32::MAX as u128).max(1) as libc::c_int
            };
            self.poll_fds_with_ms(timeout_ms)
        }

        fn poll_blocking_raw(&mut self) -> io::Result<bool> {
            self.poll_fds_with_ms(-1)
        }

        fn poll_fds_with_ms(&mut self, timeout_ms: libc::c_int) -> io::Result<bool> {
            let mut fds = [
                libc::pollfd {
                    fd: self.tty_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.winch_read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` is a valid 2-element stack array for the duration of `libc::poll`.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            if rc == 0 {
                return Ok(false);
            }

            let mut progressed = false;
            let tty_revents = fds[0].revents;
            if (tty_revents & libc::POLLIN) != 0 {
                self.drain_ready_tty_bytes()?;
                progressed = true;
            } else if (tty_revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                self.eof_reached = true;
                progressed = true;
            }

            if (fds[1].revents & libc::POLLIN) != 0 {
                drain_nonblocking_fd(self.winch_read_fd);
                if let Ok((cols, rows)) = crossterm::terminal::size() {
                    self.pending_events.push_back(Event::Resize(cols, rows));
                }
                progressed = true;
            }

            Ok(progressed)
        }

        /// Drain all currently readable bytes from `self.tty_fd` without ever
        /// mutating `O_NONBLOCK` on `STDIN_FILENO` (which shares its open file
        /// description with `STDOUT_FILENO` and `STDERR_FILENO`).
        fn drain_ready_tty_bytes(&mut self) -> io::Result<()> {
            let mut drained = 0usize;
            while drained < MAX_SINGLE_DRAIN_BYTES && poll_fd_readable(self.tty_fd)? {
                let n = read_once(self.tty_fd, &mut *self.read_buf)?;
                if n == 0 {
                    self.eof_reached = true;
                    break;
                }
                drained = drained.saturating_add(n);
                let more_in_kernel = poll_fd_readable(self.tty_fd).unwrap_or(false);
                self.parser.advance(&self.read_buf[..n], more_in_kernel);
            }
            Ok(())
        }
    }

    impl Drop for UnixTtyEventReader {
        fn drop(&mut self) {
            if self.install_sigwinch {
                let _ = WINCH_WRITE_FD.compare_exchange(
                    self.winch_write_fd,
                    -1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                if let Some(prev) = self.prev_sigwinch.take() {
                    // SAFETY: restoring the exact `sigaction` returned when installed.
                    unsafe {
                        let _ = libc::sigaction(libc::SIGWINCH, &prev, std::ptr::null_mut());
                    }
                }
            }
            // SAFETY: closing owned pipe descriptors (and `/dev/tty` only when owned).
            unsafe {
                if self.winch_read_fd >= 0 {
                    let _ = libc::close(self.winch_read_fd);
                }
                if self.winch_write_fd >= 0 {
                    let _ = libc::close(self.winch_write_fd);
                }
                if self.close_tty_on_drop && self.tty_fd >= 0 {
                    let _ = libc::close(self.tty_fd);
                }
            }
        }
    }

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fcntl(F_GETFD / F_SETFD)` on a valid newly opened fd.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn set_nonblocking(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fcntl(F_GETFL / F_SETFL)` on a valid newly opened private pipe fd.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn create_nonblocking_cloexec_pipe() -> io::Result<(RawFd, RawFd)> {
        let mut fds = [-1 as RawFd; 2];
        // SAFETY: `fds` points to 2 `c_int` slots.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let init = (|| -> io::Result<()> {
            set_cloexec(fds[0])?;
            set_cloexec(fds[1])?;
            set_nonblocking(fds[0])?;
            set_nonblocking(fds[1])?;
            Ok(())
        })();
        if let Err(err) = init {
            // SAFETY: closing newly created pipe fds on setup failure.
            unsafe {
                let _ = libc::close(fds[0]);
                let _ = libc::close(fds[1]);
            }
            return Err(err);
        }
        Ok((fds[0], fds[1]))
    }

    fn install_sigwinch_handler() -> Option<libc::sigaction> {
        // SAFETY: `sigaction` is POD; `SA_RESTART` avoids spurious `EINTR` on
        // unrelated blocking writes while the self-pipe wakes `poll(2)` directly.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle_sigwinch as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = libc::SA_RESTART;
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGWINCH, &action, &mut prev) == 0 {
                Some(prev)
            } else {
                None
            }
        }
    }

    fn drain_nonblocking_fd(fd: RawFd) {
        let mut buf = [0u8; 256];
        loop {
            // SAFETY: `buf` is valid writable stack storage; `fd` is a non-blocking pipe.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    fn poll_fd_readable(fd: RawFd) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: `pfd` is a valid single `pollfd`.
            let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Ok(false);
            }
            return Ok((pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0);
        }
    }

    fn read_once(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: `buf` is valid mutable memory of length `buf.len()`.
            let rc = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(0);
                }
                return Err(err);
            }
            return Ok(rc as usize);
        }
    }

    fn write_all_fd(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            // SAFETY: `bytes` is a valid readable slice for the duration of `libc::write`.
            let rc = unsafe { libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len()) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write bytes to tty fd",
                ));
            }
            bytes = &bytes[rc as usize..];
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Incremental ANSI / Kitty / Mouse / Bracketed-Paste / UTF-8 Event Parser
    // -------------------------------------------------------------------------

    #[derive(Default)]
    pub(crate) struct EscapeParser {
        buffer: Vec<u8>,
        internal_events: VecDeque<InternalEvent>,
    }

    impl EscapeParser {
        pub(crate) fn advance(&mut self, bytes: &[u8], more_after_chunk: bool) {
            for (idx, &byte) in bytes.iter().enumerate() {
                let more = idx + 1 < bytes.len() || more_after_chunk;

                // Handle back-to-back ESC (`\x1B\x1B...`, e.g. pressing Esc right
                // before an arrow key `\x1B[A`) without swallowing the second
                // sequence's leading `\x1B`.
                if self.buffer.as_slice() == b"\x1B" && byte == b'\x1B' {
                    self.internal_events
                        .push_back(InternalEvent::Event(Event::Key(KeyCode::Esc.into())));
                    if !more {
                        self.internal_events
                            .push_back(InternalEvent::Event(Event::Key(KeyCode::Esc.into())));
                        self.buffer.clear();
                    }
                    continue;
                }

                self.buffer.push(byte);

                match parse_event(&self.buffer, more) {
                    Ok(Some(ie)) => {
                        self.internal_events.push_back(ie);
                        self.buffer.clear();
                    }
                    Ok(None) => {
                        if self.buffer.starts_with(b"\x1B[200~") {
                            if self.buffer.len() >= MAX_BRACKETED_PASTE_BYTES {
                                let paste = String::from_utf8_lossy(&self.buffer[6..]).into_owned();
                                self.internal_events
                                    .push_back(InternalEvent::Event(Event::Paste(paste)));
                                self.buffer.clear();
                            }
                        } else if self.buffer.len() >= MAX_CSI_SEQ_BYTES {
                            self.buffer.clear();
                        }
                    }
                    Err(_) => {
                        self.buffer.clear();
                    }
                }
            }
        }

        pub(crate) fn next_internal(&mut self) -> Option<InternalEvent> {
            self.internal_events.pop_front()
        }
    }

    fn parse_err() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, "could not parse terminal event")
    }

    pub(crate) fn parse_event(
        buffer: &[u8],
        input_available: bool,
    ) -> io::Result<Option<InternalEvent>> {
        if buffer.is_empty() {
            return Ok(None);
        }

        match buffer[0] {
            b'\x1B' => {
                if buffer.len() == 1 {
                    if input_available {
                        Ok(None)
                    } else {
                        Ok(Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into()))))
                    }
                } else {
                    match buffer[1] {
                        b'O' => {
                            if buffer.len() == 2 {
                                Ok(None)
                            } else {
                                match buffer[2] {
                                    b'D' => Ok(Some(InternalEvent::Event(Event::Key(
                                        KeyCode::Left.into(),
                                    )))),
                                    b'C' => Ok(Some(InternalEvent::Event(Event::Key(
                                        KeyCode::Right.into(),
                                    )))),
                                    b'A' => Ok(Some(InternalEvent::Event(Event::Key(
                                        KeyCode::Up.into(),
                                    )))),
                                    b'B' => Ok(Some(InternalEvent::Event(Event::Key(
                                        KeyCode::Down.into(),
                                    )))),
                                    b'H' => Ok(Some(InternalEvent::Event(Event::Key(
                                        KeyCode::Home.into(),
                                    )))),
                                    b'F' => Ok(Some(InternalEvent::Event(Event::Key(
                                        KeyCode::End.into(),
                                    )))),
                                    b'M' => Ok(Some(InternalEvent::Event(Event::Key(
                                        KeyCode::Enter.into(),
                                    )))),
                                    val @ b'P'..=b'S' => Ok(Some(InternalEvent::Event(
                                        Event::Key(KeyCode::F(1 + val - b'P').into()),
                                    ))),
                                    _ => Err(parse_err()),
                                }
                            }
                        }
                        b'[' => parse_csi(buffer),
                        b'\x1B' => Ok(Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))),
                        _ => parse_event(&buffer[1..], input_available).map(|opt| {
                            opt.map(|ev| match ev {
                                InternalEvent::Event(Event::Key(mut key_event)) => {
                                    key_event.modifiers |= KeyModifiers::ALT;
                                    InternalEvent::Event(Event::Key(key_event))
                                }
                                other => other,
                            })
                        }),
                    }
                }
            }
            b'\r' => Ok(Some(InternalEvent::Event(Event::Key(
                KeyCode::Enter.into(),
            )))),
            b'\t' => Ok(Some(InternalEvent::Event(Event::Key(KeyCode::Tab.into())))),
            b'\x7F' => Ok(Some(InternalEvent::Event(Event::Key(
                KeyCode::Backspace.into(),
            )))),
            c @ b'\x01'..=b'\x1A' => Ok(Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                KeyCode::Char((c - 0x01 + b'a') as char),
                KeyModifiers::CONTROL,
            ))))),
            c @ b'\x1C'..=b'\x1F' => Ok(Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                KeyCode::Char((c - 0x1C + b'4') as char),
                KeyModifiers::CONTROL,
            ))))),
            b'\0' => Ok(Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                KeyCode::Char(' '),
                KeyModifiers::CONTROL,
            ))))),
            _ => parse_utf8_char(buffer).map(|maybe_char| {
                maybe_char
                    .map(KeyCode::Char)
                    .map(char_code_to_event)
                    .map(Event::Key)
                    .map(InternalEvent::Event)
            }),
        }
    }

    fn char_code_to_event(code: KeyCode) -> KeyEvent {
        let modifiers = match code {
            KeyCode::Char(c) if c.is_uppercase() => KeyModifiers::SHIFT,
            _ => KeyModifiers::empty(),
        };
        KeyEvent::new(code, modifiers)
    }

    fn parse_csi(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        debug_assert!(buffer.starts_with(b"\x1B["));
        if buffer.len() == 2 {
            return Ok(None);
        }

        let input_event = match buffer[2] {
            b'[' => {
                if buffer.len() == 3 {
                    None
                } else {
                    match buffer[3] {
                        val @ b'A'..=b'E' => Some(Event::Key(KeyCode::F(1 + val - b'A').into())),
                        _ => return Err(parse_err()),
                    }
                }
            }
            b'D' => Some(Event::Key(KeyCode::Left.into())),
            b'C' => Some(Event::Key(KeyCode::Right.into())),
            b'A' => Some(Event::Key(KeyCode::Up.into())),
            b'B' => Some(Event::Key(KeyCode::Down.into())),
            b'H' => Some(Event::Key(KeyCode::Home.into())),
            b'F' => Some(Event::Key(KeyCode::End.into())),
            b'Z' => Some(Event::Key(KeyEvent::new_with_kind(
                KeyCode::BackTab,
                KeyModifiers::SHIFT,
                KeyEventKind::Press,
            ))),
            b'M' => return parse_csi_normal_mouse(buffer),
            b'<' => return parse_csi_sgr_mouse(buffer),
            b'I' => Some(Event::FocusGained),
            b'O' => Some(Event::FocusLost),
            b';' => {
                let last = buffer[buffer.len() - 1];
                if !(64..=126).contains(&last) {
                    None
                } else {
                    return parse_csi_modifier_key_code(buffer);
                }
            }
            b'P' => Some(Event::Key(KeyCode::F(1).into())),
            b'Q' => Some(Event::Key(KeyCode::F(2).into())),
            b'R' => Some(Event::Key(KeyCode::F(3).into())),
            b'S' => Some(Event::Key(KeyCode::F(4).into())),
            b'?' => {
                if buffer.len() == 3 {
                    return Ok(None);
                }
                let last = buffer[buffer.len() - 1];
                if !(64..=126).contains(&last) {
                    return Ok(None);
                }
                match last {
                    b'u' => return parse_csi_keyboard_enhancement_flags(buffer),
                    b'c' => return Ok(Some(InternalEvent::PrimaryDeviceAttributes)),
                    _ => return Err(parse_err()),
                }
            }
            b'0'..=b'9' => {
                if buffer.starts_with(b"\x1B[200~") {
                    return parse_csi_bracketed_paste(buffer);
                }
                if buffer.len() == 3 {
                    None
                } else {
                    let last_byte = buffer[buffer.len() - 1];
                    if !(64..=126).contains(&last_byte) {
                        None
                    } else {
                        match last_byte {
                            b'M' => return parse_csi_rxvt_mouse(buffer),
                            b'~' => return parse_csi_special_key_code(buffer),
                            b'u' => return parse_csi_u_encoded_key_code(buffer),
                            b'R' => return parse_csi_cursor_position(buffer),
                            _ => return parse_csi_modifier_key_code(buffer),
                        }
                    }
                }
            }
            _ => return Err(parse_err()),
        };

        Ok(input_event.map(InternalEvent::Event))
    }

    fn next_parsed<T: std::str::FromStr>(iter: &mut dyn Iterator<Item = &str>) -> io::Result<T> {
        iter.next()
            .ok_or_else(parse_err)?
            .parse::<T>()
            .map_err(|_| parse_err())
    }

    fn modifier_and_kind_parsed(iter: &mut dyn Iterator<Item = &str>) -> io::Result<(u8, u8)> {
        let mut sub_split = iter.next().ok_or_else(parse_err)?.split(':');
        let modifier_mask = next_parsed::<u8>(&mut sub_split)?;
        if let Ok(kind_code) = next_parsed::<u8>(&mut sub_split) {
            Ok((modifier_mask, kind_code))
        } else {
            Ok((modifier_mask, 1))
        }
    }

    fn parse_csi_cursor_position(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        let s = std::str::from_utf8(&buffer[2..buffer.len() - 1]).map_err(|_| parse_err())?;
        let mut split = s.split(';');
        let y = next_parsed::<u16>(&mut split)?.saturating_sub(1);
        let x = next_parsed::<u16>(&mut split)?.saturating_sub(1);
        Ok(Some(InternalEvent::CursorPosition(x, y)))
    }

    fn parse_csi_keyboard_enhancement_flags(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        if buffer.len() < 5 {
            return Ok(None);
        }
        let raw = std::str::from_utf8(&buffer[3..buffer.len() - 1]).map_err(|_| parse_err())?;
        let bits = raw
            .split(';')
            .next()
            .unwrap_or("0")
            .parse::<u8>()
            .unwrap_or(buffer[3]);
        let mut flags = KeyboardEnhancementFlags::empty();
        if bits & 1 != 0 {
            flags |= KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
        }
        if bits & 2 != 0 {
            flags |= KeyboardEnhancementFlags::REPORT_EVENT_TYPES;
        }
        if bits & 4 != 0 {
            flags |= KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
        }
        if bits & 8 != 0 {
            flags |= KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
        }
        Ok(Some(InternalEvent::KeyboardEnhancementFlags(flags)))
    }

    fn parse_modifiers(mask: u8) -> KeyModifiers {
        let modifier_mask = mask.saturating_sub(1);
        let mut modifiers = KeyModifiers::empty();
        if modifier_mask & 1 != 0 {
            modifiers |= KeyModifiers::SHIFT;
        }
        if modifier_mask & 2 != 0 {
            modifiers |= KeyModifiers::ALT;
        }
        if modifier_mask & 4 != 0 {
            modifiers |= KeyModifiers::CONTROL;
        }
        if modifier_mask & 8 != 0 {
            modifiers |= KeyModifiers::SUPER;
        }
        if modifier_mask & 16 != 0 {
            modifiers |= KeyModifiers::HYPER;
        }
        if modifier_mask & 32 != 0 {
            modifiers |= KeyModifiers::META;
        }
        modifiers
    }

    fn parse_modifiers_to_state(mask: u8) -> KeyEventState {
        let modifier_mask = mask.saturating_sub(1);
        let mut state = KeyEventState::empty();
        if modifier_mask & 64 != 0 {
            state |= KeyEventState::CAPS_LOCK;
        }
        if modifier_mask & 128 != 0 {
            state |= KeyEventState::NUM_LOCK;
        }
        state
    }

    fn parse_key_event_kind(kind: u8) -> KeyEventKind {
        match kind {
            1 => KeyEventKind::Press,
            2 => KeyEventKind::Repeat,
            3 => KeyEventKind::Release,
            _ => KeyEventKind::Press,
        }
    }

    fn parse_csi_modifier_key_code(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        let s = std::str::from_utf8(&buffer[2..buffer.len() - 1]).map_err(|_| parse_err())?;
        let mut split = s.split(';');
        split.next();

        let (modifiers, kind) =
            if let Ok((modifier_mask, kind_code)) = modifier_and_kind_parsed(&mut split) {
                (
                    parse_modifiers(modifier_mask),
                    parse_key_event_kind(kind_code),
                )
            } else if buffer.len() > 3 {
                (
                    parse_modifiers(
                        (buffer[buffer.len() - 2] as char)
                            .to_digit(10)
                            .ok_or_else(parse_err)? as u8,
                    ),
                    KeyEventKind::Press,
                )
            } else {
                (KeyModifiers::NONE, KeyEventKind::Press)
            };
        let key = buffer[buffer.len() - 1];
        let keycode = match key {
            b'A' => KeyCode::Up,
            b'B' => KeyCode::Down,
            b'C' => KeyCode::Right,
            b'D' => KeyCode::Left,
            b'F' => KeyCode::End,
            b'H' => KeyCode::Home,
            b'P' => KeyCode::F(1),
            b'Q' => KeyCode::F(2),
            b'R' => KeyCode::F(3),
            b'S' => KeyCode::F(4),
            b'Z' => KeyCode::BackTab,
            _ => return Err(parse_err()),
        };

        Ok(Some(InternalEvent::Event(Event::Key(
            KeyEvent::new_with_kind(keycode, modifiers, kind),
        ))))
    }

    fn translate_functional_key_code(codepoint: u32) -> Option<(KeyCode, KeyEventState)> {
        if let Some(keycode) = match codepoint {
            57399 => Some(KeyCode::Char('0')),
            57400 => Some(KeyCode::Char('1')),
            57401 => Some(KeyCode::Char('2')),
            57402 => Some(KeyCode::Char('3')),
            57403 => Some(KeyCode::Char('4')),
            57404 => Some(KeyCode::Char('5')),
            57405 => Some(KeyCode::Char('6')),
            57406 => Some(KeyCode::Char('7')),
            57407 => Some(KeyCode::Char('8')),
            57408 => Some(KeyCode::Char('9')),
            57409 => Some(KeyCode::Char('.')),
            57410 => Some(KeyCode::Char('/')),
            57411 => Some(KeyCode::Char('*')),
            57412 => Some(KeyCode::Char('-')),
            57413 => Some(KeyCode::Char('+')),
            57414 => Some(KeyCode::Enter),
            57415 => Some(KeyCode::Char('=')),
            57416 => Some(KeyCode::Char(',')),
            57417 => Some(KeyCode::Left),
            57418 => Some(KeyCode::Right),
            57419 => Some(KeyCode::Up),
            57420 => Some(KeyCode::Down),
            57421 => Some(KeyCode::PageUp),
            57422 => Some(KeyCode::PageDown),
            57423 => Some(KeyCode::Home),
            57424 => Some(KeyCode::End),
            57425 => Some(KeyCode::Insert),
            57426 => Some(KeyCode::Delete),
            57427 => Some(KeyCode::KeypadBegin),
            _ => None,
        } {
            return Some((keycode, KeyEventState::KEYPAD));
        }

        let keycode = match codepoint {
            57358 => Some(KeyCode::CapsLock),
            57359 => Some(KeyCode::ScrollLock),
            57360 => Some(KeyCode::NumLock),
            57361 => Some(KeyCode::PrintScreen),
            57362 => Some(KeyCode::Pause),
            57363 => Some(KeyCode::Menu),
            57376..=57398 => Some(KeyCode::F((codepoint - 57376 + 13) as u8)),
            57428 => Some(KeyCode::Media(MediaKeyCode::Play)),
            57429 => Some(KeyCode::Media(MediaKeyCode::Pause)),
            57430 => Some(KeyCode::Media(MediaKeyCode::PlayPause)),
            57431 => Some(KeyCode::Media(MediaKeyCode::Reverse)),
            57432 => Some(KeyCode::Media(MediaKeyCode::Stop)),
            57433 => Some(KeyCode::Media(MediaKeyCode::FastForward)),
            57434 => Some(KeyCode::Media(MediaKeyCode::Rewind)),
            57435 => Some(KeyCode::Media(MediaKeyCode::TrackNext)),
            57436 => Some(KeyCode::Media(MediaKeyCode::TrackPrevious)),
            57437 => Some(KeyCode::Media(MediaKeyCode::Record)),
            57438 => Some(KeyCode::Media(MediaKeyCode::LowerVolume)),
            57439 => Some(KeyCode::Media(MediaKeyCode::RaiseVolume)),
            57440 => Some(KeyCode::Media(MediaKeyCode::MuteVolume)),
            57441 => Some(KeyCode::Modifier(ModifierKeyCode::LeftShift)),
            57442 => Some(KeyCode::Modifier(ModifierKeyCode::LeftControl)),
            57443 => Some(KeyCode::Modifier(ModifierKeyCode::LeftAlt)),
            57444 => Some(KeyCode::Modifier(ModifierKeyCode::LeftSuper)),
            57445 => Some(KeyCode::Modifier(ModifierKeyCode::LeftHyper)),
            57446 => Some(KeyCode::Modifier(ModifierKeyCode::LeftMeta)),
            57447 => Some(KeyCode::Modifier(ModifierKeyCode::RightShift)),
            57448 => Some(KeyCode::Modifier(ModifierKeyCode::RightControl)),
            57449 => Some(KeyCode::Modifier(ModifierKeyCode::RightAlt)),
            57450 => Some(KeyCode::Modifier(ModifierKeyCode::RightSuper)),
            57451 => Some(KeyCode::Modifier(ModifierKeyCode::RightHyper)),
            57452 => Some(KeyCode::Modifier(ModifierKeyCode::RightMeta)),
            57453 => Some(KeyCode::Modifier(ModifierKeyCode::IsoLevel3Shift)),
            57454 => Some(KeyCode::Modifier(ModifierKeyCode::IsoLevel5Shift)),
            _ => None,
        }?;
        Some((keycode, KeyEventState::empty()))
    }

    fn parse_csi_u_encoded_key_code(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        let s = std::str::from_utf8(&buffer[2..buffer.len() - 1]).map_err(|_| parse_err())?;
        let mut split = s.split(';');
        let mut codepoints = split.next().ok_or_else(parse_err)?.split(':');
        let codepoint = codepoints
            .next()
            .ok_or_else(parse_err)?
            .parse::<u32>()
            .map_err(|_| parse_err())?;

        let (mut modifiers, kind, state_from_modifiers) =
            if let Ok((modifier_mask, kind_code)) = modifier_and_kind_parsed(&mut split) {
                (
                    parse_modifiers(modifier_mask),
                    parse_key_event_kind(kind_code),
                    parse_modifiers_to_state(modifier_mask),
                )
            } else {
                (KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE)
            };

        let (mut keycode, state_from_keycode) =
            if let Some((special, state)) = translate_functional_key_code(codepoint) {
                (special, state)
            } else if let Some(c) = char::from_u32(codepoint) {
                let code = match c {
                    '\x1B' => KeyCode::Esc,
                    '\r' => KeyCode::Enter,
                    '\t' => {
                        if modifiers.contains(KeyModifiers::SHIFT) {
                            KeyCode::BackTab
                        } else {
                            KeyCode::Tab
                        }
                    }
                    '\x7F' => KeyCode::Backspace,
                    _ => KeyCode::Char(c),
                };
                (code, KeyEventState::empty())
            } else {
                return Err(parse_err());
            };

        if let KeyCode::Modifier(modifier_keycode) = keycode {
            match modifier_keycode {
                ModifierKeyCode::LeftAlt | ModifierKeyCode::RightAlt => {
                    modifiers.set(KeyModifiers::ALT, true);
                }
                ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl => {
                    modifiers.set(KeyModifiers::CONTROL, true);
                }
                ModifierKeyCode::LeftShift | ModifierKeyCode::RightShift => {
                    modifiers.set(KeyModifiers::SHIFT, true);
                }
                ModifierKeyCode::LeftSuper | ModifierKeyCode::RightSuper => {
                    modifiers.set(KeyModifiers::SUPER, true);
                }
                ModifierKeyCode::LeftHyper | ModifierKeyCode::RightHyper => {
                    modifiers.set(KeyModifiers::HYPER, true);
                }
                ModifierKeyCode::LeftMeta | ModifierKeyCode::RightMeta => {
                    modifiers.set(KeyModifiers::META, true);
                }
                _ => {}
            }
        }

        if modifiers.contains(KeyModifiers::SHIFT) {
            if let Some(shifted_c) = codepoints
                .next()
                .and_then(|cp| cp.parse::<u32>().ok())
                .and_then(char::from_u32)
            {
                keycode = KeyCode::Char(shifted_c);
                modifiers.set(KeyModifiers::SHIFT, false);
            }
        }

        Ok(Some(InternalEvent::Event(Event::Key(
            KeyEvent::new_with_kind_and_state(
                keycode,
                modifiers,
                kind,
                state_from_keycode | state_from_modifiers,
            ),
        ))))
    }

    fn parse_csi_special_key_code(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        let s = std::str::from_utf8(&buffer[2..buffer.len() - 1]).map_err(|_| parse_err())?;
        let mut split = s.split(';');
        let first = next_parsed::<u8>(&mut split)?;

        let (modifiers, kind, state) =
            if let Ok((modifier_mask, kind_code)) = modifier_and_kind_parsed(&mut split) {
                (
                    parse_modifiers(modifier_mask),
                    parse_key_event_kind(kind_code),
                    parse_modifiers_to_state(modifier_mask),
                )
            } else {
                (KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE)
            };

        let keycode = match first {
            1 | 7 => KeyCode::Home,
            2 => KeyCode::Insert,
            3 => KeyCode::Delete,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            v @ 11..=15 => KeyCode::F(v - 10),
            v @ 17..=21 => KeyCode::F(v - 11),
            v @ 23..=26 => KeyCode::F(v - 12),
            v @ 28..=29 => KeyCode::F(v - 15),
            v @ 31..=34 => KeyCode::F(v - 17),
            _ => return Err(parse_err()),
        };

        Ok(Some(InternalEvent::Event(Event::Key(
            KeyEvent::new_with_kind_and_state(keycode, modifiers, kind, state),
        ))))
    }

    fn parse_csi_rxvt_mouse(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        let s = std::str::from_utf8(&buffer[2..buffer.len() - 1]).map_err(|_| parse_err())?;
        let mut split = s.split(';');
        let cb = next_parsed::<u8>(&mut split)?
            .checked_sub(32)
            .ok_or_else(parse_err)?;
        let (kind, modifiers) = parse_cb(cb)?;
        let cx = next_parsed::<u16>(&mut split)?.saturating_sub(1);
        let cy = next_parsed::<u16>(&mut split)?.saturating_sub(1);
        Ok(Some(InternalEvent::Event(Event::Mouse(MouseEvent {
            kind,
            column: cx,
            row: cy,
            modifiers,
        }))))
    }

    fn parse_csi_normal_mouse(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        if buffer.len() < 6 {
            return Ok(None);
        }
        let cb = buffer[3].checked_sub(32).ok_or_else(parse_err)?;
        let (kind, modifiers) = parse_cb(cb)?;
        let cx = u16::from(buffer[4].saturating_sub(32)).saturating_sub(1);
        let cy = u16::from(buffer[5].saturating_sub(32)).saturating_sub(1);
        Ok(Some(InternalEvent::Event(Event::Mouse(MouseEvent {
            kind,
            column: cx,
            row: cy,
            modifiers,
        }))))
    }

    fn parse_csi_sgr_mouse(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        let last = buffer[buffer.len() - 1];
        if !(64..=126).contains(&last) {
            return Ok(None);
        }
        if last != b'm' && last != b'M' {
            return Err(parse_err());
        }
        let s = std::str::from_utf8(&buffer[3..buffer.len() - 1]).map_err(|_| parse_err())?;
        let mut split = s.split(';');
        let cb = next_parsed::<u8>(&mut split)?;
        let (kind, modifiers) = parse_cb(cb)?;
        let cx = next_parsed::<u16>(&mut split)?.saturating_sub(1);
        let cy = next_parsed::<u16>(&mut split)?.saturating_sub(1);
        let kind = if buffer.last() == Some(&b'm') {
            match kind {
                MouseEventKind::Down(button) => MouseEventKind::Up(button),
                other => other,
            }
        } else {
            kind
        };
        Ok(Some(InternalEvent::Event(Event::Mouse(MouseEvent {
            kind,
            column: cx,
            row: cy,
            modifiers,
        }))))
    }

    fn parse_cb(cb: u8) -> io::Result<(MouseEventKind, KeyModifiers)> {
        let button_number = (cb & 0b0000_0011) | ((cb & 0b1100_0000) >> 4);
        let dragging = cb & 0b0010_0000 == 0b0010_0000;
        let kind = match (button_number, dragging) {
            (0, false) => MouseEventKind::Down(MouseButton::Left),
            (1, false) => MouseEventKind::Down(MouseButton::Middle),
            (2, false) => MouseEventKind::Down(MouseButton::Right),
            (0, true) => MouseEventKind::Drag(MouseButton::Left),
            (1, true) => MouseEventKind::Drag(MouseButton::Middle),
            (2, true) => MouseEventKind::Drag(MouseButton::Right),
            (3, false) => MouseEventKind::Up(MouseButton::Left),
            (3, true) | (4, true) | (5, true) => MouseEventKind::Moved,
            (4, false) => MouseEventKind::ScrollUp,
            (5, false) => MouseEventKind::ScrollDown,
            (6, false) => MouseEventKind::ScrollLeft,
            (7, false) => MouseEventKind::ScrollRight,
            _ => return Err(parse_err()),
        };
        let mut modifiers = KeyModifiers::empty();
        if cb & 0b0000_0100 != 0 {
            modifiers |= KeyModifiers::SHIFT;
        }
        if cb & 0b0000_1000 != 0 {
            modifiers |= KeyModifiers::ALT;
        }
        if cb & 0b0001_0000 != 0 {
            modifiers |= KeyModifiers::CONTROL;
        }
        Ok((kind, modifiers))
    }

    fn parse_csi_bracketed_paste(buffer: &[u8]) -> io::Result<Option<InternalEvent>> {
        if !buffer.ends_with(b"\x1B[201~") {
            Ok(None)
        } else {
            let paste = String::from_utf8_lossy(&buffer[6..buffer.len() - 6]).into_owned();
            Ok(Some(InternalEvent::Event(Event::Paste(paste))))
        }
    }

    fn parse_utf8_char(buffer: &[u8]) -> io::Result<Option<char>> {
        match std::str::from_utf8(buffer) {
            Ok(s) => s.chars().next().ok_or_else(parse_err).map(Some),
            Err(_) => {
                let required_bytes = match buffer[0] {
                    0x00..=0x7F => 1,
                    0xC0..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF7 => 4,
                    0x80..=0xBF | 0xF8..=0xFF => return Err(parse_err()),
                };
                if required_bytes > 1 && buffer.len() > 1 {
                    for &byte in &buffer[1..] {
                        if byte & !0b0011_1111 != 0b1000_0000 {
                            return Err(parse_err());
                        }
                    }
                }
                if buffer.len() < required_bytes {
                    Ok(None)
                } else {
                    Err(parse_err())
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::io::AsRawFd;
        use std::os::unix::net::UnixStream;

        #[test]
        fn multi_kilobyte_non_bracketed_send_text_plus_enter_never_strands_enter() {
            // Regression test for Herdr cross-agent `pane send-text` (> 2 KiB)
            // followed by `pane send-keys enter`: previously `crossterm`'s
            // edge-triggered `mio` reader consumed 1,024 bytes per `EPOLLIN`
            // edge and stranded the tail + `\r` until a tab-focus/mouse event.
            let (mut writer, reader_sock) = UnixStream::pair().expect("socketpair");
            let mut reader =
                UnixTtyEventReader::from_raw_fd_for_test(reader_sock.as_raw_fd()).expect("reader");

            let body = format!("/status {}", "z".repeat(4_096));
            writer.write_all(body.as_bytes()).expect("write send-text");
            writer.write_all(b"\r").expect("write enter");
            writer.flush().expect("flush");

            assert!(reader
                .poll(Duration::from_millis(50))
                .expect("initial poll"));
            let mut collected = String::new();
            let mut saw_enter = false;
            loop {
                let ev = reader.read().expect("read event");
                match ev {
                    Event::Key(k) => match k.code {
                        KeyCode::Char(ch) => collected.push(ch),
                        KeyCode::Enter => {
                            saw_enter = true;
                        }
                        other => panic!("unexpected key code: {other:?}"),
                    },
                    other => panic!("unexpected event: {other:?}"),
                }
                if !reader.poll(Duration::ZERO).expect("zero poll drain") {
                    break;
                }
            }

            assert_eq!(collected.len(), body.len());
            assert_eq!(collected, body);
            assert!(
                saw_enter,
                "trailing Enter must drain in the same batch without waiting for tab focus"
            );
        }

        #[test]
        fn bracketed_paste_crossing_chunk_boundaries_delivers_paste_and_trailing_enter() {
            let (mut writer, reader_sock) = UnixStream::pair().expect("socketpair");
            let mut reader =
                UnixTtyEventReader::from_raw_fd_for_test(reader_sock.as_raw_fd()).expect("reader");

            // Test exact 1,024-byte, 2,048-byte, and 16,384-byte boundaries where
            // `\x1B[201~` finishes right at a chunk edge and `\r` is the next byte.
            for payload_len in [1012usize, 2036, 16_372, 25_000] {
                let payload = "m".repeat(payload_len);
                let mut wire = Vec::with_capacity(payload_len + 13);
                wire.extend_from_slice(b"\x1B[200~");
                wire.extend_from_slice(payload.as_bytes());
                wire.extend_from_slice(b"\x1B[201~\r");
                writer.write_all(&wire).expect("write paste + enter");
                writer.flush().expect("flush");

                assert!(reader.poll(Duration::from_millis(50)).expect("poll"));
                let mut events = Vec::new();
                loop {
                    events.push(reader.read().expect("read"));
                    if !reader.poll(Duration::ZERO).expect("poll zero") {
                        break;
                    }
                }
                assert_eq!(
                    events,
                    vec![Event::Paste(payload), Event::Key(KeyCode::Enter.into()),],
                    "failed boundary payload_len={payload_len}"
                );
            }
        }

        #[test]
        fn back_to_back_esc_before_arrow_preserves_arrow_sequence() {
            let mut parser = EscapeParser::default();
            parser.advance(b"\x1B\x1B[A", false);
            assert_eq!(
                parser.next_internal(),
                Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
            );
            assert_eq!(
                parser.next_internal(),
                Some(InternalEvent::Event(Event::Key(KeyCode::Up.into())))
            );
            assert_eq!(parser.next_internal(), None);
        }

        #[test]
        fn kitty_csi_u_and_sgr_mouse_and_utf8_parse_cleanly() {
            let mut parser = EscapeParser::default();
            parser.advance(b"\x1B[13;2:1u\x1B[<0;40;20M\xC3\xB1", false);
            assert_eq!(
                parser.next_internal(),
                Some(InternalEvent::Event(Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Enter,
                    KeyModifiers::SHIFT,
                    KeyEventKind::Press,
                ))))
            );
            assert_eq!(
                parser.next_internal(),
                Some(InternalEvent::Event(Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 39,
                    row: 19,
                    modifiers: KeyModifiers::empty(),
                })))
            );
            assert_eq!(
                parser.next_internal(),
                Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                    KeyCode::Char('ñ'),
                    KeyModifiers::empty(),
                ))))
            );
            assert_eq!(parser.next_internal(), None);
        }

        #[test]
        fn real_openpty_multiline_large_send_text_and_enter_drains_without_blocking() {
            let mut master: libc::c_int = -1;
            let mut slave: libc::c_int = -1;
            // SAFETY: `openpty` initializes `master` and `slave` descriptors.
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0, "openpty failed");
            // Put slave into raw mode just like `TerminalGuard::enter`.
            unsafe {
                let mut tio: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(slave, &mut tio), 0);
                libc::cfmakeraw(&mut tio);
                assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &tio), 0);
            }

            let mut reader = UnixTtyEventReader::from_raw_fd_for_test(slave).expect("pty reader");
            let msg = format!("Line 1 from peer\nLine 2 {}\nLine 3 end", "x".repeat(3_200));
            // Simulate Herdr `pane send-text` + `pane send-keys enter` on the PTY master.
            unsafe {
                let bytes = msg.as_bytes();
                let mut off = 0usize;
                while off < bytes.len() {
                    let n = libc::write(
                        master,
                        bytes[off..].as_ptr() as *const libc::c_void,
                        bytes.len() - off,
                    );
                    assert!(n > 0);
                    off += n as usize;
                }
                assert_eq!(
                    libc::write(master, b"\r".as_ptr() as *const libc::c_void, 1),
                    1
                );
            }

            assert!(reader.poll(Duration::from_millis(100)).expect("pty poll"));
            let mut reconstructed = String::new();
            let mut submitted = false;
            loop {
                match reader.read().expect("pty read") {
                    Event::Key(k) => match (k.code, k.modifiers) {
                        (KeyCode::Char('j'), m) if m.contains(KeyModifiers::CONTROL) => {
                            reconstructed.push('\n');
                        }
                        (KeyCode::Char(ch), _) => reconstructed.push(ch),
                        (KeyCode::Enter, _) => submitted = true,
                        other => panic!("unexpected PTY key event: {other:?}"),
                    },
                    other => panic!("unexpected PTY event: {other:?}"),
                }
                if !reader.poll(Duration::ZERO).expect("pty zero poll") {
                    break;
                }
            }

            unsafe {
                let _ = libc::close(master);
                let _ = libc::close(slave);
            }

            assert_eq!(reconstructed, msg);
            assert!(submitted, "PTY trailing Enter must never stay stranded");
        }

        fn open_raw_pty() -> (libc::c_int, libc::c_int) {
            let mut master: libc::c_int = -1;
            let mut slave: libc::c_int = -1;
            // SAFETY: `openpty` initializes `master` and `slave` descriptors.
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0, "openpty failed");
            // Put slave into raw mode just like `TerminalGuard::enter`.
            unsafe {
                let mut tio: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(slave, &mut tio), 0);
                libc::cfmakeraw(&mut tio);
                assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &tio), 0);
            }
            (master, slave)
        }

        fn read_exact_with_timeout(fd: RawFd, expected_len: usize, timeout: Duration) -> Vec<u8> {
            let deadline = Instant::now() + timeout;
            let mut out = Vec::with_capacity(expected_len);
            let mut buf = [0u8; 64];
            while out.len() < expected_len {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let rem_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .min(i32::MAX as u128)
                    .max(1) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` is a valid single `pollfd`.
                let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    panic!("poll on PTY master failed: {err}");
                }
                if rc == 0 {
                    break;
                }
                if (pfd.revents & libc::POLLIN) != 0 {
                    let want = (expected_len - out.len()).min(buf.len());
                    let n = read_once(fd, &mut buf[..want]).expect("read PTY master");
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&buf[..n]);
                } else {
                    break;
                }
            }
            out
        }

        #[test]
        fn openpty_query_keyboard_enhancement_writes_to_pty_and_drains_kitty_and_da1_replies() {
            const EXPECTED_QUERY: &[u8] = b"\x1B[?u\x1B[c";
            let (master, slave) = open_raw_pty();

            let peer = std::thread::spawn(move || {
                let received =
                    read_exact_with_timeout(master, EXPECTED_QUERY.len(), Duration::from_secs(2));
                if received == EXPECTED_QUERY {
                    write_all_fd(master, b"\x1B[?0u\x1B[?62;22c").expect("write kitty + DA1 reply");
                }
                received
            });

            let mut reader = UnixTtyEventReader::from_raw_fd_for_test(slave).expect("pty reader");
            let supported = reader.query_keyboard_enhancement(Duration::from_millis(250));
            let received = peer.join().expect("peer thread");

            assert_eq!(
                received, EXPECTED_QUERY,
                "query_keyboard_enhancement must write CSI ? u + CSI c to the bound PTY, never /dev/tty"
            );
            assert!(
                supported,
                "Kitty CSI ? 0 u + DA1 reply must report keyboard enhancement support"
            );
            assert!(
                reader.pending_events.is_empty(),
                "both Kitty and DA1 replies must be drained without leaking into pending_events"
            );
            assert!(
                !reader
                    .poll(Duration::from_millis(20))
                    .expect("post-query poll"),
                "no leftover reply bytes should remain readable on the PTY"
            );

            drop(reader);
            // SAFETY: closing test PTY descriptors after reader and peer thread finish.
            unsafe {
                let _ = libc::close(master);
                let _ = libc::close(slave);
            }
        }

        #[test]
        fn openpty_query_keyboard_enhancement_da1_only_returns_false_and_preserves_keypress() {
            const EXPECTED_QUERY: &[u8] = b"\x1B[?u\x1B[c";
            let (master, slave) = open_raw_pty();

            let peer = std::thread::spawn(move || {
                let received =
                    read_exact_with_timeout(master, EXPECTED_QUERY.len(), Duration::from_secs(2));
                if received == EXPECTED_QUERY {
                    write_all_fd(master, b"\x1B[?62;22cq")
                        .expect("write DA1-only reply plus user keypress");
                }
                received
            });

            let mut reader = UnixTtyEventReader::from_raw_fd_for_test(slave).expect("pty reader");
            let supported = reader.query_keyboard_enhancement(Duration::from_millis(250));
            let received = peer.join().expect("peer thread");

            assert_eq!(
                received, EXPECTED_QUERY,
                "query_keyboard_enhancement must write CSI ? u + CSI c to the bound PTY"
            );
            assert!(
                !supported,
                "DA1-only reply without CSI ? flags u must report unsupported"
            );
            assert!(
                reader
                    .poll(Duration::from_millis(50))
                    .expect("poll trailing keypress"),
                "real user keypress sent right after DA1 reply must be preserved"
            );
            assert_eq!(
                reader.read().expect("read trailing keypress"),
                Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()))
            );
            assert!(
                !reader.poll(Duration::ZERO).expect("zero poll"),
                "no extra events should follow the preserved keypress"
            );

            drop(reader);
            // SAFETY: closing test PTY descriptors after reader and peer thread finish.
            unsafe {
                let _ = libc::close(master);
                let _ = libc::close(slave);
            }
        }
    }
}

pub(super) struct TtyEventReader {
    #[cfg(unix)]
    inner: unix::UnixTtyEventReader,
}

impl TtyEventReader {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            inner: unix::UnixTtyEventReader::new()?,
        })
    }

    pub(super) fn query_keyboard_enhancement(&mut self) -> bool {
        #[cfg(unix)]
        {
            self.inner
                .query_keyboard_enhancement(Duration::from_millis(250))
        }
        #[cfg(not(unix))]
        {
            crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
        }
    }

    pub(super) fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        #[cfg(unix)]
        {
            self.inner.poll(timeout)
        }
        #[cfg(not(unix))]
        {
            crossterm::event::poll(timeout)
        }
    }

    pub(super) fn read(&mut self) -> io::Result<Event> {
        #[cfg(unix)]
        {
            self.inner.read()
        }
        #[cfg(not(unix))]
        {
            crossterm::event::read()
        }
    }
}
