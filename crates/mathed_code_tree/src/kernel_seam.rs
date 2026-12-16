use smol::io::AsyncWriteExt as _;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, Sender};

/// Environment variable that pins the optional CAS kernel binary.
pub const KERNEL_BIN_VAR: &str = "SUZURI_KERNEL_BIN";
const DEFAULT_KERNEL_BIN: &str = "suzuri-kernel";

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
        Self::with_binary(resolve_binary(std::env::var_os(KERNEL_BIN_VAR)))
    }

    pub fn with_binary(binary: Option<PathBuf>) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            binary,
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
        let request = serde_json::json!({
            "block_end": block_end,
            "lang": lang,
            "code": code,
        })
        .to_string();
        self.runs += 1;
        std::thread::spawn(move || {
            let outcome = smol::block_on(run_kernel(&binary, &request));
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

async fn run_kernel(binary: &Path, request: &str) -> RunOutcome {
    let mut child = match smol::process::Command::new(binary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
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
    let outputs = stdout
        .lines()
        .filter_map(KernelOutput::parse)
        .collect::<Vec<_>>();
    RunOutcome {
        outputs,
        failure: None,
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

    fn fake_kernel(body: &str) -> PathBuf {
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
        std::fs::write(&path, format!("#!/bin/sh\ncat >/dev/null\n{body}\n"))
            .expect("write fake kernel");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make fake kernel executable");
        path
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
