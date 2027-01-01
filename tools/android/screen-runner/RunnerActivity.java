package org.hitode.runner;

import android.app.Activity;
import android.app.AlertDialog;
import android.graphics.Color;
import android.graphics.Typeface;
import android.os.Bundle;
import android.util.Log;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import java.util.Arrays;
import java.util.Locale;

/** The window of a game run by the library tools/dev.py copied into this app's files. */
public final class RunnerActivity extends Activity implements SurfaceHolder.Callback {
    private static final long HUD_MS = 500;
    private SurfaceView surface;
    private TextView hud;
    private AlertDialog dialog;
    private String[] shown;
    // A configuration change replaces the window, not the running session.
    private static boolean started;
    private final Runnable refreshHud = this::refresh;

    private static native String nativeStart(android.content.Context context, String[] arguments, String files,
            Surface surface, int width, int height, float density);
    private static native void nativeSurface(Surface surface, int width, int height);
    private static native void nativeTouch(int pointer, int action, float x, float y, float radius);
    private static native void nativeKey(int code, boolean down);
    private static native void nativeActive(boolean active);
    /** Milliseconds between the presents of the last second. */
    private static native float[] nativeFrames();
    /** The guest dialog's window and title, then a window and text per control, or null. */
    private static native String[] nativeDialog();
    /** Presses the button with this window, or closes the dialog given its own. */
    private static native void nativeAnswer(long window);
    /** Why the game ended, or null while it runs. */
    private static native String nativeEnded();

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        System.load(getFilesDir() + "/libadv_run_screen.so");
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        surface = new SurfaceView(this);
        surface.getHolder().addCallback(this);
        surface.setOnTouchListener((view, event) -> touch(event));
        hud = new TextView(this);
        hud.setTypeface(Typeface.MONOSPACE);
        hud.setTextColor(Color.WHITE);
        hud.setBackgroundColor(0xb0202020);
        hud.setPadding(24, 12, 24, 12);
        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(Color.BLACK);
        root.addView(surface);
        root.addView(hud, new FrameLayout.LayoutParams(FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.TOP | Gravity.START));
        root.setSystemUiVisibility(View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY | View.SYSTEM_UI_FLAG_FULLSCREEN
                | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN);
        setContentView(root);
        hud.post(refreshHud);
    }

    private void endSession() {
        finishAndRemoveTask();
        // Each deployment loads a different library at the same path. A cached
        // process would keep both the old library and its debugger socket.
        android.os.Process.killProcess(android.os.Process.myPid());
    }

    @Override
    protected void onDestroy() {
        hud.removeCallbacks(refreshHud);
        if (dialog != null) dialog.dismiss();
        super.onDestroy();
    }

    private void refresh() {
        String ended = started ? nativeEnded() : null;
        if (ended != null) {
            Log.i("adv-run", "ended: " + ended);
            endSession();
            return;
        }
        showDialog(started ? nativeDialog() : null);
        float[] frames = started ? nativeFrames() : new float[0];
        if (frames.length == 0) {
            hud.setText("- fps");
        } else {
            float sum = 0;
            for (float frame : frames) sum += frame;
            float mean = sum / frames.length;
            Arrays.sort(frames);
            float p99 = frames[Math.min(frames.length - 1, frames.length * 99 / 100)];
            hud.setText(String.format(Locale.ROOT, "%5.1f fps\n%5.1f ms\n%5.1f p99", 1000 / mean, mean, p99));
        }
        hud.postDelayed(refreshHud, HUD_MS);
    }

    /** Mirrors the front guest dialog; its buttons answer the guest. */
    private void showDialog(String[] guest) {
        if (Arrays.equals(guest, shown)) return;
        shown = guest;
        if (dialog != null) dialog.dismiss();
        dialog = null;
        if (guest == null) return;
        Log.i("adv-run", "guest dialog: " + String.join(" | ", guest));
        LinearLayout controls = new LinearLayout(this);
        controls.setOrientation(LinearLayout.VERTICAL);
        controls.setPadding(48, 24, 48, 24);
        for (int n = 2; n + 1 < guest.length; n += 2) {
            TextView control = guest[n].isEmpty() ? new TextView(this) : new Button(this);
            control.setText(guest[n + 1]);
            if (!guest[n].isEmpty()) {
                long window = Long.parseLong(guest[n]);
                control.setOnClickListener(view -> nativeAnswer(window));
            }
            controls.addView(control);
        }
        ScrollView scroll = new ScrollView(this);
        scroll.addView(controls);
        long window = Long.parseLong(guest[0]);
        dialog = new AlertDialog.Builder(this).setTitle(guest[1]).setView(scroll).setCancelable(false)
                .setNegativeButton("\u2715", null).create();
        dialog.show();
        // The guest decides whether the dialog closes, so the button must not dismiss it.
        dialog.getButton(AlertDialog.BUTTON_NEGATIVE).setOnClickListener(view -> nativeAnswer(window));
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {}

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        if (started) {
            nativeSurface(holder.getSurface(), width, height);
            return;
        }
        String error = nativeStart(getApplicationContext(), getIntent().getStringArrayExtra("arguments"), getFilesDir().getPath(),
                holder.getSurface(), width, height, getResources().getDisplayMetrics().density);
        if (error != null) {
            Log.e("adv-run", error);
            endSession();
            return;
        }
        started = true;
        nativeActive(true);
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        if (started) nativeSurface(null, 0, 0);
    }

    private boolean touch(MotionEvent event) {
        if (!started) return true;
        float density = getResources().getDisplayMetrics().density;
        int action = event.getActionMasked();
        int only = action == MotionEvent.ACTION_POINTER_DOWN || action == MotionEvent.ACTION_POINTER_UP
                ? event.getActionIndex() : -1;
        if (action == MotionEvent.ACTION_POINTER_DOWN) action = MotionEvent.ACTION_DOWN;
        if (action == MotionEvent.ACTION_POINTER_UP) action = MotionEvent.ACTION_UP;
        for (int n = 0; n < event.getPointerCount(); n++) {
            if (only < 0 || only == n) {
                nativeTouch(event.getPointerId(n), action, event.getX(n), event.getY(n),
                        event.getTouchMajor(n) / 2 / density);
            }
        }
        return true;
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        int code = event.getKeyCode();
        if (!started || event.isSystem()) return super.dispatchKeyEvent(event);
        nativeKey(code, event.getAction() == KeyEvent.ACTION_DOWN);
        return true;
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (started) nativeActive(true);
    }

    @Override
    protected void onPause() {
        if (started) nativeActive(false);
        super.onPause();
    }
}
