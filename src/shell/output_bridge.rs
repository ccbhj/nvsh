use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::shell::ansi::{AltScreenEvent, AnsiParser};
use crate::shell::pty::{PassthroughGrid, PtySession};
use crate::types::{OutputCredits, OutputLine, SessionId, ShellEvent};

pub(crate) const OUTPUT_BATCH_MAX_LINES: usize = 256;
const OUTPUT_BATCH_MAX_AGE: Duration = Duration::from_millis(16);
const INTERRUPTED_DRAIN_MAX_CHUNKS: usize = 64;
const FINAL_DRAIN_MAX_CHUNKS: usize = 256;

pub(crate) struct OutputBridge<'a> {
    pub(crate) session_id: SessionId,
    pub(crate) cmd_id: u64,
    pub(crate) pty: &'a mut PtySession,
    pub(crate) ansi: &'a mut AnsiParser,
    pub(crate) event_tx: &'a mpsc::UnboundedSender<ShellEvent>,
    pub(crate) passthrough_tx: &'a watch::Sender<PassthroughGrid>,
    pub(crate) passthrough_active: &'a mut bool,
    pub(crate) last_manual_gen: u64,
    pub(crate) credits: &'a Arc<OutputCredits>,
    pub(crate) done: &'a AtomicBool,
    pub(crate) pending_lines: VecDeque<OutputLine>,
    pub(crate) pending_rewind: usize,
    pub(crate) batch_started: Option<Instant>,
    pub(crate) event_rx_closed: bool,
}

impl OutputBridge<'_> {
    fn should_discard(&self) -> bool {
        self.event_rx_closed
            || self.credits.is_closed()
            || self.credits.is_interrupted(self.cmd_id)
    }

    fn discard_pending(&mut self) {
        self.pending_lines.clear();
        self.pending_rewind = 0;
        self.batch_started = None;
        self.ansi.discard_partial();
    }

    fn discard_pty_bytes(&mut self, buf: &mut [u8], max_chunks: usize) {
        self.discard_pending();
        for _ in 0..max_chunks {
            match self.pty.try_read_master(buf) {
                Ok(0) => break,
                Ok(n) => {
                    if *self.passthrough_active || self.pty.is_alt_screen() {
                        self.pty.feed_terminal(&buf[..n]);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    pub(crate) fn flush_batches(&mut self, flush_all: bool, final_drain: bool) -> bool {
        while !self.pending_lines.is_empty() {
            let aged = self
                .batch_started
                .is_some_and(|t| t.elapsed() >= OUTPUT_BATCH_MAX_AGE);
            if !flush_all && self.pending_lines.len() < OUTPUT_BATCH_MAX_LINES && !aged {
                break;
            }
            if self.should_discard() {
                self.discard_pending();
                return false;
            }
            let stop_on_done = !final_drain;
            let Some(guard) = self.credits.acquire_for(self.cmd_id, || {
                stop_on_done && self.done.load(Ordering::Acquire)
            }) else {
                if self.should_discard() {
                    self.discard_pending();
                }
                return false;
            };

            let count = self.pending_lines.len().min(OUTPUT_BATCH_MAX_LINES);
            let batch: Vec<OutputLine> = self.pending_lines.drain(..count).collect();
            let rewind_lines = std::mem::take(&mut self.pending_rewind);
            self.batch_started = if self.pending_lines.is_empty() {
                None
            } else {
                Some(Instant::now())
            };

            if self
                .event_tx
                .send(ShellEvent::OutputLines {
                    session_id: self.session_id,
                    cmd_id: self.cmd_id,
                    lines: batch,
                    rewind_lines,
                    credit: Some(guard),
                })
                .is_err()
            {
                self.event_rx_closed = true;
                self.discard_pending();
                return false;
            }
        }
        true
    }

    pub(crate) fn drain_pty(&mut self, buf: &mut [u8], final_drain: bool) {
        let mut final_reads = 0usize;
        loop {
            if self.should_discard() {
                let cap = if final_drain {
                    INTERRUPTED_DRAIN_MAX_CHUNKS
                } else {
                    16
                };
                self.discard_pty_bytes(buf, cap);
                return;
            }
            if !final_drain && self.done.load(Ordering::Acquire) {
                return;
            }
            if final_drain && final_reads >= FINAL_DRAIN_MAX_CHUNKS {
                break;
            }
            if !self.flush_batches(false, final_drain) {
                return;
            }

            match self.pty.try_read_master(buf) {
                Ok(0) => break,
                Ok(n) => {
                    if final_drain {
                        final_reads += 1;
                    }
                    let bytes = &buf[..n];
                    self.pty.feed_terminal(bytes);
                    for text in self.pty.take_clipboard_writes() {
                        let _ = self.event_tx.send(ShellEvent::ClipboardWrite {
                            session_id: self.session_id,
                            text,
                        });
                    }
                    let parsed = self.ansi.feed(bytes);
                    let had_alt_screen_before = *self.passthrough_active;
                    self.sync_passthrough(parsed.alt_screen, true, final_drain);
                    if *self.passthrough_active || had_alt_screen_before {
                        // Discard TUI drawing fragments so they never bleed into subsequent normal stdout.
                        self.ansi.discard_partial();
                    } else {
                        if parsed.clear_screen {
                            if !self.flush_batches(true, final_drain) {
                                return;
                            }
                            let _ = self.event_tx.send(ShellEvent::ViewportClear {
                                session_id: self.session_id,
                            });
                        }
                        if parsed.rewind_lines > 0 {
                            let mut rem = parsed.rewind_lines;
                            while rem > 0 && !self.pending_lines.is_empty() {
                                self.pending_lines.pop_back();
                                rem -= 1;
                            }
                            self.pending_rewind = self.pending_rewind.saturating_add(rem).min(64);
                        }
                        if !parsed.completed_lines.is_empty() {
                            if self.pending_lines.is_empty() {
                                self.batch_started = Some(Instant::now());
                            }
                            self.pending_lines.extend(parsed.completed_lines);
                            if !self.flush_batches(false, final_drain) {
                                return;
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let _ = self.flush_batches(true, final_drain);
                    break;
                }
                Err(_) => break,
            }
        }
        if final_drain {
            let _ = self.flush_batches(true, true);
        }
    }

    pub(crate) fn sync_passthrough(
        &mut self,
        alt_event: Option<AltScreenEvent>,
        had_new_bytes: bool,
        final_drain: bool,
    ) {
        let want_passthrough = match alt_event {
            Some(AltScreenEvent::Enter) => true,
            Some(AltScreenEvent::Leave) | None => {
                self.pty.is_alt_screen() || self.pty.is_raw_mode()
            }
        };

        if !*self.passthrough_active && want_passthrough {
            if !self.should_discard() {
                if let Some(partial) = self.ansi.flush_partial() {
                    if self.pending_lines.is_empty() {
                        self.batch_started = Some(Instant::now());
                    }
                    self.pending_lines.push_back(partial);
                }
                let _ = self.flush_batches(true, final_drain);
            } else {
                self.discard_pending();
            }
            *self.passthrough_active = true;
            self.pty.set_tui_passthrough(true);
            let _ = self.passthrough_tx.send(self.pty.grid_snapshot());
            let _ = self.event_tx.send(ShellEvent::EnterPassthrough {
                session_id: self.session_id,
            });
            if had_new_bytes && self.credits.claim_passthrough_redraw() {
                let _ = self.event_tx.send(ShellEvent::PassthroughRedraw {
                    session_id: self.session_id,
                });
            }
        } else if *self.passthrough_active && !want_passthrough {
            *self.passthrough_active = false;
            self.credits.clear_passthrough_redraw();
            self.pty.set_tui_passthrough(false);
            let _ = self.event_tx.send(ShellEvent::LeavePassthrough {
                session_id: self.session_id,
            });
        } else if *self.passthrough_active && had_new_bytes {
            let _ = self.passthrough_tx.send(self.pty.grid_snapshot());
            if self.credits.claim_passthrough_redraw() {
                let _ = self.event_tx.send(ShellEvent::PassthroughRedraw {
                    session_id: self.session_id,
                });
            }
        }

        // Manual Passthrough on a canonical command (e.g. `tail -f` + `a`/`i`):
        // publish live terminal grid snapshots without suppressing `OutputLines`.
        if self.pty.is_manual_passthrough() && !*self.passthrough_active {
            let cur_gen = self.pty.manual_passthrough_gen();
            if cur_gen != self.last_manual_gen || had_new_bytes {
                self.last_manual_gen = cur_gen;
                let _ = self.passthrough_tx.send(self.pty.grid_snapshot());
                if self.credits.claim_passthrough_redraw() {
                    let _ = self.event_tx.send(ShellEvent::PassthroughRedraw {
                        session_id: self.session_id,
                    });
                }
            }
        }
    }
}
