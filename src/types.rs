use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;

/// Default per-session cap on in-flight `ShellEvent::OutputLines` batches awaiting Neovim acks.
pub const DEFAULT_OUTPUT_CREDITS: usize = 4;

/// Per-session bounded credit pool and interrupt coordinator providing end-to-end
/// backpressure between `ShellEngine` readers and Neovim's `append_output` acks.
pub struct OutputCredits {
    in_flight: Mutex<usize>,
    capacity: usize,
    background: AtomicBool,
    passthrough_redraw_pending: AtomicBool,
    cvar: Condvar,
    interrupt_cmd_id: AtomicU64,
    closed: AtomicBool,
}

impl fmt::Debug for OutputCredits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputCredits")
            .field("interrupt_cmd_id", &self.interrupt_cmd_id.load(Ordering::Relaxed))
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish()
    }
}

/// RAII permit representing one in-flight `ShellEvent::OutputLines` batch.
/// Dropping this guard always returns the credit and wakes a waiting reader.
pub struct OutputCreditGuard {
    credits: Arc<OutputCredits>,
}

impl fmt::Debug for OutputCreditGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OutputCreditGuard")
    }
}

impl Drop for OutputCreditGuard {
    fn drop(&mut self) {
        let mut in_flight = self
            .credits
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *in_flight = in_flight.saturating_sub(1);
        self.credits.cvar.notify_one();
    }
}

impl OutputCredits {
    /// Allocate a new credit pool with `capacity` permits (at least 1).
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            in_flight: Mutex::new(0),
            capacity: capacity.max(1),
            background: AtomicBool::new(false),
            passthrough_redraw_pending: AtomicBool::new(false),
            cvar: Condvar::new(),
            interrupt_cmd_id: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        })
    }

    fn effective_capacity(&self) -> usize {
        if self.background.load(Ordering::Acquire) {
            1
        } else {
            self.capacity
        }
    }

    /// Throttle non-focused sessions to a single in-flight batch and wake waiters when promoted.
    pub fn set_background(&self, is_background: bool) {
        let prev = self.background.swap(is_background, Ordering::AcqRel);
        if prev && !is_background {
            self.wake_all();
        }
    }

    /// Coalesce burst `PassthroughRedraw` notifications until the coordinator consumes the flag.
    pub fn claim_passthrough_redraw(&self) -> bool {
        self.passthrough_redraw_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Clear the pending `PassthroughRedraw` marker so subsequent frames can notify again.
    pub fn clear_passthrough_redraw(&self) {
        self.passthrough_redraw_pending
            .store(false, Ordering::Release);
    }

    /// Mark `cmd_id` as interrupted (e.g. Ctrl-C) and wake all waiting readers immediately.
    pub fn mark_interrupted(&self, cmd_id: u64) {
        self.interrupt_cmd_id.store(cmd_id, Ordering::Release);
        self.wake_all();
    }

    /// Clear the interrupted command marker if it still matches `cmd_id`.
    pub fn clear_interrupted(&self, cmd_id: u64) {
        let _ = self.interrupt_cmd_id.compare_exchange(
            cmd_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Check whether `cmd_id` has been marked interrupted.
    pub fn is_interrupted(&self, cmd_id: u64) -> bool {
        cmd_id != 0 && self.interrupt_cmd_id.load(Ordering::Acquire) == cmd_id
    }

    /// Permanently close this credit pool (on session destroy / shutdown) and wake waiters.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake_all();
    }

    /// Return whether this credit pool has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Wake all threads waiting in `acquire_for`.
    pub fn wake_all(&self) {
        let _guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        self.cvar.notify_all();
    }

    /// Non-blocking attempt to acquire one credit without waiting.
    pub fn try_acquire(self: &Arc<Self>, cmd_id: u64) -> Option<OutputCreditGuard> {
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_closed() || self.is_interrupted(cmd_id) || *in_flight >= self.effective_capacity() {
            return None;
        }
        *in_flight += 1;
        Some(OutputCreditGuard {
            credits: Arc::clone(self),
        })
    }

    /// Block until one credit is available, or return `None` if `cmd_id` is interrupted,
    /// the pool is closed, or `should_stop()` becomes true.
    pub fn acquire_for(
        self: &Arc<Self>,
        cmd_id: u64,
        mut should_stop: impl FnMut() -> bool,
    ) -> Option<OutputCreditGuard> {
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.is_closed() || self.is_interrupted(cmd_id) || should_stop() {
                return None;
            }
            if *in_flight < self.effective_capacity() {
                *in_flight += 1;
                return Some(OutputCreditGuard {
                    credits: Arc::clone(self),
                });
            }
            let (next, _) = self
                .cvar
                .wait_timeout(in_flight, Duration::from_millis(15))
                .unwrap_or_else(|e| e.into_inner());
            in_flight = next;
        }
    }
}

/// Unique identifier for a **Session Buffer**, matching its Neovim buffer handle.
pub type SessionId = u64;

/// Terminal dimensions in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    pub rows: u16,
    pub cols: u16,
}

impl Default for TermSize {
    fn default() -> Self {
        Self { rows: 24, cols: 80 }
    }
}

/// Lifecycle state of a **Session Buffer**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionLifecycle {
    #[default]
    Idle,
    Running,
}

/// Terminal color preserving standard ANSI 16-color indices separately from explicit RGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnsiColor {
    /// Standard ANSI 16-color index (0..=15), resolved from theme palette rather than hardcoded xterm RGB.
    Indexed(u8),
    /// Explicit 24-bit RGB color (or resolved 256-color cube/grayscale 16..=255).
    Rgb(u8, u8, u8),
}

/// Color span extracted from ANSI SGR escape sequences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnsiSpan {
    /// Byte offset (inclusive) within the stripped line text.
    pub start_col: usize,
    /// Byte offset (exclusive) within the stripped line text.
    pub end_col: usize,
    pub fg: Option<AnsiColor>,
    pub bg: Option<AnsiColor>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

/// Specification for a shell RC file to auto-load on session creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RcFileSpec {
    pub path: String,
    pub optional: bool,
}

/// A single line of stripped command output with associated ANSI highlight spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    pub text: String,
    pub spans: Vec<AnsiSpan>,
}

/// Rendered dynamic prompt (`PS1` after `PROMPT_COMMAND` and optional `PS2` continuation
/// prompt), supporting multi-line prompts via `virt_lines_above` (`pre_lines`), inline `prefix`,
/// and continuation-line `continuation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptRender {
    pub pre_lines: Vec<OutputLine>,
    pub prefix: Option<OutputLine>,
    pub continuation: Option<OutputLine>,
}

/// Events emitted asynchronously by a shell engine to the UI coordinator.
#[derive(Debug)]
pub enum ShellEvent {
    OutputLines {
        session_id: SessionId,
        cmd_id: u64,
        lines: Vec<OutputLine>,
        rewind_lines: usize,
        credit: Option<OutputCreditGuard>,
    },
    ClipboardWrite {
        session_id: SessionId,
        text: String,
    },
    RcOutput {
        session_id: SessionId,
        label: String,
        lines: Vec<OutputLine>,
    },
    ViewportClear {
        session_id: SessionId,
    },
    EnterPassthrough {
        session_id: SessionId,
    },
    LeavePassthrough {
        session_id: SessionId,
    },
    PassthroughRedraw {
        session_id: SessionId,
    },
    Backgrounded {
        session_id: SessionId,
        cmd_id: u64,
    },
    CwdChanged {
        session_id: SessionId,
        cwd: String,
    },
    PromptUpdated {
        session_id: SessionId,
        prompt: Option<PromptRender>,
    },
    Finished {
        session_id: SessionId,
        cmd_id: u64,
        exit_code: i32,
        duration_ms: u64,
        cwd: String,
        exited_shell: bool,
    },
    LspResponse {
        session_id: SessionId,
        req_id: u64,
        response: PromptLspResponse,
    },
}

/// Active Prompt LSP query dispatched from Lua to a session's `ShellEngine`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptLspRequest {
    Complete {
        text: String,
        line: usize,
        col: usize,
    },
    Diagnose {
        text: String,
        cursor_line: usize,
        cursor_col: usize,
    },
    Hover {
        text: String,
        line: usize,
        col: usize,
    },
    Format {
        text: String,
        tab_size: usize,
        insert_spaces: bool,
    },
    OnTypeFormat {
        text: String,
        line: usize,
        col: usize,
        ch: String,
        tab_size: usize,
        insert_spaces: bool,
    },
    SemanticTokens {
        text: String,
        cursor_line: Option<usize>,
        cursor_col: Option<usize>,
    },
}

/// Single completion candidate for the **Active Prompt**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptCompletionItem {
    pub label: String,
    /// LSP `CompletionItemKind` numeric value.
    pub kind: u32,
    pub detail: Option<String>,
    pub insert_text: String,
    /// 0-based line within the Active Prompt.
    pub line: usize,
    /// 0-based byte offset (inclusive) within `line` to replace.
    pub start_col: usize,
    /// 0-based byte offset (exclusive) within `line` to replace.
    pub end_col: usize,
}

/// Single diagnostic span over **Active Prompt** coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptDiagnostic {
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    /// LSP `DiagnosticSeverity` (1=Error, 2=Warning, 3=Info, 4=Hint).
    pub severity: u32,
    pub message: String,
    pub source: &'static str,
}

/// Hover result over an **Active Prompt** token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptHover {
    pub markdown: String,
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

/// Single LSP `TextEdit` over **Active Prompt** coordinates (0-based line, 0-based UTF-8 byte col).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTextEdit {
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub new_text: String,
}

/// Single LSP semantic token over **Active Prompt** coordinates (single-line, UTF-8 byte spans).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSemanticToken {
    pub line: usize,
    pub start_col: usize,
    pub length: usize,
    pub token_type: u32,
    pub token_modifiers: u32,
}

/// Response payload returned asynchronously to the in-process Neovim LSP client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptLspResponse {
    Completion(Vec<PromptCompletionItem>),
    Diagnostics(Vec<PromptDiagnostic>),
    Hover(Option<PromptHover>),
    Edits(Vec<PromptTextEdit>),
    SemanticTokens(Vec<PromptSemanticToken>),
}

/// Commands sent from the UI coordinator to a specific session's shell worker task.
#[derive(Debug)]
pub enum ShellRequest {
    Execute {
        cmd_id: u64,
        command: String,
        /// Optional pre-populated stdin payload (used by **Pipe Filter**).
        stdin_input: Option<String>,
    },
    CheckComplete {
        command: String,
        reply: oneshot::Sender<bool>,
    },
    Lsp {
        req_id: u64,
        request: PromptLspRequest,
    },
    SetCwd {
        cwd: String,
    },
    PtyInput(Vec<u8>),
    SendSigint,
    Resize(TermSize),
    SnapshotScreen(oneshot::Sender<Vec<String>>),
    Shutdown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_credits_paces_releases_on_drop_and_wakes_on_interrupt_and_close() {
        let credits = OutputCredits::new(2);

        let g1 = credits.acquire_for(10, || false).expect("first credit");
        let g2 = credits.acquire_for(10, || false).expect("second credit");

        // Dropping g1 in another thread immediately unblocks a waiting acquirer.
        let c_wait = Arc::clone(&credits);
        let waiter = std::thread::spawn(move || c_wait.acquire_for(10, || false));
        std::thread::sleep(Duration::from_millis(20));
        drop(g1);
        let g3 = waiter.join().unwrap().expect("released credit");

        // Interrupting cmd 10 wakes a blocked acquirer with None and leaves other cmd_ids unaffected.
        let c_int = Arc::clone(&credits);
        let int_waiter = std::thread::spawn(move || c_int.acquire_for(10, || false));
        std::thread::sleep(Duration::from_millis(20));
        credits.mark_interrupted(10);
        assert!(int_waiter.join().unwrap().is_none());
        assert!(credits.is_interrupted(10));
        assert!(!credits.is_interrupted(11));

        // Clearing a stale cmd_id does not clobber a newer interrupt marker.
        credits.mark_interrupted(11);
        credits.clear_interrupted(10);
        assert!(credits.is_interrupted(11));
        credits.clear_interrupted(11);
        assert!(!credits.is_interrupted(11));

        // Closing the pool wakes blocked acquirers permanently.
        let c_close = Arc::clone(&credits);
        let close_waiter = std::thread::spawn(move || c_close.acquire_for(12, || false));
        std::thread::sleep(Duration::from_millis(20));
        credits.close();
        assert!(close_waiter.join().unwrap().is_none());
        assert!(credits.is_closed());

        drop(g2);
        drop(g3);
    }

    #[test]
    fn output_credits_throttle_background_sessions_and_coalesce_passthrough_redraws() {
        let credits = OutputCredits::new(4);
        credits.set_background(true);

        let bg1 = credits.try_acquire(1).expect("background keeps one permit");
        assert!(
            credits.try_acquire(1).is_none(),
            "background session must cap in-flight batches at 1"
        );

        let c_wait = Arc::clone(&credits);
        let waiter = std::thread::spawn(move || c_wait.acquire_for(1, || false));
        std::thread::sleep(Duration::from_millis(20));
        credits.set_background(false);
        let fg2 = waiter.join().unwrap().expect("promoting to foreground wakes blocked waiter");
        drop(fg2);
        drop(bg1);

        assert!(credits.claim_passthrough_redraw());
        assert!(!credits.claim_passthrough_redraw());
        credits.clear_passthrough_redraw();
        assert!(credits.claim_passthrough_redraw());
    }
}
