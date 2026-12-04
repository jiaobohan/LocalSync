package dev.localsync.t1notify;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.util.Log;

/**
 * M8 前台服务的最小原型：dataSync 类型 + 常驻通知，45 秒后自行停止。
 */
public class ProbeService extends Service {
    static final String CHANNEL_ID = "t1-service";
    static final int ONGOING_ID = 2;
    static final long STOP_AFTER_MS = 45_000;

    private final Handler handler = new Handler(Looper.getMainLooper());

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        NotificationManager manager = getSystemService(NotificationManager.class);
        manager.createNotificationChannel(
                new NotificationChannel(CHANNEL_ID, "同步服务", NotificationManager.IMPORTANCE_LOW));

        PendingIntent content = PendingIntent.getActivity(
                this,
                0,
                new Intent(this, MainActivity.class),
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);

        Notification notification = new Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(android.R.drawable.stat_notify_sync)
                .setContentTitle("LocalSync 前台服务运行中")
                .setContentText("dataSync 类型，45 秒后自动停止")
                .setContentIntent(content)
                .setOngoing(true)
                .build();

        startForeground(ONGOING_ID, notification);
        Log.i("T1Notify", "foreground service started");

        handler.postDelayed(() -> {
            Log.i("T1Notify", "foreground service stopping");
            stopForeground(STOP_FOREGROUND_REMOVE);
            stopSelf();
        }, STOP_AFTER_MS);

        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
