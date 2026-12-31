use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, watch};

use crate::shell::ShellEngine;
use crate::shell::posix::ShellInitOptions;
use crate::shell::pty::{PassthroughGrid, PtyControl};
use crate::types::{
    OutputCredits, RcFileSpec, SessionId, SessionLifecycle, ShellEvent, ShellRequest, TermSize,
};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Workspace-scoped command history with per-session step cursors and JSONL persistence.
#[derive(Debug, Default)]
struct HistoryStoreInner {
    entries: Vec<String>,
    cursors: HashMap<SessionId, (usize, String)>,
    path: Option<PathBuf>,
}

/// Workspace-scoped command history with per-session step cursors and JSONL persistence.
/// Cheaply cloneable via `Arc<Mutex<_>>` so `AppRuntime`, `SessionManager`, and every
/// `ShellEngine` share one single source of truth.
#[derive(Debug, Clone, Default)]
pub struct HistoryStore {
    inner: Arc<Mutex<HistoryStoreInner>>,
}

impl HistoryStore {
    fn load_entries_from(path: &Path) -> Vec<String> {
        let mut entries = Vec::new();
        if let Ok(contents) = fs::read_to_string(path) {
            for raw_line in contents.lines() {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let decoded = decode_history_line(trimmed);
                if !decoded.trim().is_empty() {
                    entries.push(decoded);
                }
            }
        }
        entries
    }

    /// Load existing history entries from `path` (if provided and readable) using one JSON string per line.
    pub fn new(path: Option<PathBuf>) -> Self {
        let entries = path
            .as_deref()
            .map(Self::load_entries_from)
            .unwrap_or_default();
        Self {
            inner: Arc::new(Mutex::new(HistoryStoreInner {
                entries,
                cursors: HashMap::new(),
                path,
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HistoryStoreInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record a submitted command, deduplicating consecutive identical entries and appending to disk.
    pub fn push(&self, session_id: SessionId, command: String) {
        let mut inner = self.lock();
        inner.cursors.remove(&session_id);
        if command.trim().is_empty() {
            return;
        }
        if inner.entries.last().map(String::as_str) != Some(command.as_str()) {
            if let Some(ref path) = inner.path {
                let _ = append_history_entry(path, &command);
            }
            inner.entries.push(command);
        }
    }

    /// Replace the newest history entry (used after Bash `!` history expansion).
    pub fn replace_last(&self, command: String) {
        let mut inner = self.lock();
        if command.trim().is_empty() {
            return;
        }
        if let Some(last) = inner.entries.last_mut() {
            *last = command;
        } else {
            inner.entries.push(command);
        }
        if let Some(ref path) = inner.path {
            let _ = rewrite_history_file(path, &inner.entries);
        }
    }

    /// Step backward (`delta < 0`) or forward (`delta > 0`) through history for a specific session,
    /// preserving the unsent draft command until stepping back past the newest entry.
    pub fn step(&self, session_id: SessionId, delta: i32, current: &str) -> String {
        let mut inner = self.lock();
        if inner.entries.is_empty() || delta == 0 {
            return current.to_string();
        }

        let steps = delta.unsigned_abs() as usize;
        if delta < 0 {
            let len = inner.entries.len();
            let next_idx = match inner.cursors.get_mut(&session_id) {
                None => {
                    let idx = len.saturating_sub(steps);
                    inner.cursors.insert(session_id, (idx, current.to_string()));
                    idx
                }
                Some((idx, _)) => {
                    *idx = idx.saturating_sub(steps);
                    *idx
                }
            };
            inner.entries[next_idx].clone()
        } else {
            let len = inner.entries.len();
            match inner.cursors.get_mut(&session_id) {
                None => current.to_string(),
                Some((idx, _)) if *idx + steps < len => {
                    *idx += steps;
                    let target = *idx;
                    inner.entries[target].clone()
                }
                Some(_) => inner
                    .cursors
                    .remove(&session_id)
                    .map(|(_, draft)| draft)
                    .unwrap_or_else(|| current.to_string()),
            }
        }
    }

    /// Return a snapshot of all stored command history entries in chronological order.
    pub fn entries(&self) -> Vec<String> {
        self.lock().entries.clone()
    }

    /// Remove all entries from history and truncate persistence.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.cursors.clear();
        if let Some(ref path) = inner.path {
            let _ = rewrite_history_file(path, &inner.entries);
        }
    }

    /// Delete a 1-based history offset (negative offsets count back from the end).
    pub fn delete_one_based(&self, offset: isize) -> bool {
        let mut inner = self.lock();
        let len = inner.entries.len() as isize;
        let idx = if offset > 0 {
            offset - 1
        } else if offset < 0 {
            len + offset
        } else {
            return false;
        };
        if idx < 0 || idx >= len {
            return false;
        }
        inner.entries.remove(idx as usize);
        inner.cursors.clear();
        if let Some(ref path) = inner.path {
            let _ = rewrite_history_file(path, &inner.entries);
        }
        true
    }

    /// Flush the current in-memory history list to disk (if a path is configured).
    pub fn flush_to_disk(&self) -> std::io::Result<()> {
        let inner = self.lock();
        if let Some(ref path) = inner.path {
            rewrite_history_file(path, &inner.entries)?;
        }
        Ok(())
    }

    /// Reload history entries from disk (if a path is configured).
    pub fn reload_from_disk(&self) -> std::io::Result<()> {
        let mut inner = self.lock();
        if let Some(ref path) = inner.path {
            let loaded = Self::load_entries_from(path);
            inner.entries = loaded;
            inner.cursors.clear();
        }
        Ok(())
    }

    /// Replace all history entries (for **History Buffer** edits), rewriting persistence and resetting cursors.
    pub fn replace_all(&self, entries: Vec<String>) {
        let mut inner = self.lock();
        inner.entries = entries
            .into_iter()
            .filter(|entry| !entry.trim().is_empty())
            .collect();
        inner.cursors.clear();
        if let Some(ref path) = inner.path {
            let _ = rewrite_history_file(path, &inner.entries);
        }
    }
}

fn ensure_parent_dir(path: &Path) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
}

fn append_history_entry(path: &Path, entry: &str) -> std::io::Result<()> {
    ensure_parent_dir(path);
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", encode_json_string(entry))
}

fn rewrite_history_file(path: &Path, entries: &[String]) -> std::io::Result<()> {
    ensure_parent_dir(path);
    let mut buf = String::new();
    for entry in entries {
        buf.push_str(&encode_json_string(entry));
        buf.push('\n');
    }
    fs::write(path, buf)
}

fn encode_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn decode_history_line(line: &str) -> String {
    decode_json_string(line).unwrap_or_else(|| line.to_string())
}

fn decode_json_string(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{08}'),
            'f' => out.push('\u{0C}'),
            'u' => {
                let code = parse_hex4(&mut chars)?;
                if (0xD800..=0xDBFF).contains(&code) {
                    if chars.next()? != '\\' || chars.next()? != 'u' {
                        return None;
                    }
                    let low = parse_hex4(&mut chars)?;
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return None;
                    }
                    let combined =
                        0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                    out.push(char::from_u32(combined)?);
                } else {
                    out.push(char::from_u32(code as u32)?);
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

fn parse_hex4(chars: &mut impl Iterator<Item = char>) -> Option<u16> {
    let mut val = 0u16;
    for _ in 0..4 {
        let digit = chars.next()?.to_digit(16)? as u16;
        val = (val << 4) | digit;
    }
    Some(val)
}

/// Runtime handle for a single live **Session Buffer** shell engine task.
pub struct SessionHandle {
    pub session_id: SessionId,
    pub req_tx: mpsc::UnboundedSender<ShellRequest>,
    pub pty_control: PtyControl,
    pub passthrough_rx: watch::Receiver<PassthroughGrid>,
    pub output_credits: Arc<OutputCredits>,
    pub lifecycle: SessionLifecycle,
    pub running_cmd_id: Option<u64>,
    pub cwd: String,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Manages the pool of independent **Session Buffer** shell engines keyed by `SessionId`.
pub struct SessionManager {
    sessions: HashMap<SessionId, SessionHandle>,
    event_tx: mpsc::UnboundedSender<ShellEvent>,
    size: TermSize,
    history: HistoryStore,
    shell_options: ShellInitOptions,
}

impl SessionManager {
    /// Create a new multi-session manager routing all shell events to `event_tx`.
    pub fn new(size: TermSize, event_tx: mpsc::UnboundedSender<ShellEvent>) -> Self {
        Self::new_with_history(size, event_tx, HistoryStore::default())
    }

    /// Create a new multi-session manager sharing `history` across all spawned sessions.
    pub fn new_with_history(
        size: TermSize,
        event_tx: mpsc::UnboundedSender<ShellEvent>,
        history: HistoryStore,
    ) -> Self {
        Self::new_with_options(size, event_tx, history, ShellInitOptions::default())
    }

    /// Create a new multi-session manager sharing `history` and POSIX/shell init options.
    pub fn new_with_options(
        size: TermSize,
        event_tx: mpsc::UnboundedSender<ShellEvent>,
        history: HistoryStore,
        shell_options: ShellInitOptions,
    ) -> Self {
        Self {
            sessions: HashMap::new(),
            event_tx,
            size,
            history,
            shell_options,
        }
    }

    /// Spawn a new `ShellEngine` for `session_id` (idempotent if already present) and return its initial cwd.
    pub async fn create_session(
        &mut self,
        session_id: SessionId,
        initial_cwd: Option<String>,
        rc_files: Vec<RcFileSpec>,
    ) -> Result<String> {
        if let Some(existing) = self.sessions.get(&session_id) {
            return Ok(existing.cwd.clone());
        }

        let mut engine = ShellEngine::new_with_options(
            session_id,
            initial_cwd.map(PathBuf::from),
            self.size,
            self.event_tx.clone(),
            &rc_files,
            self.history.clone(),
            self.shell_options.clone(),
        )
        .await?;
        let pty_control = engine.pty_control()?;
        let passthrough_rx = engine.subscribe_passthrough();
        let output_credits = engine.output_credits();
        let cwd = engine.cwd();
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        // Run each ShellEngine on its own OS thread with a dedicated Tokio runtime so synchronous
        // builtins (like `read`) can never starve the UI coordinator or single-threaded tests.
        let thread = std::thread::Builder::new()
            .name(format!("nvsh-shell-{session_id}"))
            .spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(engine.run(req_rx));
                }
            })?;

        self.sessions.insert(
            session_id,
            SessionHandle {
                session_id,
                req_tx,
                pty_control,
                passthrough_rx,
                output_credits,
                lifecycle: SessionLifecycle::Idle,
                running_cmd_id: None,
                cwd: cwd.clone(),
                thread: Some(thread),
            },
        );
        Ok(cwd)
    }

    /// Shut down and remove the session identified by `session_id`.
    pub async fn destroy_session(&mut self, session_id: SessionId) {
        if let Some(handle) = self.sessions.remove(&session_id) {
            shutdown_handle(handle).await;
        }
    }

    /// Borrow a session handle by `SessionId`.
    pub fn get(&self, session_id: SessionId) -> Option<&SessionHandle> {
        self.sessions.get(&session_id)
    }

    /// Mutably borrow a session handle by `SessionId`.
    pub fn get_mut(&mut self, session_id: SessionId) -> Option<&mut SessionHandle> {
        self.sessions.get_mut(&session_id)
    }

    /// Return all active session IDs in ascending order.
    pub fn session_ids(&self) -> Vec<SessionId> {
        let mut ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Check whether no active sessions remain.
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Throttle non-focused sessions' output credit pools and unthrottle the focused session.
    pub fn sync_background_credits(&self, active_session_id: Option<SessionId>) {
        for (&sid, handle) in &self.sessions {
            handle
                .output_credits
                .set_background(active_session_id != Some(sid));
        }
    }

    /// Broadcast a terminal resize to every live session and update the default size for new sessions.
    pub fn resize_all(&mut self, size: TermSize) {
        self.size = size;
        for handle in self.sessions.values() {
            let _ = handle.pty_control.resize_pty(size);
            let _ = handle.req_tx.send(ShellRequest::Resize(size));
        }
    }

    /// Shut down all active sessions cleanly.
    pub async fn shutdown_all(&mut self) {
        let handles: Vec<SessionHandle> = self.sessions.drain().map(|(_, h)| h).collect();
        for handle in &handles {
            handle.output_credits.close();
            handle.pty_control.send_sigint();
            let _ = handle.req_tx.send(ShellRequest::Shutdown);
        }
        for handle in handles {
            shutdown_handle(handle).await;
        }
    }
}

async fn shutdown_handle(mut handle: SessionHandle) {
    handle.output_credits.close();
    handle.pty_control.send_sigint();
    let _ = handle.req_tx.send(ShellRequest::Shutdown);
    drop(handle.req_tx);
    // Close our cloned PTY master fd before joining the shell thread so macOS `ptsclose()`
    // never blocks the exiting PTY session leader waiting for unread master bytes to drain.
    drop(handle.pty_control);
    if let Some(thread) = handle.thread.take() {
        let _ = tokio::time::timeout(
            SHUTDOWN_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let _ = thread.join();
            }),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("nvsh_test_{name}_{}_{nanos}", std::process::id()))
            .join("history.jsonl")
    }

    #[test]
    fn history_store_persists_multiline_dedups_steps_per_session_and_replaces() {
        let path = unique_temp_path("history");
        let dir = path.parent().unwrap().to_path_buf();

        let store = HistoryStore::new(Some(path.clone()));
        assert!(store.entries().is_empty());

        store.push(1, "echo one".to_string());
        store.push(1, "echo one".to_string()); // consecutive dedup
        let multiline = "if true; then\n  echo \"hi \\\\ world\"\nfi".to_string();
        store.push(2, multiline.clone());
        store.push(1, "   \n".to_string()); // ignored empty
        assert_eq!(store.entries(), &["echo one".to_string(), multiline.clone()]);

        // Independent per-session step cursors and draft restoration.
        assert_eq!(store.step(1, -1, "draft1"), multiline);
        assert_eq!(store.step(1, -1, "ignored"), "echo one");
        assert_eq!(store.step(2, -1, "draft2"), multiline);
        assert_eq!(store.step(1, 1, ""), multiline);
        assert_eq!(store.step(1, 1, ""), "draft1");
        assert_eq!(store.step(2, 1, ""), "draft2");

        // Reload from disk and verify lossless multi-line roundtrip.
        let reloaded = HistoryStore::new(Some(path.clone()));
        assert_eq!(
            reloaded.entries(),
            &["echo one".to_string(), multiline.clone()]
        );

        // replace_all updates in-memory entries, resets cursors, and rewrites file.
        assert_eq!(reloaded.step(1, -1, "d"), multiline);
        reloaded.replace_all(vec!["git status".to_string(), "   ".to_string(), "ls -la".to_string()]);
        assert_eq!(reloaded.entries(), &["git status", "ls -la"]);
        assert_eq!(reloaded.step(1, -1, "fresh"), "ls -la");

        let reloaded_after_replace = HistoryStore::new(Some(path.clone()));
        assert_eq!(reloaded_after_replace.entries(), &["git status", "ls -la"]);

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn session_manager_isolates_multiple_sessions_and_destroys_independently() {
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let mut mgr = SessionManager::new(TermSize::default(), event_tx);
        assert!(mgr.is_empty());

        let cwd1 = mgr
            .create_session(1, Some("/tmp".to_string()), Vec::new())
            .await
            .unwrap();
        assert!(cwd1.ends_with("/tmp"), "unexpected cwd1: {cwd1}");
        // Idempotent create_session returns existing cwd.
        let cwd1_again = mgr
            .create_session(1, Some("/".to_string()), Vec::new())
            .await
            .unwrap();
        assert_eq!(cwd1_again, cwd1);

        let cwd2 = mgr
            .create_session(2, Some("/".to_string()), Vec::new())
            .await
            .unwrap();
        assert_eq!(cwd2, "/");
        assert_eq!(mgr.session_ids(), vec![1, 2]);
        assert!(!mgr.is_empty());

        // Set different env vars in session 1 and session 2.
        mgr.get(1)
            .unwrap()
            .req_tx
            .send(ShellRequest::Execute {
                cmd_id: 101,
                command: "export NVSH_TEST_VAR=alpha".to_string(),
                stdin_input: None,
            })
            .unwrap();
        mgr.get(2)
            .unwrap()
            .req_tx
            .send(ShellRequest::Execute {
                cmd_id: 201,
                command: "export NVSH_TEST_VAR=beta".to_string(),
                stdin_input: None,
            })
            .unwrap();

        let mut done_setup = 0;
        while done_setup < 2 {
            if let Some(ShellEvent::Finished { cmd_id, exit_code, .. }) =
                tokio::time::timeout(Duration::from_secs(3), event_rx.recv())
                    .await
                    .expect("setup timed out")
            {
                assert_eq!(exit_code, 0);
                if cmd_id == 101 || cmd_id == 201 {
                    done_setup += 1;
                }
            }
        }

        // Destroy session 1; verify session 2 remains alive with its own cwd and env var.
        mgr.destroy_session(1).await;
        assert!(mgr.get(1).is_none());
        assert_eq!(mgr.session_ids(), vec![2]);

        mgr.get(2)
            .unwrap()
            .req_tx
            .send(ShellRequest::Execute {
                cmd_id: 202,
                command: "printf '%s|%s\\n' \"$PWD\" \"$NVSH_TEST_VAR\"".to_string(),
                stdin_input: None,
            })
            .unwrap();

        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(3), event_rx.recv())
                .await
                .expect("session 2 query timed out")
                .unwrap()
            {
                ShellEvent::OutputLines {
                    session_id: 2,
                    cmd_id: 202,
                    lines,
                    ..
                } => out.extend(lines),
                ShellEvent::Finished {
                    session_id: 2,
                    cmd_id: 202,
                    exit_code,
                    ..
                } => {
                    assert_eq!(exit_code, 0);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "/|beta");

        mgr.shutdown_all().await;
        assert!(mgr.is_empty());
    }
}
