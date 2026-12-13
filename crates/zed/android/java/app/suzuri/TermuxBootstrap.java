package app.suzuri;

// Derived from Termux (`termux/termux-app`, `TermuxInstaller.java` and
// `TermuxShellEnvironment.java`), licensed under GNU General Public License
// v3.0 (`GPL-3.0-only`). See `crates/zed/android/TERMUX_NOTICE.md`.

import android.content.Context;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.system.StructStat;
import android.util.Log;

import java.io.BufferedReader;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.zip.ZipEntry;
import java.util.zip.ZipInputStream;

final class TermuxBootstrap {
    private static final String LOG_TAG = "Suzuri";
    private static final String ASSET_PATH = "termux/bootstrap.zip";
    private static final String AVM_CLI_ASSET = "avm/avm-pkg";
    private static final String AVM_PKG_SHIM_ASSET = "avm/pkg";
    private static final String SECOND_STAGE_REL =
            "etc/termux/termux-bootstrap/second-stage/termux-bootstrap-second-stage.sh";
    private static final String SECOND_STAGE_LOCK_REL =
            "etc/termux/termux-bootstrap/second-stage/termux-bootstrap-second-stage.sh.lock";
    private static final String TERMUX_VERSION = "0.118.0";
    private static final String UPSTREAM_SOURCE_HOSTS = "packages-cf.termux.dev packages.termux.dev";
    private static final String MIRROR_SOURCES =
            "# Termux packages are served by the linux.airma.de mirror; the signatures\n"
                    + "# are Termux's own, verified by etc/apt/trusted.gpg.d/termux-autobuilds.gpg.\n"
                    + "deb https://linux.airma.de/termux/termux-main/ stable main\n";
    // The mirror republishes Termux's debs unchanged and every payload path is
    // /data/data/com.termux/files/usr/..., so it only installs under that id.
    // This is the id the mirror's payloads were built for, not this app's own:
    // the manifest declares app.suzuri and only the sideload flavor is renamed
    // to com.termux, so the id has to be named here rather than read back.
    private static final String MIRROR_PREFIX_APP_ID = "com.termux";
    private static final String UNSERVED_PREFIX_SOURCES =
            "# No repository is enabled: the linux.airma.de mirror carries Termux\n"
                    + "# packages built for /data/data/com.termux/files/usr, and this build\n"
                    + "# installs under its own application id. Packages built for this\n"
                    + "# prefix are not published yet (see PLAN_termux_avm_pkg.md).\n";

    private static final class SymlinkSpec {
        final String target;
        final File link;

        SymlinkSpec(String target, File link) {
            this.target = target;
            this.link = link;
        }
    }

    private TermuxBootstrap() {}

    static File resolveFilesDir(Context context) {
        String packageName = context.getPackageName();
        File canonicalFiles = new File("/data/data/" + packageName + "/files");
        if (canonicalFiles.isDirectory()) {
            return canonicalFiles;
        }
        return context.getFilesDir();
    }

    static boolean hasBootstrapAsset(Context context) {
        try (InputStream ignored = context.getAssets().open(ASSET_PATH)) {
            return true;
        } catch (IOException error) {
            return false;
        }
    }

    static boolean isPrefixPopulated(File filesDir) {
        File prefixDir = new File(filesDir, "usr");
        return new File(prefixDir, "bin/pkg").exists()
                || new File(prefixDir, "bin/bash").exists();
    }

    static boolean isAvailable(Context context) {
        return isPrefixPopulated(resolveFilesDir(context)) || hasBootstrapAsset(context);
    }

    static synchronized boolean ensureInstalled(Context context) {
        try {
            File filesDir = resolveFilesDir(context);
            File homeDir = new File(filesDir, "home");
            File prefixDir = new File(filesDir, "usr");
            File stagingDir = new File(filesDir, "usr-staging");

            ensureDirectory(homeDir, 0700);

            if (!isPrefixPopulated(filesDir)) {
                if (!hasBootstrapAsset(context)) {
                    Log.w(LOG_TAG, "Termux bootstrap asset missing at " + ASSET_PATH);
                    return false;
                }
                extractBootstrap(context, prefixDir, stagingDir);
            }

            configurePackageMirror(prefixDir, context.getPackageName());
            installAvmCli(context, prefixDir);
            installPkgShim(context, filesDir);
            ensureDirectory(new File(prefixDir, "tmp"), 0700);
            return runSecondStage(homeDir, prefixDir);
        } catch (Exception error) {
            Log.e(LOG_TAG, "Termux bootstrap setup failed", error);
            return false;
        }
    }

    // The APK carries `avm-pkg` in its assets, so the app needs no package
    // manager of its own to run it. A build without the asset keeps the
    // prefix's own `pkg`, so a missing asset is not an error.
    static boolean installAvmCli(Context context, File prefixDir) {
        File binDir = new File(prefixDir, "bin");
        File destination = new File(binDir, "avm-pkg");
        try (InputStream asset = context.getAssets().open(AVM_CLI_ASSET)) {
            ensureDirectory(binDir, 0700);
            try (FileOutputStream output = new FileOutputStream(destination)) {
                asset.transferTo(output);
            }
            Os.chmod(destination.getAbsolutePath(), 0755);
            Log.i(LOG_TAG, "Installed avm-pkg at " + destination.getAbsolutePath());
            return true;
        } catch (FileNotFoundException error) {
            Log.i(LOG_TAG, "No avm-pkg asset at " + AVM_CLI_ASSET);
            return false;
        } catch (IOException | ErrnoException error) {
            Log.e(LOG_TAG, "avm-pkg install failed", error);
            return false;
        }
    }

    // `pkg` belongs to the profile, not to the Termux prefix: the app puts
    // `files/profile/bin` first on PATH only once a profile exists, and the rest
    // of the profile environment (TERMINFO_DIRS, SSL_CERT_FILE) follows it. A
    // shim written before then would switch that environment on with none of
    // the files it names, so it waits for the profile.
    static boolean installPkgShim(Context context, File filesDir) {
        File profileDir = new File(filesDir, "profile");
        if (!profileDir.isDirectory()) {
            return false;
        }
        File binDir = new File(profileDir, "bin");
        File destination = new File(binDir, "pkg");
        try (InputStream asset = context.getAssets().open(AVM_PKG_SHIM_ASSET)) {
            ensureDirectory(binDir, 0700);
            try (FileOutputStream output = new FileOutputStream(destination)) {
                asset.transferTo(output);
            }
            Os.chmod(destination.getAbsolutePath(), 0755);
            Log.i(LOG_TAG, "Installed pkg at " + destination.getAbsolutePath());
            return true;
        } catch (FileNotFoundException error) {
            Log.i(LOG_TAG, "No pkg shim asset at " + AVM_PKG_SHIM_ASSET);
            return false;
        } catch (IOException | ErrnoException error) {
            Log.e(LOG_TAG, "pkg shim install failed", error);
            return false;
        }
    }

    private static void configurePackageMirror(File prefixDir, String packageName)
            throws IOException {
        File sources = new File(prefixDir, "etc/apt/sources.list");
        String current = sources.isFile() ? readTextFile(sources) : "";
        if (!current.isEmpty() && !mentionsUpstreamHost(current)) {
            return;
        }
        boolean mirrorsThisPrefix = MIRROR_PREFIX_APP_ID.equals(packageName);
        String contents = mirrorsThisPrefix ? MIRROR_SOURCES : UNSERVED_PREFIX_SOURCES;
        try (FileOutputStream output = new FileOutputStream(sources)) {
            output.write(contents.getBytes(StandardCharsets.UTF_8));
        }
        Log.i(
                LOG_TAG,
                mirrorsThisPrefix
                        ? "Termux sources.list points at linux.airma.de"
                        : "No package repository is enabled for " + packageName);
    }

    private static boolean mentionsUpstreamHost(String sourcesList) {
        for (String host : UPSTREAM_SOURCE_HOSTS.split(" ")) {
            if (sourcesList.contains(host)) {
                return true;
            }
        }
        return false;
    }

    private static String readTextFile(File file) throws IOException {
        StringBuilder text = new StringBuilder();
        char[] buffer = new char[1024];
        try (BufferedReader reader =
                new BufferedReader(
                        new InputStreamReader(
                                new java.io.FileInputStream(file), StandardCharsets.UTF_8))) {
            int readChars;
            while ((readChars = reader.read(buffer)) != -1) {
                text.append(buffer, 0, readChars);
            }
        }
        return text.toString();
    }

    private static void extractBootstrap(Context context, File prefixDir, File stagingDir)
            throws IOException, ErrnoException {
        Log.i(LOG_TAG, "Extracting Termux bootstrap into " + stagingDir.getAbsolutePath());
        deleteRecursively(stagingDir);
        deleteRecursively(prefixDir);
        ensureDirectory(stagingDir, 0700);

        String stagingRoot = stagingDir.getCanonicalPath();
        String stagingPrefix = stagingRoot + File.separator;
        List<SymlinkSpec> symlinks = new ArrayList<>();
        byte[] buffer = new byte[8192];

        try (InputStream assetStream = context.getAssets().open(ASSET_PATH);
                ZipInputStream zipInput = new ZipInputStream(assetStream)) {
            ZipEntry entry;
            while ((entry = zipInput.getNextEntry()) != null) {
                String entryName = entry.getName();
                if ("SYMLINKS.txt".equals(entryName)) {
                    BufferedReader reader =
                            new BufferedReader(
                                    new InputStreamReader(zipInput, StandardCharsets.UTF_8));
                    String line;
                    while ((line = reader.readLine()) != null) {
                        if (line.isEmpty()) {
                            continue;
                        }
                        String[] parts = line.split("\u2190", -1);
                        if (parts.length != 2) {
                            throw new IOException("Malformed SYMLINKS.txt line: " + line);
                        }
                        File linkFile = resolveEntryPath(stagingDir, stagingRoot, stagingPrefix, parts[1]);
                        symlinks.add(new SymlinkSpec(parts[0], linkFile));
                    }
                    continue;
                }

                File targetFile = resolveEntryPath(stagingDir, stagingRoot, stagingPrefix, entryName);
                if (entry.isDirectory()) {
                    ensureDirectory(targetFile, 0700);
                    continue;
                }

                File parent = targetFile.getParentFile();
                if (parent != null) {
                    ensureDirectory(parent, 0700);
                }
                try (FileOutputStream output = new FileOutputStream(targetFile)) {
                    int readBytes;
                    while ((readBytes = zipInput.read(buffer)) != -1) {
                        output.write(buffer, 0, readBytes);
                    }
                }
                if (needsExecutableMode(entryName)) {
                    Os.chmod(targetFile.getAbsolutePath(), 0700);
                }
            }
        }

        if (symlinks.isEmpty()) {
            throw new IOException("Bootstrap archive did not contain any SYMLINKS.txt entries");
        }

        for (SymlinkSpec spec : symlinks) {
            File parent = spec.link.getParentFile();
            if (parent != null) {
                ensureDirectory(parent, 0700);
            }
            if (pathExistsRaw(spec.link)) {
                deleteRecursively(spec.link);
            }
            Os.symlink(spec.target, spec.link.getAbsolutePath());
        }

        ensureDirectory(new File(stagingDir, "tmp"), 0700);

        if (!stagingDir.renameTo(prefixDir)) {
            throw new IOException(
                    "Failed to rename "
                            + stagingDir.getAbsolutePath()
                            + " to "
                            + prefixDir.getAbsolutePath());
        }
        Log.i(LOG_TAG, "Termux bootstrap extracted to " + prefixDir.getAbsolutePath());
    }

    private static File resolveEntryPath(
            File stagingDir, String stagingRoot, String stagingPrefix, String relativePath)
            throws IOException {
        File resolved = new File(stagingDir, relativePath);
        String canonical = resolved.getCanonicalPath();
        if (!canonical.equals(stagingRoot) && !canonical.startsWith(stagingPrefix)) {
            throw new IOException("Blocked zip path outside staging prefix: " + relativePath);
        }
        return resolved;
    }

    private static boolean needsExecutableMode(String entryName) {
        return entryName.startsWith("bin/")
                || entryName.startsWith("libexec")
                || entryName.startsWith("lib/apt/apt-helper")
                || entryName.startsWith("lib/apt/methods")
                || entryName.startsWith("etc/termux/termux-bootstrap/second-stage/");
    }

    private static boolean runSecondStage(File homeDir, File prefixDir)
            throws IOException, ErrnoException, InterruptedException {
        File lockFile = new File(prefixDir, SECOND_STAGE_LOCK_REL);
        if (pathExistsRaw(lockFile)) {
            return true;
        }
        File secondStage = new File(prefixDir, SECOND_STAGE_REL);
        if (!secondStage.isFile()) {
            return true;
        }

        Os.chmod(secondStage.getAbsolutePath(), 0700);
        File bash = new File(prefixDir, "bin/bash");
        File tmpDir = new File(prefixDir, "tmp");
        File binDir = new File(prefixDir, "bin");
        File certFile = new File(prefixDir, "etc/tls/cert.pem");

        ProcessBuilder builder =
                new ProcessBuilder(bash.getAbsolutePath(), secondStage.getAbsolutePath());
        builder.redirectErrorStream(true);
        Map<String, String> environment = builder.environment();
        environment.put("PREFIX", prefixDir.getAbsolutePath());
        environment.put("HOME", homeDir.getAbsolutePath());
        environment.put("TMPDIR", tmpDir.getAbsolutePath());
        environment.put("PATH", binDir.getAbsolutePath());
        environment.put("TERMUX_APP_PACKAGE_MANAGER", "apt");
        environment.put("TERMUX_MAIN_PACKAGE_FORMAT", "debian");
        environment.put("TERMUX_VERSION", TERMUX_VERSION);
        if (certFile.isFile()) {
            environment.put("SSL_CERT_FILE", certFile.getAbsolutePath());
        }
        environment.remove("LD_LIBRARY_PATH");
        environment.remove("LD_PRELOAD");

        Process process = builder.start();
        try (BufferedReader reader =
                new BufferedReader(
                        new InputStreamReader(process.getInputStream(), StandardCharsets.UTF_8))) {
            String line;
            while ((line = reader.readLine()) != null) {
                Log.i(LOG_TAG, "termux-second-stage: " + line);
            }
        }

        int exitCode = process.waitFor();
        if (exitCode != 0) {
            Log.e(LOG_TAG, "termux-bootstrap-second-stage.sh exited with status " + exitCode);
            return false;
        }
        Log.i(LOG_TAG, "Termux second-stage configuration completed");
        return true;
    }

    private static void ensureDirectory(File directory, int mode) throws ErrnoException, IOException {
        if (!directory.isDirectory() && !directory.mkdirs() && !directory.isDirectory()) {
            throw new IOException("Failed to create directory " + directory.getAbsolutePath());
        }
        Os.chmod(directory.getAbsolutePath(), mode);
    }

    private static boolean pathExistsRaw(File path) {
        try {
            Os.lstat(path.getAbsolutePath());
            return true;
        } catch (ErrnoException error) {
            return false;
        }
    }

    private static void deleteRecursively(File path) throws ErrnoException, IOException {
        StructStat stat;
        try {
            stat = Os.lstat(path.getAbsolutePath());
        } catch (ErrnoException error) {
            if (error.errno == OsConstants.ENOENT) {
                return;
            }
            throw error;
        }

        if (OsConstants.S_ISDIR(stat.st_mode)) {
            File[] children = path.listFiles();
            if (children != null) {
                for (File child : children) {
                    deleteRecursively(child);
                }
            }
        }
        Os.remove(path.getAbsolutePath());
    }
}
