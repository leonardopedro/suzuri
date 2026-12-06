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
import android.net.Uri;
import android.os.Bundle;
import android.text.InputType;
import android.util.Log;
import android.util.SparseArray;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;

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

    private InputView inputView;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        instance = this;

        inputView = new InputView(this);
        ViewGroup content = (ViewGroup) findViewById(android.R.id.content);
        if (content != null) {
            content.addView(inputView, new ViewGroup.LayoutParams(1, 1));
        }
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
    public static void showSoftKeyboard() {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                activity.showSoftKeyboardOnUiThread();
            }
        });
    }

    private void showSoftKeyboardOnUiThread() {
        if (inputView == null) {
            return;
        }
        InputMethodManager manager = getSystemService(InputMethodManager.class);
        if (manager == null) {
            return;
        }
        inputView.requestFocus();
        manager.showSoftInput(inputView, 0);
    }

    // Called from the native side when GPUI dismisses the soft keyboard.
    public static void hideSoftKeyboard() {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                activity.hideSoftKeyboardOnUiThread();
            }
        });
    }

    private void hideSoftKeyboardOnUiThread() {
        if (inputView == null) {
            return;
        }
        InputMethodManager manager = getSystemService(InputMethodManager.class);
        if (manager != null) {
            manager.hideSoftInputFromWindow(inputView.getWindowToken(), 0);
        }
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

    // Called from the native side to read the system clipboard's text.
    public static String getClipboardText() {
        SuzuriActivity activity = instance;
        if (activity == null) {
            return null;
        }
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
        ClipboardManager manager = activity.getSystemService(ClipboardManager.class);
        if (manager == null) {
            return;
        }
        manager.setPrimaryClip(ClipData.newPlainText("suzuri", text == null ? "" : text));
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

    private static native void nativeCommitText(String text);

    private static native String nativeGetTextBeforeCursor(int length);

    private static native String nativeGetTextAfterCursor(int length);

    private static native void nativeSetComposingText(String text);

    private static native void nativeFinishComposingText();

    private static native void nativeDeleteSurroundingText(int beforeLength, int afterLength);

    private static native void nativeKeyEvent(int keyCode, boolean down, int metaState);

    private static final class InputView extends View {
        InputView(Context context) {
            super(context);
            setFocusable(true);
            setFocusableInTouchMode(true);
            // The view exists only to own the input connection, so it must not
            // take any visible space or intercept touches.
            setAlpha(0f);
            setClickable(false);
        }

        @Override
        public boolean onCheckIsTextEditor() {
            return true;
        }

        @Override
        public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
            // `TYPE_TEXT_FLAG_NO_SUGGESTIONS` has to stay off: it tells the IME
            // to skip composing text and auto-commit every key, which disables
            // the pinyin and autocorrect composition that reaches the editor
            // through `setComposingText`.
            outAttrs.inputType =
                    InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE;
            outAttrs.imeOptions =
                    EditorInfo.IME_ACTION_NONE
                            | EditorInfo.IME_FLAG_NO_FULLSCREEN
                            | EditorInfo.IME_FLAG_NO_EXTRACT_UI;
            outAttrs.initialSelStart = 0;
            outAttrs.initialSelEnd = 0;
            return new SuzuriInputConnection(this);
        }

        // While this view holds focus the input queue does not reach the native
        // activity, so forward hardware keys to the editor instead of dropping
        // them.
        @Override
        public boolean onKeyDown(int keyCode, KeyEvent event) {
            nativeKeyEvent(keyCode, true, event.getMetaState());
            return true;
        }

        @Override
        public boolean onKeyUp(int keyCode, KeyEvent event) {
            nativeKeyEvent(keyCode, false, event.getMetaState());
            return true;
        }
    }

    // The editor tracks marked (composing) text itself, so the connection
    // forwards IME edits rather than staging them locally.
    private static final class SuzuriInputConnection extends BaseInputConnection {
        SuzuriInputConnection(View targetView) {
            super(targetView, false);
        }

        // The IME decides whether a backspace has anything to delete, and how
        // much, by asking for the text around the cursor. Answering null, as
        // `BaseInputConnection` does for a non-editable view, makes LatinIME
        // drop the keypress entirely.
        @Override
        public CharSequence getTextBeforeCursor(int length, int flags) {
            return nativeGetTextBeforeCursor(length);
        }

        @Override
        public CharSequence getTextAfterCursor(int length, int flags) {
            return nativeGetTextAfterCursor(length);
        }

        @Override
        public boolean commitText(CharSequence text, int newCursorPosition) {
            if (text != null) {
                nativeCommitText(text.toString());
            }
            return true;
        }

        @Override
        public boolean setComposingText(CharSequence text, int newCursorPosition) {
            nativeSetComposingText(text == null ? "" : text.toString());
            return true;
        }

        @Override
        public boolean finishComposingText() {
            nativeFinishComposingText();
            return true;
        }

        @Override
        public boolean deleteSurroundingText(int beforeLength, int afterLength) {
            nativeDeleteSurroundingText(beforeLength, afterLength);
            return true;
        }

        @Override
        public boolean deleteSurroundingTextInCodePoints(int beforeLength, int afterLength) {
            nativeDeleteSurroundingText(beforeLength, afterLength);
            return true;
        }

        @Override
        public boolean sendKeyEvent(KeyEvent event) {
            nativeKeyEvent(
                    event.getKeyCode(),
                    event.getAction() == KeyEvent.ACTION_DOWN,
                    event.getMetaState());
            return true;
        }
    }
}
