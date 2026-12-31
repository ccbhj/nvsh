mod codec;
pub mod grid;
pub mod keys;

use std::collections::HashMap;
use std::io::BufReader;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use rmpv::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use crate::nvim::codec::{
    decode_lsp_request, decode_rc_files, encode_lsp_response, encode_msg, encode_output_line,
};
use crate::types::{
    OutputCreditGuard, OutputLine, PromptLspRequest, PromptLspResponse, PromptRender, RcFileSpec,
    SessionId, TermSize,
};

const BRIDGE_LUA: &str = include_str!("../../lua/nvsh_bridge.lua");
const BRIDGE_MODULES: &[(&str, &str)] = &[
    ("nvsh.state", include_str!("../../lua/nvsh/state.lua")),
    ("nvsh.ansi", include_str!("../../lua/nvsh/ansi.lua")),
    ("nvsh.blocks", include_str!("../../lua/nvsh/blocks.lua")),
    ("nvsh.lsp", include_str!("../../lua/nvsh/lsp.lua")),
    ("nvsh.prompt", include_str!("../../lua/nvsh/prompt.lua")),
    ("nvsh.nav", include_str!("../../lua/nvsh/nav.lua")),
    ("nvsh.history", include_str!("../../lua/nvsh/history.lua")),
    (
        "nvsh.window_policy",
        include_str!("../../lua/nvsh/window_policy.lua"),
    ),
    ("nvsh.bridge", include_str!("../../lua/nvsh/bridge.lua")),
];

/// Events produced by the embedded Neovim process and Lua bridge.
#[derive(Debug)]
pub enum NvimIncoming {
    Redraw(Vec<Value>),
    TransparentBg(bool),
    SessionCreated {
        session_id: SessionId,
        cwd: String,
        rc_files: Vec<RcFileSpec>,
    },
    SessionDestroyed {
        session_id: SessionId,
    },
    ActiveSessionChanged {
        session_id: Option<SessionId>,
    },
    SubmitCommand {
        session_id: SessionId,
        cmd_id: u64,
        command: String,
        stdin_input: Option<String>,
    },
    CheckComplete {
        session_id: SessionId,
        command: String,
        msgid: u64,
    },
    HistoryStep {
        session_id: SessionId,
        delta: i32,
        current: String,
        msgid: u64,
    },
    HistoryList {
        msgid: u64,
    },
    HistorySync {
        entries: Vec<String>,
    },
    RequestPassthrough {
        session_id: SessionId,
    },
    HostCwdChanged {
        session_id: SessionId,
        cwd: String,
    },
    ClearBuffer {
        session_id: SessionId,
    },
    LspRequest {
        session_id: SessionId,
        req_id: u64,
        request: PromptLspRequest,
    },
    QuitRequested,
    Exited,
}

/// Configuration for launching the embedded Neovim instance.
#[derive(Debug, Clone)]
pub struct NvimConfig {
    pub use_user_nvim: bool,
    pub init_lua_override: Option<String>,
    pub initial_size: TermSize,
    pub initial_cwd: String,
}

impl Default for NvimConfig {
    fn default() -> Self {
        Self {
            use_user_nvim: false,
            init_lua_override: None,
            initial_size: TermSize::default(),
            initial_cwd: ".".to_string(),
        }
    }
}

enum PendingEntry {
    Request(oneshot::Sender<std::result::Result<Value, Value>>),
    Ack(Option<OutputCreditGuard>),
}

type PendingMap = Arc<Mutex<HashMap<u64, PendingEntry>>>;

/// Async MsgPack-RPC client managing an embedded `nvim --embed` process.
pub struct NvimClient {
    writer_tx: Option<mpsc::Sender<Vec<u8>>>,
    incoming_rx: mpsc::UnboundedReceiver<NvimIncoming>,
    pending: PendingMap,
    next_msgid: AtomicU64,
    child: Arc<Mutex<Option<Child>>>,
}

impl NvimClient {
    /// Spawn `nvim --embed`, attach `ext_linegrid` UI, and load `nvsh_bridge.lua`.
    pub async fn spawn(config: NvimConfig) -> Result<Self> {
        let mut cmd = Command::new("nvim");
        cmd.arg("--embed")
            .args(["--cmd", "let g:nvsh = 1 | set shortmess+=I"])
            // Mark scripted nvsh startup before plugins react to VimEnter/UIEnter.
            .args(["-c", "let g:nvsh_ready = 1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        if !config.use_user_nvim {
            cmd.env("NVIM_APPNAME", "nvsh");
        }
        if let Some(ref init_path) = config.init_lua_override {
            cmd.arg("-u").arg(init_path);
        }
        if Path::new(&config.initial_cwd).exists() {
            cmd.current_dir(&config.initial_cwd);
        }

        let mut child = cmd.spawn().context("failed to spawn nvim --embed")?;
        let std_stdin = child.stdin.take().context("missing nvim stdin pipe")?;
        let std_stdout = child.stdout.take().context("missing nvim stdout pipe")?;

        let async_stdin = tokio::fs::File::from_std(std::fs::File::from(OwnedFd::from(std_stdin)));
        let (writer_tx, mut writer_rx) = mpsc::channel::<Vec<u8>>(256);
        tokio::spawn(async move {
            let mut stdin = async_stdin;
            while let Some(frame) = writer_rx.recv().await {
                if stdin.write_all(&frame).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let reader_pending = Arc::clone(&pending);
        let reader_writer_tx = writer_tx.clone();

        std::thread::Builder::new()
            .name("nvim-rpc-reader".to_string())
            .spawn(move || {
                rpc_reader_loop(std_stdout, incoming_tx, reader_pending, reader_writer_tx);
            })
            .context("failed to spawn nvim rpc reader thread")?;

        let client = Self {
            writer_tx: Some(writer_tx),
            incoming_rx,
            pending,
            next_msgid: AtomicU64::new(1),
            child: Arc::new(Mutex::new(Some(child))),
        };

        let api_info = client.request("nvim_get_api_info", vec![]).await?;
        let channel_id = api_info
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow!("unexpected nvim_get_api_info response: {api_info:?}"))?;

        let ui_opts = Value::Map(vec![
            (Value::from("ext_linegrid"), Value::from(true)),
            (Value::from("rgb"), Value::from(true)),
        ]);
        client
            .request(
                "nvim_ui_attach",
                vec![
                    Value::from(config.initial_size.cols),
                    Value::from(config.initial_size.rows),
                    ui_opts,
                ],
            )
            .await?;

        for (name, src) in BRIDGE_MODULES {
            client
                .exec_lua(
                    "local name, src = ... package.preload[name] = function() local chunk = assert(load(src, '@' .. name)) return chunk() end",
                    vec![Value::from(*name), Value::from(*src)],
                )
                .await?;
        }

        client
            .exec_lua(
                BRIDGE_LUA,
                vec![Value::from(channel_id), Value::from(config.initial_cwd)],
            )
            .await?;

        Ok(client)
    }

    /// Send an RPC request and await Neovim's response.
    pub async fn request(&self, method: &str, params: Vec<Value>) -> Result<Value> {
        let msgid = self.next_msgid.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap();
            guard.insert(msgid, PendingEntry::Request(tx));
        }

        let frame = encode_msg(&Value::Array(vec![
            Value::from(0u64),
            Value::from(msgid),
            Value::from(method),
            Value::Array(params),
        ]))?;

        if let Err(err) = self.send_raw(frame).await {
            self.pending.lock().unwrap().remove(&msgid);
            return Err(err);
        }

        match rx.await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(rpc_err)) => Err(anyhow!("nvim rpc error for {method}: {rpc_err:?}")),
            Err(_) => Err(anyhow!("nvim rpc channel closed while waiting for {method}")),
        }
    }

    /// Send an RPC notification without awaiting a response.
    pub async fn notify(&self, method: &str, params: Vec<Value>) -> Result<()> {
        let frame = encode_msg(&Value::Array(vec![
            Value::from(2u64),
            Value::from(method),
            Value::Array(params),
        ]))?;
        self.send_raw(frame).await
    }

    /// Reply to an incoming `rpcrequest` from Neovim.
    pub async fn send_response(
        &self,
        msgid: u64,
        result: std::result::Result<Value, Value>,
    ) -> Result<()> {
        let (err_val, res_val) = match result {
            Ok(v) => (Value::Nil, v),
            Err(e) => (e, Value::Nil),
        };
        let frame = encode_msg(&Value::Array(vec![
            Value::from(1u64),
            Value::from(msgid),
            err_val,
            res_val,
        ]))?;
        self.send_raw(frame).await
    }

    /// Send Neovim key notation input via `nvim_input`.
    pub async fn input(&self, keys: &str) -> Result<()> {
        self.notify("nvim_input", vec![Value::from(keys)]).await
    }

    /// Resize the Neovim UI grid via `nvim_ui_try_resize`.
    pub async fn resize(&self, size: TermSize) -> Result<()> {
        self.notify(
            "nvim_ui_try_resize",
            vec![Value::from(size.cols), Value::from(size.rows)],
        )
        .await
    }

    /// Execute Lua code with arguments via `nvim_exec_lua` and return its result.
    pub async fn exec_lua(&self, code: &str, args: Vec<Value>) -> Result<Value> {
        self.request(
            "nvim_exec_lua",
            vec![Value::from(code), Value::Array(args)],
        )
        .await
    }

    /// Append output lines and ANSI highlight spans to the output block for `(session_id, cmd_id)`.
    pub async fn append_output(
        &self,
        session_id: SessionId,
        cmd_id: u64,
        lines: &[OutputLine],
        rewind_lines: usize,
    ) -> Result<()> {
        let encoded_lines = Value::Array(lines.iter().map(encode_output_line).collect());
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.append_output(...)"),
                Value::Array(vec![
                    Value::from(session_id),
                    Value::from(cmd_id),
                    encoded_lines,
                    Value::from(rewind_lines as u64),
                ]),
            ],
        )
        .await
    }

    /// Append output lines via a non-blocking MsgPack-RPC request whose Neovim reply drops
    /// `credit` inside `rpc_reader_loop`, pacing `ShellEngine` end-to-end without awaiting here.
    pub async fn append_output_paced(
        &self,
        session_id: SessionId,
        cmd_id: u64,
        lines: &[OutputLine],
        rewind_lines: usize,
        credit: Option<OutputCreditGuard>,
    ) -> Result<()> {
        let Some(credit) = credit else {
            return self
                .append_output(session_id, cmd_id, lines, rewind_lines)
                .await;
        };

        let msgid = self.next_msgid.fetch_add(1, Ordering::Relaxed);
        let encoded_lines = Value::Array(lines.iter().map(encode_output_line).collect());
        let frame = encode_msg(&Value::Array(vec![
            Value::from(0u64),
            Value::from(msgid),
            Value::from("nvim_exec_lua"),
            Value::Array(vec![
                Value::from("return _G.nvsh_bridge.append_output(...)"),
                Value::Array(vec![
                    Value::from(session_id),
                    Value::from(cmd_id),
                    encoded_lines,
                    Value::from(rewind_lines as u64),
                ]),
            ]),
        ]))?;

        {
            let mut guard = self.pending.lock().unwrap();
            guard.insert(msgid, PendingEntry::Ack(Some(credit)));
        }

        if let Err(err) = self.send_raw(frame).await {
            self.pending.lock().unwrap().remove(&msgid);
            return Err(err);
        }
        Ok(())
    }

    /// Mark command `(session_id, cmd_id)` finished, update metadata, and open a new Active Prompt
    /// (or wipe/close the Session Buffer if `exited_shell` is true).
    pub async fn finish_command(
        &self,
        session_id: SessionId,
        cmd_id: u64,
        exit_code: i32,
        duration_ms: u64,
        cwd: &str,
        exited_shell: bool,
    ) -> Result<()> {
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.finish_command(...)"),
                Value::Array(vec![
                    Value::from(session_id),
                    Value::from(cmd_id),
                    Value::from(exit_code),
                    Value::from(duration_ms),
                    Value::from(cwd),
                    Value::from(exited_shell),
                ]),
            ],
        )
        .await
    }

    /// Mark execution `(session_id, cmd_id)` as a Background Job and open a fresh Active Prompt.
    pub async fn mark_backgrounded(&self, session_id: SessionId, cmd_id: u64) -> Result<()> {
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.mark_backgrounded(...)"),
                Value::Array(vec![Value::from(session_id), Value::from(cmd_id)]),
            ],
        )
        .await
    }

    /// Scroll the Active Prompt to the top of the viewport without deleting past Executions.
    pub async fn viewport_clear(&self, session_id: SessionId) -> Result<()> {
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.viewport_clear(...)"),
                Value::Array(vec![Value::from(session_id)]),
            ],
        )
        .await
    }

    /// Synchronize a Session Buffer's working directory from the shell engine.
    pub async fn set_session_cwd(&self, session_id: SessionId, cwd: &str) -> Result<()> {
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.set_session_cwd(...)"),
                Value::Array(vec![Value::from(session_id), Value::from(cwd)]),
            ],
        )
        .await
    }

    /// Update a Session Buffer's rendered Active Prompt (`PS1` and optional `PS2` continuation);
    /// `None` restores default `$ ` and `> `.
    pub async fn set_prompt(
        &self,
        session_id: SessionId,
        prompt: Option<&PromptRender>,
    ) -> Result<()> {
        let (pre_lines, prefix, continuation) = match prompt {
            Some(p) => (
                Value::Array(p.pre_lines.iter().map(encode_output_line).collect()),
                p.prefix.as_ref().map_or(Value::Nil, encode_output_line),
                p.continuation
                    .as_ref()
                    .map_or(Value::Nil, encode_output_line),
            ),
            None => (Value::Nil, Value::Nil, Value::Nil),
        };
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.set_prompt(...)"),
                Value::Array(vec![
                    Value::from(session_id),
                    pre_lines,
                    prefix,
                    continuation,
                ]),
            ],
        )
        .await
    }

    /// Emit `NvshPassthroughEnter` / `NvshPassthroughLeave` User autocmd for `session_id`.
    pub async fn emit_passthrough_event(&self, session_id: SessionId, entered: bool) -> Result<()> {
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.emit_passthrough_event(...)"),
                Value::Array(vec![Value::from(session_id), Value::from(entered)]),
            ],
        )
        .await
    }

    /// Insert a captured PTY screen snapshot into the Session Buffer.
    pub async fn insert_snapshot(&self, session_id: SessionId, lines: &[String]) -> Result<()> {
        let encoded = Value::Array(lines.iter().map(|l| Value::from(l.as_str())).collect());
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.insert_snapshot(...)"),
                Value::Array(vec![Value::from(session_id), encoded]),
            ],
        )
        .await
    }

    /// Insert captured RC auto-loading output into the Session Buffer.
    pub async fn insert_rc_output(
        &self,
        session_id: SessionId,
        label: &str,
        lines: &[OutputLine],
    ) -> Result<()> {
        let encoded_lines = Value::Array(lines.iter().map(encode_output_line).collect());
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.insert_rc_output(...)"),
                Value::Array(vec![
                    Value::from(session_id),
                    Value::from(label),
                    encoded_lines,
                ]),
            ],
        )
        .await
    }

    /// Deliver an asynchronous Active Prompt LSP response back to the Lua in-process LSP client.
    pub async fn send_lsp_response(
        &self,
        session_id: SessionId,
        req_id: u64,
        response: &PromptLspResponse,
    ) -> Result<()> {
        let (kind_str, encoded_payload) = encode_lsp_response(response);
        self.notify(
            "nvim_exec_lua",
            vec![
                Value::from("return _G.nvsh_bridge.lsp_response(...)"),
                Value::Array(vec![
                    Value::from(session_id),
                    Value::from(req_id),
                    Value::from(kind_str),
                    encoded_payload,
                ]),
            ],
        )
        .await
    }

    /// Receive the next incoming event from Neovim.
    pub async fn recv_event(&mut self) -> Option<NvimIncoming> {
        self.incoming_rx.recv().await
    }

    /// Non-blocking attempt to pop an incoming event from Neovim.
    pub fn try_recv_event(
        &mut self,
    ) -> std::result::Result<NvimIncoming, mpsc::error::TryRecvError> {
        self.incoming_rx.try_recv()
    }

    async fn send_raw(&self, frame: Vec<u8>) -> Result<()> {
        let tx = self
            .writer_tx
            .as_ref()
            .ok_or_else(|| anyhow!("nvim stdin writer closed"))?;
        tx.send(frame)
            .await
            .map_err(|_| anyhow!("nvim stdin writer task terminated"))
    }
}

impl Drop for NvimClient {
    fn drop(&mut self) {
        self.writer_tx.take();
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
    }
}

fn rpc_reader_loop(
    stdout: std::process::ChildStdout,
    incoming_tx: mpsc::UnboundedSender<NvimIncoming>,
    pending: PendingMap,
    writer_tx: mpsc::Sender<Vec<u8>>,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        let msg = match rmpv::decode::read_value(&mut reader) {
            Ok(val) => val,
            Err(_) => {
                // Fail any pending callers and notify exited.
                if let Ok(mut guard) = pending.lock() {
                    guard.clear();
                }
                let _ = incoming_tx.send(NvimIncoming::Exited);
                break;
            }
        };

        let Some(arr) = msg.as_array() else {
            continue;
        };
        let Some(msg_type) = arr.first().and_then(|v| v.as_u64()) else {
            continue;
        };

        match msg_type {
            // [0, msgid, method, params]
            0 => {
                let Some(msgid) = arr.get(1).and_then(|v| v.as_u64()) else {
                    continue;
                };
                let method = arr.get(2).and_then(|v| v.as_str()).unwrap_or("");
                let params = arr.get(3).and_then(|v| v.as_array());

                match method {
                    "nvsh_is_complete" => {
                        let session_id = params
                            .and_then(|p| p.first())
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let command = params
                            .and_then(|p| p.get(1))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let _ = incoming_tx.send(NvimIncoming::CheckComplete {
                            session_id,
                            command,
                            msgid,
                        });
                    }
                    "nvsh_history" => {
                        let session_id = params
                            .and_then(|p| p.first())
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let delta = params
                            .and_then(|p| p.get(1))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0) as i32;
                        let current = params
                            .and_then(|p| p.get(2))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let _ = incoming_tx.send(NvimIncoming::HistoryStep {
                            session_id,
                            delta,
                            current,
                            msgid,
                        });
                    }
                    "nvsh_history_list" => {
                        let _ = incoming_tx.send(NvimIncoming::HistoryList { msgid });
                    }
                    other => {
                        if let Ok(frame) = encode_msg(&Value::Array(vec![
                            Value::from(1u64),
                            Value::from(msgid),
                            Value::from(format!("unknown rpc method: {other}")),
                            Value::Nil,
                        ])) {
                            let _ = writer_tx.blocking_send(frame);
                        }
                    }
                }
            }
            // [1, msgid, error, result]
            1 => {
                let Some(msgid) = arr.get(1).and_then(|v| v.as_u64()) else {
                    continue;
                };
                let err = arr.get(2).cloned().unwrap_or(Value::Nil);
                let res = arr.get(3).cloned().unwrap_or(Value::Nil);
                if let Some(entry) = pending.lock().unwrap().remove(&msgid) {
                    match entry {
                        PendingEntry::Request(tx) => {
                            let payload = if err.is_nil() { Ok(res) } else { Err(err) };
                            let _ = tx.send(payload);
                        }
                        PendingEntry::Ack(_credit) => {
                            // Dropping `_credit` releases one output credit back to ShellEngine.
                        }
                    }
                }
            }
            // [2, method, params]
            2 => {
                let method = arr.get(1).and_then(|v| v.as_str()).unwrap_or("");
                let params = arr
                    .get(2)
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();

                match method {
                    "redraw" => {
                        let _ = incoming_tx.send(NvimIncoming::Redraw(params));
                    }
                    "nvsh_session_created" => {
                        let session_id = params.first().and_then(|v| v.as_u64()).unwrap_or(0);
                        let cwd = params
                            .get(1)
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let rc_files = decode_rc_files(params.get(2));
                        let _ = incoming_tx.send(NvimIncoming::SessionCreated {
                            session_id,
                            cwd,
                            rc_files,
                        });
                    }
                    "nvsh_session_destroyed" => {
                        let session_id = params.first().and_then(|v| v.as_u64()).unwrap_or(0);
                        let _ = incoming_tx.send(NvimIncoming::SessionDestroyed { session_id });
                    }
                    "nvsh_active_session" => {
                        let session_id = params.first().and_then(|v| v.as_u64());
                        let _ = incoming_tx.send(NvimIncoming::ActiveSessionChanged { session_id });
                    }
                    "nvsh_submit" => {
                        let session_id = params.first().and_then(|v| v.as_u64()).unwrap_or(0);
                        let cmd_id = params.get(1).and_then(|v| v.as_u64()).unwrap_or(0);
                        let command = params
                            .get(2)
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let stdin_input = params
                            .get(3)
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let _ = incoming_tx.send(NvimIncoming::SubmitCommand {
                            session_id,
                            cmd_id,
                            command,
                            stdin_input,
                        });
                    }
                    "nvsh_history_sync" => {
                        let entries = params
                            .first()
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let _ = incoming_tx.send(NvimIncoming::HistorySync { entries });
                    }
                    "nvsh_enter_passthrough" => {
                        let session_id = params.first().and_then(|v| v.as_u64()).unwrap_or(0);
                        let _ = incoming_tx.send(NvimIncoming::RequestPassthrough { session_id });
                    }
                    "nvsh_host_cwd" => {
                        let session_id = params.first().and_then(|v| v.as_u64()).unwrap_or(0);
                        let cwd = params
                            .get(1)
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let _ = incoming_tx.send(NvimIncoming::HostCwdChanged { session_id, cwd });
                    }
                    "nvsh_clear" => {
                        let session_id = params.first().and_then(|v| v.as_u64()).unwrap_or(0);
                        let _ = incoming_tx.send(NvimIncoming::ClearBuffer { session_id });
                    }
                    "nvsh_lsp_request" => {
                        let session_id = params.first().and_then(|v| v.as_u64()).unwrap_or(0);
                        let req_id = params.get(1).and_then(|v| v.as_u64()).unwrap_or(0);
                        let method = params.get(2).and_then(|v| v.as_str()).unwrap_or("");
                        let payload = params
                            .get(3)
                            .and_then(|v| v.as_array())
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        if let Some(request) = decode_lsp_request(method, payload) {
                            let _ = incoming_tx.send(NvimIncoming::LspRequest {
                                session_id,
                                req_id,
                                request,
                            });
                        }
                    }
                    "nvsh_transparent_bg" => {
                        let transparent = params.first().and_then(|v| v.as_bool()).unwrap_or(false);
                        let _ = incoming_tx.send(NvimIncoming::TransparentBg(transparent));
                    }
                    "nvsh_quit" => {
                        let _ = incoming_tx.send(NvimIncoming::QuitRequested);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvim::grid::GridState;
    use crate::types::{AnsiColor, AnsiSpan};
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn spawn_nvim_bridge_lifecycle() {
        let mut client = NvimClient::spawn(NvimConfig {
            use_user_nvim: false,
            init_lua_override: None,
            initial_size: TermSize { rows: 24, cols: 80 },
            initial_cwd: std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        })
        .await
        .expect("spawn embedded nvim");

        let mut grid = GridState::new();

        // Drain initial events until SessionCreated & prompt "$ " appear.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut session_id = None;
        let mut saw_prompt = false;
        while tokio::time::Instant::now() < deadline {
            match timeout(Duration::from_millis(200), client.recv_event()).await {
                Ok(Some(NvimIncoming::SessionCreated {
                    session_id: sid, ..
                })) => {
                    session_id = Some(sid);
                }
                Ok(Some(NvimIncoming::Redraw(events))) => {
                    if grid.apply_redraw(&events) {
                        let screen = grid.composite();
                        let first_row: String =
                            screen.cells.iter().take(2).map(|c| c.ch.as_str()).collect();
                        if first_row == "$ " {
                            saw_prompt = true;
                        }
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
            if session_id.is_some() && saw_prompt {
                break;
            }
        }
        let sid = session_id.expect("expected initial SessionCreated event");
        assert!(saw_prompt, "expected initial prompt '$ ' in composited grid");

        // Register a User autocmd to observe Session Events.
        client
            .exec_lua(
                r#"
                _G._test_events = {}
                for _, pat in ipairs({
                  "NvshCommandSubmitted",
                  "NvshCommandFinished",
                  "NvshPassthroughEnter",
                  "NvshPassthroughLeave",
                  "NvshJobBackgrounded",
                }) do
                  vim.api.nvim_create_autocmd("User", {
                    pattern = pat,
                    callback = function(ev)
                      table.insert(_G._test_events, { pat = pat, data = ev.data })
                    end,
                  })
                end
                "#,
                vec![],
            )
            .await
            .expect("register event listener");

        // Type a command and press <CR>.
        client.input("echo hi<CR>").await.expect("send input");

        let mut submitted = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match timeout(Duration::from_millis(300), client.recv_event()).await {
                Ok(Some(NvimIncoming::CheckComplete {
                    session_id: s,
                    command,
                    msgid,
                })) => {
                    assert_eq!(s, sid);
                    assert_eq!(command, "echo hi");
                    client
                        .send_response(msgid, Ok(Value::from(true)))
                        .await
                        .expect("reply check complete");
                }
                Ok(Some(NvimIncoming::SubmitCommand {
                    session_id: s,
                    cmd_id,
                    command,
                    stdin_input,
                })) => {
                    submitted = Some((s, cmd_id, command, stdin_input));
                    break;
                }
                Ok(Some(NvimIncoming::Redraw(events))) => {
                    grid.apply_redraw(&events);
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }

        let (sub_sid, cmd_id, command, stdin_input) =
            submitted.expect("expected SubmitCommand event");
        assert_eq!(sub_sid, sid);
        assert_eq!(command, "echo hi");
        assert!(stdin_input.is_none());

        // While running, pressing 'i' in Normal mode requests Passthrough (ADR-0003).
        client.input("i").await.expect("press i while running");
        let mut requested_pt = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            match timeout(Duration::from_millis(200), client.recv_event()).await {
                Ok(Some(NvimIncoming::RequestPassthrough { session_id: s })) => {
                    assert_eq!(s, sid);
                    requested_pt = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(
            requested_pt,
            "expected RequestPassthrough when pressing i during Running State"
        );

        client
            .emit_passthrough_event(sid, true)
            .await
            .expect("emit passthrough enter");
        client
            .emit_passthrough_event(sid, false)
            .await
            .expect("emit passthrough leave");

        // Append colored output and finish command.
        client
            .append_output(
                sid,
                cmd_id,
                &[OutputLine {
                    text: "hi".to_string(),
                    spans: vec![AnsiSpan {
                        start_col: 0,
                        end_col: 2,
                        fg: Some(AnsiColor::Rgb(255, 0, 0)),
                        bg: None,
                        bold: true,
                        dim: false,
                        italic: false,
                        underline: false,
                        strikethrough: false,
                    }],
                }],
                0,
            )
            .await
            .expect("append output");

        client
            .finish_command(sid, cmd_id, 0, 12, "/tmp", false)
            .await
            .expect("finish command");

        // Verify buffer lines via nvim_exec_lua.
        let lines = client
            .exec_lua("return vim.api.nvim_buf_get_lines(0, 0, -1, false)", vec![])
            .await
            .expect("read buffer lines");
        let lines_arr: Vec<String> = lines
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(lines_arr, vec!["$ echo hi", "hi", ""]);

        // Verify Execution Fold levels & foldtext.
        let fold_info = client
            .exec_lua(
                "return { nvsh_foldexpr(1), nvsh_foldexpr(2), nvsh_foldexpr(3) }",
                vec![],
            )
            .await
            .expect("foldexpr");
        let fold_vals: Vec<String> = fold_info
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(fold_vals, vec![">1", "1", "0"]);

        // Verify Prompt-Scoped Undo (ADR-0002): typing and pressing uuuuu never touches past Executions.
        client
            .input("draft<Esc>uuuuu")
            .await
            .expect("type draft and undo repeatedly");
        tokio::time::sleep(Duration::from_millis(80)).await;
        let lines = client
            .exec_lua("return vim.api.nvim_buf_get_lines(0, 0, -1, false)", vec![])
            .await
            .expect("read buffer lines after undo");
        let lines_arr: Vec<String> = lines
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            lines_arr,
            vec!["$ echo hi", "hi", ""],
            "undo in Active Prompt must never alter historical Executions"
        );

        // Verify Immutable Execution (ADR-0002): BOTH Command Header (line 1) and Output Block (line 2) are read-only.
        client.input("1Gdd2Gdd").await.expect("try dd on cmd & output");
        tokio::time::sleep(Duration::from_millis(80)).await;
        let lines = client
            .exec_lua("return vim.api.nvim_buf_get_lines(0, 0, -1, false)", vec![])
            .await
            .expect("read buffer lines after dd attempt");
        let lines_arr: Vec<String> = lines
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(lines_arr[0], "$ echo hi", "command header must remain read-only");
        assert_eq!(lines_arr[1], "hi", "output line must remain read-only");

        // Verify yio & yic text objects.
        client.input("2Gyio").await.expect("yank inner output");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let reg0 = client
            .exec_lua("return vim.fn.getreg('\"')", vec![])
            .await
            .expect("getreg yio");
        assert_eq!(reg0.as_str().unwrap(), "hi\n");

        client.input("1Gyic").await.expect("yank inner command");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let reg0 = client
            .exec_lua("return vim.fn.getreg('\"')", vec![])
            .await
            .expect("getreg yic");
        assert_eq!(reg0.as_str().unwrap(), "echo hi");

        // Verify Normal 'e' on historical Execution copies command into Active Prompt & enters Insert Mode.
        client.input("1Ge").await.expect("press e on historical command");
        tokio::time::sleep(Duration::from_millis(80)).await;
        let lines = client
            .exec_lua("return vim.api.nvim_buf_get_lines(0, 0, -1, false)", vec![])
            .await
            .expect("read lines after e");
        let lines_arr: Vec<String> = lines
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(lines_arr, vec!["$ echo hi", "hi", "echo hi"]);

        // Test <C-p> history stepping on the prompt.
        client.input("<C-p>").await.expect("send C-p");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut got_history = false;
        while tokio::time::Instant::now() < deadline {
            match timeout(Duration::from_millis(300), client.recv_event()).await {
                Ok(Some(NvimIncoming::HistoryStep {
                    session_id: s,
                    delta,
                    current,
                    msgid,
                })) => {
                    assert_eq!(s, sid);
                    assert_eq!(delta, -1);
                    assert_eq!(current, "echo hi");
                    client
                        .send_response(msgid, Ok(Value::from("echo hi")))
                        .await
                        .expect("reply history");
                    got_history = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(got_history, "expected HistoryStep event");

        // Replay historical command on line 1 with Normal <CR>.
        client.input("<Esc>1G<CR>").await.expect("replay line 1");
        let mut replayed = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match timeout(Duration::from_millis(300), client.recv_event()).await {
                Ok(Some(NvimIncoming::SubmitCommand {
                    session_id: s,
                    cmd_id,
                    command,
                    stdin_input,
                })) => {
                    replayed = Some((s, cmd_id, command, stdin_input));
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        let (replay_sid, replay_id, replay_cmd, replay_stdin) =
            replayed.expect("expected replay SubmitCommand");
        assert_eq!(replay_sid, sid);
        assert_eq!(replay_cmd, "echo hi");
        assert!(replay_stdin.is_none());
        client
            .finish_command(sid, replay_id, 0, 5, "/tmp", false)
            .await
            .expect("finish replay");

        // Verify Session Events were recorded.
        let event_count = client
            .exec_lua("return #_G._test_events", vec![])
            .await
            .expect("event count");
        assert!(
            event_count.as_u64().unwrap_or(0) >= 4,
            "expected Session Events to fire"
        );

        // Test :NvshClear resets buffer and emits ClearBuffer { session_id }.
        client.input("<Esc>:NvshClear<CR>").await.expect("clear buffer");
        let mut cleared_sid = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match timeout(Duration::from_millis(300), client.recv_event()).await {
                Ok(Some(NvimIncoming::ClearBuffer { session_id: s })) => {
                    cleared_sid = Some(s);
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert_eq!(cleared_sid, Some(sid), "expected ClearBuffer for session");

        let lines = client
            .exec_lua("return vim.api.nvim_buf_get_lines(0, 0, -1, false)", vec![])
            .await
            .expect("read buffer lines after clear");
        let lines_arr: Vec<String> = lines
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(lines_arr, vec![""]);

        // Test insert_snapshot.
        client
            .insert_snapshot(sid, &["snap1".to_string(), "snap2".to_string()])
            .await
            .expect("insert snapshot");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let lines = client
            .exec_lua("return vim.api.nvim_buf_get_lines(0, 0, -1, false)", vec![])
            .await
            .expect("read buffer lines after snapshot");
        let lines_arr: Vec<String> = lines
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(lines_arr, vec!["snap1", "snap2", ""]);

        // Test QuitPre emits QuitRequested.
        client.input("<Esc>:q!<CR>").await.expect("quit");
        let mut quit_seen = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match timeout(Duration::from_millis(300), client.recv_event()).await {
                Ok(Some(NvimIncoming::QuitRequested)) => {
                    quit_seen = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(quit_seen, "expected QuitRequested event");
    }

}
