package dev.localsync;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.os.IBinder;

/**
 * 同步期间的前台服务。
 *
 * <p>只在同步会话期间存在：开始同步时 {@code startForegroundService}，结束就
 * {@code stopService}；不做常驻进程。通知只显示控制信息（标题 + 进度文字），
 * 不出现任何文件路径。
 */
public final class SyncService extends Service {
    static final String CHANNEL_ID = "sync";
    static final int NOTIFY_ID = 1001;
    static final String EXTRA_TITLE = "title";
    static final String EXTRA_TEXT = "text";

    @Override
    public void onCreate() {
        super.onCreate();
        NotificationManager manager = getSystemService(NotificationManager.class);
        if (manager != null && manager.getNotificationChannel(CHANNEL_ID) == null) {
            NotificationChannel channel = new NotificationChannel(
                    CHANNEL_ID, localized(this, "sync_channel_name", "Synchronization"),
                    NotificationManager.IMPORTANCE_LOW);
            channel.setShowBadge(false);
            manager.createNotificationChannel(channel);
        }
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String title = intent != null ? intent.getStringExtra(EXTRA_TITLE) : null;
        String text = intent != null ? intent.getStringExtra(EXTRA_TEXT) : null;
        startForeground(NOTIFY_ID, build(this, title, text));
        // 会话结束由 stopService 收尾；被系统杀掉时不要自动重启，
        // 引擎里的会话状态已经随进程消失。
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    /** 读取系统语言对应的通知文案；资源缺失时回退英文。 */
    private static String localized(Context context, String name, String fallback) {
        int id = context.getResources().getIdentifier(name, "string", context.getPackageName());
        return id == 0 ? fallback : context.getString(id);
    }

    /** 构建同步通知；点击回到应用（LAUNCHER Activity）。 */
    static Notification build(Context context, String title, String text) {
        Intent launch = context.getPackageManager().getLaunchIntentForPackage(context.getPackageName());
        PendingIntent content = null;
        if (launch != null) {
            launch.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_SINGLE_TOP);
            content = PendingIntent.getActivity(context, 0, launch,
                    PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        }
        Notification.Builder builder = new Notification.Builder(context, CHANNEL_ID)
                .setSmallIcon(android.R.drawable.stat_sys_download)
                .setContentTitle(title == null ? "LocalSync" : title)
                .setContentText(text == null ? localized(context, "sync_notification_fallback", "Syncing") : text)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setShowWhen(false);
        if (content != null) {
            builder.setContentIntent(content);
        }
        return builder.build();
    }
}
