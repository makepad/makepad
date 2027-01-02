package dev.makepad.android;

import android.app.job.JobParameters;
import android.app.job.JobService;
import android.content.BroadcastReceiver;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ResolveInfo;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.os.SystemClock;
import android.util.Log;

import java.util.ArrayList;
import java.util.HashMap;

/**
 * Runs the app's Rust for the Android components other than its Activity: broadcasts
 * ({@link MakepadReceiver}), intents that must start an activity ({@link MakepadIntentActivity})
 * and scheduled jobs ({@link MakepadJobService}). Each intent or job goes to the handler the app
 * registered with `makepad_android_state::register_intent_handler` or `register_job_handler`
 * (from `AppMain::init_process`). {@link MakepadActivity} hands over the intents its own filters
 * accept, which any app can send.
 *
 * A component Android starts before any Activity loads the app's library here, so a process that
 * only ever shows an Activity loads it as before. Everything here runs on the main thread; Rust's
 * calls ({@link #releaseWork}, {@link #finishJob}) post to it. A work or a job is known on both
 * sides by the id Rust gave it, never by a pointer.
 */
final class MakepadBackground {
    static final int SOURCE_RECEIVER = 0;
    static final int SOURCE_ACTIVITY = 1;
    static final int SOURCE_MAIN_ACTIVITY = 2;

    private static final String TAG = "Makepad";
    /** The time Android gives a receiver to finish a broadcast sent with
     *  FLAG_RECEIVER_FOREGROUND, counted from the process start when the broadcast started
     *  the process. */
    private static final long FOREGROUND_BROADCAST_LIMIT_MS = 10_000;
    /** The same for any other broadcast, which Android gives at least this long. */
    private static final long BACKGROUND_BROADCAST_LIMIT_MS = 30_000;
    /** How long a work whose broadcast ended waits for a keep-alive service Android agreed to start. */
    private static final long SERVICE_START_LIMIT_MS = 10_000;

    /** A broadcast's work the app keeps the process alive for. */
    private static final class Work {
        final long id;
        BroadcastReceiver.PendingResult pending;
        /** Android agreed to start the keep-alive service for it. */
        boolean serviceRequested;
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
        boolean foreground = (intent.getFlags() & Intent.FLAG_RECEIVER_FOREGROUND) != 0;
        long limit = foreground ? FOREGROUND_BROADCAST_LIMIT_MS : BACKGROUND_BROADCAST_LIMIT_MS;
        long processStart = Process.getStartUptimeMillis();
        long clockStart = receivedAt - processStart < limit ? processStart : receivedAt;
        // held while no keep-alive service covers its work, for four fifths of the limit
        MAIN.postAtTime(() -> holdEnded(work), work, clockStart + limit * 4 / 5);
        Context appContext = context.getApplicationContext();
        try {
            work.serviceRequested =
                appContext.startService(new Intent(appContext, MakepadKeepAliveService.class)) != null;
            if (!work.serviceRequested) {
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

    /** An intent the main activity got, for its action's handler if there is one. Another app can
     *  start the exported activity by name with any action, past its filters: only what one of the
     *  filters the app declared for that activity accepts goes on. */
    @SuppressWarnings("deprecation")
    static void onMainActivityIntent(Context context, Intent intent) {
        String action = intent.getAction();
        if (action == null || Intent.ACTION_MAIN.equals(action)) return;
        // the action, data, type and categories alone, asked of this app's filters
        Intent query = intent.cloneFilter().setComponent(null).setPackage(context.getPackageName());
        for (ResolveInfo match : context.getPackageManager().queryIntentActivities(query, 0)) {
            // the component the intent started: the activity, or an alias of it with filters of its own
            if (new ComponentName(context, match.activityInfo.name).equals(intent.getComponent())) {
                dispatchIntent(intent, SOURCE_MAIN_ACTIVITY);
                return;
            }
        }
    }

    /** The broadcast cannot be held longer: a work no service covers is told to wrap up, at once or,
     *  while the service is still starting, when it takes too long. */
    private static void holdEnded(Work work) {
        if (WORKS.get(work.id) != work) return;
        finishPending(work);
        if (work.coveredBy != null) return;
        if (work.serviceRequested) {
            MAIN.postAtTime(() -> {
                if (WORKS.get(work.id) == work && work.coveredBy == null) expire(work);
            }, work, SystemClock.uptimeMillis() + SERVICE_START_LIMIT_MS);
        } else {
            expire(work);
        }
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
