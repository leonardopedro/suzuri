package org.rustls.platformverifier;

// The Rust side of rustls-platform-verifier reads `code` and `message` by name
// through JNI, so these field names and types are part of its ABI.
public final class VerificationResult {
    public final int code;
    public final String message;

    VerificationResult(StatusCode status) {
        this(status, null);
    }

    VerificationResult(StatusCode status, String message) {
        this.code = status.value;
        this.message = message;
    }
}
