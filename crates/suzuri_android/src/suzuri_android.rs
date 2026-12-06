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

#[cfg(target_os = "android")]
mod entry {
    use android_activity::AndroidApp;
    use std::{
        backtrace::Backtrace,
        fs::{File, OpenOptions},
        io::Write,
        net::{SocketAddr, TcpStream},
        path::PathBuf,
        sync::Mutex,
        time::Duration,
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
        install_platform_verifier(&app);
        install_soft_keyboard(&app);
        install_clipboard(&app);
        install_url_opener(&app);
        install_key_character_map(&app);

        // The editor keeps its state next to the log. `DIRS`-style lookups do
        // not exist on Android, so `HOME` becomes the app's private directory
        // and the paths crate resolves configuration, database, and cache
        // below it.
        if let Some(home) = app.internal_data_path() {
            // SAFETY: this runs before any other thread is spawned, and the
            // editor reads `HOME` on demand afterwards.
            unsafe { std::env::set_var("HOME", &home) };
            report(&format!("home: {}\n", home.display()));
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
    /// The activity owns the view that carries the `InputConnection`, so raising
    /// and dismissing the keyboard has to go through it. The handler runs on the
    /// thread that asks for the keyboard, which is not the Java thread, so it
    /// attaches before calling in.
    fn install_soft_keyboard(app: &AndroidApp) {
        // Raw pointers are not `Send`, and the handler outlives this call, so
        // the addresses travel as integers and are only used while the activity
        // is alive.
        let vm = app.vm_as_ptr() as usize;
        let activity = app.activity_as_ptr() as usize;
        gpui_android::set_soft_keyboard_handler(move |show| {
            if let Err(error) = call_soft_keyboard(vm, activity, show) {
                log::error!("cannot change the soft keyboard state: {error}");
            }
        });
    }

    /// Connects GPUI's clipboard reads and writes to the activity's Java methods.
    ///
    /// `ClipboardManager` has no NDK API, so every access crosses into Java.
    fn install_clipboard(app: &AndroidApp) {
        // As with the soft keyboard, the activity outlives this registration, so
        // its address can travel as an integer.
        gpui_android::set_clipboard_bridge(ActivityClipboard {
            vm: app.vm_as_ptr() as usize,
            activity: app.activity_as_ptr() as usize,
        });
    }

    struct ActivityClipboard {
        vm: usize,
        activity: usize,
    }

    impl gpui_android::ClipboardBridge for ActivityClipboard {
        fn read_text(&self) -> Option<String> {
            match read_clipboard(self.vm, self.activity) {
                Ok(text) => text,
                Err(error) => {
                    log::error!("cannot read the clipboard: {error}");
                    None
                }
            }
        }

        fn write_text(&self, text: &str) {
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

    /// Loads `app.suzuri.SuzuriActivity` through the activity's own class loader,
    /// which is the only loader that can see the APK's classes.
    fn activity_class<'local>(
        env: &mut jni::Env<'local>,
        activity: usize,
    ) -> jni::errors::Result<jni::objects::JClass<'local>> {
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

    fn call_soft_keyboard(vm: usize, activity: usize, show: bool) -> jni::errors::Result<()> {
        // SAFETY: both addresses belong to the activity serving this process.
        let vm = unsafe { jni::JavaVM::from_raw(vm as *mut jni::sys::JavaVM) };
        vm.attach_current_thread(|env| {
            let class = activity_class(env, activity)?;
            if show {
                env.call_static_method(
                    class,
                    jni::jni_str!("showSoftKeyboard"),
                    jni::jni_sig!(() -> void),
                    &[],
                )?
                .v()
            } else {
                env.call_static_method(
                    class,
                    jni::jni_str!("hideSoftKeyboard"),
                    jni::jni_sig!(() -> void),
                    &[],
                )?
                .v()
            }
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

#[cfg(target_os = "android")]
pub use entry::android_main;

// The native methods of app.suzuri.SuzuriActivity's InputConnection. JNI
// resolves them by their exported symbol name, and the run loop applies the
// edits they queue.
#[cfg(target_os = "android")]
fn jni_entry<'local>(
    mut unowned_env: jni::EnvUnowned<'local>,
    run: impl FnOnce(&mut jni::Env<'local>) -> jni::errors::Result<()>,
) {
    unowned_env
        .with_env(|env| run(env))
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeCommitText<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    text: jni::objects::JString<'local>,
) {
    jni_entry(unowned_env, |env| {
        gpui_android::commit_text(text.try_to_string(env)?);
        Ok(())
    });
}

/// Answers a text query with a Java string, returning null when the editor has
/// nothing to report (the IME treats that as an empty field).
#[cfg(target_os = "android")]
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

#[cfg(target_os = "android")]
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

#[cfg(target_os = "android")]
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

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeSetComposingText<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    text: jni::objects::JString<'local>,
) {
    jni_entry(unowned_env, |env| {
        gpui_android::set_composing_text(text.try_to_string(env)?);
        Ok(())
    });
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeFinishComposingText<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
) {
    jni_entry(unowned_env, |_env| {
        gpui_android::finish_composing_text();
        Ok(())
    });
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeDeleteSurroundingText<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    before_length: jni::sys::jint,
    after_length: jni::sys::jint,
) {
    jni_entry(unowned_env, |_env| {
        gpui_android::delete_surrounding_text(before_length, after_length);
        Ok(())
    });
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_suzuri_SuzuriActivity_nativeKeyEvent<'local>(
    unowned_env: jni::EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    key_code: jni::sys::jint,
    down: jni::sys::jboolean,
    meta_state: jni::sys::jint,
) {
    jni_entry(unowned_env, |_env| {
        gpui_android::send_key_event(key_code, down, meta_state);
        Ok(())
    });
}

// On other targets this crate is empty, like `gpui_ios`: the entry point only
// exists as a native Android library.
