package io.github.rippelz.rustudio;

import android.app.ActivityManager;
import android.app.AlertDialog;
import android.app.NativeActivity;
import android.app.PendingIntent;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageInstaller;
import android.content.res.AssetManager;
import android.database.Cursor;
import android.graphics.Insets;
import android.graphics.Rect;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.VibrationEffect;
import android.os.Vibrator;
import android.provider.DocumentsContract;
import android.provider.OpenableColumns;
import android.provider.Settings;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.Display;
import android.view.DisplayCutout;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;

public class RustudioActivity extends NativeActivity {
    private static final String TAG = "RustudioActivity";
    private static final int REQ_FILE_DIALOG = 41001;
    private static final int REQ_FOLDER_DIALOG = 41002;
    private static final String ACTION_INSTALL_STATUS = "io.github.rippelz.rustudio.ACTION_INSTALL_STATUS";

    private final AtomicBoolean lowMemoryFlag = new AtomicBoolean(false);
    private final AtomicBoolean inputBlurred = new AtomicBoolean(false);
    private final AtomicReference<String> pendingOpenPath = new AtomicReference<>(null);
    private final ConcurrentLinkedQueue<String> imeQueue = new ConcurrentLinkedQueue<>();

    private ImeBridgeView imeView = null;
    private volatile boolean imeDesired = false;
    private volatile float lastImeHeightDp = 0.0f;
    private volatile boolean isTestLoopLaunch = false;
    private volatile int testLoopScenario = 1;

    private final Object fileDialogLock = new Object();
    private CountDownLatch fileDialogLatch = null;
    private volatile String fileDialogResult = null;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        extractBundledResources();
        handleIncomingIntent(getIntent());
        super.onCreate(savedInstanceState);
        try {
            configureWindow();
        } catch (Throwable t) {
            Log.w(TAG, "configureWindow failed", t);
        }
        installImeBridgeView();
    }

    private void installImeBridgeView() {
        Window window = getWindow();
        View decor = window != null ? window.getDecorView() : null;
        Runnable attach = () -> {
            if (isFinishing() || isDestroyed() || imeView != null) {
                return;
            }
            try {
                imeView = new ImeBridgeView(RustudioActivity.this, imeQueue);
                ViewGroup.LayoutParams lp = new ViewGroup.LayoutParams(1, 1);
                addContentView(imeView, lp);
            } catch (Throwable t) {
                Log.e(TAG, "installImeBridgeView failed", t);
                imeView = null;
            }
        };
        if (decor != null) {
            decor.post(attach);
        } else {
            runOnUiThread(attach);
        }
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        handleIncomingIntent(intent);
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus && !imeDesired && lastImeHeightDp <= 10.0f) {
            applyImmersiveMode();
        }
    }

    @Override
    @SuppressWarnings("deprecation")
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        // Ignore TRIM_MEMORY_UI_HIDDEN (20) and TRIM_MEMORY_BACKGROUND (40), which
        // fire on every normal app switch even when plenty of RAM is free.
        if (level == TRIM_MEMORY_RUNNING_CRITICAL || level >= TRIM_MEMORY_COMPLETE) {
            lowMemoryFlag.set(true);
        } else if (level == TRIM_MEMORY_RUNNING_LOW) {
            ActivityManager am = (ActivityManager) getSystemService(Context.ACTIVITY_SERVICE);
            if (am != null) {
                ActivityManager.MemoryInfo mi = new ActivityManager.MemoryInfo();
                am.getMemoryInfo(mi);
                if (mi.lowMemory || mi.availMem < 512L * 1024L * 1024L) {
                    lowMemoryFlag.set(true);
                }
            }
        }
    }

    @Override
    public void onLowMemory() {
        super.onLowMemory();
        lowMemoryFlag.set(true);
    }

    private void configureWindow() {
        Window window = getWindow();
        if (window == null) {
            return;
        }
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            WindowManager.LayoutParams lp = window.getAttributes();
            lp.layoutInDisplayCutoutMode =
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
            window.setAttributes(lp);
        }
        applyImmersiveMode();
    }

    @SuppressWarnings("deprecation")
    private void applyImmersiveMode() {
        Window window = getWindow();
        if (window == null) {
            return;
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false);
            WindowInsetsController controller = window.getInsetsController();
            if (controller != null) {
                controller.hide(WindowInsets.Type.statusBars() | WindowInsets.Type.navigationBars());
                controller.setSystemBarsBehavior(
                    WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                );
            }
        } else {
            View decor = window.getDecorView();
            if (decor != null) {
                decor.setSystemUiVisibility(
                    View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                        | View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                        | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_FULLSCREEN
                );
            }
        }
    }

    private void handleIncomingIntent(Intent intent) {
        if (intent == null) {
            return;
        }
        String action = intent.getAction();
        if (ACTION_INSTALL_STATUS.equals(action)) {
            int status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE);
            if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
                @SuppressWarnings("deprecation")
                Intent confirm = intent.getParcelableExtra(Intent.EXTRA_INTENT);
                if (confirm != null) {
                    confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                    try {
                        startActivity(confirm);
                    } catch (Exception e) {
                        Log.e(TAG, "Failed to launch PackageInstaller confirmation", e);
                    }
                }
            } else if (status == PackageInstaller.STATUS_SUCCESS) {
                Log.i(TAG, "APK update installed successfully");
            } else {
                String msg = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE);
                Log.w(TAG, "APK install status=" + status + " msg=" + msg);
            }
            return;
        }
        if ("com.google.intent.action.TEST_LOOP".equals(action)) {
            isTestLoopLaunch = true;
            testLoopScenario = intent.getIntExtra("scenario", 1);
            Log.i(TAG, "Firebase Test Lab Game Loop launch detected (scenario=" + testLoopScenario + ")");
            return;
        }
        if (Intent.ACTION_VIEW.equals(action) && intent.getData() != null) {
            String copied = copyUriToImports(intent.getData());
            if (copied != null) {
                pendingOpenPath.set(copied);
            }
        }
    }

    private void extractBundledResources() {
        File outRoot = new File(getFilesDir(), "resources");
        File stampFile = new File(outRoot, ".version");
        String currentVersion = getAppVersionStamp();
        if (stampFile.isFile()) {
            try {
                byte[] existing = readAllBytes(stampFile);
                if (currentVersion.equals(new String(existing, StandardCharsets.UTF_8).trim())) {
                    return;
                }
            } catch (IOException ignored) {
            }
        }
        try {
            AssetManager assets = getAssets();
            copyAssetTree(assets, "resources", outRoot);
            if (!outRoot.exists()) {
                outRoot.mkdirs();
            }
            try (FileOutputStream fos = new FileOutputStream(stampFile)) {
                fos.write(currentVersion.getBytes(StandardCharsets.UTF_8));
            }
        } catch (IOException e) {
            Log.e(TAG, "Failed extracting bundled resources", e);
        }
    }

    private String getAppVersionStamp() {
        try {
            PackageInfo pi = getPackageManager().getPackageInfo(getPackageName(), 0);
            return pi.versionName + ":" + pi.lastUpdateTime;
        } catch (Exception e) {
            return "dev";
        }
    }

    private static byte[] readAllBytes(File f) throws IOException {
        try (InputStream in = new java.io.FileInputStream(f)) {
            byte[] buf = new byte[(int) Math.min(f.length(), 4096)];
            int n = in.read(buf);
            if (n <= 0) {
                return new byte[0];
            }
            byte[] out = new byte[n];
            System.arraycopy(buf, 0, out, 0, n);
            return out;
        }
    }

    private static void copyAssetTree(AssetManager assets, String assetPath, File dst) throws IOException {
        String[] entries = assets.list(assetPath);
        if (entries == null || entries.length == 0) {
            File parent = dst.getParentFile();
            if (parent != null && !parent.exists()) {
                parent.mkdirs();
            }
            try (InputStream in = assets.open(assetPath);
                 OutputStream out = new FileOutputStream(dst)) {
                byte[] buf = new byte[65536];
                int n;
                while ((n = in.read(buf)) > 0) {
                    out.write(buf, 0, n);
                }
            }
        } else {
            if (!dst.exists()) {
                dst.mkdirs();
            }
            for (String child : entries) {
                copyAssetTree(assets, assetPath + "/" + child, new File(dst, child));
            }
        }
    }

    // -------------------------------------------------------------------------
    // JNI-callable bridge methods (see crates/rustudio-core/src/android_ffi.rs)
    // -------------------------------------------------------------------------

    public float[] getSafeInsetsDp() {
        float density = getResources().getDisplayMetrics().density;
        if (density <= 0.0f) {
            density = 1.0f;
        }
        float l = 0f, t = 0f, r = 0f, b = 0f;
        View decor = getWindow() != null ? getWindow().getDecorView() : null;
        WindowInsets insets = decor != null ? decor.getRootWindowInsets() : null;
        if (insets != null) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                DisplayCutout cutout = insets.getDisplayCutout();
                if (cutout != null) {
                    l = Math.max(l, cutout.getSafeInsetLeft());
                    t = Math.max(t, cutout.getSafeInsetTop());
                    r = Math.max(r, cutout.getSafeInsetRight());
                    b = Math.max(b, cutout.getSafeInsetBottom());
                }
            }
        }
        return new float[] { l / density, t / density, r / density, b / density };
    }

    public float getImeHeightDp() {
        float density = getResources().getDisplayMetrics().density;
        if (density <= 0.0f) {
            density = 1.0f;
        }
        float heightDp = 0.0f;
        View decor = getWindow() != null ? getWindow().getDecorView() : null;
        if (decor != null) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                WindowInsets insets = decor.getRootWindowInsets();
                if (insets != null) {
                    Insets ime = insets.getInsets(WindowInsets.Type.ime());
                    heightDp = Math.max(0, ime.bottom) / density;
                }
            } else {
                Rect r = new Rect();
                decor.getWindowVisibleDisplayFrame(r);
                int screenH = decor.getRootView().getHeight();
                int keypad = screenH - r.bottom;
                if (keypad > screenH * 0.15) {
                    heightDp = keypad / density;
                }
            }
        }
        if (lastImeHeightDp > 40.0f && heightDp <= 10.0f) {
            if (imeDesired) {
                inputBlurred.set(true);
                imeDesired = false;
            }
        }
        lastImeHeightDp = heightDp;
        return heightDp;
    }

    public boolean takeInputBlurred() {
        return inputBlurred.getAndSet(false);
    }

    public String takeImeEvents() {
        if (imeQueue.isEmpty()) {
            return "";
        }
        StringBuilder sb = new StringBuilder();
        String item;
        while ((item = imeQueue.poll()) != null) {
            if (sb.length() > 0) {
                sb.append('\u001E');
            }
            sb.append(item);
        }
        return sb.toString();
    }

    public void showKeyboard() {
        runOnUiThread(() -> {
            InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm == null) {
                return;
            }
            if (imeView == null) {
                View decor = getWindow() != null ? getWindow().getDecorView() : null;
                if (decor != null) {
                    imeDesired = true;
                    decor.setFocusableInTouchMode(true);
                    decor.requestFocus();
                    imm.showSoftInput(decor, InputMethodManager.SHOW_IMPLICIT);
                }
                return;
            }
            if (imeDesired && imeView.hasFocus() && lastImeHeightDp > 40.0f) {
                return;
            }
            imeDesired = true;
            imeView.resetComposition();
            imeView.requestFocus();
            if (!imm.showSoftInput(imeView, 0)) {
                imeView.postDelayed(() -> {
                    if (imeDesired && imeView != null) {
                        imeView.requestFocus();
                        imm.showSoftInput(imeView, 0);
                    }
                }, 80);
            }
        });
    }

    public void hideKeyboard() {
        runOnUiThread(() -> {
            imeDesired = false;
            InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
            View target = imeView != null ? imeView : (getWindow() != null ? getWindow().getDecorView() : null);
            if (imeView != null) {
                imeView.resetComposition();
            }
            if (imm != null && target != null && target.getWindowToken() != null) {
                imm.hideSoftInputFromWindow(target.getWindowToken(), 0);
            }
            if (imeView != null) {
                imeView.clearFocus();
            }
            if (target != null) {
                target.postDelayed(() -> {
                    if (!imeDesired) {
                        applyImmersiveMode();
                    }
                }, 220);
            }
        });
    }

    private static final class ImeBridgeView extends View {
        private final ConcurrentLinkedQueue<String> queue;
        private int composingLen = 0;

        ImeBridgeView(Context context, ConcurrentLinkedQueue<String> queue) {
            super(context);
            this.queue = queue;
            setFocusable(true);
            setFocusableInTouchMode(true);
            setClickable(false);
            setLongClickable(false);
            setAlpha(0.0f);
        }

        void resetComposition() {
            composingLen = 0;
        }

        @Override
        public boolean onCheckIsTextEditor() {
            return true;
        }

        @Override
        public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
            outAttrs.inputType = EditorInfo.TYPE_CLASS_TEXT | EditorInfo.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
            outAttrs.imeOptions = EditorInfo.IME_ACTION_DONE
                | EditorInfo.IME_FLAG_NO_EXTRACT_UI
                | EditorInfo.IME_FLAG_NO_FULLSCREEN;
            composingLen = 0;
            return new BaseInputConnection(this, false) {
                @Override
                public boolean commitText(CharSequence text, int newCursorPosition) {
                    if (composingLen > 0) {
                        queue.add("B:" + composingLen);
                        composingLen = 0;
                    }
                    if (text != null && text.length() > 0) {
                        String s = text.toString();
                        if ("\n".equals(s)) {
                            queue.add("E");
                        } else {
                            queue.add("T:" + s);
                        }
                    }
                    return true;
                }

                @Override
                public boolean setComposingText(CharSequence text, int newCursorPosition) {
                    if (composingLen > 0) {
                        queue.add("B:" + composingLen);
                        composingLen = 0;
                    }
                    if (text != null && text.length() > 0) {
                        String s = text.toString();
                        queue.add("T:" + s);
                        composingLen = s.codePointCount(0, s.length());
                    }
                    return true;
                }

                @Override
                public boolean finishComposingText() {
                    composingLen = 0;
                    return true;
                }

                @Override
                public boolean deleteSurroundingText(int beforeLength, int afterLength) {
                    if (composingLen > 0) {
                        composingLen = Math.max(0, composingLen - beforeLength);
                    }
                    if (beforeLength > 0) {
                        queue.add("B:" + beforeLength);
                    }
                    return true;
                }

                @Override
                public boolean performEditorAction(int actionCode) {
                    composingLen = 0;
                    queue.add("E");
                    return true;
                }

                @Override
                public boolean sendKeyEvent(KeyEvent event) {
                    if (event == null) {
                        return false;
                    }
                    if (event.getAction() == KeyEvent.ACTION_DOWN) {
                        int code = event.getKeyCode();
                        if (code == KeyEvent.KEYCODE_DEL) {
                            if (composingLen > 0) {
                                composingLen--;
                            }
                            queue.add("B:1");
                            return true;
                        } else if (code == KeyEvent.KEYCODE_ENTER || code == KeyEvent.KEYCODE_NUMPAD_ENTER) {
                            composingLen = 0;
                            queue.add("E");
                            return true;
                        } else if (code == KeyEvent.KEYCODE_TAB) {
                            queue.add("K:tab");
                            return true;
                        } else if (code == KeyEvent.KEYCODE_DPAD_LEFT) {
                            queue.add("K:left");
                            return true;
                        } else if (code == KeyEvent.KEYCODE_DPAD_RIGHT) {
                            queue.add("K:right");
                            return true;
                        } else if (code == KeyEvent.KEYCODE_DPAD_UP) {
                            queue.add("K:up");
                            return true;
                        } else if (code == KeyEvent.KEYCODE_DPAD_DOWN) {
                            queue.add("K:down");
                            return true;
                        } else if (code == KeyEvent.KEYCODE_ESCAPE) {
                            queue.add("K:esc");
                            return true;
                        }
                        int ch = event.getUnicodeChar();
                        if (ch >= 0x20) {
                            queue.add("T:" + new String(Character.toChars(ch)));
                            return true;
                        }
                    }
                    return true;
                }
            };
        }
    }

    public void setOrientationMode(int mode) {
        runOnUiThread(() -> {
            int orientation;
            if (mode == 1) {
                orientation = ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE;
            } else if (mode == 2) {
                orientation = ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT;
            } else {
                orientation = ActivityInfo.SCREEN_ORIENTATION_FULL_USER;
            }
            setRequestedOrientation(orientation);
        });
    }

    @SuppressWarnings("deprecation")
    public void performHaptic(int kind) {
        try {
            Vibrator vib = (Vibrator) getSystemService(Context.VIBRATOR_SERVICE);
            if (vib == null || !vib.hasVibrator()) {
                return;
            }
            long ms = (kind == 2) ? 30 : (kind == 1 ? 15 : 8);
            int amp = (kind == 2) ? 200 : (kind == 1 ? 120 : 60);
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                vib.vibrate(VibrationEffect.createOneShot(ms, amp));
            } else {
                vib.vibrate(ms);
            }
        } catch (Exception ignored) {
        }
    }

    public void clipboardSet(String text) {
        runOnUiThread(() -> {
            try {
                ClipboardManager cm = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
                if (cm != null) {
                    cm.setPrimaryClip(ClipData.newPlainText("Rustudio", text != null ? text : ""));
                }
            } catch (Exception ignored) {
            }
        });
    }

    public String clipboardGet() {
        AtomicReference<String> out = new AtomicReference<>(null);
        CountDownLatch latch = new CountDownLatch(1);
        runOnUiThread(() -> {
            try {
                ClipboardManager cm = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
                if (cm != null && cm.hasPrimaryClip()) {
                    ClipData clip = cm.getPrimaryClip();
                    if (clip != null && clip.getItemCount() > 0) {
                        CharSequence seq = clip.getItemAt(0).coerceToText(this);
                        if (seq != null) {
                            out.set(seq.toString());
                        }
                    }
                }
            } catch (Exception ignored) {
            } finally {
                latch.countDown();
            }
        });
        try {
            latch.await(1500, TimeUnit.MILLISECONDS);
        } catch (InterruptedException ignored) {
        }
        return out.get();
    }

    public boolean shareText(String title, String text) {
        runOnUiThread(() -> {
            try {
                Intent send = new Intent(Intent.ACTION_SEND);
                send.setType("text/plain");
                if (title != null && !title.isEmpty()) {
                    send.putExtra(Intent.EXTRA_SUBJECT, title);
                }
                send.putExtra(Intent.EXTRA_TEXT, text != null ? text : "");
                startActivity(Intent.createChooser(send, title != null && !title.isEmpty() ? title : "Share"));
            } catch (Exception e) {
                Log.w(TAG, "shareText failed", e);
            }
        });
        return true;
    }

    public void openUrl(String url) {
        if (url == null || url.isEmpty()) {
            return;
        }
        runOnUiThread(() -> {
            try {
                Intent view = new Intent(Intent.ACTION_VIEW, Uri.parse(url));
                view.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                startActivity(view);
            } catch (Exception e) {
                Log.w(TAG, "openUrl failed: " + url, e);
            }
        });
    }

    public boolean isLowMemory() {
        if (lowMemoryFlag.getAndSet(false)) {
            return true;
        }
        ActivityManager am = (ActivityManager) getSystemService(Context.ACTIVITY_SERVICE);
        if (am != null) {
            ActivityManager.MemoryInfo mi = new ActivityManager.MemoryInfo();
            am.getMemoryInfo(mi);
            return mi.lowMemory;
        }
        return false;
    }

    public int getAvailableMemoryMb() {
        ActivityManager am = (ActivityManager) getSystemService(Context.ACTIVITY_SERVICE);
        if (am != null) {
            ActivityManager.MemoryInfo mi = new ActivityManager.MemoryInfo();
            am.getMemoryInfo(mi);
            return (int) (mi.availMem / (1024L * 1024L));
        }
        return 0;
    }

    public String takePendingOpenPath() {
        return pendingOpenPath.getAndSet(null);
    }

    public void showAlert(String title, String body) {
        runOnUiThread(() -> {
            try {
                new AlertDialog.Builder(this)
                    .setTitle(title != null ? title : "Rustudio")
                    .setMessage(body != null ? body : "")
                    .setPositiveButton("OK", null)
                    .show();
            } catch (Exception e) {
                Log.w(TAG, "showAlert failed", e);
            }
        });
    }

    public String runFileDialog(int mode, String title, String defaultName, String extensionsCsv) {
        // Save mode (3): write directly into app-accessible Exports folder so
        // standard Rust filesystem writes succeed without content:// indirection.
        if (mode == 3) {
            File base = getExternalFilesDir("Exports");
            if (base == null) {
                base = new File(getFilesDir(), "exports");
            }
            if (!base.exists()) {
                base.mkdirs();
            }
            String safeName = (defaultName != null && !defaultName.isEmpty()) ? defaultName : "place.rbxl";
            return new File(base, safeName).getAbsolutePath();
        }
        // Open single (0), multiple (1) files, or folder (2) via Storage Access Framework.
        CountDownLatch latch;
        synchronized (fileDialogLock) {
            if (fileDialogLatch != null) {
                return null;
            }
            fileDialogResult = null;
            fileDialogLatch = new CountDownLatch(1);
            latch = fileDialogLatch;
        }

        runOnUiThread(() -> {
            try {
                if (mode == 2) {
                    Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
                    intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
                    startActivityForResult(intent, REQ_FOLDER_DIALOG);
                } else {
                    Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
                    intent.addCategory(Intent.CATEGORY_OPENABLE);
                    intent.setType("*/*");
                    if (mode == 1) {
                        intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
                    }
                    startActivityForResult(intent, REQ_FILE_DIALOG);
                }
            } catch (Exception e) {
                Log.w(TAG, "Failed to launch SAF picker", e);
                finishFileDialog(null);
            }
        });

        try {
            latch.await();
        } catch (InterruptedException ignored) {
            finishFileDialog(null);
        }
        return fileDialogResult;
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode == REQ_FOLDER_DIALOG) {
            if (resultCode != RESULT_OK || data == null || data.getData() == null) {
                finishFileDialog(null);
                return;
            }
            final Uri treeUri = data.getData();
            new Thread(() -> {
                String copied = copyTreeUriToImports(treeUri);
                finishFileDialog(copied);
            }, "saf-folder-copy").start();
            return;
        }
        if (requestCode == REQ_FILE_DIALOG) {
            if (resultCode != RESULT_OK || data == null) {
                finishFileDialog(null);
                return;
            }
            List<String> paths = new ArrayList<>();
            ClipData clip = data.getClipData();
            if (clip != null) {
                for (int i = 0; i < clip.getItemCount(); i++) {
                    Uri u = clip.getItemAt(i).getUri();
                    String p = copyUriToImports(u);
                    if (p != null) {
                        paths.add(p);
                    }
                }
            } else if (data.getData() != null) {
                String p = copyUriToImports(data.getData());
                if (p != null) {
                    paths.add(p);
                }
            }
            if (paths.isEmpty()) {
                finishFileDialog(null);
            } else {
                StringBuilder sb = new StringBuilder();
                for (int i = 0; i < paths.size(); i++) {
                    if (i > 0) sb.append('\n');
                    sb.append(paths.get(i));
                }
                finishFileDialog(sb.toString());
            }
            return;
        }
        super.onActivityResult(requestCode, resultCode, data);
    }

    private void finishFileDialog(String result) {
        synchronized (fileDialogLock) {
            fileDialogResult = result;
            if (fileDialogLatch != null) {
                fileDialogLatch.countDown();
                fileDialogLatch = null;
            }
        }
    }

    private String copyTreeUriToImports(Uri treeUri) {
        try {
            String rootDocId = DocumentsContract.getTreeDocumentId(treeUri);
            String folderName = rootDocId;
            int slash = Math.max(folderName.lastIndexOf('/'), folderName.lastIndexOf(':'));
            if (slash >= 0 && slash + 1 < folderName.length()) {
                folderName = folderName.substring(slash + 1);
            }
            folderName = folderName.replaceAll("[^A-Za-z0-9._-]", "_");
            if (folderName.isEmpty()) {
                folderName = "folder_" + System.currentTimeMillis();
            }
            File base = new File(getFilesDir(), "imports/folders/" + folderName);
            deleteRecursive(base);
            if (!base.exists() && !base.mkdirs()) {
                return null;
            }
            copyDocTreeNode(treeUri, rootDocId, base, 0);
            return base.getAbsolutePath();
        } catch (Exception e) {
            Log.e(TAG, "Failed to copy SAF folder " + treeUri, e);
            return null;
        }
    }

    private void copyDocTreeNode(Uri treeUri, String parentDocId, File dstDir, int depth) {
        if (depth > 16) {
            return;
        }
        Uri childrenUri = DocumentsContract.buildChildDocumentsUriUsingTree(treeUri, parentDocId);
        String[] proj = new String[] {
            DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE
        };
        try (Cursor c = getContentResolver().query(childrenUri, proj, null, null, null)) {
            if (c == null) {
                return;
            }
            while (c.moveToNext()) {
                String docId = c.getString(0);
                String name = c.getString(1);
                String mime = c.getString(2);
                if (name == null || name.isEmpty() || ".git".equals(name)) {
                    continue;
                }
                name = name.replace('/', '_').replace('\\', '_');
                if (DocumentsContract.Document.MIME_TYPE_DIR.equals(mime)) {
                    File sub = new File(dstDir, name);
                    if (!sub.exists()) {
                        sub.mkdirs();
                    }
                    copyDocTreeNode(treeUri, docId, sub, depth + 1);
                } else {
                    Uri docUri = DocumentsContract.buildDocumentUriUsingTree(treeUri, docId);
                    File dst = new File(dstDir, name);
                    try (InputStream in = getContentResolver().openInputStream(docUri);
                         OutputStream out = new FileOutputStream(dst)) {
                        if (in != null) {
                            byte[] buf = new byte[65536];
                            int n;
                            while ((n = in.read(buf)) > 0) {
                                out.write(buf, 0, n);
                            }
                        }
                    } catch (Exception e) {
                        Log.w(TAG, "Skipped file in SAF folder: " + name, e);
                    }
                }
            }
        } catch (Exception e) {
            Log.w(TAG, "Query failed for SAF folder node: " + parentDocId, e);
        }
    }

    private static void deleteRecursive(File f) {
        if (f == null || !f.exists()) {
            return;
        }
        if (f.isDirectory()) {
            File[] kids = f.listFiles();
            if (kids != null) {
                for (File k : kids) {
                    deleteRecursive(k);
                }
            }
        }
        f.delete();
    }

    private String copyUriToImports(Uri uri) {
        if (uri == null) {
            return null;
        }
        String name = queryDisplayName(uri);
        if (name == null || name.isEmpty()) {
            name = "imported_" + System.currentTimeMillis();
        }
        name = name.replace('/', '_').replace('\\', '_');
        File importsDir = new File(getFilesDir(), "imports");
        if (!importsDir.exists()) {
            importsDir.mkdirs();
        }
        File dst = new File(importsDir, name);
        try (InputStream in = getContentResolver().openInputStream(uri);
             OutputStream out = new FileOutputStream(dst)) {
            if (in == null) {
                return null;
            }
            byte[] buf = new byte[65536];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
            return dst.getAbsolutePath();
        } catch (Exception e) {
            Log.e(TAG, "Failed to copy URI " + uri, e);
            return null;
        }
    }

    private String queryDisplayName(Uri uri) {
        try (Cursor c = getContentResolver().query(uri, new String[] { OpenableColumns.DISPLAY_NAME }, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                int idx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                if (idx >= 0) {
                    return c.getString(idx);
                }
            }
        } catch (Exception ignored) {
        }
        return uri.getLastPathSegment();
    }

    public boolean isTestLoop() {
        return isTestLoopLaunch;
    }

    public float getSmallestScreenWidthDp() {
        android.content.res.Configuration cfg = getResources().getConfiguration();
        if (cfg != null
                && cfg.smallestScreenWidthDp != android.content.res.Configuration.SMALLEST_SCREEN_WIDTH_DP_UNDEFINED
                && cfg.smallestScreenWidthDp > 0) {
            return (float) cfg.smallestScreenWidthDp;
        }
        DisplayMetrics dm = getResources().getDisplayMetrics();
        float density = dm.density > 0.0f ? dm.density : 1.0f;
        return Math.min(dm.widthPixels, dm.heightPixels) / density;
    }

    public int getTestLoopScenario() {
        return testLoopScenario;
    }

    public void finishCleanly() {
        runOnUiThread(this::finish);
    }

    public String getExternalLogsDir() {
        File dir = getExternalFilesDir("Logs");
        if (dir == null) {
            dir = new File(getFilesDir(), "logs");
        }
        if (!dir.exists()) {
            dir.mkdirs();
        }
        return dir.getAbsolutePath();
    }

    public String getDeviceModelTag() {
        String model = Build.MODEL != null ? Build.MODEL : "android";
        return model.replaceAll("[^A-Za-z0-9_-]", "_");
    }

    @SuppressWarnings("deprecation")
    public String getDeviceInfo() {
        DisplayMetrics dm = getResources().getDisplayMetrics();
        int widthPx = dm.widthPixels;
        int heightPx = dm.heightPixels;
        int dpi = dm.densityDpi;
        float refreshHz = 60.0f;
        try {
            Display d = (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R)
                ? getDisplay()
                : getWindowManager().getDefaultDisplay();
            if (d != null) {
                refreshHz = d.getRefreshRate();
            }
        } catch (Exception ignored) {
        }
        long totalMb = 0;
        long availMb = 0;
        ActivityManager am = (ActivityManager) getSystemService(Context.ACTIVITY_SERVICE);
        if (am != null) {
            ActivityManager.MemoryInfo mi = new ActivityManager.MemoryInfo();
            am.getMemoryInfo(mi);
            totalMb = mi.totalMem / (1024L * 1024L);
            availMb = mi.availMem / (1024L * 1024L);
        }
        String soc = "unknown";
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            if (Build.SOC_MODEL != null && !Build.SOC_MODEL.isEmpty()) {
                soc = Build.SOC_MODEL;
            }
        }
        String abi = (Build.SUPPORTED_ABIS != null && Build.SUPPORTED_ABIS.length > 0)
            ? Build.SUPPORTED_ABIS[0]
            : "unknown";
        int cores = Runtime.getRuntime().availableProcessors();
        return "mfr=" + Build.MANUFACTURER
            + " model=" + Build.MODEL
            + " dev=" + Build.DEVICE
            + " hw=" + Build.HARDWARE
            + " soc=" + soc
            + " api=" + Build.VERSION.SDK_INT
            + " rel=" + Build.VERSION.RELEASE
            + " abi=" + abi
            + " screen=" + widthPx + "x" + heightPx + "@" + Math.round(refreshHz) + "Hz"
            + " dpi=" + dpi
            + " ram=" + totalMb + "MiB"
            + " avail=" + availMb + "MiB"
            + " cores=" + cores;
    }

    public long getAppVersionCode() {
        try {
            PackageInfo pi = getPackageManager().getPackageInfo(getPackageName(), 0);
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                return pi.getLongVersionCode();
            }
            @SuppressWarnings("deprecation")
            long code = pi.versionCode;
            return code;
        } catch (Exception e) {
            return 0L;
        }
    }

    public String getPrimaryAbi() {
        if (Build.SUPPORTED_ABIS != null && Build.SUPPORTED_ABIS.length > 0) {
            return Build.SUPPORTED_ABIS[0];
        }
        return "arm64-v8a";
    }

    public boolean canInstallPackages() {
        try {
            return getPackageManager().canRequestPackageInstalls();
        } catch (Exception e) {
            return false;
        }
    }

    public String installApk(String apkPath) {
        if (apkPath == null || apkPath.isEmpty()) {
            return "ERR:empty apk path";
        }
        File f = new File(apkPath);
        if (!f.isFile() || f.length() <= 0) {
            return "ERR:downloaded APK file is missing";
        }
        try {
            if (!getPackageManager().canRequestPackageInstalls()) {
                runOnUiThread(() -> {
                    try {
                        Intent intent = new Intent(
                            Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                            Uri.parse("package:" + getPackageName())
                        );
                        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                        startActivity(intent);
                    } catch (Exception e) {
                        Log.w(TAG, "Failed to open unknown app sources settings", e);
                    }
                });
                return "PERMISSION_REQUIRED";
            }
            PackageInstaller installer = getPackageManager().getPackageInstaller();
            PackageInstaller.SessionParams params =
                new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
            params.setAppPackageName(getPackageName());
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                params.setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED);
            }
            int sessionId = installer.createSession(params);
            try (PackageInstaller.Session session = installer.openSession(sessionId)) {
                try (InputStream in = new FileInputStream(f);
                     OutputStream out = session.openWrite("rustudio-update.apk", 0, f.length())) {
                    byte[] buf = new byte[65536];
                    int n;
                    while ((n = in.read(buf)) > 0) {
                        out.write(buf, 0, n);
                    }
                    session.fsync(out);
                }
                Intent callbackIntent = new Intent(this, RustudioActivity.class);
                callbackIntent.setAction(ACTION_INSTALL_STATUS);
                int flags = PendingIntent.FLAG_UPDATE_CURRENT;
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    flags |= PendingIntent.FLAG_MUTABLE;
                }
                PendingIntent pi = PendingIntent.getActivity(this, sessionId, callbackIntent, flags);
                session.commit(pi.getIntentSender());
            }
            return "OK";
        } catch (Exception e) {
            Log.e(TAG, "installApk failed", e);
            return "ERR:" + e.getMessage();
        }
    }
}
