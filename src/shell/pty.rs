use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};

use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Config;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor};
use anyhow::{Context, Result};
use brush_core::openfiles::OpenFile;
use std::sync::Mutex;

use crate::shell::ansi::indexed_color;
use crate::types::{AnsiColor, TermSize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TermSizeAdapter(TermSize);

impl Dimensions for TermSizeAdapter {
    fn total_lines(&self) -> usize {
        self.0.rows.max(1) as usize
    }

    fn screen_lines(&self) -> usize {
        self.0.rows.max(1) as usize
    }

    fn columns(&self) -> usize {
        self.0.cols.max(1) as usize
    }
}

/// Single rendered cell in a passthrough terminal snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassthroughCell {
    pub ch: String,
    pub fg: Option<AnsiColor>,
    pub bg: Option<AnsiColor>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub reverse: bool,
}

impl Default for PassthroughCell {
    fn default() -> Self {
        Self {
            ch: " ".to_string(),
            fg: None,
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            strikethrough: false,
            reverse: false,
        }
    }
}

/// Full terminal grid snapshot for Neovim passthrough rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassthroughGrid {
    pub rows: u16,
    pub cols: u16,
    pub cursor: (u16, u16, bool),
    pub cells: Vec<PassthroughCell>,
}

impl PassthroughGrid {
    /// Extract visible rows as plain strings (trailing spaces trimmed).
    pub fn to_lines(&self) -> Vec<String> {
        let cols = self.cols as usize;
        if cols == 0 {
            return Vec::new();
        }
        let mut lines = Vec::with_capacity(self.rows as usize);
        for r in 0..(self.rows as usize) {
            let row_slice = &self.cells[r * cols..(r + 1) * cols];
            let end = row_slice
                .iter()
                .rposition(|cell| !cell.ch.trim_end_matches(' ').is_empty())
                .map_or(0, |i| i + 1);
            let trimmed = &row_slice[..end];
            let byte_len: usize = trimmed.iter().map(|cell| cell.ch.len()).sum();
            let mut s = String::with_capacity(byte_len);
            for cell in trimmed {
                s.push_str(&cell.ch);
            }
            let trimmed_len = s.trim_end_matches(' ').len();
            s.truncate(trimmed_len);
            lines.push(s);
        }
        lines
    }
}

/// Live mouse-reporting flags decoded from `alacritty_terminal::term::TermMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MouseTrackingMode {
    pub click: bool,
    pub drag: bool,
    pub motion: bool,
    pub sgr: bool,
}

impl MouseTrackingMode {
    const BIT_CLICK: u8 = 1 << 0;
    const BIT_DRAG: u8 = 1 << 1;
    const BIT_MOTION: u8 = 1 << 2;
    const BIT_SGR: u8 = 1 << 3;

    pub fn is_enabled(self) -> bool {
        self.click || self.drag || self.motion
    }

    fn from_term_mode(mode: &TermMode) -> Self {
        Self {
            click: mode.contains(TermMode::MOUSE_REPORT_CLICK),
            drag: mode.contains(TermMode::MOUSE_DRAG),
            motion: mode.contains(TermMode::MOUSE_MOTION),
            sgr: mode.contains(TermMode::SGR_MOUSE),
        }
    }

    fn to_bits(self) -> u8 {
        let mut bits = 0u8;
        if self.click {
            bits |= Self::BIT_CLICK;
        }
        if self.drag {
            bits |= Self::BIT_DRAG;
        }
        if self.motion {
            bits |= Self::BIT_MOTION;
        }
        if self.sgr {
            bits |= Self::BIT_SGR;
        }
        bits
    }

    fn from_bits(bits: u8) -> Self {
        Self {
            click: (bits & Self::BIT_CLICK) != 0,
            drag: (bits & Self::BIT_DRAG) != 0,
            motion: (bits & Self::BIT_MOTION) != 0,
            sgr: (bits & Self::BIT_SGR) != 0,
        }
    }
}

#[derive(Clone, Default)]
struct PtyEventListener {
    clipboard_writes: Arc<Mutex<Vec<String>>>,
}

impl EventListener for PtyEventListener {
    fn send_event(&self, event: TermEvent) {
        if let TermEvent::ClipboardStore(_, text) = event
            && let Ok(mut guard) = self.clipboard_writes.lock()
        {
            guard.push(text);
        }
    }
}

/// Lock-free control handle to a session's PTY master fd so input, signals, termios,
/// and resize never block behind synchronous shell builtins (such as `read`).
pub struct PtyControl {
    master: OwnedFd,
    slave_path: Option<PathBuf>,
    active_pgid: Arc<AtomicI32>,
    mouse_bits: Arc<AtomicU8>,
    manual_passthrough: Arc<AtomicBool>,
    manual_passthrough_gen: Arc<AtomicU64>,
    tui_passthrough: Arc<AtomicBool>,
}

impl PtyControl {
    /// Current mouse-tracking mode requested by the running child TUI.
    pub fn mouse_tracking(&self) -> MouseTrackingMode {
        MouseTrackingMode::from_bits(self.mouse_bits.load(Ordering::Relaxed))
    }

    /// Mark whether the user explicitly entered Passthrough mode (`i`/`a`/`I`/`A`).
    pub fn set_manual_passthrough(&self, active: bool) {
        if active {
            self.manual_passthrough_gen.fetch_add(1, Ordering::AcqRel);
        }
        self.manual_passthrough.store(active, Ordering::Release);
    }

    /// Monotonic counter incremented on every manual Passthrough entry.
    pub fn manual_passthrough_gen(&self) -> u64 {
        self.manual_passthrough_gen.load(Ordering::Acquire)
    }

    /// Return whether manual Passthrough mode is active for this session.
    pub fn is_manual_passthrough(&self) -> bool {
        self.manual_passthrough.load(Ordering::Acquire)
    }

    /// Return whether the running child auto-entered alt-screen or raw TUI Passthrough.
    pub fn is_tui_passthrough(&self) -> bool {
        self.tui_passthrough.load(Ordering::Acquire)
    }

    /// Write raw keystroke bytes directly to the PTY master fd.
    pub fn write_input(&self, bytes: &[u8]) -> io::Result<()> {
        write_master_fd(self.master.as_raw_fd(), bytes)
    }

    fn send_signal_to_fg(&self, sig: libc::c_int, fallback_byte: u8) {
        let mut pgid: libc::pid_t = -1;
        let rc = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCGPGRP as _, &mut pgid) };
        if rc != 0 || pgid <= 0 {
            pgid = self.active_pgid.load(Ordering::Relaxed);
        }
        if pgid > 0 {
            let rc = unsafe { libc::kill(-pgid, sig) };
            if rc == 0 {
                return;
            }
        }
        let _ = self.write_input(&[fallback_byte]);
    }

    /// Send SIGINT to the foreground process group on the PTY, falling back to `0x03`.
    pub fn send_sigint(&self) {
        self.send_signal_to_fg(libc::SIGINT, 0x03);
    }

    /// Send SIGTSTP to the foreground process group on the PTY, falling back to `0x1a`.
    pub fn send_sigtstp(&self) {
        self.send_signal_to_fg(libc::SIGTSTP, 0x1a);
    }

    /// Snapshot current PTY slave `termios` attributes for job suspend/resume.
    pub fn save_termios(&self) -> Option<libc::termios> {
        let fd_owner = open_slave_path(self.slave_path.as_ref()).ok();
        let fd = fd_owner
            .as_ref()
            .map_or_else(|| self.master.as_raw_fd(), |f| f.as_raw_fd());
        save_termios_fd(fd)
    }

    /// Restore previously saved `termios` attributes onto the PTY slave.
    pub fn restore_termios(&self, termios: &libc::termios) {
        let fd_owner = open_slave_path(self.slave_path.as_ref()).ok();
        let fd = fd_owner
            .as_ref()
            .map_or_else(|| self.master.as_raw_fd(), |f| f.as_raw_fd());
        restore_termios_fd(fd, termios);
    }

    /// Update kernel PTY window dimensions (`TIOCSWINSZ`).
    pub fn resize_pty(&self, size: TermSize) -> Result<()> {
        let ws = libc::winsize {
            ws_row: size.rows.max(1),
            ws_col: size.cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("TIOCSWINSZ failed");
        }
        Ok(())
    }
}

fn write_master_fd(fd: libc::c_int, bytes: &[u8]) -> io::Result<()> {
    let mut offset = 0;
    while offset < bytes.len() {
        let n = unsafe {
            libc::write(
                fd,
                bytes[offset..].as_ptr().cast::<libc::c_void>(),
                bytes.len() - offset,
            )
        };
        if n > 0 {
            offset += n as usize;
        } else if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "zero-byte write to PTY master",
            ));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, 50) };
                continue;
            }
            return Err(err);
        }
    }
    Ok(())
}

/// Persistent Unix PTY pair coupled with an `alacritty_terminal` screen buffer.
pub struct PtySession {
    master: OwnedFd,
    slave: OwnedFd,
    slave_path: Option<PathBuf>,
    size: TermSize,
    term: Term<PtyEventListener>,
    processor: Processor,
    clipboard_writes: Arc<Mutex<Vec<String>>>,
    mouse_bits: Arc<AtomicU8>,
    manual_passthrough: Arc<AtomicBool>,
    manual_passthrough_gen: Arc<AtomicU64>,
    tui_passthrough: Arc<AtomicBool>,
}

impl PtySession {
    /// Allocate a new PTY master/slave pair and initialize the terminal emulator state.
    pub fn new(size: TermSize) -> Result<Self> {
        let size = TermSize {
            rows: size.rows.max(1),
            cols: size.cols.max(1),
        };
        let mut master_raw: libc::c_int = -1;
        let mut slave_raw: libc::c_int = -1;
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        #[cfg(target_os = "linux")]
        let ws_ptr: *const libc::winsize = &ws;
        #[cfg(not(target_os = "linux"))]
        let mut ws = ws;
        #[cfg(not(target_os = "linux"))]
        let ws_ptr: *mut libc::winsize = &mut ws;

        let rc = unsafe {
            libc::openpty(
                &mut master_raw,
                &mut slave_raw,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                ws_ptr,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("libc::openpty failed");
        }

        // Wrap raw fds immediately so any early return closes both cleanly.
        let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
        let slave_path = tty_name(slave.as_raw_fd());

        set_cloexec(master.as_raw_fd()).context("set FD_CLOEXEC on PTY master")?;
        set_cloexec(slave.as_raw_fd()).context("set FD_CLOEXEC on PTY slave")?;
        set_nonblocking(master.as_raw_fd()).context("set O_NONBLOCK on PTY master")?;

        let clipboard_writes = Arc::new(Mutex::new(Vec::new()));
        let listener = PtyEventListener {
            clipboard_writes: Arc::clone(&clipboard_writes),
        };
        let mouse_bits = Arc::new(AtomicU8::new(0));
        let manual_passthrough = Arc::new(AtomicBool::new(false));
        let manual_passthrough_gen = Arc::new(AtomicU64::new(0));
        let tui_passthrough = Arc::new(AtomicBool::new(false));
        let term = Term::new(Config::default(), &TermSizeAdapter(size), listener);
        let processor = Processor::default();

        Ok(Self {
            master,
            slave,
            slave_path,
            size,
            term,
            processor,
            clipboard_writes,
            mouse_bits,
            manual_passthrough,
            manual_passthrough_gen,
            tui_passthrough,
        })
    }

    /// Open a fresh PTY slave file descriptor (avoiding BSD/macOS vnode revocation after a session leader exits).
    fn open_slave_file(&self) -> Result<std::fs::File> {
        if let Ok(file) = open_slave_path(self.slave_path.as_ref()) {
            return Ok(file);
        }
        Ok(std::fs::File::from(
            self.slave.try_clone().context("clone PTY slave")?,
        ))
    }

    /// Duplicate the PTY slave fd three times for stdin (0), stdout (1), and stderr (2).
    pub fn clone_slave_stdio(&self) -> Result<(OpenFile, OpenFile, OpenFile)> {
        let f0 = self.open_slave_file().context("open PTY stdin")?;
        let f1 = f0.try_clone().context("clone PTY stdout")?;
        let f2 = f0.try_clone().context("clone PTY stderr")?;
        Ok((
            OpenFile::File(Arc::new(f0)),
            OpenFile::File(Arc::new(f1)),
            OpenFile::File(Arc::new(f2)),
        ))
    }

    /// Clone the master fd for async readiness notifications (e.g., `tokio::io::unix::AsyncFd`).
    pub fn try_clone_master(&self) -> io::Result<OwnedFd> {
        self.master.try_clone()
    }

    /// Return the raw master file descriptor for polling.
    pub fn master_raw_fd(&self) -> libc::c_int {
        self.master.as_raw_fd()
    }

    /// Return the raw slave file descriptor for attaching the persistent PTY session leader.
    pub fn slave_raw_fd(&self) -> libc::c_int {
        self.slave.as_raw_fd()
    }

    /// Return the PTY slave device path (`ttyname_r`), if available.
    pub fn slave_path(&self) -> Option<&PathBuf> {
        self.slave_path.as_ref()
    }

    /// Create an independent `PtyControl` handle sharing the PTY master fd and active pgid tracker.
    pub fn control_handle(&self, active_pgid: Arc<AtomicI32>) -> io::Result<PtyControl> {
        Ok(PtyControl {
            master: self.master.try_clone()?,
            slave_path: self.slave_path.clone(),
            active_pgid,
            mouse_bits: Arc::clone(&self.mouse_bits),
            manual_passthrough: Arc::clone(&self.manual_passthrough),
            manual_passthrough_gen: Arc::clone(&self.manual_passthrough_gen),
            tui_passthrough: Arc::clone(&self.tui_passthrough),
        })
    }

    /// Mark whether manual Passthrough mode is active for this session.
    pub fn set_manual_passthrough(&self, active: bool) {
        if active {
            self.manual_passthrough_gen.fetch_add(1, Ordering::AcqRel);
        }
        self.manual_passthrough.store(active, Ordering::Release);
    }

    /// Monotonic counter incremented on every manual Passthrough entry.
    pub fn manual_passthrough_gen(&self) -> u64 {
        self.manual_passthrough_gen.load(Ordering::Acquire)
    }

    /// Return whether manual Passthrough mode is active for this session.
    pub fn is_manual_passthrough(&self) -> bool {
        self.manual_passthrough.load(Ordering::Acquire)
    }

    /// Mirror whether auto-detected TUI Passthrough (alt-screen / raw mode) is active.
    pub fn set_tui_passthrough(&self, active: bool) {
        self.tui_passthrough.store(active, Ordering::Release);
    }

    /// Clear the primary terminal grid when starting a fresh foreground command so
    /// manual Passthrough never displays stale output from earlier commands.
    pub fn reset_primary_screen(&mut self) {
        if !self.is_alt_screen() {
            self.feed_terminal(b"\x1b[2J\x1b[H");
        }
    }

    /// Non-blocking read from the PTY master fd.
    pub fn try_read_master(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe {
            libc::read(
                self.master.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    /// Feed PTY output bytes into the `alacritty_terminal` state machine.
    pub fn feed_terminal(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
        let mode = MouseTrackingMode::from_term_mode(self.term.mode());
        self.mouse_bits.store(mode.to_bits(), Ordering::Relaxed);
    }

    /// Drain pending OSC 52 clipboard-write payloads captured since the last call.
    pub fn take_clipboard_writes(&self) -> Vec<String> {
        self.clipboard_writes
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    /// Check whether the PTY slave is currently in non-canonical (raw/cbreak) mode.
    pub fn is_raw_mode(&self) -> bool {
        let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
        let rc = unsafe { libc::tcgetattr(self.master.as_raw_fd(), termios.as_mut_ptr()) };
        if rc == 0 {
            let termios = unsafe { termios.assume_init() };
            return (termios.c_lflag & libc::ICANON) == 0;
        }
        if let Ok(file) = self.open_slave_file() {
            let rc = unsafe { libc::tcgetattr(file.as_raw_fd(), termios.as_mut_ptr()) };
            if rc == 0 {
                let termios = unsafe { termios.assume_init() };
                return (termios.c_lflag & libc::ICANON) == 0;
            }
        }
        false
    }

    /// Snapshot current PTY slave `termios` attributes for job suspend/resume.
    pub fn save_termios(&self) -> Option<libc::termios> {
        let fd_owner = self.open_slave_file().ok();
        let fd = fd_owner
            .as_ref()
            .map_or_else(|| self.master.as_raw_fd(), |f| f.as_raw_fd());
        save_termios_fd(fd)
    }

    /// Restore previously saved `termios` attributes onto the PTY slave.
    pub fn restore_termios(&self, termios: &libc::termios) {
        let fd_owner = self.open_slave_file().ok();
        let fd = fd_owner
            .as_ref()
            .map_or_else(|| self.master.as_raw_fd(), |f| f.as_raw_fd());
        restore_termios_fd(fd, termios);
    }

    /// Restore canonical input and signal handling if a crashed child left the PTY in raw mode.
    pub fn restore_sane_mode(&self) {
        let fd_owner = self.open_slave_file().ok();
        let fd = fd_owner
            .as_ref()
            .map_or_else(|| self.master.as_raw_fd(), |f| f.as_raw_fd());
        let Some(mut termios) = save_termios_fd(fd) else {
            return;
        };
        termios.c_lflag |= libc::ICANON | libc::ECHO | libc::ISIG;
        termios.c_iflag |= libc::ICRNL;
        termios.c_oflag |= libc::OPOST | libc::ONLCR;
        restore_termios_fd(fd, &termios);
    }

    /// Check whether `alacritty_terminal` is currently in the alternate screen buffer.
    pub fn is_alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Send SIGINT to the foreground process group on the PTY, falling back to `active_pgid` or `0x03`.
    pub fn send_sigint(&mut self, active_pgid: i32) {
        let mut pgid: libc::pid_t = unsafe { libc::tcgetpgrp(self.slave.as_raw_fd()) };
        if pgid <= 0
            && let Ok(slave_file) = self.open_slave_file()
        {
            pgid = unsafe { libc::tcgetpgrp(slave_file.as_raw_fd()) };
        }
        if pgid <= 0 {
            let mut ioctl_pgid: libc::pid_t = -1;
            let rc = unsafe {
                libc::ioctl(
                    self.master.as_raw_fd(),
                    libc::TIOCGPGRP as _,
                    &mut ioctl_pgid,
                )
            };
            if rc == 0 {
                pgid = ioctl_pgid;
            }
        }
        if pgid <= 0 && active_pgid > 0 {
            pgid = active_pgid;
        }

        if pgid > 0 {
            let rc = unsafe { libc::kill(-pgid, libc::SIGINT) };
            if rc == 0 {
                return;
            }
        }
        let _ = self.write_input(&[0x03]);
    }

    /// Write input bytes (keystrokes) to the PTY master fd.
    pub fn write_input(&mut self, bytes: &[u8]) -> io::Result<()> {
        write_master_fd(self.master.as_raw_fd(), bytes)
    }

    /// Resize both the kernel PTY (`TIOCSWINSZ`) and the `alacritty_terminal` grid.
    pub fn resize(&mut self, size: TermSize) -> Result<()> {
        let size = TermSize {
            rows: size.rows.max(1),
            cols: size.cols.max(1),
        };
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("TIOCSWINSZ failed");
        }
        self.size = size;
        self.term.resize(TermSizeAdapter(size));
        Ok(())
    }

    /// Capture the visible terminal lines as plain strings (trailing spaces trimmed).
    pub fn snapshot_lines(&self) -> Vec<String> {
        self.grid_snapshot().to_lines()
    }

    /// Capture the full visible grid with resolved RGB colors, attributes, and cursor position.
    pub fn grid_snapshot(&self) -> PassthroughGrid {
        let rows = self.size.rows as usize;
        let cols = self.size.cols as usize;
        let mut cells = vec![PassthroughCell::default(); rows * cols];

        let content = self.term.renderable_content();
        let display_offset = content.display_offset as i32;

        for indexed in content.display_iter {
            let row = indexed.point.line.0 + display_offset;
            let col = indexed.point.column.0;
            if row >= 0 && (row as usize) < rows && col < cols {
                let cell = indexed.cell;
                let flags = cell.flags;
                let ch = if flags.contains(Flags::WIDE_CHAR_SPACER) {
                    String::new()
                } else if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    " ".to_string()
                } else {
                    match cell.zerowidth() {
                        Some(zw) if !zw.is_empty() => {
                            let mut s = String::with_capacity(
                                cell.c.len_utf8() + zw.iter().map(|z| z.len_utf8()).sum::<usize>(),
                            );
                            s.push(cell.c);
                            s.extend(zw.iter().copied());
                            s
                        }
                        _ => cell.c.to_string(),
                    }
                };
                cells[row as usize * cols + col] = PassthroughCell {
                    ch,
                    fg: resolve_color(cell.fg, content.colors),
                    bg: resolve_color(cell.bg, content.colors),
                    bold: flags.contains(Flags::BOLD),
                    dim: flags.contains(Flags::DIM),
                    italic: flags.contains(Flags::ITALIC),
                    underline: flags.intersects(Flags::ALL_UNDERLINES),
                    strikethrough: flags.contains(Flags::STRIKEOUT),
                    reverse: flags.contains(Flags::INVERSE),
                };
            }
        }

        let cursor_row = (content.cursor.point.line.0 + display_offset)
            .clamp(0, rows.saturating_sub(1) as i32) as u16;
        let cursor_col = content.cursor.point.column.0.min(cols.saturating_sub(1)) as u16;
        let cursor_visible = content.cursor.shape != CursorShape::Hidden;

        PassthroughGrid {
            rows: self.size.rows,
            cols: self.size.cols,
            cursor: (cursor_row, cursor_col, cursor_visible),
            cells,
        }
    }
}

fn resolve_color(
    color: Color,
    colors: &alacritty_terminal::term::color::Colors,
) -> Option<AnsiColor> {
    match color {
        Color::Spec(rgb) => Some(AnsiColor::Rgb(rgb.r, rgb.g, rgb.b)),
        Color::Indexed(idx) => Some(
            colors[idx as usize]
                .map(|c| AnsiColor::Rgb(c.r, c.g, c.b))
                .unwrap_or_else(|| indexed_color(idx)),
        ),
        Color::Named(named) => {
            if let Some(rgb) = colors[named] {
                return Some(AnsiColor::Rgb(rgb.r, rgb.g, rgb.b));
            }
            match named {
                NamedColor::Black => Some(AnsiColor::Indexed(0)),
                NamedColor::Red => Some(AnsiColor::Indexed(1)),
                NamedColor::Green => Some(AnsiColor::Indexed(2)),
                NamedColor::Yellow => Some(AnsiColor::Indexed(3)),
                NamedColor::Blue => Some(AnsiColor::Indexed(4)),
                NamedColor::Magenta => Some(AnsiColor::Indexed(5)),
                NamedColor::Cyan => Some(AnsiColor::Indexed(6)),
                NamedColor::White => Some(AnsiColor::Indexed(7)),
                NamedColor::BrightBlack => Some(AnsiColor::Indexed(8)),
                NamedColor::BrightRed => Some(AnsiColor::Indexed(9)),
                NamedColor::BrightGreen => Some(AnsiColor::Indexed(10)),
                NamedColor::BrightYellow => Some(AnsiColor::Indexed(11)),
                NamedColor::BrightBlue => Some(AnsiColor::Indexed(12)),
                NamedColor::BrightMagenta => Some(AnsiColor::Indexed(13)),
                NamedColor::BrightCyan => Some(AnsiColor::Indexed(14)),
                NamedColor::BrightWhite => Some(AnsiColor::Indexed(15)),
                NamedColor::Foreground
                | NamedColor::BrightForeground
                | NamedColor::Background
                | NamedColor::Cursor => None,
                NamedColor::DimBlack => Some(AnsiColor::Rgb(64, 64, 64)),
                NamedColor::DimRed => Some(AnsiColor::Rgb(136, 0, 0)),
                NamedColor::DimGreen => Some(AnsiColor::Rgb(0, 136, 0)),
                NamedColor::DimYellow => Some(AnsiColor::Rgb(136, 136, 0)),
                NamedColor::DimBlue => Some(AnsiColor::Rgb(0, 0, 158)),
                NamedColor::DimMagenta => Some(AnsiColor::Rgb(136, 0, 136)),
                NamedColor::DimCyan => Some(AnsiColor::Rgb(0, 136, 136)),
                NamedColor::DimWhite | NamedColor::DimForeground => {
                    Some(AnsiColor::Rgb(152, 152, 152))
                }
            }
        }
    }
}

/// Restore `termios` attributes on a PTY slave path without cloning the master fd.
pub(crate) fn restore_termios_at_path(slave_path: Option<&PathBuf>, termios: &libc::termios) {
    if let Ok(file) = open_slave_path(slave_path) {
        restore_termios_fd(file.as_raw_fd(), termios);
    }
}

fn open_slave_path(slave_path: Option<&PathBuf>) -> io::Result<std::fs::File> {
    let Some(path) = slave_path else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "PTY slave path unavailable",
        ));
    };
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
}

fn save_termios_fd(fd: libc::c_int) -> Option<libc::termios> {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    let rc = unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) };
    if rc == 0 {
        Some(unsafe { termios.assume_init() })
    } else {
        None
    }
}

fn restore_termios_fd(fd: libc::c_int, termios: &libc::termios) {
    unsafe {
        libc::tcsetattr(fd, libc::TCSANOW, termios);
    }
}

fn tty_name(fd: libc::c_int) -> Option<PathBuf> {
    let mut buf = vec![0 as libc::c_char; 256];
    let rc = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
    cstr.to_str().ok().map(PathBuf::from)
}

fn set_cloexec(fd: libc::c_int) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn openpty_roundtrip_and_grid_snapshot() {
        let mut pty = PtySession::new(TermSize { rows: 10, cols: 40 }).unwrap();
        assert!(!pty.is_raw_mode());
        assert!(!pty.is_alt_screen());

        let (_, OpenFile::File(mut slave_out), _) = pty.clone_slave_stdio().unwrap() else {
            panic!("expected OpenFile::File");
        };
        slave_out
            .write_all(b"\x1b[38;2;10;20;30mhi\x1b[0m\n")
            .unwrap();
        slave_out.flush().unwrap();

        let mut buf = [0u8; 256];
        let n = pty.try_read_master(&mut buf).unwrap();
        pty.feed_terminal(&buf[..n]);

        let lines = pty.snapshot_lines();
        assert_eq!(lines[0], "hi");

        let grid = pty.grid_snapshot();
        assert_eq!(grid.rows, 10);
        assert_eq!(grid.cols, 40);
        assert_eq!(grid.cells[0].ch, "h");
        assert_eq!(grid.cells[0].fg, Some(AnsiColor::Rgb(10, 20, 30)));
        assert_eq!(grid.cells[0].bg, None);
        assert_eq!(grid.cells[1].ch, "i");
    }

    #[test]
    fn grid_snapshot_preserves_ansi16_indices_and_default_colors() {
        let mut pty = PtySession::new(TermSize { rows: 2, cols: 10 }).unwrap();
        pty.feed_terminal(b"\x1b[34mA\x1b[94mB\x1b[38;5;4mC\x1b[38;5;196mD\x1b[39mE");
        let grid = pty.grid_snapshot();
        assert_eq!(grid.cells[0].fg, Some(AnsiColor::Indexed(4)));
        assert_eq!(grid.cells[0].bg, None);
        assert_eq!(grid.cells[1].fg, Some(AnsiColor::Indexed(12)));
        assert_eq!(grid.cells[2].fg, Some(AnsiColor::Indexed(4)));
        assert_eq!(grid.cells[3].fg, Some(AnsiColor::Rgb(255, 0, 0)));
        assert_eq!(grid.cells[4].fg, None);
        assert_eq!(grid.cells[4].bg, None);
        assert_eq!(grid.cells[5].fg, None);
    }

    #[test]
    fn tracks_alt_screen_and_resize() {
        let mut pty = PtySession::new(TermSize { rows: 12, cols: 30 }).unwrap();
        pty.feed_terminal(b"\x1b[?1049h\x1b[1;1Halt");
        assert!(pty.is_alt_screen());
        assert_eq!(pty.snapshot_lines()[0], "alt");

        pty.resize(TermSize { rows: 20, cols: 50 }).unwrap();
        let grid = pty.grid_snapshot();
        assert_eq!(grid.rows, 20);
        assert_eq!(grid.cols, 50);

        pty.feed_terminal(b"\x1b[?1049l");
        assert!(!pty.is_alt_screen());
    }

    #[test]
    fn passthrough_snapshot_lines_preserve_wide_and_combining_unicode() {
        let cases: &[(&str, u16, &[&str])] = &[
            ("中文A", 20, &["中文A"]),
            ("🚀B", 20, &["🚀B"]),
            ("\u{2764}\u{fe0f}B", 20, &["\u{2764}\u{fe0f}B"]),
            ("e\u{0301}B", 20, &["e\u{0301}B"]),
            ("\u{1f44d}\u{1f3fd}B", 20, &["\u{1f44d}\u{1f3fd}B"]),
            ("\u{1f469}\u{200d}\u{1f4bb}B", 20, &["\u{1f469}\u{200d}\u{1f4bb}B"]),
            (
                "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}B",
                20,
                &["\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}B"],
            ),
            ("abcd中E", 5, &["abcd", "中E"]),
        ];

        for &(input, cols, expected_rows) in cases {
            let mut pty = PtySession::new(TermSize { rows: 3, cols }).unwrap();
            pty.feed_terminal(input.as_bytes());
            let lines = pty.snapshot_lines();
            for (idx, expected) in expected_rows.iter().enumerate() {
                assert_eq!(
                    lines[idx], *expected,
                    "snapshot_lines row {idx} mismatch for input {input:?}"
                );
            }
        }
    }

    #[test]
    fn passthrough_grid_snapshot_cell_clusters_and_spacers() {
        let cell_chs = |input: &str, cols: u16, row: usize, count: usize| -> Vec<String> {
            let mut pty = PtySession::new(TermSize { rows: 3, cols }).unwrap();
            pty.feed_terminal(input.as_bytes());
            let grid = pty.grid_snapshot();
            let start = row * cols as usize;
            grid.cells[start..start + count]
                .iter()
                .map(|c| c.ch.clone())
                .collect()
        };

        assert_eq!(cell_chs("中文A", 20, 0, 5), ["中", "", "文", "", "A"]);
        assert_eq!(cell_chs("🚀B", 20, 0, 3), ["🚀", "", "B"]);
        assert_eq!(
            cell_chs("\u{2764}\u{fe0f}B", 20, 0, 2),
            ["\u{2764}\u{fe0f}", "B"]
        );
        assert_eq!(cell_chs("e\u{0301}B", 20, 0, 2), ["e\u{0301}", "B"]);
        assert_eq!(
            cell_chs("\u{1f44d}\u{1f3fd}B", 20, 0, 5),
            ["\u{1f44d}", "", "\u{1f3fd}", "", "B"]
        );
        assert_eq!(
            cell_chs("\u{1f469}\u{200d}\u{1f4bb}B", 20, 0, 5),
            ["\u{1f469}\u{200d}", "", "\u{1f4bb}", "", "B"]
        );
        assert_eq!(
            cell_chs(
                "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}B",
                20,
                0,
                9
            ),
            [
                "\u{1f468}\u{200d}",
                "",
                "\u{1f469}\u{200d}",
                "",
                "\u{1f467}\u{200d}",
                "",
                "\u{1f466}",
                "",
                "B"
            ]
        );
        // LEADING_WIDE_CHAR_SPACER occupies the rightmost cell as a visible " " pad,
        // while the wrapped wide char on row 1 uses "" for its trailing WIDE_CHAR_SPACER.
        assert_eq!(cell_chs("abcd中E", 5, 0, 5), ["a", "b", "c", "d", " "]);
        assert_eq!(cell_chs("abcd中E", 5, 1, 3), ["中", "", "E"]);
    }

    #[test]
    fn pty_session_captures_osc52_clipboard_and_mouse_tracking_modes() {
        let mut pty = PtySession::new(TermSize { rows: 10, cols: 40 }).unwrap();
        let ctrl = pty.control_handle(Arc::new(AtomicI32::new(0))).unwrap();
        assert!(!ctrl.mouse_tracking().is_enabled());

        pty.feed_terminal(b"\x1b[?1000h\x1b[?1006h");
        let mode = ctrl.mouse_tracking();
        assert!(mode.click);
        assert!(mode.sgr);

        pty.feed_terminal(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(pty.take_clipboard_writes(), vec!["hello"]);
        assert!(pty.take_clipboard_writes().is_empty());

        pty.feed_terminal(b"\x1b[?1000l\x1b[?1006l");
        assert!(!ctrl.mouse_tracking().is_enabled());
    }
}
