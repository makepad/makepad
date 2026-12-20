package dev.makepad.android;

import android.app.Service;
import android.content.Intent;
import android.os.IBinder;

/**
 * Keeps the process alive past a broadcast's time while the app's Rust holds work the broadcast
 * started ({@link MakepadReceiver}); it stops itself once no work is held. An app that declares
 * the receiver declares it too, not exported:
 *
 * <pre>
 * &lt;service
 *     android:name="dev.makepad.android.MakepadKeepAliveService"
 *     android:exported="false" /&gt;
 * </pre>
 */
public class MakepadKeepAliveService extends Service {
    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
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
