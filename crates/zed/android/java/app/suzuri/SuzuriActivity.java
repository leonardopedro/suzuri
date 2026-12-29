package app.suzuri;

// The APK's host activity. `android.app.NativeActivity` creates the surface that
// GPUI renders into but does not implement text input, so this subclass adds an
// invisible focusable view whose InputConnection forwards what a soft keyboard
// commits to the native editor. It also owns the `ClipboardManager` calls the
// native platform cannot make for itself.
//
// The native side calls the static show/hide methods below through JNI, and the
// InputConnection calls the `native*` methods declared here.

import android.app.NativeActivity;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.graphics.Insets;
import android.graphics.PixelFormat;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Looper;
import android.provider.DocumentsContract;
import android.provider.OpenableColumns;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.text.TextWatcher;
import android.util.Log;
import android.util.SparseArray;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputConnectionWrapper;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.FrameLayout;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

public class SuzuriActivity extends NativeActivity {
    static {
        // `NativeActivity` calls `System.loadLibrary` from a boot-classpath
        // class, so the JVM registers the library with the boot class loader.
        // A native method declared on this class is looked up in the libraries
        // of *this* class's loader, which would not find it and would throw
        // UnsatisfiedLinkError. Loading it here registers the same library with
        // the application loader; the activity's own load then finds it loaded.
        System.loadLibrary("suzuri");
    }

    // The activity is a singleton per process: Android recreates it in place,
    // and the native run loop is replaced with it.
    private static SuzuriActivity instance;

    private InputProxy inputView;
    private SurfaceView overlayAnchor;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        instance = this;
        if (savedInstanceState == null) {
            pickerOpen = false;
        }

        inputView = new InputProxy(this);
        ViewGroup content = (ViewGroup) findViewById(android.R.id.content);
        if (content != null) {
            content.addView(inputView, new ViewGroup.LayoutParams(1, 1));
        }

        View decorView = getWindow().getDecorView();
        decorView.setOnApplyWindowInsetsListener(new View.OnApplyWindowInsetsListener() {
            @Override
            public WindowInsets onApplyWindowInsets(View view, WindowInsets insets) {
                dispatchWindowInsets(insets);
                return view.onApplyWindowInsets(insets);
            }
        });
        decorView.requestApplyInsets();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) {
            WindowInsets current = getWindow().getDecorView().getRootWindowInsets();
            if (current != null) {
                dispatchWindowInsets(current);
            }
        }
    }

    @SuppressWarnings("deprecation")
    private static void dispatchWindowInsets(WindowInsets insets) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            Insets safe = insets.getInsets(
                    WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
            Insets ime = insets.getInsets(WindowInsets.Type.ime());
            nativeWindowInsetsChanged(
                    safe.left, safe.top, safe.right, safe.bottom,
                    ime.left, ime.top, ime.right, ime.bottom);
        } else {
            nativeWindowInsetsChanged(
                    insets.getSystemWindowInsetLeft(),
                    insets.getSystemWindowInsetTop(),
                    insets.getSystemWindowInsetRight(),
                    insets.getSystemWindowInsetBottom(),
                    0, 0, 0, 0);
        }
    }

    // Android calls this when memory is tight. Forward the level to the
    // native side so cached formula renders and note transclusions can be
    // dropped and rebuilt only for visible content.
    @Override
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        nativeTrimMemory(level);
    }

    @Override
    protected void onDestroy() {
        if (instance == this) {
            instance = null;
        }
        super.onDestroy();
    }

    // Called from the native side when GPUI asks for the soft keyboard.
    //
    // The native run loop is not the Java main thread, and every method below
    // touches the view hierarchy, so the work is posted to the UI thread.
    public static void showSoftKeyboard(long session) {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                activity.showSoftKeyboardOnUiThread(session);
            }
        });
    }

    private void showSoftKeyboardOnUiThread(long nextSession) {
        if (inputView == null) {
            return;
        }
        inputView.reset(nextSession);
        InputMethodManager manager = getSystemService(InputMethodManager.class);
        if (manager == null) {
            return;
        }
        inputView.requestFocus();
        manager.restartInput(inputView);
        boolean shown = manager.showSoftInput(inputView, 0);
        if (!shown && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            WindowInsetsController controller = getWindow().getDecorView().getWindowInsetsController();
            if (controller != null) {
                controller.show(WindowInsets.Type.ime());
            }
        }
    }

    // Called from the native side when GPUI dismisses the soft keyboard.
    public static void hideSoftKeyboard(long session) {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                activity.hideSoftKeyboardOnUiThread(session);
            }
        });
    }

    private void hideSoftKeyboardOnUiThread(long nextSession) {
        if (inputView == null) {
            return;
        }
        inputView.reset(nextSession);
        InputMethodManager manager = getSystemService(InputMethodManager.class);
        IBinder token = inputView.getWindowToken();
        if (token == null) {
            token = getWindow().getDecorView().getWindowToken();
        }
        if (manager != null && token != null) {
            manager.hideSoftInputFromWindow(token, 0);
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            WindowInsetsController controller = getWindow().getDecorView().getWindowInsetsController();
            if (controller != null) {
                controller.hide(WindowInsets.Type.ime());
            }
        }
        inputView.clearFocus();
        // Returning focus to the native content view sends hardware keys back
        // through the input queue the editor reads.
        ViewGroup content = (ViewGroup) findViewById(android.R.id.content);
        if (content != null) {
            for (int index = 0; index < content.getChildCount(); index++) {
                View child = content.getChildAt(index);
                if (child != inputView && child.isFocusable()) {
                    child.requestFocus();
                    break;
                }
            }
        }
    }

    // Called from the native side when the active IME composition must be reset.
    public static void resetComposition(long session) {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                activity.resetCompositionOnUiThread(session);
            }
        });
    }

    private void resetCompositionOnUiThread(long nextSession) {
        if (inputView == null) {
            return;
        }
        inputView.reset(nextSession);
        InputMethodManager manager = getSystemService(InputMethodManager.class);
        if (manager != null) {
            manager.restartInput(inputView);
        }
    }

    // Creates an invisible full-window SurfaceView whose Surface gives the
    // NDK `ASurfaceControl_createFromWindow` a valid parent layer. The
    // `NativeActivity` window has no SurfaceControl handle on Android 13, but a
    // `SurfaceView` surface does. Only the Tier-0 Composer entry asks for this,
    // so the full editor keeps its plain window.
    public static void startOverlayAnchor() {
        SuzuriActivity activity = instance;
        if (activity == null || Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                activity.startOverlayAnchorOnUiThread();
            }
        });
    }

    private void startOverlayAnchorOnUiThread() {
        if (overlayAnchor != null) {
            return;
        }
        ViewGroup content = (ViewGroup) findViewById(android.R.id.content);
        if (content == null) {
            return;
        }
        SurfaceView view = new SurfaceView(this);
        view.setZOrderOnTop(true);
        view.setFocusable(false);
        view.setFocusableInTouchMode(false);
        view.setClickable(false);
        view.setLongClickable(false);
        view.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        SurfaceHolder holder = view.getHolder();
        holder.setFormat(PixelFormat.TRANSLUCENT);
        holder.addCallback(new SurfaceHolder.Callback() {
            @Override
            public void surfaceCreated(SurfaceHolder changed) {
                nativeOverlaySurface(changed.getSurface());
            }

            @Override
            public void surfaceChanged(
                    SurfaceHolder changed, int format, int width, int height) {
                nativeOverlaySurface(changed.getSurface());
            }

            @Override
            public void surfaceDestroyed(SurfaceHolder changed) {
                nativeOverlaySurface(null);
            }
        });
        content.addView(
                view,
                new FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT));
        overlayAnchor = view;
    }

    // Called from the native side to read the system clipboard's text.
    public static String getClipboardText() {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return null;
        }
        if (Looper.myLooper() == Looper.getMainLooper()) {
            return readClipboardTextOnUiThread(activity);
        }
        final AtomicReference<String> result = new AtomicReference<>();
        final CountDownLatch latch = new CountDownLatch(1);
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    result.set(readClipboardTextOnUiThread(activity));
                } finally {
                    latch.countDown();
                }
            }
        });
        try {
            latch.await(500, TimeUnit.MILLISECONDS);
        } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
        }
        return result.get();
    }

    private static String readClipboardTextOnUiThread(SuzuriActivity activity) {
        ClipboardManager manager = activity.getSystemService(ClipboardManager.class);
        if (manager == null || !manager.hasPrimaryClip()) {
            return null;
        }
        ClipData clip = manager.getPrimaryClip();
        if (clip == null || clip.getItemCount() == 0) {
            return null;
        }
        CharSequence text = clip.getItemAt(0).coerceToText(activity);
        return text == null ? null : text.toString();
    }

    // Called from the native side to replace the system clipboard's text.
    public static void setClipboardText(String text) {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return;
        }
        final String value = text == null ? "" : text;
        if (Looper.myLooper() == Looper.getMainLooper()) {
            writeClipboardTextOnUiThread(activity, value);
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                writeClipboardTextOnUiThread(activity, value);
            }
        });
    }

    private static void writeClipboardTextOnUiThread(SuzuriActivity activity, String text) {
        ClipboardManager manager = activity.getSystemService(ClipboardManager.class);
        if (manager == null) {
            return;
        }
        manager.setPrimaryClip(ClipData.newPlainText("suzuri", text));
    }

    // Called from the native side when GPUI opens a URL, such as a link clicked
    // in the editor or the docs view. The system picks the application; a device
    // without one for the scheme reports the miss on the log the native side
    // reads, since an unhandled intent would otherwise kill the process.
    public static void openUrl(String url) {
        SuzuriActivity activity = instance;
        if (activity == null || url == null || url.isEmpty()) {
            return;
        }
        try {
            activity.startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(url)));
        } catch (ActivityNotFoundException error) {
            Log.w("Suzuri", "no activity handles " + url, error);
        }
    }

    // Called from native startup to locate the canonical files directory for the
    // Termux prefix and to unpack or verify the bundled bootstrap archive.
    public static String termuxFilesDir() {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return null;
        }
        return TermuxBootstrap.resolveFilesDir(activity).getAbsolutePath();
    }

    public static boolean hasTermuxBootstrap() {
        SuzuriActivity activity = instance;
        return activity != null && TermuxBootstrap.isAvailable(activity);
    }

    public static boolean installTermuxBootstrap() {
        SuzuriActivity activity = instance;
        return activity != null && TermuxBootstrap.ensureInstalled(activity);
    }

    // Document pickers. The system's file UI is an activity of its own, so the
    // native side cannot show it and the results arrive here.
    //
    // The editor works on plain paths, while the picker hands back content URIs,
    // which the filesystem does not expose. A pick therefore copies the document
    // into the app's cache and the editor works on that copy; the native side
    // keeps the URI and copies every later write back, so saving in the editor
    // reaches the document the user chose.
    private static final int REQUEST_OPEN_DOCUMENTS = 0x5355;
    private static final int REQUEST_CREATE_DOCUMENT = REQUEST_OPEN_DOCUMENTS + 1;

    private static boolean pickerOpen;
    private static long pendingRequest;

    private Uri homeDocumentUri() {
        File baseDir = SuzuriDocumentsProvider.baseDir(this);
        return DocumentsContract.buildDocumentUri(
                getPackageName() + ".documents", baseDir.getAbsolutePath());
    }

    // Called from the native side to pick documents to open.
    public static void pickDocuments(long request, boolean multiple) {
        SuzuriActivity activity = instance;
        if (activity == null) {
            nativePathPromptResult(request, null, null, "the activity is gone");
            return;
        }
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        intent.setType("*/*");
        intent.putExtra(DocumentsContract.EXTRA_INITIAL_URI, activity.homeDocumentUri());
        if (multiple) {
            intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        }
        activity.startPicker(request, intent, REQUEST_OPEN_DOCUMENTS);
    }

    // Called from the native side to choose where a new document is saved.
    public static void createDocument(long request, String suggestedName) {
        SuzuriActivity activity = instance;
        if (activity == null) {
            nativePathPromptResult(request, null, null, "the activity is gone");
            return;
        }
        Intent intent = new Intent(Intent.ACTION_CREATE_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        intent.setType("*/*");
        intent.putExtra(DocumentsContract.EXTRA_INITIAL_URI, activity.homeDocumentUri());
        if (suggestedName != null && !suggestedName.isEmpty()) {
            intent.putExtra(Intent.EXTRA_TITLE, suggestedName);
        }
        activity.startPicker(request, intent, REQUEST_CREATE_DOCUMENT);
    }

    private void startPicker(long request, Intent intent, int requestCode) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                // A second picker would replace the first one's result, which
                // would leave its request waiting forever.
                if (pickerOpen) {
                    nativePathPromptResult(
                            request, null, null, "a document picker is already open");
                    return;
                }
                pickerOpen = true;
                pendingRequest = request;
                try {
                    startActivityForResult(intent, requestCode);
                } catch (ActivityNotFoundException error) {
                    pickerOpen = false;
                    nativePathPromptResult(
                            request, null, null, "no application can pick documents: " + error);
                }
            }
        });
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode != REQUEST_OPEN_DOCUMENTS && requestCode != REQUEST_CREATE_DOCUMENT) {
            super.onActivityResult(requestCode, resultCode, data);
            return;
        }
        pickerOpen = false;
        long request = pendingRequest;
        if (resultCode != RESULT_OK || data == null) {
            nativePathPromptResult(request, null, null, null);
            return;
        }

        List<Uri> picked = new ArrayList<>();
        if (requestCode == REQUEST_CREATE_DOCUMENT) {
            if (data.getData() == null) {
                nativePathPromptResult(request, null, null, "the picker returned no document");
                return;
            }
            picked.add(data.getData());
        } else {
            ClipData clip = data.getClipData();
            if (clip != null) {
                for (int index = 0; index < clip.getItemCount(); index++) {
                    picked.add(clip.getItemAt(index).getUri());
                }
            } else if (data.getData() != null) {
                picked.add(data.getData());
            }
        }

        List<String> paths = new ArrayList<>();
        List<String> uris = new ArrayList<>();
        String ownAuthority = getPackageName() + ".documents";
        try {
            String filesCanonical = TermuxBootstrap.resolveFilesDir(this).getCanonicalPath();
            for (Uri uri : picked) {
                if (uri == null) {
                    continue;
                }
                if (ownAuthority.equals(uri.getAuthority())) {
                    String documentId = DocumentsContract.getDocumentId(uri);
                    File resolved = new File(documentId);
                    String resolvedCanonical = resolved.getCanonicalPath();
                    if (resolvedCanonical.equals(filesCanonical)
                            || resolvedCanonical.startsWith(filesCanonical + File.separator)) {
                        paths.add(resolved.getAbsolutePath());
                        uris.add("");
                        continue;
                    }
                }
                paths.add(
                        requestCode == REQUEST_CREATE_DOCUMENT
                                ? createDocumentCopy(uri)
                                : importDocument(uri));
                uris.add(uri.toString());
            }
        } catch (IOException | RuntimeException error) {
            Log.w("Suzuri", "cannot open the picked documents", error);
            nativePathPromptResult(request, null, null, error.toString());
            return;
        }
        nativePathPromptResult(
                request, paths.toArray(new String[0]), uris.toArray(new String[0]), null);
    }

    private String importDocument(Uri uri) throws IOException {
        keepPermission(uri);
        File file = uniqueDocument(displayName(uri));
        try (InputStream input = getContentResolver().openInputStream(uri);
                OutputStream output = new FileOutputStream(file)) {
            if (input == null) {
                throw new IOException("no input stream for " + uri);
            }
            copy(input, output);
        }
        return file.getAbsolutePath();
    }

    private String createDocumentCopy(Uri uri) throws IOException {
        keepPermission(uri);
        File file = uniqueDocument(displayName(uri));
        if (!file.createNewFile()) {
            throw new IOException("cannot create the local copy at " + file);
        }
        return file.getAbsolutePath();
    }

    private void keepPermission(Uri uri) {
        try {
            getContentResolver()
                    .takePersistableUriPermission(
                            uri,
                            Intent.FLAG_GRANT_READ_URI_PERMISSION
                                    | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
        } catch (SecurityException error) {
            // Providers that grant a one-shot permission fail here, which only
            // costs the write-back once the activity is recreated.
            Log.w("Suzuri", "cannot keep the permission for " + uri, error);
        }
    }

    private String displayName(Uri uri) {
        try (Cursor cursor =
                getContentResolver()
                        .query(
                                uri,
                                new String[] {OpenableColumns.DISPLAY_NAME},
                                null,
                                null,
                                null)) {
            if (cursor != null && cursor.moveToFirst()) {
                String name = cursor.getString(0);
                if (name != null && !name.isEmpty()) {
                    return new File(name).getName();
                }
            }
        } catch (RuntimeException error) {
            Log.w("Suzuri", "cannot read the name of " + uri, error);
        }
        String segment = uri.getLastPathSegment();
        return segment == null ? "document" : new File(segment).getName();
    }

    private File documentsDirectory() {
        File directory = new File(getCacheDir(), "documents");
        if (!directory.isDirectory() && !directory.mkdirs()) {
            Log.w("Suzuri", "cannot create " + directory);
        }
        return directory;
    }

    private File uniqueDocument(String name) {
        String base = name;
        String extension = "";
        int dot = name.lastIndexOf('.');
        if (dot > 0) {
            base = name.substring(0, dot);
            extension = name.substring(dot);
        }
        File candidate = new File(documentsDirectory(), name);
        for (int copy = 2; candidate.exists(); copy++) {
            candidate = new File(documentsDirectory(), base + " (" + copy + ")" + extension);
        }
        return candidate;
    }

    // Called from the native side after the editor wrote to a document's local
    // copy, to copy that text into the document the user chose.
    public static boolean writeBack(String path, String uri) {
        SuzuriActivity activity = instance;
        if (activity == null || path == null || uri == null) {
            return false;
        }
        try (InputStream input = new FileInputStream(path);
                OutputStream output = activity.openWriteStream(Uri.parse(uri))) {
            if (output == null) {
                throw new IOException("no output stream for " + uri);
            }
            copy(input, output);
            return true;
        } catch (IOException | RuntimeException error) {
            // The local copy keeps the user's text, so a failed write is
            // reported rather than dropped, and the next save retries it.
            Log.w("Suzuri", "cannot write back to " + uri, error);
            return false;
        }
    }

    private OutputStream openWriteStream(Uri parsedUri) throws IOException {
        try {
            return getContentResolver().openOutputStream(parsedUri, "wt");
        } catch (IllegalArgumentException | UnsupportedOperationException error) {
            return getContentResolver().openOutputStream(parsedUri, "w");
        }
    }

    private static void copy(InputStream input, OutputStream output) throws IOException {
        byte[] buffer = new byte[64 * 1024];
        int read;
        while ((read = input.read(buffer)) > 0) {
            output.write(buffer, 0, read);
        }
        output.flush();
    }

    // Called from the native side for the character a hardware key types.
    //
    // The NDK's key events carry a key code but no character, so the mapping
    // from key code and modifier state has to come from `KeyCharacterMap`.
    // Loading a map parses a keyboard layout file, so the maps are cached per
    // device; only a handful of input devices is ever active.
    private static final SparseArray<KeyCharacterMap> keyCharacterMaps = new SparseArray<>();

    public static int unicodeChar(int keyCode, int metaState, int deviceId) {
        KeyCharacterMap map;
        synchronized (keyCharacterMaps) {
            map = keyCharacterMaps.get(deviceId);
            if (map == null) {
                map = KeyCharacterMap.load(deviceId);
                keyCharacterMaps.put(deviceId, map);
            }
        }
        return map.get(keyCode, metaState);
    }

    private static native void nativeCommitText(long session, String text);

    private static native String nativeGetTextBeforeCursor(int length);

    private static native String nativeGetTextAfterCursor(int length);

    private static native void nativeSetComposingText(
            long session, String text, int selectionStart, int selectionEnd);

    private static native void nativeFinishComposingText(long session);

    private static native void nativeDeleteSurroundingText(
            long session, int beforeLength, int afterLength, boolean codePoints);

    private static native void nativeKeyEvent(
            int keyCode, boolean down, int metaState, int character);

    private static native void nativeTrimMemory(int level);

    private static native void nativeOverlaySurface(Surface surface);

    private static native void nativeWindowInsetsChanged(
            int safeLeft,
            int safeTop,
            int safeRight,
            int safeBottom,
            int imeLeft,
            int imeTop,
            int imeRight,
            int imeBottom);

    // `paths` is null when the picker was cancelled or failed, and `error` says
    // which when it is not null. `uris` holds the document each local copy
    // stands for, in the same order.
    private static native void nativePathPromptResult(
            long request, String[] paths, String[] uris, String error);

    // Adapted from gpui-mobile's `GpuiInputActivity.java` (Copyright Balamurali
    // Pandranki, licensed under Apache-2.0): an invisible EditText stages
    // multistage IME composition and batch edits locally before forwarding
    // committed or composing runs to the native editor.
    private final class InputProxy extends EditText {
        private long session;
        private int depth;
        private boolean marked;

        InputProxy(Context context) {
            super(context);
            setFocusable(true);
            setFocusableInTouchMode(true);
            setAlpha(0f);
            setBackground(null);
            setPadding(0, 0, 0, 0);
            setSingleLine(false);
            setCursorVisible(false);
            setClickable(false);
            setLongClickable(false);
            setTextIsSelectable(false);
            // `TYPE_TEXT_FLAG_NO_SUGGESTIONS` has to stay off: it tells the IME
            // to skip composing text and auto-commit every key.
            setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE);
            setImeOptions(
                    EditorInfo.IME_ACTION_NONE
                            | EditorInfo.IME_FLAG_NO_FULLSCREEN
                            | EditorInfo.IME_FLAG_NO_EXTRACT_UI);
            addTextChangedListener(new TextWatcher() {
                @Override
                public void beforeTextChanged(CharSequence s, int start, int count, int after) {}

                @Override
                public void onTextChanged(CharSequence s, int start, int before, int count) {}

                @Override
                public void afterTextChanged(Editable text) {
                    if (depth == 0) {
                        depth++;
                        endEdit();
                    }
                }
            });
        }

        void reset(long nextSession) {
            depth++;
            getText().clear();
            marked = false;
            session = nextSession;
            depth = 0;
        }

        private void endEdit() {
            if (--depth != 0) {
                return;
            }
            Editable text = getText();
            boolean composing = BaseInputConnection.getComposingSpanStart(text) >= 0;
            if (composing) {
                nativeSetComposingText(
                        session,
                        text.toString(),
                        Math.max(0, Selection.getSelectionStart(text)),
                        Math.max(0, Selection.getSelectionEnd(text)));
                marked = true;
            } else if (marked || text.length() > 0) {
                nativeCommitText(session, text.toString());
                marked = false;
                depth++;
                text.clear();
                depth--;
            }
        }

        // While this view holds focus the input queue does not reach the native
        // activity, so forward hardware keys unless backspace is editing active
        // composition text inside the proxy.
        @Override
        public boolean onKeyDown(int keyCode, KeyEvent event) {
            if (keyCode == KeyEvent.KEYCODE_DEL && (marked || getText().length() > 0)) {
                return super.onKeyDown(keyCode, event);
            }
            int metaState = event.getMetaState();
            nativeKeyEvent(keyCode, true, metaState, event.getUnicodeChar(metaState));
            return true;
        }

        @Override
        public boolean onKeyUp(int keyCode, KeyEvent event) {
            if (keyCode == KeyEvent.KEYCODE_DEL && (marked || getText().length() > 0)) {
                return super.onKeyUp(keyCode, event);
            }
            nativeKeyEvent(keyCode, false, event.getMetaState(), 0);
            return true;
        }

        @Override
        public boolean onKeyShortcut(int keyCode, KeyEvent event) {
            return false;
        }

        @Override
        public boolean onKeyPreIme(int keyCode, KeyEvent event) {
            if (keyCode == KeyEvent.KEYCODE_BACK
                    && event.getAction() == KeyEvent.ACTION_UP
                    && marked) {
                nativeFinishComposingText(session);
                reset(session);
            }
            return super.onKeyPreIme(keyCode, event);
        }

        @Override
        public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
            InputConnection base = super.onCreateInputConnection(outAttrs);
            if (base == null) {
                return null;
            }
            outAttrs.imeOptions |=
                    EditorInfo.IME_FLAG_NO_FULLSCREEN | EditorInfo.IME_FLAG_NO_EXTRACT_UI;
            final long connectionSession = session;
            return new InputConnectionWrapper(base, false) {
                @Override
                public boolean beginBatchEdit() {
                    if (connectionSession != session) {
                        return false;
                    }
                    depth++;
                    return super.beginBatchEdit();
                }

                @Override
                public boolean endBatchEdit() {
                    if (connectionSession != session) {
                        return false;
                    }
                    boolean result = super.endBatchEdit();
                    if (depth > 0) {
                        endEdit();
                    }
                    return result;
                }

                @Override
                public boolean setComposingText(CharSequence text, int newCursorPosition) {
                    if (connectionSession != session) {
                        return false;
                    }
                    depth++;
                    try {
                        return super.setComposingText(text, newCursorPosition);
                    } finally {
                        endEdit();
                    }
                }

                @Override
                public boolean setComposingRegion(int start, int end) {
                    if (connectionSession != session) {
                        return false;
                    }
                    depth++;
                    try {
                        return super.setComposingRegion(start, end);
                    } finally {
                        endEdit();
                    }
                }

                @Override
                public boolean finishComposingText() {
                    if (connectionSession != session) {
                        return false;
                    }
                    depth++;
                    try {
                        return super.finishComposingText();
                    } finally {
                        endEdit();
                    }
                }

                @Override
                public boolean commitText(CharSequence text, int newCursorPosition) {
                    if (connectionSession != session) {
                        return false;
                    }
                    depth++;
                    try {
                        return super.commitText(text, newCursorPosition);
                    } finally {
                        endEdit();
                    }
                }

                @Override
                public boolean setSelection(int start, int end) {
                    if (connectionSession != session) {
                        return false;
                    }
                    depth++;
                    try {
                        return super.setSelection(start, end);
                    } finally {
                        endEdit();
                    }
                }

                @Override
                public CharSequence getTextBeforeCursor(int length, int flags) {
                    if (connectionSession != session) {
                        return null;
                    }
                    if (getText().length() == 0 && !marked) {
                        return nativeGetTextBeforeCursor(length);
                    }
                    return super.getTextBeforeCursor(length, flags);
                }

                @Override
                public CharSequence getTextAfterCursor(int length, int flags) {
                    if (connectionSession != session) {
                        return null;
                    }
                    if (getText().length() == 0 && !marked) {
                        return nativeGetTextAfterCursor(length);
                    }
                    return super.getTextAfterCursor(length, flags);
                }

                @Override
                public boolean deleteSurroundingText(int beforeLength, int afterLength) {
                    if (connectionSession != session) {
                        return false;
                    }
                    if (getText().length() == 0 && !marked) {
                        nativeDeleteSurroundingText(session, beforeLength, afterLength, false);
                        return true;
                    }
                    depth++;
                    try {
                        return super.deleteSurroundingText(beforeLength, afterLength);
                    } finally {
                        endEdit();
                    }
                }

                @Override
                public boolean deleteSurroundingTextInCodePoints(
                        int beforeLength, int afterLength) {
                    if (connectionSession != session) {
                        return false;
                    }
                    if (getText().length() == 0 && !marked) {
                        nativeDeleteSurroundingText(session, beforeLength, afterLength, true);
                        return true;
                    }
                    depth++;
                    try {
                        return super.deleteSurroundingTextInCodePoints(beforeLength, afterLength);
                    } finally {
                        endEdit();
                    }
                }

                @Override
                public boolean sendKeyEvent(KeyEvent event) {
                    if (connectionSession != session) {
                        return false;
                    }
                    if (event.getKeyCode() == KeyEvent.KEYCODE_DEL
                            && (marked || getText().length() > 0)) {
                        if (event.getAction() == KeyEvent.ACTION_DOWN) {
                            deleteSurroundingText(1, 0);
                        }
                        return true;
                    }
                    int metaState = event.getMetaState();
                    nativeKeyEvent(
                            event.getKeyCode(),
                            event.getAction() == KeyEvent.ACTION_DOWN,
                            metaState,
                            event.getAction() == KeyEvent.ACTION_DOWN
                                    ? event.getUnicodeChar(metaState)
                                    : 0);
                    return true;
                }

                @Override
                public boolean performEditorAction(int action) {
                    if (connectionSession != session) {
                        return false;
                    }
                    finishComposingText();
                    if (action == EditorInfo.IME_ACTION_DONE) {
                        hideSoftKeyboardOnUiThread(session);
                    } else {
                        nativeKeyEvent(KeyEvent.KEYCODE_ENTER, true, 0, '\n');
                        nativeKeyEvent(KeyEvent.KEYCODE_ENTER, false, 0, 0);
                    }
                    return true;
                }
            };
        }
    }
}
