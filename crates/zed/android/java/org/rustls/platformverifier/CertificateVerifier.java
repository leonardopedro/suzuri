package org.rustls.platformverifier;

// This is a Java port of the Kotlin component shipped in the
// rustls-platform-verifier AAR, reduced to the release path: the test-only mock
// trust store and its BuildConfig switches are left out because the editor
// never runs those tests on device. It is compiled into the APK's classes.dex
// by script/package-apk.
//
// rustls-platform-verifier is dual licensed MIT OR Apache-2.0; see
// https://github.com/rustls/rustls-platform-verifier.
//
// The Rust side loads this class by name and calls `verifyCertificateChain`
// statically, so the class, method, parameter types and the fields of
// VerificationResult are an ABI and must not be renamed.

import android.content.Context;
import android.net.http.X509TrustManagerExtensions;
import android.util.Log;
import java.io.ByteArrayInputStream;
import java.io.File;
import java.security.KeyStore;
import java.security.KeyStoreException;
import java.security.MessageDigest;
import java.security.PublicKey;
import java.security.cert.CertPathValidator;
import java.security.cert.CertPathValidatorException;
import java.security.cert.Certificate;
import java.security.cert.CertificateException;
import java.security.cert.CertificateExpiredException;
import java.security.cert.CertificateFactory;
import java.security.cert.CertificateNotYetValidException;
import java.security.cert.CertificateParsingException;
import java.security.cert.PKIXBuilderParameters;
import java.security.cert.PKIXRevocationChecker;
import java.security.cert.X509Certificate;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Date;
import java.util.EnumSet;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import javax.net.ssl.TrustManager;
import javax.net.ssl.TrustManagerFactory;
import javax.net.ssl.X509TrustManager;
import javax.security.auth.x500.X500Principal;

// All TrustManager and certificate validation methods are not thread safe.
// Every entry point that touches the lazily built trust managers is
// synchronized to prevent undefined behavior.
public final class CertificateVerifier {
    private static final String TAG = "rustls-platform-verifier-android";

    // Android's certificate verifier ignores the authentication type and this
    // is the official recommendation.
    // See https://bugs.chromium.org/p/chromium/issues/detail?id=627154.
    private static final String AUTH_TYPE = "RSA";

    private static final CertificateFactory CERT_FACTORY;

    static {
        try {
            CERT_FACTORY = CertificateFactory.getInstance("X.509");
        } catch (CertificateException error) {
            throw new ExceptionInInitializerError(error);
        }
    }

    private static final HashSet<String> SYSTEM_TRUST_ANCHOR_CACHE = new HashSet<>();

    private static final File SYSTEM_CERTIFICATE_DIRECTORY = systemCertificateDirectory();

    private static final KeyStore SYSTEM_KEYSTORE = systemKeystore();

    private static boolean systemTrustManagerInitialized;

    private static X509TrustManagerExtensions systemTrustManager;

    private CertificateVerifier() {}

    private static File systemCertificateDirectory() {
        String rootPath = System.getenv("ANDROID_ROOT");
        return rootPath == null ? null : new File(rootPath + "/etc/security/cacerts");
    }

    private static KeyStore systemKeystore() {
        try {
            return KeyStore.getInstance("AndroidCAStore");
        } catch (KeyStoreException error) {
            return null;
        }
    }

    private static X509TrustManagerExtensions createTrustManager(KeyStore keystore) {
        TrustManagerFactory factory;
        try {
            factory = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm());
            factory.init(keystore);
        } catch (Exception error) {
            Log.w(TAG, "exception thrown creating a TrustManager: " + error);
            return null;
        }

        TrustManager[] availableTrustManagers;
        try {
            availableTrustManagers = factory.getTrustManagers();
        } catch (RuntimeException error) {
            Log.w(TAG, "exception thrown creating a TrustManager: " + error);
            return null;
        }

        for (TrustManager manager : availableTrustManagers) {
            if (manager instanceof X509TrustManager) {
                return new X509TrustManagerExtensions((X509TrustManager) manager);
            }
        }

        Log.e(TAG, "failed to find a usable trust manager");
        return null;
    }

    private static synchronized X509TrustManagerExtensions systemTrustManager() {
        if (!systemTrustManagerInitialized) {
            systemTrustManagerInitialized = true;
            if (SYSTEM_KEYSTORE != null) {
                try {
                    SYSTEM_KEYSTORE.load(null);
                } catch (Exception error) {
                    Log.e(TAG, "failed to load the system trust store: " + error);
                    return null;
                }
            }
            systemTrustManager = createTrustManager(SYSTEM_KEYSTORE);
        }
        return systemTrustManager;
    }

    // The Rust side calls this static method by name and signature.
    public static VerificationResult verifyCertificateChain(
            Context context,
            String serverName,
            String authMethod,
            String[] allowedEkus,
            byte[] ocspResponse,
            long time,
            byte[][] certChain) {
        List<X509Certificate> certificateChain = new ArrayList<>(certChain.length);
        for (byte[] certBytes : certChain) {
            X509Certificate certificate;
            try {
                certificate =
                        (X509Certificate)
                                CERT_FACTORY.generateCertificate(new ByteArrayInputStream(certBytes));
            } catch (CertificateException error) {
                return new VerificationResult(StatusCode.InvalidEncoding);
            }
            certificateChain.add(certificate);
        }

        if (certificateChain.isEmpty()) {
            return new VerificationResult(StatusCode.InvalidEncoding);
        }

        // rustls always passes the end-entity certificate first.
        X509Certificate endEntity = certificateChain.get(0);

        try {
            endEntity.checkValidity(new Date(time));
        } catch (CertificateExpiredException error) {
            return new VerificationResult(StatusCode.Expired);
        } catch (CertificateNotYetValidException error) {
            return new VerificationResult(StatusCode.Expired);
        }

        if (!verifyCertUsage(endEntity, allowedEkus)) {
            return new VerificationResult(StatusCode.InvalidExtension);
        }

        X509TrustManagerExtensions trustManager = systemTrustManager();
        if (trustManager == null || SYSTEM_KEYSTORE == null) {
            return new VerificationResult(StatusCode.Unavailable);
        }

        // This verifies the chain only. Hostname verification is handled in
        // Rust because Android has no RFC 6125 compliant verifier.
        List<X509Certificate> validChain;
        try {
            validChain =
                    trustManager.checkServerTrusted(
                            certificateChain.toArray(new X509Certificate[0]), authMethod, serverName);
        } catch (CertificateException error) {
            return new VerificationResult(StatusCode.UnknownCert, error.toString());
        }

        // Android cannot check revocation from cached data alone, so without
        // stapled OCSP data it would always use the network. Only check
        // revocation for chains rooted in the system store: a private or
        // self-signed root rarely carries revocation information and the user
        // opted into trusting it explicitly.
        if (ocspResponse == null && !isKnownRoot(validChain.get(validChain.size() - 1))) {
            return new VerificationResult(StatusCode.Ok);
        }

        PKIXBuilderParameters parameters;
        PKIXRevocationChecker revocationChecker;
        CertPathValidator validator;
        try {
            parameters = new PKIXBuilderParameters(SYSTEM_KEYSTORE, null);
            validator = CertPathValidator.getInstance("PKIX");
            revocationChecker = (PKIXRevocationChecker) validator.getRevocationChecker();
        } catch (Exception error) {
            // Revocation checking is best effort, and the chain itself is
            // already verified by this point.
            Log.w(TAG, "cannot check revocation status: " + error);
            return new VerificationResult(StatusCode.Ok);
        }

        revocationChecker.setOptions(
                EnumSet.of(
                        PKIXRevocationChecker.Option.SOFT_FAIL,
                        PKIXRevocationChecker.Option.ONLY_END_ENTITY));

        if (ocspResponse != null) {
            Map<X509Certificate, byte[]> responses = new HashMap<>();
            responses.put(endEntity, ocspResponse);
            revocationChecker.setOcspResponses(responses);
        }

        // Adding the checker clones it, so it must be configured first.
        parameters.setCertPathCheckers(Collections.singletonList(revocationChecker));
        parameters.setRevocationEnabled(false);

        try {
            validator.validate(CERT_FACTORY.generateCertPath(validChain), parameters);
        } catch (CertPathValidatorException error) {
            // Android reports a certificate that carries no OCSP responder at
            // all as a revocation failure instead of an undetermined status,
            // and SOFT_FAIL only covers network errors. Let's Encrypt's current
            // intermediates are one such issuer, so taking that at face value
            // would reject most of the web. There is no revocation data to
            // consult in this case, which is the same position as the
            // non-public roots handled above.
            // See https://github.com/rustls/rustls-platform-verifier/issues/221.
            if (isMissingRevocationData(error)) {
                Log.w(TAG, "cannot determine the revocation status: " + error);
                return new VerificationResult(StatusCode.Ok);
            }
            return new VerificationResult(StatusCode.Revoked, error.toString());
        } catch (Exception error) {
            return new VerificationResult(StatusCode.Revoked, error.toString());
        }

        return new VerificationResult(StatusCode.Ok);
    }

    private static boolean isMissingRevocationData(Throwable error) {
        Throwable cause = error;
        while (cause != null) {
            String message = cause.getMessage();
            if (message != null
                    && (message.contains("does not specify OCSP responder")
                            || message.contains("does not specify CRL")
                            || message.contains("Unable to determine revocation status"))) {
                return true;
            }
            Throwable next = cause.getCause();
            cause = next == cause ? null : next;
        }
        return false;
    }

    private static boolean verifyCertUsage(X509Certificate certificate, String[] allowedEkus) {
        List<String> ekus;
        try {
            ekus = certificate.getExtendedKeyUsage();
        } catch (CertificateParsingException error) {
            return false;
        } catch (NullPointerException error) {
            // Chromium sees this when the EKU data is malformed.
            Log.w(TAG, "exception handling certificate EKU");
            return false;
        }

        if (ekus == null) {
            return true;
        }

        for (String eku : ekus) {
            for (String allowed : allowedEkus) {
                if (allowed.equals(eku)) {
                    return true;
                }
            }
        }
        return false;
    }

    // Android hashes a principal using the first four bytes of its MD5 digest,
    // encoded in lowercase hex and reversed.
    // See net/android/java/src/org/chromium/net/X509Util.java.
    private static String hashPrincipal(X500Principal principal) {
        byte[] digest;
        try {
            digest = MessageDigest.getInstance("MD5").digest(principal.getEncoded());
        } catch (java.security.NoSuchAlgorithmException error) {
            // Every Android release provides MD5; without it the root simply
            // looks unknown and the chain is treated as non-public.
            Log.e(TAG, "cannot hash a trust anchor principal: " + error);
            return null;
        }
        char[] hexDigits = "0123456789abcdef".toCharArray();
        char[] hexChars = new char[8];

        for (int index = 0; index < 4; index++) {
            int digestByte = digest[3 - index] & 0xff;
            hexChars[2 * index] = hexDigits[(digestByte >> 4) & 0xf];
            hexChars[2 * index + 1] = hexDigits[digestByte & 0xf];
        }

        return new String(hexChars);
    }

    // A known root is either a preset public CA or one installed by the user or
    // an enterprise. See net/android/java/src/org/chromium/net/X509Util.java.
    private static synchronized boolean isKnownRoot(X509Certificate root) {
        if (SYSTEM_KEYSTORE == null || SYSTEM_CERTIFICATE_DIRECTORY == null) {
            return false;
        }

        String key = root.getSubjectX500Principal().getName() + root.getPublicKey().toString();
        if (SYSTEM_TRUST_ANCHOR_CACHE.contains(key)) {
            return true;
        }

        // System trust anchors are stored under a hash of the principal, with
        // a numeric suffix appended on collisions.
        String hash = hashPrincipal(root.getSubjectX500Principal());
        if (hash == null) {
            return false;
        }
        for (int index = 0; ; index++) {
            String alias = hash + "." + index;
            if (!new File(SYSTEM_CERTIFICATE_DIRECTORY, alias).exists()) {
                return false;
            }

            Certificate anchor;
            try {
                anchor = SYSTEM_KEYSTORE.getCertificate("system:" + alias);
            } catch (KeyStoreException error) {
                return false;
            }

            // A deleted trust anchor can leave a hole that later collisions
            // are stored past.
            if (anchor == null) {
                continue;
            }
            if (!(anchor instanceof X509Certificate)) {
                Log.e(TAG, "anchor is not a certificate, alias: " + alias);
                continue;
            }

            X509Certificate trusted = (X509Certificate) anchor;
            if (root.getSubjectX500Principal().equals(trusted.getSubjectX500Principal())
                    && publicKeysEqual(root.getPublicKey(), trusted.getPublicKey())) {
                SYSTEM_TRUST_ANCHOR_CACHE.add(key);
                return true;
            }
        }
    }

    private static boolean publicKeysEqual(PublicKey left, PublicKey right) {
        return MessageDigest.isEqual(left.getEncoded(), right.getEncoded());
    }
}
