package dev.makepad.android;

import android.app.job.JobParameters;
import android.app.job.JobService;
import android.content.BroadcastReceiver;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.util.Log;

import java.util.ArrayList;
import java.util.HashMap;

/**
 * Holds the process while Rust works on a broadcast, and tracks the jobs Rust runs. It all runs
 * on the main thread; `release` and `finishJob` come from Rust on any thread and post to it.
 */
final class MakepadBackground {
    static final int SOURCE_RECEIVER = 0;
    static final int SOURCE_ACTIVITY = 1;

    private static final String LOG_TAG = "Makepad";
    // A foreground broadcast gets 10 s, and before Android 14 that clock starts before our process does.
    private static final long BROADCAST_LIMIT_MS = 10_000;
    private static final long HOLD_LIMIT_MS = 8_000;

    /** A broadcast whose keep-alive Rust still holds. */
    private static final class Work {
        final long id;
        final long rust;
        BroadcastReceiver.PendingResult pending;
        boolean isStartRequested;
        MakepadKeepAliveService coveredBy;
        boolean isExpired;

        Work(long id, long rust, BroadcastReceiver.PendingResult pending) {
            this.id = id;
            this.rust = rust;
            this.pending = pending;
        }
    }

    /** A started job whose state Rust keeps until the job's record is gone. */
    private static final class Job {
        final JobService service;
        final JobParameters params;
        final long rust;
        boolean isStopped;

        Job(JobService service, JobParameters params, long rust) {
            this.service = service;
            this.params = params;
            this.rust = rust;
        }
    }

    private static final Handler MAIN_HANDLER = new Handler(Looper.getMainLooper());
    private static final HashMap<Long, Work> WORKS = new HashMap<>();
    private static final HashMap<Long, Job> JOBS = new HashMap<>();
    private static long nextWorkId = 1;
    private static long nextJobId = 1;
    private static MakepadKeepAliveService keepAliveService;
    private static int lastStartId;

    private MakepadBackground() {}

    static void dispatchBroadcast(Context appContext, Intent intent, BroadcastReceiver.PendingResult pending, long receivedAt) {
        long id = nextWorkId++;
        long rust = MakepadNative.onIntent(intent, SOURCE_RECEIVER, id);
        if (rust == 0) {
            // Nothing handles it, or the handler already let go of its keep-alive.
            pending.finish();
            return;
        }
        final Work work = new Work(id, rust, pending);
        WORKS.put(id, work);
        // A process started for this broadcast has been on its clock since it started.
        long processStart = Process.getStartUptimeMillis();
        long clockStart = receivedAt - processStart < BROADCAST_LIMIT_MS ? processStart : receivedAt;
        MAIN_HANDLER.postAtTime(() -> {
            // The broadcast's time is nearly up, so we let it go; a work with nothing else holding the process expires.
            if (WORKS.get(work.id) != work) {
                return;
            }
            finishPending(work);
            // A requested start already keeps the process at service priority until the service runs.
            if (work.coveredBy == null && !work.isStartRequested) {
                expire(work);
            }
        }, clockStart + HOLD_LIMIT_MS);
        try {
            ComponentName started = appContext.startService(new Intent(appContext, MakepadKeepAliveService.class));
            work.isStartRequested = started != null;
            if (started == null) {
                Log.w(LOG_TAG, "MakepadKeepAliveService isn't in the manifest, so broadcast work only gets seconds");
            }
        } catch (IllegalStateException | SecurityException e) {
            // There's no allowlist from a notification, or the user restricted the app.
            Log.w(LOG_TAG, "Couldn't start MakepadKeepAliveService, so this broadcast's work only gets seconds", e);
        }
    }

    static void onServiceStarted(MakepadKeepAliveService service, int startId) {
        keepAliveService = service;
        lastStartId = startId;
        if (WORKS.isEmpty()) {
            // Everything was released before the service ran.
            service.stopSelf(startId);
            return;
        }
        for (Work work : WORKS.values()) {
            if (work.coveredBy == null) {
                work.coveredBy = service;
                finishPending(work);
            }
        }
    }

    static void onServiceDestroyed(MakepadKeepAliveService service) {
        if (keepAliveService == service) {
            keepAliveService = null;
        }
        // We never stop it while works are live, so the system did, once the app's allowlist ran out.
        for (Work work : new ArrayList<>(WORKS.values())) {
            if (work.coveredBy == service) {
                work.coveredBy = null;
                expire(work);
            }
        }
    }

    /** From Rust, on any thread, once the last keep-alive of a work drops. */
    static void release(final long workId) {
        MAIN_HANDLER.post(() -> {
            Work work = WORKS.remove(workId);
            if (work == null) {
                return;
            }
            finishPending(work);
            MakepadNative.dropWork(work.rust);
            if (WORKS.isEmpty() && keepAliveService != null) {
                // Android ignores this if a newer start is on its way.
                keepAliveService.stopSelf(lastStartId);
            }
        });
    }

    private static void finishPending(Work work) {
        if (work.pending != null) {
            work.pending.finish();
            work.pending = null;
        }
    }

    private static void expire(Work work) {
        if (!work.isExpired) {
            work.isExpired = true;
            MakepadNative.onWorkExpiring(work.rust);
        }
    }

    static boolean onJobStart(JobService service, JobParameters params) {
        long id = nextJobId++;
        long rust = MakepadNative.onJobStart(params.getJobId(), id);
        if (rust == 0) {
            // Nothing handles this job id, so Android drops the job.
            return false;
        }
        JOBS.put(id, new Job(service, params, rust));
        return true;
    }

    static boolean onJobStop(JobParameters params) {
        for (Job job : JOBS.values()) {
            if (!job.isStopped && job.params.getJobId() == params.getJobId()) {
                // Android takes no jobFinished for a stopped job, so Rust's finish only drops it.
                job.isStopped = true;
                return MakepadNative.onJobStopping(job.rust);
            }
        }
        return false;
    }

    /** From Rust, on any thread, once a job is finished or its handle dropped. */
    static void finishJob(final long javaJobId, final boolean retry) {
        MAIN_HANDLER.post(() -> {
            Job job = JOBS.remove(javaJobId);
            if (job == null) {
                return;
            }
            if (!job.isStopped) {
                job.service.jobFinished(job.params, retry);
            }
            MakepadNative.dropJob(job.rust);
        });
    }
}
