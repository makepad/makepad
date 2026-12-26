package dev.makepad.android;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;

/**
 * Hands the messages and registration results of Firebase Cloud Messaging to the Rust handlers
 * registered for their actions. Its permission in the manifest lets only Google Play services send them.
 */
public class MakepadCloudMessagingReceiver extends MakepadExportedReceiver {
    // what Firebase's own receiver answers when there's no message
    private static final int RESULT_ERROR = 500;

    @Override
    public void onReceive(Context context, Intent intent) {
        // Play services waits for this answer. MakepadBackground only finishes the broadcast, so it's set here.
        if (isOrderedBroadcast()) {
            setResultCode(intent.getExtras() != null ? Activity.RESULT_OK : RESULT_ERROR);
        }
        super.onReceive(context, intent);
    }
}
