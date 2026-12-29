//! The Android entry point for Suzuri.
//!
//! `android-activity` loads this library as the activity's `lib_name` and calls
//! [`android_main`] on the thread that owns the `ALooper` run loop. That thread
//! must install the activity before the GPUI platform is built, because the
//! platform's dispatcher schedules frames through the activity.
//!
//! The editor itself is started by `crates/zed`, whose library target exposes
//! the same initialization the desktop binary uses. This crate only supplies
//! what the native activity owns: logging, the activity handle, and `HOME`,
//! which is how the paths crate finds the app's private directories.

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
mod entry {
    use android_activity::AndroidApp;
    use futures::channel::oneshot::Sender;
    use std::{
        backtrace::Backtrace,
        collections::HashMap,
        fs::{File, OpenOptions},
        io::Write,
        net::{SocketAddr, TcpStream},
        path::{Path, PathBuf},
        sync::{
            Mutex, OnceLock,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, SystemTime},
    };

    /// Set at build time to mirror the log over TCP, which is how a debug build
    /// is observed from the host when `logcat` needs root:
    ///
    /// ```sh
    /// SUZURI_ANDROID_LOG_ADDR=192.168.240.1:9977 cargo build -p suzuri_android ...
    /// ```
    const NETWORK_LOG_ADDR: Option<&str> = option_env!("SUZURI_ANDROID_LOG_ADDR");

    // Created before any other logging so that a failure while installing the
    // file logger is still visible from the host.
    static NETWORK_LOG: std::sync::OnceLock<Mutex<NetworkLog>> = std::sync::OnceLock::new();

    fn network_log() -> &'static Mutex<NetworkLog> {
        NETWORK_LOG.get_or_init(|| Mutex::new(NetworkLog::new(NETWORK_LOG_ADDR)))
    }

    fn report(line: &str) {
        match network_log().lock() {
            Ok(mut network) => network.write(line),
            Err(_) => eprintln!("suzuri: the network log is poisoned"),
        }
    }

    #[unsafe(no_mangle)]
    pub fn android_main(app: AndroidApp) {
        report("android_main entered\n");

        // Logging is installed before the platform so that a failure in either
        // step reaches the log file.
        let log_path = install_logging(&app);
        cache_activity_class(&app);
        install_platform_verifier(&app);
        install_soft_keyboard(&app);
        install_clipboard(&app);
        install_url_opener(&app);
        install_path_prompt_bridge(&app);
        install_key_character_map(&app);

        // The editor keeps its state next to the log, unless Termux bootstrap is
        // bundled, in which case `HOME` becomes `/data/data/com.termux/files/home`
        // so `$HOME` matches Termux packages and shell sessions.
        let vm = app.vm_as_ptr() as usize;
        let activity = app.activity_as_ptr() as usize;
        let files_dir = termux_files_dir(vm, activity)
            .ok()
            .flatten()
            .or_else(|| app.internal_data_path());

        if let Some(files_dir) = files_dir {
            let xdg_runtime_dir = files_dir.join("xdg-runtime");
            if let Err(error) = std::fs::create_dir_all(&xdg_runtime_dir) {
                log::error!(
                    "suzuri: cannot create Wayland runtime directory {}: {error}",
                    xdg_runtime_dir.display()
                );
            } else {
                use std::os::unix::fs::PermissionsExt as _;
                if let Err(error) = std::fs::set_permissions(
                    &xdg_runtime_dir,
                    std::fs::Permissions::from_mode(0o700),
                ) {
                    log::warn!(
                        "suzuri: cannot chmod Wayland runtime directory {}: {error}",
                        xdg_runtime_dir.display()
                    );
                }
            }

            // SAFETY: called on the main thread before spawning worker
            // threads, GPUI, or the editor runtime.
            unsafe {
                std::env::set_var("XDG_RUNTIME_DIR", &xdg_runtime_dir);
                std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
                std::env::set_var("XDG_SESSION_TYPE", "wayland");
                std::env::set_var("XDG_CURRENT_DESKTOP", "suzuri");
                std::env::set_var("GDK_BACKEND", "wayland");
                std::env::set_var("QT_QPA_PLATFORM", "wayland");
                std::env::set_var("SDL_VIDEODRIVER", "wayland");
                std::env::set_var("MOZ_ENABLE_WAYLAND", "1");
            }

            let termux_available = has_termux_bootstrap(vm, activity).unwrap_or(false);
            if termux_available {
                let home_dir = files_dir.join("home");
                let prefix_dir = files_dir.join("usr");
                let bin_dir = prefix_dir.join("bin");
                let tmp_dir = prefix_dir.join("tmp");
                let bash_path = bin_dir.join("bash");
                let cert_path = prefix_dir.join("etc/tls/cert.pem");

                if let Err(error) = std::fs::create_dir_all(&home_dir) {
                    log::error!(
                        "suzuri: cannot create Termux home {}: {error}",
                        home_dir.display()
                    );
                } else if let Err(error) = std::env::set_current_dir(&home_dir) {
                    log::warn!(
                        "suzuri: cannot set working directory to {}: {error}",
                        home_dir.display()
                    );
                }

                let updated_path = match std::env::var_os("PATH") {
                    Some(existing) if !existing.is_empty() => {
                        let mut combined = bin_dir.as_os_str().to_os_string();
                        combined.push(":");
                        combined.push(existing);
                        combined
                    }
                    _ => bin_dir.as_os_str().to_os_string(),
                };

                // SAFETY: called on the main thread before spawning worker
                // threads, GPUI, or the editor runtime.
                unsafe {
                    std::env::set_var("HOME", &home_dir);
                    std::env::set_var("PREFIX", &prefix_dir);
                    std::env::set_var("TMPDIR", &tmp_dir);
                    std::env::set_var("SHELL", &bash_path);
                    std::env::set_var("PATH", &updated_path);
                    std::env::set_var("TERMUX_APP_PACKAGE_MANAGER", "apt");
                    std::env::set_var("TERMUX_MAIN_PACKAGE_FORMAT", "debian");
                    std::env::set_var("TERMUX_VERSION", "0.118.0");
                    std::env::set_var("SSL_CERT_FILE", &cert_path);
                    std::env::remove_var("LD_LIBRARY_PATH");
                    // `avm-pkg` derives its store and profile from the prefix,
                    // and on Android the prefix is the files directory itself.
                    std::env::set_var("AVM_PREFIX", &files_dir);
                }

                // A profile written by `avm-pkg install` sits beside the Termux
                // prefix and holds the packages the user asked for. It is
                // absent until a package is installed, so Termux keeps serving
                // the shell until then. The hydration of a fresh install also
                // writes it after this point, which is why a terminal looks the
                // profile up again when it spawns.
                if let Some(profile) = zed_app::android_profile_environment(&files_dir) {
                    let profile_path = match std::env::var_os("PATH") {
                        Some(existing) if !existing.is_empty() => {
                            let mut combined = profile.path_prefix.clone().into_os_string();
                            combined.push(":");
                            combined.push(existing);
                            combined
                        }
                        _ => profile.path_prefix.clone().into_os_string(),
                    };

                    // SAFETY: called on the main thread before spawning worker
                    // threads, GPUI, or the editor runtime. A terminal does not
                    // rely on these values, since it applies the profile to its
                    // own environment when it spawns.
                    unsafe {
                        std::env::set_var("PATH", &profile_path);
                        if let Some(data_dirs) = &profile.data_dirs {
                            std::env::set_var("XDG_DATA_DIRS", data_dirs);
                        }
                        if let Some(terminfo_dirs) = &profile.terminfo_dirs {
                            std::env::set_var("TERMINFO_DIRS", terminfo_dirs);
                        }
                        if let Some(shell) = &profile.shell {
                            std::env::set_var("SHELL", shell);
                        }
                        if let Some(cert_file) = &profile.cert_file {
                            std::env::set_var("SSL_CERT_FILE", cert_file);
                        }
                    }
                    report(&format!("profile: {}\n", files_dir.join("profile").display()));
                }
                report(&format!("home: {} (termux)\n", home_dir.display()));

                zed_app::set_android_shell_pending();
                if let Err(error) = std::thread::Builder::new()
                    .name("termux-bootstrap".to_string())
                    .spawn(move || {
                        struct ReadyGuard;
                        impl Drop for ReadyGuard {
                            fn drop(&mut self) {
                                zed_app::mark_android_shell_ready();
                            }
                        }

                        let _guard = ReadyGuard;
                        match install_termux_bootstrap(vm, activity) {
                            Ok(true) => log::info!("Termux bootstrap is ready"),
                            Ok(false) => log::error!("Termux bootstrap installation failed"),
                            Err(error) => {
                                log::error!("Termux bootstrap installation error: {error}")
                            }
                        }
                    })
                {
                    log::error!("suzuri: cannot spawn termux-bootstrap thread: {error}");
                    zed_app::mark_android_shell_ready();
                }
            } else {
                // SAFETY: this runs before any other thread is spawned, and the
                // editor reads `HOME` on demand afterwards.
                unsafe { std::env::set_var("HOME", &files_dir) };
                if let Err(error) = std::env::set_current_dir(&files_dir) {
                    log::warn!(
                        "suzuri: cannot set working directory to {}: {error}",
                        files_dir.display()
                    );
                }
                report(&format!("home: {}\n", files_dir.display()));
            }

            gpui_android::install_app(app);

            log::info!(
                "Suzuri {} starting; log file: {}",
                env!("CARGO_PKG_VERSION"),
                log_path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "unavailable".to_string())
            );

            zed_app::android_main_entry();
            log::info!("run loop returned");
        } else {
            log::error!("the activity exposes no internal data path; cannot start");
        }
    }

    /// Teaches rustls to validate certificates through the Android trust store.
    ///
    /// Without this the verifier panics the first time the editor builds an
    /// HTTPS client, because the Android backend needs the activity's class
    /// loader to reach the system certificate APIs.
    fn install_platform_verifier(app: &AndroidApp) {
        // SAFETY: `vm_as_ptr` returns the `JavaVM` that is already serving this
        // thread, and `activity_as_ptr` an unowned global reference to the
        // activity, which outlives this call.
        let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
        let activity = app.activity_as_ptr() as jni::sys::jobject;
        match vm.attach_current_thread(|env| {
            let activity = unsafe { jni::objects::JObject::from_raw(env, activity) };
            rustls_platform_verifier::android::init_with_env(env, activity)
        }) {
            Ok(()) => report("tls verifier initialized\n"),
            Err(error) => log::error!("cannot initialize the TLS verifier: {error}"),
        }
    }

    /// Connects GPUI's soft keyboard requests to the activity's Java methods.
    ///
    /// The activity owns the `EditText` that carries the `InputConnection`, so
    /// raising, dismissing, and resetting composition go through it.
    fn install_soft_keyboard(app: &AndroidApp) {
        gpui_android::set_soft_keyboard_bridge(ActivitySoftKeyboard {
            vm: app.vm_as_ptr() as usize,
            activity: app.activity_as_ptr() as usize,
        });
    }

    struct ActivitySoftKeyboard {
        vm: usize,
        activity: usize,
    }

    enum SoftKeyboardAction {
        Show,
        Hide,
        ResetComposition,
    }

    impl gpui_android::SoftKeyboardBridge for ActivitySoftKeyboard {
        fn show(&self, session: u64) {
            if let Err(error) =
                call_soft_keyboard(self.vm, self.activity, SoftKeyboardAction::Show, session)
            {
                log::error!("cannot show the soft keyboard: {error}");
            }
        }

        fn hide(&self, session: u64) {
            if let Err(error) =
                call_soft_keyboard(self.vm, self.activity, SoftKeyboardAction::Hide, session)
            {
                log::error!("cannot hide the soft keyboard: {error}");
            }
        }

        fn reset_composition(&self, session: u64) {
            if let Err(error) = call_soft_keyboard(
                self.vm,
                self.activity,
                SoftKeyboardAction::ResetComposition,
                session,
            ) {
                log::error!("cannot reset IME composition: {error}");
            }
        }
    }

    /// Connects GPUI's clipboard reads and writes to the activity's Java methods.
    ///
    /// `ClipboardManager` has no NDK API, so every access crosses into Java.
    /// Copy runs synchronously inside GPUI's prepaint/sync pass on `android_main`'s
    /// tight native stack, so dispatch clipboard JNI work through a dedicated
    /// thread with a larger stack to prevent ART stack overflow.
    fn install_clipboard(app: &AndroidApp) {
        let vm = app.vm_as_ptr() as usize;
        let activity = app.activity_as_ptr() as usize;
        let (sender, receiver) = std::sync::mpsc::channel::<ClipboardRequest>();
        let spawn_result = std::thread::Builder::new()
            .name("suzuri-clipboard-jni".to_string())
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                while let Ok(request) = receiver.recv() {
                    match request {
                        ClipboardRequest::Read(reply) => {
                            let text = match read_clipboard(vm, activity) {
                                Ok(text) => text,
                                Err(error) => {
                                    log::error!("cannot read the clipboard: {error}");
                                    None
                                }
                            };
                            if let Err(error) = reply.send(text) {
                                log::warn!("cannot deliver clipboard read result: {error}");
                            }
                        }
                        ClipboardRequest::Write(text, reply) => {
                            if let Err(error) = write_clipboard(vm, activity, &text) {
                                log::error!("cannot write the clipboard: {error}");
                            }
                            if let Err(error) = reply.send(()) {
                                log::warn!("cannot confirm clipboard write: {error}");
                            }
                        }
                    }
                }
            });

        let bridge = match spawn_result {
            Ok(_handle) => ActivityClipboard {
                sender: Mutex::new(Some(sender)),
                vm,
                activity,
            },
            Err(error) => {
                log::error!("cannot spawn clipboard JNI thread: {error}");
                ActivityClipboard {
                    sender: Mutex::new(None),
                    vm,
                    activity,
                }
            }
        };
        gpui_android::set_clipboard_bridge(bridge);
    }

    enum ClipboardRequest {
        Read(std::sync::mpsc::SyncSender<Option<String>>),
        Write(String, std::sync::mpsc::SyncSender<()>),
    }

    struct ActivityClipboard {
        sender: Mutex<Option<std::sync::mpsc::Sender<ClipboardRequest>>>,
        vm: usize,
        activity: usize,
    }

    impl gpui_android::ClipboardBridge for ActivityClipboard {
        fn read_text(&self) -> Option<String> {
            let sender = self
                .sender
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(sender) = sender {
                let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
                if sender.send(ClipboardRequest::Read(reply_tx)).is_ok() {
                    match reply_rx.recv_timeout(Duration::from_millis(600)) {
                        Ok(text) => return text,
                        Err(error) => {
                            log::warn!("clipboard read timed out or disconnected: {error}");
                            return None;
                        }
                    }
                }
            }
            match read_clipboard(self.vm, self.activity) {
                Ok(text) => text,
                Err(error) => {
                    log::error!("cannot read the clipboard: {error}");
                    None
                }
            }
        }

        fn write_text(&self, text: &str) {
            let sender = self
                .sender
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(sender) = sender {
                let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
                if sender
                    .send(ClipboardRequest::Write(text.to_string(), reply_tx))
                    .is_ok()
                {
                    if let Err(error) = reply_rx.recv_timeout(Duration::from_millis(600)) {
                        log::warn!("clipboard write timed out or disconnected: {error}");
                    }
                    return;
                }
            }
            if let Err(error) = write_clipboard(self.vm, self.activity, text) {
                log::error!("cannot write the clipboard: {error}");
            }
        }
    }

    /// Connects GPUI's URL requests to the activity's `ACTION_VIEW` intent.
    ///
    /// Starting an intent is Java-only, and a link a user clicks has to leave
    /// the editor for the browser.
    fn install_url_opener(app: &AndroidApp) {
        gpui_android::set_url_opener(ActivityUrlOpener {
            vm: app.vm_as_ptr() as usize,
            activity: app.activity_as_ptr() as usize,
        });
    }

    struct ActivityUrlOpener {
        vm: usize,
        activity: usize,
    }

    impl gpui_android::UrlOpener for ActivityUrlOpener {
        fn open(&self, url: &str) -> anyhow::Result<()> {
            open_url(self.vm, self.activity, url)?;
            Ok(())
        }
    }

    /// Connects GPUI's file prompts to the activity's document pickers.
    ///
    /// A picker is a separate activity, so its answer arrives after the request
    /// returns and travels back through the `nativePathPromptResult` export.
    fn install_path_prompt_bridge(app: &AndroidApp) {
        let vm = app.vm_as_ptr() as usize;
        let activity = app.activity_as_ptr() as usize;
        if DOCUMENT_ADDRESSES.set((vm, activity)).is_err() {
            log::warn!("suzuri: the document addresses are already installed");
        }
        gpui_android::set_path_prompt_bridge(ActivityPathPrompt { vm, activity });
    }

    /// The VM and activity the write-back calls need, which its thread has no
    /// request to carry.
    static DOCUMENT_ADDRESSES: OnceLock<(usize, usize)> = OnceLock::new();

    struct ActivityPathPrompt {
        vm: usize,
        activity: usize,
    }

    impl gpui_android::PathPromptBridge for ActivityPathPrompt {
        fn pick_files(&self, multiple: bool, result: Sender<anyhow::Result<Option<Vec<PathBuf>>>>) {
            let request = register_prompt(PendingPrompt::Files(result));
            if let Err(error) = pick_documents(self.vm, self.activity, request, multiple) {
                deliver_prompt(
                    request,
                    Err(format!("cannot show the document picker: {error}")),
                    Vec::new(),
                );
            }
        }

        fn pick_new_file(
            &self,
            suggested_name: Option<String>,
            result: Sender<anyhow::Result<Option<PathBuf>>>,
        ) {
            let request = register_prompt(PendingPrompt::NewPath(result));
            match create_document(self.vm, self.activity, request, suggested_name.as_deref()) {
                Ok(()) => {}
                Err(error) => deliver_prompt(
                    request,
                    Err(format!("cannot show the save dialog: {error}")),
                    Vec::new(),
                ),
            }
        }
    }

    /// The prompt a picker's answer belongs to.
    enum PendingPrompt {
        Files(Sender<anyhow::Result<Option<Vec<PathBuf>>>>),
        NewPath(Sender<anyhow::Result<Option<PathBuf>>>),
    }

    fn pending_prompts() -> &'static Mutex<HashMap<u64, PendingPrompt>> {
        static PENDING: OnceLock<Mutex<HashMap<u64, PendingPrompt>>> = OnceLock::new();
        PENDING.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn register_prompt(prompt: PendingPrompt) -> u64 {
        static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
        let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        match pending_prompts().lock() {
            Ok(mut pending) => {
                pending.insert(request, prompt);
            }
            Err(_) => log::error!("suzuri: the pending prompt list is poisoned"),
        }
        request
    }

    /// Delivers a picker's answer, `Ok(None)` being a cancelled picker.
    ///
    /// `uris` holds the document each local copy stands for, in the same order
    /// as the paths, so a later write to a copy can reach the document.
    pub(super) fn deliver_prompt(
        request: u64,
        answer: Result<Option<Vec<PathBuf>>, String>,
        uris: Vec<String>,
    ) {
        let prompt = match pending_prompts().lock() {
            Ok(mut pending) => pending.remove(&request),
            Err(_) => {
                log::error!("suzuri: the pending prompt list is poisoned");
                None
            }
        };
        let is_new = matches!(prompt, Some(PendingPrompt::NewPath(_)));
        if let Ok(Some(paths)) = &answer {
            track_documents(paths, &uris, is_new);
        }
        let delivered = match prompt {
            Some(PendingPrompt::Files(sender)) => sender
                .send(answer.map_err(|error| anyhow::anyhow!(error)))
                .is_ok(),
            Some(PendingPrompt::NewPath(sender)) => sender
                .send(
                    answer
                        .map(|paths| paths.and_then(|paths| paths.into_iter().next()))
                        .map_err(|error| anyhow::anyhow!(error)),
                )
                .is_ok(),
            None => {
                log::warn!("suzuri: no document picker is waiting on request {request}");
                return;
            }
        };
        if !delivered {
            log::debug!("suzuri: the document picker's caller went away");
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct FileStamp {
        modified: SystemTime,
        len: u64,
    }

    fn file_stamp(path: &Path) -> Option<FileStamp> {
        let metadata = std::fs::metadata(path).ok()?;
        let modified = metadata.modified().ok()?;
        Some(FileStamp {
            modified,
            len: metadata.len(),
        })
    }

    /// A document the picker handed over, and the local copy the editor edits.
    struct SyncedDocument {
        uri: String,
        synced: Option<FileStamp>,
    }

    fn documents() -> &'static Mutex<HashMap<PathBuf, SyncedDocument>> {
        static DOCUMENTS: OnceLock<Mutex<HashMap<PathBuf, SyncedDocument>>> = OnceLock::new();
        DOCUMENTS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn track_documents(paths: &[PathBuf], uris: &[String], is_new: bool) {
        let mut changed = false;
        match documents().lock() {
            Ok(mut documents) => {
                for (path, uri) in paths.iter().zip(uris) {
                    if uri.is_empty() {
                        continue;
                    }
                    let synced = if is_new { None } else { file_stamp(path) };
                    documents.insert(
                        path.clone(),
                        SyncedDocument {
                            uri: uri.clone(),
                            synced,
                        },
                    );
                    changed = true;
                }
            }
            Err(_) => log::error!("suzuri: the document list is poisoned"),
        }
        if changed {
            start_document_write_back();
        }
    }

    /// Mirrors writes to a document's local copy into the document itself.
    ///
    /// The editor saves by writing a temporary file and renaming it over the
    /// target, which replaces the file the copy was, so the copies are watched
    /// through their modification times and lengths rather than through the
    /// filesystem: how a save replaces the file then stops mattering.
    fn start_document_write_back() {
        static STARTED: OnceLock<()> = OnceLock::new();
        let Some((vm, activity)) = DOCUMENT_ADDRESSES.get().copied() else {
            log::warn!("suzuri: cannot sync documents without the activity");
            return;
        };
        if STARTED.set(()).is_err() {
            return;
        }
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let changed = match documents().lock() {
                    Ok(mut documents) => {
                        let mut changed = Vec::new();
                        for (path, document) in documents.iter_mut() {
                            let Some(stamp) = file_stamp(path) else {
                                // A copy that vanished has nothing left to write back.
                                document.synced = None;
                                continue;
                            };
                            if Some(stamp) == document.synced {
                                continue;
                            }
                            changed.push((path.clone(), document.uri.clone(), stamp));
                        }
                        changed
                    }
                    Err(_) => {
                        log::error!("suzuri: the document list is poisoned");
                        Vec::new()
                    }
                };
                for (path, uri, stamp) in changed {
                    match write_back(vm, activity, &path, &uri) {
                        Ok(true) => match documents().lock() {
                            Ok(mut documents) => {
                                if let Some(document) = documents.get_mut(&path) {
                                    document.synced = Some(stamp);
                                }
                            }
                            Err(_) => log::error!("suzuri: the document list is poisoned"),
                        },
                        Ok(false) => {
                            log::warn!(
                                "suzuri: write-back deferred for {} -> {uri}",
                                path.display()
                            );
                        }
                        Err(error) => {
                            log::error!(
                                "suzuri: cannot write {} back to {uri}: {error}",
                                path.display()
                            );
                        }
                    }
                }
            }
        });
    }

    fn write_back(
        vm: usize,
        activity: usize,
        path: &Path,
        uri: &str,
    ) -> jni::errors::Result<bool> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let path = env.new_string(path.to_string_lossy().as_ref())?;
            let uri = env.new_string(uri)?;
            env.call_static_method(
                class,
                jni::jni_str!("writeBack"),
                jni::jni_sig!((JString, JString) -> jboolean),
                &[
                    jni::objects::JValue::Object(path.as_ref()),
                    jni::objects::JValue::Object(uri.as_ref()),
                ],
            )?
            .z()
        })
    }

    fn pick_documents(
        vm: usize,
        activity: usize,
        request: u64,
        multiple: bool,
    ) -> jni::errors::Result<()> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            env.call_static_method(
                class,
                jni::jni_str!("pickDocuments"),
                jni::jni_sig!((jlong, jboolean) -> void),
                &[
                    jni::objects::JValue::Long(request as jni::sys::jlong),
                    jni::objects::JValue::Bool(multiple as jni::sys::jboolean),
                ],
            )?
            .v()
        })
    }

    fn create_document(
        vm: usize,
        activity: usize,
        request: u64,
        suggested_name: Option<&str>,
    ) -> jni::errors::Result<()> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            // An empty name is what the activity reads as "no suggestion".
            let suggested_name = env.new_string(suggested_name.unwrap_or_default())?;
            env.call_static_method(
                class,
                jni::jni_str!("createDocument"),
                jni::jni_sig!((jlong, JString) -> void),
                &[
                    jni::objects::JValue::Long(request as jni::sys::jlong),
                    jni::objects::JValue::Object(suggested_name.as_ref()),
                ],
            )?
            .v()
        })
    }

    /// Connects hardware key presses to Java's `KeyCharacterMap`.
    ///
    /// The NDK carries no Unicode character with a key event, so the character
    /// a key types has to be looked up through Java.
    fn install_key_character_map(app: &AndroidApp) {
        gpui_android::set_key_character_map(ActivityKeyCharacterMap {
            vm: app.vm_as_ptr() as usize,
            activity: app.activity_as_ptr() as usize,
        });
    }

    struct ActivityKeyCharacterMap {
        vm: usize,
        activity: usize,
    }

    impl gpui_android::KeyCharacterMap for ActivityKeyCharacterMap {
        fn unicode_char(&self, key_code: u32, meta_state: u32, device_id: i32) -> Option<char> {
            match unicode_char(self.vm, self.activity, key_code, meta_state, device_id) {
                Ok(0) => None,
                Ok(character) => char::from_u32(character),
                Err(error) => {
                    log::error!("cannot map key {key_code} to a character: {error}");
                    None
                }
            }
        }
    }

    fn unicode_char(
        vm: usize,
        activity: usize,
        key_code: u32,
        meta_state: u32,
        device_id: i32,
    ) -> jni::errors::Result<u32> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let character = env
                .call_static_method(
                    class,
                    jni::jni_str!("unicodeChar"),
                    jni::jni_sig!((jint, jint, jint) -> jint),
                    &[
                        jni::objects::JValue::Int(key_code as jni::sys::jint),
                        jni::objects::JValue::Int(meta_state as jni::sys::jint),
                        jni::objects::JValue::Int(device_id),
                    ],
                )?
                .i()?;
            Ok(character.max(0) as u32)
        })
    }

    fn termux_files_dir(vm: usize, activity: usize) -> jni::errors::Result<Option<PathBuf>> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let path = env
                .call_static_method(
                    class,
                    jni::jni_str!("termuxFilesDir"),
                    jni::jni_sig!(() -> JString),
                    &[],
                )?
                .l()?;
            if path.is_null() {
                return Ok(None);
            }
            let path = env.cast_local::<jni::objects::JString>(path)?;
            let path = path.try_to_string(env)?;
            Ok((!path.is_empty()).then(|| PathBuf::from(path)))
        })
    }

    fn has_termux_bootstrap(vm: usize, activity: usize) -> jni::errors::Result<bool> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            env.call_static_method(
                class,
                jni::jni_str!("hasTermuxBootstrap"),
                jni::jni_sig!(() -> jboolean),
                &[],
            )?
            .z()
        })
    }

    fn install_termux_bootstrap(vm: usize, activity: usize) -> jni::errors::Result<bool> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            env.call_static_method(
                class,
                jni::jni_str!("installTermuxBootstrap"),
                jni::jni_sig!(() -> jboolean),
                &[],
            )?
            .z()
        })
    }

    static ACTIVITY_CLASS: OnceLock<jni::refs::Global<jni::objects::JClass<'static>>> =
        OnceLock::new();

    fn cache_activity_class(app: &AndroidApp) {
        let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
        let activity = app.activity_as_ptr() as jni::sys::jobject;
        let cached = vm.attach_current_thread(|env| {
            let activity = unsafe { jni::objects::JObject::from_raw(env, activity) };
            let class = jni::objects::LoaderContext::FromObject(&activity).load_class(
                env,
                jni::jni_str!("app.suzuri.SuzuriActivity"),
                true,
            )?;
            env.new_global_ref(&class)
        });
        match cached {
            Ok(global_class) => {
                if ACTIVITY_CLASS.set(global_class).is_err() {
                    log::debug!("app.suzuri.SuzuriActivity class already cached");
                }
            }
            Err(error) => {
                log::warn!("cannot cache app.suzuri.SuzuriActivity class: {error}");
            }
        }
    }

    /// Loads `app.suzuri.SuzuriActivity` through the activity's own class loader,
    /// which is the only loader that can see the APK's classes.
    fn activity_class<'local>(
        env: &mut jni::Env<'local>,
        activity: usize,
    ) -> jni::errors::Result<jni::objects::JClass<'local>> {
        if let Some(cached) = ACTIVITY_CLASS.get() {
            return env.new_local_ref(cached);
        }
        // SAFETY: the activity is a global reference held by `android-activity`
        // for as long as the run loop exists.
        let activity =
            unsafe { jni::objects::JObject::from_raw(env, activity as jni::sys::jobject) };
        jni::objects::LoaderContext::FromObject(&activity).load_class(
            env,
            jni::jni_str!("app.suzuri.SuzuriActivity"),
            true,
        )
    }

    fn read_clipboard(vm: usize, activity: usize) -> jni::errors::Result<Option<String>> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let text = env
                .call_static_method(
                    class,
                    jni::jni_str!("getClipboardText"),
                    jni::jni_sig!(() -> JString),
                    &[],
                )?
                .l()?;
            if text.is_null() {
                return Ok(None);
            }
            let text = env.cast_local::<jni::objects::JString>(text)?;
            Ok(Some(text.try_to_string(env)?))
        })
    }

    fn write_clipboard(vm: usize, activity: usize, text: &str) -> jni::errors::Result<()> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let text = env.new_string(text)?;
            env.call_static_method(
                class,
                jni::jni_str!("setClipboardText"),
                jni::jni_sig!((JString) -> void),
                &[jni::objects::JValue::Object(text.as_ref())],
            )?
            .v()
        })
    }

    fn open_url(vm: usize, activity: usize, url: &str) -> jni::errors::Result<()> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let url = env.new_string(url)?;
            env.call_static_method(
                class,
                jni::jni_str!("openUrl"),
                jni::jni_sig!((JString) -> void),
                &[jni::objects::JValue::Object(url.as_ref())],
            )?
            .v()
        })
    }

    fn call_soft_keyboard(
        vm: usize,
        activity: usize,
        action: SoftKeyboardAction,
        session: u64,
    ) -> jni::errors::Result<()> {
        // SAFETY: both addresses belong to the activity serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let method = match action {
                SoftKeyboardAction::Show => jni::jni_str!("showSoftKeyboard"),
                SoftKeyboardAction::Hide => jni::jni_str!("hideSoftKeyboard"),
                SoftKeyboardAction::ResetComposition => jni::jni_str!("resetComposition"),
            };
            env.call_static_method(
                class,
                method,
                jni::jni_sig!((jlong) -> void),
                &[jni::objects::JValue::Long(session as jni::sys::jlong)],
            )?
            .v()
        })
    }

    /// Points logging at a file inside the application's data directory.
    ///
    /// `logcat` is the usual channel, but it is unreadable without root on a
    /// development device, so the entry point keeps its own log where the
    /// application can write and the developer can read it from the host.
    fn install_logging(app: &AndroidApp) -> Option<PathBuf> {
        let directory = app.internal_data_path()?;
        if let Err(error) = std::fs::create_dir_all(&directory) {
            eprintln!("suzuri: cannot create {}: {error}", directory.display());
            return None;
        }
        let path = directory.join("suzuri.log");
        let file = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => file,
            Err(error) => {
                eprintln!("suzuri: cannot open {}: {error}", path.display());
                return None;
            }
        };

        if log::set_boxed_logger(Box::new(FileLogger {
            file: Mutex::new(file),
            path: path.clone(),
        }))
        .is_err()
        {
            eprintln!("suzuri: a logger is already installed");
            return Some(path);
        }
        log::set_max_level(log::LevelFilter::Debug);

        let panic_path = path.clone();
        std::panic::set_hook(Box::new(move |info| {
            let backtrace = Backtrace::force_capture();
            let message = format!("panic: {info}\n{backtrace}\n");
            report(&message);
            match OpenOptions::new().create(true).append(true).open(&panic_path) {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(message.as_bytes()) {
                        eprintln!("suzuri: cannot write the panic to the log: {error}");
                    }
                }
                Err(error) => eprintln!(
                    "suzuri: cannot open {} for a panic: {error}",
                    panic_path.display()
                ),
            }
            // A panic leaves the native activity's state half-dropped, and the
            // next launch would reuse the same process with that dead state.
            // Aborting makes the next launch a clean, fresh process.
            std::process::abort();
        }));

        log::info!("logging to {}", path.display());
        Some(path)
    }

    struct FileLogger {
        file: Mutex<File>,
        #[allow(dead_code)]
        path: PathBuf,
    }

    struct NetworkLog {
        address: Option<SocketAddr>,
        stream: Option<TcpStream>,
    }

    impl NetworkLog {
        fn new(address: Option<&str>) -> Self {
            let address = address.and_then(|address| match address.parse::<SocketAddr>() {
                Ok(address) => Some(address),
                Err(error) => {
                    eprintln!("suzuri: bad SUZURI_ANDROID_LOG_ADDR {address}: {error}");
                    None
                }
            });
            Self {
                address,
                stream: None,
            }
        }

        fn write(&mut self, line: &str) {
            let Some(address) = self.address else {
                return;
            };
            if self.stream.is_none() {
                // A listener that is not running must not delay startup. Retrying
                // on every line would stall the run loop for the connect timeout
                // on each log call, which is long enough to trigger an ANR, so a
                // failed connect retires the sink for the rest of the process.
                match TcpStream::connect_timeout(&address, Duration::from_millis(200)) {
                    Ok(stream) => self.stream = Some(stream),
                    Err(error) => {
                        eprintln!("suzuri: cannot reach the log listener: {error}");
                        self.address = None;
                        return;
                    }
                }
            }
            if let Some(stream) = self.stream.as_mut() {
                if let Err(error) = stream.write_all(line.as_bytes()) {
                    eprintln!("suzuri: cannot write to the log listener: {error}");
                    self.stream = None;
                }
            }
        }
    }

    impl log::Log for FileLogger {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            let line = format!(
                "[{}] {:<5} {}\n",
                record.level(),
                record.target(),
                record.args()
            );
            match self.file.lock() {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(line.as_bytes()) {
                        eprintln!("suzuri: cannot write the log: {error}");
                    }
                }
                Err(_) => eprintln!("suzuri: the log file is poisoned"),
            }
            report(&line);
        }

        fn flush(&self) {
            if let Ok(mut file) = self.file.lock() {
                if let Err(error) = file.flush() {
                    eprintln!("suzuri: cannot flush the log: {error}");
                }
            }
        }
    }
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
pub use entry::android_main;

// The native methods of app.suzuri.SuzuriActivity's InputConnection. JNI
// resolves them by their exported symbol name, and the run loop applies the
// edits they queue.
#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
fn jni_entry<'local>(
    mut unowned_env: jni::EnvUnowned<'local>,
    run: impl FnOnce(&mut jni::Env<'local>) -> jni::errors::Result<()>,
) {
    unowned_env
        .with_env(|env| run(env))
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeCommitText<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    session: jni::sys::jlong,
    text: jni::objects::JString<'local>,
) {
    jni_entry(unowned_env, |env| {
        gpui_android::commit_text(session.max(0) as u64, text.try_to_string(env)?);
        Ok(())
    });
}

/// Answers a text query with a Java string, returning null when the editor has
/// nothing to report (the IME treats that as an empty field).
#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
fn jni_entry_text<'local>(
    mut unowned_env: jni::EnvUnowned<'local>,
    run: impl FnOnce() -> Option<String>,
) -> jni::sys::jstring {
    unowned_env
        .with_env(|env| {
            let text = run().unwrap_or_default();
            Ok::<_, jni::errors::Error>(env.new_string(text)?.into_raw())
        })
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeGetTextBeforeCursor<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    length: jni::sys::jint,
) -> jni::sys::jstring {
    jni_entry_text(unowned_env, || {
        gpui_android::text_before_cursor(length.max(0) as usize)
    })
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeGetTextAfterCursor<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    length: jni::sys::jint,
) -> jni::sys::jstring {
    jni_entry_text(unowned_env, || {
        gpui_android::text_after_cursor(length.max(0) as usize)
    })
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeSetComposingText<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    session: jni::sys::jlong,
    text: jni::objects::JString<'local>,
    selection_start: jni::sys::jint,
    selection_end: jni::sys::jint,
) {
    jni_entry(unowned_env, |env| {
        gpui_android::set_composing_text(
            session.max(0) as u64,
            text.try_to_string(env)?,
            selection_start,
            selection_end,
        );
        Ok(())
    });
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeFinishComposingText<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    session: jni::sys::jlong,
) {
    jni_entry(unowned_env, |_env| {
        gpui_android::finish_composing_text(session.max(0) as u64);
        Ok(())
    });
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeDeleteSurroundingText<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    session: jni::sys::jlong,
    before_length: jni::sys::jint,
    after_length: jni::sys::jint,
    code_points: jni::sys::jboolean,
) {
    jni_entry(unowned_env, |_env| {
        gpui_android::delete_surrounding_text(
            session.max(0) as u64,
            before_length,
            after_length,
            code_points,
        );
        Ok(())
    });
}

// The document picker's answer: `paths` is null when it was cancelled or
// failed, and `error` says which when it is set.
#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativePathPromptResult<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    request: jni::sys::jlong,
    paths: jni::objects::JObjectArray<'local>,
    uris: jni::objects::JObjectArray<'local>,
    error: jni::objects::JString<'local>,
) {
    jni_entry(unowned_env, |env| {
        let answer = if !error.is_null() {
            Err(error.try_to_string(env)?)
        } else if paths.is_null() {
            Ok(None)
        } else {
            let length = paths.len(env)?;
            let mut picked = Vec::with_capacity(length);
            for index in 0..length {
                let element = paths.get_element(env, index)?;
                if element.is_null() {
                    continue;
                }
                let element = env.cast_local::<jni::objects::JString>(element)?;
                picked.push(std::path::PathBuf::from(element.try_to_string(env)?));
            }
            Ok(Some(picked))
        };
        let mut documents = Vec::new();
        if !uris.is_null() {
            for index in 0..uris.len(env)? {
                let element = uris.get_element(env, index)?;
                if element.is_null() {
                    continue;
                }
                let element = env.cast_local::<jni::objects::JString>(element)?;
                documents.push(element.try_to_string(env)?);
            }
        }
        entry::deliver_prompt(request.max(0) as u64, answer, documents);
        Ok(())
    });
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeTrimMemory<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    level: jni::sys::jint,
) {
    jni_entry(unowned_env, |_env| {
        log::debug!("suzuri: onTrimMemory level {level}");
        gpui_android::request_memory_warning();
        Ok(())
    });
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeKeyEvent<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    key_code: jni::sys::jint,
    down: jni::sys::jboolean,
    meta_state: jni::sys::jint,
    _character: jni::sys::jint,
) {
    jni_entry(unowned_env, |_env| {
        gpui_android::send_key_event(key_code, down, meta_state);
        Ok(())
    });
}

#[cfg(all(target_os = "android", feature = "zed-app", not(feature = "tier0-composer")))]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeWindowInsetsChanged<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    safe_left: jni::sys::jint,
    safe_top: jni::sys::jint,
    safe_right: jni::sys::jint,
    safe_bottom: jni::sys::jint,
    ime_left: jni::sys::jint,
    ime_top: jni::sys::jint,
    ime_right: jni::sys::jint,
    ime_bottom: jni::sys::jint,
) {
    jni_entry(unowned_env, |_env| {
        gpui_android::update_window_insets(
            [safe_left, safe_top, safe_right, safe_bottom],
            [ime_left, ime_top, ime_right, ime_bottom],
        );
        Ok(())
    });
}

// On other targets this crate is empty, like `gpui_ios`: the entry point only
// exists as a native Android library.

// The Tier-0 slim entry: `suzuri_composer` owns the document, the CPU
// framebuffer, and the `ANativeWindow` blit. It links no GPUI, Wayland, or
// full editor crate. The activity's existing Java `InputConnection` reaches
// this entry through the JNI methods below.
#[cfg(all(target_os = "android", feature = "tier0-composer"))]
mod composer_entry {
    use android_activity::AndroidApp;
    use std::ffi::{CString, c_char};
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    static ADDRESSES: OnceLock<(usize, usize)> = OnceLock::new();
    static IME_SESSION: AtomicU64 = AtomicU64::new(0);

    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_print(
            priority: i32,
            tag: *const c_char,
            format: *const c_char,
            ...
        ) -> i32;
    }

    fn logcat_priority(level: log::Level) -> i32 {
        match level {
            log::Level::Error => 6,
            log::Level::Warn => 5,
            log::Level::Info => 4,
            log::Level::Debug => 3,
            log::Level::Trace => 2,
        }
    }

    fn mirror_to_logcat(level: log::Level, line: &str) {
        let Ok(message) = CString::new(line.trim_end_matches('\n')) else {
            return;
        };
        let tag = b"suzuri.composer\0";
        let format = b"%s\0";
        // SAFETY: both C strings live for the duration of the call.
        unsafe {
            __android_log_print(
                logcat_priority(level),
                tag.as_ptr().cast(),
                format.as_ptr().cast(),
                message.as_ptr(),
            );
        }
    }

    struct FileLogger {
        file: Mutex<File>,
    }

    impl log::Log for FileLogger {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            let line = format!(
                "[{}] {:<5} {}\n",
                record.level(),
                record.target(),
                record.args()
            );
            mirror_to_logcat(record.level(), &line);
            match self.file.lock() {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(line.as_bytes()) {
                        eprintln!("suzuri: cannot write the log: {error}");
                    }
                }
                Err(_) => eprintln!("suzuri: the log file is poisoned"),
            }
        }

        fn flush(&self) {
            if let Ok(mut file) = self.file.lock() {
                if let Err(error) = file.flush() {
                    eprintln!("suzuri: cannot flush the log: {error}");
                }
            }
        }
    }

    fn install_logging(app: &AndroidApp) -> Option<PathBuf> {
        let directory = app.internal_data_path()?;
        if let Err(error) = std::fs::create_dir_all(&directory) {
            eprintln!("suzuri: cannot create {}: {error}", directory.display());
            return None;
        }
        let path = directory.join("suzuri.log");
        let file = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => file,
            Err(error) => {
                eprintln!("suzuri: cannot open {}: {error}", path.display());
                return None;
            }
        };
        if log::set_boxed_logger(Box::new(FileLogger {
            file: Mutex::new(file),
        }))
        .is_err()
        {
            eprintln!("suzuri: a logger is already installed");
            return Some(path);
        }
        log::set_max_level(log::LevelFilter::Debug);
        let panic_path = path.clone();
        std::panic::set_hook(Box::new(move |info| {
            let message = format!("panic: {info}\n");
            eprintln!("suzuri: {message}");
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&panic_path) {
                if let Err(error) = file.write_all(message.as_bytes()) {
                    eprintln!("suzuri: cannot write the panic to the log: {error}");
                }
            }
            std::process::abort();
        }));
        log::info!("logging to {}", path.display());
        Some(path)
    }

    fn next_session() -> u64 {
        IME_SESSION.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn session_matches(session: jni::sys::jlong) -> bool {
        let session = session.max(0) as u64;
        session == 0 || session == IME_SESSION.load(Ordering::Acquire)
    }

    fn activity_class<'local>(
        env: &mut jni::Env<'local>,
        activity: usize,
    ) -> jni::errors::Result<jni::objects::JClass<'local>> {
        // SAFETY: the activity is a global reference held by `android-activity`
        // for as long as the run loop exists.
        let activity = unsafe { jni::objects::JObject::from_raw(env, activity as jni::sys::jobject) };
        jni::objects::LoaderContext::FromObject(&activity).load_class(
            env,
            jni::jni_str!("app.suzuri.SuzuriActivity"),
            true,
        )
    }

    fn with_clipboard_thread<T: Send + 'static>(
        work: impl FnOnce(usize, usize) -> T + Send + 'static,
    ) -> Option<T> {
        let &(vm, activity) = ADDRESSES.get()?;
        let handle = match std::thread::Builder::new()
            .name("suzuri-composer-clipboard".to_string())
            .stack_size(2 * 1024 * 1024)
            .spawn(move || work(vm, activity))
        {
            Ok(handle) => handle,
            Err(error) => {
                log::error!("composer: cannot start the clipboard worker: {error}");
                return None;
            }
        };
        match handle.join() {
            Ok(value) => Some(value),
            Err(_) => {
                log::error!("composer: the clipboard worker panicked");
                None
            }
        }
    }

    fn read_clipboard(vm: usize, activity: usize) -> jni::errors::Result<Option<String>> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let text = env
                .call_static_method(
                    class,
                    jni::jni_str!("getClipboardText"),
                    jni::jni_sig!(() -> JString),
                    &[],
                )?
                .l()?;
            if text.is_null() {
                return Ok(None);
            }
            let text = env.cast_local::<jni::objects::JString>(text)?;
            Ok(Some(text.try_to_string(env)?))
        })
    }

    fn write_clipboard(vm: usize, activity: usize, text: &str) -> jni::errors::Result<()> {
        // SAFETY: the address belongs to the VM serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let text = env.new_string(text)?;
            env.call_static_method(
                class,
                jni::jni_str!("setClipboardText"),
                jni::jni_sig!((JString) -> void),
                &[jni::objects::JValue::Object(text.as_ref())],
            )?
            .v()
        })
    }

    fn read_clipboard_hook() -> Option<String> {
        with_clipboard_thread(|vm, activity| match read_clipboard(vm, activity) {
            Ok(text) => text,
            Err(error) => {
                log::error!("composer: cannot read the system clipboard: {error}");
                None
            }
        })
        .flatten()
    }

    fn write_clipboard_hook(text: &str) {
        let text = text.to_string();
        if with_clipboard_thread(move |vm, activity| {
            if let Err(error) = write_clipboard(vm, activity, &text) {
                log::error!("composer: cannot write the system clipboard: {error}");
            }
        })
        .is_none()
        {
            log::warn!("composer: system clipboard write was skipped");
        }
    }

    fn start_overlay_anchor() {
        let Some(&(vm, activity)) = ADDRESSES.get() else {
            log::warn!("composer: no activity for the overlay anchor");
            return;
        };
        // SAFETY: the address is the JavaVM that started this activity.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        let result = vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            env.call_static_method(
                class,
                jni::jni_str!("startOverlayAnchor"),
                jni::jni_sig!(() -> void),
                &[],
            )?
            .v()
        });
        match result {
            Ok(()) => suzuri_composer::android::request_overlay_anchor(),
            Err(error) => {
                log::error!("composer: cannot start the overlay anchor: {error}");
            }
        }
    }

    fn set_ime_visible(show: bool) {
        let Some(&(vm, activity)) = ADDRESSES.get() else {
            log::warn!("composer: no activity for the soft keyboard");
            return;
        };
        let session = next_session();
        // SAFETY: the address is the JavaVM that started this activity.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        let result = vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            let name = if show {
                jni::jni_str!("showSoftKeyboard")
            } else {
                jni::jni_str!("hideSoftKeyboard")
            };
            env.call_static_method(
                class,
                name,
                jni::jni_sig!((jlong) -> void),
                &[jni::objects::JValue::Long(session as jni::sys::jlong)],
            )?
            .v()
        });
        if let Err(error) = result {
            log::error!("composer: cannot toggle the soft keyboard: {error}");
        }
    }

    #[unsafe(no_mangle)]
    pub fn android_main(app: AndroidApp) {
        let log_path = install_logging(&app);
        ADDRESSES.get_or_init(|| (app.vm_as_ptr() as usize, app.activity_as_ptr() as usize));
        log::info!(
            "Suzuri tier-0 Composer starting; log: {}",
            log_path
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "unavailable".to_string())
        );
        start_overlay_anchor();
        suzuri_composer::android::run_with_hooks(
            app,
            suzuri_composer::android::PlatformHooks {
                ime: Some(set_ime_visible),
                read_clipboard: Some(read_clipboard_hook),
                write_clipboard: Some(write_clipboard_hook),
            },
        );
        log::info!("composer run loop returned");
    }

    fn jni_entry<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        run: impl FnOnce(&mut jni::Env<'local>) -> jni::errors::Result<()>,
    ) {
        unowned_env
            .with_env(|env| run(env))
            .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
    }

    fn jni_entry_text<'local>(
        mut unowned_env: jni::EnvUnowned<'local>,
        run: impl FnOnce() -> Option<String>,
    ) -> jni::sys::jstring {
        unowned_env
            .with_env(|env| {
                let text = run().unwrap_or_default();
                Ok::<_, jni::errors::Error>(env.new_string(text)?.into_raw())
            })
            .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeCommitText<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        session: jni::sys::jlong,
        text: jni::objects::JString<'local>,
    ) {
        jni_entry(unowned_env, |env| {
            if session_matches(session) {
                let text = text.try_to_string(env)?;
                suzuri_composer::android::queue_text(&text);
            }
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeGetTextBeforeCursor<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        length: jni::sys::jint,
    ) -> jni::sys::jstring {
        jni_entry_text(unowned_env, || {
            Some(suzuri_composer::android::text_before_cursor(
                length.max(0) as usize,
            ))
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeGetTextAfterCursor<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        length: jni::sys::jint,
    ) -> jni::sys::jstring {
        jni_entry_text(unowned_env, || {
            Some(suzuri_composer::android::text_after_cursor(
                length.max(0) as usize,
            ))
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeSetComposingText<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        session: jni::sys::jlong,
        text: jni::objects::JString<'local>,
        _selection_start: jni::sys::jint,
        _selection_end: jni::sys::jint,
    ) {
        jni_entry(unowned_env, |env| {
            if session_matches(session) {
                let text = text.try_to_string(env)?;
                suzuri_composer::android::queue_set_composing(&text);
            }
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeFinishComposingText<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        session: jni::sys::jlong,
    ) {
        jni_entry(unowned_env, |_env| {
            if session_matches(session) {
                suzuri_composer::android::queue_finish_composing();
            }
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeDeleteSurroundingText<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        session: jni::sys::jlong,
        before_length: jni::sys::jint,
        after_length: jni::sys::jint,
        _code_points: jni::sys::jboolean,
    ) {
        jni_entry(unowned_env, |_env| {
            if session_matches(session) {
                suzuri_composer::android::queue_delete_surrounding(
                    before_length.max(0) as usize,
                    after_length.max(0) as usize,
                );
            }
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeKeyEvent<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        key_code: jni::sys::jint,
        down: jni::sys::jboolean,
        meta_state: jni::sys::jint,
        character: jni::sys::jint,
    ) {
        jni_entry(unowned_env, |_env| {
            suzuri_composer::android::queue_key(key_code, down, meta_state, character);
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeTrimMemory<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        level: jni::sys::jint,
    ) {
        jni_entry(unowned_env, |_env| {
            log::debug!("composer: onTrimMemory level {level}");
            suzuri_composer::android::request_trim_memory();
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeOverlaySurface<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        surface: jni::objects::JObject<'local>,
    ) {
        jni_entry(unowned_env, |env| {
            suzuri_composer::android::set_overlay_anchor_surface(
                env.get_raw().cast(),
                surface.as_raw().cast(),
            );
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeWindowInsetsChanged<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        _safe_left: jni::sys::jint,
        _safe_top: jni::sys::jint,
        _safe_right: jni::sys::jint,
        _safe_bottom: jni::sys::jint,
        _ime_left: jni::sys::jint,
        _ime_top: jni::sys::jint,
        _ime_right: jni::sys::jint,
        _ime_bottom: jni::sys::jint,
    ) {
        jni_entry(unowned_env, |_env| Ok(()));
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativePathPromptResult<'local>(
        unowned_env: jni::EnvUnowned<'local>,
        _class: jni::objects::JClass<'local>,
        request: jni::sys::jlong,
        _paths: jni::objects::JObjectArray<'local>,
        _uris: jni::objects::JObjectArray<'local>,
        _error: jni::objects::JString<'local>,
    ) {
        jni_entry(unowned_env, |_env| {
            log::debug!("composer: no document picker in tier 0 (request {request})");
            Ok(())
        });
    }
}

#[cfg(all(target_os = "android", feature = "tier0-composer"))]
pub use composer_entry::android_main;
