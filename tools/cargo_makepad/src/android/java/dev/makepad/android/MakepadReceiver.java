package dev.makepad.android;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.os.SystemClock;

/**
 * Hands each broadcast to the Rust handler the app registered for its action
 * (`makepad_android_state::register_intent_handler`), holding the broadcast while the handler
 * keeps its keep-alive. An app declares it in its `AndroidManifest.xml.template`, with the
 * actions it handles:
 *
 * <pre>
 * &lt;receiver
 *     android:name="dev.makepad.android.MakepadReceiver"
 *     android:exported="false"&gt;
 *     &lt;intent-filter&gt;
 *         &lt;action android:name="{package_id}.MY_ACTION" /&gt;
 *     &lt;/intent-filter&gt;
 * &lt;/receiver&gt;
 * &lt;service
 *     android:name="dev.makepad.android.MakepadKeepAliveService"
 *     android:exported="false" /&gt;
 * </pre>
 *
 * Not exported, it receives what the app itself sends (its notifications' and alarms'
 * `PendingIntent`s). Export it only for broadcasts other apps send; any app can then reach every
 * action it declares, and the handlers must treat each intent as untrusted input.
 */
public class MakepadReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context context, Intent intent) {
        long receivedAt = SystemClock.uptimeMillis();
        MakepadBackground.onReceive(context, intent, goAsync(), receivedAt);
    }
}
