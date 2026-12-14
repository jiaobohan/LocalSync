package dev.localsync;

import android.os.Bundle;

/**
 * 应用主 Activity：只为把 Activity 实例交给胶水层。
 *
 * <p>android-activity / Slint 的入口仍然走 {@code android.app.NativeActivity} 的
 * 原生方法，继承不改变入口；这里只负责登记 / 注销当前实例，供
 * {@link Glue#requestNotifications()} 这类必须由 Activity 发起的运行时授权使用。
 */
public final class MainActivity extends android.app.NativeActivity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        // 先登记再 super：原生侧在 onCreate 期间就可能回调胶水层。
        Glue.attachActivity(this);
        super.onCreate(savedInstanceState);
    }

    @Override
    protected void onDestroy() {
        Glue.detachActivity(this);
        super.onDestroy();
    }
}
