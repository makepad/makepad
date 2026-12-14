package dev.makepad.android;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.os.SystemClock;

/**
 * Hands broadcasts to the Rust handler registered for their action. Declared in the manifest,
 * so Android starts the process for a broadcast even after it died.
 */
public final class MakepadReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context context, Intent intent) {
        long receivedAt = SystemClock.uptimeMillis();
        Context appContext = context.getApplicationContext();
        MakepadNative.onProcessStart(appContext);
        MakepadBackground.dispatchBroadcast(appContext, intent, goAsync(), receivedAt);
    }
}
