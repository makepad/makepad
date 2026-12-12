package dev.makepad.android;

import android.app.Service;
import android.content.Intent;
import android.os.IBinder;

/**
 * Keeps the process out of the cached state while Rust finishes work a broadcast started.
 * It's a plain started service that shows nothing; MakepadBackground starts and stops it.
 */
public final class MakepadKeepAliveService extends Service {
    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        MakepadNative.onProcessStart(getApplicationContext());
        MakepadBackground.onServiceStarted(this, startId);
        return START_NOT_STICKY;
    }

    @Override
    public void onDestroy() {
        MakepadBackground.onServiceDestroyed(this);
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
