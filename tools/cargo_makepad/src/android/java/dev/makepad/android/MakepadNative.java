package dev.makepad.android;

import android.content.Context;
import android.content.Intent;
import android.view.Surface;
import android.view.MotionEvent;

public class MakepadNative {
    // Every makepad component calls in here first, so the library loads whatever starts the process.
    static {
        System.loadLibrary("makepad");
    }

    // process start, for every component, intents for MakepadBackground and MakepadIntentActivity,
    // then works and jobs for MakepadBackground
    public static native void onProcessStart(Context appContext);
    public static native long onIntent(Intent intent, int source, long workId);
    public static native void onWorkExpiring(long rustWork);
    public static native void dropWork(long rustWork);
    public static native long onJobStart(int jobId, long javaJobId);
    public static native boolean onJobStopping(long rustJob);
    public static native void dropJob(long rustJob);

    // ABI checked against the Android adapter's single Rust native table at registration.
    public static native Object[] a11yNode(int virtualId);
    public static native long a11yAction(int virtualId, int action, String text, int start, int end, float value, boolean wait);
    public static native int a11yHitTest(float x, float y);
    public static native int a11yFindFocus(int focus);
    public static native void a11yState(boolean enabled, boolean touchExploration);
    public static native void onNativeLayerState(int session, long id, int what, long a, long b, String text);
    public static native boolean commitNativeLayerFrame(long ticket, Object transaction, Object[] surfaces, int originX, int originY);
    public static native void discardNativeLayerFrame(long ticket);
    public static native void releaseNativeLayerSurfaces(Object[] surfaces);
    // belongs to MakepadActivity class
    public native static void activityOnCreate(Object activity);
    public native static void activityOnStart();
    public native static void activityOnResume();
    public native static void activityOnPause();
    public native static void activityOnStop();
    public native static void activityOnDestroy();
    public native static void activityOnWindowFocusChanged(boolean has_focus);
    public static native void onAndroidParams(String cache_path, String data_path, float density, boolean isEmulator, String androidVersion, String buildNumber,
        String appBuild, boolean nightMode);

    public static native void onNightModeChanged(boolean nightMode);
    public static native void onDisplayRotation(int rotation);
    public static native void onAppHalBackend(String backend);

    public native static void initChoreographer(float deviceRefreshRate, int sdkVersion);

    public native static void onBackPressed();
    public native static void onBackGesture(int state, float touchX, float touchY, float progress, int edge, long timeMillis);

    // belongs to QuadSurface class
    public native static void surfaceOnSurfaceCreated(Surface surface);
    public native static void surfaceOnSurfaceDestroyed(Surface surface);
    public static native void surfaceOnLongClick(float x, float y, int pointerId, long timeMillis);
    public static native void surfaceOnTouch(MotionEvent event);
    // A move's batched samples, oldest first (`historyIndex`), and then the
    // event itself, each with its time in nanoseconds (uptime clock).
    public static native void surfaceOnTouchHistory(MotionEvent event, int historyIndex, long timeNanos);
    public static native void surfaceOnTouchNanos(MotionEvent event, long timeNanos);
    public native static void surfaceOnSurfaceChanged(Surface surface, int width, int height);
    public native static void surfaceOnKeyDown(int keycode, int meta_state, boolean is_repeat);
    public native static void surfaceOnKeyUp(int keycode, int meta_state);
    public native static void surfaceOnCharacter(int character);
    public native static void surfaceOnResizeTextIME(int keyboard_height, boolean is_open);
    public native static void surfaceOnPhysicalKeyboardChanged(boolean connected);
    public native static void surfaceOnSafeAreaInsets(float top, float right, float bottom, float left);

    // networking
    public native static void onHttpResponse(long id, long metadata_id, int status_code, String headers, byte[] body);
    public native static void onHttpRequestError(long id, long metadata_id, String error);
    public native static void onWebSocketMessage(byte[] message, long callback);
    public native static void onWebSocketClosed(long callback);
    public native static void onWebSocketError(String error, long callback);

    // clipboard
    public native static void onClipboardAction(String action);
    public native static void onClipboardPaste(String content);

    // selection handles
    public native static void onSelectionHandleDrag(int handle, int phase, float x, float y, long timeMillis);

    // IME events - unified text state notification (Java→Rust)
    // Called when IME changes text (composition, commit, delete, selection change)
    public native static void onImeTextStateChanged(
        String fullText,
        int selectionStart,
        int selectionEnd,
        int composingStart,
        int composingEnd
    );

    // IME editor action (for single-line inputs: Done, Go, Search, etc.)
    // Called when user presses the action button on the soft keyboard
    public native static void onImeEditorAction(int actionCode);

    // The activity was asked to open something (an ACTION_VIEW URI, a file
    // as its path, or ACTION_SEND text): Event::AppOpen.
    public native static void onAppOpen(String item, boolean isPath, boolean atLaunch);

    // midi
    public native static void onMidiDeviceOpened(String name, Object midi_device);
    
    // file and folder dialogs (Storage Access Framework).
    // An empty uris array means the user cancelled.
    public native static void onFileDialogResult(int requestCode, String[] uris);

    // permissions
    public native static void onPermissionResult(String permission, int requestId, int status);

    // location
    public native static void onLocationUpdate(
        double longitude, double latitude, float accuracy,
        boolean hasAltitude, double altitude,
        boolean hasSpeed, float speed,
        boolean hasBearing, float bearing,
        long timeMillis);
    public native static void onLocationError(int code, String message);

    // video playback
    public static native void onVideoPlaybackPrepared(long videoId, int videoWidth, int videoHeight, long duration, VideoPlayer surfaceTexture);
    public static native void onVideoPlaybackCompleted(long videoId);
    public static native void onVideoPlayerReleased(long videoId);
    public static native void onVideoDecodingError(long videoId, String error);
    public static native void onH264EncoderPacket(long encoderId, long ptsUs, int flags, byte[] data);
    public static native void onH264EncoderError(long encoderId, String error);
    public static native void onCameraPreviewSurfaceReady(long videoId, Surface surface, int width, int height);
    public static native void onCameraPreviewSurfaceDestroyed(long videoId);
}
