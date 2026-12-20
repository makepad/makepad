package dev.makepad.android;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;

/**
 * Hands an intent that must start an activity (a notification's tap) to the Rust handler the
 * app registered for its action (`makepad_android_state::register_intent_handler`), then
 * finishes without showing anything. A launch from the recents list or a restored instance
 * delivers nothing again. An app declares it in its `AndroidManifest.xml.template`:
 *
 * <pre>
 * &lt;activity
 *     android:name="dev.makepad.android.MakepadIntentActivity"
 *     android:exported="false"
 *     android:excludeFromRecents="true"
 *     android:noHistory="true"
 *     android:taskAffinity=""
 *     android:theme="@android:style/Theme.NoDisplay" /&gt;
 * </pre>
 *
 * Not exported, only the app's own `PendingIntent`s start it. Export it only when other apps
 * must start it; the handlers must then treat each intent as untrusted input.
 */
public class MakepadIntentActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Intent intent = getIntent();
        boolean fromHistory = intent != null && (intent.getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0;
        if (savedInstanceState == null && !fromHistory) {
            MakepadBackground.onActivityIntent(this, intent);
        }
        finish();
    }
}
