package dev.localsync.t1notify;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;
import android.widget.TextView;

/**
 * T1 通知 / 前台服务探针：验证权限申请、通知展示、content intent 回跳与 dataSync 前台服务。
 *
 * 不引入 Gradle：本目录用 build.sh 直接走 javac + d8 + aapt2 + apksigner，
 * 只验证系统交互，不承载任何同步逻辑。
 */
public class MainActivity extends Activity {
    static final String CHANNEL_ID = "t1-probe";
    static final int NOTIFICATION_ID = 1;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);

        NotificationManager manager = getSystemService(NotificationManager.class);
        manager.createNotificationChannel(
                new NotificationChannel(CHANNEL_ID, "T1 探针", NotificationManager.IMPORTANCE_HIGH));

        TextView view = new TextView(this);
        view.setText("LocalSync T1\n\n通知已发送；前台服务已启动（45 秒后停止）。\n点通知应回到本页面。");
        view.setTextSize(18);
        setContentView(view);

        Log.i("T1Notify", "MainActivity onCreate");

        if (Build.VERSION.SDK_INT >= 33
                && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)
                        != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[] {android.Manifest.permission.POST_NOTIFICATIONS}, 1);
        }

        startForegroundService(new Intent(this, ProbeService.class));
    }

    @Override
    protected void onResume() {
        super.onResume();
        postNotification();
    }

    private void postNotification() {
        PendingIntent content = PendingIntent.getActivity(
                this,
                0,
                new Intent(this, MainActivity.class),
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);

        Notification notification = new Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(android.R.drawable.stat_notify_sync)
                .setContentTitle("LocalSync T1 通知")
                .setContentText("点我回到应用（验证 content intent）")
                .setContentIntent(content)
                .setAutoCancel(true)
                .build();

        getSystemService(NotificationManager.class).notify(NOTIFICATION_ID, notification);
        Log.i("T1Notify", "notification posted");
    }
}
