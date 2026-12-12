package dev.makepad.android;

import android.app.job.JobParameters;
import android.app.job.JobService;

/** Hands JobScheduler jobs to the Rust handler registered for their job id. */
public final class MakepadJobService extends JobService {
    @Override
    public boolean onStartJob(JobParameters params) {
        MakepadNative.onProcessStart(getApplicationContext());
        return MakepadBackground.onJobStart(this, params);
    }

    @Override
    public boolean onStopJob(JobParameters params) {
        return MakepadBackground.onJobStop(params);
    }
}
