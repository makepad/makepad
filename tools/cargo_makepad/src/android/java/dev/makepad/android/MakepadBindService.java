package dev.makepad.android;

import android.app.Service;
import android.content.Intent;
import android.os.Binder;
import android.os.IBinder;

/**
 * Gives this app the importance of another app that binds it, like a UnifiedPush distributor
 * before it sends a message, so that it may start {@link MakepadKeepAliveService} for the message.
 */
public class MakepadBindService extends Service {
    private final IBinder binder = new Binder();

    @Override
    public IBinder onBind(Intent intent) {
        return binder;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        // Any app can also start it, which would keep the process running for nothing.
        stopSelf(startId);
        return START_NOT_STICKY;
    }
}
