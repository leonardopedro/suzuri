//! Local replacement for the `openssl-probe` crate, patched in at the
//! workspace root.
//!
//! Upstream hardcodes `/data/data/com.termux/files/usr/etc/tls/cert.pem` for
//! Android, so every build that links a rustls client names Termux's app id
//! even when it installs as `app.suzuri`. The package store refuses a payload
//! that names another app's prefix (gate G1), and Suzuri sets `SSL_CERT_FILE`
//! from the bundled bootstrap prefix before the first TLS connection, so the
//! environment lookup below already finds the right file and Android needs no
//! built-in candidate path.
//!
//! The other platforms keep upstream's candidate lists unchanged.

use std::env;
use std::path::PathBuf;

/// The OpenSSL environment variable naming the certificate file to use.
pub const ENV_CERT_FILE: &str = "SSL_CERT_FILE";
/// The OpenSSL environment variable naming the certificate directories to use.
pub const ENV_CERT_DIR: &str = "SSL_CERT_DIR";

/// Where a TLS stack should look for trust anchors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbeResult {
    pub cert_file: Option<PathBuf>,
    pub cert_dir: Vec<PathBuf>,
}

/// The certificate file and directories this process should read.
///
/// An existing `SSL_CERT_FILE`/`SSL_CERT_DIR` wins over the platform defaults,
/// matching upstream.
pub fn probe() -> ProbeResult {
    let cert_file = existing_env_path(ENV_CERT_FILE).or_else(|| {
        CERTIFICATE_FILE_NAMES
            .iter()
            .map(PathBuf::from)
            .find(|path| path.exists())
    });

    let cert_dir = match env::var_os(ENV_CERT_DIR) {
        Some(dirs) => env::split_paths(&dirs)
            .filter(|dir| dir.exists())
            .collect::<Vec<_>>(),
        None => CERTIFICATE_DIRS
            .iter()
            .map(PathBuf::from)
            .filter(|dir| dir.exists())
            .collect(),
    };

    ProbeResult { cert_file, cert_dir }
}

fn existing_env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.exists())
}

#[cfg(target_os = "linux")]
const CERTIFICATE_FILE_NAMES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/pki/tls/cacert.pem",
    "/etc/ssl/cert.pem",
    "/opt/etc/ssl/certs/ca-certificates.crt",
    "/etc/ssl/certs/cacert.pem",
];

#[cfg(target_os = "linux")]
const CERTIFICATE_DIRS: &[&str] = &[
    "/etc/ssl/certs",
    "/etc/pki/tls/certs",
    "/etc/security/certificates",
];

#[cfg(target_os = "freebsd")]
const CERTIFICATE_FILE_NAMES: &[&str] = &["/usr/local/etc/ssl/cert.pem"];

#[cfg(target_os = "freebsd")]
const CERTIFICATE_DIRS: &[&str] = &["/etc/ssl/certs", "/usr/local/share/certs"];

#[cfg(target_os = "dragonfly")]
const CERTIFICATE_FILE_NAMES: &[&str] = &["/usr/local/share/certs/ca-root-nss.crt"];

#[cfg(any(target_os = "illumos", target_os = "solaris"))]
const CERTIFICATE_DIRS: &[&str] = &["/etc/certs/CA"];

#[cfg(target_os = "solaris")]
const CERTIFICATE_FILE_NAMES: &[&str] = &["/etc/certs/ca-certificates.crt"];

#[cfg(target_os = "illumos")]
const CERTIFICATE_FILE_NAMES: &[&str] = &[
    "/etc/ssl/cacert.pem",
    "/etc/certs/ca-certificates.crt",
];

#[cfg(target_os = "netbsd")]
const CERTIFICATE_FILE_NAMES: &[&str] = &["/etc/openssl/certs/ca-certificates.crt"];

#[cfg(target_os = "netbsd")]
const CERTIFICATE_DIRS: &[&str] = &["/etc/openssl/certs"];

#[cfg(target_os = "openbsd")]
const CERTIFICATE_FILE_NAMES: &[&str] = &["/etc/ssl/cert.pem"];

#[cfg(target_os = "aix")]
const CERTIFICATE_DIRS: &[&str] = &["/var/ssl/certs"];

#[cfg(target_os = "haiku")]
const CERTIFICATE_FILE_NAMES: &[&str] =
    &["/boot/system/data/ssl/CARootCertificates.pem"];

/// Android has no system bundle a native client can read; the bootstrap's
/// `SSL_CERT_FILE` is the source of truth (see the module comment).
#[cfg(target_os = "android")]
const CERTIFICATE_FILE_NAMES: &[&str] = &[];

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "solaris",
    target_os = "illumos",
    target_os = "android",
    target_os = "haiku",
)))]
const CERTIFICATE_FILE_NAMES: &[&str] = &["/etc/ssl/certs/ca-certificates.crt"];

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "illumos",
    target_os = "solaris",
    target_os = "netbsd",
    target_os = "aix",
)))]
const CERTIFICATE_DIRS: &[&str] = &["/etc/ssl/certs"];
