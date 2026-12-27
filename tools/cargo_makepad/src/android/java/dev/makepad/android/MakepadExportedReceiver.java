package dev.makepad.android;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ResolveInfo;
import android.os.SystemClock;
import android.util.Log;

/**
 * Like {@link MakepadReceiver}, for broadcasts from other apps, which are untrusted input. It drops those
 * that its intent filter doesn't list, since any app can still send them to it by naming this class.
 */
public class MakepadExportedReceiver extends BroadcastReceiver {
    @Override
    @SuppressWarnings("deprecation")
    public void onReceive(Context context, Intent intent) {
        long receivedAt = SystemClock.uptimeMillis();
        Intent query = new Intent(intent.getAction()).setPackage(context.getPackageName());
        for (ResolveInfo info : context.getPackageManager().queryBroadcastReceivers(query, 0)) {
            if (info.activityInfo.name.equals(getClass().getName())) {
                MakepadBackground.onReceive(context, intent, goAsync(), receivedAt);
                return;
            }
        }
        Log.w("Makepad", getClass().getSimpleName() + " dropped a broadcast that isn't in its intent filter: " + intent.getAction());
    }
}
