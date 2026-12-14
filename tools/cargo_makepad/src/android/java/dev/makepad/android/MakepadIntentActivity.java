package dev.makepad.android;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;

/**
 * Hands a tap to Rust and steps aside, revealing the activity below it. A notification's
 * `PendingIntent.getActivities` puts it on top of the app's launch intent.
 */
public final class MakepadIntentActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Intent intent = getIntent();
        // A restored instance or a launch from Recents would replay an old tap.
        boolean isFromHistory = (intent.getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0;
        if (savedInstanceState == null && !isFromHistory) {
            MakepadNative.onProcessStart(getApplicationContext());
            MakepadNative.onIntent(intent, MakepadBackground.SOURCE_ACTIVITY, 0);
        }
        // Theme.NoDisplay requires finishing before onResume.
        finish();
    }
}
