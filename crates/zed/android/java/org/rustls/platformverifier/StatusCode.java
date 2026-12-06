package org.rustls.platformverifier;

// Keep the values in step with `VerifierStatus` in rustls-platform-verifier.
enum StatusCode {
    Ok(0),
    Unavailable(1),
    Expired(2),
    UnknownCert(3),
    Revoked(4),
    InvalidEncoding(5),
    InvalidExtension(6);

    final int value;

    StatusCode(int value) {
        this.value = value;
    }
}
