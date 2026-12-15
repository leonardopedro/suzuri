use crate::FormalStatement;
use smol::process::Command;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Environment variable that pins the `logos` binary.
pub const LOGOS_BIN_VAR: &str = "SUZURI_LOGOS_BIN";
const DEFAULT_LOGOS_BIN: &str = "logos";
const UNF_HASH_HEX_DIGITS: usize = 64;

/// The answer from `logos unf <sentence> --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormalVerdict {
    Verified { readback: String, unf_hash: String },
    NotConfluent { readback: String },
    Failed(String),
}

impl FormalVerdict {
    pub fn is_verified(&self) -> bool {
        matches!(self, FormalVerdict::Verified { .. })
    }

    pub fn mark(&self) -> &'static str {
        match self {
            FormalVerdict::Verified { .. } => "✓",
            FormalVerdict::NotConfluent { .. } => "!",
            FormalVerdict::Failed(_) => "✗",
        }
    }
}

/// Runs the optional `logos` kernel and caches one verdict per CNL sentence.
///
/// A missing binary makes every call a silent no-op: documents without
/// `logos` still open, and a document with no `\formal` statements never
/// starts a subprocess.
pub struct FormalVerifier {
    binary: Option<PathBuf>,
    cache: HashMap<String, FormalVerdict>,
    calls: usize,
}

impl Default for FormalVerifier {
    fn default() -> Self {
        Self::new()
    }
}

impl FormalVerifier {
    pub fn new() -> Self {
        Self::with_binary(resolve_binary(std::env::var_os(LOGOS_BIN_VAR)))
    }

    pub fn with_binary(binary: Option<PathBuf>) -> Self {
        Self {
            binary,
            cache: HashMap::new(),
            calls: 0,
        }
    }

    pub fn is_available(&self) -> bool {
        self.binary.is_some()
    }

    pub fn binary(&self) -> Option<&Path> {
        self.binary.as_deref()
    }

    pub fn calls(&self) -> usize {
        self.calls
    }

    /// Changes the kernel binary and drops verdicts from the previous binary.
    pub fn set_binary(&mut self, binary: Option<PathBuf>) {
        if self.binary == binary {
            return;
        }
        self.binary = binary;
        self.cache.clear();
    }

    /// Asks the kernel about one sentence. `None` means no kernel binary is
    /// configured, so the caller leaves the declaration untouched.
    pub fn verify(&mut self, sentence: &str) -> Option<FormalVerdict> {
        if let Some(cached) = self.cache.get(sentence) {
            return Some(cached.clone());
        }
        let binary = self.binary.clone()?;
        self.calls += 1;
        let verdict = ask(&binary, sentence);
        self.cache.insert(sentence.to_string(), verdict.clone());
        Some(verdict)
    }

    /// Verdicts for the document's `\formal` statements, in document order.
    /// Entries are `None` when no kernel binary is configured.
    pub fn verdicts(&mut self, formals: &[FormalStatement]) -> Vec<Option<FormalVerdict>> {
        let mut verdicts = Vec::with_capacity(formals.len());
        for formal in formals {
            verdicts.push(self.verify(&formal.spec.cnl));
        }
        verdicts
    }
}

fn ask(binary: &Path, sentence: &str) -> FormalVerdict {
    let output = match smol::block_on(
        Command::new(binary)
            .arg("unf")
            .arg(sentence)
            .arg("--json")
            .output(),
    ) {
        Ok(output) => output,
        Err(error) => {
            return FormalVerdict::Failed(format!("could not run {}: {error}", binary.display()));
        }
    };
    parse_reply(
        output.status.success(),
        output.status.code(),
        &output.status.to_string(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

fn parse_reply(
    success: bool,
    exit_code: Option<i32>,
    status_text: &str,
    stdout: &str,
    stderr: &str,
) -> FormalVerdict {
    let stderr = stderr.trim();
    if !success {
        if exit_code == Some(2) {
            return FormalVerdict::NotConfluent {
                readback: "compiled without a unique normal form".to_string(),
            };
        }
        let reason = if stderr.is_empty() {
            format!("kernel exited {status_text}")
        } else {
            stderr.to_string()
        };
        return FormalVerdict::Failed(reason);
    }

    match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        Ok(value) => {
            let readback = value
                .get("result")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let unf_hash = value
                .get("unf_hash")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if unf_hash.len() != UNF_HASH_HEX_DIGITS
                || !unf_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return FormalVerdict::Failed(format!(
                    "kernel returned a {}-character unf_hash, expected {UNF_HASH_HEX_DIGITS} hexadecimal characters",
                    unf_hash.len()
                ));
            }
            let verified = value
                .get("verified")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if verified {
                FormalVerdict::Verified {
                    readback,
                    unf_hash: unf_hash.to_ascii_lowercase(),
                }
            } else {
                FormalVerdict::NotConfluent { readback }
            }
        }
        Err(error) => FormalVerdict::Failed(format!("kernel reply is not JSON: {error}")),
    }
}

fn resolve_binary(env_value: Option<OsString>) -> Option<PathBuf> {
    resolve_binary_from(env_value, std::env::var_os("PATH"))
}

fn resolve_binary_from(env_value: Option<OsString>, path: Option<OsString>) -> Option<PathBuf> {
    env_value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| path.and_then(|path| which_in(&path)))
}

fn which_in(path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|directory| directory.join(DEFAULT_LOGOS_BIN))
        .find(|candidate| is_executable(candidate))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hash() -> String {
        "600fbe115bf9d2788c7aaffbd64ff762762c48bb017d53338496b945ffa0d4e3".to_string()
    }

    #[test]
    fn parses_verified_and_nonconfluent_replies() {
        let reply = format!(
            r#"{{"result":"See(mary, bob)","unf_hash":"{}","verified":true}}"#,
            hash().to_ascii_uppercase()
        );
        assert_eq!(
            parse_reply(true, Some(0), "exit status: 0", &reply, ""),
            FormalVerdict::Verified {
                readback: "See(mary, bob)".to_string(),
                unf_hash: hash(),
            }
        );

        let reply = format!(
            r#"{{"result":"See(mary, bob)","unf_hash":"{}","verified":false}}"#,
            hash()
        );
        assert_eq!(
            parse_reply(true, Some(0), "exit status: 0", &reply, ""),
            FormalVerdict::NotConfluent {
                readback: "See(mary, bob)".to_string(),
            }
        );
    }

    #[test]
    fn exit_two_is_nonconfluence_and_a_rejection_keeps_its_reason() {
        assert!(matches!(
            parse_reply(
                false,
                Some(2),
                "exit status: 2",
                "",
                "no unique normal form"
            ),
            FormalVerdict::NotConfluent { .. }
        ));
        assert_eq!(
            parse_reply(
                false,
                Some(1),
                "exit status: 1",
                "",
                "error: words not in the lexicon: Euler\n"
            ),
            FormalVerdict::Failed("error: words not in the lexicon: Euler".to_string())
        );
        assert_eq!(
            parse_reply(false, Some(1), "exit status: 1", "", " \n"),
            FormalVerdict::Failed("kernel exited exit status: 1".to_string())
        );
    }

    #[test]
    fn malformed_replies_and_bad_hashes_fail_closed() {
        assert!(matches!(
            parse_reply(true, Some(0), "exit status: 0", "not json", ""),
            FormalVerdict::Failed(reason) if reason.contains("not JSON")
        ));
        let short_hash = r#"{"result":"X","unf_hash":"abc","verified":true}"#;
        assert!(matches!(
            parse_reply(true, Some(0), "exit status: 0", short_hash, ""),
            FormalVerdict::Failed(reason) if reason.contains("3-character unf_hash")
        ));
        let non_hex = format!(
            r#"{{"result":"X","unf_hash":"{}","verified":true}}"#,
            "z".repeat(64)
        );
        assert!(matches!(
            parse_reply(true, Some(0), "exit status: 0", &non_hex, ""),
            FormalVerdict::Failed(reason) if reason.contains("hexadecimal")
        ));
        assert!(!parse_reply(true, Some(0), "exit status: 0", short_hash, "").is_verified());
    }

    #[test]
    fn verdict_marks_distinguish_the_three_outcomes() {
        assert_eq!(
            FormalVerdict::Verified {
                readback: "X".to_string(),
                unf_hash: hash(),
            }
            .mark(),
            "✓"
        );
        assert_eq!(
            FormalVerdict::NotConfluent {
                readback: "X".to_string(),
            }
            .mark(),
            "!"
        );
        assert_eq!(FormalVerdict::Failed("bad".to_string()).mark(), "✗");
    }

    #[test]
    fn missing_binary_is_a_silent_noop() {
        let mut verifier = FormalVerifier::with_binary(None);
        assert!(!verifier.is_available());
        assert_eq!(verifier.verify("Mary sees Bob"), None);
        assert_eq!(verifier.calls(), 0);
        assert!(verifier.verdicts(&[]).is_empty());
    }

    #[test]
    fn binary_resolution_prefers_the_environment_and_ignores_empty_values() {
        assert_eq!(
            resolve_binary_from(Some(OsString::from("/pinned/logos")), None),
            Some(PathBuf::from("/pinned/logos"))
        );
        assert_eq!(resolve_binary_from(Some(OsString::new()), None), None);
        assert_eq!(resolve_binary_from(None, None), None);
    }
}
