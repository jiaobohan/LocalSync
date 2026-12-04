# T1 前置验证探针

`doc/Roadmap.md` 第三节 T1 的一次性验证工具，**不属于 workspace**，不参与主门禁，验证结束后可整体删除。

## 验证项与判据

| 项 | 操作 | 通过判据 |
| --- | --- | --- |
| Slint 最小应用上真机 | 启动 APK | 窗口出现，标题与按钮文字正常显示 |
| 中文渲染 | 看标题「LocalSync T1 · 中文渲染 / IME / mtime / 监听」 | 无方框、无乱码 |
| 中文 IME | 在输入框输入中文（每输入一个字符自动落盘） | 报告里 `IME 输入内容：` 后是输入的文字 |
| mtime / utimensat | 启动时自动执行，也可点「mtime + 权限」重跑 | 报告里出现「共享目录写入成功」，且 mtime 差值达到秒级以内 |
| inotify 可靠性 | 点「监听 10 秒」，同时用 `./run-on-device.sh external` 制造变化 | 报告/界面出现至少 create、rename、delete 三类路径事件 |
| 16 KB 页面对齐 | `readelf` 检查 `.so` | 全部 `LOAD` 段的 `Align` 为 `0x4000` |
| 通知权限 | 首次启动时同意通知权限 | 系统弹出权限请求，应用可显示通知（Kotlin 侧仍待接入） |

## 构建

```bash
export ANDROID_HOME="C:/Users/<you>/AppData/Local/Android/Sdk"
export ANDROID_NDK_ROOT="$ANDROID_HOME/ndk/27.3.13750724"
export ANDROID_NDK="$ANDROID_NDK_ROOT"
export ANDROID_NDK_HOME="$ANDROID_NDK_ROOT"
export ANDROID_JAR="$ANDROID_HOME/platforms/android-35/android.jar"
export ANDROID_PLATFORM="android-35"

# Slint Android 后端依赖 Skia 预编译包；本机直连 GitHub 被重置时，用代理先下载
# 到本地目录并起一个只读 HTTP 服务（见 doc/Dev.md 第七节的代理说明）。
# 首次构建：从报错里的 key 拼出文件名，用代理下载（本机直连 GitHub 会被重置）
#   curl -x http://127.0.0.1:7897 -L -o /tmp/skia/0.153.3/skia-binaries-<key>.tar.gz #     https://github.com/rust-skia/skia-binaries/releases/download/0.153.3/skia-binaries-<key>.tar.gz
#   (cd /tmp/skia && python -m http.server 8765)
export SKIA_BINARIES_URL='http://127.0.0.1:8765/{tag}/skia-binaries-{key}.tar.gz'

# 16 KB 页面对齐：cargo-apk 走 ndk-build，会覆盖 .cargo/config.toml 的 rustflags，
# 必须用 RUSTFLAGS 传入；漏掉时 LOAD 段 Align 会是 0x1000（4 KB），真机不通过。
export RUSTFLAGS='-C link-arg=-Wl,-z,max-page-size=16384'

cargo apk build --lib        # → target/debug/apk/localsync-t1.apk

# 校验（期望 4 个 LOAD 段全部 0x4000）
$ANDROID_NDK/toolchains/llvm/prebuilt/windows-x86_64/bin/llvm-readelf.exe -l     target/aarch64-linux-android/debug/liblocalsync_t1_spike.so | grep LOAD
```

`cargo apk` 需要 `build-tools`（aapt2 / zipalign / apksigner）与 JDK 17；`ANDROID_D8_JAR` 在
`android-build` 找不到平台时显式指定：`$ANDROID_HOME/build-tools/35.0.0/lib/d8.jar`。

桌面自检：

```bash
cargo build && ./target/debug/t1-spike.exe
cargo test
```

## 设备检查

```bash
./run-on-device.sh install     # 安装并启动
./run-on-device.sh report      # 读取报告（应用专属目录 files/probe/probe-report.txt）
./run-on-device.sh external    # 在共享目录制造 create/rename/delete（监听按钮运行时用）
./run-on-device.sh screenshot  # 截图到 target/t1-screen.png
./run-on-device.sh log         # 过滤 logcat
```

手动步骤：

1. 手机开启「开发者选项 → USB 调试」，插线后在手机上允许本机调试；
2. `install` 后如果共享目录不可写，去「设置 → 应用 → LocalSync T1 → 所有文件访问权限」打开，
   或执行 `adb shell appops set dev.localsync.t1 MANAGE_EXTERNAL_STORAGE allow`；
3. 启动后 mtime 探测会自动跑；输入框输入中文，报告会随输入自动更新；
4. 点「监听 10 秒」，立刻执行 `./run-on-device.sh external`；
5. `./run-on-device.sh report` 取回结果（不需要点「保存报告」）。

## 通知 / 前台服务探针（`notify-app/`）

`cargo apk` 这条链没有 Kotlin/Java 层，因此通知与前台服务单独用一个最小 Java 工程验证：

```bash
cd notify-app
ANDROID_HOME="C:/Users/<you>/AppData/Local/Android/Sdk" JAVA_HOME="C:/Program Files/Java/jdk-17" ./build.sh   # → out/t1notify.apk
```

验证点：`POST_NOTIFICATIONS`、通知展示、`contentIntent` 回跳、`dataSync` 前台服务与常驻通知。
这是 M8 Kotlin 胶水的前身，不是最终实现。

## 验证结果（2026-12-04）

设备：vivo V2352A，Android 16 / API 36 / arm64-v8a / 页大小 4096 / SELinux Enforcing。
全部通过：Slint 启动、中文渲染、中文 IME、mtime 纳秒级保留、全文件权限、跨进程 inotify、
1000 子目录监听（建立 2452 ms）、16 KB ELF 对齐（4×0x4000）、通知与 dataSync 前台服务。
逐项证据与边界见 `doc/Roadmap.md` T1 与 `doc/Dev.md`「T1 真机验收」。

## 判读注意

- `mtime` 在 Android FUSE（`/sdcard`）上通常只保留到秒或毫秒，这本身不算失败；
  失败是 `set_mtime` 报错或差值 >= 1 秒 —— 后者说明 `utimensat` 被 FUSE 拒绝；
- 监听事件数受 FUSE 与 inotify 转发影响，`0` 个事件不代表必然失败，先看 `watch()` 是否报错，
  再用「先全扫后兜底」的既有策略判断：漏报可由全扫纠正即可；
- debug APK 约 200 MB（未 strip 的 Skia 调试符号），安装慢属正常；验收结束后不保留产物。
