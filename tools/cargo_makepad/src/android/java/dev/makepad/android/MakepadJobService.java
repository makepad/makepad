package dev.makepad.android;

import android.app.job.JobParameters;
import android.app.job.JobService;

/**
 * Hands each job the app scheduled (`JobScheduler`, with this service's `ComponentName`) to the
 * Rust handler registered for its job id (`makepad_android_state::register_job_handler`). An app
 * declares it in its `AndroidManifest.xml.template`:
 *
 * <pre>
 * &lt;service
 *     android:name="dev.makepad.android.MakepadJobService"
 *     android:permission="android.permission.BIND_JOB_SERVICE"
 *     android:exported="false" /&gt;
 * </pre>
 */
public class MakepadJobService extends JobService {
    @Override
    public boolean onStartJob(JobParameters params) {
        return MakepadBackground.onStartJob(this, params);
    }

    @Override
    public boolean onStopJob(JobParameters params) {
        return MakepadBackground.onStopJob(params);
    }
}
