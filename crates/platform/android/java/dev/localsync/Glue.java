package dev.localsync;

import android.Manifest;
import android.app.Activity;
import android.app.NotificationManager;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.wifi.WifiManager;
import android.media.MediaScannerConnection;
import android.content.Intent;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.provider.MediaStore;
import android.provider.Settings;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.Log;

import java.io.File;
import java.lang.ref.WeakReference;
import java.security.KeyStore;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * LocalSync 的 Android 胶水层。
 *
 * <p>只做系统组件相关的工作：权限、前台服务、网络绑定、媒体库与密钥保护；不传文件数据，
 * 不做同步判定。Rust 侧入口在 {@code crates/platform/src/glue.rs}，两者方法名与签名一一对应。
 *
 * <p>Rust 侧只拿得到 Application {@link Context}（ndk-context 的约定），不是 Activity：
 * 需要界面时走 {@code FLAG_ACTIVITY_NEW_TASK}，不要按 Activity 强转。
 */
public final class Glue {
    private Glue() {}

    /** 全文件权限（{@code MANAGE_EXTERNAL_STORAGE}）是否已授予。 */
    public static boolean allFilesAccess() {
        return Build.VERSION.SDK_INT >= 30 && Environment.isExternalStorageManager();
    }

    /** 当前 Activity：运行时授权必须由 Activity 发起，Application 做不到。 */
    private static WeakReference<Activity> activity = new WeakReference<>(null);

    /** 由 {@link MainActivity} 在 onCreate 登记；只持弱引用，避免泄漏。 */
    static void attachActivity(final Activity instance) {
        activity = new WeakReference<>(instance);
    }

    /** 由 {@link MainActivity} 在 onDestroy 注销。 */
    static void detachActivity(final Activity instance) {
        if (activity.get() == instance) {
            activity = new WeakReference<>(null);
        }
    }

    private static Activity activity() {
        return activity.get();
    }

    /** mDNS 需要的多播锁；必须持有引用，否则 GC 后锁失效。 */
    private static WifiManager.MulticastLock multicastLock;

    /**
     * 发现期准备：绑定进程到 Wi-Fi 并拿住多播锁。
     *
     * <p>多网卡（蜂窝 + Wi-Fi）时套接字默认可能走蜂窝，绑定后统一走 Wi-Fi；
     * 当前活动网络不是 Wi-Fi 时跳过绑定，不影响锁。返回是否绑定成功。
     */
    public static boolean startDiscovery(final Context context) {
        if (context == null) {
            return false;
        }
        boolean bound = false;
        ConnectivityManager connectivity = context.getSystemService(ConnectivityManager.class);
        if (connectivity != null) {
            // 热点通常没有可上网的默认网络；即使 Wi-Fi 不是活动网络也要绑定到它。
            Network selected = null;
            Network active = connectivity.getActiveNetwork();
            if (isWifi(connectivity, active)) {
                selected = active;
            } else {
                for (Network network : connectivity.getAllNetworks()) {
                    if (isWifi(connectivity, network)) {
                        selected = network;
                        break;
                    }
                }
            }
            if (selected != null) {
                bound = connectivity.bindProcessToNetwork(selected);
            }
        }
        WifiManager wifi = context.getApplicationContext().getSystemService(WifiManager.class);
        if (wifi != null && multicastLock == null) {
            try {
                WifiManager.MulticastLock lock = wifi.createMulticastLock("localsync-mdns");
                lock.setReferenceCounted(false);
                lock.acquire();
                multicastLock = lock;
            } catch (RuntimeException error) {
                Log.w("LocalSync", "获取多播锁失败", error);
            }
        }
        Log.i("LocalSync", "发现期网络准备：绑定=" + bound + " 多播锁=" + (multicastLock != null));
        return bound;
    }

    private static boolean isWifi(final ConnectivityManager connectivity, final Network network) {
        if (network == null) {
            return false;
        }
        NetworkCapabilities capabilities = connectivity.getNetworkCapabilities(network);
        return capabilities != null
                && capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI);
    }

    /** 发现期收尾：释放多播锁并取消 Wi-Fi 绑定。可重复调用。 */
    public static boolean stopDiscovery(final Context context) {
        if (multicastLock != null) {
            if (multicastLock.isHeld()) {
                multicastLock.release();
            }
            multicastLock = null;
        }
        ConnectivityManager connectivity = context == null
                ? null : context.getSystemService(ConnectivityManager.class);
        if (connectivity != null) {
            connectivity.bindProcessToNetwork(null);
        }
        Log.i("LocalSync", "发现期收尾：多播锁已释放");
        return true;
    }

    /**
     * 删除后清理 MediaStore 里的对应行。
     *
     * <p>扫描父目录不会递归删掉子项的行，因此按文件路径直接删行；删除失败只记日志，
     * 文件本身早已移入回收站，不影响同步结果。
     */
    public static void removeMedia(final Context context, final String[] paths) {
        if (context == null || paths == null || paths.length == 0) {
            return;
        }
        final ContentResolver resolver = context.getContentResolver();
        final Uri collection = MediaStore.Files.getContentUri(MediaStore.VOLUME_EXTERNAL);
        int removed = 0;
        for (String path : paths) {
            try {
                removed += resolver.delete(collection, MediaStore.MediaColumns.DATA + "=?",
                        new String[] { path });
            } catch (RuntimeException error) {
                Log.w("LocalSync", "清理媒体库行失败：" + path, error);
            }
        }
        Log.i("LocalSync", "媒体库删行：目标 " + paths.length + " 个路径，实际删除 " + removed + " 行");
    }

    /**
     * 通知媒体库重新扫描这些路径（目录会扫描整个子树）。
     *
     * <p>同步写入 / 删除后调用：否则相册与文件管理器看不到变化，或留着已删条目。
     * 路径只用于扫描，不落日志、不进数据库。
     */
    public static void scanMedia(final Context context, final String[] paths) {
        if (context == null || paths == null || paths.length == 0) {
            return;
        }
        try {
            MediaScannerConnection.scanFile(context.getApplicationContext(), paths, null, null);
        } catch (RuntimeException error) {
            Log.w("LocalSync", "媒体库刷新失败", error);
        }
    }

    /**
     * 同步开始时拉起前台服务并显示进度通知。
     *
     * <p>只在同步期间存在，结束由 {@link #stopForeground} 收尾；通知里不出现文件路径。
     */
    public static boolean startForeground(final Context context, final String title, final String text) {
        if (context == null) {
            return false;
        }
        Intent intent = new Intent(context, SyncService.class)
                .putExtra(SyncService.EXTRA_TITLE, title)
                .putExtra(SyncService.EXTRA_TEXT, text);
        try {
            context.startForegroundService(intent);
            return true;
        } catch (RuntimeException error) {
            Log.w("LocalSync", "启动同步前台服务失败", error);
            return false;
        }
    }

    /** 更新同步进度文字；服务未启动时退化为直接刷新通知，不抛异常。 */
    public static void updateForeground(final Context context, final String title, final String text) {
        if (context == null) {
            return;
        }
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        if (manager != null) {
            manager.notify(SyncService.NOTIFY_ID, SyncService.build(context, title, text));
        }
    }

    /** 结束同步：停掉前台服务，通知随服务一起消失。 */
    public static void stopForeground(final Context context) {
        if (context == null) {
            return;
        }
        context.stopService(new Intent(context, SyncService.class));
    }

    /** 通知是否可用（Android 13+ 取决于 `POST_NOTIFICATIONS`，更早版本看应用开关）。 */
    public static boolean notificationsEnabled(final Context context) {
        NotificationManager manager = context == null
                ? null : context.getSystemService(NotificationManager.class);
        return manager != null && manager.areNotificationsEnabled();
    }

    /**
     * 申请通知权限：Android 13+ 弹系统运行时对话框，更早版本直接打开应用通知设置。
     *
     * <p>必须在 Activity 上发起；没有 Activity（未 attach）时返回 false，由界面提示重试。
     */
    public static boolean requestNotifications() {
        final Activity current = activity();
        if (current == null) {
            Log.w("LocalSync", "没有可用的 Activity，无法申请通知权限");
            return false;
        }
        if (Build.VERSION.SDK_INT >= 33) {
            if (current.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                    == PackageManager.PERMISSION_GRANTED) {
                return true;
            }
            current.runOnUiThread(() -> current.requestPermissions(
                    new String[] { Manifest.permission.POST_NOTIFICATIONS }, 1));
            return true;
        }
        // API 30–32 没有运行时授权：被关掉时只能去设置页打开。
        current.runOnUiThread(() -> {
            Intent intent = new Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
                    .putExtra(Settings.EXTRA_APP_PACKAGE, current.getPackageName())
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            try {
                current.startActivity(intent);
            } catch (RuntimeException error) {
                Log.w("LocalSync", "打开通知设置失败", error);
            }
        });
        return true;
    }

    /**
     * 打开系统的「所有文件访问权限」页面。
     *
     * <p>Rust 调用发生在 android_main 线程：投递到主线程再启动界面。
     * 返回是否已发起跳转。
     */
    public static boolean requestAllFilesAccess(final Context context) {
        if (context == null) {
            return false;
        }
        final String packageName = context.getPackageName();
        new Handler(Looper.getMainLooper()).post(() -> {
            Intent intent = new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION);
            intent.setData(Uri.parse("package:" + packageName));
            // Application Context 启动 Activity 必须带 NEW_TASK。
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            try {
                context.startActivity(intent);
            } catch (RuntimeException error) {
                // 个别 ROM 不提供该页面：只记日志，界面保持「未授权」，不崩溃。
                Log.w("LocalSync", "打开全文件权限页面失败", error);
            }
        });
        return true;
    }

    /** 用户可见的下载目录（导出的会话日志写这里）；没有外部存储时返回 null。 */
    public static String downloadsDirectory() {
        try {
            File dir = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS);
            return dir == null ? null : dir.getAbsolutePath();
        } catch (RuntimeException error) {
            Log.w("LocalSync", "取下载目录失败", error);
            return null;
        }
    }

    /** Android Keystore 里包裹身份私钥的 AES 密钥别名；不随备份迁移。 */
    private static final String IDENTITY_KEY_ALIAS = "localsync-identity-v1";

    /**
     * 用 Android Keystore 的 AES-GCM 密钥包裹私钥种子。
     *
     * <p>返回 `iv 长度(1 字节) || iv || 密文`；失败返回 null（Rust 侧按错误处理，
     * 不会静默写入明文）。密钥只存在于系统 Keystore，不进应用数据目录。
     */
    public static byte[] protectKey(final byte[] plaintext) {
        if (plaintext == null) {
            return null;
        }
        try {
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            cipher.init(Cipher.ENCRYPT_MODE, identityKey());
            byte[] iv = cipher.getIV();
            byte[] sealed = cipher.doFinal(plaintext);
            byte[] out = new byte[1 + iv.length + sealed.length];
            out[0] = (byte) iv.length;
            System.arraycopy(iv, 0, out, 1, iv.length);
            System.arraycopy(sealed, 0, out, 1 + iv.length, sealed.length);
            return out;
        } catch (Exception error) {
            Log.e("LocalSync", "包裹身份私钥失败", error);
            return null;
        }
    }

    /** 解开 {@link #protectKey} 的输出；失败返回 null。 */
    public static byte[] unprotectKey(final byte[] blob) {
        if (blob == null || blob.length < 2) {
            return null;
        }
        try {
            int ivLength = blob[0] & 0xff;
            if (ivLength <= 0 || 1 + ivLength >= blob.length) {
                return null;
            }
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            cipher.init(Cipher.DECRYPT_MODE, identityKey(),
                    new GCMParameterSpec(128, blob, 1, ivLength));
            byte[] sealed = new byte[blob.length - 1 - ivLength];
            System.arraycopy(blob, 1 + ivLength, sealed, 0, sealed.length);
            return cipher.doFinal(sealed);
        } catch (Exception error) {
            Log.e("LocalSync", "解开身份私钥失败", error);
            return null;
        }
    }

    private static SecretKey identityKey() throws Exception {
        KeyStore keyStore = KeyStore.getInstance("AndroidKeyStore");
        keyStore.load(null);
        KeyStore.Entry entry = keyStore.getEntry(IDENTITY_KEY_ALIAS, null);
        if (entry instanceof KeyStore.SecretKeyEntry) {
            return ((KeyStore.SecretKeyEntry) entry).getSecretKey();
        }
        KeyGenerator generator = KeyGenerator.getInstance(
                KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        generator.init(new KeyGenParameterSpec.Builder(IDENTITY_KEY_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                // Keystore 强制 GCM 每次使用新的 IV；我们逐条保存 IV。
                .setRandomizedEncryptionRequired(true)
                .setKeySize(256)
                .build());
        return generator.generateKey();
    }
}
