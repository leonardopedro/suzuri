use crate::FormalStatement;
use smol::process::Command;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The proven strength recorded by `EX7c` `verdict_class`. A admitted ledger
/// can be weaker than an unbounded proof, so the two must not look alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictClass {
    Proved,
    Bounded,
    Relaxed,
    Unknown,
}

impl VerdictClass {
    pub fn as_str(self) -> &'static str {
        match self {
            VerdictClass::Proved => "proved",
            VerdictClass::Bounded => "bounded",
            VerdictClass::Relaxed => "relaxed",
            VerdictClass::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "proved" => Some(VerdictClass::Proved),
            "bounded" => Some(VerdictClass::Bounded),
            "relaxed" => Some(VerdictClass::Relaxed),
            "unknown" => Some(VerdictClass::Unknown),
            _ => None,
        }
    }
}

/// One parsed australVM `<module>.verdict.axioms` ledger (EX2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerdictLedger {
    pub module: String,
    pub outcome: String,
    pub verdict_class: VerdictClass,
    pub solver: String,
    pub prover: Option<String>,
    pub machine_profile: Option<ProfileProvenance>,
    pub host_profile: Option<ProfileProvenance>,
    pub edges: Vec<(String, String)>,
    pub axioms: Vec<(String, String)>,
}

/// One provenance-tagged hardware profile recorded by the hardware gate
/// (`machine_profile*` or `host_profile*` in the ledger). The digest pins the
/// profile bytes the admission decision used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileProvenance {
    pub name: String,
    pub sha256: String,
    pub provenance: String,
}

impl VerdictLedger {
    pub fn is_admitted(&self) -> bool {
        matches!(self.outcome.as_str(), "proved" | "admitted")
    }

    pub fn verdict(&self) -> FormalVerdict {
        FormalVerdict::Ledger {
            module: self.module.clone(),
            outcome: self.outcome.clone(),
            verdict_class: self.verdict_class,
            solver: self.solver.clone(),
            edges: self.edges.len(),
            axioms: self.axioms.len(),
        }
    }
}

/// Environment variable that pins the `logos` binary.
pub const LOGOS_BIN_VAR: &str = "SUZURI_LOGOS_BIN";
const DEFAULT_LOGOS_BIN: &str = "logos";
const UNF_HASH_HEX_DIGITS: usize = 64;

/// The answer from `logos unf <sentence> --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormalVerdict {
    Verified { readback: String, unf_hash: String },
    NotConfluent { readback: String },
    Ledger {
        module: String,
        outcome: String,
        verdict_class: VerdictClass,
        solver: String,
        edges: usize,
        axioms: usize,
    },
    Failed(String),
}

impl FormalVerdict {
    pub fn is_verified(&self) -> bool {
        match self {
            FormalVerdict::Verified { .. } => true,
            FormalVerdict::Ledger { outcome, .. } => {
                matches!(outcome.as_str(), "proved" | "admitted")
            }
            _ => false,
        }
    }

    pub fn mark(&self) -> &'static str {
        match self {
            FormalVerdict::Verified { .. } => "✓",
            FormalVerdict::NotConfluent { .. } => "!",
            FormalVerdict::Ledger {
                verdict_class: VerdictClass::Proved,
                ..
            } if self.is_verified() => "✓",
            FormalVerdict::Ledger { .. } if self.is_verified() => "≈",
            FormalVerdict::Ledger { .. } => "✗",
            FormalVerdict::Failed(_) => "✗",
        }
    }
}

const LEDGER_FIELDS: &[&str] = &[
    "schema",
    "module",
    "outcome",
    "verdict_class",
    "solver",
    "prover",
    "why3_cli",
    "why3_version",
    "prover_version",
    "trusted_edges_digest",
    "trusted_edges_count",
    "profile",
    "hardware_gate",
    "lane",
    "hardware_goals",
    "certificate_sha256",
    "machine_profile",
    "machine_profile_sha256",
    "machine_profile_provenance",
    "host_profile",
    "host_profile_sha256",
    "host_profile_provenance",
];

/// Parses a `<module>.verdict.axioms` ledger fail-closed. Unknown fields, a
/// wrong schema, a missing module/outcome/solver or malformed `edge`/`axiom`
/// rows are refused instead of shown as verified.
pub fn parse_verdict_ledger(text: &str) -> Result<VerdictLedger, String> {
    let mut schema: Option<String> = None;
    let mut module: Option<String> = None;
    let mut outcome: Option<String> = None;
    let mut verdict_class: Option<VerdictClass> = None;
    let mut solver: Option<String> = None;
    let mut prover: Option<String> = None;
    let mut machine_profile_name: Option<String> = None;
    let mut machine_profile_sha256: Option<String> = None;
    let mut machine_profile_provenance: Option<String> = None;
    let mut host_profile_name: Option<String> = None;
    let mut host_profile_sha256: Option<String> = None;
    let mut host_profile_provenance: Option<String> = None;
    let mut edges = Vec::new();
    let mut axioms = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let lineno = index + 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("ledger:{lineno}: line is not `key = value`"));
        };
        let key = key.trim();
        let value = value.trim();
        if key == "edge" {
            let Some((id, kind)) = value.split_once('|') else {
                return Err(format!("ledger:{lineno}: edge row has no `id | kind`"));
            };
            let id = id.trim();
            let kind = kind.trim();
            if id.is_empty() || kind.is_empty() {
                return Err(format!("ledger:{lineno}: edge row is incomplete"));
            }
            edges.push((id.to_string(), kind.to_string()));
        } else if key == "axiom" {
            let Some((name, origin)) = value.split_once('|') else {
                return Err(format!("ledger:{lineno}: axiom row has no `name | origin=`"));
            };
            let name = name.trim();
            let origin = origin.trim();
            let Some(origin) = origin.strip_prefix("origin=") else {
                return Err(format!("ledger:{lineno}: axiom row has no origin"));
            };
            if name.is_empty() || origin.trim().is_empty() {
                return Err(format!("ledger:{lineno}: axiom row is incomplete"));
            }
            axioms.push((name.to_string(), origin.trim().to_string()));
        } else if LEDGER_FIELDS.contains(&key) {
            match key {
                "schema" => schema = Some(value.to_string()),
                "module" => module = Some(value.to_string()),
                "outcome" => outcome = Some(value.to_string()),
                "verdict_class" => {
                    let class = VerdictClass::parse(value).ok_or_else(|| {
                        "ledger has no known verdict_class".to_string()
                    })?;
                    verdict_class = Some(class);
                }
                "solver" => solver = Some(value.to_string()),
                "prover" => prover = Some(value.to_string()),
                "machine_profile" => machine_profile_name = Some(value.to_string()),
                "machine_profile_sha256" => machine_profile_sha256 = Some(value.to_string()),
                "machine_profile_provenance" => {
                    machine_profile_provenance = Some(value.to_string())
                }
                "host_profile" => host_profile_name = Some(value.to_string()),
                "host_profile_sha256" => host_profile_sha256 = Some(value.to_string()),
                "host_profile_provenance" => host_profile_provenance = Some(value.to_string()),
                _ => {}
            }
        } else {
            return Err(format!("ledger:{lineno}: unknown field `{key}`"));
        }
    }
    if schema.as_deref() != Some("1") {
        return Err("ledger schema is not 1".to_string());
    }
    let module = module.filter(|value| !value.is_empty()).ok_or_else(|| {
        "ledger names no module".to_string()
    })?;
    let outcome = outcome
        .filter(|value| {
            matches!(
                value.as_str(),
                "proved" | "admitted" | "refused" | "unknown" | "no-engine"
            )
        })
        .ok_or_else(|| "ledger has no known outcome".to_string())?;
    let verdict_class = verdict_class.unwrap_or(if matches!(
        outcome.as_str(),
        "proved" | "admitted"
    ) {
        VerdictClass::Proved
    } else {
        VerdictClass::Unknown
    });
    let solver = solver
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "ledger names no solver".to_string())?;
    let machine_profile = complete_profile(
        "machine",
        machine_profile_name,
        machine_profile_sha256,
        machine_profile_provenance,
    )?;
    let host_profile = complete_profile(
        "host",
        host_profile_name,
        host_profile_sha256,
        host_profile_provenance,
    )?;
    Ok(VerdictLedger {
        module,
        outcome,
        verdict_class,
        solver,
        prover,
        machine_profile,
        host_profile,
        edges,
        axioms,
    })
}

fn complete_profile(
    label: &str,
    name: Option<String>,
    sha256: Option<String>,
    provenance: Option<String>,
) -> Result<Option<ProfileProvenance>, String> {
    if name.is_none() && sha256.is_none() && provenance.is_none() {
        return Ok(None);
    }
    let name = name
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("ledger {label} profile has no name"))?;
    let sha256 = sha256
        .filter(|value| {
            value.len() == UNF_HASH_HEX_DIGITS
                && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .ok_or_else(|| {
            format!(
                "ledger {label} profile sha256 must be {UNF_HASH_HEX_DIGITS} hexadecimal characters"
            )
        })?;
    let provenance = provenance
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("ledger {label} profile has no provenance"))?;
    Ok(Some(ProfileProvenance {
        name,
        sha256,
        provenance,
    }))
}

/// Resolves `proof:` metadata to a ledger beside the document. A bare module
/// name maps to `<module>.verdict.axioms`; a path ending in `.verdict.axioms`
/// (or containing a separator) is used as written, relative to `base_dir`.
pub fn resolve_verdict_ledger(base_dir: Option<&Path>, proof_id: &str) -> Option<PathBuf> {
    let proof_id = proof_id.trim();
    if proof_id.is_empty() {
        return None;
    }
    let candidate = if proof_id.ends_with(".verdict.axioms")
        || proof_id.contains('/')
        || proof_id.contains('\\')
    {
        let path = Path::new(proof_id);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            base_dir?.join(path)
        }
    } else {
        base_dir?.join(format!("{proof_id}.verdict.axioms"))
    };
    candidate.is_file().then_some(candidate)
}

/// Reads one ledger file. A missing file is a silent no-op; an unreadable or
/// malformed file fails closed as a visible `Failed` verdict.
pub fn verify_verdict_ledger(path: &Path) -> Option<FormalVerdict> {
    match std::fs::read_to_string(path) {
        Ok(text) => Some(match parse_verdict_ledger(&text) {
            Ok(ledger) => ledger.verdict(),
            Err(reason) => FormalVerdict::Failed(reason),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(FormalVerdict::Failed(format!(
            "could not read {}: {error}",
            path.display()
        ))),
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

    /// Loads one australVM verdict ledger through the same seam. A missing
    /// ledger is a no-op; malformed content fails closed.
    pub fn verify_ledger_path(&mut self, path: &Path) -> Option<FormalVerdict> {
        let key = format!("ledger:{}", path.display());
        if let Some(cached) = self.cache.get(&key) {
            return Some(cached.clone());
        }
        let verdict = verify_verdict_ledger(path)?;
        self.cache.insert(key, verdict.clone());
        Some(verdict)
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
    fn parses_a_verdict_ledger_and_fails_closed_on_drift() {
        let text = "# ledger\nschema = 1\nmodule = Demo\noutcome = proved\nsolver = why3\nprover = alt-ergo\nedge = ul5.pass_emission | pass_emission\naxiom = liquid.contract.f.requires | origin=proved\n";
        let ledger = parse_verdict_ledger(text).expect("valid ledger");
        assert_eq!(ledger.module, "Demo");
        assert!(ledger.is_admitted());
        assert_eq!(
            ledger.verdict(),
            FormalVerdict::Ledger {
                module: "Demo".to_string(),
                outcome: "proved".to_string(),
                verdict_class: VerdictClass::Proved,
                solver: "why3".to_string(),
                edges: 1,
                axioms: 1,
            }
        );
        assert_eq!(ledger.verdict_class, VerdictClass::Proved);
        assert!(matches!(
            parse_verdict_ledger("schema = 1\nmodule = Demo\noutcome = guessed\nsolver = why3\n"),
            Err(reason) if reason.contains("outcome")
        ));
        assert!(matches!(
            parse_verdict_ledger("schema = 1\nmodule = Demo\noutcome = proved\nsolver = why3\nunknown = x\n"),
            Err(reason) if reason.contains("unknown field")
        ));
    }

    #[test]
    fn verdict_class_distinguishes_bounded_and_relaxed_ledgers() {
        let base = "schema = 1\nmodule = Demo\noutcome = admitted\nsolver = hardware-gate\n";
        let bounded = parse_verdict_ledger(&format!("{base}verdict_class = bounded\n"))
            .expect("bounded ledger");
        assert!(bounded.is_admitted());
        assert_eq!(bounded.verdict_class, VerdictClass::Bounded);
        assert_eq!(bounded.verdict().mark(), "≈");
        let relaxed = parse_verdict_ledger(&format!("{base}verdict_class = relaxed\n"))
            .expect("relaxed ledger");
        assert_eq!(relaxed.verdict_class, VerdictClass::Relaxed);
        assert_eq!(relaxed.verdict().mark(), "≈");
        let proved = parse_verdict_ledger(&format!("{base}verdict_class = proved\n"))
            .expect("proved ledger");
        assert_eq!(proved.verdict_class, VerdictClass::Proved);
        assert_eq!(proved.verdict().mark(), "✓");
        assert!(matches!(
            parse_verdict_ledger(&format!("{base}verdict_class = guessed\n")),
            Err(reason) if reason.contains("verdict_class")
        ));
        let old = parse_verdict_ledger(base).expect("ledger without the class field");
        assert_eq!(old.verdict_class, VerdictClass::Proved);
        let refused = parse_verdict_ledger(
            "schema = 1\nmodule = Demo\noutcome = refused\nsolver = why3\n",
        )
        .expect("refused ledger");
        assert_eq!(refused.verdict_class, VerdictClass::Unknown);
        assert_eq!(refused.verdict().mark(), "✗");
    }

    #[test]
    fn ledger_hardware_profiles_keep_their_name_digest_and_provenance() {
        let digest = hash();
        let text = format!(
            "schema = 1\nmodule = Demo\noutcome = admitted\nsolver = hardware-gate\n\
             hardware_gate = bounds\n\
             machine_profile = android_tier0_low_ram\n\
             machine_profile_sha256 = {digest}\n\
             machine_profile_provenance = per-space\n\
             host_profile = x86_64_host\n\
             host_profile_sha256 = {}\n\
             host_profile_provenance = {{\"kind\":\"spec\"}}\n",
            digest.to_ascii_uppercase()
        );
        let ledger = parse_verdict_ledger(&text).expect("valid ledger with profiles");
        assert!(ledger.is_admitted());
        assert_eq!(
            ledger.machine_profile,
            Some(ProfileProvenance {
                name: "android_tier0_low_ram".to_string(),
                sha256: digest.clone(),
                provenance: "per-space".to_string(),
            })
        );
        assert_eq!(
            ledger.host_profile,
            Some(ProfileProvenance {
                name: "x86_64_host".to_string(),
                sha256: digest.to_ascii_uppercase(),
                provenance: "{\"kind\":\"spec\"}".to_string(),
            })
        );

        let missing_name = text.replace("machine_profile = android_tier0_low_ram\n", "");
        assert!(
            matches!(parse_verdict_ledger(&missing_name), Err(reason) if reason.contains("no name"))
        );
        let missing_digest = text.replace(&format!("machine_profile_sha256 = {digest}\n"), "");
        assert!(
            matches!(parse_verdict_ledger(&missing_digest), Err(reason) if reason.contains("sha256"))
        );
        let bad_digest = text.replace(&digest, &"z".repeat(64));
        assert!(
            matches!(parse_verdict_ledger(&bad_digest), Err(reason) if reason.contains("sha256"))
        );
        let missing_provenance =
            text.replace("host_profile_provenance = {\"kind\":\"spec\"}\n", "");
        assert!(matches!(
            parse_verdict_ledger(&missing_provenance),
            Err(reason) if reason.contains("no provenance")
        ));
    }

    #[test]
    fn a_gate_emitted_ledger_parses_with_profile_provenance() {
        let text = "# australVM hardware-gate verdict ledger (extended.md EX2b)\n\
             schema = 1\n\
             module = Example.Cell\n\
             outcome = admitted\n\
             solver = hardware-gate\n\
             hardware_gate = bounds\n\
             lane = emit\n\
             hardware_goals = 14\n\
             certificate_sha256 = 9ee8427842c704c2a4eea6ef1e1a45526abaf1af4900ce671791a2e16a78148d\n\
             machine_profile = android_tier0_low_ram\n\
             machine_profile_sha256 = b8da51ea9c2fcc2a3574fff9cce19c8432e91245685ccb4feba850603f0a111a\n\
             machine_profile_provenance = per-space (the profile sha256 pins the declared provenance)\n\
             host_profile = x86_64_host\n\
             host_profile_sha256 = 216a1220f8995a99b8c2fc1d270081e7b0da6caf3b2153462549e06cef18659a\n\
             host_profile_provenance = {\"kind\":\"measured\",\"source\":\"unfer compiler pass arena on the x86_64 CI runner (2 GiB arena, 8 MiB stack)\"}\n\
             trusted_edges_digest = 3859f4d559f5ee2da0000ce75e3b63fd7471235a0b54adce6efd4b01c1ce0cf8\n\
             trusted_edges_count = 3\n\
             edge = ul5.pass_emission | pass_emission\n\
             edge = ul6.cpu_clif_isa | lowering\n\
             edge = ul6.gpu_mlir_target | lowering\n";
        let ledger = parse_verdict_ledger(text).expect("gate-emitted ledger");
        assert!(ledger.is_admitted());
        assert_eq!(ledger.module, "Example.Cell");
        assert_eq!(
            ledger.machine_profile,
            Some(ProfileProvenance {
                name: "android_tier0_low_ram".to_string(),
                sha256: "b8da51ea9c2fcc2a3574fff9cce19c8432e91245685ccb4feba850603f0a111a"
                    .to_string(),
                provenance: "per-space (the profile sha256 pins the declared provenance)"
                    .to_string(),
            })
        );
        assert_eq!(
            ledger.host_profile.as_ref().map(|p| p.name.as_str()),
            Some("x86_64_host")
        );
        assert_eq!(ledger.edges.len(), 3);
    }

    #[test]
    fn gate_emitted_ledgers_from_the_four_sku_profiles_pin_their_digests() {
        fn sha256_hex(bytes: &[u8]) -> String {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(bytes);
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        }

        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles/sku");
        let certificates = [
            (
                "android_tier0_low_ram",
                "89da3c4c0e1e124211f3b5789e745e7a782c4035ae8aff0905c31cfdc6477435",
            ),
            (
                "android_tier1_gpu",
                "519b5a647705311716655141488454f46c04957ec9b50b41ced51d4484cd20f1",
            ),
            (
                "android_tier2_wayland",
                "a696484702995ca72838708539d69e0df80e114ffba9a3b95f44326c78b33c55",
            ),
            (
                "desktop_tier3_full",
                "935b67bfaa2c7f873a93d37edbf18142f73ea8d92a1e7faf9c996aad701b13a3",
            ),
        ];
        for (name, certificate) in certificates {
            let profile_path = directory.join(format!("{name}.json"));
            let profile_bytes = std::fs::read(&profile_path)
                .unwrap_or_else(|error| panic!("read {}: {error}", profile_path.display()));
            let digest = sha256_hex(&profile_bytes);
            let ledger_text = format!(
                "# australVM hardware-gate verdict ledger (extended.md EX2b)\n\
                 schema = 1\n\
                 module = Cell\n\
                 outcome = admitted\n\
                 verdict_class = proved\n\
                 solver = hardware-gate\n\
                 hardware_gate = bounds\n\
                 lane = emit\n\
                 hardware_goals = 27\n\
                 certificate_sha256 = {certificate}\n\
                 machine_profile = {name}\n\
                 machine_profile_sha256 = {digest}\n\
                 machine_profile_provenance = per-space (the profile sha256 pins the declared provenance)\n\
                 host_profile = x86_64_host\n\
                 host_profile_sha256 = 216a1220f8995a99b8c2fc1d270081e7b0da6caf3b2153462549e06cef18659a\n\
                 host_profile_provenance = {{\"kind\":\"measured\",\"source\":\"unfer compiler pass arena on the x86_64 CI runner (2 GiB arena, 8 MiB stack)\"}}\n\
                 trusted_edges_digest = absent\n\
                 trusted_edges_count = 0\n"
            );
            let ledger = parse_verdict_ledger(&ledger_text)
                .unwrap_or_else(|error| panic!("{name} ledger: {error}"));
            assert!(ledger.is_admitted());
            assert_eq!(ledger.verdict_class, VerdictClass::Proved);
            assert_eq!(ledger.module, "Cell");
            assert_eq!(
                ledger.machine_profile,
                Some(ProfileProvenance {
                    name: name.to_string(),
                    sha256: digest,
                    provenance: "per-space (the profile sha256 pins the declared provenance)"
                        .to_string(),
                })
            );
            assert_eq!(
                ledger.host_profile.as_ref().map(|p| p.name.as_str()),
                Some("x86_64_host")
            );

            let dir = std::env::temp_dir().join(format!(
                "suzuri-sku-ledger-{}-{name}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let ledger_path = dir.join("Cell.verdict.axioms");
            std::fs::write(&ledger_path, &ledger_text).expect("ledger");
            let mut verifier = FormalVerifier::with_binary(None);
            let verdict = verifier
                .verify_ledger_path(&ledger_path)
                .expect("verdict");
            assert!(verdict.is_verified());
            assert_eq!(verifier.calls(), 0);
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn a_ledger_path_resolves_from_a_module_name_beside_the_note() {
        let dir = std::env::temp_dir().join(format!(
            "suzuri-ledger-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("Demo.verdict.axioms");
        std::fs::write(
            &path,
            "schema = 1\nmodule = Demo\noutcome = admitted\nsolver = hardware-gate\n",
        )
        .expect("ledger");
        assert_eq!(resolve_verdict_ledger(Some(&dir), "Demo"), Some(path));
        assert_eq!(resolve_verdict_ledger(Some(&dir), "Missing"), None);
        let mut verifier = FormalVerifier::with_binary(None);
        let verdict = verifier
            .verify_ledger_path(&dir.join("Demo.verdict.axioms"))
            .expect("verdict");
        assert!(verdict.is_verified());
        assert_eq!(verifier.calls(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn composer_sku_profiles_match_the_hardware_gate_schema() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles/sku");
        let mut capacities = Vec::new();
        for name in [
            "android_tier0_low_ram",
            "android_tier1_gpu",
            "android_tier2_wayland",
            "desktop_tier3_full",
        ] {
            let path = directory.join(format!("{name}.json"));
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            let profile: serde_json::Value =
                serde_json::from_str(&text).expect("a JSON SKU profile");
            let object = profile.as_object().expect("a JSON object");
            assert_eq!(object.len(), 4, "{name} uses only the machine profile keys");
            assert_eq!(object.get("name").and_then(|value| value.as_str()), Some(name));
            let spaces = object
                .get("spaces")
                .and_then(|value| value.as_array())
                .expect("profile spaces");
            let dram = spaces
                .iter()
                .find(|space| {
                    space.get("space").and_then(|value| value.as_str()) == Some("cpu_dram")
                })
                .expect("a cpu_dram space");
            let capacity = dram
                .get("capacity")
                .and_then(|value| value.as_u64())
                .expect("a numeric cpu_dram capacity");
            assert!(capacity > 0);
            capacities.push(capacity);
            for space in spaces {
                let provenance = space.get("provenance").expect("space provenance");
                assert_eq!(
                    provenance.get("kind").and_then(|value| value.as_str()),
                    Some("spec"),
                    "{name} must not present a provisional figure as measured"
                );
                let source = provenance
                    .get("source")
                    .and_then(|value| value.as_str())
                    .expect("provenance source");
                assert!(!source.trim().is_empty());
            }
        }
        assert!(capacities.windows(2).all(|pair| pair[0] < pair[1]));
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
