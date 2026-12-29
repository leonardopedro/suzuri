use smol::io::{AsyncReadExt as _, AsyncWriteExt as _};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

/// Environment variable that pins the optional CAS kernel binary.
pub const KERNEL_BIN_VAR: &str = "SUZURI_KERNEL_BIN";
/// Environment variable that selects the kernel wire transport.
pub const KERNEL_TRANSPORT_VAR: &str = "SUZURI_KERNEL_TRANSPORT";
const DEFAULT_KERNEL_BIN: &str = "suzuri-kernel";
const MATHED_KERNEL_MODULE: &str = "mathed_kernel";
const JUPYTER_HEADER_BYTES: usize = 20;
const JUPYTER_TIMEOUT: Duration = Duration::from_secs(5);
/// Linux `ETXTBSY`: the executable was open for write in another process.
const EXECUTABLE_FILE_BUSY: i32 = 26;

/// The wire contract between the bridge and the kernel binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KernelTransport {
    /// `{"block_end","lang","code"}` request and line-delimited
    /// `{"kind":...}` events (the `suzuri-kernel` contract).
    #[default]
    LineDelimited,
    /// `{"module","language","code"}` request and one `{"outputs":[...]}`
    /// JSON reply with Jupyter-shaped outputs (the `mathed_kernel` contract).
    MathedModule,
    /// Framed Jupyter exchange over stdio (`kernel_info_request`,
    /// `execute_request`, `shutdown_request`).
    JupyterStdio,
}

/// One line-delimited JSON output event from the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelOutput {
    Stream { text: String },
    Result { text: String },
    Error { message: String },
}

impl KernelOutput {
    fn parse(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        match value.get("kind")?.as_str()? {
            "stream" => Some(Self::Stream {
                text: value.get("text")?.as_str()?.to_owned(),
            }),
            "result" => Some(Self::Result {
                text: value.get("text")?.as_str()?.to_owned(),
            }),
            "error" => Some(Self::Error {
                message: value.get("message")?.as_str()?.to_owned(),
            }),
            _ => None,
        }
    }
}

/// A reply delivered on the control channel.
struct KernelEvent {
    generation: u64,
    block_end: usize,
    outputs: Vec<KernelOutput>,
    failure: Option<String>,
}

/// The one kernel bridge for a document.
///
/// Execution never happens in the UI process. One job at a time is sent as
/// line-delimited JSON on stdin, and stdout returns line-delimited JSON
/// events. Outputs are derived state keyed by the block end offset; they are
/// never written into the document. A generation fence drops replies from a
/// replaced document, and a failed run keeps the last good output.
pub struct KernelBridge {
    binary: Option<PathBuf>,
    transport: KernelTransport,
    tx: Sender<KernelEvent>,
    rx: Receiver<KernelEvent>,
    generation: u64,
    active: Option<(u64, usize)>,
    last_good: HashMap<usize, String>,
    last_error: Option<String>,
    runs: usize,
}

impl Default for KernelBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl KernelBridge {
    pub fn new() -> Self {
        let binary = resolve_binary(std::env::var_os(KERNEL_BIN_VAR));
        let transport = resolve_transport(std::env::var_os(KERNEL_TRANSPORT_VAR));
        Self::with_binary_and_transport(binary, transport)
    }

    pub fn with_binary(binary: Option<PathBuf>) -> Self {
        Self::with_binary_and_transport(binary, KernelTransport::LineDelimited)
    }

    pub fn with_binary_and_transport(binary: Option<PathBuf>, transport: KernelTransport) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            binary,
            transport,
            tx,
            rx,
            generation: 0,
            active: None,
            last_good: HashMap::new(),
            last_error: None,
            runs: 0,
        }
    }

    pub fn is_available(&self) -> bool {
        self.binary.is_some()
    }

    pub fn binary(&self) -> Option<&Path> {
        self.binary.as_deref()
    }

    pub fn transport(&self) -> KernelTransport {
        self.transport
    }

    pub fn in_flight(&self) -> bool {
        self.active.is_some()
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn runs(&self) -> usize {
        self.runs
    }

    /// Repin the kernel binary and abandon a job started against the old one.
    /// The last good output stays visible.
    pub fn set_binary(&mut self, binary: Option<PathBuf>) {
        if self.binary == binary {
            return;
        }
        self.binary = binary;
        while self.rx.try_recv().is_ok() {}
        self.active = None;
    }

    /// Change the wire transport and abandon a job started against the old one.
    pub fn set_transport(&mut self, transport: KernelTransport) {
        if self.transport == transport {
            return;
        }
        self.transport = transport;
        while self.rx.try_recv().is_ok() {}
        self.active = None;
    }

    /// Queue one execution for the block ending at `block_end`.
    ///
    /// A second submission is rejected while one job is running, because two
    /// workers for the same block would race to replace its derived output.
    pub fn submit(
        &mut self,
        block_end: usize,
        code: &str,
        lang: Option<&str>,
    ) -> Result<u64, String> {
        if self.active.is_some() {
            return Err("a kernel job is already running".into());
        }
        let binary = self.binary.clone().ok_or_else(|| {
            format!("no kernel binary (set {KERNEL_BIN_VAR} or put {DEFAULT_KERNEL_BIN} on PATH)")
        })?;
        let generation = self.generation.checked_add(1).unwrap_or(1);
        self.generation = generation;
        self.active = Some((generation, block_end));
        let tx = self.tx.clone();
        let transport = self.transport;
        let code = code.to_string();
        let request = match transport {
            KernelTransport::LineDelimited => serde_json::json!({
                "block_end": block_end,
                "lang": lang,
                "code": code,
            })
            .to_string(),
            KernelTransport::MathedModule => serde_json::json!({
                "module": MATHED_KERNEL_MODULE,
                "language": lang.unwrap_or("mathed"),
                "code": code,
            })
            .to_string(),
            KernelTransport::JupyterStdio => String::new(),
        };
        self.runs += 1;
        std::thread::spawn(move || {
            let outcome = match transport {
                KernelTransport::JupyterStdio => smol::block_on(run_jupyter_kernel(&binary, &code)),
                _ => smol::block_on(run_kernel(&binary, &request, transport)),
            };
            let event = KernelEvent {
                generation,
                block_end,
                outputs: outcome.outputs,
                failure: outcome.failure,
            };
            if let Err(error) = tx.send(event) {
                log::debug!("kernel bridge receiver is gone: {error}");
            }
        });
        Ok(generation)
    }

    /// Drain replies. Returns the block ends whose output changed.
    pub fn poll(&mut self) -> Vec<usize> {
        let mut changed = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            if self
                .active
                .is_none_or(|(generation, _)| generation != event.generation)
            {
                continue;
            }
            self.active = None;
            if let Some(reason) = event.failure {
                self.last_error = Some(reason);
                continue;
            }
            self.last_error = None;
            let rendered = render_outputs(&event.outputs);
            if rendered.is_empty() {
                self.last_good.remove(&event.block_end);
            } else {
                self.last_good.insert(event.block_end, rendered);
            }
            changed.push(event.block_end);
        }
        changed
    }

    /// The derived output text, keyed by document byte offset.
    pub fn outputs(&self) -> &HashMap<usize, String> {
        &self.last_good
    }

    /// Forget outputs for blocks at or after `from`, and abandon an active job.
    pub fn invalidate_from(&mut self, from: usize) {
        self.last_good.retain(|end, _| *end < from);
        self.active = None;
    }
}

struct RunOutcome {
    outputs: Vec<KernelOutput>,
    failure: Option<String>,
}

/// Retry a transient `ETXTBSY` spawn, which happens when another thread
/// briefly holds the executable open for write across a fork.
fn spawn_kernel_child(
    command: &mut smol::process::Command,
) -> std::io::Result<smol::process::Child> {
    let mut attempts = 0;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.raw_os_error() == Some(EXECUTABLE_FILE_BUSY) && attempts < 20 =>
            {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
}

async fn run_kernel(binary: &Path, request: &str, transport: KernelTransport) -> RunOutcome {
    let mut command = smol::process::Command::new(binary);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match spawn_kernel_child(&mut command) {
        Ok(child) => child,
        Err(error) => {
            return RunOutcome {
                outputs: Vec::new(),
                failure: Some(format!("could not run {}: {error}", binary.display())),
            };
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(error) = stdin.write_all(request.as_bytes()).await {
            return RunOutcome {
                outputs: Vec::new(),
                failure: Some(format!("could not write kernel request: {error}")),
            };
        }
        if let Err(error) = stdin.write_all(b"\n").await {
            return RunOutcome {
                outputs: Vec::new(),
                failure: Some(format!("could not finish kernel request: {error}")),
            };
        }
    }
    let output = match child.output().await {
        Ok(output) => output,
        Err(error) => {
            return RunOutcome {
                outputs: Vec::new(),
                failure: Some(format!("kernel failed: {error}")),
            };
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return RunOutcome {
            outputs: Vec::new(),
            failure: Some(if stderr.is_empty() {
                format!("kernel exited {}", output.status)
            } else {
                stderr
            }),
        };
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    match transport {
        KernelTransport::LineDelimited => RunOutcome {
            outputs: stdout
                .lines()
                .filter_map(KernelOutput::parse)
                .collect::<Vec<_>>(),
            failure: None,
        },
        KernelTransport::MathedModule => match parse_mathed_reply(&stdout) {
            Ok(outputs) => RunOutcome {
                outputs,
                failure: None,
            },
            Err(error) => RunOutcome {
                outputs: Vec::new(),
                failure: Some(error),
            },
        },
        KernelTransport::JupyterStdio => RunOutcome {
            outputs: Vec::new(),
            failure: Some("Jupyter stdio is not a line-delimited transport".to_string()),
        },
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "The kernel worker thread runs without a GPUI dispatcher"
)]
async fn run_jupyter_kernel(binary: &Path, code: &str) -> RunOutcome {
    let mut command = smol::process::Command::new(binary);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match spawn_kernel_child(&mut command) {
        Ok(child) => child,
        Err(error) => {
            return RunOutcome {
                outputs: Vec::new(),
                failure: Some(format!("could not run {}: {error}", binary.display())),
            };
        }
    };
    let Some(mut stdin) = child.stdin.take() else {
        return RunOutcome {
            outputs: Vec::new(),
            failure: Some("kernel stdin unavailable".to_string()),
        };
    };
    let Some(mut stdout) = child.stdout.take() else {
        return RunOutcome {
            outputs: Vec::new(),
            failure: Some("kernel stdout unavailable".to_string()),
        };
    };
    let stderr_thread = child.stderr.take().map(drain_jupyter_stderr);
    let session = jupyter_session_id();
    let mut sequence = 0_u64;

    let result = smol::future::or(
        async {
            let info = jupyter_request(
                &session,
                &mut sequence,
                "kernel_info_request",
                serde_json::json!({}),
            );
            write_jupyter_message(&mut stdin, &info).await?;
            let mut pending = Vec::new();
            collect_jupyter_until(&mut stdout, &mut pending, |message| {
                jupyter_message_type(message) == Some("kernel_info_reply")
            })
            .await?;

            let execute = jupyter_request(
                &session,
                &mut sequence,
                "execute_request",
                serde_json::json!({
                    "code": code,
                    "silent": false,
                    "store_history": false,
                    "user_expressions": {},
                    "allow_stdin": false,
                    "stop_on_error": true,
                }),
            );
            write_jupyter_message(&mut stdin, &execute).await?;
            let (messages, reply) = collect_jupyter_until(&mut stdout, &mut pending, |message| {
                jupyter_message_type(message) == Some("execute_reply")
            })
            .await?;
            let outputs = normalize_jupyter_execute(&messages, &reply);

            let shutdown = jupyter_request(
                &session,
                &mut sequence,
                "shutdown_request",
                serde_json::json!({ "restart": false }),
            );
            if let Err(error) = write_jupyter_message(&mut stdin, &shutdown).await {
                log::debug!("could not write kernel shutdown request: {error}");
            }
            Ok(outputs)
        },
        async {
            smol::Timer::after(JUPYTER_TIMEOUT).await;
            Err(format!(
                "kernel timed out after {} ms",
                JUPYTER_TIMEOUT.as_millis()
            ))
        },
    )
    .await;

    drop(stdin);
    if result.is_err() {
        if let Err(error) = child.kill() {
            log::debug!("could not kill kernel after failure: {error}");
        }
    }
    reap_jupyter_child(&mut child).await;
    let stderr = match stderr_thread {
        Some(thread) => match thread.join() {
            Ok(stderr) => stderr,
            Err(_) => {
                log::debug!("kernel stderr reader panicked");
                String::new()
            }
        },
        None => String::new(),
    };
    match result {
        Ok(outputs) => RunOutcome {
            outputs,
            failure: None,
        },
        Err(mut failure) => {
            if !stderr.is_empty() {
                failure.push_str(": ");
                failure.push_str(&stderr);
            }
            RunOutcome {
                outputs: Vec::new(),
                failure: Some(failure),
            }
        }
    }
}

fn jupyter_session_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("suzuri-{}-{nanos}", std::process::id())
}

fn jupyter_request(
    session: &str,
    sequence: &mut u64,
    message_type: &str,
    content: serde_json::Value,
) -> serde_json::Value {
    let next = sequence.checked_add(1).unwrap_or(1);
    *sequence = next;
    serde_json::json!({
        "header": {
            "msg_id": format!("{session}-{next}"),
            "username": "mathed",
            "session": session,
            "msg_type": message_type,
            "version": "5.3",
        },
        "parent_header": {},
        "metadata": {},
        "content": content,
    })
}

fn jupyter_message_type(message: &serde_json::Value) -> Option<&str> {
    message
        .get("header")
        .and_then(|header| header.get("msg_type"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| message.get("msg_type").and_then(serde_json::Value::as_str))
}

async fn write_jupyter_message<W>(writer: &mut W, message: &serde_json::Value) -> Result<(), String>
where
    W: smol::io::AsyncWrite + Unpin,
{
    writer
        .write_all(&encode_jupyter_frame(message))
        .await
        .map_err(|error| format!("could not write kernel frame: {error}"))?;
    writer
        .flush()
        .await
        .map_err(|error| format!("could not flush kernel frame: {error}"))
}

async fn collect_jupyter_until<R, F>(
    reader: &mut R,
    pending: &mut Vec<u8>,
    is_reply: F,
) -> Result<(Vec<serde_json::Value>, serde_json::Value), String>
where
    R: smol::io::AsyncRead + Unpin,
    F: Fn(&serde_json::Value) -> bool,
{
    let mut seen = Vec::new();
    loop {
        let (messages, rest) = decode_jupyter_partial(pending)?;
        *pending = rest;
        for message in messages {
            if is_reply(&message) {
                return Ok((seen, message));
            }
            seen.push(message);
        }
        let mut chunk = [0_u8; 8192];
        let read = reader
            .read(&mut chunk)
            .await
            .map_err(|error| format!("kernel stdout read failed: {error}"))?;
        if read == 0 {
            return Err("kernel closed stdout before replying".to_string());
        }
        pending.extend_from_slice(&chunk[..read]);
    }
}

fn drain_jupyter_stderr(mut stderr: smol::process::ChildStderr) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Err(error) = smol::block_on(stderr.read_to_end(&mut bytes)) {
            log::debug!("could not read kernel stderr: {error}");
        }
        String::from_utf8_lossy(&bytes).trim().to_string()
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "The kernel worker thread runs without a GPUI dispatcher"
)]
async fn reap_jupyter_child(child: &mut smol::process::Child) {
    let status = smol::future::or(async { Some(child.status().await) }, async {
        smol::Timer::after(Duration::from_millis(500)).await;
        None
    })
    .await;
    match status {
        Some(Ok(_)) => {}
        Some(Err(error)) => log::debug!("could not wait for kernel: {error}"),
        None => {
            if let Err(error) = child.kill() {
                log::debug!("could not kill kernel: {error}");
            }
            if let Err(error) = child.status().await {
                log::debug!("could not wait for killed kernel: {error}");
            }
        }
    }
}

/// Parse the one-JSON-object reply of the `mathed_kernel` module transport.
fn parse_mathed_reply(stdout: &str) -> Result<Vec<KernelOutput>, String> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|error| format!("kernel reply is not JSON: {error}"))?;
    parse_mathed_outputs(&value)
}

fn parse_mathed_outputs(value: &serde_json::Value) -> Result<Vec<KernelOutput>, String> {
    let outputs = value
        .get("outputs")
        .ok_or_else(|| "kernel reply has no `outputs` array".to_string())?;
    let outputs = outputs
        .as_array()
        .ok_or_else(|| "kernel reply `outputs` is not an array".to_string())?;
    outputs.iter().map(parse_mathed_output).collect()
}

fn parse_mathed_output(value: &serde_json::Value) -> Result<KernelOutput, String> {
    let kind = value
        .get("output_type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "kernel output has no `output_type`".to_string())?;
    match kind {
        "stream" => {
            let text = value
                .get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "kernel stream output has no string `text`".to_string())?;
            Ok(KernelOutput::Stream {
                text: text.to_string(),
            })
        }
        "execute_result" | "display_data" => {
            let text = mathed_result_text(value)?;
            Ok(KernelOutput::Result { text })
        }
        "error" => {
            let ename = value
                .get("ename")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("KernelFailed");
            let evalue = value
                .get("evalue")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            Ok(KernelOutput::Error {
                message: if evalue.is_empty() {
                    ename.to_string()
                } else {
                    format!("{ename}: {evalue}")
                },
            })
        }
        other => Err(format!("unknown kernel output_type {other:?}")),
    }
}

fn mathed_result_text(value: &serde_json::Value) -> Result<String, String> {
    match value.get("data") {
        Some(serde_json::Value::String(text)) => Ok(text.clone()),
        Some(serde_json::Value::Object(data)) => {
            if let Some(text) = data.get("text/plain").and_then(serde_json::Value::as_str) {
                return Ok(text.to_string());
            }
            let mut fallback = None;
            for (mime, payload) in data {
                if mime == "text/plain" {
                    continue;
                }
                if let Some(text) = payload.as_str() {
                    fallback = Some(text.to_string());
                    break;
                }
            }
            fallback.ok_or_else(|| "kernel result output has no string payload".to_string())
        }
        Some(_) => Err("kernel result `data` has unexpected type".to_string()),
        None => Err("kernel result output has no `data`".to_string()),
    }
}

/// Encode one Jupyter stdio frame: a 20-byte header of five big-endian
/// u32 fields (payload length, then four zeros), followed by the JSON payload.
pub fn encode_jupyter_frame(message: &serde_json::Value) -> Vec<u8> {
    let payload = message.to_string().into_bytes();
    let mut frame = Vec::with_capacity(JUPYTER_HEADER_BYTES + payload.len());
    let length = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&[0u8; JUPYTER_HEADER_BYTES - 4]);
    frame.extend_from_slice(&payload);
    frame
}

/// Decode every Jupyter frame in `bytes`. A zero-length payload ends the
/// exchange cleanly. A truncated header or payload, or a non-JSON payload,
/// is an error and never a silent drop.
pub fn decode_jupyter_frames(bytes: &[u8]) -> Result<Vec<serde_json::Value>, String> {
    let mut messages = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        if rest.len() < JUPYTER_HEADER_BYTES {
            return Err(format!(
                "truncated frame header: {} bytes left, need {JUPYTER_HEADER_BYTES}",
                rest.len()
            ));
        }
        let length = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        rest = &rest[JUPYTER_HEADER_BYTES..];
        if length == 0 {
            break;
        }
        if rest.len() < length {
            return Err(format!(
                "truncated frame payload: {length} bytes announced, {} available",
                rest.len()
            ));
        }
        let payload = &rest[..length];
        rest = &rest[length..];
        let message = serde_json::from_slice::<serde_json::Value>(payload)
            .map_err(|error| format!("frame payload is not JSON: {error}"))?;
        messages.push(message);
    }
    Ok(messages)
}

/// Decode complete Jupyter frames and return the incomplete tail untouched.
pub fn decode_jupyter_partial(bytes: &[u8]) -> Result<(Vec<serde_json::Value>, Vec<u8>), String> {
    let mut messages = Vec::new();
    let mut rest = bytes;
    loop {
        if rest.len() < JUPYTER_HEADER_BYTES {
            break;
        }
        let length = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        if length == 0 {
            rest = &rest[JUPYTER_HEADER_BYTES..];
            break;
        }
        if rest.len() < JUPYTER_HEADER_BYTES + length {
            break;
        }
        let payload = &rest[JUPYTER_HEADER_BYTES..JUPYTER_HEADER_BYTES + length];
        let message = serde_json::from_slice::<serde_json::Value>(payload)
            .map_err(|error| format!("frame payload is not JSON: {error}"))?;
        messages.push(message);
        rest = &rest[JUPYTER_HEADER_BYTES + length..];
    }
    Ok((messages, rest.to_vec()))
}

/// Normalize Jupyter messages or bare output objects into derived kernel outputs.
/// Both `header.msg_type` envelopes and `content.output_type` objects are accepted.
pub fn jupyter_outputs_from_messages(messages: &[serde_json::Value]) -> Vec<KernelOutput> {
    let mut outputs = Vec::new();
    for message in messages {
        let content = message.get("content").unwrap_or(message);
        let kind = content
            .get("output_type")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                message
                    .get("header")
                    .and_then(|header| header.get("msg_type"))
                    .and_then(serde_json::Value::as_str)
            })
            .or_else(|| message.get("msg_type").and_then(serde_json::Value::as_str));
        match kind {
            Some("stream") => {
                let text = content
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if !text.is_empty() {
                    outputs.push(KernelOutput::Stream {
                        text: text.to_string(),
                    });
                }
            }
            Some("execute_result") | Some("display_data") => {
                if let Some(data) = content.get("data") {
                    match data {
                        serde_json::Value::Object(map) => {
                            let mut emitted = false;
                            if let Some(text) =
                                map.get("text/plain").and_then(serde_json::Value::as_str)
                            {
                                outputs.push(KernelOutput::Result {
                                    text: text.to_string(),
                                });
                                emitted = true;
                            }
                            for (mime, payload) in map {
                                if mime == "text/plain" {
                                    continue;
                                }
                                if let Some(text) = payload.as_str() {
                                    outputs.push(KernelOutput::Result {
                                        text: text.to_string(),
                                    });
                                    emitted = true;
                                }
                            }
                            if !emitted {
                                outputs.push(KernelOutput::Result {
                                    text: data.to_string(),
                                });
                            }
                        }
                        serde_json::Value::String(text) => {
                            outputs.push(KernelOutput::Result { text: text.clone() })
                        }
                        other => outputs.push(KernelOutput::Result {
                            text: other.to_string(),
                        }),
                    }
                }
            }
            Some("error") => outputs.push(jupyter_error_output(content)),
            _ => {}
        }
    }
    outputs
}

fn jupyter_error_output(content: &serde_json::Value) -> KernelOutput {
    let ename = content
        .get("ename")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("KernelFailed");
    let evalue = content
        .get("evalue")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    KernelOutput::Error {
        message: if evalue.is_empty() {
            ename.to_string()
        } else {
            format!("{ename}: {evalue}")
        },
    }
}

fn normalize_jupyter_execute(
    messages: &[serde_json::Value],
    reply: &serde_json::Value,
) -> Vec<KernelOutput> {
    let mut outputs = jupyter_outputs_from_messages(messages);
    let status = reply
        .get("content")
        .and_then(|content| content.get("status"))
        .and_then(serde_json::Value::as_str);
    if status == Some("error")
        && !outputs
            .iter()
            .any(|output| matches!(output, KernelOutput::Error { .. }))
    {
        let content = reply
            .get("content")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        outputs.push(jupyter_error_output(&content));
    }
    outputs
}

fn resolve_transport(env_value: Option<OsString>) -> KernelTransport {
    match env_value.as_deref().and_then(OsStr::to_str).map(str::trim) {
        Some("mathed_kernel" | "mathed-kernel" | "module") => KernelTransport::MathedModule,
        Some("jupyter" | "jupyter_stdio" | "jupyter-stdio" | "stdio") => {
            KernelTransport::JupyterStdio
        }
        _ => KernelTransport::LineDelimited,
    }
}

/// Render output events as plain text lines for a derived block. Each line
/// keeps its kind so an error is visible instead of looking like a result.
fn render_outputs(outputs: &[KernelOutput]) -> String {
    outputs
        .iter()
        .map(|output| match output {
            KernelOutput::Stream { text } => format!("stream: {text}"),
            KernelOutput::Result { text } => format!("result: {text}"),
            KernelOutput::Error { message } => format!("error: {message}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn resolve_binary(env_value: Option<OsString>) -> Option<PathBuf> {
    env_value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .map(|directory| directory.join(DEFAULT_KERNEL_BIN))
                .find(|candidate| is_executable(candidate))
        })
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    fn fake_program(program: &str) -> PathBuf {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(".cache/suzuri-debug/mathed-kernel-tests");
        let dir = base.join(format!(
            "{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create kernel test directory");
        let path = dir.join("kernel");
        std::fs::write(&path, program).expect("write fake kernel");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make fake kernel executable");
        path
    }

    fn fake_script(body: &str) -> PathBuf {
        fake_program(&format!("#!/bin/sh\n{body}\n"))
    }

    fn fake_kernel(body: &str) -> PathBuf {
        fake_script(&format!("cat >/dev/null\n{body}"))
    }

    fn shell_bytes(bytes: &[u8]) -> String {
        let mut escaped = String::new();
        for byte in bytes {
            escaped.push_str(&format!("\\{byte:03o}"));
        }
        escaped
    }

    fn fake_jupyter() -> PathBuf {
        let info = encode_jupyter_frame(&serde_json::json!({
            "header": { "msg_type": "kernel_info_reply" },
            "content": {}
        }));
        let mut execute = Vec::new();
        execute.extend_from_slice(&encode_jupyter_frame(&serde_json::json!({
            "header": { "msg_type": "stream" },
            "content": { "name": "stdout", "text": "hi" }
        })));
        execute.extend_from_slice(&encode_jupyter_frame(&serde_json::json!({
            "header": { "msg_type": "execute_result" },
            "content": { "data": { "text/plain": "42" } }
        })));
        execute.extend_from_slice(&encode_jupyter_frame(&serde_json::json!({
            "header": { "msg_type": "execute_reply" },
            "content": { "status": "ok" }
        })));
        let script = format!(
            "#!/bin/sh\n\
             while :; do\n\
             header=$(dd bs=1 count=20 2>/dev/null | od -An -t u1)\n\
             [ -n \"$header\" ] || break\n\
             set -- $header\n\
             [ $# -ge 4 ] || break\n\
             length=$(( $1 * 16777216 + $2 * 65536 + $3 * 256 + $4 ))\n\
             [ \"$length\" -gt 0 ] || break\n\
             payload=$(dd bs=1 count=\"$length\" 2>/dev/null)\n\
             case \"$payload\" in\n\
             *'\"kernel_info_request\"'*) printf '%b' '{}' ;;\n\
             *'\"execute_request\"'*) printf '%s' \"$payload\" > \"$(dirname \"$0\")/execute.json\"; printf '%b' '{}' ;;\n\
             *'\"shutdown_request\"'*) break ;;\n\
             esac\n\
             done\n",
            shell_bytes(&info),
            shell_bytes(&execute),
        );
        fake_program(&script)
    }

    fn cleanup(path: &Path) {
        let Some(dir) = path.parent() else {
            return;
        };
        if let Err(error) = std::fs::remove_dir_all(dir) {
            log::debug!("could not remove kernel test directory: {error}");
        }
    }

    fn wait_for(bridge: &mut KernelBridge) -> Vec<usize> {
        for _ in 0..200 {
            let changed = bridge.poll();
            if !changed.is_empty() || !bridge.in_flight() {
                return changed;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("kernel job never finished");
    }

    #[test]
    fn one_job_at_a_time_and_output_is_derived_not_persisted() {
        let path = fake_kernel("echo '{\"kind\":\"result\",\"text\":\"42\"}'");
        let mut bridge = KernelBridge::with_binary(Some(path.clone()));
        assert_eq!(bridge.submit(10, "1+1", Some("python")), Ok(1));
        assert!(bridge.submit(20, "2+2", None).is_err());
        let changed = wait_for(&mut bridge);
        assert_eq!(changed, vec![10]);
        let output = bridge.outputs().get(&10).expect("derived output");
        assert_eq!(output, "result: 42");
        bridge.invalidate_from(10);
        assert!(!bridge.outputs().contains_key(&10));
        cleanup(&path);
    }

    #[test]
    fn a_failed_run_keeps_the_last_good_output() {
        let good = fake_kernel("echo '{\"kind\":\"result\",\"text\":\"ok\"}'");
        let mut bridge = KernelBridge::with_binary(Some(good.clone()));
        bridge.submit(5, "code", None).expect("first submit");
        wait_for(&mut bridge);
        assert!(bridge.outputs().contains_key(&5));

        let bad = fake_kernel("echo boom >&2; exit 3");
        bridge.set_binary(Some(bad.clone()));
        bridge.submit(5, "code", None).expect("second submit");
        wait_for(&mut bridge);
        assert_eq!(bridge.last_error(), Some("boom"));
        assert!(bridge.outputs().contains_key(&5));
        cleanup(&good);
        cleanup(&bad);
    }

    #[test]
    fn a_late_reply_from_a_replaced_document_is_dropped() {
        let path = fake_kernel("sleep 0.05; echo '{\"kind\":\"result\",\"text\":\"late\"}'");
        let mut bridge = KernelBridge::with_binary(Some(path.clone()));
        let generation = bridge.submit(7, "code", None).expect("submit");
        assert_eq!(generation, 1);
        bridge.invalidate_from(7);
        assert!(bridge.active.is_none());
        std::thread::sleep(Duration::from_millis(150));
        let changed = bridge.poll();
        assert!(changed.is_empty(), "stale reply changed {changed:?}");
        assert!(!bridge.outputs().contains_key(&7));
        cleanup(&path);
    }

    #[test]
    fn no_binary_is_a_silent_rejection() {
        let mut bridge = KernelBridge::with_binary(None);
        assert!(!bridge.is_available());
        let error = bridge.submit(0, "code", None).expect_err("no binary");
        assert!(error.contains(KERNEL_BIN_VAR));
    }

    #[test]
    fn mathed_module_transport_sends_module_language_and_code() {
        let path = fake_script(
            "cat > \"$(dirname \"$0\")/request.json\"\n\
             echo '{\"outputs\":[{\"output_type\":\"stream\",\"name\":\"stdout\",\"text\":\"hi\"},{\"output_type\":\"execute_result\",\"mime\":\"text/plain\",\"data\":\"2\"},{\"output_type\":\"error\",\"ename\":\"Bad\",\"evalue\":\"boom\",\"traceback\":[]}]}'",
        );
        let mut bridge = KernelBridge::with_binary_and_transport(
            Some(path.clone()),
            KernelTransport::MathedModule,
        );
        assert_eq!(bridge.transport(), KernelTransport::MathedModule);
        bridge.submit(4, "1+1", None).expect("submit");
        let changed = wait_for(&mut bridge);
        assert_eq!(changed, vec![4], "kernel error: {:?}", bridge.last_error());
        assert_eq!(
            bridge.outputs().get(&4).map(String::as_str),
            Some("stream: hi\nresult: 2\nerror: Bad: boom")
        );
        let request_path = path.with_file_name("request.json");
        let request: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&request_path).expect("read module request"),
        )
        .expect("module request is JSON");
        assert_eq!(request["module"], "mathed_kernel");
        assert_eq!(request["language"], "mathed");
        assert_eq!(request["code"], "1+1");
        assert!(request.get("block_end").is_none());

        bridge.submit(8, "x=1", Some("python")).expect("submit");
        wait_for(&mut bridge);
        let request: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&request_path).expect("read module request"),
        )
        .expect("module request is JSON");
        assert_eq!(request["language"], "python");
        assert_eq!(request["code"], "x=1");
        cleanup(&path);
    }

    #[test]
    fn mathed_module_replies_fail_closed_when_malformed() {
        let path = fake_script("cat >/dev/null\necho 'not json'");
        let mut bridge = KernelBridge::with_binary_and_transport(
            Some(path.clone()),
            KernelTransport::MathedModule,
        );
        bridge.submit(3, "x", None).expect("submit");
        let changed = wait_for(&mut bridge);
        assert!(changed.is_empty());
        assert!(
            bridge
                .last_error()
                .is_some_and(|error| error.contains("not JSON")),
            "unexpected error: {:?}",
            bridge.last_error()
        );
        assert!(bridge.outputs().is_empty());
        cleanup(&path);
    }

    #[test]
    fn jupyter_stdio_frames_round_trip_and_normalize_outputs() {
        let messages = vec![
            serde_json::json!({
                "msg_type": "stream",
                "content": {
                    "output_type": "stream",
                    "name": "stdout",
                    "text": "hi"
                }
            }),
            serde_json::json!({
                "msg_type": "execute_result",
                "content": {
                    "output_type": "execute_result",
                    "data": { "text/plain": "42" }
                }
            }),
            serde_json::json!({
                "header": { "msg_type": "error" },
                "content": { "ename": "Bad", "evalue": "boom" }
            }),
        ];
        let mut wire = Vec::new();
        for message in &messages {
            wire.extend_from_slice(&encode_jupyter_frame(message));
        }
        let decoded = decode_jupyter_frames(&wire).expect("frames decode");
        assert_eq!(decoded, messages);
        assert_eq!(
            jupyter_outputs_from_messages(&decoded),
            vec![
                KernelOutput::Stream {
                    text: "hi".to_string()
                },
                KernelOutput::Result {
                    text: "42".to_string()
                },
                KernelOutput::Error {
                    message: "Bad: boom".to_string()
                },
            ]
        );

        let mut pending = Vec::new();
        let mut partial = Vec::new();
        for chunk in wire.chunks(7) {
            pending.extend_from_slice(chunk);
            let (got, rest) = decode_jupyter_partial(&pending).expect("partial decode");
            partial.extend(got);
            pending = rest;
        }
        assert!(pending.is_empty(), "no dangling tail after the full feed");
        assert_eq!(partial.len(), messages.len());

        assert!(decode_jupyter_frames(&wire[..10]).is_err());
        let mut oversized = encode_jupyter_frame(&messages[0]);
        oversized[0] = 0xFF;
        assert!(decode_jupyter_frames(&oversized).is_err());
        let mut garbage = encode_jupyter_frame(&messages[0]);
        garbage.truncate(JUPYTER_HEADER_BYTES);
        garbage.extend_from_slice(b"not json at all");
        assert!(decode_jupyter_frames(&garbage).is_err());
    }

    #[test]
    fn jupyter_stdio_driver_runs_framed_exchange() {
        let path = fake_jupyter();
        let mut bridge = KernelBridge::with_binary_and_transport(
            Some(path.clone()),
            KernelTransport::JupyterStdio,
        );
        assert_eq!(bridge.transport(), KernelTransport::JupyterStdio);
        bridge.submit(9, "1+1", Some("python")).expect("submit");
        let changed = wait_for(&mut bridge);
        assert_eq!(changed, vec![9]);
        assert_eq!(
            bridge.outputs().get(&9).map(String::as_str),
            Some("stream: hi\nresult: 42")
        );
        let execute_path = path.with_file_name("execute.json");
        let execute: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&execute_path).expect("read execute request"),
        )
        .expect("execute request is JSON");
        assert_eq!(execute["header"]["msg_type"], "execute_request");
        assert_eq!(execute["content"]["code"], "1+1");
        cleanup(&path);
    }

    #[test]
    fn jupyter_stdio_driver_reports_early_exit() {
        let path = fake_script("exit 3");
        let mut bridge = KernelBridge::with_binary_and_transport(
            Some(path.clone()),
            KernelTransport::JupyterStdio,
        );
        bridge.submit(9, "1+1", None).expect("submit");
        let changed = wait_for(&mut bridge);
        assert!(changed.is_empty());
        assert!(bridge.last_error().is_some());
        assert!(bridge.outputs().is_empty());
        cleanup(&path);
    }

    #[test]
    fn jupyter_execute_reply_error_is_kept_without_error_iopub() {
        let outputs = normalize_jupyter_execute(
            &[],
            &serde_json::json!({
                "header": { "msg_type": "execute_reply" },
                "content": {
                    "status": "error",
                    "ename": "Bad",
                    "evalue": "boom"
                }
            }),
        );
        assert_eq!(
            outputs,
            vec![KernelOutput::Error {
                message: "Bad: boom".to_string()
            }]
        );
    }

    #[test]
    fn jupyter_messages_without_output_type_normalize_by_msg_type() {
        let outputs = jupyter_outputs_from_messages(&[
            serde_json::json!({
                "header": { "msg_type": "stream" },
                "content": { "name": "stdout", "text": "hi" }
            }),
            serde_json::json!({
                "msg_type": "display_data",
                "content": { "data": { "image/png": "iVBORw0KGgo=" } }
            }),
        ]);
        assert_eq!(
            outputs,
            vec![
                KernelOutput::Stream {
                    text: "hi".to_string()
                },
                KernelOutput::Result {
                    text: "iVBORw0KGgo=".to_string()
                },
            ]
        );
    }

    #[test]
    fn renders_stream_result_and_error_lines() {
        let rendered = render_outputs(&[
            KernelOutput::Stream {
                text: "working".into(),
            },
            KernelOutput::Result { text: "2".into() },
            KernelOutput::Error {
                message: "bad".into(),
            },
        ]);
        assert_eq!(rendered, "stream: working\nresult: 2\nerror: bad");
    }
}
