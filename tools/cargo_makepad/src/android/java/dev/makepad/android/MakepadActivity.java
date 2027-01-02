package dev.makepad.android;

import android.app.Activity;
import android.app.ActivityManager;
import android.app.UiModeManager;
import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothDevice;
import android.bluetooth.BluetoothManager;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ComponentCallbacks2;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.content.res.ColorStateList;
import android.Manifest;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Insets;
import android.graphics.Paint;
import android.graphics.Rect;
import android.graphics.Typeface;
import android.graphics.drawable.ColorDrawable;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.GradientDrawable;
import android.hardware.input.InputManager;
import android.location.Location;
import android.location.LocationListener;
import android.location.LocationManager;
import android.media.AudioDeviceInfo;
import android.media.AudioManager;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.media.MediaFormat;
import android.media.midi.MidiDevice;
import android.media.midi.MidiDeviceInfo;
import android.media.midi.MidiManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.SystemClock;
import android.util.DisplayMetrics;
import android.util.Log;
import android.util.TypedValue;
import android.view.ActionMode;
import android.view.Display;
import android.view.Gravity;
import android.view.InputDevice;
import android.view.Menu;
import android.view.MenuItem;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.PixelCopy;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewConfiguration;
import android.view.ViewGroup;
import android.view.ViewTreeObserver;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.WindowManager.LayoutParams;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.ExtractedText;
import android.view.inputmethod.ExtractedTextRequest;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.text.Editable;
import android.text.InputType;
import android.text.Layout;
import android.text.Selection;
import android.text.SpannableString;
import android.text.SpannableStringBuilder;
import android.text.Spanned;
import android.text.style.ReplacementSpan;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.PopupWindow;
import android.widget.ProgressBar;
import android.widget.ScrollView;
import android.widget.TextView;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;

import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Set;
import java.util.concurrent.CompletableFuture;

// note: //% is a special miniquad's pre-processor for plugins
// when there are no plugins - //% whatever will be replaced to an empty string
// before compiling

//% IMPORTS

class MakepadImeInsets {
    private static final int MIN_KEYBOARD_HEIGHT_DP = 80;

    // True while a soft-keyboard (IME) show/hide animation is running. While an
    // animation is in flight the per-frame WindowInsetsAnimation callback
    // (onProgress/onEnd) is the authoritative inset source; the layout-driven
    // fallbacks (onApplyWindowInsets, onGlobalLayout) observe a contradictory
    // mix of target and stale insets mid-animation, so they defer to it.
    static boolean imeAnimationInProgress = false;

    // Set by MakepadLegacyImeProbe, which only runs below API 30.
    static Rect legacyImeProbeFrame = null;

    private static int keyboardThresholdPx(View view) {
        return Math.max(1, (int) (view.getResources().getDisplayMetrics().density * MIN_KEYBOARD_HEIGHT_DP));
    }

    private static int rootHeightPx(View view) {
        View root = view.getRootView();
        return root == null ? 0 : root.getHeight();
    }

    // Distance in pixels from the bottom edge of the render surface up to the
    // bottom edge of the window. Zero when the window is edge-to-edge; equal to
    // the navigation-bar height when it is not (the framework then lays the
    // surface out above the navigation bar). The IME and visible-frame
    // measurements below are relative to the window bottom, so this gap must be
    // subtracted to get the IME's overlap with the surface itself.
    private static int surfaceBottomGapPx(View view) {
        View root = view.getRootView();
        if (root == null || root.getHeight() <= 0 || view.getHeight() <= 0) {
            return 0;
        }
        int[] loc = new int[2];
        view.getLocationInWindow(loc);
        int surfaceBottom = loc[1] + view.getHeight();
        return Math.max(0, root.getHeight() - surfaceBottom);
    }

    private static int clampToRootHeight(View view, int overlap) {
        int rootHeight = rootHeightPx(view);
        if (rootHeight <= 0 || overlap <= 0) {
            return 0;
        }
        return Math.min(overlap, rootHeight);
    }

    private static boolean isNearFullHeightOverlap(View view, int overlap) {
        int rootHeight = rootHeightPx(view);
        return rootHeight > 0 && rootHeight - overlap <= keyboardThresholdPx(view);
    }

    private static int visibleFrameBottomOverlapPx(View view) {
        Rect visibleFrame = new Rect();
        if (Build.VERSION.SDK_INT < 30 && legacyImeProbeFrame != null) {
            visibleFrame.set(legacyImeProbeFrame);
        } else {
            view.getWindowVisibleDisplayFrame(visibleFrame);
        }

        View root = view.getRootView();
        if (root == null || root.getHeight() <= 0) {
            return 0;
        }

        int[] rootLocation = new int[2];
        root.getLocationOnScreen(rootLocation);
        if (visibleFrame.isEmpty() || visibleFrame.bottom <= rootLocation[1]) {
            return 0;
        }

        int rootBottomOnScreen = rootLocation[1] + root.getHeight();
        // visibleFrame.bottom is relative to the window; subtract the gap below
        // the surface so the fallback also measures overlap with the surface.
        return Math.max(0, rootBottomOnScreen - visibleFrame.bottom - surfaceBottomGapPx(view));
    }

    static int bottomOverlapPx(View view, WindowInsets insets) {
        int imeBottom = 0;
        if (Build.VERSION.SDK_INT >= 30 && insets != null) {
            Insets imeInsets = insets.getInsets(WindowInsets.Type.ime());
            // imeInsets.bottom is measured from the window bottom; subtract the
            // gap below the surface so only the IME's overlap with the surface
            // shifts content (a non-edge-to-edge window would otherwise
            // over-shift the content by the navigation-bar height).
            int imeOverlap = Math.max(0, imeInsets.bottom - surfaceBottomGapPx(view));
            imeBottom = clampToRootHeight(view, imeOverlap);
        }

        if (imeBottom > 0 && !isNearFullHeightOverlap(view, imeBottom)) {
            return imeBottom;
        }

        // Fallback for Android/OEM paths where Type.ime().bottom reports 0,
        // most commonly landscape keyboards. Using only the bottom edge avoids
        // counting status-bar differences at the top of the window.
        int fallback = visibleFrameBottomOverlapPx(view);
        if (fallback <= keyboardThresholdPx(view)) {
            return 0;
        }

        // A visible frame that is basically empty is not a keyboard measurement;
        // it is a transient/invalid layout result. Do not turn it into a
        // near-full-screen IME height.
        if (isNearFullHeightOverlap(view, fallback)) {
            return 0;
        }
        return clampToRootHeight(view, fallback);
    }

    // Whether the IME should be reported as "open" to native code.
    //
    // This must reflect the *target* (settled) IME visibility, not the
    // per-frame animated inset. During a show animation onProgress() delivers
    // insets whose IME height ramps up from 0, and at height 0 those animated
    // insets report isVisible(ime)==false — treating that first frame as
    // "closed" makes showing the keyboard look like an instant dismissal (and
    // the native side then actually hides it). getRootWindowInsets() reflects
    // the requested IME visibility and stays stable for the whole animation,
    // so it is the authoritative source for the open/closed flag; the
    // per-frame bottomOverlap height still drives the content-shift animation.
    static boolean isVisible(View view, int bottomOverlapPx) {
        if (Build.VERSION.SDK_INT >= 30 && view != null) {
            WindowInsets root = view.getRootWindowInsets();
            if (root != null && root.isVisible(WindowInsets.Type.ime())) {
                // Target is "shown": open for the whole show animation, even
                // while the animated height is still ramping up from 0.
                return true;
            }
        }
        // Target is "hidden" (or pre-API-30): still open while the IME
        // occupies space, so a hide animation reports open until it finishes
        // collapsing and then closed.
        return bottomOverlapPx > 0;
    }

    static void report(View view, WindowInsets insets, String src) {
        // While an IME animation is running, only the per-frame
        // WindowInsetsAnimation callback (onProgress/onEnd) is authoritative.
        // The layout-driven fallbacks (onApplyWindowInsets, onGlobalLayout) see
        // contradictory insets mid-animation and would fight the animation
        // callback, so they defer to it.
        if (imeAnimationInProgress
                && (src.equals("onApplyWindowInsets") || src.equals("onGlobalLayout"))) {
            return;
        }
        int bottomOverlap = bottomOverlapPx(view, insets);
        boolean visible = isVisible(view, bottomOverlap);
        MakepadNative.surfaceOnResizeTextIME(bottomOverlap, visible);
    }
}

// An invisible, untouchable ADJUST_RESIZE popup. Below API 30 its visible frame does shrink
// for the IME, unlike our own window's, so it tells us how much the keyboard covers.
class MakepadLegacyImeProbe implements ViewTreeObserver.OnGlobalLayoutListener {
    private final View surface;
    private final View probe;
    private final PopupWindow popup;

    @SuppressWarnings("deprecation")
    MakepadLegacyImeProbe(Context context, View surface) {
        this.surface = surface;
        probe = new View(context);
        popup = new PopupWindow(probe, 0, ViewGroup.LayoutParams.MATCH_PARENT, false);
        popup.setSoftInputMode(LayoutParams.SOFT_INPUT_ADJUST_RESIZE | LayoutParams.SOFT_INPUT_STATE_UNCHANGED);
        popup.setInputMethodMode(PopupWindow.INPUT_METHOD_NEEDED);
        popup.setTouchable(false);
        popup.setBackgroundDrawable(new ColorDrawable(Color.TRANSPARENT));
        probe.getViewTreeObserver().addOnGlobalLayoutListener(this);
    }

    void show(View anchor) {
        anchor.post(() -> {
            if (!popup.isShowing() && anchor.getWindowToken() != null) {
                popup.showAtLocation(anchor, Gravity.NO_GRAVITY, 0, 0);
            }
        });
    }

    void dismiss() {
        probe.getViewTreeObserver().removeOnGlobalLayoutListener(this);
        popup.dismiss();
        MakepadImeInsets.legacyImeProbeFrame = null;
    }

    @Override
    public void onGlobalLayout() {
        Rect frame = new Rect();
        probe.getWindowVisibleDisplayFrame(frame);
        MakepadImeInsets.legacyImeProbeFrame = frame;
        MakepadImeInsets.report(surface, null, "legacyImeProbe");
    }
}

class MakepadSystemInsets {
    final float top;
    final float right;
    final float bottom;
    final float left;

    private MakepadSystemInsets(float top, float right, float bottom, float left) {
        this.top = top;
        this.right = right;
        this.bottom = bottom;
        this.left = left;
    }

    // Computes the safe-area insets the render surface actually needs.
    //
    // The system-bar + display-cutout insets describe bands at the *window*
    // edges. When the window is not edge-to-edge (the default below Android 15
    // / API 35, where targetSdk-35+ edge-to-edge enforcement does not apply),
    // the framework already lays our content out *inside* the system bars, so
    // the surface does not overlap them at all. Reporting the raw window-edge
    // insets there would pad the content twice — once by the OS, once by
    // Makepad — leaving an oversized gap. To stay correct in both regimes we
    // report only the part of each bar band that actually overlaps the
    // surface's on-screen rectangle (the same overlap approach used for the
    // IME inset). Edge-to-edge: overlap == full bar size. Content inside the
    // bars: overlap == 0.
    @SuppressWarnings("deprecation")
    static MakepadSystemInsets from(View view, WindowInsets insets, float density) {
        if (insets == null || view == null || density <= 0.0f) {
            return new MakepadSystemInsets(0, 0, 0, 0);
        }

        // Raw system-bar + display-cutout insets, in pixels, at the window edges.
        int barTop, barRight, barBottom, barLeft;
        if (Build.VERSION.SDK_INT >= 30) {
            Insets bars = insets.getInsets(
                WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout()
            );
            barTop = bars.top;
            barRight = bars.right;
            barBottom = bars.bottom;
            barLeft = bars.left;
        } else {
            barTop = insets.getSystemWindowInsetTop();
            barRight = insets.getSystemWindowInsetRight();
            barBottom = insets.getSystemWindowInsetBottom();
            barLeft = insets.getSystemWindowInsetLeft();
        }

        View root = view.getRootView();
        if (root == null || root.getWidth() <= 0 || root.getHeight() <= 0) {
            return new MakepadSystemInsets(0, 0, 0, 0);
        }
        int windowWidth = root.getWidth();
        int windowHeight = root.getHeight();

        // The surface rectangle in window coordinates (same space as the
        // system-bar insets above). An un-laid-out view yields a degenerate
        // rect, which the intersections below collapse to zero insets.
        int[] loc = new int[2];
        view.getLocationInWindow(loc);
        int surfaceLeft = loc[0];
        int surfaceTop = loc[1];
        int surfaceRight = surfaceLeft + view.getWidth();
        int surfaceBottom = surfaceTop + view.getHeight();

        // Intersection length of each window-edge bar band with the surface.
        int top = Math.max(0,
            Math.min(barTop, surfaceBottom) - Math.max(0, surfaceTop));
        int left = Math.max(0,
            Math.min(barLeft, surfaceRight) - Math.max(0, surfaceLeft));
        int bottom = Math.max(0,
            Math.min(windowHeight, surfaceBottom) - Math.max(windowHeight - barBottom, surfaceTop));
        int right = Math.max(0,
            Math.min(windowWidth, surfaceRight) - Math.max(windowWidth - barRight, surfaceLeft));

        return new MakepadSystemInsets(
            top / density,
            right / density,
            bottom / density,
            left / density
        );
    }

    // Computes the safe-area (system-bar + display-cutout) insets and pushes
    // them to native code. Called from both ResizingLayout.onApplyWindowInsets
    // (the primary inset dispatch) and MakepadSurface.onGlobalLayout (a
    // per-layout fallback). The fallback is what makes the safe area correct
    // from launch: onApplyWindowInsets is not reliably dispatched with settled
    // system-bar insets on a cold start, so without the fallback the app
    // renders edge-to-edge (content under the status bar) until an IME show or
    // a rotation forces a fresh inset dispatch. The native side dedups
    // unchanged values, so calling this on every layout pass is cheap.
    static void report(View view, WindowInsets insets) {
        float density = view.getResources().getDisplayMetrics().density;
        MakepadSystemInsets i = MakepadSystemInsets.from(view, insets, density);
        MakepadNative.surfaceOnSafeAreaInsets(i.top, i.right, i.bottom, i.left);
    }
}

class MakepadSurface
    extends
        SurfaceView
    implements
        View.OnTouchListener,
        View.OnKeyListener,
        View.OnLongClickListener,
        ViewTreeObserver.OnGlobalLayoutListener,
        SurfaceHolder.Callback
{
    // IME InputConnection for handling composition text
    private MakepadInputConnection mInputConnection;
    private final MakepadA11yProvider a11yProvider;

    @Override
    public android.view.accessibility.AccessibilityNodeProvider getAccessibilityNodeProvider() {
        if (a11yProvider != null) a11yProvider.updateState();
        return a11yProvider;
    }

    @Override
    public boolean dispatchHoverEvent(MotionEvent event) {
        return a11yProvider.dispatchHoverEvent(event) || super.dispatchHoverEvent(event);
    }

    MakepadA11yProvider a11y() { return a11yProvider; }

    // Shared Editable buffer for IME - this is the source of truth for Java side
    private SpannableStringBuilder mEditable = new SpannableStringBuilder();

    // Keyboard configuration constants (must match Rust KeyboardType enum)
    static final int INPUT_MODE_TEXT = 0;
    static final int INPUT_MODE_ASCII = 1;
    static final int INPUT_MODE_URL = 2;
    static final int INPUT_MODE_NUMERIC = 3;
    static final int INPUT_MODE_TEL = 4;
    static final int INPUT_MODE_EMAIL = 5;
    static final int INPUT_MODE_DECIMAL = 6;
    static final int INPUT_MODE_SEARCH = 7;
    static final int INPUT_MODE_NONE = 8;

    // Autocapitalize constants (must match Rust Autocapitalize enum)
    static final int AUTOCAP_NONE = 0;
    static final int AUTOCAP_WORDS = 1;
    static final int AUTOCAP_SENTENCES = 2;
    static final int AUTOCAP_ALL = 3;

    // Autocorrect constants (must match Rust Autocorrect enum)
    static final int AUTOCORRECT_DEFAULT = 0;
    static final int AUTOCORRECT_YES = 1;
    static final int AUTOCORRECT_NO = 2;

    // Return key type constants (must match Rust ReturnKeyType enum)
    static final int RETURN_KEY_DEFAULT = 0;
    static final int RETURN_KEY_GO = 1;
    static final int RETURN_KEY_SEARCH = 2;
    static final int RETURN_KEY_SEND = 3;
    static final int RETURN_KEY_NEXT = 4;
    static final int RETURN_KEY_DONE = 5;
    static final int RETURN_KEY_NONE = 6;
    static final int RETURN_KEY_PREVIOUS = 7;

    // Keyboard configuration (set by Rust via configureKeyboard). No mode until a text field asks
    // for the keyboard: the IME then has no input connection and passes hardware keys on as they are.
    private int mInputMode = INPUT_MODE_NONE;
    private int mAutocapitalize = AUTOCAP_SENTENCES;
    private int mAutocorrect = AUTOCORRECT_DEFAULT;
    private int mReturnKeyType = RETURN_KEY_DEFAULT;
    private boolean mIsMultiline = true;
    private boolean mIsSecure = false;
    // Enter on a hardware keyboard submits a multiline field.
    private boolean mSubmitOnEnter = false;

    // Package-private getters for MakepadInputConnection to access shared state
    Editable getEditable() {
        return mEditable;
    }

    int getInputMode() {
        return mInputMode;
    }

    boolean isMultiline() {
        return mIsMultiline;
    }

    // Rust's copy of the text has a composition too. An IME also marks text it did not type (the
    // word at the caret, with setComposingRegion), which Rust is not told of.
    boolean mIsRustComposing = false;

    // The IME is composing text that Rust shows as a composition. Ending any other composing span
    // changes nothing in Rust, so sending it our copy of the text could undo an edit it just made.
    boolean isComposing() {
        return mIsRustComposing && BaseInputConnection.getComposingSpanStart(mEditable) >= 0;
    }

    static boolean isEnterKey(int keyCode) {
        return keyCode == KeyEvent.KEYCODE_ENTER || keyCode == KeyEvent.KEYCODE_NUMPAD_ENTER;
    }

    // Whether an Enter adds a line instead of submitting, as Rust's TextInput decides it: a soft
    // keyboard's Enter always does in a multiline field, which its user submits with a button.
    boolean addsLine(KeyEvent enter) {
        if (!mIsMultiline) {
            return false;
        }
        InputDevice device = enter.getDevice();
        boolean isPhysical = device != null && !device.isVirtual();
        boolean submits = enter.isCtrlPressed() || (mSubmitOnEnter && enter.hasNoModifiers());
        return !(isPhysical && submits);
    }

    // We took the Escape that is down now, so its repeats and its up are ours too.
    private boolean mHasTakenEscape = false;
    // The last submitting Enter that went to the IME, until it comes back in some form.
    private KeyEvent mSubmittingEnter = null;
    // An IME answers a key within milliseconds; a line break later than this is its own.
    private static final long SUBMITTING_ENTER_MS = 1000;

    // Hardware keys on their way to the IME.
    @Override
    public boolean onKeyPreIme(int keyCode, KeyEvent event) {
        boolean isDown = event.getAction() == KeyEvent.ACTION_DOWN;
        // An IME may hide itself on Escape and keep the key from the app. While it composes the
        // key is its own: it cancels the composition.
        if (keyCode == KeyEvent.KEYCODE_ESCAPE) {
            if (isDown && event.getRepeatCount() == 0) {
                mHasTakenEscape = !isComposing();
            }
            if (mHasTakenEscape) {
                return onKey(this, keyCode, event);
            }
        }
        // Some IMEs turn a hardware Enter into a line break, which no longer says what key it was.
        if (isDown && isEnterKey(keyCode)) {
            mSubmittingEnter = addsLine(event) ? null : event;
        }
        return super.onKeyPreIme(keyCode, event);
    }

    // The submitting Enter that a line break the IME commits now stands for, or null.
    KeyEvent takeSubmittingEnter() {
        KeyEvent enter = mSubmittingEnter;
        mSubmittingEnter = null;
        boolean isRecent = enter != null
            && SystemClock.uptimeMillis() - enter.getEventTime() < SUBMITTING_ENTER_MS;
        return isRecent ? enter : null;
    }

    // The X,Y coordinates and pointer ID of the most recent ACTION_DOWN touch.
    private float latestDownTouchX = Float.NaN;
    private float latestDownTouchY = Float.NaN;
    private int latestDownTouchPointerId = -1;

    // The X,Y coordinates and pointer ID of the most recent non-ACTION_DOWN touch event.
    private float latestTouchX = Float.NaN;
    private float latestTouchY = Float.NaN;
    private int latestTouchPointerId = -1;


    public MakepadSurface(Context context){
        super(context);
        a11yProvider = new MakepadA11yProvider(this);
        getHolder().addCallback(this);

        setFocusable(true);
        setFocusableInTouchMode(true);
        // Makepad draws its own focus. Android's default highlight would gray out the
        // whole surface whenever it gets focus outside touch mode.
        setDefaultFocusHighlightEnabled(false);
        requestFocus();
        setOnTouchListener(this);
        setOnKeyListener(this);
        setOnLongClickListener(this);
        // The view would vibrate for every long click, also one no widget answers: the app plays
        // its own feedback (`cx.haptic_feedback`) for those it does.
        setHapticFeedbackEnabled(false);

        Selection.setSelection(mEditable, 0, 0);
    }

    // The layout listener only while attached, since a recreated activity can keep using this
    // window; the accessibility provider likewise.
    @Override
    protected void onAttachedToWindow() {
        super.onAttachedToWindow();
        getViewTreeObserver().addOnGlobalLayoutListener(this);
        a11yProvider.attach();
    }

    @Override
    protected void onDetachedFromWindow() {
        a11yProvider.detach();
        getViewTreeObserver().removeOnGlobalLayoutListener(this);
        super.onDetachedFromWindow();
    }

    // The view whose surface the app draws to: only its own surface reaches the app, and only the
    // newest activity's view takes it over.
    static MakepadSurface sAppSurface;

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        Surface surface = holder.getSurface();
        //surface.setFrameRate(120f,0);
        if (getContext() == MakepadActivity.sCurrent) {
            sAppSurface = this;
            MakepadNative.surfaceOnSurfaceCreated(surface);
        }
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        Context context = getContext();
        if (context instanceof MakepadActivity) {
            MakepadActivity activity = (MakepadActivity) context;
            activity.nativeLayerSurfaceLost();
            if (activity.hasRecoverySnapshotAvailable()) {
                activity.setSurfaceCoverVisible(true);
            }
        }
        Surface surface = holder.getSurface();
        if (sAppSurface == this) {
            sAppSurface = null;
            MakepadNative.surfaceOnSurfaceDestroyed(surface);
        }
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder,
                               int format,
                               int width,
                               int height) {
        Surface surface = holder.getSurface();
        //surface.setFrameRate(120f,0);
        if (sAppSurface == this) {
            MakepadNative.surfaceOnSurfaceChanged(surface, width, height);
        }

    }

    @Override
    public boolean onTouch(View view, MotionEvent event) {
        // By default, we return false so that `onLongClick` will trigger.
        boolean retval = false;

        int actionMasked = event.getActionMasked();
        int index = event.getActionIndex();
        int pointerId = event.getPointerId(index);

        // Save the details of the latest touch-down event,
        // such that we can use them in the `onLongClick` method.
        if (actionMasked == MotionEvent.ACTION_DOWN) {
            latestDownTouchX = event.getX(index);
            latestDownTouchY = event.getY(index);
            latestDownTouchPointerId = pointerId;
            // Re-set the latestTouchX/Y values on each down-touch.
            latestTouchX = latestDownTouchX;
            latestTouchY = latestDownTouchY;
            latestTouchPointerId = -1;
        }
        else if (actionMasked == MotionEvent.ACTION_MOVE) {
            latestTouchX = event.getX(index);
            latestTouchY = event.getY(index);
            latestTouchPointerId = pointerId;
            if (pointerId == latestDownTouchPointerId) {
                if (isTouchBeyondSlopDistance(view)) {
                    retval = true;
                }
            }
        }

        // Every sample the input system batched into this move goes first
        // (a fling's velocity is read from all of them), then the event.
        if (actionMasked == MotionEvent.ACTION_MOVE) {
            int history = event.getHistorySize();
            for (int h = 0; h < history; h++) {
                long nanos = event.getHistoricalEventTime(h) * 1000000L;
                MakepadNative.surfaceOnTouchHistory(event, h, nanos);
            }
        }
        // (The build's SDK predates getEventTimeNanos: millisecond times.)
        long nanos = event.getEventTime() * 1000000L;
        MakepadNative.surfaceOnTouchNanos(event, nanos);
        return retval;
    }

    @Override
    public boolean onLongClick(View view) {
        long timeMillis = SystemClock.uptimeMillis();

        if (isTouchBeyondSlopDistance(view)) {
            return false;
        }

        // Here: a valid long click did occur, and we should send that event to makepad.

        // Use the latest touch coordinates if they're the same pointer ID as the initial down touch.
        if (latestTouchPointerId == latestDownTouchPointerId) {
            MakepadNative.surfaceOnLongClick(latestTouchX, latestTouchY, latestDownTouchPointerId, timeMillis);
        }
        // Otherwise, use the coordinates from the original down touch.
        else {
            MakepadNative.surfaceOnLongClick(latestDownTouchX, latestDownTouchY, latestDownTouchPointerId, timeMillis);
        }

        // The long click is handled: no click follows when the finger lifts.
        return true;
    }

    // Returns true if the distance from the latest touch event to the prior down-touch event
    // is greated than the touch slop distance.
    //
    // If true, this indicates that the touch event shouldn't be considered a press/tap,
    // and is likely a drag or swipe.
    private boolean isTouchBeyondSlopDistance(View view) {
        int touchSlop = ViewConfiguration.get(view.getContext()).getScaledTouchSlop();
        float deltaX = latestTouchX - latestDownTouchX;
        float deltaY = latestTouchY - latestDownTouchY;
        double dist = Math.sqrt((deltaX * deltaX) + (deltaY * deltaY));
        return dist > touchSlop;
    }

    @Override
    public void onGlobalLayout() {
        // Fallback path: the parent ResizingLayout's OnApplyWindowInsetsListener
        // is the primary source of IME inset updates (it fires per-frame during
        // the keyboard animation on API 30+). This handler stays as a safety
        // net for layout changes that arrive without an inset dispatch, for
        // example, a focus change that retargets the IME to a different field.
        WindowInsets insets = this.getRootWindowInsets();
        MakepadImeInsets.report(this, insets, "onGlobalLayout");
        // Safe-area insets also flow through here. onApplyWindowInsets is not
        // reliably dispatched with settled system-bar insets on a cold start,
        // so without this the app renders edge-to-edge (content under the
        // status bar) until an IME show or rotation forces a fresh inset
        // dispatch. onGlobalLayout fires on every layout pass and picks up the
        // real insets as soon as the window settles.
        MakepadSystemInsets.report(this, insets);
    }

    // docs says getCharacters are deprecated
    // but somehow on non-latyn input all keyCode and all the relevant fields in the KeyEvent are zeros
    // and only getCharacters has some usefull data
    @SuppressWarnings("deprecation")
    @Override
    public boolean onKey(View v, int keyCode, KeyEvent event) {
        // Back only reaches the app as BackPressed, which below API 33 the activity sends for a key we don't take.
        // API 36 still passes the back key on to us after the activity's back callback got it as Back.
        if (keyCode == KeyEvent.KEYCODE_BACK) {
            return MakepadActivity.mBackGoesThroughCallback;
        }
        if (event.getAction() == KeyEvent.ACTION_DOWN && keyCode != 0) {
            // A key the IME passes on while it is composing (Backspace, an arrow, Enter) acts on
            // the text as it stands: commit the composition first, so the key does not act on
            // text the IME still holds as its own. Modifiers, locks and system keys edit nothing.
            boolean editsText = !KeyEvent.isModifierKey(keyCode) && !event.isSystem()
                && keyCode != KeyEvent.KEYCODE_CAPS_LOCK && keyCode != KeyEvent.KEYCODE_NUM_LOCK
                && keyCode != KeyEvent.KEYCODE_SCROLL_LOCK;
            if (editsText && mInputConnection != null && isComposing()) {
                mInputConnection.finishComposingText();
            }
            if (isEnterKey(keyCode)) {
                // the IME passed it on as it is
                mSubmittingEnter = null;
            }
            int metaState = event.getMetaState();
            boolean isRepeat = event.getRepeatCount() > 0;
            MakepadNative.surfaceOnKeyDown(keyCode, metaState, isRepeat);
        }

        if (event.getAction() == KeyEvent.ACTION_UP && keyCode != 0) {
            int metaState = event.getMetaState();
            MakepadNative.surfaceOnKeyUp(keyCode, metaState);
        }

        // A key types as it goes down (and again as it repeats), as an IME types the keys it
        // takes: an IME passes on only the up of a key it typed, so typing on the up typed such
        // a key twice. A key pressed with Ctrl or Meta is a shortcut and types nothing.
        boolean shortcut = (event.getMetaState() & (KeyEvent.META_CTRL_ON | KeyEvent.META_META_ON)) != 0;
        if (!shortcut && (event.getAction() == KeyEvent.ACTION_DOWN || event.getAction() == KeyEvent.ACTION_MULTIPLE)) {
            int character = event.getUnicodeChar();
            if (character != 0) {
                MakepadNative.surfaceOnCharacter(character);
            } else {
                // a multi-character event (KEYCODE_UNKNOWN with ACTION_MULTIPLE): all of its text,
                // one code point at a time
                String characters = event.getCharacters();
                if (characters != null) {
                    for (int i = 0; i < characters.length(); ) {
                        int codePoint = characters.codePointAt(i);
                        MakepadNative.surfaceOnCharacter(codePoint);
                        i += Character.charCount(codePoint);
                    }
                }
            }
        }

        if ((keyCode == KeyEvent.KEYCODE_VOLUME_UP) || (keyCode == KeyEvent.KEYCODE_VOLUME_DOWN)) {
            return super.onKeyUp(keyCode, event);
        }

        return true;
    }

    // There is an Android bug when screen is in landscape,
    // the keyboard inset height is reported as 0.
    // This code is a workaround which fixes the bug.
    // See https://groups.google.com/g/android-developers/c/50XcWooqk7I
    // For some reason it only works if placed here and not in the parent layout.
    @Override
    public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
        if (!hasFocus()) return null;
        // No text field wants the keyboard: no connection, so the IME passes hardware keys on to
        // onKey as they are instead of taking them into a composition of its own.
        if (mInputMode == INPUT_MODE_NONE) {
            mInputConnection = null;
            return null;
        }
        int inputType = InputType.TYPE_CLASS_TEXT;

        switch (mInputMode) {
            case INPUT_MODE_ASCII:
                // TYPE_TEXT_VARIATION_VISIBLE_PASSWORD shows ASCII keyboard without masking
                // This is the closest Android equivalent to iOS's UIKeyboardTypeASCIICapable
                inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD;
                break;
            case INPUT_MODE_URL:
                inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI;
                break;
            case INPUT_MODE_NUMERIC:
                inputType = InputType.TYPE_CLASS_NUMBER;
                break;
            case INPUT_MODE_TEL:
                inputType = InputType.TYPE_CLASS_PHONE;
                break;
            case INPUT_MODE_EMAIL:
                inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS;
                break;
            case INPUT_MODE_DECIMAL:
                inputType = InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_FLAG_DECIMAL | InputType.TYPE_NUMBER_FLAG_SIGNED;
                break;
            case INPUT_MODE_SEARCH:
                inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_WEB_EDIT_TEXT;
                break;
            default: // INPUT_MODE_TEXT
                inputType = InputType.TYPE_CLASS_TEXT;
                break;
        }

        if ((inputType & InputType.TYPE_MASK_CLASS) == InputType.TYPE_CLASS_TEXT) {
            // Autocapitalization
            switch (mAutocapitalize) {
                case AUTOCAP_NONE:
                    // No flag needed
                    break;
                case AUTOCAP_WORDS:
                    inputType |= InputType.TYPE_TEXT_FLAG_CAP_WORDS;
                    break;
                case AUTOCAP_SENTENCES:
                    inputType |= InputType.TYPE_TEXT_FLAG_CAP_SENTENCES;
                    break;
                case AUTOCAP_ALL:
                    inputType |= InputType.TYPE_TEXT_FLAG_CAP_CHARACTERS;
                    break;
            }

            // Autocorrect
            switch (mAutocorrect) {
                case AUTOCORRECT_DEFAULT:
                    break;
                case AUTOCORRECT_YES:
                    inputType |= InputType.TYPE_TEXT_FLAG_AUTO_CORRECT;
                    break;
                case AUTOCORRECT_NO:
                    inputType |= InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
                    break;
            }

            // Multiline - important for SwiftKey vertical cursor control
            if (mIsMultiline) {
                inputType |= InputType.TYPE_TEXT_FLAG_MULTI_LINE;
            }

            // Secure/password
            if (mIsSecure) {
                // Clear variation bits and set password variation
                inputType = (inputType & ~InputType.TYPE_MASK_VARIATION) | InputType.TYPE_TEXT_VARIATION_PASSWORD;
            }
        }

        outAttrs.inputType = inputType;

        int imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN | EditorInfo.IME_FLAG_NO_EXTRACT_UI;

        // Return key type
        switch (mReturnKeyType) {
            case RETURN_KEY_NONE:
                imeOptions |= EditorInfo.IME_ACTION_NONE;
                break;
            case RETURN_KEY_GO:
                imeOptions |= EditorInfo.IME_ACTION_GO;
                break;
            case RETURN_KEY_SEARCH:
                imeOptions |= EditorInfo.IME_ACTION_SEARCH;
                break;
            case RETURN_KEY_SEND:
                imeOptions |= EditorInfo.IME_ACTION_SEND;
                break;
            case RETURN_KEY_NEXT:
                imeOptions |= EditorInfo.IME_ACTION_NEXT;
                break;
            case RETURN_KEY_DONE:
                imeOptions |= EditorInfo.IME_ACTION_DONE;
                break;
            case RETURN_KEY_PREVIOUS:
                imeOptions |= EditorInfo.IME_ACTION_PREVIOUS;
                break;
            default: // RETURN_KEY_DEFAULT
                if (!mIsMultiline) {
                    imeOptions |= EditorInfo.IME_ACTION_DONE;
                } else {
                    imeOptions |= EditorInfo.IME_FLAG_NO_ENTER_ACTION;
                }
                break;
        }

        // Prevent personalized learning for secure/password fields
        if (mIsSecure) {
            imeOptions |= EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING;
        }

        // Add IME_FLAG_FORCE_ASCII for ASCII input mode
        if (mInputMode == INPUT_MODE_ASCII) {
            imeOptions |= EditorInfo.IME_FLAG_FORCE_ASCII;
        }

        outAttrs.imeOptions = imeOptions;

        // Set initial selection from our Editable
        int selStart = Selection.getSelectionStart(mEditable);
        int selEnd = Selection.getSelectionEnd(mEditable);
        outAttrs.initialSelStart = Math.max(0, selStart);
        outAttrs.initialSelEnd = Math.max(0, selEnd);
        // EditorInfo.setInitialSurroundingSubText is API 30+. It's only an
        // optimization (it hands the IME the surrounding text up-front); on
        // older devices the IME just queries it on demand through the
        // InputConnection. Calling it unconditionally crashes API 26-29 with
        // NoSuchMethodError.
        if (Build.VERSION.SDK_INT >= 30) {
            outAttrs.setInitialSurroundingSubText(mEditable, 0);
        }

        // Create InputConnection with fullEditor=true since we have an Editable
        mInputConnection = new MakepadInputConnection(this, true);

        return mInputConnection;
    }

    // The keyboard was hidden: no text field wants it, so back to no mode and no connection
    // (configureKeyboard restarts the input only when the mode was not none already).
    void releaseInputMode() {
        configureKeyboard(INPUT_MODE_NONE, mAutocapitalize, mAutocorrect, mReturnKeyType,
                          mIsMultiline, mIsSecure, mSubmitOnEnter);
    }

    void takeImeStateFrom(MakepadSurface previous) {
        mEditable.replace(0, mEditable.length(), previous.mEditable.toString());
        Selection.setSelection(mEditable,
            Math.max(0, Selection.getSelectionStart(previous.mEditable)),
            Math.max(0, Selection.getSelectionEnd(previous.mEditable)));
        mInputMode = previous.mInputMode;
        mAutocapitalize = previous.mAutocapitalize;
        mAutocorrect = previous.mAutocorrect;
        mReturnKeyType = previous.mReturnKeyType;
        mIsMultiline = previous.mIsMultiline;
        mIsSecure = previous.mIsSecure;
        mSubmitOnEnter = previous.mSubmitOnEnter;
    }

    // Configure keyboard settings - called from Rust before showing keyboard
    public void configureKeyboard(int inputMode, int autocapitalize, int autocorrect,
                                  int returnKeyType, boolean isMultiline, boolean isSecure,
                                  boolean submitOnEnter) {
        // (submitOnEnter is ours alone: the IME is told nothing of it, so it needs no restart)
        boolean changed = (mInputMode != inputMode || mAutocapitalize != autocapitalize ||
                          mAutocorrect != autocorrect || mReturnKeyType != returnKeyType ||
                          mIsMultiline != isMultiline || mIsSecure != isSecure);

        mInputMode = inputMode;
        mAutocapitalize = autocapitalize;
        mAutocorrect = autocorrect;
        mReturnKeyType = returnKeyType;
        mIsMultiline = isMultiline;
        mIsSecure = isSecure;
        mSubmitOnEnter = submitOnEnter;

        // A changed config restarts the input, so the IME asks for a connection again: this also
        // gives a text field its first connection after INPUT_MODE_NONE had none, and takes the
        // connection away when the mode goes back to none.
        if (changed && hasFocus()) {
            // Finalize any in-progress composition before restart to avoid stale state
            BaseInputConnection.removeComposingSpans(mEditable);
            InputMethodManager imm = (InputMethodManager) getContext().getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm != null) {
                imm.restartInput(this);
            }
        }
    }

    // Called from Rust to update text state (for programmatic changes, not IME input)
    public void updateImeTextState(String fullText, int selStart, int selEnd,
                                   int composingStart, int composingEnd) {
        String currentText = mEditable.toString();
        boolean textChanged = !currentText.equals(fullText);

        // ECHO PREVENTION: Check if this is Rust echoing back text we recently sent.
        // This happens because:
        //   1. Java sends text to Rust via onImeTextStateChanged
        //   2. Rust widget processes it and updates internal state
        //   3. Rust may sync state back via SyncImeState -> updateImeTextState
        //   4. Without this check, we'd overwrite fresh IME state with stale echo
        if (textChanged && mInputConnection != null) {
            if (mInputConnection.wasRecentlySentToRust(fullText)) {
                return;  // Stale echo - ignore to prevent rollback
            }
        }

        // Clamp selection
        int textLen = textChanged ? fullText.length() : currentText.length();
        selStart = Math.max(0, Math.min(selStart, textLen));
        selEnd = Math.max(selStart, Math.min(selEnd, textLen));
        boolean hasComposition = composingStart >= 0 && composingEnd >= composingStart;
        mIsRustComposing = hasComposition;
        if (hasComposition) {
            composingStart = Math.max(0, Math.min(composingStart, textLen));
            composingEnd = Math.max(composingStart, Math.min(composingEnd, textLen));
        } else {
            composingStart = -1;
            composingEnd = -1;
        }

        if (textChanged) {
            // Text content changed - update Editable and notify IME
            BaseInputConnection.removeComposingSpans(mEditable);
            mEditable.replace(0, mEditable.length(), fullText);
            Selection.setSelection(mEditable, selStart, selEnd);
            if (hasComposition && mInputConnection != null) {
                mInputConnection.setComposingRegion(composingStart, composingEnd);
            }

            // ECHO PREVENTION: Clear the sent buffer after applying Rust's authoritative
            // state update. This ensures the next text we send to Rust won't be incorrectly
            // detected as an echo. Only clear here, NOT in recordSentToRust().
            if (mInputConnection != null) {
                mInputConnection.clearRecentSentBuffer();
            }

            // Notify IME of text change without restarting input
            // restartInput() destroys composition state and causes IME flicker;
            // updateExtractedText() + updateSelection() is the lightweight alternative
            if (mInputConnection != null) {
                InputMethodManager imm = (InputMethodManager) getContext().getSystemService(Context.INPUT_METHOD_SERVICE);
                if (imm != null) {
                    if (mInputConnection.mExtractedTextRequest != null) {
                        ExtractedText et = new ExtractedText();
                        et.text = fullText;
                        et.startOffset = 0;
                        et.selectionStart = selStart;
                        et.selectionEnd = selEnd;
                        imm.updateExtractedText(this, mInputConnection.mExtractedTextToken, et);
                    }
                    imm.updateSelection(this, selStart, selEnd, composingStart, composingEnd);
                }
            }
        } else {
            // Only selection changed - just update selection, no restart needed
            int currentSelStart = Selection.getSelectionStart(mEditable);
            int currentSelEnd = Selection.getSelectionEnd(mEditable);
            int currentCompStart = BaseInputConnection.getComposingSpanStart(mEditable);
            int currentCompEnd = BaseInputConnection.getComposingSpanEnd(mEditable);
            if (currentSelStart != selStart || currentSelEnd != selEnd
                    || currentCompStart != composingStart || currentCompEnd != composingEnd) {
                if (hasComposition && mInputConnection != null) {
                    mInputConnection.setComposingRegion(composingStart, composingEnd);
                } else {
                    BaseInputConnection.removeComposingSpans(mEditable);
                }
                Selection.setSelection(mEditable, selStart, selEnd);
                // Notify IME of selection change without restart
                InputMethodManager imm = (InputMethodManager) getContext().getSystemService(Context.INPUT_METHOD_SERVICE);
                if (imm != null) {
                    imm.updateSelection(this, selStart, selEnd, composingStart, composingEnd);
                }
            }
        }
    }

    public Surface getNativeSurface() {
        return getHolder().getSurface();
    }

    // Select all text in the InputConnection's Editable and notify IME
    // Used by ActionMode's Select All to sync Java-side selection with Rust
    public void selectAllInEditable() {
        int len = mEditable.length();
        Selection.setSelection(mEditable, 0, len);
        // Notify IME of the selection change
        if (mInputConnection != null) {
            mInputConnection.notifyImeOfSelectionUpdate();
        }
    }
}

class CameraPreviewSurface extends SurfaceView implements SurfaceHolder.Callback {
    private final long mVideoId;

    public CameraPreviewSurface(Context context, long videoId) {
        super(context);
        mVideoId = videoId;
        getHolder().addCallback(this);
        setZOrderMediaOverlay(true);
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        Surface surface = holder.getSurface();
        if (surface != null) {
            MakepadNative.onCameraPreviewSurfaceReady(mVideoId, surface, getWidth(), getHeight());
        }
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        Surface surface = holder.getSurface();
        if (surface != null) {
            MakepadNative.onCameraPreviewSurfaceReady(mVideoId, surface, width, height);
        }
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        MakepadNative.onCameraPreviewSurfaceDestroyed(mVideoId);
    }
}

class SelectionHandleView extends View {
    public SelectionHandleView(Context context, int color, int sizePx) {
        super(context);
        GradientDrawable bg = new GradientDrawable();
        bg.setShape(GradientDrawable.OVAL);
        bg.setColor(color);
        setBackground(bg);
        setClickable(true);
        setFocusable(false);
        setLayoutParams(new FrameLayout.LayoutParams(sizePx, sizePx));
    }
}

class ResizingLayout
    extends
        LinearLayout
    implements
        View.OnApplyWindowInsetsListener {

    public ResizingLayout(Context context){
        super(context);
        setOnApplyWindowInsetsListener(this);

        // The IME animation API (API 30+) gives us an authoritative per-frame
        // dispatch of the IME inset that does NOT depend on softInputMode or
        // on the listener returning the right thing. `onApplyWindowInsets`
        // alone is unreliable across Android versions and orientations
        // (we've observed it firing in landscape but not portrait, and on
        // some OEMs not at all). With this callback attached we are
        // guaranteed to hear about every IME show / hide / animation
        // progress event.
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            setWindowInsetsAnimationCallback(
                new android.view.WindowInsetsAnimation.Callback(
                    android.view.WindowInsetsAnimation.Callback.DISPATCH_MODE_CONTINUE_ON_SUBTREE
                ) {
                    @Override
                    public void onPrepare(android.view.WindowInsetsAnimation animation) {
                        if ((animation.getTypeMask() & WindowInsets.Type.ime()) != 0) {
                            MakepadImeInsets.imeAnimationInProgress = true;
                        }
                    }

                    @Override
                    public android.view.WindowInsets onProgress(
                        android.view.WindowInsets insets,
                        java.util.List<android.view.WindowInsetsAnimation> runningAnimations
                    ) {
                        MakepadImeInsets.report(ResizingLayout.this, insets, "onProgress");
                        return insets;
                    }

                    @Override
                    public void onEnd(android.view.WindowInsetsAnimation animation) {
                        if ((animation.getTypeMask() & WindowInsets.Type.ime()) != 0) {
                            MakepadImeInsets.imeAnimationInProgress = false;
                        }
                        // The framework usually delivers a final-state inset
                        // through onProgress just before onEnd, but on some
                        // OEM devices it skips that last frame. Fetch the
                        // current insets directly to make sure native code
                        // sees the settled state.
                        android.view.WindowInsets insets = getRootWindowInsets();
                        if (insets == null) return;
                        MakepadImeInsets.report(ResizingLayout.this, insets, "onEnd");
                    }
                }
            );
        }
    }

    @Override
    public WindowInsets onApplyWindowInsets(View v, WindowInsets insets) {
        // Report IME inset directly to native code. The in-app KeyboardView
        // is the single source of truth for shifting content above the soft
        // keyboard. We do not shrink the SurfaceView via setPadding; that
        // would double-count the obstruction (system shrinks the surface
        // *and* the KeyboardView shifts). The activity is configured with
        // `windowSoftInputMode="adjustNothing"` in the manifest, so the
        // system doesn't auto-resize either.
        MakepadImeInsets.report(v, insets, "onApplyWindowInsets");

        // Safe-area (system-bar + display-cutout) insets. Also reported from
        // MakepadSurface.onGlobalLayout as a cold-start fallback — see
        // MakepadSystemInsets.report.
        MakepadSystemInsets.report(v, insets);

        return insets;
    }
}

// What the cover shows while our first frame waits on shaders the driver hasn't cached yet.
// It only scrolls when big fonts or a short screen make it taller than the cover.
class MakepadShaderCompileScreen extends ScrollView {
    private final TextView mTitle;
    private final TextView mNote;
    private final ProgressBar mSpinner;

    MakepadShaderCompileScreen(Context context) {
        super(context);
        setFillViewport(true);
        setFocusable(false);
        LinearLayout content = new LinearLayout(context);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setGravity(Gravity.CENTER);
        DisplayMetrics metrics = getResources().getDisplayMetrics();
        int padding = Math.round(24 * metrics.density);
        content.setPadding(padding, padding, padding, padding);

        // An app can show its own image here by shipping a makepad_shader_compile_icon drawable.
        int iconId = getResources().getIdentifier("makepad_shader_compile_icon", "drawable", context.getPackageName());
        int launcherIconId = context.getApplicationInfo().icon;
        Drawable icon = null;
        if (iconId != 0) {
            icon = context.getDrawable(iconId);
        } else if (launcherIconId != 0) {
            // We draw the launcher icon at twice its usual size, so we load its sharpest density.
            icon = getResources().getDrawableForDensity(launcherIconId, DisplayMetrics.DENSITY_XXXHIGH, context.getTheme());
        }
        if (icon != null) {
            ImageView iconView = new ImageView(context);
            iconView.setImageDrawable(icon);
            iconView.setImportantForAccessibility(IMPORTANT_FOR_ACCESSIBILITY_NO);
            int iconSize = Math.round(96 * metrics.density);
            LinearLayout.LayoutParams iconParams = new LinearLayout.LayoutParams(iconSize, iconSize);
            iconParams.bottomMargin = Math.round(40 * metrics.density);
            content.addView(iconView, iconParams);
        }

        // The title starts with a gap that the spinner sits in, so the spinner stays with the
        // first word when the title wraps.
        final int spinnerSize = Math.round(TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 20, metrics));
        final int spinnerGap = Math.round(TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 12, metrics));
        SpannableString title = new SpannableString("\u00A0" + context.getString(R.string.makepad_shader_compile_title));
        title.setSpan(new ReplacementSpan() {
            @Override
            public int getSize(Paint paint, CharSequence text, int start, int end, Paint.FontMetricsInt fm) {
                if (fm != null) {
                    paint.getFontMetricsInt(fm);
                }
                return spinnerSize + spinnerGap;
            }

            @Override
            public void draw(Canvas canvas, CharSequence text, int start, int end,
                float x, int top, int y, int bottom, Paint paint) {
            }
        }, 0, 1, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
        mTitle = new TextView(context);
        mTitle.setText(title);
        mTitle.setTextSize(TypedValue.COMPLEX_UNIT_SP, 16);
        mTitle.setTypeface(Typeface.create("sans-serif-medium", Typeface.NORMAL));
        mTitle.setGravity(Gravity.CENTER_HORIZONTAL);
        // TextView.setLineHeight() needs API 28, so we add the spacing it would.
        int titleLineHeight = Math.round(TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 24, metrics));
        mTitle.setLineSpacing(titleLineHeight - mTitle.getPaint().getFontMetricsInt(null), 1f);
        mSpinner = new ProgressBar(context);
        mSpinner.setImportantForAccessibility(IMPORTANT_FOR_ACCESSIBILITY_NO);
        mTitle.addOnLayoutChangeListener(new View.OnLayoutChangeListener() {
            @Override
            public void onLayoutChange(View view, int left, int top, int right, int bottom,
                int oldLeft, int oldTop, int oldRight, int oldBottom) {
                Layout layout = mTitle.getLayout();
                Paint.FontMetrics fontMetrics = mTitle.getPaint().getFontMetrics();
                float textCenterY = layout.getLineBaseline(0) + (fontMetrics.ascent + fontMetrics.descent) / 2;
                // The gap starts at its left edge, or at its right edge in a right-to-left title.
                float gapStartX = layout.getPrimaryHorizontal(0);
                if (layout.getParagraphDirection(0) == Layout.DIR_RIGHT_TO_LEFT) {
                    gapStartX -= spinnerSize;
                }
                mSpinner.setTranslationX(left + mTitle.getTotalPaddingLeft() + gapStartX);
                mSpinner.setTranslationY(top + mTitle.getTotalPaddingTop() + textCenterY - spinnerSize / 2f);
            }
        });
        FrameLayout titleRow = new FrameLayout(context);
        titleRow.addView(mTitle, new FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        titleRow.addView(mSpinner, new FrameLayout.LayoutParams(spinnerSize, spinnerSize, Gravity.TOP | Gravity.LEFT));
        content.addView(titleRow, new LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));

        mNote = new TextView(context);
        mNote.setText(R.string.makepad_shader_compile_note);
        mNote.setTextSize(TypedValue.COMPLEX_UNIT_SP, 14);
        mNote.setGravity(Gravity.CENTER_HORIZONTAL);
        mNote.setMaxWidth(Math.round(288 * metrics.density));
        int noteLineHeight = Math.round(TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 20, metrics));
        mNote.setLineSpacing(noteLineHeight - mNote.getPaint().getFontMetricsInt(null), 1f);
        LinearLayout.LayoutParams noteParams = new LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        noteParams.topMargin = Math.round(8 * metrics.density);
        content.addView(mNote, noteParams);
        addView(content, new ScrollView.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
    }

    // We pick light or dark colors the same way Window picks the system bar icons.
    void applyColors(int backgroundColor) {
        float luma = (0.2126f * Color.red(backgroundColor) + 0.7152f * Color.green(backgroundColor)
            + 0.0722f * Color.blue(backgroundColor)) / 255f;
        boolean lightBackground = luma > 0.5f;
        Context context = getContext();
        mTitle.setTextColor(context.getColor(lightBackground
            ? R.color.makepad_shader_compile_title_light : R.color.makepad_shader_compile_title_dark));
        mNote.setTextColor(context.getColor(lightBackground
            ? R.color.makepad_shader_compile_note_light : R.color.makepad_shader_compile_note_dark));
        mSpinner.setIndeterminateTintList(ColorStateList.valueOf(context.getColor(lightBackground
            ? R.color.makepad_shader_compile_spinner_light : R.color.makepad_shader_compile_spinner_dark)));
    }
}

public class MakepadActivity
    extends Activity
    implements MidiManager.OnDeviceOpenedListener
{
    private static final String LOG_TAG = "Makepad";
    private static final long SURFACE_COVER_FADE_OUT_MS = 100;
    private static final long WARM_RESUME_SNAPSHOT_MAX_AGE_MS = 10000;
    // The values Rust sends to setNativeAppearance(). UNSET means the app never set one.
    private static final int NATIVE_APPEARANCE_UNSET = -1;
    private static final int NATIVE_APPEARANCE_SYSTEM = 0;
    private static final int NATIVE_APPEARANCE_LIGHT = 1;
    private static final int NATIVE_APPEARANCE_DARK = 2;
    // We save these in the same prefs file Rust uses, so the next cold start can use them before Rust runs.
    private static final String PREFS_NAME = "makepad";
    private static final String PREF_NATIVE_APPEARANCE = "native_appearance";
    private static final String PREF_APP_BACKGROUND_COLOR = "app_background_color";
    private static final String PREF_SYSTEM_BAR_DARK_ICONS = "system_bar_dark_icons";
    private static Bitmap sWarmResumeSurfaceSnapshot;
    private static long sWarmResumeSurfaceSnapshotUptimeMs;
    private static int sWarmResumeSurfaceSnapshotOrientation = android.content.res.Configuration.ORIENTATION_UNDEFINED;
    //% MAIN_ACTIVITY_BODY

    /** False while MakepadNative has no native implementation yet (a host that binds it late). */
    protected boolean nativesReady() {
        return true;
    }

    /** Called instead of starting up when `nativesReady()` was false; the activity then finishes. */
    protected void onNativesNotReady() {}

    private boolean mNativesDeferred = false;

    private MakepadSurface view;
    private MakepadLegacyImeProbe mLegacyImeProbe;

    // JNI notification worker calls this; the provider posts delivery to Android's UI thread.
    public void a11yEvent(int id, int kind, int change, String text) {
        runOnUiThread(() -> {
            if (view != null) view.a11y().postEvent(id, kind, change, text);
        });
    }

    public String a11ySelfCheck() {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            return view == null ? "error: no Android surface" : view.a11y().selfCheck();
        }
        CompletableFuture<String> result = new CompletableFuture<>();
        runOnUiThread(() -> {
            try { result.complete(view == null ? "error: no Android surface" : view.a11y().selfCheck()); }
            catch (Throwable error) { result.completeExceptionally(error); }
        });
        return result.join();
    }

    public long a11ySelfCheckAction(int id, int action) {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            return view == null ? 0 : view.a11y().selfCheckAction(id, action);
        }
        CompletableFuture<Long> result = new CompletableFuture<>();
        runOnUiThread(() -> {
            try { result.complete(view == null ? 0 : view.a11y().selfCheckAction(id, action)); }
            catch (Throwable error) { result.completeExceptionally(error); }
        });
        return result.join();
    }

    private NativeLayerContainer mNativeLayers;

    void nativeLayerSurfaceLost() { if (mNativeLayers != null) mNativeLayers.surfaceLost(); }

    public void createNativeWebLayer(int session, long id, byte[] url) {
        runOnUiThread(() -> { if (mNativeLayers != null) mNativeLayers.create(session, id, url); });
    }

    public void nativeWebLayerOp(int session, long id, int op, long arg, byte[] data) {
        runOnUiThread(() -> { if (mNativeLayers != null) mNativeLayers.operation(session, id, op, arg, data); });
    }

    public void destroyNativeWebLayer(int session, long id) {
        runOnUiThread(() -> { if (mNativeLayers != null) mNativeLayers.destroy(session, id); });
    }

    public void applyNativeLayerFrame(long ticket, long serial, int session, long[] ids, float[] geometry, int segmentCount) {
        runOnUiThread(() -> {
            if (mNativeLayers != null) mNativeLayers.frame(ticket, serial, session, ids, geometry, segmentCount);
            else MakepadNative.discardNativeLayerFrame(ticket);
        });
    }
    private final Handler mHandler = new Handler(Looper.getMainLooper());
    private InputManager mInputManager;
    private InputManager.InputDeviceListener mInputDeviceListener;
    private Boolean mPhysicalKeyboardConnected;

    // video playback
    Handler mVideoPlaybackHandler;
    HandlerThread mVideoPlaybackThread;
    HashMap<Long, VideoPlayerRunnable> mVideoPlayerRunnables;

    // networking, make these static because of activity switching
    static HandlerThread mWebSocketsThread;
    static Handler mWebSocketsHandler;
    static HashMap<Long, MakepadWebSocket> mActiveWebsockets = new HashMap<>();
    static HashMap<Long, MakepadWebSocketReader> mActiveWebsocketsReaders = new HashMap<>();
    static HashMap<Long, MakepadSocketStream> mActiveSocketStreams = new HashMap<>();
    private boolean mIsSwitchingActivity = false;
    // The newest instance, which the app runs in. An older one that's still closing (a launch
    // came while Back closed it) tells the app nothing more, so the app goes on in the new one.
    static MakepadActivity sCurrent;
    private volatile boolean mIsStarted = false;

    // Desired system-bar (status/navigation bar) icon tint, set from Rust via
    // setSystemBarAppearance(). true = dark icons (for light app backgrounds).
    private static boolean mSystemBarDarkIcons = false;

    // Set from Rust via setNativeAppearance() and setAppBackgroundColor().
    private int mNativeAppearance = NATIVE_APPEARANCE_UNSET;
    private int mAppBackgroundColor;

    // File/folder dialog request codes we're still waiting on; any other onActivityResult
    // isn't ours. Static, since the result can land on a recreated activity.
    private static final HashSet<Integer> mFileDialogRequests = new HashSet<>();

    // clipboard actions (ActionMode for copy/paste/cut)
    private ActionMode mActionMode;
    private boolean mHasSelection = false;
    private int[] mSelectionBounds = new int[4]; // left, top, right, bottom
    private int mKeyboardShift = 0; // keyboard shift amount from Rust

    // native camera preview overlays
    private FrameLayout mRootLayout;
    private FrameLayout mSurfaceContentLayout;
    private FrameLayout mSurfaceCoverOverlay;
    private ImageView mSurfaceSnapshotBackdrop;
    private ImageView mSurfaceSnapshotOverlay;
    private FrameLayout mCameraPreviewOverlay;
    private HashMap<Long, CameraPreviewSurface> mCameraPreviewViews = new HashMap<>();
    private Bitmap mLatestSurfaceSnapshot;
    private int mLatestSurfaceSnapshotOrientation = android.content.res.Configuration.ORIENTATION_UNDEFINED;
    private boolean mSurfaceSnapshotCopyInFlight = false;
    // False when the manifest sets dev.makepad.surface_snapshots to false; no snapshot bitmap is captured or kept.
    private boolean mSurfaceSnapshotsEnabled = true;
    private boolean mSurfaceRecoveryOverlayVisible = false;
    private boolean mIsCoverWaitingForFirstFrame = false;
    private MakepadShaderCompileScreen mShaderCompileScreen;

    // selection handles overlay
    private static final int SELECTION_HANDLE_START = 0;
    private static final int SELECTION_HANDLE_END = 1;
    private static final int SELECTION_DRAG_BEGIN = 0;
    private static final int SELECTION_DRAG_MOVE = 1;
    private static final int SELECTION_DRAG_END = 2;
    private FrameLayout mSelectionHandleOverlay;
    private SelectionHandleView mSelectionHandleStart;
    private SelectionHandleView mSelectionHandleEnd;
    private int mSelectionHandleSizePx;

    // back callback (API 33+), whose gesture states and edge match onBackGesture in android_jni.rs
    private static final int BACK_GESTURE_START = 0;
    private static final int BACK_GESTURE_MOVE = 1;
    private static final int BACK_GESTURE_CANCEL = 2;
    private static final int BACK_EDGE_NONE = 2;
    private OnBackInvokedCallback mBackCallback;
    // Set by the callback's first call, since the system ignores it unless the manifest opts in.
    static boolean mBackGoesThroughCallback;

    static {
        System.loadLibrary("makepad");
    }

    private boolean isPhysicalTextKeyboard(InputDevice device) {
        return device != null
            && (Build.VERSION.SDK_INT < 27 || device.isEnabled())
            && !device.isVirtual()
            && device.supportsSource(InputDevice.SOURCE_KEYBOARD)
            && device.getKeyboardType() == InputDevice.KEYBOARD_TYPE_ALPHABETIC;
    }

    private boolean hasPhysicalTextKeyboard() {
        if (mInputManager == null) {
            return false;
        }
        for (int id : mInputManager.getInputDeviceIds()) {
            if (isPhysicalTextKeyboard(mInputManager.getInputDevice(id))) {
                return true;
            }
        }
        return false;
    }

    private void reportPhysicalKeyboardIfChanged() {
        boolean connected = hasPhysicalTextKeyboard();
        if (mPhysicalKeyboardConnected != null
                && mPhysicalKeyboardConnected.booleanValue() == connected) {
            return;
        }
        mPhysicalKeyboardConnected = Boolean.valueOf(connected);
        MakepadNative.surfaceOnPhysicalKeyboardChanged(connected);
    }

    private void registerPhysicalKeyboardListener() {
        if (mInputManager == null) {
            mInputManager = (InputManager) getSystemService(Context.INPUT_SERVICE);
        }
        if (mInputManager == null) {
            return;
        }
        if (mInputDeviceListener == null) {
            mInputDeviceListener = new InputManager.InputDeviceListener() {
                @Override
                public void onInputDeviceAdded(int deviceId) {
                    reportPhysicalKeyboardIfChanged();
                }

                @Override
                public void onInputDeviceRemoved(int deviceId) {
                    reportPhysicalKeyboardIfChanged();
                }

                @Override
                public void onInputDeviceChanged(int deviceId) {
                    reportPhysicalKeyboardIfChanged();
                }
            };
            mInputManager.registerInputDeviceListener(mInputDeviceListener, mHandler);
        }
        reportPhysicalKeyboardIfChanged();
    }

    private void unregisterPhysicalKeyboardListener() {
        if (mInputManager != null && mInputDeviceListener != null) {
            mInputManager.unregisterInputDeviceListener(mInputDeviceListener);
        }
        mInputDeviceListener = null;
        mInputManager = null;
    }

    private void cacheWarmResumeSurfaceSnapshot(Bitmap snapshot) {
        if (snapshot == null) {
            return;
        }
        sWarmResumeSurfaceSnapshot = snapshot;
        sWarmResumeSurfaceSnapshotUptimeMs = SystemClock.uptimeMillis();
        sWarmResumeSurfaceSnapshotOrientation = getResources().getConfiguration().orientation;
    }

    private boolean canRestoreWarmResumeSurfaceSnapshot() {
        if (sWarmResumeSurfaceSnapshot == null) {
            return false;
        }
        if (SystemClock.uptimeMillis() - sWarmResumeSurfaceSnapshotUptimeMs > WARM_RESUME_SNAPSHOT_MAX_AGE_MS) {
            clearWarmResumeSurfaceSnapshot();
            return false;
        }
        int orientation = getResources().getConfiguration().orientation;
        return sWarmResumeSurfaceSnapshotOrientation == android.content.res.Configuration.ORIENTATION_UNDEFINED
            || sWarmResumeSurfaceSnapshotOrientation == orientation;
    }

    private void clearWarmResumeSurfaceSnapshot() {
        sWarmResumeSurfaceSnapshot = null;
        sWarmResumeSurfaceSnapshotUptimeMs = 0;
        sWarmResumeSurfaceSnapshotOrientation = android.content.res.Configuration.ORIENTATION_UNDEFINED;
    }

    private void clearLatestSurfaceSnapshot() {
        mLatestSurfaceSnapshot = null;
        mLatestSurfaceSnapshotOrientation = android.content.res.Configuration.ORIENTATION_UNDEFINED;
    }

    private void trimSurfaceSnapshotCaches() {
        clearWarmResumeSurfaceSnapshot();
        clearLatestSurfaceSnapshot();

        if (mSurfaceSnapshotBackdrop != null) {
            mSurfaceSnapshotBackdrop.setImageBitmap(null);
            mSurfaceSnapshotBackdrop.setVisibility(View.GONE);
        }
        if (mSurfaceSnapshotOverlay != null) {
            mSurfaceSnapshotOverlay.animate().cancel();
            mSurfaceSnapshotOverlay.setImageBitmap(null);
            mSurfaceSnapshotOverlay.setAlpha(1.0f);
            mSurfaceSnapshotOverlay.setVisibility(View.GONE);
        }
        if (mSurfaceRecoveryOverlayVisible && mSurfaceCoverOverlay != null) {
            mSurfaceCoverOverlay.animate().cancel();
            mSurfaceCoverOverlay.setAlpha(1.0f);
            mSurfaceCoverOverlay.setVisibility(View.VISIBLE);
            mSurfaceCoverOverlay.bringToFront();
        }
    }

    boolean hasRecoverySnapshotAvailable() {
        return mLatestSurfaceSnapshot != null;
    }

    private boolean hasCurrentOrientationRecoverySnapshot() {
        if (mLatestSurfaceSnapshot == null) {
            return false;
        }
        int orientation = getResources().getConfiguration().orientation;
        return mLatestSurfaceSnapshotOrientation == android.content.res.Configuration.ORIENTATION_UNDEFINED
            || mLatestSurfaceSnapshotOrientation == orientation;
    }

    private void restoreWarmResumeSurfaceSnapshotIfAvailable() {
        if (!mSurfaceSnapshotsEnabled || !canRestoreWarmResumeSurfaceSnapshot()) {
            return;
        }
        mLatestSurfaceSnapshot = sWarmResumeSurfaceSnapshot;
        mLatestSurfaceSnapshotOrientation = getResources().getConfiguration().orientation;
        updateSurfaceSnapshotBackdrop();
        clearWarmResumeSurfaceSnapshot();
    }

    @Override
    public void onCreate(Bundle savedInstanceState) {
        if (!nativesReady()) {
            // a host that binds MakepadNative late (the makepad run host APK) is not booted in this
            // process, e.g. the system restored this activity after killing the process: nothing
            // of this activity may touch MakepadNative; the host starts its boot and this ends
            mNativesDeferred = true;
            super.onCreate(savedInstanceState);
            onNativesNotReady();
            finish();
            return;
        }
        sCurrent = this;
        // the app's external files folder exists from the first start (the system makes it with
        // the app's ownership): what a developer drops in with adb (a fleet credential, a config)
        // is then readable by the app
        getExternalFilesDir(null);
        if (mWebSocketsThread == null || !mWebSocketsThread.isAlive()) {
            mWebSocketsThread = new HandlerThread("WebSocketsThread");
            mWebSocketsThread.start();
            mWebSocketsHandler = new Handler(mWebSocketsThread.getLooper());
        }

        // Until Rust draws, we show the colors and theme that the app used last time.
        SharedPreferences prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE);
        mNativeAppearance = prefs.getInt(PREF_NATIVE_APPEARANCE, NATIVE_APPEARANCE_UNSET);
        mAppBackgroundColor = prefs.getInt(PREF_APP_BACKGROUND_COLOR, getColor(R.color.makepad_launch_background_light));
        mSystemBarDarkIcons = prefs.getBoolean(PREF_SYSTEM_BAR_DARK_ICONS, mSystemBarDarkIcons);

        // Switch from the launch theme to the app theme.
        setTheme(getAppThemeResId());

        super.onCreate(savedInstanceState);
        
        this.requestWindowFeature(Window.FEATURE_NO_TITLE);
        getWindow().setSoftInputMode(
            LayoutParams.SOFT_INPUT_ADJUST_NOTHING
                | LayoutParams.SOFT_INPUT_STATE_UNCHANGED
        );


        view = new MakepadSurface(this);
        view.setId(View.generateViewId());
        Object previousView = getLastNonConfigurationInstance();
        if (previousView instanceof MakepadSurface) {
            view.takeImeStateFrom((MakepadSurface) previousView);
        }
        // Put it inside a parent layout which can resize it using padding
        ResizingLayout layout = new ResizingLayout(this);
        mSurfaceContentLayout = new FrameLayout(this);
        mSurfaceContentLayout.setLayoutParams(new LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.MATCH_PARENT
        ));

        mSurfaceSnapshotBackdrop = new ImageView(this);
        mSurfaceSnapshotBackdrop.setLayoutParams(new FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.MATCH_PARENT
        ));
        mSurfaceSnapshotBackdrop.setScaleType(ImageView.ScaleType.FIT_CENTER);
        mSurfaceSnapshotBackdrop.setClickable(false);
        mSurfaceSnapshotBackdrop.setFocusable(false);
        mSurfaceSnapshotBackdrop.setVisibility(View.GONE);
        mSurfaceContentLayout.addView(mSurfaceSnapshotBackdrop);

        view.setLayoutParams(new FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.MATCH_PARENT
        ));
        mSurfaceContentLayout.addView(view);
        layout.addView(mSurfaceContentLayout);

        mRootLayout = new FrameLayout(this);
        mRootLayout.addView(layout);

        mNativeLayers = new NativeLayerContainer(this, view);
        mRootLayout.addView(mNativeLayers);

        mSurfaceCoverOverlay = new FrameLayout(this);
        mSurfaceCoverOverlay.setLayoutParams(new FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.MATCH_PARENT
        ));
        mSurfaceCoverOverlay.setClickable(false);
        mSurfaceCoverOverlay.setFocusable(false);
        mSurfaceCoverOverlay.setAlpha(1.0f);
        // A new SurfaceView is black until Rust's first frame, so we stay covered until then.
        mSurfaceCoverOverlay.setVisibility(View.VISIBLE);
        mIsCoverWaitingForFirstFrame = true;
        mRootLayout.addView(mSurfaceCoverOverlay);

        mSurfaceSnapshotOverlay = new ImageView(this);
        mSurfaceSnapshotOverlay.setLayoutParams(new FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.MATCH_PARENT
        ));
        mSurfaceSnapshotOverlay.setScaleType(ImageView.ScaleType.FIT_CENTER);
        mSurfaceSnapshotOverlay.setClickable(false);
        mSurfaceSnapshotOverlay.setFocusable(false);
        mSurfaceSnapshotOverlay.setAlpha(1.0f);
        mSurfaceSnapshotOverlay.setVisibility(View.GONE);
        mRootLayout.addView(mSurfaceSnapshotOverlay);

        mCameraPreviewOverlay = new FrameLayout(this);
        mRootLayout.addView(mCameraPreviewOverlay);

        mSelectionHandleOverlay = new FrameLayout(this);
        mSelectionHandleOverlay.setLayoutParams(new FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.MATCH_PARENT
        ));
        mSelectionHandleOverlay.setClickable(false);
        mSelectionHandleOverlay.setFocusable(false);
        mSelectionHandleOverlay.setVisibility(View.GONE);
        mRootLayout.addView(mSelectionHandleOverlay);

        mSelectionHandleSizePx = selectionHandleSizePx();
        mSelectionHandleStart = new SelectionHandleView(this, 0xFF4A90E2, mSelectionHandleSizePx);
        mSelectionHandleEnd = new SelectionHandleView(this, 0xFF4A90E2, mSelectionHandleSizePx);
        mSelectionHandleStart.setOnTouchListener(createSelectionHandleDragListener(SELECTION_HANDLE_START));
        mSelectionHandleEnd.setOnTouchListener(createSelectionHandleDragListener(SELECTION_HANDLE_END));
        mSelectionHandleOverlay.addView(mSelectionHandleStart);
        mSelectionHandleOverlay.addView(mSelectionHandleEnd);

        setContentView(mRootLayout);
        if (Build.VERSION.SDK_INT < 30) {
            mLegacyImeProbe = new MakepadLegacyImeProbe(this, view);
            mLegacyImeProbe.show(mRootLayout);
        }

        // Default state: edge to edge, the bars visible and transparent over the
        // app's drawing, their size reported as safe-area insets. Apps that want
        // fullscreen can request CxOsOp::FullscreenWindow which calls
        // applyFullScreen(true) to hide the bars.
        applyEdgeToEdge();

        // The backend the app picked in its Cargo.toml, which the HAL reads when the app starts.
        // Only an app that picked one calls the native, so apps on a makepad without it still start.
        String halBackend = "";
        try {
            Bundle meta = getPackageManager().getApplicationInfo(getPackageName(), PackageManager.GET_META_DATA).metaData;
            if (meta != null) {
                halBackend = meta.getString("dev.makepad.hal_backend", "");
                // Read the snapshot opt-out before restoring the warm-resume cache.
                mSurfaceSnapshotsEnabled = meta.getBoolean("dev.makepad.surface_snapshots", true);
            }
        } catch (PackageManager.NameNotFoundException e) {
            Log.e(LOG_TAG, "No application info for its meta-data: " + e);
        }
        restoreWarmResumeSurfaceSnapshotIfAvailable();
        applyAppBackgroundColor();
        applySystemBarAppearance();
        // An IME animation from a previous activity never ends in this one.
        MakepadImeInsets.imeAnimationInProgress = false;

        if (!halBackend.isEmpty()) MakepadNative.onAppHalBackend(halBackend);

        // Set up before attaching, since a running app calls into this activity right away.
        mVideoPlaybackThread = new HandlerThread("VideoPlayerThread");
        mVideoPlaybackThread.start(); // TODO: only start this if its needed.
        mVideoPlaybackHandler = new Handler(mVideoPlaybackThread.getLooper());
        mVideoPlayerRunnables = new HashMap<Long, VideoPlayerRunnable>();

        // The app starts as soon as it sees this activity, so its params have to be there first.
        sendAndroidParams();
        sendDisplayRotation();
        MakepadNative.onProcessStart(getApplicationContext());
        MakepadNative.activityOnCreate(this);
        registerPhysicalKeyboardListener();

        // If the manifest opts in, API 33+ sends Back here instead of to onBackPressed(). On 34+ we also
        // hear the gesture's progress, through reflection since we compile against SDK 33.
        if (Build.VERSION.SDK_INT >= 33) {
            mBackCallback = MakepadNative::onBackPressed;
            if (Build.VERSION.SDK_INT >= 34) {
                try {
                    Class<?> callbackClass = Class.forName("android.window.OnBackAnimationCallback");
                    Class<?> backEventClass = Class.forName("android.window.BackEvent");
                    Method getTouchX = backEventClass.getMethod("getTouchX");
                    Method getTouchY = backEventClass.getMethod("getTouchY");
                    Method getProgress = backEventClass.getMethod("getProgress");
                    Method getSwipeEdge = backEventClass.getMethod("getSwipeEdge");
                    int[] surfaceOrigin = new int[2];
                    int[] swipeEdge = new int[1];
                    mBackCallback = (OnBackInvokedCallback) Proxy.newProxyInstance(
                        MakepadActivity.class.getClassLoader(),
                        new Class<?>[] { callbackClass },
                        (proxy, method, args) -> {
                            String name = method.getName();
                            switch (name) {
                                case "onBackStarted":
                                case "onBackProgressed":
                                    mBackGoesThroughCallback = true;
                                    float touchX = (float) getTouchX.invoke(args[0]);
                                    float touchY = (float) getTouchY.invoke(args[0]);
                                    swipeEdge[0] = (int) getSwipeEdge.invoke(args[0]);
                                    // A back button press comes as a touch at (0, 0), not the NaN BackEvent's docs promise.
                                    if (touchX == 0 && touchY == 0) {
                                        touchX = Float.NaN;
                                        touchY = Float.NaN;
                                        swipeEdge[0] = BACK_EDGE_NONE;
                                    }
                                    // BackEvent's touch point is on the screen, but touches are relative to the surface.
                                    view.getLocationOnScreen(surfaceOrigin);
                                    MakepadNative.onBackGesture(
                                        name.equals("onBackStarted") ? BACK_GESTURE_START : BACK_GESTURE_MOVE,
                                        touchX - surfaceOrigin[0],
                                        touchY - surfaceOrigin[1],
                                        (float) getProgress.invoke(args[0]),
                                        swipeEdge[0],
                                        SystemClock.uptimeMillis());
                                    return null;
                                case "onBackCancelled":
                                    MakepadNative.onBackGesture(
                                        BACK_GESTURE_CANCEL,
                                        Float.NaN,
                                        Float.NaN,
                                        0,
                                        swipeEdge[0],
                                        SystemClock.uptimeMillis());
                                    return null;
                                case "onBackInvoked":
                                    MakepadNative.onBackPressed();
                                    return null;
                                // The dispatcher keeps callbacks in a map, so the proxy answers these itself.
                                case "hashCode":
                                    return System.identityHashCode(proxy);
                                case "equals":
                                    return proxy == args[0];
                                case "toString":
                                    return "MakepadBackAnimationCallback";
                                default:
                                    return null;
                            }
                        });
                } catch (ReflectiveOperationException e) {
                    Log.w(LOG_TAG, "Predictive back is unavailable, so Back won't animate", e);
                }
            }
            getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                OnBackInvokedDispatcher.PRIORITY_DEFAULT, mBackCallback);
        }

        int sdkVersion = Build.VERSION.SDK_INT;
        // Landscape to reverse landscape (a half turn) changes no configuration,
        // so onConfigurationChanged never hears of it: the display listener does.
        android.hardware.display.DisplayManager displays =
            (android.hardware.display.DisplayManager) getSystemService(android.content.Context.DISPLAY_SERVICE);
        if (displays != null) {
            displays.registerDisplayListener(new android.hardware.display.DisplayManager.DisplayListener() {
                @Override public void onDisplayAdded(int displayId) {}
                @Override public void onDisplayRemoved(int displayId) {}
                @Override public void onDisplayChanged(int displayId) { sendDisplayRotation(); }
            }, null);
        }

        // Set volume keys to control music stream, we might want make this flexible for app devs
        setVolumeControlStream(AudioManager.STREAM_MUSIC);

        float refreshRate = getDeviceRefreshRate();
        MakepadNative.initChoreographer(refreshRate, sdkVersion);
        // A recreated activity was already handed its intent.
        if (savedInstanceState == null) {
            deliverAppOpenIntent(getIntent(), true);
        }
        //% MAIN_ACTIVITY_ON_CREATE
        
    }

    @Override
    protected void onStart() {
        super.onStart();
        mIsStarted = true;
        restoreSurfaceViewForWarmResumeIfNeeded();
        MakepadNative.activityOnStart();
    }

    @Override
    protected void onResume() {
        super.onResume();
        restoreSurfaceViewForWarmResumeIfNeeded();
        updateTaskDescription();
        MakepadNative.activityOnResume();
        reportPhysicalKeyboardIfChanged();

        //% MAIN_ACTIVITY_ON_RESUME
    }
    @Override
    protected void onPause() {
        prepareSurfaceSnapshotOverlayForPause();
        super.onPause();
        if (sCurrent == this) {
            MakepadNative.activityOnPause();
        }

        //% MAIN_ACTIVITY_ON_PAUSE
    }

    @Override
    protected void onStop() {
        super.onStop();
        mIsStarted = false;
        if (sCurrent == this) {
            MakepadNative.activityOnStop();
        }
    }

    @Override
    protected void onDestroy() {
        if (mNativesDeferred) {
            super.onDestroy();
            return;
        }
        // Android recreates the activity right away for a config change the manifest doesn't
        // declare, and the running app moves over to the new one, so it must not shut down here.
        boolean isRecreating = isChangingConfigurations();
        boolean superseded = sCurrent != this;
        unregisterPhysicalKeyboardListener();
        if (mLegacyImeProbe != null) {
            mLegacyImeProbe.dismiss();
            mLegacyImeProbe = null;
        }
        if (mNativeLayers != null) { mNativeLayers.close(); mNativeLayers = null; }
        if (mBackCallback != null) {
            getOnBackInvokedDispatcher().unregisterOnBackInvokedCallback(mBackCallback);
            mBackCallback = null;
        }
        if (mCameraPreviewOverlay != null) {
            for (Long videoId : mCameraPreviewViews.keySet()) {
                MakepadNative.onCameraPreviewSurfaceDestroyed(videoId);
            }
            mCameraPreviewViews.clear();
            mCameraPreviewOverlay.removeAllViews();
        }
        if (mSelectionHandleOverlay != null) {
            mSelectionHandleOverlay.removeAllViews();
            mSelectionHandleOverlay = null;
            mSelectionHandleStart = null;
            mSelectionHandleEnd = null;
        }
        if (mSurfaceCoverOverlay != null) {
            mRootLayout.removeView(mSurfaceCoverOverlay);
            mSurfaceCoverOverlay = null;
        }
        if (mSurfaceSnapshotBackdrop != null) {
            mSurfaceSnapshotBackdrop.setImageBitmap(null);
            mSurfaceSnapshotBackdrop = null;
        }
        if (mSurfaceSnapshotOverlay != null) {
            mSurfaceSnapshotOverlay.setImageBitmap(null);
            mRootLayout.removeView(mSurfaceSnapshotOverlay);
            mSurfaceSnapshotOverlay = null;
        }
        clearLatestSurfaceSnapshot();
        mSurfaceSnapshotCopyInFlight = false;
        if (mSpeech != null) {
            mSpeech.shutdown();
        }
        cleanupVideoPlaybackState();
        shutdownVideoPlaybackThread();
        if (!mIsSwitchingActivity && !isRecreating && !superseded) {
            cleanupNetworkState();
            shutdownWebSocketsThread();
            stopLocationUpdates();
        }
        super.onDestroy();
        if (!isRecreating && !superseded) {
            MakepadNative.activityOnDestroy();
            sCurrent = null;
        }
    }

    // Rust calls this off the UI thread right before the process ends, when the app ended just as
    // this activity came. A visible one starts its task again, so it comes up in a new process.
    public void restartTaskInNewProcess() {
        if (!mIsStarted) return;
        Intent intent = new Intent(getIntent());
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_CLEAR_TASK);
        getApplicationContext().startActivity(intent);
    }

    // Hands this surface to the activity Android recreates for a config change, so the
    // new surface can take over its IME state.
    @Override
    public Object onRetainNonConfigurationInstance() {
        return view;
    }

    private int selectionHandleSizePx() {
        return Math.max(24, (int) (getResources().getDisplayMetrics().density * 24.0f));
    }

    @SuppressWarnings("deprecation")
    private void sendAndroidParams() {
        String cache_path = this.getCacheDir().getAbsolutePath();
        String data_path = this.getFilesDir().getAbsolutePath();
        float density = getResources().getDisplayMetrics().density;
        boolean isEmulator = this.isEmulator();
        String androidVersion = Build.VERSION.RELEASE;
        String buildNumber = Build.DISPLAY;

        // Every new or reinstalled APK changes this, so the HAL starts a fresh pipeline cache for it.
        String appBuild = "";
        try {
            android.content.pm.PackageInfo info = getPackageManager().getPackageInfo(getPackageName(), 0);
            appBuild = info.versionName + " (" + info.versionCode + ") " + info.lastUpdateTime;
        } catch (PackageManager.NameNotFoundException e) {
            Log.e(LOG_TAG, "No package info for the app build: " + e);
        }
        boolean nightMode = isNightMode(getResources().getConfiguration());
        MakepadNative.onAndroidParams(cache_path, data_path, density, isEmulator, androidVersion, buildNumber, appBuild, nightMode);
    }

    @Override
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        switch (level) {
            case ComponentCallbacks2.TRIM_MEMORY_RUNNING_MODERATE:
            case ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW:
            case ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL:
            case ComponentCallbacks2.TRIM_MEMORY_BACKGROUND:
            case ComponentCallbacks2.TRIM_MEMORY_MODERATE:
            case ComponentCallbacks2.TRIM_MEMORY_COMPLETE:
                trimSurfaceSnapshotCaches();
                break;
            default:
                break;
        }
    }

    @Override
    public void onLowMemory() {
        super.onLowMemory();
        trimSurfaceSnapshotCaches();
    }

    @Override
    @SuppressWarnings("deprecation")
    public void onBackPressed() {
        // Navigation is handled asynchronously by the Makepad UI. The superclass
        // would finish/background this activity before that UI can dismiss an overlay;
        // when the UI does not take the press, it calls onBackUnhandled.
        MakepadNative.onBackPressed();
    }

    // The Makepad UI did not handle a back press: a task's root activity moves the
    // task to the background, any other activity finishes as by default.
    @SuppressWarnings("deprecation")
    public void onBackUnhandled() {
        runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    // The default finishes a root activity before Android 12, and on 12+ when
                    // the launcher did not start its task (a notification did): that would end
                    // the app instead of leaving it to be resumed.
                    if (isTaskRoot()) {
                        moveTaskToBack(true);
                    } else {
                        MakepadActivity.super.onBackPressed();
                    }
                }
            });
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (sCurrent == this) {
            MakepadNative.activityOnWindowFocusChanged(hasFocus);
        }
    }

    @Override
    protected void onUserLeaveHint() {
        prepareSurfaceSnapshotOverlayForPause();
        super.onUserLeaveHint();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        restoreSurfaceViewForWarmResumeIfNeeded();
        deliverAppOpenIntent(intent, false);
    }

    // What an intent asks the app to open, as Event::AppOpen: an ACTION_VIEW
    // URI (a file: URI as its path) or ACTION_SEND text (a shared link). The
    // Rust handler registered for its action gets it as well.
    private void deliverAppOpenIntent(Intent intent, boolean atLaunch) {
        if (intent == null) return;
        // Reopened from the recents list: Android repeats the intent that first started the task.
        if ((intent.getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0) return;
        MakepadBackground.onMainActivityIntent(this, intent);
        String action = intent.getAction();
        String item = null;
        boolean isPath = false;
        if (Intent.ACTION_VIEW.equals(action)) {
            Uri uri = intent.getData();
            if (uri != null) {
                isPath = "file".equals(uri.getScheme());
                item = isPath ? uri.getPath() : uri.toString();
            }
        } else if (Intent.ACTION_SEND.equals(action) && "text/plain".equals(intent.getType())) {
            item = intent.getStringExtra(Intent.EXTRA_TEXT);
        }
        if (item != null && item.length() > 0) {
            MakepadNative.onAppOpen(item, isPath, atLaunch);
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (mFileDialogRequests.remove(requestCode)) {
            handleFileDialogResult(requestCode, resultCode, data);
            return;
        }
        //% MAIN_ACTIVITY_ON_ACTIVITY_RESULT
    }

    @Override
    public void onRequestPermissionsResult(int requestId, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestId, permissions, grantResults);

        for (int i = 0; i < permissions.length; i++) {
            int status;
            if (grantResults[i] == PackageManager.PERMISSION_GRANTED) {
                status = 1; // Granted
            } else {
                // Permission denied - check if we can ask again
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M && shouldShowRequestPermissionRationale(permissions[i])) {
                    status = 2; // DeniedCanRetry (can show rationale and retry)
                } else {
                    status = 3; // DeniedPermanent (user selected "Don't ask again" or hit limit)
                }
            }
            
            // Use the new unified callback
            MakepadNative.onPermissionResult(permissions[i], requestId, status);
        }
    }

    public int checkPermission(String permission) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            if (checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED) {
                return 1; // Granted
            } else {
                // Check if permission was previously denied
                if (shouldShowRequestPermissionRationale(permission)) {
                    return 2; // DeniedCanRetry (user previously declined but can show rationale)
                } else {
                    // This could be either:
                    // - NotDetermined (never asked before) 
                    // - DeniedPermanent (user selected "Don't ask again" or hit Android 11+ limit)
                    // We return 0 for NotDetermined as the safest assumption - let the app request and find out
                    return 0; // NotDetermined (assume we can still ask)
                }
            }
        } else {
            // Permissions are granted at install time on older Android versions
            return 1; // Granted
        }
    }

    public void requestPermission(String permission, int requestId) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            if (checkSelfPermission(permission) != PackageManager.PERMISSION_GRANTED) {
                requestPermissions(new String[]{permission}, requestId);
            } else {
                // Permission already granted
                MakepadNative.onPermissionResult(permission, requestId, 1); // 1 = Granted
            }
        } else {
            // Permissions are granted at install time on older Android versions
            MakepadNative.onPermissionResult(permission, requestId, 1); // 1 = Granted
        }
    }

    // Storage Access Framework picker. Called from Rust on the render thread,
    // from inside the platform-op drain that holds the Cx borrow, so the Intent
    // is built and started on the looper: Activity methods are main-thread only,
    // and startActivityForResult must not run under that borrow.
    //
    // kind: 0 = ACTION_OPEN_DOCUMENT, 1 = ACTION_CREATE_DOCUMENT,
    //       2 = ACTION_OPEN_DOCUMENT_TREE.
    public void openFileDialog(
        final int requestCode,
        final int kind,
        final String mimeType,
        final String[] mimeTypes,
        final boolean allowMultiple,
        final String fileName
    ) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    Intent intent;
                    if (kind == 2) {
                        intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
                    } else if (kind == 1) {
                        intent = new Intent(Intent.ACTION_CREATE_DOCUMENT);
                        intent.addCategory(Intent.CATEGORY_OPENABLE);
                        intent.setType(mimeType);
                        if (fileName != null && !fileName.isEmpty()) {
                            intent.putExtra(Intent.EXTRA_TITLE, fileName);
                        }
                    } else {
                        intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
                        intent.addCategory(Intent.CATEGORY_OPENABLE);
                        intent.setType(mimeType);
                        if (allowMultiple) {
                            intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
                        }
                    }
                    if (kind != 2 && mimeTypes != null && mimeTypes.length > 0) {
                        intent.putExtra(Intent.EXTRA_MIME_TYPES, mimeTypes);
                    }
                    // Ask for a grant that outlives this process, so a URI handed
                    // to Rust is still openable after the app is killed and
                    // relaunched (see takePersistableUriPermission below).
                    intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION
                        | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
                    if (kind != 0) {
                        intent.addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
                    }
                    mFileDialogRequests.add(requestCode);
                    startActivityForResult(intent, requestCode);
                } catch (Throwable e) {
                    // No document provider on the device, or the activity is
                    // gone. Cancelling is the honest answer: the user gets no
                    // picker, and Rust must not be left waiting forever.
                    Log.e(LOG_TAG, "openFileDialog failed", e);
                    mFileDialogRequests.remove(requestCode);
                    MakepadNative.onFileDialogResult(requestCode, new String[0]);
                }
            }
        });
    }

    // An empty URI array means cancelled, which is a normal outcome.
    private void handleFileDialogResult(int requestCode, int resultCode, Intent data) {
        ArrayList<String> uris = new ArrayList<>();
        if (resultCode == RESULT_OK && data != null) {
            ClipData clip = data.getClipData();
            if (clip != null) {
                // Multi-select answers through ClipData; single-select through
                // getData(). A picker set to allow multiple still uses getData()
                // when the user picked exactly one.
                for (int i = 0; i < clip.getItemCount(); i++) {
                    Uri uri = clip.getItemAt(i).getUri();
                    if (uri != null) {
                        takePersistableUriPermission(uri, data.getFlags());
                        uris.add(uri.toString());
                    }
                }
            } else if (data.getData() != null) {
                Uri uri = data.getData();
                takePersistableUriPermission(uri, data.getFlags());
                uris.add(uri.toString());
            }
        }
        MakepadNative.onFileDialogResult(requestCode, uris.toArray(new String[0]));
    }

    private void takePersistableUriPermission(Uri uri, int intentFlags) {
        int grant = intentFlags
            & (Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
        if (grant == 0) {
            return;
        }
        try {
            getContentResolver().takePersistableUriPermission(uri, grant);
        } catch (Throwable e) {
            // Not every provider offers a persistable grant. The URI is still
            // usable for this run, which is all most callers need.
            Log.w(LOG_TAG, "takePersistableUriPermission failed: " + e);
        }
    }

    @SuppressWarnings("deprecation")
    public void setFullScreen(final boolean fullscreen) {
        runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    applyFullScreen(fullscreen);
                }
            });
    }

    // Locks the screen orientation (an ActivityInfo.SCREEN_ORIENTATION_*
    // value; UNSPECIFIED releases the lock).
    public void setScreenOrientation(final int orientation) {
        runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    setRequestedOrientation(orientation);
                }
            });
    }

    // Keeps the display awake while `on`. Window flags only take effect from
    // the UI thread.
    public void setKeepScreenOn(final boolean on) {
        runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    if (on) {
                        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
                    } else {
                        getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
                    }
                }
            });
    }

    // Tints the system bar (status/navigation bar) icons and text. A "light"
    // system bar has a light background, so it needs dark icons for contrast;
    // we therefore request dark icons when the app's background is light.
    public void setSystemBarAppearance(final boolean darkIcons) {
        runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    mSystemBarDarkIcons = darkIcons;
                    getSharedPreferences(PREFS_NAME, MODE_PRIVATE).edit()
                        .putBoolean(PREF_SYSTEM_BAR_DARK_ICONS, darkIcons)
                        .apply();
                    applySystemBarAppearance();
                }
            });
    }

    // Makes the views Android draws for us, like the copy/paste toolbar and the splash screen,
    // look light or dark. Takes one of the NATIVE_APPEARANCE_* values.
    public void setNativeAppearance(final int appearance) {
        runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    mNativeAppearance = appearance;
                    getSharedPreferences(PREFS_NAME, MODE_PRIVATE).edit()
                        .putInt(PREF_NATIVE_APPEARANCE, appearance)
                        .apply();
                    setTheme(getAppThemeResId());
                    // Applying a theme also resets the task description to the theme's colors.
                    updateTaskDescription();
                    // Android keeps this app's night mode, so even the splash screen of a later launch
                    // uses our light or dark resources.
                    if (Build.VERSION.SDK_INT >= 31) {
                        int nightMode = appearance == NATIVE_APPEARANCE_DARK ? UiModeManager.MODE_NIGHT_YES
                            : appearance == NATIVE_APPEARANCE_LIGHT ? UiModeManager.MODE_NIGHT_NO
                            : UiModeManager.MODE_NIGHT_AUTO;
                        ((UiModeManager) getSystemService(Context.UI_MODE_SERVICE)).setApplicationNightMode(nightMode);
                    }
                }
            });
    }

    // Sets the color Android shows in place of our surface before it draws, like while resuming.
    public void setAppBackgroundColor(final int color) {
        runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    if (mAppBackgroundColor == color) {
                        return;
                    }
                    mAppBackgroundColor = color;
                    getSharedPreferences(PREFS_NAME, MODE_PRIVATE).edit()
                        .putInt(PREF_APP_BACKGROUND_COLOR, color)
                        .apply();
                    applyAppBackgroundColor();
                }
            });
    }

    // Before API 31 there's no per-app night mode, so we pick the light or dark theme ourselves.
    private int getAppThemeResId() {
        switch (mNativeAppearance) {
            case NATIVE_APPEARANCE_LIGHT: return R.style.MakepadLightTheme;
            case NATIVE_APPEARANCE_DARK: return R.style.MakepadDarkTheme;
            default: return R.style.MakepadAppTheme;
        }
    }

    private void applyAppBackgroundColor() {
        Window window = getWindow();
        if (window == null) {
            return;
        }
        window.setBackgroundDrawable(new ColorDrawable(mAppBackgroundColor));
        // Keep a stable non-black fallback behind the SurfaceView for task snapshots
        // and system transition frames that cannot capture the separate surface layer.
        View[] backgroundViews = {
            mSurfaceContentLayout, mSurfaceSnapshotBackdrop, mSurfaceCoverOverlay, mSurfaceSnapshotOverlay,
        };
        for (View backgroundView : backgroundViews) {
            if (backgroundView != null) {
                backgroundView.setBackgroundColor(mAppBackgroundColor);
            }
        }
        if (mShaderCompileScreen != null) {
            mShaderCompileScreen.applyColors(mAppBackgroundColor);
        }
        updateTaskDescription();
    }

    // Applies the currently desired system-bar icon tint (mSystemBarDarkIcons)
    // to the window. Safe to call repeatedly. It is also re-invoked from
    // applyFullScreen(), because the legacy (pre-API-30) fullscreen path
    // rewrites the whole systemUiVisibility bitmask and would otherwise drop
    // the light-status/navigation-bar bits.
    @SuppressWarnings("deprecation")
    private void applySystemBarAppearance() {
        Window window = getWindow();
        if (window == null) {
            return;
        }
        if (Build.VERSION.SDK_INT >= 30) {
            WindowInsetsController controller = window.getInsetsController();
            if (controller != null) {
                int mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                    | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
                controller.setSystemBarsAppearance(mSystemBarDarkIcons ? mask : 0, mask);
            }
        } else {
            View decorView = window.getDecorView();
            int lightBars = View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR
                | View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
            int flags = decorView.getSystemUiVisibility();
            if (mSystemBarDarkIcons) {
                flags |= lightBars;
            } else {
                flags &= ~lightBars;
            }
            decorView.setSystemUiVisibility(flags);
        }
    }

    private boolean canCaptureSurfaceSnapshot() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) {
            return false;
        }
        if (view == null || view.getWidth() <= 0 || view.getHeight() <= 0) {
            return false;
        }
        Surface surface = view.getHolder().getSurface();
        return surface != null && surface.isValid();
    }

    private void refreshSurfaceSnapshotCache() {
        if (!mSurfaceSnapshotsEnabled || !canCaptureSurfaceSnapshot() || mSurfaceSnapshotCopyInFlight) {
            return;
        }
        mSurfaceSnapshotCopyInFlight = true;

        final Bitmap snapshot = Bitmap.createBitmap(
            view.getWidth(),
            view.getHeight(),
            Bitmap.Config.ARGB_8888
        );
        PixelCopy.request(view, snapshot, copyResult -> {
            mSurfaceSnapshotCopyInFlight = false;
            if (copyResult != PixelCopy.SUCCESS) {
                return;
            }
            mLatestSurfaceSnapshot = snapshot;
            mLatestSurfaceSnapshotOrientation = getResources().getConfiguration().orientation;
            cacheWarmResumeSurfaceSnapshot(snapshot);
            updateSurfaceSnapshotBackdrop();
            if (mSurfaceRecoveryOverlayVisible) {
                showSurfaceRecoverySnapshotIfAvailable();
            }
        }, mHandler);
    }

    private void prepareSurfaceSnapshotOverlayForPause() {
        if (mSurfaceRecoveryOverlayVisible && view != null && view.getVisibility() != View.VISIBLE) {
            return;
        }
        if (!hasRecoverySnapshotAvailable()) {
            refreshSurfaceSnapshotCache();
            return;
        }
        mSurfaceRecoveryOverlayVisible = true;
        cacheWarmResumeSurfaceSnapshot(mLatestSurfaceSnapshot);
        updateSurfaceSnapshotBackdrop();
        // Don't hide the SurfaceView or make it invisible. That destroys its surface
        // and causes visual flashing behind any system overlay (like a share sheet).
        showSurfaceRecoverySnapshotIfAvailable();
        refreshSurfaceSnapshotCache();
    }

    private void restoreSurfaceViewForWarmResumeIfNeeded() {
        if (!mSurfaceRecoveryOverlayVisible || view == null) {
            return;
        }

        Surface surface = view.getHolder().getSurface();
        boolean surfaceValid = surface != null && surface.isValid();
        if (view.getVisibility() == View.VISIBLE && surfaceValid) {
            return;
        }

        // Keep the recovery overlay visible, but restore the SurfaceView itself
        // so Android can recreate its surface on same-activity warm resumes.
        view.setVisibility(View.VISIBLE);
        if (!showSurfaceRecoverySnapshotIfAvailable() && mSurfaceCoverOverlay != null) {
            mSurfaceCoverOverlay.setAlpha(1.0f);
            mSurfaceCoverOverlay.setVisibility(View.VISIBLE);
            mSurfaceCoverOverlay.bringToFront();
        }
        updateSurfaceSnapshotBackdrop();
    }

    private Bitmap createTaskDescriptionIconBitmap() {
        int iconResId = getApplicationIconResId();
        if (iconResId == 0) {
            return null;
        }
        Drawable drawable = getDrawable(iconResId);
        if (drawable == null) {
            return null;
        }
        int width = Math.max(1, drawable.getIntrinsicWidth());
        int height = Math.max(1, drawable.getIntrinsicHeight());
        Bitmap bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(bitmap);
        drawable.setBounds(0, 0, width, height);
        drawable.draw(canvas);
        return bitmap;
    }

    @SuppressWarnings("deprecation")
    private void updateTaskDescription() {
        try {
            String label = getApplicationName();
            int iconResId = getApplicationIconResId();
            ActivityManager.TaskDescription taskDescription;
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                taskDescription = new ActivityManager.TaskDescription.Builder()
                    .setLabel(label)
                    .setIcon(iconResId)
                    .setPrimaryColor(mAppBackgroundColor)
                    .setBackgroundColor(mAppBackgroundColor)
                    .build();
            }
            else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                taskDescription = new ActivityManager.TaskDescription(
                    label,
                    iconResId,
                    mAppBackgroundColor
                );
            }
            else {
                taskDescription = new ActivityManager.TaskDescription(
                    label,
                    createTaskDescriptionIconBitmap(),
                    mAppBackgroundColor
                );
            }
            setTaskDescription(taskDescription);
        }
        catch (Throwable throwable) {
            Log.w(LOG_TAG, "Failed to update task description", throwable);
        }
    }

    private void updateSurfaceSnapshotBackdrop() {
        if (mSurfaceSnapshotBackdrop == null) {
            return;
        }

        if (hasCurrentOrientationRecoverySnapshot()) {
            mSurfaceSnapshotBackdrop.setImageBitmap(mLatestSurfaceSnapshot);
            mSurfaceSnapshotBackdrop.setVisibility(View.VISIBLE);
            return;
        }

        mSurfaceSnapshotBackdrop.setImageBitmap(null);
        mSurfaceSnapshotBackdrop.setVisibility(View.GONE);
    }

    private boolean showSurfaceRecoverySnapshotIfAvailable() {
        if (mSurfaceSnapshotOverlay == null || mSurfaceCoverOverlay == null) {
            return false;
        }
        mSurfaceCoverOverlay.animate().cancel();
        mSurfaceSnapshotOverlay.animate().cancel();

        if (hasCurrentOrientationRecoverySnapshot()) {
            mSurfaceSnapshotOverlay.setImageBitmap(mLatestSurfaceSnapshot);
            mSurfaceSnapshotOverlay.setAlpha(1.0f);
            mSurfaceSnapshotOverlay.setVisibility(View.VISIBLE);
            mSurfaceSnapshotOverlay.bringToFront();
            mSurfaceCoverOverlay.setVisibility(View.GONE);
            mSurfaceCoverOverlay.setAlpha(1.0f);
            return true;
        }

        mSurfaceSnapshotOverlay.setImageBitmap(null);
        mSurfaceSnapshotOverlay.setVisibility(View.GONE);
        return false;
    }

    private void applySurfaceCoverVisibility(boolean visible) {
        if (mSurfaceCoverOverlay == null || mSurfaceSnapshotOverlay == null) {
            return;
        }
        mIsCoverWaitingForFirstFrame = false;

        boolean wasRecoveryOverlayVisible = mSurfaceRecoveryOverlayVisible;
        if (visible && !hasRecoverySnapshotAvailable()) {
            mSurfaceRecoveryOverlayVisible = true;
            if (view != null) {
                view.setVisibility(View.INVISIBLE);
            }
            mSurfaceCoverOverlay.animate().cancel();
            mSurfaceSnapshotOverlay.animate().cancel();
            mSurfaceSnapshotOverlay.setImageBitmap(null);
            mSurfaceSnapshotOverlay.setVisibility(View.GONE);
            mSurfaceSnapshotOverlay.setAlpha(1.0f);
            mSurfaceCoverOverlay.setAlpha(1.0f);
            mSurfaceCoverOverlay.setVisibility(View.VISIBLE);
            mSurfaceCoverOverlay.bringToFront();
            if (!wasRecoveryOverlayVisible) {
                refreshSurfaceSnapshotCache();
            }
            return;
        }
        mSurfaceRecoveryOverlayVisible = visible;
        if (view != null) {
            view.setVisibility(visible ? View.INVISIBLE : view.getVisibility());
        }
        if (visible && !wasRecoveryOverlayVisible) {
            refreshSurfaceSnapshotCache();
        }

        mSurfaceCoverOverlay.animate().cancel();
        mSurfaceSnapshotOverlay.animate().cancel();
        if (visible) {
            if (showSurfaceRecoverySnapshotIfAvailable()) {
                return;
            }
            mSurfaceCoverOverlay.setAlpha(1.0f);
            mSurfaceCoverOverlay.setVisibility(View.VISIBLE);
            mSurfaceCoverOverlay.bringToFront();
            return;
        }

        removeShaderCompileScreen();
        if (mSurfaceCoverOverlay.getVisibility() != View.VISIBLE
            && mSurfaceSnapshotOverlay.getVisibility() != View.VISIBLE) {
            mSurfaceCoverOverlay.setAlpha(1.0f);
            mSurfaceSnapshotOverlay.setAlpha(1.0f);
            if (view != null) {
                view.setVisibility(View.VISIBLE);
            }
            clearWarmResumeSurfaceSnapshot();
            return;
        }

        final FrameLayout surfaceCoverOverlay = mSurfaceCoverOverlay;
        final ImageView surfaceSnapshotOverlay = mSurfaceSnapshotOverlay;
        if (surfaceSnapshotOverlay.getVisibility() == View.VISIBLE) {
            surfaceCoverOverlay.setVisibility(View.GONE);
            surfaceCoverOverlay.setAlpha(1.0f);
            surfaceSnapshotOverlay.animate()
                .alpha(0.0f)
                .setDuration(SURFACE_COVER_FADE_OUT_MS)
                .withEndAction(new Runnable() {
                    @Override
                    public void run() {
                        if (mSurfaceCoverOverlay != surfaceCoverOverlay
                            || mSurfaceSnapshotOverlay != surfaceSnapshotOverlay) {
                            return;
                        }
                        surfaceSnapshotOverlay.setVisibility(View.GONE);
                        surfaceSnapshotOverlay.setAlpha(1.0f);
                        if (view != null) {
                            view.setVisibility(View.VISIBLE);
                        }
                        clearWarmResumeSurfaceSnapshot();
                    }
                });
            return;
        }

        surfaceCoverOverlay.animate()
            .alpha(0.0f)
            .setDuration(SURFACE_COVER_FADE_OUT_MS)
            .withEndAction(new Runnable() {
                @Override
                public void run() {
                    if (mSurfaceCoverOverlay != surfaceCoverOverlay) {
                        return;
                    }
                    surfaceCoverOverlay.setVisibility(View.GONE);
                    surfaceCoverOverlay.setAlpha(1.0f);
                    if (view != null) {
                        view.setVisibility(View.VISIBLE);
                    }
                    clearWarmResumeSurfaceSnapshot();
                }
            });
    }

    // Rust calls this when it has to compile a shader that wasn't cached, which blocks its next frame.
    public void showShaderCompileScreen() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (!mIsCoverWaitingForFirstFrame || mSurfaceCoverOverlay == null || mShaderCompileScreen != null) {
                    return;
                }
                mShaderCompileScreen = new MakepadShaderCompileScreen(MakepadActivity.this);
                mShaderCompileScreen.applyColors(mAppBackgroundColor);
                mSurfaceCoverOverlay.addView(mShaderCompileScreen, new FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
                mShaderCompileScreen.announceForAccessibility(getString(R.string.makepad_shader_compile_title)
                    + " " + getString(R.string.makepad_shader_compile_note));
            }
        });
    }

    // Once a frame is drawn the compile is over, so we fade the screen out with its own animation,
    // since showing the cover again cancels the cover's fade and would leave the screen behind.
    private void removeShaderCompileScreen() {
        final MakepadShaderCompileScreen compileScreen = mShaderCompileScreen;
        if (compileScreen == null) {
            return;
        }
        mShaderCompileScreen = null;
        compileScreen.animate()
            .alpha(0.0f)
            .setDuration(SURFACE_COVER_FADE_OUT_MS)
            .withEndAction(new Runnable() {
                @Override
                public void run() {
                    ViewGroup parent = (ViewGroup) compileScreen.getParent();
                    if (parent != null) {
                        parent.removeView(compileScreen);
                    }
                }
            });
    }

    public void setSurfaceCoverVisible(final boolean visible) {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            applySurfaceCoverVisibility(visible);
            return;
        }
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                applySurfaceCoverVisibility(visible);
            }
        });
    }

    public void requestSurfaceSnapshotRefresh() {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            handleSurfaceSnapshotRefreshRequest();
            return;
        }
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                handleSurfaceSnapshotRefreshRequest();
            }
        });
    }

    private static boolean isNightMode(android.content.res.Configuration config) {
        return (config.uiMode & android.content.res.Configuration.UI_MODE_NIGHT_MASK)
            == android.content.res.Configuration.UI_MODE_NIGHT_YES;
    }

    // The system switched between light and dark while the app runs. The
    // manifest lists uiMode in configChanges, so the activity is not recreated;
    // Cx is told, and its night_mode follows.
    @Override
    public void onConfigurationChanged(android.content.res.Configuration config) {
        super.onConfigurationChanged(config);
        if (mNativesDeferred) {
            return;
        }
        int handleSizePx = selectionHandleSizePx();
        if (handleSizePx != mSelectionHandleSizePx && mSelectionHandleStart != null) {
            mSelectionHandleSizePx = handleSizePx;
            for (View handle : new View[] { mSelectionHandleStart, mSelectionHandleEnd }) {
                ViewGroup.LayoutParams params = handle.getLayoutParams();
                params.width = handleSizePx;
                params.height = handleSizePx;
                handle.setLayoutParams(params);
            }
        }
        // A fold, a split screen or a new display size keeps this activity (the manifest
        // declares those changes too); the params carry the new density.
        sendAndroidParams();
        MakepadNative.onNightModeChanged(isNightMode(config));
        sendDisplayRotation();
        reportPhysicalKeyboardIfChanged();
    }

    // The display's rotation (Surface.ROTATION_0..270 = 0..3): camera frames are
    // turned upright against it.
    @SuppressWarnings("deprecation")
    private void sendDisplayRotation() {
        try {
            MakepadNative.onDisplayRotation(getWindowManager().getDefaultDisplay().getRotation());
        } catch (Throwable t) {
            Log.w("Makepad", "display rotation unavailable: " + t);
        }
    }

    // Edge to edge: the surface draws behind the status bar, the navigation /
    // gesture bar and the display cutout, whatever the Android version (from
    // Android 15 with targetSdk 35+ the system enforces it; below that this
    // makes older systems behave the same). The bars are transparent and
    // unscrimmed, so the app's own background shows through them, and the
    // bar + cutout insets reach Cx as safe-area insets
    // (MakepadSystemInsets), so layouts keep their content clear of them.
    @SuppressWarnings("deprecation")
    private void applyEdgeToEdge() {
        Window window = getWindow();
        if (window == null) {
            return;
        }
        if (Build.VERSION.SDK_INT >= 28) {
            // ALWAYS (API 30+) lets the content use the cutout area on every
            // edge, SHORT_EDGES is its API 28-29 form.
            window.getAttributes().layoutInDisplayCutoutMode =
                Build.VERSION.SDK_INT >= 30 ? 3 : LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
        }
        if (Build.VERSION.SDK_INT >= 30) {
            window.setDecorFitsSystemWindows(false);
        } else {
            View decorView = window.getDecorView();
            decorView.setSystemUiVisibility(decorView.getSystemUiVisibility()
                | View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION);
        }
        window.addFlags(WindowManager.LayoutParams.FLAG_DRAWS_SYSTEM_BAR_BACKGROUNDS);
        window.setStatusBarColor(0);
        window.setNavigationBarColor(0);
        if (Build.VERSION.SDK_INT >= 29) {
            // No translucent scrim behind the 3-button navigation bar.
            window.setNavigationBarContrastEnforced(false);
            window.setStatusBarContrastEnforced(false);
        }
        applySystemBarAppearance();
    }

    private void handleSurfaceSnapshotRefreshRequest() {
        // Rust asks for this right after its first frame, even in versions that don't
        // hide the cover from onCreate themselves, so that's when it can go.
        if (mIsCoverWaitingForFirstFrame) {
            applySurfaceCoverVisibility(false);
        }
        refreshSurfaceSnapshotCache();
    }

    @SuppressWarnings("deprecation")
    private void applyFullScreen(boolean fullscreen) {
        View decorView = getWindow().getDecorView();

        if (fullscreen) {
            // WindowManager.LayoutParams.layoutInDisplayCutoutMode is API 28+
            // (display cutouts didn't exist before Android 9). Touching the
            // field at all on API 26-27 throws NoSuchFieldError, so guard it.
            // LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS = 3 is API 30+; on 28-29 we
            // fall back to SHORT_EDGES.
            if (Build.VERSION.SDK_INT >= 28) {
                WindowManager.LayoutParams params = getWindow().getAttributes();
                params.layoutInDisplayCutoutMode =
                    Build.VERSION.SDK_INT >= 30 ? 3 : LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
                getWindow().setAttributes(params);
            }
            if (Build.VERSION.SDK_INT >= 30) {
                getWindow().setDecorFitsSystemWindows(false);
                android.view.WindowInsetsController controller = getWindow().getInsetsController();
                if (controller != null) {
                    controller.hide(WindowInsets.Type.statusBars() | WindowInsets.Type.navigationBars());
                    // BEHAVIOR_SHOW_TRANSIENT_BARS_BY_GESTURE = 2
                    controller.setSystemBarsBehavior(2);
                }
            } else {
                int uiOptions = View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY;
                decorView.setSystemUiVisibility(uiOptions);
            }
        }
        else {
            if (Build.VERSION.SDK_INT < 30) {
                // applyEdgeToEdge() keeps the flags that are set, so the hiding ones have to go first.
                decorView.setSystemUiVisibility(decorView.getSystemUiVisibility()
                    & ~(View.SYSTEM_UI_FLAG_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY));
            }
            applyEdgeToEdge();
            if (Build.VERSION.SDK_INT >= 30) {
                android.view.WindowInsetsController controller = getWindow().getInsetsController();
                if (controller != null) {
                    controller.show(WindowInsets.Type.statusBars() | WindowInsets.Type.navigationBars());
                }
            }
        }

        // The legacy (pre-API-30) branches above replace the entire
        // systemUiVisibility bitmask, so re-assert the system-bar icon tint
        // on top of the new flags. On API 30+ this is an independent,
        // idempotent re-apply.
        applySystemBarAppearance();

        // Force a layout pass so the SurfaceView gets the new dimensions
        if (view != null) {
            view.requestLayout();
        }
    }
    
    public void switchActivityClass(Class c){
        mIsSwitchingActivity = true;
        Intent intent = new Intent(getApplicationContext(), c);
        Intent currentIntent = getIntent();
        if (currentIntent != null && currentIntent.getExtras() != null) {
            intent.putExtras(currentIntent.getExtras());
        }
        startActivity(intent);
        finish();
    }

    private void cleanupVideoPlaybackState() {
        if (mVideoPlayerRunnables != null) {
            ArrayList<Long> videoIds = new ArrayList<>(mVideoPlayerRunnables.keySet());
            for (Long videoId : videoIds) {
                cleanupVideoPlaybackResources(videoId);
            }
            mVideoPlayerRunnables.clear();
        }
        if (mVideoPlaybackHandler != null) {
            mVideoPlaybackHandler.removeCallbacksAndMessages(null);
        }
    }

    private void shutdownVideoPlaybackThread() {
        if (mVideoPlaybackThread == null) {
            mVideoPlaybackHandler = null;
            return;
        }
        mVideoPlaybackThread.quitSafely();
        try {
            mVideoPlaybackThread.join();
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
        mVideoPlaybackThread = null;
        mVideoPlaybackHandler = null;
    }

    private static void cleanupNetworkState() {
        for (MakepadWebSocket socket : new ArrayList<>(mActiveWebsockets.values())) {
            if (socket != null) {
                socket.closeSocketAndClearCallback();
            }
        }
        mActiveWebsockets.clear();
        mActiveWebsocketsReaders.clear();

        for (MakepadSocketStream socket : new ArrayList<>(mActiveSocketStreams.values())) {
            if (socket != null) {
                socket.close();
            }
        }
        mActiveSocketStreams.clear();

        if (mWebSocketsHandler != null) {
            mWebSocketsHandler.removeCallbacksAndMessages(null);
        }
    }

    private static void shutdownWebSocketsThread() {
        if (mWebSocketsThread == null) {
            mWebSocketsHandler = null;
            return;
        }
        mWebSocketsThread.quitSafely();
        try {
            mWebSocketsThread.join();
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
        mWebSocketsThread = null;
        mWebSocketsHandler = null;
    }
    
    // Configure keyboard settings before showing - called from Rust
    public void configureKeyboard(final int keyboardType, final int autocapitalize,
                                   final int autocorrect, final int returnKeyType,
                                   final boolean isMultiline, final boolean isSecure,
                                   final boolean submitOnEnter) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (view != null) {
                    view.configureKeyboard(keyboardType, autocapitalize, autocorrect,
                                          returnKeyType, isMultiline, isSecure, submitOnEnter);
                }
            }
        });
    }

    public void showKeyboard(final boolean show) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mNativeLayers != null && mNativeLayers.ownsFocus()) {
                    // a native layer's own field has the keyboard; a hide still ends our mode
                    if (!show && view != null) {
                        view.releaseInputMode();
                    }
                    return;
                }
                if (show) {
                    if (view == null || view.getInputMode() == MakepadSurface.INPUT_MODE_NONE) {
                        return;
                    }
                    // The IME only shows for the view that currently holds
                    // focus and is "served" by the InputMethodManager. The
                    // SurfaceView can end up not focused (window-focus churn,
                    // surface re-creation, returning from another activity,
                    // etc.); after that, showSoftInput() is silently ignored —
                    // logcat shows "Ignoring showSoftInput() as view=... is
                    // not served". Re-focus the SurfaceView before every show
                    // so it becomes the served editor. This is the canonical
                    // precondition for showSoftInput(); the previous code
                    // relied on the view simply staying focused from the
                    // one-time requestFocus() in the MakepadSurface
                    // constructor, which is not guaranteed.
                    view.requestFocus();
                    InputMethodManager imm = (InputMethodManager)getSystemService(Context.INPUT_METHOD_SERVICE);
                    imm.showSoftInput(view, 0);
                } else {
                    // Hiding the IME via the legacy InputMethodManager
                    // .hideSoftInputFromWindow() is unreliable on modern Android:
                    // with an edge-to-edge window (targetSdk 35+) and on
                    // OEM-customized builds (e.g. OxygenOS / OnePlus) the request
                    // is silently dropped and the keyboard stays up. The
                    // WindowInsetsController.hide(ime()) path is the canonical
                    // API 30+ way, and matches how this app already drives the
                    // system bars and reads IME insets.
                    if (Build.VERSION.SDK_INT >= 30) {
                        android.view.WindowInsetsController controller = getWindow().getInsetsController();
                        if (controller != null) {
                            controller.hide(WindowInsets.Type.ime());
                        }
                    } else {
                        InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
                        if (imm != null && view != null) {
                            imm.hideSoftInputFromWindow(view.getWindowToken(), 0);
                        }
                    }
                    // no text field wants the keyboard now: hardware keys go to onKey again
                    if (view != null) {
                        view.releaseInputMode();
                    }
                }
            }
        });
    }

    // Update IME text state for programmatic changes - called from Rust
    // Note: This should only be called for programmatic text changes (e.g., clear button),
    // NOT during normal IME input (which flows Java to Rust via onImeTextStateChanged)
    public void updateImeTextState(final String fullText, final int selStart, final int selEnd,
                                   final int composingStart, final int composingEnd) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mNativeLayers != null && mNativeLayers.ownsFocus()) return;
                if (view != null) {
                    view.updateImeTextState(
                        fullText,
                        selStart,
                        selEnd,
                        composingStart,
                        composingEnd
                    );
                }
            }
        });
    }

    public void copyToClipboard(String content) {
        ClipboardManager clipboard = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
        // User-facing description of the clipboard content
        String clipLabel = getApplicationName() + " clip";
        ClipData clip = ClipData.newPlainText(clipLabel, content);
        clipboard.setPrimaryClip(clip);
    }

    // Fire the system share sheet (ACTION_SEND) for social sharing. Called
    // from Rust via `android_jni::to_java_share_text`.
    public void shareText(String content) {
        try {
            Intent intent = new Intent(Intent.ACTION_SEND);
            intent.setType("text/plain");
            intent.putExtra(Intent.EXTRA_TEXT, content);
            Intent chooser = Intent.createChooser(intent, "Share");
            startActivity(chooser);
        } catch (Exception e) {
            Log.e("Makepad", "shareText failed: " + e.toString());
        }
    }

    public String pasteFromClipboard() {
        ClipboardManager clipboard = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
        if (clipboard.hasPrimaryClip()) {
            ClipData clipData = clipboard.getPrimaryClip();
            if (clipData != null && clipData.getItemCount() > 0) {
                ClipData.Item item = clipData.getItemAt(0);
                CharSequence text = item.getText();
                if (text != null) {
                    return text.toString();
                }
            }
        }
        return "";
    }

    // `cx.haptic_feedback`: 0 click, 1 virtual key, 2 tick (the Pixel
    // Launcher's EFFECT_CLICK, VIRTUAL_KEY and low tick call sites).
    public void performHaptic(final int kind) {
        runOnUiThread(new Runnable() {
            public void run() {
                int constant = kind == 1 ? android.view.HapticFeedbackConstants.VIRTUAL_KEY
                    : kind == 2 ? android.view.HapticFeedbackConstants.CLOCK_TICK
                    : android.view.HapticFeedbackConstants.CONTEXT_CLICK;
                getWindow().getDecorView().performHapticFeedback(constant);
            }
        });
    }

    // `cx.open_url`: hand the URL to whatever the system opens it with.
    public void openUrl(final String url) {
        runOnUiThread(new Runnable() {
            public void run() {
                try {
                    Intent intent = new Intent(Intent.ACTION_VIEW, Uri.parse(url));
                    intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                    startActivity(intent);
                } catch (Exception e) {
                    Log.e("Makepad", "openUrl failed for " + url + ": " + e);
                }
            }
        });
    }

    // Copy a picked `content://` document into `dest` (a plain file the
    // app owns), so a process without a JVM can open it. Returns false
    // when the document cannot be read.
    public boolean copyContentUri(String uri, String dest) {
        try (java.io.InputStream in = getContentResolver().openInputStream(Uri.parse(uri));
             java.io.FileOutputStream out = new java.io.FileOutputStream(dest)) {
            if (in == null) {
                return false;
            }
            byte[] buffer = new byte[65536];
            int n;
            while ((n = in.read(buffer)) > 0) {
                out.write(buffer, 0, n);
            }
            return true;
        } catch (Exception e) {
            Log.e("Makepad", "copyContentUri failed for " + uri + ": " + e);
            return false;
        }
    }

    private String getApplicationName() {
        ApplicationInfo applicationInfo = getApplicationContext().getApplicationInfo();
        CharSequence appName = applicationInfo.loadLabel(getPackageManager());
        return appName.toString();
    }

    private int getApplicationIconResId() {
        ApplicationInfo applicationInfo = getApplicationContext().getApplicationInfo();
        return applicationInfo.icon;
    }

    public void showClipboardActions(final boolean hasSelection, final int left, final int top, final int right, final int bottom, final int keyboardShift) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                mHasSelection = hasSelection;
                mSelectionBounds[0] = left;
                mSelectionBounds[1] = top;
                mSelectionBounds[2] = right;
                mSelectionBounds[3] = bottom;
                mKeyboardShift = keyboardShift;

                // If ActionMode is already showing, finish it first
                if (mActionMode != null) {
                    mActionMode.finish();
                }

                // Start ActionMode with our callback
                // Use TYPE_FLOATING (API 23+) to show near finger, falls back to primary for older versions
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                    mActionMode = startActionMode(new ActionMode.Callback2() {
                        @Override
                        public boolean onCreateActionMode(ActionMode mode, Menu menu) {
                            return onCreateActionModeInternal(mode, menu);
                        }

                        @Override
                        public boolean onPrepareActionMode(ActionMode mode, Menu menu) {
                            return onPrepareActionModeInternal(mode, menu);
                        }

                        @Override
                        public boolean onActionItemClicked(ActionMode mode, MenuItem item) {
                            return onActionItemClickedInternal(mode, item);
                        }

                        @Override
                        public void onDestroyActionMode(ActionMode mode) {
                            onDestroyActionModeInternal(mode);
                        }

                        @Override
                        public void onGetContentRect(ActionMode mode, View view, android.graphics.Rect outRect) {
                            // The content rect tells Android what area to AVOID covering (not where to position)
                            // Android's FloatingToolbar will automatically position itself above or below this rect
                            // based on available screen space

                            // Use asymmetric padding: more above (for better spacing when popup appears above),
                            // less below (already looks good), and some on sides for visual balance
                            int topPadding = 16;      // More padding above pushes popup higher
                            int bottomPadding = 2;    // Minimal padding below (already good spacing)
                            int sidePadding = 2;      // Horizontal padding for visual balance

                            int left = mSelectionBounds[0] - sidePadding;
                            int top = mSelectionBounds[1] - topPadding;
                            int right = mSelectionBounds[2] + sidePadding;
                            int bottom = mSelectionBounds[3] + bottomPadding;

                            outRect.set(left, top, right, bottom);
                        }
                    }, ActionMode.TYPE_FLOATING);
                } else {
                    mActionMode = startActionMode(new ActionMode.Callback() {
                        @Override
                        public boolean onCreateActionMode(ActionMode mode, Menu menu) {
                            return onCreateActionModeInternal(mode, menu);
                        }

                        @Override
                        public boolean onPrepareActionMode(ActionMode mode, Menu menu) {
                            return onPrepareActionModeInternal(mode, menu);
                        }

                        @Override
                        public boolean onActionItemClicked(ActionMode mode, MenuItem item) {
                            return onActionItemClickedInternal(mode, item);
                        }

                        @Override
                        public void onDestroyActionMode(ActionMode mode) {
                            onDestroyActionModeInternal(mode);
                        }
                    });
                }
            }
        });
    }

    public void dismissClipboardActions() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mActionMode != null) {
                    mActionMode.finish();
                    mActionMode = null;
                }
            }
        });
    }

    // Helper methods for ActionMode callbacks (shared between Callback and Callback2)
    private boolean onCreateActionModeInternal(ActionMode mode, Menu menu) {
        // Add menu items: Copy, Cut, Paste, Select All
        menu.add(0, android.R.id.copy, 0, android.R.string.copy);
        menu.add(0, android.R.id.cut, 0, android.R.string.cut);
        menu.add(0, android.R.id.paste, 0, android.R.string.paste);
        menu.add(0, android.R.id.selectAll, 0, android.R.string.selectAll);
        return true;
    }

    private boolean onPrepareActionModeInternal(ActionMode mode, Menu menu) {
        boolean hasSelection = mHasSelection;
        boolean hasClipboard = false;

        ClipboardManager clipboard = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
        if (clipboard.hasPrimaryClip()) {
            hasClipboard = true;
        }

        MenuItem copyItem = menu.findItem(android.R.id.copy);
        MenuItem cutItem = menu.findItem(android.R.id.cut);
        MenuItem pasteItem = menu.findItem(android.R.id.paste);

        if (copyItem != null) copyItem.setVisible(hasSelection);
        if (cutItem != null) cutItem.setVisible(hasSelection);
        if (pasteItem != null) pasteItem.setVisible(hasClipboard);

        return true;
    }

    private boolean onActionItemClickedInternal(ActionMode mode, MenuItem item) {
        int id = item.getItemId();

        if (id == android.R.id.copy) {
            MakepadNative.onClipboardAction("copy");
            mode.finish();
            return true;
        } else if (id == android.R.id.cut) {
            MakepadNative.onClipboardAction("cut");
            mode.finish();
            return true;
        } else if (id == android.R.id.paste) {
            String content = pasteFromClipboard();
            MakepadNative.onClipboardPaste(content);
            mode.finish();
            return true;
        } else if (id == android.R.id.selectAll) {
            MakepadNative.onClipboardAction("select_all");
            // Sync Java-side selection with Rust so backspace/delete will work
            // This updates mEditable's selection and notifies the IME
            view.selectAllInEditable();
            mode.finish();
            return true;
        }
        return false;
    }

    private void onDestroyActionModeInternal(ActionMode mode) {
        mActionMode = null;
        mHasSelection = false;
    }

    private View.OnTouchListener createSelectionHandleDragListener(final int handleKind) {
        return new View.OnTouchListener() {
            private final int[] rootLocation = new int[2];

            @Override
            public boolean onTouch(View v, MotionEvent event) {
                if (mRootLayout == null) {
                    return false;
                }
                mRootLayout.getLocationOnScreen(rootLocation);
                float absX = event.getRawX() - rootLocation[0];
                float absY = event.getRawY() - rootLocation[1];
                int action = event.getActionMasked();

                if (action == MotionEvent.ACTION_DOWN) {
                    setSelectionHandlePosition(v, absX, absY);
                    MakepadNative.onSelectionHandleDrag(handleKind, SELECTION_DRAG_BEGIN, absX, absY, event.getEventTime());
                    return true;
                }
                if (action == MotionEvent.ACTION_MOVE) {
                    setSelectionHandlePosition(v, absX, absY);
                    MakepadNative.onSelectionHandleDrag(handleKind, SELECTION_DRAG_MOVE, absX, absY, event.getEventTime());
                    return true;
                }
                if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
                    setSelectionHandlePosition(v, absX, absY);
                    MakepadNative.onSelectionHandleDrag(handleKind, SELECTION_DRAG_END, absX, absY, event.getEventTime());
                    return true;
                }
                return false;
            }
        };
    }

    private void setSelectionHandlePosition(View handle, float x, float y) {
        if (handle == null) {
            return;
        }
        handle.setX(x - (mSelectionHandleSizePx * 0.5f));
        handle.setY(y - (mSelectionHandleSizePx * 0.5f));
    }

    public void showSelectionHandles(final float startX, final float startY, final float endX, final float endY) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mSelectionHandleOverlay == null || mSelectionHandleStart == null || mSelectionHandleEnd == null) {
                    return;
                }
                mSelectionHandleOverlay.setVisibility(View.VISIBLE);
                setSelectionHandlePosition(mSelectionHandleStart, startX, startY);
                setSelectionHandlePosition(mSelectionHandleEnd, endX, endY);
                mSelectionHandleStart.setVisibility(View.VISIBLE);
                mSelectionHandleEnd.setVisibility(View.VISIBLE);
                mSelectionHandleOverlay.bringToFront();
            }
        });
    }

    public void updateSelectionHandles(final float startX, final float startY, final float endX, final float endY) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mSelectionHandleOverlay == null || mSelectionHandleStart == null || mSelectionHandleEnd == null) {
                    return;
                }
                mSelectionHandleOverlay.setVisibility(View.VISIBLE);
                setSelectionHandlePosition(mSelectionHandleStart, startX, startY);
                setSelectionHandlePosition(mSelectionHandleEnd, endX, endY);
                mSelectionHandleStart.setVisibility(View.VISIBLE);
                mSelectionHandleEnd.setVisibility(View.VISIBLE);
            }
        });
    }

    public void hideSelectionHandles() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mSelectionHandleOverlay == null || mSelectionHandleStart == null || mSelectionHandleEnd == null) {
                    return;
                }
                mSelectionHandleStart.setVisibility(View.GONE);
                mSelectionHandleEnd.setVisibility(View.GONE);
                mSelectionHandleOverlay.setVisibility(View.GONE);
            }
        });
    }

    public void requestHttp(long id, long metadataId, String url, String method, String headers, byte[] body) {
        try {
            MakepadNetwork network = new MakepadNetwork();

            CompletableFuture<HttpResponse> future = network.performHttpRequest(url, method, headers, body);

            future.thenAccept(response -> {
                runOnUiThread(() -> MakepadNative.onHttpResponse(id, metadataId, response.getStatusCode(), response.getHeaders(), response.getBody()));
            }).exceptionally(ex -> {
                runOnUiThread(() -> MakepadNative.onHttpRequestError(id, metadataId, ex.toString()));
                return null;
            });
        } catch (Exception e) {
            MakepadNative.onHttpRequestError(id, metadataId, e.toString());
        }
    }

    public void openWebSocket(long id, String url, long callback) {
        MakepadWebSocket webSocket = new MakepadWebSocket(id, url, callback);
        mActiveWebsockets.put(id, webSocket);
        webSocket.connect();

        if (webSocket.isConnected()) {
            MakepadWebSocketReader reader = new MakepadWebSocketReader(this, webSocket);
            mWebSocketsHandler.post(reader);
            mActiveWebsocketsReaders.put(id, reader);
        } else {
            Log.e("Makepad", "openWebSocket failed id=" + id + " url=" + url);
        }
    }

    public void sendWebSocketMessage(long id, byte[] message) {
      
        MakepadWebSocket webSocket = mActiveWebsockets.get(id);
        if (webSocket != null) {
            webSocket.sendMessage(message);
        }
    }

    public void closeWebSocket(long id) {
        
        MakepadWebSocket socket = mActiveWebsockets.get(id);
        if (socket != null) {
            socket.closeSocketAndClearCallback();
        }
        MakepadWebSocketReader reader = mActiveWebsocketsReaders.get(id);
        if (reader != null) {
            mWebSocketsHandler.removeCallbacks(reader);
        }
        
        mActiveWebsocketsReaders.remove(id);
        mActiveWebsockets.remove(id);
    }

    public boolean openSocketStream(long id, String host, int port, boolean useTls, boolean ignoreSslCert) {
        MakepadSocketStream socket = new MakepadSocketStream();
        if (!socket.connect(host, port, useTls, ignoreSslCert)) {
            return false;
        }
        mActiveSocketStreams.put(id, socket);
        return true;
    }

    /** Into dst (a direct buffer over native memory): bytes moved, 0 on a timeout, -1 ended. */
    public int socketStreamReadInto(long id, java.nio.ByteBuffer dst) {
        MakepadSocketStream socket = mActiveSocketStreams.get(id);
        if (socket == null) {
            return -1;
        }
        return socket.readInto(dst);
    }

    public byte[] socketStreamPeerCertificate(long id) {
        MakepadSocketStream socket = mActiveSocketStreams.get(id);
        if (socket == null) {
            return null;
        }
        return socket.peerCertificate();
    }

    public int socketStreamWrite(long id, byte[] message) {
        MakepadSocketStream socket = mActiveSocketStreams.get(id);
        if (socket == null) {
            return -1;
        }
        return socket.write(message);
    }

    public void socketStreamSetReadTimeout(long id, int timeoutMs) {
        MakepadSocketStream socket = mActiveSocketStreams.get(id);
        if (socket != null) {
            socket.setReadTimeout(timeoutMs);
        }
    }

    public void socketStreamSetWriteTimeout(long id, int timeoutMs) {
        MakepadSocketStream socket = mActiveSocketStreams.get(id);
        if (socket != null) {
            socket.setWriteTimeout(timeoutMs);
        }
    }

    public void closeSocketStream(long id) {
        MakepadSocketStream socket = mActiveSocketStreams.get(id);
        if (socket != null) {
            socket.close();
            mActiveSocketStreams.remove(id);
        }
    }

    public void webSocketConnectionDone(long id, long callback) {
        mActiveWebsockets.remove(id);
        MakepadNative.onWebSocketClosed(callback);
    }

    public String[] getAudioDevices(long flag){
        try{

            AudioManager am = (AudioManager)this.getSystemService(Context.AUDIO_SERVICE);
            AudioDeviceInfo[] devices = null;
            ArrayList<String> out = new ArrayList<String>();
            if(flag == 0){
                devices = am.getDevices(AudioManager.GET_DEVICES_INPUTS);
            }
            else{
                devices = am.getDevices(AudioManager.GET_DEVICES_OUTPUTS);
            }
            for(AudioDeviceInfo device: devices){
                int[] channel_counts = device.getChannelCounts();
                for(int cc: channel_counts){
                    out.add(String.format(
                        "%d$$%d$$%d$$%s",
                        device.getId(),
                        device.getType(),
                        cc,
                        device.getProductName().toString()
                    ));
                }
            }
            return out.toArray(new String[0]);
        }
        catch(Exception e){
            Log.e("Makepad", "exception: " + e.getMessage());
            Log.e("Makepad", "exception: " + e.toString());
            return null;
        }
    }

    @SuppressWarnings("deprecation")
    public void openAllMidiDevices(long delay){
        Runnable runnable = () -> {
            try{
                BluetoothManager bm = (BluetoothManager) this.getSystemService(Context.BLUETOOTH_SERVICE);
                BluetoothAdapter ba = bm.getAdapter();
                Set<BluetoothDevice> bluetooth_devices = ba.getBondedDevices();
                ArrayList<String> bt_names = new ArrayList<String>();
                MidiManager mm = (MidiManager)this.getSystemService(Context.MIDI_SERVICE);
                for(BluetoothDevice device: bluetooth_devices){
                    if(device.getType() == BluetoothDevice.DEVICE_TYPE_LE){
                        String name =device.getName();
                        bt_names.add(name);
                        mm.openBluetoothDevice(device, this, mHandler);
                    }
                }
                // this appears to give you nonworking BLE midi devices. So we skip those by name (not perfect but ok)
                for (MidiDeviceInfo info : mm.getDevices()){
                    String name = info.getProperties().getCharSequence(MidiDeviceInfo.PROPERTY_NAME).toString();
                    boolean found = false;
                    for (String bt_name : bt_names){
                        if (bt_name.equals(name)){
                            found = true;
                            break;
                        }
                    }
                    if(!found){
                        mm.openDevice(info, this, mHandler);
                    }
                }
            }
            catch(Exception e){
                Log.e("Makepad", "exception: " + e.getMessage());
                Log.e("Makepad", "exception: " + e.toString());
            }
        };
        if(delay != 0){
            mHandler.postDelayed(runnable, delay);
        }
        else{ // run now
            runnable.run();
        }
    }

    public void onDeviceOpened(MidiDevice device) {
        if(device == null){
            return;
        }
        MidiDeviceInfo info = device.getInfo();
        if(info != null){
            String name = info.getProperties().getCharSequence(MidiDeviceInfo.PROPERTY_NAME).toString();
            MakepadNative.onMidiDeviceOpened(name, device);
        }
    }

    // location (Cx::start_location_updates). Static, so a recreated activity can still stop it.
    private static LocationManager mLocationManager;
    private static LocationListener mLocationListener;

    private static class MakepadLocationListener implements LocationListener {
        @Override
        public void onLocationChanged(Location loc) {
            sendLocationUpdate(loc);
        }
        @Override public void onStatusChanged(String provider, int status, Bundle extras) {}
        @Override public void onProviderEnabled(String provider) {}
        @Override public void onProviderDisabled(String provider) {}
    }

    private static void sendLocationUpdate(Location loc) {
        MakepadNative.onLocationUpdate(
            loc.getLongitude(), loc.getLatitude(), loc.getAccuracy(),
            loc.hasAltitude(), loc.getAltitude(),
            loc.hasSpeed(), loc.getSpeed(),
            loc.hasBearing(), loc.getBearing(),
            loc.getTime());
    }

    public void startLocationUpdates(final long minIntervalMs, final float minDistanceM) {
        runOnUiThread(() -> {
            if (mLocationListener != null) {
                return; // already running
            }
            try {
                mLocationManager = (LocationManager) getApplicationContext().getSystemService(Context.LOCATION_SERVICE);
                if (mLocationManager == null) {
                    MakepadNative.onLocationError(2, "no location service");
                    return;
                }
                LocationListener listener = new MakepadLocationListener();
                boolean any = false;
                if (mLocationManager.isProviderEnabled(LocationManager.GPS_PROVIDER)) {
                    mLocationManager.requestLocationUpdates(
                        LocationManager.GPS_PROVIDER, minIntervalMs, minDistanceM,
                        listener, Looper.getMainLooper());
                    any = true;
                }
                if (mLocationManager.isProviderEnabled(LocationManager.NETWORK_PROVIDER)) {
                    mLocationManager.requestLocationUpdates(
                        LocationManager.NETWORK_PROVIDER, minIntervalMs, minDistanceM,
                        listener, Looper.getMainLooper());
                    any = true;
                }
                if (!any) {
                    MakepadNative.onLocationError(2, "location providers disabled");
                    return;
                }
                mLocationListener = listener;
                // seed with the last known fix so the app has a position immediately
                Location last = mLocationManager.getLastKnownLocation(LocationManager.GPS_PROVIDER);
                if (last == null) {
                    last = mLocationManager.getLastKnownLocation(LocationManager.NETWORK_PROVIDER);
                }
                if (last != null) {
                    sendLocationUpdate(last);
                }
            }
            catch (SecurityException e) {
                mLocationListener = null;
                MakepadNative.onLocationError(1, "location permission missing");
            }
            catch (Exception e) {
                mLocationListener = null;
                MakepadNative.onLocationError(2, e.toString());
            }
        });
    }

    public void stopLocationUpdates() {
        runOnUiThread(() -> {
            try {
                if (mLocationManager != null && mLocationListener != null) {
                    mLocationManager.removeUpdates(mLocationListener);
                }
            }
            catch (Exception e) {
                Log.e("Makepad", "stopLocationUpdates: " + e.toString());
            }
            mLocationListener = null;
        });
    }

    // The OS speech engines (makepad-system-speech). Everything real lives in
    // MakepadSpeech; these are just the names the JNI side resolves on the
    // activity, because a natively attached thread's class loader cannot find
    // app classes with FindClass.
    private MakepadSpeech mSpeech;

    private synchronized MakepadSpeech speech() {
        if (mSpeech == null) {
            mSpeech = new MakepadSpeech(this);
        }
        return mSpeech;
    }

    public boolean speechSttAvailable() {
        return speech().sttAvailable();
    }

    public void speechSttStart(long session, String languageTag, boolean partial, boolean preferOffline) {
        speech().sttStart(session, languageTag, partial, preferOffline);
    }

    public void speechSttStop(long session) {
        speech().sttStop(session);
    }

    public boolean speechTtsAvailable() {
        return speech().ttsAvailable();
    }

    public String[] speechTtsVoices() {
        return speech().ttsVoices();
    }

    public byte[] speechTtsSynthesize(String text, String voiceName, String languageTag, float rate, float pitch) {
        return speech().ttsSynthesize(text, voiceName, languageTag, rate, pitch);
    }

    public String speechTtsLastError() {
        return speech().ttsLastError();
    }

    public void applyNativeCameraLayer(final long layerId, final int left, final int top,
            final int right, final int bottom, final int clipLeft, final int clipTop,
            final int clipRight, final int clipBottom, final boolean visible, final float opacity) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (mCameraPreviewOverlay == null) return;
                CameraPreviewSurface preview = mCameraPreviewViews.get(layerId);
                if (preview == null) {
                    if (!visible) return;
                    preview = new CameraPreviewSurface(MakepadActivity.this, layerId);
                    mCameraPreviewViews.put(layerId, preview);
                    mCameraPreviewOverlay.addView(preview);
                }
                FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(
                    Math.max(1, right - left), Math.max(1, bottom - top));
                lp.leftMargin = left;
                lp.topMargin = top;
                preview.setLayoutParams(lp);
                preview.setClipBounds(new android.graphics.Rect(clipLeft, clipTop, clipRight, clipBottom));
                preview.setAlpha(opacity);
                preview.setVisibility(visible ? View.VISIBLE : View.INVISIBLE);
            }
        });
    }

    public void detachNativeCameraLayer(final long videoId) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                CameraPreviewSurface preview = mCameraPreviewViews.remove(videoId);
                if (preview != null && mCameraPreviewOverlay != null) {
                    mCameraPreviewOverlay.removeView(preview);
                }
            }
        });
    }

    private static boolean codecLooksSoftware(MediaCodecInfo info) {
        if (Build.VERSION.SDK_INT >= 29) {
            if (info.isSoftwareOnly()) return true;
            if (info.isHardwareAccelerated()) return false;
        }
        String name = info.getName().toLowerCase();
        return name.startsWith("omx.google.") || name.startsWith("c2.android.") || name.contains("sw");
    }

    private static boolean codecLooksHardware(MediaCodecInfo info) {
        if (Build.VERSION.SDK_INT >= 29) {
            if (info.isHardwareAccelerated()) return true;
            if (info.isSoftwareOnly()) return false;
        }
        return !codecLooksSoftware(info);
    }

    public int[] queryH264CodecSupport() {
        boolean encHw = false;
        boolean encSw = false;
        boolean decHw = false;
        boolean decSw = false;
        int maxWidth = 0;
        int maxHeight = 0;
        int maxFps = 0;
        int maxBitrate = 0;
        int widthAlign = 2;
        int heightAlign = 2;

        try {
            MediaCodecList list = new MediaCodecList(MediaCodecList.ALL_CODECS);
            for (MediaCodecInfo info : list.getCodecInfos()) {
                String[] types = info.getSupportedTypes();
                boolean supportsAvc = false;
                for (String t : types) {
                    if ("video/avc".equalsIgnoreCase(t)) {
                        supportsAvc = true;
                        break;
                    }
                }
                if (!supportsAvc) {
                    continue;
                }

                boolean hw = codecLooksHardware(info);
                boolean sw = codecLooksSoftware(info);

                boolean probeOk = false;
                MediaCodec codec = null;
                try {
                    codec = MediaCodec.createByCodecName(info.getName());
                    probeOk = codec != null;
                } catch (Throwable ignored) {
                    probeOk = false;
                } finally {
                    if (codec != null) {
                        try { codec.release(); } catch (Throwable ignored) {}
                    }
                }
                if (!probeOk) {
                    continue;
                }

                try {
                    MediaCodecInfo.CodecCapabilities caps = info.getCapabilitiesForType("video/avc");
                    if (caps != null && caps.getVideoCapabilities() != null) {
                        MediaCodecInfo.VideoCapabilities vc = caps.getVideoCapabilities();
                        maxWidth = Math.max(maxWidth, vc.getSupportedWidths().getUpper().intValue());
                        maxHeight = Math.max(maxHeight, vc.getSupportedHeights().getUpper().intValue());
                        maxBitrate = Math.max(maxBitrate, vc.getBitrateRange().getUpper().intValue());
                        maxFps = Math.max(maxFps, vc.getSupportedFrameRates().getUpper().intValue());
                        widthAlign = Math.max(widthAlign, vc.getWidthAlignment());
                        heightAlign = Math.max(heightAlign, vc.getHeightAlignment());
                    }
                } catch (Throwable ignored) {}

                if (info.isEncoder()) {
                    if (hw) encHw = true;
                    if (sw) encSw = true;
                } else {
                    if (hw) decHw = true;
                    if (sw) decSw = true;
                }
            }
        } catch (Throwable ignored) {}

        return new int[] {
            encHw ? 1 : 0,
            encSw ? 1 : 0,
            decHw ? 1 : 0,
            decSw ? 1 : 0,
            maxWidth,
            maxHeight,
            maxFps,
            maxBitrate,
            widthAlign,
            heightAlign,
        };
    }

    /// The largest frame the HEVC encoder that MediaCodec.createEncoderByType("video/hevc") picks
    /// (the first one in the regular list) takes: its width (which == 0) or height (which == 1),
    /// 0 when there is none. The image tile libraries size their pages to fit it.
    private android.net.wifi.WifiManager.WifiLock lowLatencyWifi;

    /// The low-latency Wi-Fi mode while `on` (WIFI_MODE_FULL_LOW_LATENCY where the system has
    /// it, else full high-performance): no power save and no background scans.
    public void networkLowLatency(boolean on) {
        try {
            if (on && lowLatencyWifi == null) {
                android.net.wifi.WifiManager wifi = (android.net.wifi.WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
                if (wifi == null) return;
                int mode = Build.VERSION.SDK_INT >= 29 ? 4 : 3;
                lowLatencyWifi = wifi.createWifiLock(mode, "makepad low latency");
                lowLatencyWifi.setReferenceCounted(false);
                lowLatencyWifi.acquire();
                Log.i("Makepad", "low-latency Wi-Fi " + (lowLatencyWifi.isHeld() ? "held" : "not held"));
            } else if (!on && lowLatencyWifi != null) {
                lowLatencyWifi.release();
                lowLatencyWifi = null;
            }
        } catch (Exception e) {
            Log.e("Makepad", "low-latency Wi-Fi: " + e);
        }
    }

    public int hevcEncoderMaxSize(int which) {
        try {
            MediaCodecList list = new MediaCodecList(MediaCodecList.REGULAR_CODECS);
            for (MediaCodecInfo info : list.getCodecInfos()) {
                if (!info.isEncoder()) continue;
                for (String t : info.getSupportedTypes()) {
                    if (!"video/hevc".equalsIgnoreCase(t)) continue;
                    MediaCodecInfo.VideoCapabilities vc = info.getCapabilitiesForType(t).getVideoCapabilities();
                    if (vc == null) return 0;
                    int w = vc.getSupportedWidths().getUpper().intValue();
                    int h = vc.getSupportedHeights().getUpper().intValue();
                    // The widest frame the encoder takes at its tallest height, and the other way:
                    // the upper bounds alone may not be a supported pair (3840 wide and 3840 tall,
                    // but not 3840x3840).
                    int align = Math.max(2, vc.getHeightAlignment());
                    if (which == 0) {
                        while (h > align && !vc.isSizeSupported(w, h)) h -= align;
                        return w;
                    }
                    while (h > align && !vc.isSizeSupported(w, h)) h -= align;
                    return h;
                }
            }
        } catch (Throwable ignored) {}
        return 0;
    }

    public void prepareVideoPlayback(long videoId, Object source, int externalTextureHandle, boolean autoplay, boolean shouldLoop) {
        // A destroyed activity has already shut its video thread down.
        if (mVideoPlaybackHandler == null) {
            return;
        }
        VideoPlayer VideoPlayer = new VideoPlayer(this, videoId);
        VideoPlayer.setSource(source);
        VideoPlayer.setExternalTextureHandle(externalTextureHandle);
        VideoPlayer.setAutoplay(autoplay);
        VideoPlayer.setShouldLoop(shouldLoop);
        VideoPlayerRunnable runnable = new VideoPlayerRunnable(VideoPlayer);

        mVideoPlayerRunnables.put(videoId, runnable);
        mVideoPlaybackHandler.post(runnable);
    }

    public void beginVideoPlayback(long videoId) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.get(videoId);
        if(runnable != null) {
            runnable.beginPlayback();
        }
    }

    public void pauseVideoPlayback(long videoId) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.get(videoId);
        if(runnable != null) {
            runnable.pausePlayback();
        }
    }

    public void resumeVideoPlayback(long videoId) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.get(videoId);
        if(runnable != null) {
            runnable.resumePlayback();
        }
    }

    public void muteVideoPlayback(long videoId) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.get(videoId);
        if(runnable != null) {
            runnable.mute();
        }
    }

    public void unmuteVideoPlayback(long videoId) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.get(videoId);
        if(runnable != null) {
            runnable.unmute();
        }
    }

    public void setVideoPlaybackRate(long videoId, double rate) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.get(videoId);
        if(runnable != null) {
            runnable.setPlaybackRate(rate);
        }
    }

    public void seekVideoPlayback(long videoId, long positionMs) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.get(videoId);
        if(runnable != null) {
            runnable.seekToPosition(positionMs);
        }
    }

    public long getVideoPlaybackPosition(long videoId) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.get(videoId);
        if(runnable != null) {
            return runnable.getCurrentPositionMs();
        }
        return 0;
    }

    public void cleanupVideoPlaybackResources(long videoId) {
        VideoPlayerRunnable runnable = mVideoPlayerRunnables.remove(videoId);
        if(runnable != null) {
            runnable.cleanupVideoPlaybackResources();
            runnable = null;
        }
    }
    
                
    public boolean isEmulator() {
        // hints that the app is running on emulator
        return Build.MODEL.startsWith("sdk")
            || "google_sdk".equals(Build.MODEL)
            || Build.MODEL.contains("Emulator")
            || Build.MODEL.contains("Android SDK")
            || Build.MODEL.toLowerCase().contains("droid4x")
            || Build.FINGERPRINT.startsWith("generic")
            || Build.PRODUCT == "sdk"
            || Build.PRODUCT == "google_sdk"
            || (Build.BRAND.startsWith("generic") && Build.DEVICE.startsWith("generic"));
    }
    
    

    @SuppressWarnings("deprecation")
    public float getDeviceRefreshRate() {
        float refreshRate = 60.0f;  // Default to a common refresh rate

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            // Use getDisplay() API on Android 11 and above
            Display display = getDisplay();
            if (display != null) {
                refreshRate = display.getRefreshRate();
            }
        } else {
            // Use the old method for Android 10 and below
            WindowManager windowManager = (WindowManager) getSystemService(Context.WINDOW_SERVICE);
            if (windowManager != null) {
                Display display = windowManager.getDefaultDisplay();
                refreshRate = display.getRefreshRate();
            }
        }

        return refreshRate;
    }

    // Some Android skins, like OxygenOS, hold apps to 60Hz unless their window asks for a faster
    // display mode, so Rust turns this on while the user interacts or content keeps moving.
    public void setFrameRateBoost(final boolean boost) {
        // Always posted, never run inline on the UI thread, so the calls apply in the order Rust made them.
        mHandler.post(() -> {
            Display display = getWindow().getDecorView().getDisplay();
            int modeId = 0;
            if (boost && display != null) {
                try {
                    Display.Mode current = display.getMode();
                    Display.Mode topMode = current;
                    boolean hasOtherRefreshRates = false;
                    for (Display.Mode mode : display.getSupportedModes()) {
                        if (mode.getPhysicalWidth() != current.getPhysicalWidth()
                            || mode.getPhysicalHeight() != current.getPhysicalHeight()) {
                            continue;
                        }
                        hasOtherRefreshRates |= mode.getRefreshRate() != current.getRefreshRate();
                        if (mode.getRefreshRate() > topMode.getRefreshRate()) {
                            topMode = mode;
                        }
                    }
                    // With just one refresh rate there's nothing to boost to, and setting a mode costs a relayout.
                    if (hasOtherRefreshRates) {
                        modeId = topMode.getModeId();
                    }
                } catch (IllegalStateException e) {
                    // getMode() throws if the display's info is ever out of sync, and a boost isn't worth a crash.
                    return;
                }
            }
            WindowManager.LayoutParams params = getWindow().getAttributes();
            if (params.preferredDisplayModeId != modeId) {
                params.preferredDisplayModeId = modeId;
                getWindow().setAttributes(params);
            }
        });
    }
}
