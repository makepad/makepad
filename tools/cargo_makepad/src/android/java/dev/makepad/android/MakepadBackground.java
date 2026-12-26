package dev.makepad.android;

import android.app.job.JobParameters;
import android.app.job.JobService;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.util.Log;

import java.util.ArrayList;
import java.util.HashMap;

/**
 * Runs the app's Rust for the Android components other than its Activity: broadcasts
 * ({@link MakepadReceiver}), intents that must start an activity ({@link MakepadIntentActivity})
 * and scheduled jobs ({@link MakepadJobService}). Each intent or job goes to the handler the app
 * registered with `makepad_android_state::register_intent_handler` or `register_job_handler`
 * (from `AppMain::init_process`).
 *
 * A component Android starts before any Activity loads the app's library here, so a process that
 * only ever shows an Activity loads it as before. Everything here runs on the main thread; Rust's
 * calls ({@link #releaseWork}, {@link #finishJob}) post to it. A work or a job is known on both
 * sides by the id Rust gave it, never by a pointer.
 */
final class MakepadBackground {
    static final int SOURCE_RECEIVER = 0;
    static final int SOURCE_ACTIVITY = 1;

    private static final String TAG = "Makepad";
    /** The time Android gives a receiver to finish a foreground broadcast it holds, counted from
     *  the process start when the broadcast started the process. */
    private static final long BROADCAST_LIMIT_MS = 10_000;
    /** How long a broadcast is held while no keep-alive service covers its work. */
    private static final long HOLD_LIMIT_MS = 8_000;
    /** The same for a background broadcast, like a UnifiedPush or normal-priority FCM message's:
     *  Android gives those 30 s, and reports the app as not responding after 60 s. */
    private static final long BACKGROUND_HOLD_LIMIT_MS = 25_000;

    /** A broadcast's work the app keeps the process alive for. */
    private static final class Work {
        final long id;
        BroadcastReceiver.PendingResult pending;
        boolean startRequested;
        MakepadKeepAliveService coveredBy;
        boolean expired;

        Work(long id, BroadcastReceiver.PendingResult pending) {
            this.id = id;
            this.pending = pending;
        }
    }

    /** A started job, until the app finishes it. */
    private static final class Job {
        final long id;
        final JobService service;
        final JobParameters params;
        boolean stopped;

        Job(long id, JobService service, JobParameters params) {
            this.id = id;
            this.service = service;
            this.params = params;
        }
    }

    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static final HashMap<Long, Work> WORKS = new HashMap<>();
    private static final HashMap<Long, Job> JOBS = new HashMap<>();
    private static MakepadKeepAliveService keepAliveService;
    private static int keepAliveStartId;
    private static boolean loaded;

    private MakepadBackground() {}

    private static native long nativeOnIntent(Intent intent, int source);
    private static native void nativeOnWorkExpiring(long work);
    private static native void nativeDropWork(long work);
    private static native long nativeOnJobStart(int jobId);
    private static native boolean nativeOnJobStopping(long job);
    private static native void nativeDropJob(long job);

    /** Loads the app's library when no Activity did, and tells it the process started. */
    private static void start(Context context) {
        if (!loaded) {
            System.loadLibrary("makepad");
            loaded = true;
        }
        Context appContext = context.getApplicationContext();
        MakepadNative.onProcessStart(appContext != null ? appContext : context);
    }

    /** The intent's handler; for a broadcast, the id of the work it kept going (0: none). */
    private static long dispatchIntent(Intent intent, int source) {
        try {
            return nativeOnIntent(intent, source);
        } catch (UnsatisfiedLinkError e) {
            Log.w(TAG, "the app's library has no background natives", e);
            return 0;
        }
    }

    static void onReceive(Context context, Intent intent, BroadcastReceiver.PendingResult pending, long receivedAt) {
        start(context);
        long id = intent == null ? 0 : dispatchIntent(intent, SOURCE_RECEIVER);
        if (id == 0) {
            if (pending != null) pending.finish();
            return;
        }
        final Work work = new Work(id, pending);
        WORKS.put(id, work);
        long processStart = Process.getStartUptimeMillis();
        long clockStart = receivedAt - processStart < BROADCAST_LIMIT_MS ? processStart : receivedAt;
        boolean foreground = (intent.getFlags() & Intent.FLAG_RECEIVER_FOREGROUND) != 0;
        long holdLimit = foreground ? HOLD_LIMIT_MS : BACKGROUND_HOLD_LIMIT_MS;
        MAIN.postAtTime(() -> holdEnded(work), work, clockStart + holdLimit);
        Context appContext = context.getApplicationContext();
        try {
            work.startRequested = appContext.startService(new Intent(appContext, MakepadKeepAliveService.class)) != null;
            if (!work.startRequested) {
                Log.w(TAG, "MakepadKeepAliveService is not in the manifest: the work has the broadcast's time only");
            }
        } catch (IllegalStateException | SecurityException e) {
            // the app may not start services from the background now: the broadcast's time is all
            Log.w(TAG, "cannot start MakepadKeepAliveService", e);
        }
    }

    static void onActivityIntent(Context context, Intent intent) {
        start(context);
        if (intent != null) dispatchIntent(intent, SOURCE_ACTIVITY);
    }

    /** The broadcast cannot be held longer: a work no service covers is told to wrap up. A start
     *  Android accepted already keeps the process, so that work goes on until its service runs. */
    private static void holdEnded(Work work) {
        if (WORKS.get(work.id) != work) return;
        finishPending(work);
        if (work.coveredBy == null && !work.startRequested) expire(work);
    }

    static void onServiceStarted(MakepadKeepAliveService service, int startId) {
        keepAliveService = service;
        keepAliveStartId = startId;
        if (WORKS.isEmpty()) {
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
        if (keepAliveService == service) keepAliveService = null;
        for (Work work : new ArrayList<>(WORKS.values())) {
            if (work.coveredBy == service) {
                work.coveredBy = null;
                expire(work);
            }
        }
    }

    /** Rust: the app let go of work `id` (any thread). */
    static void releaseWork(final long id) {
        MAIN.post(() -> {
            Work work = WORKS.remove(id);
            if (work == null) return;
            MAIN.removeCallbacksAndMessages(work);
            finishPending(work);
            nativeDropWork(id);
            if (WORKS.isEmpty() && keepAliveService != null) keepAliveService.stopSelf(keepAliveStartId);
        });
    }

    private static void finishPending(Work work) {
        if (work.pending != null) {
            work.pending.finish();
            work.pending = null;
        }
    }

    private static void expire(Work work) {
        if (!work.expired) {
            work.expired = true;
            nativeOnWorkExpiring(work.id);
        }
    }

    static boolean onStartJob(JobService service, JobParameters params) {
        start(service);
        long id;
        try {
            id = nativeOnJobStart(params.getJobId());
        } catch (UnsatisfiedLinkError e) {
            Log.w(TAG, "the app's library has no background natives", e);
            return false;
        }
        if (id == 0) return false;
        JOBS.put(id, new Job(id, service, params));
        return true;
    }

    /** Whether Android should schedule the stopped job again. */
    static boolean onStopJob(JobParameters params) {
        for (Job job : JOBS.values()) {
            if (!job.stopped && job.params.getJobId() == params.getJobId()) {
                job.stopped = true;
                return nativeOnJobStopping(job.id);
            }
        }
        return false;
    }

    /** Rust: the app finished job `id` (any thread). */
    static void finishJob(final long id, final boolean retry) {
        MAIN.post(() -> {
            Job job = JOBS.remove(id);
            if (job == null) return;
            if (!job.stopped) job.service.jobFinished(job.params, retry);
            nativeDropJob(id);
        });
    }
}
