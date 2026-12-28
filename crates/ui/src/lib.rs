//! M7f Slint 界面：设备发现与配对、映射管理、差异预演、同步进度、
//! 冲突三选项、严格删除确认与回收站撤销；视觉 token 在 `ui/theme.slint`。
//!
//! 只使用宿主已经提供的命令 / 事件通道。Slint 在主线程，`HostHandle`
//! 自带宿主线程，UI 定时器非阻塞取事件。

// Slint 生成的代码需要 `#[allow(unsafe_code)]`，因此这里用 deny 而不是 forbid。
#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

#[macro_use]
mod i18n;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chrono::{Local, TimeZone as _};
use i18n::LocalePreference;
use localsync_engine::{
    CompareMode, ConflictChoice, DeletePreviewView, DirectoryView, HostCommand, HostConfig,
    HostEvent, HostHandle, HostTarget, IgnoreRules, IgnoreScope, IgnoredPathView,
    KeyProtectionView, MappingView, PeerView, PreviewAction, PreviewClass, PreviewItemView,
    RemoteFileView, ShareScopeEntryView, SyncPreviewView, SyncSummaryView, SyncTerminalView,
    TransferFileView, TrashStateView, TrashView, TrustedDeviceView,
};
#[cfg(test)]
use localsync_proto::PathBytes;
use localsync_proto::{DeviceId, EntryKind, MappingId, PathKey, PathStyle, PeerName, SyncMode};
use slint::{ComponentHandle as _, ModelRc, SharedString, Timer, TimerMode, VecModel};

/// Slint 生成的代码带有 `unwrap` / `todo` 与非 Debug 类型，集中在这里放行；
/// 本 crate 自己的代码仍受 workspace 门禁约束。
#[allow(
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo
)]
mod generated {
    slint::include_modules!();
}

use generated::{
    ConflictRow, DeleteRow, DirRow, DirectoryRow, MainWindow, MappingRow, NameFilterRow,
    PairRequestRow, PeerRow, PreviewRow, RemoteFileRow, SummaryStat, TrashGroupRow,
    TrashRestoreRow, TrashRow, TrustedRow,
};

const LISTEN_ADDR: &str = "0.0.0.0:0";
/// 界面展示的当前应用版本，取 workspace 版本。
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// 桌面窗口宽度低于该值：侧边导航收成图标栏，设备详情改单栏。
const NARROW_WIDTH: f32 = 860.0;
/// 桌面窗口宽度 / 高度低于该值：卡片与说明文字进入紧凑排版。
const COMPACT_WIDTH: f32 = 720.0;
const COMPACT_HEIGHT: f32 = 560.0;
/// 窗口高度低于该值：页面收起副标题与概览，把纵向空间留给列表。
const SHORT_HEIGHT: f32 = 560.0;
/// 对方目录树一次最多渲染的行数；超出的部分提示用户收起目录后再看。
const REMOTE_ROW_LIMIT: usize = 5000;

/// 刷新本机页身份卡片中的应用版本文案（含当前界面语言前缀）。
fn sync_app_version(window: &MainWindow) {
    let label: SharedString = t!("Version {}", APP_VERSION).into();
    if window.get_app_version() != label {
        window.set_app_version(label);
    }
}

/// 按窗口逻辑尺寸刷新布局断点；运行期轮询与测试夹具共用同一份判定。
/// Android 全文件权限：桌面返回 `None`，整行入口隐藏；Android 每 1 s 重查一次，
/// 覆盖「系统设置页返回」这类不产生事件的状态变化。
fn sync_notification_permission(window: &MainWindow) {
    let Some(enabled) = localsync_platform::notification_access_granted() else {
        window.set_show_notification_permission(false);
        return;
    };
    window.set_show_notification_permission(true);
    window.set_notification_granted(enabled);
    let label: SharedString = if enabled {
        t!("Granted").into()
    } else {
        t!("Not granted").into()
    };
    if window.get_notification_permission() != label {
        window.set_notification_permission(label);
    }
}

fn sync_storage_permission(window: &MainWindow) {
    let Some(granted) = localsync_platform::storage_access_granted() else {
        window.set_show_storage_permission(false);
        return;
    };
    window.set_show_storage_permission(true);
    window.set_storage_granted(granted);
    let label: SharedString = if granted {
        t!("Granted").into()
    } else {
        t!("Not granted").into()
    };
    if window.get_storage_permission() != label {
        window.set_storage_permission(label);
    }
}

fn apply_layout_flags(window: &MainWindow, width: f32, height: f32) {
    window.set_compact(window.get_mobile() || width < COMPACT_WIDTH || height < COMPACT_HEIGHT);
    window.set_narrow(!window.get_mobile() && width < NARROW_WIDTH);
    window.set_short(height < SHORT_HEIGHT);
}

/// 按系统语言初始化界面文案；启动窗口前的错误提示也用它。
pub fn init_process_locale() {
    i18n::set_locale(i18n::resolve(
        LocalePreference::System,
        localsync_platform::system_locale().as_deref(),
    ));
}

/// 桌面启动失败对话框标题（窗口创建前，无法依赖 Slint 翻译）。
#[must_use]
pub fn startup_error_title() -> String {
    t!("LocalSync failed to start")
}

/// 桌面入口：数据目录取平台默认值。
pub fn run_desktop() -> Result<(), Box<dyn std::error::Error>> {
    init_process_locale();
    run_ui(localsync_platform::default_data_dir()?)
}

/// Android 入口：由 `android-activity` 在原生线程上调用。
///
/// 数据目录取应用内部目录（`files/localsync`），与桌面共用同一套身份 / SQLite /
/// 会话代码；FFI 边界用 `catch_unwind` 拦住 panic。
#[cfg(target_os = "android")]
// `no_mangle` 是 Android JNI 入口的硬要求；这是本 crate 唯一允许的 unsafe 属性，
// 函数本体仍只用安全 Rust，并用 catch_unwind 拦住 panic。
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn android_main(app: slint::android::AndroidApp) {
    init_process_locale();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_android(app)));
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("[localsync-ui] android_main 退出：{error}"),
        Err(_) => eprintln!("[localsync-ui] android_main panic"),
    }
}

/// Android 启动序列：先取内部数据目录，再初始化 Slint 后端。
#[cfg(target_os = "android")]
fn run_android(app: slint::android::AndroidApp) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = app
        .internal_data_path()
        .ok_or(t!("Android internal data folder is unavailable"))?
        .join("localsync");
    slint::android::init(app)?;
    run_ui(data_dir)
}

fn run_ui(data_dir: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let initial_preference = LocalePreference::System;
    i18n::set_locale(i18n::resolve(
        initial_preference,
        localsync_platform::system_locale().as_deref(),
    ));
    let config = HostConfig {
        data_dir,
        peer_name: PeerName::new(default_peer_name())?,
        listen: LISTEN_ADDR.parse()?,
        discovery: true,
        pair_request_ttl: Duration::from_secs(60),
    };
    let host = Rc::new(RefCell::new(HostHandle::spawn(config)?));

    let window = MainWindow::new()?;
    if let Err(error) = i18n::apply_slint_locale() {
        eprintln!("[localsync-ui] 加载界面翻译失败：{error}");
    }
    window.set_language_index(initial_preference.index());
    // Android 走单栏布局（M8b）；桌面保持两栏。
    window.set_mobile(cfg!(target_os = "android"));
    let state = Rc::new(RefCell::new(UiState::default()));
    let models = Models::new();
    window.set_peers(ModelRc::from(Rc::clone(&models.peers)));
    window.set_pair_requests(ModelRc::from(Rc::clone(&models.pair_requests)));
    window.set_trusted(ModelRc::from(Rc::clone(&models.trusted)));
    window.set_mappings(ModelRc::from(Rc::clone(&models.mappings)));
    window.set_directories(ModelRc::from(Rc::clone(&models.directories)));
    window.set_directory_options(ModelRc::from(Rc::clone(&models.directory_options)));
    window.set_name_filters(ModelRc::from(Rc::clone(&models.name_filters)));
    window.set_name_filter_chips(ModelRc::from(Rc::clone(&models.name_filter_chips)));
    window.set_remote_files(ModelRc::from(Rc::clone(&models.remote_files)));
    window.set_rule_editor_rows(ModelRc::from(Rc::clone(&models.rule_editor_rows)));
    window.set_rule_editor_filters(ModelRc::from(Rc::clone(&models.rule_editor_filters)));
    window.set_preview_items(ModelRc::from(Rc::clone(&models.preview)));
    window.set_trusted_names(ModelRc::from(Rc::clone(&models.trusted_names)));
    window.set_trash(ModelRc::from(Rc::clone(&models.trash)));
    window.set_trash_groups(ModelRc::from(Rc::clone(&models.trash_groups)));
    window.set_trash_confirm_items(ModelRc::from(Rc::clone(&models.trash_confirm_items)));
    window.set_conflicts(ModelRc::from(Rc::clone(&models.conflicts)));
    window.set_delete_paths(ModelRc::from(Rc::clone(&models.delete_paths)));
    window.set_summary_stats(ModelRc::from(Rc::clone(&models.summary_stats)));
    window.set_picker_entries(ModelRc::from(Rc::clone(&models.picker_entries)));
    window.set_preview_filters(ModelRc::from(Rc::clone(&models.preview_filters)));
    window.set_status(t!("Waiting for host to become ready…").into());
    sync_app_version(&window);
    sync_storage_permission(&window);
    sync_notification_permission(&window);

    wire_callbacks(&window, &host, &state, &models);
    wire_back(&window, &state);
    wire_close_request(&window, &state);

    // 桌面窗口在 run() 前先显示，以便立即设置原生标题栏；
    // Android 的窗口由 android-activity 在事件循环中创建。
    #[cfg(not(target_os = "android"))]
    window.show()?;
    set_window_opaque(&window);
    let mut last_dark = window.get_dark_theme();
    let mut last_visible = window.window().is_visible();
    let mut last_minimized = window_minimized(&window);
    let mut last_focused = window_focused(&window);
    let mut repaint_pulse_frames = 0_u8;
    let mut permission_ticks = 0_u32;
    sync_title_bar(&window, last_dark);

    // 100ms 轮询：宿主事件只在本机吞吐，轮询延迟对界面无感；不用额外异步线程。
    let timer = Timer::default();
    {
        let weak = window.as_weak();
        let host = Rc::clone(&host);
        let state = Rc::clone(&state);
        let models = models.clone();
        timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            // 系统权限页返回后没有任何事件，按 1 s 节拍重查，避免整行状态停在旧值。
            permission_ticks = permission_ticks.wrapping_add(1);
            if permission_ticks.is_multiple_of(10) {
                sync_storage_permission(&window);
                sync_notification_permission(&window);
            }
            let scale = window.window().scale_factor();
            #[allow(clippy::cast_precision_loss)]
            let (logical_width, logical_height) = (
                window.window().size().width as f32 / scale,
                window.window().size().height as f32 / scale,
            );
            apply_layout_flags(&window, logical_width, logical_height);
            {
                let width = name_filter_effective_width(&window);
                let mut st = state.borrow_mut();
                if (st.last_name_filter_width - width).abs() > 0.5 {
                    st.last_name_filter_width = width;
                    refresh_name_filter_chips(&window, &st, &models);
                }
            }
            // Windows 任务栏最小化 / 恢复后，软件渲染器偶尔不会主动重绘；
            // 在可见性或最小化状态切回时显式请求一次，避免恢复后窗口空白。
            let visible = window.window().is_visible();
            let minimized = window_minimized(&window);
            let focused = window_focused(&window);
            let restored = (visible && !last_visible) || (!minimized && last_minimized);
            if restored {
                // Windows 软件渲染器在任务栏隐藏 / 恢复后可能沿用旧的
                // damage 区域，只 request_redraw 会留下未重绘的透明区域。用一个全屏、
                // 极低透明度的覆盖层反复出现 / 消失，连续强制整窗进入脏区。
                set_window_opaque(&window);
                repaint_pulse_frames = 20;
                window.set_repaint_pulse(0.004);
                window.window().request_redraw();
            } else if repaint_pulse_frames > 0 {
                repaint_pulse_frames = repaint_pulse_frames.saturating_sub(1);
                // 交替 0.004 / 0：只要覆盖层几何变化，整窗就会重新进入 damage；
                // 0.004 的透明度在浅色和深色下都不可见。计数归零时确保覆盖层被移除。
                if repaint_pulse_frames == 0 {
                    window.set_repaint_pulse(0.0);
                } else {
                    window.set_repaint_pulse(if repaint_pulse_frames.is_multiple_of(2) {
                        0.004
                    } else {
                        0.0
                    });
                }
                window.window().request_redraw();
            } else if focused && !last_focused {
                window.window().request_redraw();
            }
            last_visible = visible;
            last_minimized = minimized;
            last_focused = focused;
            let dark = window.get_dark_theme();
            if dark != last_dark {
                sync_title_bar(&window, dark);
                last_dark = dark;
            }
            loop {
                let Ok(event) = host.borrow_mut().try_next_event() else {
                    break;
                };
                // 映射列表实时化后，对端删除共享会让当前预演结果失去依据：UI 清理
                // 视图的同时必须释放引擎里的预演 / 方向租约。
                let was_previewing = matches!(&event, HostEvent::Mappings(_)) && {
                    let st = state.borrow();
                    st.preview.is_some() && !st.syncing
                };
                apply_event(&window, &mut state.borrow_mut(), &models, event);
                if was_previewing && state.borrow().preview.is_none() {
                    let _ = host.borrow().send(HostCommand::SyncCancel);
                }
            }
            pump_trash_classification(&host, &mut state.borrow_mut());
            let auto_connect = state.borrow_mut().pending_auto_connect.take();
            if let Some(target) = auto_connect {
                if host.borrow().send(HostCommand::Connect { target }) {
                    window.set_connecting(true);
                    window.set_status_error(false);
                    window.set_status_kind(0);
                    window.set_status(t!("Paired, connecting…").into());
                } else {
                    window.set_status_kind(3);
                    window.set_status(t!("Host stopped; cannot connect").into());
                    window.set_status_error(true);
                }
            }
            let pending_remote = {
                let mut st = state.borrow_mut();
                take_ready_remote(&mut st)
            };
            if let Some(mapping_id) = pending_remote {
                request_remote_browse(&window, &host, &mut state.borrow_mut(), &models, mapping_id);
            }
            let mut state = state.borrow_mut();
            if let Some(until) = state.toast_until
                && Instant::now() >= until
            {
                state.toast_until = None;
                state.trash_refresh_toast = false;
                window.set_toast("".into());
            }
        });
    }

    window.run()?;

    // 先停事件泵，再显式关闭宿主（停止 mDNS、关闭端点、等待线程收尾）。
    drop(timer);
    if let Ok(host) = Rc::try_unwrap(host) {
        host.into_inner().shutdown();
    }
    Ok(())
}

/// 原生标题栏跟随主题：Windows 由 DWM 绘制，其它平台由桌面环境统一绘制。
///
/// 平台差异集中在 `localsync_platform::set_dark_title_bar`：这里只取当前窗口的
/// 原始句柄；无原生窗口（测试后端 / 窗口尚未创建）时静默跳过。
#[cfg(not(target_os = "android"))]
fn sync_title_bar(window: &MainWindow, dark: bool) {
    use slint::winit_030::WinitWindowAccessor as _;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

    let _ = window.window().with_winit_window(|winit_window| {
        winit_window
            .window_handle()
            .ok()
            .is_some_and(|handle| match handle.as_raw() {
                RawWindowHandle::Win32(win32) => {
                    localsync_platform::set_dark_title_bar(win32.hwnd.get(), dark)
                }
                _ => false,
            })
    });
}

/// Android 没有可单独设置标题栏的桌面窗口，保持空操作。
#[cfg(target_os = "android")]
fn sync_title_bar(_window: &MainWindow, _dark: bool) {}

/// 窗口是否处于最小化状态；Android 没有这个状态。
#[cfg(not(target_os = "android"))]
fn window_minimized(window: &MainWindow) -> bool {
    use slint::winit_030::WinitWindowAccessor as _;

    window
        .window()
        .with_winit_window(|winit_window| winit_window.is_minimized().unwrap_or(false))
        .unwrap_or(false)
}

#[cfg(target_os = "android")]
fn window_minimized(_window: &MainWindow) -> bool {
    false
}

/// 窗口是否拥有键盘焦点；用于任务栏恢复后主动重绘。
#[cfg(not(target_os = "android"))]
fn window_focused(window: &MainWindow) -> bool {
    use slint::winit_030::WinitWindowAccessor as _;

    window
        .window()
        .with_winit_window(|winit_window| winit_window.has_focus())
        .unwrap_or(false)
}

#[cfg(target_os = "android")]
fn window_focused(_window: &MainWindow) -> bool {
    false
}

/// Slint 默认创建透明窗口；本应用界面完全不透明，关掉透明可以避免
/// 任务栏恢复后未重绘区域直接透出桌面。
#[cfg(not(target_os = "android"))]
fn set_window_opaque(window: &MainWindow) {
    use slint::winit_030::WinitWindowAccessor as _;

    let _ = window
        .window()
        .with_winit_window(|winit_window| winit_window.set_transparent(false));
}

#[cfg(target_os = "android")]
fn set_window_opaque(_window: &MainWindow) {}

/// 界面侧缓存的宿主事件数据。
#[derive(Default)]
struct UiState {
    peers: Vec<PeerView>,
    trusted: Vec<TrustedDeviceView>,
    mappings: Vec<MappingView>,
    /// 我的目录；与连接和映射列表分开，没有配对设备也存在。
    directories: Vec<DirectoryView>,
    /// 全局名称过滤（同步时忽略同名文件 / 目录）；只影响本机计划与校验。
    name_filters: Vec<String>,
    /// 名称过滤标签流是否已展开（展开后显示全部标签，不再限制 3 行）。
    name_filters_expanded: bool,
    /// 上次名称过滤卡片的计算宽度；窗口缩放后据此重算标签折叠数。
    last_name_filter_width: f32,
    connected_peer: Option<DeviceId>,
    /// 当前会话的对端展示名 / 地址，用于对话框关闭后恢复状态行。
    connected_name: Option<String>,
    connected_addr: Option<String>,
    /// 当前会话是否由本端主动拨号；仅用于展示方向，不限制同步。
    outbound: bool,
    /// 待用户处理的入站配对请求；与主动配对的浮层互斥。
    pair_requests: Vec<PairRequestView>,
    /// 已接受某个入站请求，等待对端确认。
    pair_request_busy: bool,
    /// 本机主动配对的目标（设备前缀 + 连接目标），用于配对成功后自动建会话。
    pair_connect_after: Option<(String, HostTarget)>,
    /// 配对成功、等待信任列表带回最近地址后再自动连接。
    auto_connect_peer: Option<DeviceId>,
    /// 事件处理完成后由 UI 定时器发送一次 `Connect`。
    pending_auto_connect: Option<HostTarget>,
    /// 对方共享目录的只读浏览状态；只随当前选中映射存在。
    remote: Option<RemoteBrowse>,
    /// 路径规则编辑面：本机共享范围（源端）或单条映射的不同步规则（接收端）。
    rule_editor: Option<RuleEditor>,
    /// 待确认的源端共享范围新增排除（仅已发布目录需要二次确认）。
    pending_share_scope: Option<PendingShareScope>,
    /// 已选中映射、等会话可用后再发浏览命令。
    pending_remote: Option<MappingId>,
    selected: Option<MappingId>,
    /// 当前操作的目录；与 `selected` 互斥，用于目录对话框。
    selected_directory: Option<i64>,
    /// 设备详情当前选中的设备；断开后保留在详情页直到返回列表。
    selected_device: Option<DeviceId>,
    preview: Option<PreviewState>,
    previewing: bool,
    syncing: bool,
    dialog_pending: bool,
    /// 已加载的回收站条目（全部本机目录；打开页签时整体刷新）。
    trash: Vec<TrashView>,
    /// 导航徽标条数；来自宿主的计数事件，不依赖是否打开过页签。
    trash_pending: usize,
    /// 当前打开的目录分组；`None` 表示目录总览。
    trash_open: Option<i64>,
    /// 当前分组内已渲染的条目数（本地分页，避免一次创建所有行）。
    trash_visible: usize,
    /// 总览中已渲染的目录数。
    trash_group_visible: usize,
    /// 回收站过滤器：时间范围 / 排序 / 状态 / 路径搜索。
    trash_filter: TrashFilterState,
    /// 已勾选、等待批量恢复的回收站行 ID。
    trash_selection: HashSet<i64>,
    /// 已请求但尚未返回的状态校验行，避免重复下发。
    trash_classify_pending: HashSet<i64>,
    /// 等待下发给宿主的状态校验行。
    trash_classify_queue: Vec<i64>,
    /// 手动刷新回收站时，在数据到达后提示一次“已刷新”。
    trash_refresh_toast: bool,
    /// 恢复确认框中已确定的提交 ID；确认时按此提交，避免预览与执行不一致。
    trash_confirm_ids: Vec<i64>,
    /// 移动端已折叠的分段（0 = 已过期，1 = 即将到期，2 = 保留中）。
    trash_collapsed: HashSet<i32>,
    /// 彻底删除确认框中待删除的条目 ID。
    trash_delete_ids: Vec<i64>,
    /// 清空确认框的作用域；`None` 表示单项彻底删除。
    trash_empty_scope: Option<TrashEmptyScope>,
    /// 预演中的冲突与已提交的逐项选择。
    conflicts: Vec<ConflictState>,
    /// 冲突对话框的草稿选择；保存后才写回 `conflicts`。
    conflict_draft: Vec<Option<ConflictChoice>>,
    /// 当前预演过滤器；0 = 全部，1 = 待处理，2 = 新增，3 = 更新，4 = 删除，5 = 冲突。
    preview_filter: i32,
    /// 对方目录树的忽略过滤器：全部 / 已忽略。
    remote_filter: RemoteFilter,
    /// 文件结构卡片是否展开；默认折叠，切换映射或离开详情时回到折叠。
    remote_open: bool,
    /// Toast 自动消失时间。
    toast_until: Option<Instant>,
    /// 目录选择器当前路径；选中后写入 `mapping-root`。
    picker_path: Option<PathBuf>,
    /// 全量进度起点，用于 UI 计算平均速度与 ETA。
    progress_started_at: Option<Instant>,
    /// 已发出、等待宿主回应的状态型操作；避免用展示文案判断语言无关的状态。
    pending_status: Option<PendingStatus>,
    /// 当前界面语言偏好（持久化值由宿主下发 / 保存）。
    locale_preference: LocalePreference,
    /// 最近一次同步汇总；切换语言时据此重算汇总文案。
    summary_view: Option<SyncSummaryView>,
    /// 默认下载目录；`None` 表示未设置，每次接收时选择。
    download_dir: Option<PathBuf>,
    /// 当前会话对端是否协商支持临时直传。
    file_transfer_capable: bool,
    /// 本端是否有进行中的直传（发送或接收）。
    transfer_active: bool,
    /// 是否正在显示入站直传确认框。
    incoming_offer: bool,
    /// 内置目录 / 文件选择器的使用目标。
    picker_target: PickerTarget,
    /// 文件选择模式下已勾选的文件。
    picker_files: HashSet<PathBuf>,
}

/// 内置选择器当前为哪个入口服务。
#[cfg_attr(all(not(test), not(target_os = "android")), allow(dead_code))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PickerTarget {
    /// 设置本机 / 映射目录输入框。
    #[default]
    MappingRoot,
    /// 设置默认下载目录。
    DownloadDir,
    /// 设置本次直传保存目录。
    IncomingDir,
}

/// 发送后会立即在状态行显示「进行中」，并在对应事件到达时改成成功提示的操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingStatus {
    UpdateIgnoreRules,
    EnableShare,
    DisableShare,
    UpdateShareScope,
    UpdateNameFilters,
}

fn take_pending_status(state: &mut UiState, expected: PendingStatus) -> bool {
    if state.pending_status == Some(expected) {
        state.pending_status = None;
        true
    } else {
        false
    }
}

struct PairRequestView {
    peer: DeviceId,
    name: String,
    code: String,
}

/// 对方目录树的忽略过滤器。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RemoteFilter {
    /// 全部可同步条目：隐藏规则子树，保留包含忽略内容的父目录。
    #[default]
    All,
    /// 只展示规则子树与通向它们的父目录。
    Ignored,
}

impl RemoteFilter {
    fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Ignored,
            _ => Self::All,
        }
    }

    fn index(self) -> i32 {
        match self {
            Self::All => 0,
            Self::Ignored => 1,
        }
    }

    /// 按忽略范围决定条目是否进入当前树。
    fn keeps(self, scope: IgnoreScope) -> bool {
        match self {
            // “全部”指全部可同步条目：规则祖先本身没被忽略，保留；规则子树隐藏。
            Self::All => scope != IgnoreScope::Ignored,
            // “已忽略”保留规则子树，同时保留通向它们的父目录，避免条目孤立。
            Self::Ignored => scope.matches(),
        }
    }

    fn empty_text(self) -> String {
        match self {
            Self::All => t!("No items available to sync"),
            Self::Ignored => t!("No excluded items"),
        }
    }
}

/// 回收站时间范围。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TrashRange {
    /// 最近 7 天。
    #[default]
    Week,
    /// 最近 30 天（保留期上限）。
    Month,
    /// 不按时间过滤。
    All,
}

impl TrashRange {
    fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Month,
            2 => Self::All,
            _ => Self::Week,
        }
    }

    fn index(self) -> i32 {
        match self {
            Self::Week => 0,
            Self::Month => 1,
            Self::All => 2,
        }
    }

    /// 起始时间；`None` 表示不限。
    fn since(self, now: i64) -> Option<i64> {
        match self {
            Self::Week => Some(now.saturating_sub(7 * 86_400_000)),
            Self::Month => Some(now.saturating_sub(30 * 86_400_000)),
            Self::All => None,
        }
    }
}

/// 回收站排序。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TrashSort {
    /// 最近删除在前。
    #[default]
    Newest,
    /// 最早删除在前。
    Oldest,
    /// 占用空间大的在前。
    Largest,
    /// 按剩余保留时间升序，最快过期的排在最前。
    Expiring,
}

impl TrashSort {
    fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Oldest,
            2 => Self::Largest,
            3 => Self::Expiring,
            _ => Self::Newest,
        }
    }

    fn index(self) -> i32 {
        match self {
            Self::Newest => 0,
            Self::Oldest => 1,
            Self::Largest => 2,
            Self::Expiring => 3,
        }
    }
}

/// 回收站状态过滤。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TrashStatus {
    /// 全部（含尚未校验的行）。
    #[default]
    All,
    /// 仅可恢复。
    Restorable,
    /// 仅异常：目标已存在 / 副本缺失 / 已过期。
    Blocked,
}

impl TrashStatus {
    fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Restorable,
            2 => Self::Blocked,
            _ => Self::All,
        }
    }

    fn index(self) -> i32 {
        match self {
            Self::All => 0,
            Self::Restorable => 1,
            Self::Blocked => 2,
        }
    }

    fn keeps(self, state: TrashStateView) -> bool {
        match self {
            Self::All => true,
            Self::Restorable => state == TrashStateView::Restorable,
            Self::Blocked => matches!(
                state,
                TrashStateView::TargetOccupied | TrashStateView::Missing | TrashStateView::Expired
            ),
        }
    }
}

/// 回收站过滤器与排序；只在界面内使用，不改协议。
#[derive(Debug, Clone, Default)]
struct TrashFilterState {
    range: TrashRange,
    sort: TrashSort,
    status: TrashStatus,
    search: String,
    /// 临期提示条的直接筛选：只保留 7 天内到期（含已过期）的条目。
    expiring_only: bool,
}

/// 「清空回收站」确认框的作用域；确认时发送 `TrashEmpty` 而非逐条 `TrashDelete`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrashEmptyScope {
    /// 全部本机目录。
    All,
    /// 当前打开的本机目录。
    Directory(i64),
}

/// 对方共享目录的浏览状态。条目来自宿主事件，树形结构只由 UI 组织。
#[derive(Default)]
struct RemoteBrowse {
    mapping_id: Option<MappingId>,
    entries: Vec<RemoteFileView>,
    /// 已展开的目录（协议路径在本机的解码结果）。默认全部折叠。
    expanded: HashSet<PathBuf>,
    /// 已勾选的行；批量忽略 / 取消忽略只作用于当前过滤器下可选的行。
    selection: HashSet<PathBuf>,
    loading: bool,
    error: Option<String>,
}

/// 一次目录树刷新结果。`id` 是宿主条目下标，展开回调不经路径字符串。
struct RemoteTree {
    rows: Vec<RemoteFileRow>,
    dir_count: usize,
    file_count: usize,
    total_bytes: u64,
    /// 自身或上级被忽略的条目数（含目录）。
    ignored_count: usize,
    truncated: bool,
}

/// 路径规则编辑面的来源：源端共享范围 / 接收端按映射不同步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleEditorMode {
    /// 本机目录对外发布时的排除（从共享清单剔除）。
    ShareScope,
    /// 单条映射拉取时的排除（仅本机计划与校验）。
    MappingRules,
}

/// 共享范围 / 不同步规则编辑面里的一条条目。
#[derive(Debug, Clone)]
struct RuleEntry {
    path: PathBuf,
    kind: EntryKind,
    size: u64,
    /// 由已保存规则补出的条目（目录中已不存在或当前离线），只用于查看 / 恢复规则。
    rule_only: bool,
}

/// 规则编辑面的界面状态。
struct RuleEditor {
    mode: RuleEditorMode,
    directory_id: Option<i64>,
    mapping_id: Option<MappingId>,
    directory_name: String,
    directory_root: String,
    directory_published: bool,
    mapping_subtitle: String,
    entries: Vec<RuleEntry>,
    rules: Vec<IgnoredPathView>,
    expanded: HashSet<PathBuf>,
    selection: HashSet<PathBuf>,
    filter: RemoteFilter,
    loading: bool,
    error: Option<String>,
}

/// 已发布目录新增共享排除前的待确认项。
struct PendingShareScope {
    directory_id: i64,
    paths: Vec<PathBuf>,
}

struct ConflictState {
    key: PathKey,
    path: PathBuf,
    local_size: Option<u64>,
    remote_size: Option<u64>,
    choice: Option<ConflictChoice>,
}

struct PreviewState {
    view: SyncPreviewView,
    /// 已发送 `SyncExecute`；预演结果已被宿主消费，不能再次执行。
    executed: bool,
}

/// Slint 模型句柄；事件回调与定时器共享。
#[derive(Clone)]
struct Models {
    peers: Rc<VecModel<PeerRow>>,
    pair_requests: Rc<VecModel<PairRequestRow>>,
    trusted: Rc<VecModel<TrustedRow>>,
    mappings: Rc<VecModel<MappingRow>>,
    directories: Rc<VecModel<DirectoryRow>>,
    directory_options: Rc<VecModel<DirectoryRow>>,
    name_filters: Rc<VecModel<NameFilterRow>>,
    name_filter_chips: Rc<VecModel<NameFilterRow>>,
    remote_files: Rc<VecModel<RemoteFileRow>>,
    rule_editor_rows: Rc<VecModel<RemoteFileRow>>,
    rule_editor_filters: Rc<VecModel<SharedString>>,
    preview: Rc<VecModel<PreviewRow>>,
    trusted_names: Rc<VecModel<SharedString>>,
    trash: Rc<VecModel<TrashRow>>,
    trash_groups: Rc<VecModel<TrashGroupRow>>,
    trash_confirm_items: Rc<VecModel<TrashRestoreRow>>,
    conflicts: Rc<VecModel<ConflictRow>>,
    delete_paths: Rc<VecModel<DeleteRow>>,
    summary_stats: Rc<VecModel<SummaryStat>>,
    picker_entries: Rc<VecModel<DirRow>>,
    preview_filters: Rc<VecModel<SharedString>>,
}

impl Models {
    fn new() -> Self {
        Self {
            peers: Rc::new(VecModel::default()),
            pair_requests: Rc::new(VecModel::default()),
            trusted: Rc::new(VecModel::default()),
            mappings: Rc::new(VecModel::default()),
            directories: Rc::new(VecModel::default()),
            directory_options: Rc::new(VecModel::default()),
            name_filters: Rc::new(VecModel::default()),
            name_filter_chips: Rc::new(VecModel::default()),
            remote_files: Rc::new(VecModel::default()),
            rule_editor_rows: Rc::new(VecModel::default()),
            rule_editor_filters: Rc::new(VecModel::default()),
            preview: Rc::new(VecModel::default()),
            trusted_names: Rc::new(VecModel::default()),
            trash: Rc::new(VecModel::default()),
            trash_groups: Rc::new(VecModel::default()),
            trash_confirm_items: Rc::new(VecModel::default()),
            conflicts: Rc::new(VecModel::default()),
            delete_paths: Rc::new(VecModel::default()),
            summary_stats: Rc::new(VecModel::default()),
            picker_entries: Rc::new(VecModel::default()),
            preview_filters: Rc::new(VecModel::default()),
        }
    }
}

/// 打开本机改名对话框：输入框预填当前名字，错误与忙碌状态清零。
fn open_device_name_dialog(window: &MainWindow) {
    window.set_device_name_input(window.get_device_name());
    window.set_dialog("rename-device".into());
    window.set_dialog_title(t!("Device name").into());
    window.set_dialog_hint("".into());
    window.set_dialog_error("".into());
    window.set_dialog_busy(false);
}

fn wire_callbacks(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &Rc<RefCell<UiState>>,
    models: &Models,
) {
    window.on_language_changed({
        let weak = window.as_weak();
        let host = Rc::clone(host);
        let state = Rc::clone(state);
        let models = models.clone();
        move |index| {
            let preference = LocalePreference::from_index(index);
            let weak = weak.clone();
            let host = Rc::clone(&host);
            let state = Rc::clone(&state);
            let models = models.clone();
            // 等下拉弹层关闭后再切换语言，避免在弹层仍打开时重建模型和文案导致抖动。
            Timer::single_shot(Duration::from_millis(1), move || {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                apply_ui_locale(&window, &mut state.borrow_mut(), &models, preference);
                if !host.borrow().send(HostCommand::SetUiLocale {
                    locale: preference.as_setting().to_owned(),
                }) {
                    window.set_status_error(true);
                    window.set_status_kind(3);
                    window.set_status(t!("Host stopped").into());
                }
            });
        }
    });

    window.on_export_logs({
        let weak = window.as_weak();
        let host = Rc::clone(host);
        move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if host.borrow_mut().send(HostCommand::ExportLogs) {
                window.set_status_error(false);
                window.set_status(t!("Exporting session logs…").into());
            } else {
                window.set_status_error(true);
                window.set_status(t!("Host stopped; cannot export logs").into());
            }
        }
    });

    window.on_request_notification_permission({
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            match localsync_platform::request_notification_access() {
                Ok(()) => {
                    window.set_status_error(false);
                    window.set_status(
                        t!("Notification access requested; allow it to show sync progress").into(),
                    );
                }
                Err(error) => {
                    window.set_status_error(true);
                    window.set_status(
                        t!("Cannot request notification access: {error}", error).into(),
                    );
                }
            }
        }
    });

    window.on_request_storage_permission({
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            match localsync_platform::request_storage_access() {
                Ok(()) => {
                    window.set_status_error(false);
                    window
                        .set_status(t!("Storage access settings opened; refresh on return").into());
                }
                Err(error) => {
                    window.set_status_error(true);
                    window.set_status(
                        t!("Cannot open storage access settings: {error}", error).into(),
                    );
                }
            }
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_pair_peer(move |prefix, title| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if window.get_pairing() {
            return;
        }
        let Some(target) = HostTarget::parse(prefix.as_str()) else {
            window.set_status(t!("Invalid device address; cannot pair").into());
            window.set_status_error(true);
            return;
        };
        if handle.borrow().send(HostCommand::Pair {
            target: target.clone(),
        }) {
            shared.borrow_mut().pair_connect_after = Some((prefix.as_str().to_owned(), target));
            window.set_pairing(true);
            window.set_pair_busy(false);
            window.set_pair_cancelling(false);
            window.set_pair_code("".into());
            window.set_pair_title(t!("Pair with {title}", title).into());
            window.set_pair_hint(
                t!("Request sent; wait for the remote device to accept in Add device.").into(),
            );
            window.set_status_error(false);
            window.set_status(t!("Pairing with {title}", title).into());
        } else {
            window.set_status(t!("Host stopped; cannot pair").into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_pair_respond(move |accept| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !handle.borrow().send(HostCommand::PairRespond { accept }) {
            window.set_status(t!("Host stopped; cannot answer pairing request").into());
            window.set_status_error(true);
            return;
        }
        shared.borrow_mut().pair_request_busy = true;
        window.set_pair_request_busy(true);
        window.set_pair_busy(true);
        window.set_pair_hint(if accept {
            t!("Confirmed; waiting for remote confirmation…").into()
        } else {
            t!("Cancelling pairing…").into()
        });
    });

    let weak = window.as_weak();
    window.on_open_pair_requests(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_tab(0);
        window.set_discovery_open(true);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_pair_cancel(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let sent = handle.borrow().send(HostCommand::CancelPair);
        // 出站配对在等待本机确认时需要回绝；CancelPair 同时覆盖入站请求。
        let responded = handle
            .borrow()
            .send(HostCommand::PairRespond { accept: false });
        if sent || responded {
            window.set_pair_cancelling(true);
            window.set_pair_busy(true);
            window.set_pair_hint(t!("Cancelling pairing…").into());
        } else {
            window.set_status(t!("Host stopped; cannot cancel pairing").into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_disconnect(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if shared.borrow().syncing {
            clear_toast(&window, &mut shared.borrow_mut());
            window.set_status_kind(2);
            window.set_status(t!("Syncing; disconnect after it finishes.").into());
            return;
        }
        if handle.borrow().send(HostCommand::Disconnect) {
            window.set_status(t!("Disconnecting…").into());
        } else {
            window.set_status(t!("Host stopped").into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let tab_models = models.clone();
    window.on_switch_tab(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        switch_tab(&window, &handle, &shared, &tab_models, index);
    });

    // 主界面：点击已连接设备进入详情。
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let device_models = models.clone();
    window.on_select_device(move |peer| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(device_id) = parse_device_id(peer.as_str()) else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        if st.preview.is_some() {
            let _ = handle.borrow().send(HostCommand::SyncCancel);
        }
        clear_preview(&window, &mut st, &device_models);
        clear_remote(&window, &mut st, &device_models);
        st.selected_device = Some(device_id);
        st.selected = None;
        st.selected_directory = None;
        window.set_tab(0);
        window.set_tech_open(false);
        refresh_views(&window, &st, &device_models);
        let _ = handle.borrow().send(HostCommand::SetDetailPeer {
            peer: Some(device_id),
        });
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let back_models = models.clone();
    window.on_clear_device_selection(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if shared.borrow().syncing || shared.borrow().previewing || shared.borrow().transfer_active
        {
            return;
        }
        leave_device_detail_with_host(&window, &handle, &shared, &back_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let select_models = models.clone();
    window.on_select_mapping(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(mapping_id) = parse_mapping_id(id.as_str()) else {
            return;
        };
        {
            let mut st = shared.borrow_mut();
            if st.syncing || st.previewing || st.transfer_active {
                return;
            }
            if st.preview.is_some() {
                let _ = handle.borrow().send(HostCommand::SyncCancel);
            }
            clear_preview(&window, &mut st, &select_models);
            st.selected = Some(mapping_id);
            st.selected_directory = None;
            // 过滤器按目录重置，避免在“已忽略”视图下打开一个没有任何规则的新目录。
            st.remote_filter = RemoteFilter::All;
            // 文件结构默认折叠：先显示标题与汇总，用户需要时再展开。
            st.remote_open = false;
            window.set_tech_open(false);
            if let Some((peer, mode, root)) = st
                .mappings
                .iter()
                .find(|m| m.mapping_id == mapping_id)
                .map(|mapping| {
                    (
                        mapping.peer,
                        mapping.mode,
                        mapping
                            .root
                            .as_ref()
                            .map(|root| root.display().to_string())
                            .unwrap_or_default(),
                    )
                })
            {
                st.selected_device = Some(peer);
                window.set_sync_mode_index(mode_index(mode));
                window.set_mapping_root(root.into());
            }
            refresh_views(&window, &st, &select_models);
            request_remote_browse(&window, &handle, &mut st, &select_models, mapping_id);
        }
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let remote_open_models = models.clone();
    window.on_toggle_remote_open(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        toggle_remote_open(&window, &mut st, &remote_open_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let remote_models = models.clone();
    window.on_toggle_remote_row(move |row_id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        toggle_remote_row(&window, &mut st, &remote_models, row_id);
    });

    // 文件结构多选：勾选只改变本地列表状态，批量操作由顶部固定按钮触发。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let selection_models = models.clone();
    window.on_remote_toggle_select(move |row_id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        toggle_remote_selection(&window, &mut st, &selection_models, row_id);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let select_all_models = models.clone();
    window.on_remote_select_all(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        select_all_remote(&window, &mut st, &select_all_models);
    });

    // 顶部固定按钮批量下发忽略规则：规则属于当前映射，只影响本机计划。
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let ignore_models = models.clone();
    window.on_remote_ignore_selected(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        apply_remote_ignore(&window, &handle, &mut st, &ignore_models, true);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let unignore_models = models.clone();
    window.on_remote_unignore_selected(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        apply_remote_ignore(&window, &handle, &mut st, &unignore_models, false);
    });

    // 文件结构过滤：只影响列表行，不重新拉清单，也不改变忽略规则。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let filter_models = models.clone();
    window.on_remote_filter_changed(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        set_remote_filter(
            &window,
            &mut st,
            &filter_models,
            RemoteFilter::from_index(index),
        );
    });

    // 手机端单栏：从目录详情返回设备详情；不涉及宿主命令。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let back_models = models.clone();
    window.on_clear_mapping_selection(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        clear_mapping_selection(&window, &mut st, &back_models);
        window.set_tech_open(false);
    });

    // 页内通知可手动关闭：回到真实空闲状态，而不是留一块空白或旧错误。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_dismiss_notice(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        dismiss_notice(&window, &shared.borrow());
    });

    // 已知设备按最近地址兜底：优先用 mDNS 当前发现的前缀，其次用最近成功地址。
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_connect_trusted(move |prefix, addr, title| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let discovered = HostTarget::parse(prefix.as_str());
        let target = if discovered.as_ref().is_some_and(|target| {
            matches!(target, HostTarget::DevicePrefix(prefix) if shared.borrow().peers.iter().any(|peer| &peer.device_id_prefix == prefix))
        }) {
            discovered
        } else {
            HostTarget::parse(addr.as_str())
        };
        let Some(target) = target else {
            window.set_status(t!("Device is offline with no available address; bring it online and try again.").into());
            window.set_status_error(true);
            return;
        };
        if handle.borrow().send(HostCommand::Connect { target }) {
            window.set_connecting(true);
            window.set_status_error(false);
            // 上一次失败留下的红条不能带进新一轮连接：回到无通知状态。
            window.set_status_kind(0);
            window.set_status(t!("Connecting: {title}", title).into());
        } else {
            window.set_status_kind(3);
            window.set_status(t!("Host stopped; cannot connect").into());
            window.set_status_error(true);
        }
    });

    // 修改映射的本机目录（对方公开目录的本机位置 / 本机公开目录本身）。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let edit_models = models.clone();
    window.on_edit_mapping_root(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(mapping_id) = parse_mapping_id(id.as_str()) else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        let Some((peer, current)) =
            st.mappings
                .iter()
                .find(|m| m.mapping_id == mapping_id)
                .map(|mapping| {
                    (
                        mapping.peer,
                        mapping
                            .root
                            .as_ref()
                            .map(|root| root.display().to_string())
                            .unwrap_or_default(),
                    )
                })
        else {
            return;
        };
        st.selected = Some(mapping_id);
        st.selected_device = Some(peer);
        st.selected_directory = None;
        window.set_mapping_root(current.into());
        window.set_dialog("change-root".into());
        window.set_dialog_title(t!("Change local folder").into());
        window.set_dialog_hint(t!("Choose from My folders").into());
        window.set_dialog_error("".into());
        window.set_dialog_busy(false);
        drop(st);
        refresh_views(&window, &shared.borrow(), &edit_models);
    });

    // 删除共享：移除映射并撤销本端授权，不删除任何用户文件。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let remove_models = models.clone();
    window.on_remove_mapping(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(mapping_id) = parse_mapping_id(id.as_str()) else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        let Some((peer, created_locally)) = st
            .mappings
            .iter()
            .find(|m| m.mapping_id == mapping_id)
            .map(|mapping| (mapping.peer, mapping.created_locally))
        else {
            return;
        };
        st.selected = Some(mapping_id);
        st.selected_device = Some(peer);
        st.selected_directory = None;
        window.set_mapping_root("".into());
        window.set_dialog("delete".into());
        window.set_dialog_title(t!("Delete shared folder").into());
        window.set_dialog_hint(
            if created_locally {
                t!("Delete this share from all devices and revoke access; no files are deleted.")
            } else {
                t!("Delete this share and revoke local access; no files are deleted.")
            }
            .into(),
        );
        window.set_dialog_error("".into());
        window.set_dialog_busy(false);
        drop(st);
        refresh_views(&window, &shared.borrow(), &remove_models);
    });

    // 本机页：「我的目录」是本机设置，不依赖连接或目标设备。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let directory_edit_models = models.clone();
    window.on_edit_directory(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Ok(directory_id) = id.as_str().parse::<i64>() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        let Some((root, name)) = st
            .directories
            .iter()
            .find(|directory| directory.directory_id == directory_id)
            .map(|directory| (directory.root.display().to_string(), directory.name.clone()))
        else {
            return;
        };
        st.selected = None;
        st.selected_directory = Some(directory_id);
        window.set_mapping_root(root.into());
        window.set_mapping_name(name.into());
        window.set_dialog("change-share".into());
        window.set_dialog_title(t!("Edit folder").into());
        window.set_dialog_hint("".into());
        window.set_dialog_error("".into());
        window.set_dialog_busy(false);
        drop(st);
        refresh_views(&window, &shared.borrow(), &directory_edit_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let directory_remove_models = models.clone();
    window.on_remove_directory(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Ok(directory_id) = id.as_str().parse::<i64>() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing || st.previewing || st.transfer_active {
            return;
        }
        if !st
            .directories
            .iter()
            .any(|directory| directory.directory_id == directory_id)
        {
            return;
        }
        st.selected = None;
        st.selected_directory = Some(directory_id);
        window.set_mapping_root("".into());
        window.set_dialog("remove-directory".into());
        window.set_dialog_title(t!("Remove folder").into());
        window.set_dialog_hint(
            t!("Remove the record from My folders only; disk files are not deleted.").into(),
        );
        window.set_dialog_error("".into());
        window.set_dialog_busy(false);
        drop(st);
        refresh_views(&window, &shared.borrow(), &directory_remove_models);
    });

    // 共享开关：关闭为暂停（保留映射身份），开启为发布 / 恢复。
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_toggle_directory_shared(move |id, shared_flag| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Ok(directory_id) = id.as_str().parse::<i64>() else {
            return;
        };
        let busy = {
            let st = shared.borrow();
            st.syncing || st.previewing || st.transfer_active
        };
        if busy {
            return;
        }
        if handle.borrow().send(HostCommand::SetDirectoryShared {
            directory_id,
            shared: shared_flag,
        }) {
            shared.borrow_mut().pending_status = Some(if shared_flag {
                PendingStatus::EnableShare
            } else {
                PendingStatus::DisableShare
            });
            window.set_status_error(false);
            window.set_status(
                if shared_flag {
                    t!("Enabling sharing…")
                } else {
                    t!("Disabling sharing…")
                }
                .into(),
            );
        } else {
            window.set_status_kind(3);
            window.set_status(t!("Host stopped; cannot update sharing settings").into());
            window.set_status_error(true);
        }
    });

    // 源端共享范围：打开本机目录的排除规则编辑面，加载目录树与规则。
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let scope_models = models.clone();
    window.on_open_share_scope(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Ok(directory_id) = id.as_str().parse::<i64>() else {
            return;
        };
        let mut st = shared.borrow_mut();
        open_share_scope_editor(&window, &handle, &mut st, &scope_models, directory_id);
    });

    // 接收端：每个共享目录的「不同步规则」编辑面，复用当前已加载的对方清单。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let mapping_editor_models = models.clone();
    window.on_open_rule_editor(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        open_mapping_rule_editor(&window, &mut st, &mapping_editor_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let close_models = models.clone();
    window.on_close_rule_editor(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        close_rule_editor(&window, &mut st, &close_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let row_models = models.clone();
    window.on_rule_editor_toggle_row(move |row_id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        rule_editor_toggle_row(&window, &mut st, &row_models, row_id);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let select_models = models.clone();
    window.on_rule_editor_toggle_select(move |row_id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        rule_editor_toggle_selection(&window, &mut st, &select_models, row_id);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let all_models = models.clone();
    window.on_rule_editor_select_all(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        rule_editor_select_all(&window, &mut st, &all_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let filter_models = models.clone();
    window.on_rule_editor_filter_changed(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        set_rule_editor_filter(
            &window,
            &mut st,
            &filter_models,
            RemoteFilter::from_index(index),
        );
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let apply_models = models.clone();
    window.on_rule_editor_apply_selected(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        apply_rule_editor_selected(&window, &handle, &mut st, &apply_models, true);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let restore_models = models.clone();
    window.on_rule_editor_restore_selected(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        apply_rule_editor_selected(&window, &handle, &mut st, &restore_models, false);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let confirm_models = models.clone();
    window.on_share_scope_confirm(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        confirm_share_scope_pending(&window, &handle, &mut st, &confirm_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let cancel_models = models.clone();
    window.on_share_scope_cancel(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        cancel_share_scope_pending(&window, &mut st, &cancel_models);
    });

    // 同步过滤：全局名称过滤，修改后作废已预演结果并立即刷新列表。
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let filter_models = models.clone();
    window.on_add_name_filter(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let input = window.get_name_filter_input();
        let name = input.trim();
        if name.is_empty() {
            window.set_status_error(true);
            window.set_status_kind(3);
            window.set_status(t!("Enter a file name to filter").into());
            return;
        }
        if !prepare_name_filter_edit(&window, &handle, &shared, &filter_models) {
            return;
        }
        if handle.borrow().send(HostCommand::AddNameFilter {
            name: name.to_owned(),
        }) {
            window.set_name_filter_input("".into());
            window.set_name_filter_editing(false);
            refresh_name_filter_chips(&window, &shared.borrow(), &filter_models);
            shared.borrow_mut().pending_status = Some(PendingStatus::UpdateNameFilters);
            window.set_status_error(false);
            window.set_status_kind(0);
            window.set_status(t!("Updating filter names…").into());
        } else {
            window.set_status_error(true);
            window.set_status_kind(3);
            window.set_status(t!("Host stopped; cannot update filter names").into());
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let remove_filter_models = models.clone();
    window.on_remove_name_filter(move |name| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let name = name.as_str().trim();
        if name.is_empty() {
            return;
        }
        if !prepare_name_filter_edit(&window, &handle, &shared, &remove_filter_models) {
            return;
        }
        if handle.borrow().send(HostCommand::RemoveNameFilter {
            name: name.to_owned(),
        }) {
            shared.borrow_mut().pending_status = Some(PendingStatus::UpdateNameFilters);
            window.set_status_error(false);
            window.set_status_kind(0);
            window.set_status(t!("Updating filter names…").into());
        } else {
            window.set_status_error(true);
            window.set_status_kind(3);
            window.set_status(t!("Host stopped; cannot update filter names").into());
        }
    });

    // 标签流展开 / 收起只改变本机显示，不发送宿主命令。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let toggle_filter_models = models.clone();
    window.on_toggle_name_filters(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        toggle_name_filters(&window, &mut shared.borrow_mut(), &toggle_filter_models);
    });

    // 幽灵标签点开后才进入输入态；Esc 取消，编辑时实时按内容伸缩宽度。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let start_models = models.clone();
    window.on_start_name_filter_edit(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            return;
        }
        window.set_name_filter_input("".into());
        window.set_name_filter_editing(true);
        refresh_name_filter_chips(&window, &shared.borrow(), &start_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let cancel_models = models.clone();
    window.on_cancel_name_filter_edit(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_name_filter_input("".into());
        window.set_name_filter_editing(false);
        refresh_name_filter_chips(&window, &shared.borrow(), &cancel_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let edit_models = models.clone();
    window.on_name_filter_input_edited(move |text| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if window.get_name_filter_input() != text {
            window.set_name_filter_input(text);
        }
        refresh_name_filter_chips(&window, &shared.borrow(), &edit_models);
    });

    // 设备详情首次选择本机目录：从「我的目录」选择，不再输入任意路径。
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let picker_models = models.clone();
    window.on_open_root_picker(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let busy = {
            let st = shared.borrow();
            st.syncing || st.previewing || st.transfer_active
        };
        if busy {
            return;
        }
        window.set_dialog("pick-root".into());
        window.set_dialog_title(t!("Choose local folder").into());
        window.set_dialog_hint(t!("Choose from My folders").into());
        window.set_dialog_error("".into());
        window.set_dialog_busy(false);
        refresh_views(&window, &shared.borrow(), &picker_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let pick_models = models.clone();
    window.on_pick_directory(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Ok(directory_id) = id.as_str().parse::<i64>() else {
            return;
        };
        {
            let st = shared.borrow();
            let Some(directory) = st
                .directories
                .iter()
                .find(|directory| directory.directory_id == directory_id)
            else {
                return;
            };
            window.set_mapping_root(directory.root.display().to_string().into());
        }
        if window.get_dialog() == "pick-root" {
            window.set_dialog("".into());
            window.set_dialog_error("".into());
        }
        refresh_views(&window, &shared.borrow(), &pick_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let preview_models = models.clone();
    window.on_preview_mapping(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let st = shared.borrow();
        if st.previewing || st.syncing {
            return;
        }
        let Some(mapping_id) = st.selected else {
            return;
        };
        let Some(mapping) = st.mappings.iter().find(|m| m.mapping_id == mapping_id) else {
            return;
        };
        if st.connected_peer != Some(mapping.peer) {
            drop(st);
            window.set_status(t!("Connect the device that owns this shared folder first").into());
            window.set_status_error(true);
            return;
        }
        let accepted = mapping.accepted;
        let mode = mode_from_index(window.get_sync_mode_index());
        let compare = if window.get_name_only_compare() {
            CompareMode::NameOnly
        } else {
            CompareMode::Hash
        };
        let root = window.get_mapping_root().trim().to_owned();
        drop(st);
        let commands = match preview_commands(mapping_id, accepted, mode, compare, &root) {
            Ok(commands) => commands,
            Err(detail) => {
                window.set_status_kind(3);
                window.set_status(detail.into());
                return;
            }
        };
        let sent = commands
            .into_iter()
            .all(|command| handle.borrow().send(command));
        if sent {
            let mut st = shared.borrow_mut();
            st.previewing = true;
            create_preview_placeholder(&window, &mut st, &preview_models);
            window.set_status_error(false);
            window.set_status(t!("Checking for changes…").into());
        } else {
            window.set_status(t!("Host stopped; cannot check for changes").into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let execute_models = models.clone();
    window.on_execute_sync(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let st = shared.borrow();
        if !can_execute(&st) {
            return;
        }
        let Some(preview) = st.preview.as_ref() else {
            return;
        };
        let confirmation = preview.view.confirmation.clone();
        drop(st);
        if let Some(confirmation) = confirmation {
            let st = shared.borrow();
            open_delete_dialog(&window, &st, &confirmation, &execute_models);
            return;
        }
        execute_with_choices(&window, &mut shared.borrow_mut(), &handle, &execute_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_cancel_sync(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !shared.borrow().syncing {
            return;
        }
        // 只置位一次：重复点击不会再发命令，也不再覆盖状态文案。
        if window.get_stopping() {
            return;
        }
        if handle.borrow().send(HostCommand::SyncCancel) {
            window.set_stopping(true);
            window.set_status_kind(0);
            window.set_status_error(false);
            window.set_status(t!("Stopping…").into());
        } else {
            window.set_status(t!("Host stopped; cannot cancel sync").into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let refresh_models = models.clone();
    window.on_refresh_trash(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            // 同步 / 预演进行中：提示落在回收站页内，不覆盖全局状态行。
            return;
        }
        request_trash(
            &window,
            &handle,
            &mut shared.borrow_mut(),
            &refresh_models,
            true,
        );
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let trash_select_models = models.clone();
    window.on_trash_toggle_select(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            return;
        }
        let mut st = shared.borrow_mut();
        toggle_trash_selection(&window, &mut st, &trash_select_models, id.as_str());
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let trash_all_models = models.clone();
    window.on_trash_select_all(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            return;
        }
        let mut st = shared.borrow_mut();
        select_all_trash(&window, &mut st, &trash_all_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let clear_models = models.clone();
    window.on_trash_clear_selection(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_selection.clear();
        window.set_trash_selection_mode(false);
        refresh_trash_view(&window, &st, &clear_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let reset_models = models.clone();
    window.on_trash_reset_filters(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_filter.status = TrashStatus::All;
        st.trash_filter.sort = TrashSort::Newest;
        st.trash_filter.expiring_only = false;
        st.trash_selection.clear();
        window.set_trash_filter_open(false);
        refresh_trash_view(&window, &st, &reset_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let trash_restore_models = models.clone();
    window.on_trash_restore_selected(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            return;
        }
        open_trash_restore_dialog(&window, &mut shared.borrow_mut(), &trash_restore_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let group_models = models.clone();
    window.on_trash_open_group(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Ok(directory_id) = id.parse::<i64>() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_open = Some(directory_id);
        st.trash_visible = TRASH_PAGE;
        st.trash_selection.clear();
        window.set_trash_warning_open(false);
        window.set_trash_selection_mode(false);
        window.set_trash_menu_open(false);
        window.set_trash_detail_id("".into());
        refresh_trash_view(&window, &st, &group_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let back_models = models.clone();
    window.on_trash_back(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        trash_back(&window, &shared, &back_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let more_models = models.clone();
    window.on_trash_load_more(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_visible = st.trash_visible.saturating_add(TRASH_PAGE);
        refresh_trash_view(&window, &st, &more_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let more_groups_models = models.clone();
    window.on_trash_load_more_groups(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_group_visible = st.trash_group_visible.saturating_add(TRASH_GROUP_PAGE);
        refresh_trash_view(&window, &st, &more_groups_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let range_models = models.clone();
    window.on_trash_preset_changed(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        match index {
            3 => {
                st.trash_filter.range = TrashRange::All;
                st.trash_filter.sort = TrashSort::Expiring;
            }
            0..=2 => {
                st.trash_filter.range = TrashRange::from_index(index);
                if st.trash_filter.sort == TrashSort::Expiring {
                    st.trash_filter.sort = TrashSort::Newest;
                }
            }
            _ => return,
        }
        st.trash_filter.expiring_only = false;
        st.trash_selection.clear();
        st.trash_visible = TRASH_PAGE;
        refresh_trash_view(&window, &st, &range_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let status_models = models.clone();
    window.on_trash_status_changed(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_filter.status = TrashStatus::from_index(index);
        st.trash_filter.expiring_only = false;
        st.trash_selection.clear();
        st.trash_visible = TRASH_PAGE;
        refresh_trash_view(&window, &st, &status_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let sort_models = models.clone();
    window.on_trash_sort_changed(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_filter.sort = TrashSort::from_index(index);
        if st.trash_filter.sort == TrashSort::Expiring {
            st.trash_filter.range = TrashRange::All;
        }
        st.trash_filter.expiring_only = false;
        st.trash_selection.clear();
        refresh_trash_view(&window, &st, &sort_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let search_models = models.clone();
    window.on_trash_search_edited(move |text| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_filter.search = text.to_string();
        st.trash_filter.expiring_only = false;
        st.trash_selection.clear();
        st.trash_visible = TRASH_PAGE;
        refresh_trash_view(&window, &st, &search_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let confirm_models = models.clone();
    window.on_trash_confirm_restore(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        confirm_restore_trash(&window, &handle, &mut st, &confirm_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let cancel_models = models.clone();
    window.on_trash_cancel_restore(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        clear_trash_confirm(&window, &mut shared.borrow_mut(), &cancel_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let section_models = models.clone();
    window.on_trash_toggle_section(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.trash_collapsed.remove(&index) {
            // 展开：保留原有选择，行重新出现后选中状态自然恢复。
        } else {
            st.trash_collapsed.insert(index);
            let now = now_ms();
            let hidden: HashSet<i64> = st
                .trash
                .iter()
                .filter(|entry| trash_section(entry, now) == index)
                .map(|entry| entry.trash_id)
                .collect();
            st.trash_selection.retain(|id| !hidden.contains(id));
        }
        refresh_trash_view(&window, &st, &section_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let expiring_models = models.clone();
    window.on_trash_expiring_filter(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.trash_filter.expiring_only = !st.trash_filter.expiring_only;
        if st.trash_filter.expiring_only {
            // 临期筛选是「直接看全部到期项」，不受当前时间 / 状态过滤影响。
            st.trash_filter.range = TrashRange::All;
            st.trash_filter.status = TrashStatus::All;
        }
        st.trash_selection.clear();
        st.trash_visible = TRASH_PAGE;
        window.set_trash_warning_dismissed(false);
        refresh_trash_view(&window, &st, &expiring_models);
        queue_visible_trash_classification(&mut st);
        pump_trash_classification(&handle, &mut st);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_trash_show_detail(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Ok(trash_id) = id.parse::<i64>() else {
            return;
        };
        let st = shared.borrow();
        let now = now_ms();
        let Some(entry) = st.trash.iter().find(|entry| entry.trash_id == trash_id) else {
            return;
        };
        let row = trash_entry_row(
            entry,
            &HashSet::new(),
            now,
            Path::new(""),
            trash_section(entry, now),
            false,
        );
        window.set_trash_detail_title(row.title);
        window.set_trash_detail_name(trash_entry_name(entry).into());
        window.set_trash_detail_path(trash_entry_full_path(entry).into());
        window.set_trash_detail_size(trash_entry_meta(entry).into());
        window.set_trash_detail_deleted(exact_time(entry.deleted_at).into());
        window.set_trash_detail_source(trash_source_label(&st, entry).into());
        window.set_trash_detail_reason(trash_state_reason(entry.state).into());
        window.set_trash_detail_meta(row.detail);
        window.set_trash_detail_badge(row.badge);
        window.set_trash_detail_badge_tone(row.badge_tone);
        window.set_trash_detail_missing(entry.state == TrashStateView::Missing);
        window.set_trash_detail_expired(
            entry.state == TrashStateView::Expired || entry.expires_at <= now,
        );
        window.set_trash_detail_countdown(row.countdown);
        window.set_trash_detail_countdown_tone(row.countdown_tone);
        window.set_trash_detail_selectable(row.selectable);
        window.set_trash_detail_is_dir(row.is_dir);
        window.set_trash_detail_location_open(false);
        window.set_trash_detail_menu_open(false);
        window.set_trash_detail_id(id);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let restore_row_models = models.clone();
    window.on_trash_restore_row(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            return;
        }
        let Ok(trash_id) = id.parse::<i64>() else {
            return;
        };
        let mut st = shared.borrow_mut();
        let now = now_ms();
        let allowed = trash_visible_entries(&st, now).iter().any(|entry| {
            entry.trash_id == trash_id
                && entry.state.is_restorable()
                && trash_section_open(&window, &st, entry, now)
        });
        if !allowed {
            show_toast(
                &window,
                &mut st,
                t!("Not restorable; move the item with the same name away first"),
                true,
            );
            return;
        }
        st.trash_selection.clear();
        st.trash_selection.insert(trash_id);
        open_trash_restore_dialog(&window, &mut st, &restore_row_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_trash_delete_row(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            return;
        }
        let Ok(trash_id) = id.parse::<i64>() else {
            return;
        };
        let mut st = shared.borrow_mut();
        let now = now_ms();
        let Some((missing, expired, name, path, countdown)) = st
            .trash
            .iter()
            .find(|entry| entry.trash_id == trash_id)
            .map(|entry| {
                (
                    entry.state == TrashStateView::Missing,
                    entry.state == TrashStateView::Expired || entry.expires_at <= now,
                    trash_entry_name(entry),
                    trash_entry_full_path(entry),
                    trash_countdown(entry.expires_at, now).text,
                )
            })
        else {
            return;
        };
        if missing {
            show_toast(&window, &mut st, t!("Copy is missing; cannot delete"), true);
            return;
        }
        st.trash_delete_ids = vec![trash_id];
        window.set_trash_delete_name(name.into());
        window.set_trash_delete_path(path.into());
        window.set_trash_delete_countdown(countdown.into());
        window.set_trash_delete_expired(expired);
        window.set_trash_delete_count(1);
        window.set_trash_delete_open(true);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_trash_cancel_delete(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        clear_trash_delete(&window, &mut shared.borrow_mut());
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_trash_empty_all(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            return;
        }
        open_trash_empty(&window, &mut shared.borrow_mut(), TrashEmptyScope::All);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_trash_empty_directory(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_mapping_actions_enabled() {
            return;
        }
        let mut st = shared.borrow_mut();
        let Some(directory_id) = st.trash_open else {
            return;
        };
        open_trash_empty(&window, &mut st, TrashEmptyScope::Directory(directory_id));
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let delete_models = models.clone();
    window.on_trash_confirm_delete(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        localsync_platform::haptic_tap();
        confirm_trash_delete(&window, &handle, &mut shared.borrow_mut(), &delete_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let conflict_models = models.clone();
    window.on_open_conflicts(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing {
            return;
        }
        st.conflict_draft = st
            .conflicts
            .iter()
            .map(|conflict| conflict.choice)
            .collect();
        conflict_models
            .conflicts
            .set_vec(conflict_rows(&st.conflicts, &st.conflict_draft));
        window.set_conflict_draft_chosen(chosen_count(&st.conflict_draft));
        window.set_conflict_dialog_open(true);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let choose_models = models.clone();
    window.on_choose_conflict(move |index, choice| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(choice) = choice_from_index(choice) else {
            return;
        };
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let mut st = shared.borrow_mut();
        {
            let Some(slot) = st.conflict_draft.get_mut(index) else {
                return;
            };
            *slot = Some(choice);
            if let Some(conflict) = st.conflicts.get_mut(index) {
                conflict.choice = Some(choice);
            }
        }
        choose_models
            .conflicts
            .set_vec(conflict_rows(&st.conflicts, &st.conflict_draft));
        window.set_conflict_draft_chosen(chosen_count(&st.conflict_draft));
        refresh_preview_state(&window, &st, &choose_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let all_models = models.clone();
    window.on_choose_all_conflicts(move |choice| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(choice) = choice_from_index(choice) else {
            return;
        };
        let mut st = shared.borrow_mut();
        st.conflict_draft.fill(Some(choice));
        for conflict in &mut st.conflicts {
            conflict.choice = Some(choice);
        }
        all_models
            .conflicts
            .set_vec(conflict_rows(&st.conflicts, &st.conflict_draft));
        window.set_conflict_draft_chosen(chosen_count(&st.conflict_draft));
        refresh_preview_state(&window, &st, &all_models);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let saved_models = models.clone();
    window.on_conflict_dialog_save(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        let _ = save_conflict_choices(&window, &mut st, &saved_models);
    });

    let weak = window.as_weak();
    window.on_conflict_dialog_cancel(move || {
        if let Some(window) = weak.upgrade() {
            window.set_conflict_dialog_open(false);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let delete_models = models.clone();
    window.on_delete_dialog_confirm(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_delete_dialog_open(false);
        let mut st = shared.borrow_mut();
        execute_with_choices(&window, &mut st, &handle, &delete_models);
    });

    let weak = window.as_weak();
    window.on_delete_dialog_cancel(move || {
        if let Some(window) = weak.upgrade() {
            window.set_delete_dialog_open(false);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let leave_models = models.clone();
    window.on_leave_preview(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut st = shared.borrow_mut();
        if st.syncing {
            return;
        }
        close_preview(&window, &mut st, &handle, &leave_models);
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_mapping_dialog_confirm(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if window.get_dialog() == "pick-root" {
            if window.get_mapping_root().trim().is_empty() {
                window.set_dialog_error(t!("Choose a local folder").into());
            } else {
                window.set_dialog("".into());
                window.set_dialog_error("".into());
            }
            return;
        }
        if window.get_dialog() == "accept-transfer" {
            let directory = window.get_transfer_dir().trim().to_owned();
            if directory.is_empty() {
                window.set_dialog_error(t!("Choose a folder to save the files").into());
                return;
            }
            if handle.borrow().send(HostCommand::AcceptTransfer {
                directory: Some(PathBuf::from(directory)),
            }) {
                window.set_dialog_error("".into());
                window.set_dialog_busy(true);
            } else {
                window.set_dialog_error(t!("Host stopped").into());
            }
            return;
        }
        let command = {
            let st = shared.borrow();
            dialog_command(&window, &st)
        };
        let command = match command {
            Ok(command) => command,
            Err(message) => {
                window.set_dialog_error(message.into());
                return;
            }
        };
        if handle.borrow().send(command) {
            let clearing = window.get_dialog() == "clear-data";
            if !clearing {
                shared.borrow_mut().dialog_pending = true;
            }
            window.set_dialog_error("".into());
            window.set_dialog_busy(true);
            let status = if clearing {
                t!("Clearing app data…")
            } else if window.get_dialog() == "rename-device" {
                t!("Saving device name…")
            } else {
                t!("Saving folder settings…")
            };
            window.set_status_kind(0);
            window.set_status(status.into());
        } else {
            window.set_dialog_error(t!("Host stopped").into());
        }
    });

    let weak = window.as_weak();
    window.on_edit_device_name(move || {
        if let Some(window) = weak.upgrade() {
            open_device_name_dialog(&window);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_mapping_dialog_cancel(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let accepting_transfer = window.get_dialog() == "accept-transfer";
        if window.get_dialog_busy() && !accepting_transfer {
            return;
        }
        if accepting_transfer {
            shared.borrow_mut().incoming_offer = false;
            let _ = handle.borrow().send(HostCommand::RejectTransfer);
            window.set_dialog("".into());
            window.set_dialog_error("".into());
            window.set_dialog_busy(false);
            return;
        }
        shared.borrow_mut().dialog_pending = false;
        shared.borrow_mut().selected_directory = None;
        window.set_dialog("".into());
        window.set_dialog_error("".into());
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let filter_models = models.clone();
    window.on_preview_filter_changed(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !(0..=5).contains(&index) {
            return;
        }
        let mut st = shared.borrow_mut();
        st.preview_filter = index;
        refresh_preview_state(&window, &st, &filter_models);
    });

    let weak = window.as_weak();
    window.on_toggle_tech(move || {
        if let Some(window) = weak.upgrade() {
            window.set_tech_open(!window.get_tech_open());
        }
    });

    let weak = window.as_weak();
    let _shared = Rc::clone(state);
    let _picker_models = models.clone();
    window.on_browse_directory(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let target = if window.get_dialog() == "accept-transfer" {
            PickerTarget::IncomingDir
        } else {
            PickerTarget::MappingRoot
        };
        #[cfg(all(not(test), not(target_os = "android")))]
        {
            let start = if target == PickerTarget::IncomingDir {
                transfer_dir_start(&window)
            } else {
                default_picker_start(&window)
            };
            if let Some(path) = rfd::FileDialog::new()
                .set_title(t!("Choose folder"))
                .set_directory(start)
                .pick_folder()
            {
                if target == PickerTarget::IncomingDir {
                    window.set_transfer_dir(path.display().to_string().into());
                } else {
                    window.set_mapping_root(path.display().to_string().into());
                }
            }
        }
        #[cfg(any(test, target_os = "android"))]
        {
            let start = if target == PickerTarget::IncomingDir {
                transfer_dir_start(&window)
            } else {
                default_picker_start(&window)
            };
            open_picker_for(
                &window,
                &mut _shared.borrow_mut(),
                &_picker_models,
                target,
                start,
            );
        }
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let picker_models = models.clone();
    window.on_picker_browse(move |path| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let target = PathBuf::from(path.as_str());
        let mut st = shared.borrow_mut();
        if window.get_picker_mode() == 1 {
            st.picker_files.clear();
        }
        load_picker_directory(&window, &mut st, &picker_models, &target);
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let picker_models = models.clone();
    window.on_picker_file_toggle(move |path| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let path = PathBuf::from(path.as_str());
        let mut st = shared.borrow_mut();
        if !st.picker_files.remove(&path) {
            st.picker_files.insert(path);
        }
        if let Some(dir) = st.picker_path.clone() {
            load_picker_directory(&window, &mut st, &picker_models, &dir);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let picker_models = models.clone();
    window.on_picker_select(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let command = {
            let mut st = shared.borrow_mut();
            select_picker_command(&window, &mut st, &picker_models)
        };
        match command {
            Some(HostCommand::SendFiles { paths }) => {
                start_outgoing_transfer(&window, &mut shared.borrow_mut(), &handle, paths);
            }
            Some(command) => {
                if !handle.borrow().send(command) {
                    window.set_status_kind(3);
                    window.set_status_error(true);
                    window.set_status(t!("Host stopped").into());
                }
            }
            None => {}
        }
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    let picker_models = models.clone();
    window.on_picker_cancel(move || {
        if let Some(window) = weak.upgrade() {
            close_picker_state(&window, &mut shared.borrow_mut(), &picker_models);
        }
    });

    // 临时直传：发送文件、取消、默认下载目录与接收确认框的目录输入。
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let _send_models = models.clone();
    window.on_send_files(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let _ = &handle;
        {
            let st = shared.borrow();
            if st.transfer_active
                || window.get_dialog() != ""
                || !window.get_peer_connected()
                || !window.get_peer_file_transfer()
            {
                return;
            }
        }
        #[cfg(all(not(test), not(target_os = "android")))]
        {
            let start = default_picker_start(&window);
            if let Some(paths) = rfd::FileDialog::new()
                .set_title(t!("Choose files"))
                .set_directory(start)
                .pick_files()
            {
                start_outgoing_transfer(&window, &mut shared.borrow_mut(), &handle, paths);
            }
        }
        #[cfg(any(test, target_os = "android"))]
        {
            open_file_picker(&window, &mut shared.borrow_mut(), &_send_models);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    window.on_cancel_transfer(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !shared.borrow().transfer_active || window.get_transfer_stopping() {
            return;
        }
        if handle.borrow().send(HostCommand::CancelTransfer) {
            window.set_transfer_stopping(true);
            window.set_status_kind(0);
            window.set_status(t!("Cancelling transfer…").into());
        } else {
            window.set_status_kind(3);
            window.set_status_error(true);
            window.set_status(t!("Host stopped").into());
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    let shared = Rc::clone(state);
    let _dl_models = models.clone();
    window.on_choose_download_dir(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let _ = &handle;
        let start = shared
            .borrow()
            .download_dir
            .clone()
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| default_picker_start(&window));
        #[cfg(all(not(test), not(target_os = "android")))]
        {
            if let Some(path) = rfd::FileDialog::new()
                .set_title(t!("Choose folder"))
                .set_directory(start)
                .pick_folder()
            {
                if handle
                    .borrow()
                    .send(HostCommand::SetDownloadDir { path: Some(path) })
                {
                    window.set_status_kind(0);
                    window.set_status(t!("Saving settings…").into());
                } else {
                    window.set_status_kind(3);
                    window.set_status_error(true);
                    window.set_status(t!("Host stopped").into());
                }
            }
        }
        #[cfg(any(test, target_os = "android"))]
        {
            open_picker_for(
                &window,
                &mut shared.borrow_mut(),
                &_dl_models,
                PickerTarget::DownloadDir,
                start,
            );
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_clear_download_dir(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !handle
            .borrow()
            .send(HostCommand::SetDownloadDir { path: None })
        {
            window.set_status_kind(3);
            window.set_status_error(true);
            window.set_status(t!("Host stopped").into());
        }
    });

    let weak = window.as_weak();
    let _shared = Rc::clone(state);
    let _dir_models = models.clone();
    window.on_browse_transfer_dir(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let start = transfer_dir_start(&window);
        #[cfg(all(not(test), not(target_os = "android")))]
        {
            if let Some(path) = rfd::FileDialog::new()
                .set_title(t!("Choose folder"))
                .set_directory(start)
                .pick_folder()
            {
                window.set_transfer_dir(path.display().to_string().into());
                window.set_dialog_error("".into());
            }
        }
        #[cfg(any(test, target_os = "android"))]
        {
            open_picker_for(
                &window,
                &mut _shared.borrow_mut(),
                &_dir_models,
                PickerTarget::IncomingDir,
                start,
            );
        }
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_request_quit(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        request_quit(&window, &shared);
    });

    let weak = window.as_weak();
    window.on_confirm_quit(move || {
        if let Some(window) = weak.upgrade() {
            window.set_quit_confirm_open(false);
            quit_now(&window);
        }
    });

    let weak = window.as_weak();
    window.on_cancel_quit(move || {
        if let Some(window) = weak.upgrade() {
            window.set_quit_confirm_open(false);
        }
    });
}

fn quit_now(window: &MainWindow) {
    let _ = window.hide();
    let _ = slint::quit_event_loop();
}

/// 界面内退出与返回栈末级共用同一判定：同步 / 预演中先弹确认，其余直接退出。
fn request_quit(window: &MainWindow, state: &Rc<RefCell<UiState>>) {
    if state.borrow().syncing || state.borrow().previewing || state.borrow().transfer_active {
        window.set_quit_confirm_open(true);
    } else {
        quit_now(window);
    }
}

/// 返回栈的一层：`back_layer` 只判定，`back_step` 负责执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackLayer {
    /// 共享范围新增排除的二次确认。
    ShareScopeConfirm,
    /// 共享范围 / 不同步规则编辑面。
    RuleEditor,
    /// 移动端回收站 ⋯ 菜单。
    TrashMenu,
    /// 回收站多选模式。
    TrashSelection,
    /// 目录预演视图。
    Preview,
    /// 单栏布局下的目录详情。
    Mapping,
    /// 设备详情。
    Device,
    /// 回收站目录内。
    TrashDirectory,
    /// 非设备页签。
    Tab,
    /// 设备页根：退出（忙时先确认）。
    Quit,
}

/// 当前按下返回键应当退掉的最内层。
///
/// 层级按可见界面由内到外推算，不记录历史栈：断线、导航切页与事件清理都能
/// 直接反映到下一次判定里。同步 / 预演进行中跳过导航层，与窗口关闭按钮的口径
/// 一致（末级会先弹退出确认）。
fn back_layer(window: &MainWindow, state: &UiState) -> BackLayer {
    // 浮层最先弹：编辑面与确认框覆盖整页，返回只关闭当前浮层。
    if window.get_share_scope_confirm_open() {
        return BackLayer::ShareScopeConfirm;
    }
    if window.get_rule_editor_open() {
        return BackLayer::RuleEditor;
    }
    // 层只看当前页签内部：其它页签保留下来的选中项不参与（否则会退到看不见的视图）。
    if window.get_tab() == 3 {
        if window.get_trash_menu_open() {
            return BackLayer::TrashMenu;
        }
        if window.get_trash_selection_mode() {
            return BackLayer::TrashSelection;
        }
        if state.trash_open.is_some() {
            return BackLayer::TrashDirectory;
        }
        return BackLayer::Tab;
    }
    if window.get_tab() != 0 {
        return BackLayer::Tab;
    }
    let busy = state.syncing || state.previewing || state.transfer_active;
    if !busy && window.get_preview_open() {
        return BackLayer::Preview;
    }
    let single_pane = window.get_mobile() || window.get_narrow();
    if !busy && single_pane && state.selected.is_some() {
        return BackLayer::Mapping;
    }
    if !busy && state.selected_device.is_some() {
        return BackLayer::Device;
    }
    BackLayer::Quit
}

/// 返回键唯一实现：从最内层往外弹一层，末级才是退出。返回实际退掉的层。
///
/// 每一层都调用界面自己的动作回调，和点「‹ 设备」「‹ 目录」、退出按钮共用
/// 同一份实现与守卫，返回键不额外维护一套状态迁移。
fn back_step(window: &MainWindow, state: &Rc<RefCell<UiState>>) -> BackLayer {
    // 先算层级再执行：动作回调会借用同一个 `UiState`，不能握着 `Ref` 调用。
    let layer = {
        let st = state.borrow();
        back_layer(window, &st)
    };
    match layer {
        BackLayer::ShareScopeConfirm => window.invoke_share_scope_cancel(),
        BackLayer::RuleEditor => window.invoke_close_rule_editor(),
        BackLayer::TrashMenu => window.set_trash_menu_open(false),
        BackLayer::TrashSelection => window.invoke_trash_clear_selection(),
        BackLayer::Preview => window.invoke_leave_preview(),
        BackLayer::Mapping => window.invoke_clear_mapping_selection(),
        BackLayer::Device => window.invoke_clear_device_selection(),
        BackLayer::TrashDirectory => window.invoke_trash_back(),
        BackLayer::Tab => window.invoke_switch_tab(0),
        BackLayer::Quit => window.invoke_request_quit(),
    }
    layer
}

/// 返回栈接线：Slint 只转发 `Key.Back`，判定与执行都在 Rust。
///
/// 返回栈面向 Android 的系统返回键；桌面键盘上的 Back 键不绑定退出，
/// 退出仍走标题栏关闭与界面内「退出」（两者已有同一份判定）。
fn wire_back(window: &MainWindow, state: &Rc<RefCell<UiState>>) {
    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_back(move || {
        if !cfg!(any(target_os = "android", test)) {
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        let _ = back_step(&window, &shared);
    });
}

/// 原生标题栏关闭与界面内退出走同一判定：同步 / 预演中先弹确认，
/// 其余状态直接退出。`KeepWindowShown` 会拦下窗口管理器的关闭请求。
fn wire_close_request(window: &MainWindow, state: &Rc<RefCell<UiState>>) {
    let weak = window.as_weak();
    let state = Rc::clone(state);
    window.window().on_close_requested(move || {
        let Some(window) = weak.upgrade() else {
            return slint::CloseRequestResponse::HideWindow;
        };
        let busy = {
            let state = state.borrow();
            state.syncing || state.previewing || state.transfer_active
        };
        if busy {
            window.set_quit_confirm_open(true);
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            quit_now(&window);
            slint::CloseRequestResponse::HideWindow
        }
    });
}

fn default_picker_start(window: &MainWindow) -> PathBuf {
    let typed = window.get_mapping_root().trim().to_owned();
    if !typed.is_empty() {
        let path = PathBuf::from(&typed);
        if path.is_dir() {
            return path;
        }
    }
    #[cfg(target_os = "android")]
    {
        let external = PathBuf::from("/sdcard");
        if external.is_dir() {
            return external;
        }
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 接收确认框里当前输入的目录；无效时回退到默认下载目录 / 用户主目录。
fn transfer_dir_start(window: &MainWindow) -> PathBuf {
    let typed = window.get_transfer_dir().trim().to_owned();
    if !typed.is_empty() {
        let path = PathBuf::from(&typed);
        if path.is_dir() {
            return path;
        }
    }
    default_picker_start(window)
}

fn display_path(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

/// 名称过滤修改前检查忙碌并作废旧预演；过滤对所有映射生效，任一旧结果都需释放。
fn prepare_name_filter_edit(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &Rc<RefCell<UiState>>,
    models: &Models,
) -> bool {
    let busy = {
        let st = state.borrow();
        st.syncing || st.previewing || st.transfer_active
    };
    if busy {
        return false;
    }
    let has_preview = state.borrow().preview.is_some();
    if has_preview {
        let _ = host.borrow().send(HostCommand::SyncCancel);
        let mut st = state.borrow_mut();
        clear_preview(window, &mut st, models);
    }
    true
}

#[cfg_attr(all(not(test), not(target_os = "android")), allow(dead_code))]
fn open_directory_picker(window: &MainWindow, state: &mut UiState, models: &Models) {
    open_picker_for(
        window,
        state,
        models,
        PickerTarget::MappingRoot,
        default_picker_start(window),
    );
}

fn open_picker_for(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
    target: PickerTarget,
    start: PathBuf,
) {
    state.picker_target = target;
    state.picker_files.clear();
    window.set_picker_mode(0);
    window.set_picker_selected_count(0);
    window.set_picker_title(t!("Choose folder").into());
    load_picker_directory(window, state, models, &start);
}

#[cfg_attr(all(not(test), not(target_os = "android")), allow(dead_code))]
fn open_file_picker(window: &MainWindow, state: &mut UiState, models: &Models) {
    let start = default_picker_start(window);
    state.picker_target = PickerTarget::MappingRoot;
    state.picker_files.clear();
    window.set_picker_mode(1);
    window.set_picker_selected_count(0);
    window.set_picker_title(t!("Choose files").into());
    load_picker_directory(window, state, models, &start);
}

fn load_picker_directory(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
    path: &std::path::Path,
) {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !canonical.is_dir() {
        window.set_picker_error(t!("Folder does not exist or is not accessible.").into());
        return;
    }
    let include_files = window.get_picker_mode() == 1;
    let mut entries = Vec::new();
    if let Some(parent) = canonical.parent() {
        entries.push(DirRow {
            name: t!("Parent folder").into(),
            path: parent.display().to_string().into(),
            parent: true,
            is_file: false,
            selected: false,
        });
    }
    match std::fs::read_dir(&canonical) {
        Ok(read_dir) => {
            let mut children: Vec<(String, PathBuf, bool)> = read_dir
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let file_type = entry.file_type().ok()?;
                    let is_dir = file_type.is_dir();
                    if !is_dir && !(include_files && file_type.is_file()) {
                        return None;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == ".localsync" {
                        return None;
                    }
                    Some((name, entry.path(), !is_dir))
                })
                .collect();
            children.sort_by(|left, right| {
                left.2
                    .cmp(&right.2)
                    .then_with(|| left.0.to_lowercase().cmp(&right.0.to_lowercase()))
                    .then_with(|| left.0.cmp(&right.0))
            });
            entries.extend(children.into_iter().map(|(name, path, is_file)| {
                let selected = is_file && state.picker_files.contains(&path);
                DirRow {
                    name: name.into(),
                    path: path.display().to_string().into(),
                    parent: false,
                    is_file,
                    selected,
                }
            }));
        }
        Err(error) => {
            window.set_picker_error(t!("Cannot read folder: {error}", error).into());
            return;
        }
    }
    models.picker_entries.set_vec(entries);
    window.set_picker_path(display_path(&canonical).into());
    window.set_picker_error("".into());
    window.set_picker_open(true);
    window.set_picker_selected_count(i32::try_from(state.picker_files.len()).unwrap_or(i32::MAX));
    state.picker_path = Some(canonical);
}

/// 关闭选择器并清空缓存，返回需要下发给宿主的命令（文件多选时是 `SendFiles`）。
fn select_picker_command(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
) -> Option<HostCommand> {
    if window.get_picker_mode() == 1 {
        if state.picker_files.is_empty() {
            return None;
        }
        let mut paths: Vec<PathBuf> = state.picker_files.iter().cloned().collect();
        paths.sort();
        close_picker_state(window, state, models);
        return Some(HostCommand::SendFiles { paths });
    }
    let path = state.picker_path.clone()?;
    let target = state.picker_target;
    close_picker_state(window, state, models);
    match target {
        PickerTarget::MappingRoot => {
            window.set_mapping_root(display_path(&path).into());
            // 选择有效目录后旧的路径校验提示不再成立，随选择一起清掉。
            window.set_dialog_error("".into());
            None
        }
        PickerTarget::DownloadDir => Some(HostCommand::SetDownloadDir { path: Some(path) }),
        PickerTarget::IncomingDir => {
            window.set_transfer_dir(display_path(&path).into());
            None
        }
    }
}

fn close_picker_state(window: &MainWindow, state: &mut UiState, models: &Models) {
    window.set_picker_open(false);
    window.set_picker_error("".into());
    window.set_picker_mode(0);
    window.set_picker_selected_count(0);
    models.picker_entries.set_vec(Vec::new());
    state.picker_path = None;
    state.picker_files.clear();
}

#[cfg_attr(all(not(test), not(target_os = "android")), allow(dead_code))]
fn select_picker_directory(window: &MainWindow, state: &mut UiState, models: &Models) {
    let _ = select_picker_command(window, state, models);
}

/// 已选择发送文件并把界面切到传输中状态。
fn start_outgoing_transfer(
    window: &MainWindow,
    state: &mut UiState,
    host: &Rc<RefCell<HostHandle>>,
    paths: Vec<PathBuf>,
) {
    if paths.is_empty() {
        return;
    }
    if !host.borrow().send(HostCommand::SendFiles { paths }) {
        window.set_status_kind(3);
        window.set_status_error(true);
        window.set_status(t!("Host stopped; cannot send files").into());
        return;
    }
    state.transfer_active = true;
    window.set_transfer_active(true);
    window.set_transfer_stopping(false);
    window.set_transfer_title(t!("Sending files").into());
    window.set_transfer_detail(t!("Waiting for the recipient to accept…").into());
    window.set_transfer_progress(0.0);
    window.set_status_kind(0);
    window.set_status_error(false);
    window.set_status(t!("Waiting for the recipient to accept…").into());
}

fn dialog_command(window: &MainWindow, state: &UiState) -> Result<HostCommand, String> {
    let root_text = window.get_mapping_root().trim().to_owned();
    let selected = state.selected;
    match window.get_dialog().as_str() {
        "create" => {
            if root_text.is_empty() {
                return Err(t!("Enter a local folder path"));
            }
            Ok(HostCommand::AddDirectory {
                root: PathBuf::from(root_text),
                name: window.get_mapping_name().trim().to_owned(),
                shared: window.get_add_shared(),
            })
        }
        "change-root" => {
            if root_text.is_empty() {
                return Err(t!("Choose a local folder"));
            }
            let mapping_id = selected.ok_or(t!("Choose a mapping"))?;
            Ok(HostCommand::ChangeMappingRoot {
                mapping_id,
                root: PathBuf::from(root_text),
            })
        }
        "change-share" => {
            if root_text.is_empty() {
                return Err(t!("Enter a local folder path"));
            }
            let directory_id = state.selected_directory.ok_or(t!("Choose a folder"))?;
            Ok(HostCommand::UpdateDirectory {
                directory_id,
                root: PathBuf::from(root_text),
                name: window.get_mapping_name().trim().to_owned(),
            })
        }
        "remove-directory" => {
            let directory_id = state.selected_directory.ok_or(t!("Choose a folder"))?;
            Ok(HostCommand::RemoveDirectory { directory_id })
        }
        "delete" => Ok(HostCommand::DeleteMapping {
            mapping_id: selected.ok_or(t!("Choose a mapping"))?,
        }),
        "revoke" => Ok(HostCommand::RevokeGrant {
            mapping_id: selected.ok_or(t!("Choose a mapping"))?,
        }),
        "rename-device" => {
            let name = window.get_device_name_input().trim().to_owned();
            if name.is_empty() {
                return Err(t!("Enter a device name"));
            }
            match PeerName::new(name) {
                Ok(name) => Ok(HostCommand::SetDeviceName { name }),
                Err(_) => Err(t!(
                    "Device name must be at most 64 bytes and contain no control characters"
                )),
            }
        }
        "clear-data" => Ok(HostCommand::ClearAppData),
        _ => Err(t!("Unknown action")),
    }
}

/// 状态行回落到当前真实状态：有会话时显示连接，否则回到发现状态。
fn default_status(state: &UiState) -> String {
    match (&state.connected_name, &state.connected_addr) {
        (Some(name), Some(addr)) => connection_status(name, addr, state.outbound),
        _ if state.peers.is_empty() => t!("Searching for devices on the same network…"),
        _ => t!("Devices discovered: {}", state.peers.len()),
    }
}

fn connection_status(name: &str, addr: &str, outbound: bool) -> String {
    if outbound {
        t!("Connected: {name} ({addr})", name, addr)
    } else {
        t!("Remote device connected: {name} ({addr})", name, addr)
    }
}

/// 关闭页内通知（用户点 ×）：状态行回落到真实状态，不保留旧错误。
/// 通知本身不自动消失，只有用户关闭、下一次操作或会话事件才会替换它。
fn dismiss_notice(window: &MainWindow, state: &UiState) {
    window.set_status_kind(0);
    window.set_status_error(false);
    window.set_status(default_status(state).into());
}

/// 回到刚启动 / 清理应用数据后的初始界面：清空设备、映射、目录、回收站与预演，
/// 关闭所有对话框并回到设备页；发现到的附近设备列表保留，由宿主继续刷新。
fn reset_initial_views(window: &MainWindow, state: &mut UiState, models: &Models) {
    window.set_status_error(false);
    window.set_connected(false);
    window.set_connecting(false);
    window.set_pairing(false);
    window.set_pair_busy(false);
    window.set_pair_cancelling(false);
    window.set_pair_code("".into());
    window.set_pair_hint("".into());
    window.set_discovery_open(false);
    window.set_pair_request_busy(false);
    clear_pair_requests(window, state);
    window.set_tab(0);
    window.set_outbound(false);
    state.connected_peer = None;
    state.connected_name = None;
    state.connected_addr = None;
    state.outbound = false;
    state.trusted.clear();
    state.selected = None;
    state.selected_device = None;
    state.selected_directory = None;
    state.mappings.clear();
    state.directories.clear();
    state.previewing = false;
    state.syncing = false;
    state.dialog_pending = false;
    state.pair_connect_after = None;
    state.auto_connect_peer = None;
    state.pending_auto_connect = None;
    state.trash_refresh_toast = false;
    clear_preview(window, state, models);
    clear_remote(window, state, models);
    clear_selected(window);
    reset_trash_state(window, state, models);
    models.mappings.set_vec(Vec::new());
    models.directories.set_vec(Vec::new());
    models.directory_options.set_vec(Vec::new());
    models.name_filters.set_vec(Vec::new());
    models.name_filter_chips.set_vec(Vec::new());
    window.set_name_filter_input("".into());
    window.set_name_filter_editing(false);
    window.set_name_filter_input_width(NAME_FILTER_INPUT_MIN_WIDTH);
    window.set_name_filters_expanded(false);
    window.set_name_filters_overflow(0);
    window.set_name_filters_flow_height(0.0);
    state.name_filters.clear();
    state.name_filters_expanded = false;
    window.set_mapping_count(0);
    window.set_syncing(false);
    window.set_stopping(false);
    window.set_previewing(false);
    window.set_dialog("".into());
    window.set_dialog_busy(false);
    window.set_dialog_error("".into());
    window.set_conflict_dialog_open(false);
    window.set_delete_dialog_open(false);
    window.set_connected_addr("".into());
    window.set_session_direction("".into());
    window.set_status_kind(0);
    window.set_toast("".into());
    window.set_preview_filter(0);
    window.set_remote_filter(0);
    window.set_tech_open(false);
    window.set_picker_open(false);
    window.set_quit_confirm_open(false);
    window.set_rule_editor_open(false);
    window.set_share_scope_confirm_open(false);
    window.set_share_scope_confirm_count(0);
    window.set_share_scope_confirm_name("".into());
    state.rule_editor = None;
    state.pending_share_scope = None;
    state.toast_until = None;
    state.pending_status = None;
    state.summary_view = None;
    state.preview_filter = 0;
    state.remote_filter = RemoteFilter::All;
    state.picker_path = None;
    state.picker_target = PickerTarget::MappingRoot;
    state.picker_files.clear();
    state.file_transfer_capable = false;
    state.transfer_active = false;
    state.incoming_offer = false;
    window.set_transfer_active(false);
    window.set_transfer_stopping(false);
    window.set_transfer_title("".into());
    window.set_transfer_detail("".into());
    window.set_transfer_progress(0.0);
    window.set_transfer_offer_files("".into());
    window.set_transfer_offer_error("".into());
    window.set_transfer_dir("".into());
    window.set_peer_file_transfer(false);
    window.set_picker_mode(0);
    window.set_picker_selected_count(0);
    // 默认下载目录是持久设置，清理应用数据事件随后由 DownloadDir 事件更新；
    // 这里只清临时选择器状态，不主动清下载目录。
    state.progress_started_at = None;
    refresh_views(window, state, models);
    refresh_rule_editor_view(window, state, models);
}

fn sync_share_scope_editor_from_directories(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
) {
    let Some(directory_id) = state
        .rule_editor
        .as_ref()
        .filter(|editor| editor.mode == RuleEditorMode::ShareScope)
        .and_then(|editor| editor.directory_id)
    else {
        return;
    };
    let directory = state
        .directories
        .iter()
        .find(|directory| directory.directory_id == directory_id)
        .cloned();
    match directory {
        Some(directory) => {
            if let Some(editor) = state.rule_editor.as_mut() {
                editor.directory_name = directory_title(&directory);
                editor.directory_root = directory.root.display().to_string();
                editor.directory_published = directory.published;
            }
            refresh_rule_editor_view(window, state, models);
        }
        None => {
            state.rule_editor = None;
            state.pending_share_scope = None;
            window.set_share_scope_confirm_open(false);
            refresh_rule_editor_view(window, state, models);
        }
    }
}

fn sync_mapping_rule_editor_from_mappings(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
) {
    let Some(mapping_id) = state
        .rule_editor
        .as_ref()
        .filter(|editor| editor.mode == RuleEditorMode::MappingRules)
        .and_then(|editor| editor.mapping_id)
    else {
        return;
    };
    let rules = state
        .mappings
        .iter()
        .find(|mapping| mapping.mapping_id == mapping_id)
        .map(|mapping| mapping.ignored_paths.clone());
    match rules {
        Some(rules) => {
            if let Some(editor) = state.rule_editor.as_mut() {
                editor.rules = rules;
                editor.selection.clear();
            }
            refresh_rule_editor_view(window, state, models);
        }
        None => {
            state.rule_editor = None;
            state.pending_share_scope = None;
            window.set_share_scope_confirm_open(false);
            refresh_rule_editor_view(window, state, models);
        }
    }
}

fn apply_event(window: &MainWindow, state: &mut UiState, models: &Models, event: HostEvent) {
    match &event {
        HostEvent::Error { detail } => eprintln!("[localsync-ui] 错误：{detail}"),
        HostEvent::PairFailed { detail } => eprintln!("[localsync-ui] 配对失败：{detail}"),
        _ => {}
    }
    window.set_status_error(matches!(
        &event,
        HostEvent::PairFailed { .. } | HostEvent::Error { .. }
    ));

    match event {
        HostEvent::Ready {
            device_id,
            listen,
            key_protection,
            peer_name,
            ..
        } => {
            let full_id = device_id.to_hex();
            window.set_device_name(peer_name.to_string().into());
            window.set_device_name_input(peer_name.to_string().into());
            window.set_device_id_full(full_id.clone().into());
            window.set_device_id(short_hex(&full_id).into());
            window.set_listen(listen.to_string().into());
            window.set_protection(protection_label(key_protection).into());
            reset_initial_views(window, state, models);
            window.set_status(t!("Searching for devices on the same network…").into());
        }
        HostEvent::AppDataCleared {
            peer_name,
            trash_failed,
            trash_error,
        } => {
            window.set_device_name(peer_name.to_string().into());
            window.set_device_name_input(peer_name.to_string().into());
            reset_initial_views(window, state, models);
            if trash_failed > 0 {
                let detail = trash_error
                    .map(|error| i18n::localize_host_detail(&error))
                    .unwrap_or_else(|| t!("Failed to remove a trash copy"));
                clear_toast(window, state);
                window.set_status_kind(2);
                window.set_status(
                    t!("App data cleared, but {trash_failed} trash copies could not be deleted: {detail}", trash_failed, detail)
                        .into(),
                );
            } else {
                window.set_status_kind(1);
                window.set_status(t!("App data cleared; folder contents were not deleted").into());
            }
        }
        HostEvent::UiLocale { locale } => {
            let preference = LocalePreference::from_setting(locale.as_deref());
            if preference != state.locale_preference {
                apply_ui_locale(window, state, models, preference);
            } else {
                window.set_language_index(preference.index());
            }
        }
        HostEvent::DeviceName(name) => {
            window.set_device_name(name.to_string().into());
            window.set_device_name_input(name.to_string().into());
            if state.dialog_pending && window.get_dialog() == "rename-device" {
                state.dialog_pending = false;
                window.set_dialog("".into());
                window.set_dialog_busy(false);
                window.set_dialog_error("".into());
                let status = default_status(state);
                window.set_status(status.into());
                show_toast(window, state, t!("Device name saved"), false);
            }
        }
        HostEvent::DownloadDir { path } => {
            state.download_dir = path.clone();
            window.set_download_dir(
                path.map(|path| display_path(&path))
                    .unwrap_or_default()
                    .into(),
            );
        }
        HostEvent::TransferOffered {
            files,
            default_dir,
            default_error,
            ..
        } => {
            state.incoming_offer = true;
            window.set_transfer_active(false);
            window.set_transfer_stopping(false);
            window.set_transfer_offer_files(transfer_offer_text(&files).into());
            window.set_transfer_offer_error(
                default_error
                    .as_deref()
                    .map(i18n::localize_host_detail)
                    .unwrap_or_default()
                    .into(),
            );
            window.set_transfer_dir(
                default_dir
                    .map(|path| display_path(&path))
                    .unwrap_or_default()
                    .into(),
            );
            window.set_dialog("accept-transfer".into());
            window.set_dialog_title(t!("Incoming file transfer").into());
            window.set_dialog_hint(t!("Review the files and choose where to save them.").into());
            window.set_dialog_error("".into());
            window.set_dialog_busy(false);
            window.set_status_kind(0);
            window.set_status(t!("Incoming file transfer request").into());
        }
        HostEvent::TransferProgress {
            outgoing,
            name,
            file_index,
            files_total,
            received,
            file_total,
            bytes_done,
            bytes_total,
            ..
        } => {
            if window.get_dialog() == "accept-transfer" {
                window.set_dialog("".into());
                window.set_dialog_busy(false);
                window.set_dialog_error("".into());
            }
            state.incoming_offer = false;
            state.transfer_active = true;
            window.set_transfer_active(true);
            window.set_transfer_stopping(false);
            window.set_transfer_title(
                if outgoing {
                    t!("Sending files")
                } else {
                    t!("Receiving files")
                }
                .into(),
            );
            let ratio = if bytes_total > 0 {
                (bytes_done as f64 / bytes_total as f64).clamp(0.0, 1.0)
            } else if file_total > 0 {
                (received as f64 / file_total as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            #[allow(clippy::cast_possible_truncation)]
            window.set_transfer_progress(ratio as f32);
            window.set_transfer_detail(
                t!(
                    "{name} · file {current} of {total} · {done} / {all}",
                    name,
                    file_index.saturating_add(1).min(files_total.max(1)),
                    files_total,
                    format_bytes(bytes_done),
                    format_bytes(bytes_total)
                )
                .into(),
            );
        }
        HostEvent::TransferFinished {
            outgoing,
            cancelled,
            directory,
            files,
            bytes,
            detail,
            ..
        } => {
            if window.get_dialog() == "accept-transfer" {
                window.set_dialog("".into());
                window.set_dialog_busy(false);
                window.set_dialog_error("".into());
            }
            state.incoming_offer = false;
            state.transfer_active = false;
            window.set_transfer_active(false);
            window.set_transfer_stopping(false);
            window.set_transfer_progress(0.0);
            window.set_transfer_detail("".into());
            if let Some(detail) = detail {
                let detail = i18n::localize_host_detail(&detail);
                clear_toast(window, state);
                if cancelled {
                    window.set_status_kind(2);
                    window.set_status_error(false);
                } else {
                    window.set_status_kind(3);
                    window.set_status_error(true);
                }
                window.set_status(detail.into());
            } else if cancelled {
                window.set_status_kind(1);
                window.set_status_error(false);
                window.set_status(
                    if outgoing {
                        t!("File transfer cancelled")
                    } else {
                        t!("File transfer declined")
                    }
                    .into(),
                );
                clear_toast(window, state);
            } else {
                window.set_status_kind(1);
                window.set_status_error(false);
                let message = if outgoing {
                    t!("Sent {count} files ({size})", files, format_bytes(bytes))
                } else {
                    let location = directory
                        .map(|path| display_path(&path))
                        .unwrap_or_default();
                    t!("Saved {count} files to {location}", files, location)
                };
                window.set_status(message.clone().into());
                show_toast(window, state, &message, false);
            }
        }
        HostEvent::Peers(list) => {
            state.peers = list;
            refresh_views(window, state, models);
            // 错误（kind 3）不被 mDNS 设备进出冲掉：它由用户关闭、下一次操作或
            // 会话事件替换。普通状态仍随发现刷新。
            if !window.get_pairing()
                && !window.get_connected()
                && !window.get_connecting()
                && window.get_status_kind() < 3
            {
                window.set_status_kind(0);
                window.set_status(
                    if state.peers.is_empty() {
                        t!("Searching for devices on the same network…")
                    } else {
                        t!("Devices discovered: {}", state.peers.len())
                    }
                    .into(),
                );
            }
        }
        HostEvent::Trusted(list) => {
            let previous_status = state
                .connected_name
                .clone()
                .zip(state.connected_addr.clone())
                .map(|(name, addr)| connection_status(&name, &addr, state.outbound));
            let connected = state.connected_peer;
            state.trusted = list;
            // 对端改名后会重新下发信任列表；同步更新连接中的展示名与状态行。
            if let Some(peer) = connected
                && let Some(device) = state.trusted.iter().find(|device| device.device_id == peer)
                && state.connected_name.as_deref() != Some(device.name.as_str())
            {
                state.connected_name = Some(device.name.clone());
                window.set_connected_name(device.name.clone().into());
                if previous_status.is_some_and(|status| window.get_status() == status) {
                    window.set_status(default_status(state).into());
                }
            }
            if let Some(peer) = state.auto_connect_peer
                && let Some(device) = state.trusted.iter().find(|device| device.device_id == peer)
            {
                let target = device
                    .last_addr
                    .as_deref()
                    .and_then(|addr| addr.parse().ok())
                    .map(HostTarget::Direct)
                    .or_else(|| state.pair_connect_after.take().map(|(_, target)| target));
                if target.is_some() {
                    state.pending_auto_connect = target;
                    state.auto_connect_peer = None;
                    state.pair_connect_after = None;
                }
            }
            refresh_views(window, state, models);
        }
        HostEvent::Connected(connection) => {
            state.connected_peer = Some(connection.peer);
            state.connected_name = Some(connection.name.clone());
            state.connected_addr = Some(connection.address.to_string());
            state.outbound = connection.outbound;
            state.file_transfer_capable = connection.file_transfer;
            window.set_outbound(connection.outbound);
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_discovery_open(false);
            state.pair_connect_after = None;
            state.auto_connect_peer = None;
            state.pending_auto_connect = None;
            clear_pair_requests(window, state);
            window.set_connected(true);
            window.set_connected_name(connection.name.clone().into());
            window.set_connected_addr(connection.address.to_string().into());
            window.set_session_direction(if connection.outbound {
                t!("Local initiated").into()
            } else {
                t!("Remote initiated").into()
            });
            window.set_status_kind(0);
            if let Some(mapping_id) = state.selected
                && state.mappings.iter().any(|mapping| {
                    mapping.mapping_id == mapping_id
                        && mapping.peer == connection.peer
                        && !mapping.grant_revoked
                })
            {
                state.pending_remote = Some(mapping_id);
                state.remote = Some(RemoteBrowse {
                    mapping_id: Some(mapping_id),
                    loading: true,
                    ..RemoteBrowse::default()
                });
                refresh_remote_view(window, state, models);
            }
            refresh_views(window, state, models);
            window.set_status(default_status(state).into());
        }
        HostEvent::Disconnected { detail, .. } => {
            let detail = i18n::localize_host_detail(&detail);
            state.connected_peer = None;
            state.connected_name = None;
            state.connected_addr = None;
            state.outbound = false;
            state.file_transfer_capable = false;
            state.transfer_active = false;
            state.incoming_offer = false;
            state.previewing = false;
            state.syncing = false;
            state.trash_refresh_toast = false;
            window.set_transfer_active(false);
            window.set_transfer_stopping(false);
            window.set_peer_file_transfer(false);
            if window.get_dialog() == "accept-transfer" {
                window.set_dialog("".into());
                window.set_dialog_busy(false);
                window.set_dialog_error("".into());
            }
            window.set_outbound(false);
            window.set_connected(false);
            window.set_connected_addr("".into());
            window.set_session_direction("".into());
            window.set_discovery_open(false);
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_syncing(false);
            window.set_stopping(false);
            window.set_previewing(false);
            window.set_conflict_dialog_open(false);
            window.set_delete_dialog_open(false);
            clear_preview(window, state, models);
            clear_remote(window, state, models);
            if let Some(mapping_id) = state.selected {
                state.pending_remote = Some(mapping_id);
                state.remote = Some(RemoteBrowse {
                    mapping_id: Some(mapping_id),
                    error: Some(t!(
                        "Device is not connected; connect to view the remote file tree."
                    )),
                    ..RemoteBrowse::default()
                });
            }
            refresh_remote_view(window, state, models);
            refresh_views(window, state, models);
            // 页内通知条已常驻同一句话；再弹 Toast 就是两条同文提示。
            // 旧 Toast（如配对成功的「可以连接」）也不能与断开提示同时悬浮。
            clear_toast(window, state);
            window.set_status_kind(2);
            window.set_status(t!("Disconnected: {detail}", detail).into());
        }
        HostEvent::PairCode { name, code, .. } => {
            let code = format_code(&code);
            window.set_pairing(true);
            window.set_pair_busy(false);
            window.set_pair_title(t!("Pair with {name}", name).into());
            window.set_pair_code(code.clone().into());
            window.set_pair_hint(t!("Waiting for both sides to confirm.").into());
            window.set_status_kind(0);
            window.set_status(t!("Pairing code: {code}", code).into());
        }
        HostEvent::PairRequest { peer, name, code } => {
            let formatted = format_code(&code);
            // 同一请求的对端改名会重发事件：原地更新名称，不重复提示。
            let is_update = state
                .pair_requests
                .iter()
                .any(|request| request.peer == peer && request.code == formatted);
            state.pair_requests.retain(|request| request.peer != peer);
            state.pair_requests.push(PairRequestView {
                peer,
                name: name.clone(),
                code: formatted,
            });
            state.pair_request_busy = false;
            window.set_pair_request_busy(false);
            refresh_views(window, state, models);
            if !is_update
                && !window.get_connected()
                && !window.get_connecting()
                && !window.get_pairing()
            {
                show_toast(
                    window,
                    state,
                    t!("{name} requests pairing; check the code and accept.", name),
                    false,
                );
            }
        }
        HostEvent::PairRequestClosed { peer, detail } => {
            let detail = i18n::localize_host_detail(&detail);
            state.pair_requests.retain(|request| request.peer != peer);
            state.pair_request_busy = false;
            window.set_pair_request_busy(false);
            refresh_views(window, state, models);
            show_toast(window, state, &detail, false);
        }
        HostEvent::Paired {
            peer,
            name,
            initiator,
        } => {
            let paired_prefix = hex_bytes(&peer.as_bytes()[..8]);
            // 正常情况下只有本次发起配对的设备自动回连；对端清空数据后仍信任本机、
            // 由本机补回 PairConfirm 的场景没有用户配对目标，也要在配对结束后重连。
            let matches_pairing = state
                .pair_connect_after
                .as_ref()
                .is_none_or(|(prefix, _)| *prefix == paired_prefix);
            if initiator && matches_pairing {
                state.auto_connect_peer = Some(peer);
            }
            window.set_pairing(false);
            window.set_pair_busy(false);
            window.set_pair_cancelling(false);
            window.set_pair_request_busy(false);
            state.pair_request_busy = false;
            state.pair_requests.retain(|request| request.peer != peer);
            window.set_connecting(false);
            window.set_status_kind(1);
            window.set_status(t!("Paired: {name}", name).into());
            refresh_views(window, state, models);
            show_toast(
                window,
                state,
                t!("Paired: {name}; you can connect now", name),
                false,
            );
        }
        HostEvent::PairFailed { detail } => {
            let detail = i18n::localize_host_detail(&detail);
            state.pair_connect_after = None;
            state.auto_connect_peer = None;
            state.pending_auto_connect = None;
            window.set_connecting(false);
            window.set_pair_busy(false);
            window.set_pair_request_busy(false);
            window.set_pairing(false);
            window.set_pair_cancelling(false);
            state.pair_request_busy = false;
            let cancelled = detail.contains("取消") || detail.contains("cancel");
            if cancelled {
                window.set_status_error(false);
                window.set_status_kind(0);
                window.set_status("".into());
                show_toast(window, state, t!("Pairing cancelled"), false);
            } else {
                // 失败前可能刚由 `PairRequestClosed` 弹过同因 Toast，通知条接替它。
                clear_toast(window, state);
                window.set_status_kind(3);
                window.set_status(t!("Pairing failed: {detail}", detail).into());
                // 红色通知条常驻「配对失败」，不再叠同文 Toast（规则同 `Error`）。
            }
        }
        HostEvent::Mappings(list) => {
            state.mappings = list;
            if state.selected.is_some_and(|id| {
                !state
                    .mappings
                    .iter()
                    .any(|mapping| mapping.mapping_id == id)
            }) {
                state.selected = None;
                clear_remote(window, state, models);
                clear_selected(window);
                clear_preview(window, state, models);
            } else if let Some(mapping_id) = state.selected
                && state
                    .mappings
                    .iter()
                    .any(|mapping| mapping.mapping_id == mapping_id && mapping.grant_revoked)
            {
                state.pending_remote = None;
                state.remote = Some(RemoteBrowse {
                    mapping_id: Some(mapping_id),
                    error: Some(t!(
                        "Access revoked; the remote folder can no longer be viewed."
                    )),
                    ..RemoteBrowse::default()
                });
                refresh_remote_view(window, state, models);
            }
            if take_pending_status(state, PendingStatus::UpdateIgnoreRules) {
                window.set_status_kind(1);
                window.set_status(
                    t!("Exclusion rules updated; effective on the next preview").into(),
                );
            }
            sync_mapping_rule_editor_from_mappings(window, state, models);
            refresh_views(window, state, models);
            // 忽略规则随 MappingView 下发；映射事件到达后重算树上的“已忽略”标记。
            refresh_remote_view(window, state, models);
            if state.dialog_pending {
                let dialog = window.get_dialog();
                state.dialog_pending = false;
                window.set_dialog("".into());
                window.set_dialog_busy(false);
                window.set_dialog_error("".into());
                // 接受 / 创建映射后，状态行不能停在「正在提交映射操作……」。
                let status = match dialog.as_str() {
                    "create" => {
                        if window.get_add_shared() {
                            t!("Added to My folders and sharing enabled")
                        } else {
                            t!("Added to My folders")
                        }
                    }
                    "change-root" => {
                        t!("Local folder changed; it will be rescanned on the next sync")
                    }
                    "change-share" => t!("Folder updated"),
                    "remove-directory" => t!("Removed from My folders"),
                    _ => default_status(state),
                };
                window.set_status_kind(1);
                window.set_status(status.clone().into());
                // 宽屏未连接时侧栏状态行已经展示同文结果；只有状态行不可见
                // （移动端 / 窄窗 / 会话中）才需要 Toast 作为唯一反馈。
                if window.get_mobile() || window.get_narrow() || window.get_connected() {
                    show_toast(window, state, &status, false);
                } else {
                    clear_toast(window, state);
                }
                state.selected_directory = None;
            }
        }
        HostEvent::Directories(list) => {
            state.directories = list;
            if state.selected_directory.is_some_and(|directory_id| {
                !state
                    .directories
                    .iter()
                    .any(|directory| directory.directory_id == directory_id)
            }) {
                state.selected_directory = None;
                clear_selected(window);
            }
            if take_pending_status(state, PendingStatus::EnableShare) {
                window.set_status_kind(1);
                window.set_status(t!("Sharing enabled; visible to all paired devices").into());
            } else if take_pending_status(state, PendingStatus::DisableShare) {
                window.set_status_kind(1);
                window.set_status(
                    t!("Sharing disabled; the mapping remains and devices will see access revoked")
                        .into(),
                );
            } else if take_pending_status(state, PendingStatus::UpdateShareScope) {
                window.set_status_kind(1);
                window.set_status(
                    t!("Share scope updated; effective when the remote checks for changes next")
                        .into(),
                );
            }
            sync_share_scope_editor_from_directories(window, state, models);
            refresh_views(window, state, models);
        }
        HostEvent::ShareScope(view) => {
            let matches = state.rule_editor.as_ref().is_some_and(|editor| {
                editor.mode == RuleEditorMode::ShareScope
                    && editor.directory_id == Some(view.directory_id)
            });
            if matches {
                let entries = rule_entries_from_scope(&view.entries);
                let rules = view.rules;
                let error = view.error.as_deref().map(i18n::localize_host_detail);
                if let Some(editor) = state.rule_editor.as_mut() {
                    editor.entries = entries;
                    editor.rules = rules;
                    editor.loading = false;
                    editor.error = error;
                    editor.selection.clear();
                }
                refresh_rule_editor_view(window, state, models);
            }
        }
        HostEvent::ShareExclusions {
            directory_id,
            rules,
        } => {
            let matches = state.rule_editor.as_ref().is_some_and(|editor| {
                editor.mode == RuleEditorMode::ShareScope
                    && editor.directory_id == Some(directory_id)
            });
            if matches {
                if let Some(editor) = state.rule_editor.as_mut() {
                    editor.rules = rules;
                    editor.loading = false;
                    editor.error = None;
                    editor.selection.clear();
                }
                refresh_rule_editor_view(window, state, models);
            }
        }
        HostEvent::NameFilters(list) => {
            // 编辑列表保持当前展开态（清空时回到默认折叠），避免移除一项就收起全部。
            state.name_filters_expanded = state.name_filters_expanded && !list.is_empty();
            state.name_filters = list;
            if let Some(remote) = state.remote.as_mut() {
                remote.selection.clear();
            }
            if take_pending_status(state, PendingStatus::UpdateNameFilters) {
                window.set_status_kind(1);
                window.set_status(t!("Filter names updated; effective on the next sync").into());
            }
            refresh_views(window, state, models);
            refresh_remote_view(window, state, models);
            refresh_rule_editor_view(window, state, models);
        }
        HostEvent::RemoteFiles(view) => {
            if state.selected != Some(view.mapping_id) {
                return;
            }
            let mapping_id = view.mapping_id;
            let editor_entries = rule_entries_from_remote(&view.entries);
            let editor_error = view.error.as_deref().map(i18n::localize_host_detail);
            state.remote = Some(RemoteBrowse {
                mapping_id: Some(view.mapping_id),
                entries: view.entries,
                loading: false,
                error: view.error.as_deref().map(i18n::localize_host_detail),
                ..RemoteBrowse::default()
            });
            state.pending_remote = None;
            let matches_editor = state.rule_editor.as_ref().is_some_and(|editor| {
                editor.mode == RuleEditorMode::MappingRules && editor.mapping_id == Some(mapping_id)
            });
            if matches_editor {
                if let Some(editor) = state.rule_editor.as_mut() {
                    editor.entries = editor_entries;
                    editor.loading = false;
                    editor.error = editor_error;
                    editor.selection.clear();
                }
                refresh_rule_editor_view(window, state, models);
            }
            refresh_remote_view(window, state, models);
        }
        HostEvent::Preview(preview) => {
            state.previewing = false;
            window.set_previewing(false);
            let title = preview_title(&preview, &state.mappings, &state.trusted);
            let confirmation = preview.confirmation.is_some();
            window.set_preview_title(title.into());
            window.set_preview_mode(mode_label(preview.mode).into());
            window.set_preview_mirror(preview.mode == SyncMode::Strict);
            window.set_preview_open(true);
            window.set_summary_open(false);
            window.set_summary_text("".into());
            window.set_progress(0.0);
            window.set_progress_label("".into());
            window.set_progress_count("".into());
            window.set_progress_bytes("".into());
            window.set_progress_speed("".into());
            window.set_progress_eta("".into());
            models.summary_stats.set_vec(Vec::new());
            window.set_status_error(false);
            window.set_status_kind(0);
            state.preview_filter = 0;
            state.progress_started_at = None;
            window.set_tech_open(false);
            window.set_preview_filter(0);
            state.conflicts = preview
                .items
                .iter()
                .filter(|item| item.action == PreviewAction::Conflict)
                .map(|item| ConflictState {
                    key: item.path_key.clone(),
                    path: item.path.clone(),
                    local_size: item.local_size,
                    remote_size: item.remote_size,
                    choice: None,
                })
                .collect();
            state.conflict_draft = vec![None; state.conflicts.len()];
            let conflict_total = i32::try_from(state.conflicts.len()).unwrap_or(i32::MAX);
            models
                .conflicts
                .set_vec(conflict_rows(&state.conflicts, &state.conflict_draft));
            window.set_conflict_total(conflict_total);
            window.set_conflict_chosen(0);
            window.set_conflict_draft_chosen(0);
            window.set_conflict_dialog_open(false);
            window.set_needs_delete_confirm(confirmation);
            window.set_delete_dialog_open(false);
            models.delete_paths.set_vec(Vec::new());
            state.summary_view = None;
            state.preview = Some(PreviewState {
                view: preview,
                executed: false,
            });
            refresh_preview_state(window, state, models);
        }
        HostEvent::Progress(progress) => {
            state.syncing = true;
            window.set_syncing(true);
            let ratio = if progress.bytes_total > 0 {
                (progress.bytes_done as f64 / progress.bytes_total as f64).clamp(0.0, 1.0)
            } else if progress.total == 0 {
                0.0
            } else {
                (progress.received as f64 / progress.total as f64).clamp(0.0, 1.0)
            };
            #[allow(clippy::cast_possible_truncation)]
            window.set_progress(ratio as f32);
            let resumed = if progress.resumed_from > 0 {
                t!(" · Resumed from {}", format_bytes(progress.resumed_from))
            } else {
                String::new()
            };
            window.set_progress_label(format!("{}{resumed}", progress.path.display()).into());
            window.set_progress_count(
                if progress.files_total > 0 {
                    t!(
                        "Files: {} / {}",
                        progress
                            .file_index
                            .saturating_add(1)
                            .min(progress.files_total),
                        progress.files_total
                    )
                } else {
                    String::new()
                }
                .into(),
            );
            window.set_progress_bytes(
                if progress.bytes_total > 0 {
                    format!(
                        "{} / {}",
                        format_bytes(progress.bytes_done),
                        format_bytes(progress.bytes_total)
                    )
                } else {
                    format!(
                        "{} / {}",
                        format_bytes(progress.received),
                        format_bytes(progress.total)
                    )
                }
                .into(),
            );
            let started = *state.progress_started_at.get_or_insert_with(Instant::now);
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let done = if progress.bytes_total > 0 {
                progress.bytes_done
            } else {
                progress.received
            };
            let speed = (done as f64 / elapsed).max(0.0);
            window.set_progress_speed(
                if speed > 0.0 {
                    format!("{}/s", format_bytes(speed.round() as u64))
                } else {
                    String::new()
                }
                .into(),
            );
            window.set_progress_eta(
                if progress.bytes_total > done && speed > 0.0 {
                    t!(
                        "ETA {}",
                        format_seconds(((progress.bytes_total - done) as f64 / speed).ceil() as u64)
                    )
                } else {
                    String::new()
                }
                .into(),
            );
            window.set_status_kind(0);
            window.set_status(t!("Syncing: {}", progress.path.display()).into());
        }
        HostEvent::LogsExported { path } => {
            window.set_status_error(false);
            window.set_status(t!("Session logs exported: {}", path.display()).into());
        }
        HostEvent::Finished(summary) => {
            state.syncing = false;
            window.set_syncing(false);
            window.set_stopping(false);
            if state.selected == Some(summary.mapping_id) {
                state.pending_remote = Some(summary.mapping_id);
            }
            if let Some(preview) = state.preview.as_mut() {
                preview.executed = true;
            }
            state.summary_view = Some(summary.clone());
            window.set_summary_open(true);
            window.set_summary_text(summary_text(&summary).into());
            let stats = summary_stats(&summary);
            models.summary_stats.set_vec(stats);
            window.set_summary_title(
                match summary.terminal {
                    SyncTerminalView::Cancelled => t!("Sync stopped"),
                    _ => t!("Sync complete · {}", terminal_label(summary.terminal)),
                }
                .into(),
            );
            window.set_summary_subtitle(summary_subtitle(&summary).into());
            window.set_summary_tone(match summary.terminal {
                SyncTerminalView::Consistent => 1,
                SyncTerminalView::Pending | SyncTerminalView::Cancelled => 2,
                SyncTerminalView::Inconsistent => 3,
            });
            window.set_progress(1.0);
            window.set_progress_label("".into());
            window.set_progress_count("".into());
            window.set_progress_bytes("".into());
            window.set_progress_speed("".into());
            window.set_progress_eta("".into());
            state.progress_started_at = None;
            window.set_can_execute(false);
            // 执行已结束：清掉预演阶段的删除确认与冲突提示，操作行由 summary-open 隐藏。
            window.set_preview_warning("".into());
            window.set_needs_delete_confirm(false);
            window.set_conflict_dialog_open(false);
            window.set_delete_dialog_open(false);
            window.set_status_error(false);
            window.set_status_kind(match summary.terminal {
                SyncTerminalView::Consistent => 1,
                SyncTerminalView::Pending | SyncTerminalView::Cancelled => 2,
                SyncTerminalView::Inconsistent => 3,
            });
            window.set_status(
                match summary.terminal {
                    SyncTerminalView::Cancelled => t!("Sync stopped"),
                    _ => t!("Sync ended: {}", terminal_label(summary.terminal)),
                }
                .into(),
            );
            refresh_views(window, state, models);
        }
        HostEvent::Trash { pending, entries } => {
            state.trash = entries;
            state.trash_pending = pending;
            // 新列表把状态重置为 `Unknown`；旧请求的 pending / queue 一并作废。
            state.trash_classify_pending.clear();
            state.trash_classify_queue.clear();
            // 用户主动关过临期提示后，本次会话内不再因列表刷新重新弹出；
            // 新的临期条目仍会更新统计，由「⋯ → 筛选」查看。
            if state.trash_refresh_toast {
                state.trash_refresh_toast = false;
                show_toast(window, state, t!("Trash refreshed"), false);
            }
            let active: HashSet<i64> = state.trash.iter().map(|entry| entry.trash_id).collect();
            state.trash_selection.retain(|id| active.contains(id));
            // 当前分组已被恢复干净：回到目录总览，避免停在空列表。
            if let Some(directory_id) = state.trash_open
                && !state
                    .trash
                    .iter()
                    .any(|entry| entry.directory_id == directory_id)
            {
                state.trash_open = None;
                clear_trash_confirm(window, state, models);
            }
            refresh_trash_view(window, state, models);
            // 列表阶段不探测文件系统；只校验当前可见行。
            queue_visible_trash_classification(state);
        }
        HostEvent::TrashStates { states } => {
            for update in states {
                state.trash_classify_pending.remove(&update.trash_id);
                if let Some(entry) = state
                    .trash
                    .iter_mut()
                    .find(|entry| entry.trash_id == update.trash_id)
                {
                    entry.state = update.state;
                }
            }
            refresh_trash_view(window, state, models);
        }
        HostEvent::TrashCounts { pending } => {
            state.trash_pending = pending;
            window.set_trash_pending_count(i32::try_from(pending).unwrap_or(i32::MAX));
        }
        HostEvent::TrashRestored {
            restored,
            failed,
            detail,
        } => {
            if failed == 0 {
                let message = if restored <= 1 {
                    t!("Trash items restored")
                } else {
                    t!("Trash items restored: {restored}", restored)
                };
                show_toast(window, state, &message, false);
            } else {
                let message = match detail {
                    Some(detail) => {
                        let detail = i18n::localize_host_detail(&detail);
                        t!(
                            "Restored: {restored} · Failed: {failed} · {detail}",
                            restored,
                            failed,
                            detail
                        )
                    }
                    None => t!("Restored: {restored} · Failed: {failed}", restored, failed),
                };
                show_toast(window, state, &message, true);
            }
        }
        HostEvent::TrashDeleted {
            deleted,
            failed,
            detail,
        } => {
            clear_trash_delete(window, state);
            refresh_trash_view(window, state, models);
            if failed == 0 {
                let message = if deleted <= 1 {
                    t!("Trash items deleted")
                } else {
                    t!("Trash items deleted: {deleted}", deleted)
                };
                show_toast(window, state, &message, false);
            } else {
                let message = match detail {
                    Some(detail) => {
                        let detail = i18n::localize_host_detail(&detail);
                        t!(
                            "Deleted: {deleted} · Failed: {failed} · {detail}",
                            deleted,
                            failed,
                            detail
                        )
                    }
                    None => t!("Deleted: {deleted} · Failed: {failed}", deleted, failed),
                };
                show_toast(window, state, &message, true);
            }
        }
        HostEvent::Error { detail } => {
            let detail = i18n::localize_host_detail(&detail);
            window.set_connecting(false);
            window.set_previewing(false);
            window.set_syncing(false);
            window.set_stopping(false);
            state.previewing = false;
            state.syncing = false;
            state.transfer_active = false;
            window.set_transfer_active(false);
            window.set_transfer_stopping(false);
            window.set_conflict_dialog_open(false);
            window.set_delete_dialog_open(false);
            if window.get_dialog() != "" {
                state.dialog_pending = false;
                window.set_dialog_busy(false);
                window.set_dialog_error(detail.clone().into());
            }
            if window.get_preview_open() && state.preview.is_some() {
                if let Some(preview) = state.preview.as_mut() {
                    preview.executed = true;
                }
                window.set_summary_open(true);
                window.set_summary_text(t!("Sync failed: {detail}", detail).into());
                window.set_can_execute(false);
            }
            state.trash_refresh_toast = false;
            clear_trash_confirm(window, state, models);
            window.set_preview_warning("".into());
            window.set_needs_delete_confirm(false);
            // 操作乐观 Toast（如规则已保存）不能与失败通知条同时可见。
            clear_toast(window, state);
            window.set_status_kind(3);
            window.set_status(detail.clone().into());
            models.summary_stats.set_vec(Vec::new());
            window.set_summary_title(t!("Sync failed").into());
            window.set_summary_subtitle(detail.clone().into());
            window.set_summary_tone(3);
            // 页内通知条（status-kind 3）已常驻同一句话；再弹 Toast 就是两次提示。
            // Toast 只留给没有状态落点的短反馈（已取消配对、回收站刷新等）。
            refresh_views(window, state, models);
        }
        HostEvent::Shutdown => {
            state.connected_peer = None;
            state.connected_name = None;
            state.connected_addr = None;
            state.outbound = false;
            state.selected = None;
            state.selected_device = None;
            state.selected_directory = None;
            state.previewing = false;
            state.syncing = false;
            state.dialog_pending = false;
            state.pair_connect_after = None;
            state.auto_connect_peer = None;
            state.pending_auto_connect = None;
            window.set_connected(false);
            window.set_connected_addr("".into());
            window.set_session_direction("".into());
            window.set_connecting(false);
            window.set_outbound(false);
            window.set_pairing(false);
            window.set_pair_cancelling(false);
            window.set_pair_request_busy(false);
            clear_pair_requests(window, state);
            window.set_syncing(false);
            window.set_stopping(false);
            window.set_previewing(false);
            window.set_conflict_dialog_open(false);
            window.set_delete_dialog_open(false);
            reset_trash_state(window, state, models);
            state.mappings.clear();
            state.directories.clear();
            clear_preview(window, state, models);
            clear_remote(window, state, models);
            clear_selected(window);
            refresh_views(window, state, models);
            window.set_dialog("".into());
            window.set_dialog_busy(false);
            window.set_dialog_error("".into());
            clear_toast(window, state);
            window.set_status_kind(3);
            window.set_status(t!("Host stopped").into());
        }
    }

    // 页内提示随状态事件重算：状态行只由会话事件驱动，页面级提示不得滞留在其他页签。
}

/// 清空待处理请求及其忙碌标记；调用方负责刷新派生视图。
fn clear_pair_requests(window: &MainWindow, state: &mut UiState) {
    state.pair_requests.clear();
    state.pair_request_busy = false;
    window.set_pair_request_busy(false);
}

fn show_toast(window: &MainWindow, state: &mut UiState, text: impl AsRef<str>, error: bool) {
    let text = text.as_ref();
    window.set_toast(text.into());
    window.set_toast_error(error);
    state.toast_until = Some(Instant::now() + Duration::from_secs(4));
}

/// 清掉瞬时 Toast：常驻通知条接替提示时，避免两条悬浮提示同屏。
fn clear_toast(window: &MainWindow, state: &mut UiState) {
    window.set_toast("".into());
    window.set_toast_error(false);
    state.toast_until = None;
}

fn summary_subtitle(summary: &SyncSummaryView) -> String {
    // 按名称口径没有核对内容，结论不能写成「所有条目已一致」。
    let name_only = summary.compare == CompareMode::NameOnly;
    match summary.terminal {
        SyncTerminalView::Consistent => {
            let basis = if name_only {
                t!("Identical by name (contents not verified)")
            } else {
                t!("All items are in sync")
            };
            if summary.pulled_files == 0 {
                t!("{basis}; no transfer needed.", basis)
            } else {
                t!(
                    "{basis}; file(s) transferred: {} / {} this time.",
                    basis,
                    summary.pulled_files,
                    format_bytes(summary.pulled_bytes)
                )
            }
        }
        SyncTerminalView::Pending => {
            let mut text = t!(
                "Pending items: {}; continue after reconnecting. Files transferred: {} this time.",
                summary.pending,
                summary.pulled_files
            );
            if name_only {
                text.push_str(&t!(" Compared by name; contents not verified."));
            }
            text
        }
        SyncTerminalView::Inconsistent => {
            let mut text = t!(
                "Verification differences: {}; check again.",
                summary.verify_diff
            );
            if name_only {
                text.push_str(&t!(" Compared by name; contents not verified."));
            }
            text
        }
        SyncTerminalView::Cancelled => {
            let mut text = t!(
                "Stopped; file(s) transferred: {} / {} this time. Check for changes to continue.",
                summary.pulled_files,
                format_bytes(summary.pulled_bytes)
            );
            if name_only {
                text.push_str(&t!(" Compared by name; contents not verified."));
            }
            text
        }
    }
}

fn summary_stats(summary: &SyncSummaryView) -> Vec<SummaryStat> {
    let mut stats = Vec::new();
    if summary.pulled_files > 0 {
        stats.push(SummaryStat {
            value: summary.pulled_files.to_string().into(),
            label: t!("Files downloaded").into(),
            tone: 1,
        });
    }
    if summary.pulled_bytes > 0 {
        stats.push(SummaryStat {
            value: format_bytes(summary.pulled_bytes).into(),
            label: t!("Data transferred").into(),
            tone: 0,
        });
    }
    if summary.deleted_files > 0 {
        stats.push(SummaryStat {
            value: summary.deleted_files.to_string().into(),
            label: t!("Files deleted").into(),
            tone: 3,
        });
    }
    if summary.conflicts_resolved > 0 {
        stats.push(SummaryStat {
            value: summary.conflicts_resolved.to_string().into(),
            label: t!("Conflicts handled").into(),
            tone: 1,
        });
    }
    if summary.pending > 0 {
        stats.push(SummaryStat {
            value: summary.pending.to_string().into(),
            label: t!("Pending").into(),
            tone: 2,
        });
    }
    if summary.verify_diff > 0 {
        stats.push(SummaryStat {
            value: summary.verify_diff.to_string().into(),
            label: t!("Verification differences").into(),
            tone: 3,
        });
    }
    if stats.is_empty() {
        stats.push(SummaryStat {
            value: "0".into(),
            label: t!("No changes").into(),
            tone: 1,
        });
    }
    stats
}

fn format_seconds(seconds: u64) -> String {
    if seconds < 60 {
        t!("{seconds}s", seconds)
    } else if seconds < 3600 {
        t!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        t!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

/// 清空预演视图但不向宿主发取消命令（宿主已结束会话 / 映射已删除）。
fn clear_preview(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.preview = None;
    state.previewing = false;
    clear_conflict_state(window, state, models);
    models.preview.set_vec(Vec::new());
    window.set_preview_open(false);
    window.set_previewing(false);
    window.set_preview_warning("".into());
    window.set_can_execute(false);
    window.set_can_execute_reason("".into());
    window.set_summary_open(false);
    window.set_summary_text("".into());
    window.set_summary_title("".into());
    window.set_summary_subtitle("".into());
    window.set_progress(0.0);
    window.set_progress_label("".into());
    window.set_progress_count("".into());
    window.set_progress_bytes("".into());
    window.set_progress_speed("".into());
    window.set_progress_eta("".into());
    window.set_preview_filter(0);
    window.set_preview_total("".into());
    window.set_preview_same("".into());
    models.preview_filters.set_vec(Vec::new());
    models.summary_stats.set_vec(Vec::new());
    // 预演开始时会因为 previewing 置 false 关掉「检查变化」；清空预演后必须
    // 按当前选中项重算，否则离开预演回到设备详情时按钮一直禁用，只能靠
    // 重新点选映射触发刷新。
    update_selected(window, state);
}

fn clear_conflict_state(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.conflicts.clear();
    state.conflict_draft.clear();
    models.conflicts.set_vec(Vec::new());
    models.delete_paths.set_vec(Vec::new());
    window.set_conflict_total(0);
    window.set_conflict_chosen(0);
    window.set_conflict_draft_chosen(0);
    window.set_conflict_dialog_open(false);
    window.set_needs_delete_confirm(false);
    window.set_delete_dialog_open(false);
}

fn conflict_rows(
    conflicts: &[ConflictState],
    choices: &[Option<ConflictChoice>],
) -> Vec<ConflictRow> {
    conflicts
        .iter()
        .enumerate()
        .map(|(index, conflict)| ConflictRow {
            path: conflict.path.display().to_string().into(),
            detail: size_label(conflict.local_size, conflict.remote_size).into(),
            choice: choice_index(choices.get(index).copied().flatten()),
        })
        .collect()
}

fn choice_index(choice: Option<ConflictChoice>) -> i32 {
    match choice {
        None => 0,
        Some(ConflictChoice::KeepRemote) => 1,
        Some(ConflictChoice::KeepBoth) => 2,
        Some(ConflictChoice::KeepLocal) => 3,
    }
}

fn choice_from_index(index: i32) -> Option<ConflictChoice> {
    match index {
        1 => Some(ConflictChoice::KeepRemote),
        2 => Some(ConflictChoice::KeepBoth),
        3 => Some(ConflictChoice::KeepLocal),
        _ => None,
    }
}

fn chosen_count(choices: &[Option<ConflictChoice>]) -> i32 {
    i32::try_from(choices.iter().filter(|choice| choice.is_some()).count()).unwrap_or(i32::MAX)
}

/// 一次渲染的条目数；展开分组 / 加载更多时按页递增。
const TRASH_PAGE: usize = 200;
/// 回收站总览一次渲染的目录数。
const TRASH_GROUP_PAGE: usize = 50;

/// 搜索词转成与 `path_key` 同口径的字节：分隔符统一、按平台风格折叠大小写。
fn trash_query_bytes(search: &str) -> Vec<u8> {
    let mut bytes = search.trim().replace('\\', "/").into_bytes();
    if localsync_platform::path_style() == PathStyle::Insensitive {
        bytes.make_ascii_lowercase();
    }
    bytes
}

fn trash_matches(entry: &TrashView, filter: &TrashFilterState, now: i64, query: &[u8]) -> bool {
    if let Some(since) = filter.range.since(now)
        && entry.deleted_at < since
    {
        return false;
    }
    // 临期提示条的「直接筛选」：保留已过期与 7 天内到期的条目，其它条目隐藏。
    if filter.expiring_only && entry.expires_at > now.saturating_add(7 * 86_400_000) {
        return false;
    }
    if !query.is_empty()
        && !entry
            .path_key
            .as_bytes()
            .windows(query.len())
            .any(|window| window == query)
    {
        return false;
    }
    true
}

/// 当前分组内满足时间 / 搜索 / 状态条件的全部条目（未截断）。
fn trash_filtered_entries(state: &UiState, now: i64) -> Vec<&TrashView> {
    let Some(directory_id) = state.trash_open else {
        return Vec::new();
    };
    let query = trash_query_bytes(&state.trash_filter.search);
    state
        .trash
        .iter()
        .filter(|entry| entry.directory_id == directory_id)
        .filter(|entry| trash_matches(entry, &state.trash_filter, now, &query))
        .filter(|entry| state.trash_filter.status.keeps(entry.state))
        .collect()
}

/// 当前界面真正渲染的条目（已按分页截断）。
fn trash_visible_entries(state: &UiState, now: i64) -> Vec<&TrashView> {
    let mut entries = trash_filtered_entries(state, now);
    sort_trash_entries(&mut entries, state.trash_filter.sort);
    entries.truncate(state.trash_visible);
    entries
}

/// 待校验的候选行：只按时间与搜索过滤，**不**应用状态过滤。
///
/// 状态过滤为「可恢复 / 异常」时，未校验行本来就不满足条件；若用渲染列表去
/// 排队校验，它们会永远停在 `Unknown`，列表也就永远是空的。
fn trash_candidate_entries(state: &UiState, now: i64) -> Vec<&TrashView> {
    let Some(directory_id) = state.trash_open else {
        return Vec::new();
    };
    let query = trash_query_bytes(&state.trash_filter.search);
    let mut entries: Vec<&TrashView> = state
        .trash
        .iter()
        .filter(|entry| entry.directory_id == directory_id)
        .filter(|entry| trash_matches(entry, &state.trash_filter, now, &query))
        .collect();
    sort_trash_entries(&mut entries, state.trash_filter.sort);
    entries.truncate(state.trash_visible);
    entries
}

fn sort_trash_entries(entries: &mut [&TrashView], sort: TrashSort) {
    match sort {
        TrashSort::Newest => entries.sort_by(|left, right| {
            right
                .deleted_at
                .cmp(&left.deleted_at)
                .then_with(|| right.trash_id.cmp(&left.trash_id))
        }),
        TrashSort::Oldest => entries.sort_by(|left, right| {
            left.deleted_at
                .cmp(&right.deleted_at)
                .then_with(|| left.trash_id.cmp(&right.trash_id))
        }),
        TrashSort::Largest => entries.sort_by(|left, right| {
            right
                .size
                .cmp(&left.size)
                .then_with(|| right.deleted_at.cmp(&left.deleted_at))
                .then_with(|| right.trash_id.cmp(&left.trash_id))
        }),
        TrashSort::Expiring => entries.sort_by(|left, right| {
            left.expires_at
                .cmp(&right.expires_at)
                .then_with(|| left.trash_id.cmp(&right.trash_id))
        }),
    }
}

/// 倒计时拆成前缀 / 数值 / 单位：数值固定槽位右对齐，1 小时与 23 小时不再参差。
struct TrashCountdownParts {
    text: String,
    prefix: String,
    value: String,
    unit: String,
    tone: i32,
}

fn trash_countdown(expires_at: i64, now: i64) -> TrashCountdownParts {
    if expires_at <= now {
        return TrashCountdownParts {
            text: t!("Expired"),
            prefix: t!("Expired"),
            value: String::new(),
            unit: String::new(),
            tone: 4,
        };
    }
    let remaining = expires_at - now;
    if remaining < 3_600_000 {
        return TrashCountdownParts {
            text: t!("Less than 1 hour"),
            prefix: t!("Under"),
            value: "1".to_owned(),
            unit: t!("h"),
            tone: 4,
        };
    }
    if remaining < 86_400_000 {
        let hours = remaining.saturating_add(3_600_000 - 1) / 3_600_000;
        if hours < 24 {
            return TrashCountdownParts {
                text: t!("{hours} h left", hours),
                prefix: t!("Left"),
                value: hours.to_string(),
                unit: t!("h"),
                tone: 4,
            };
        }
    }
    let days = remaining.saturating_add(86_400_000 - 1) / 86_400_000;
    TrashCountdownParts {
        text: t!("{days} days left", days),
        prefix: t!("Left"),
        value: days.to_string(),
        unit: t!("d"),
        tone: if days <= 7 { 3 } else { 0 },
    }
}

/// 条目大小；“文件”是每行重复的噪音，目录保留类型以区分。
fn trash_entry_meta(entry: &TrashView) -> String {
    match entry.kind {
        EntryKind::File => format_bytes(entry.size),
        EntryKind::Dir => t!("Folder"),
    }
}

/// 当前过滤结果的最长公共目录前缀；列表头只展示一次，行内不再重复。
fn trash_common_prefix(entries: &[&TrashView]) -> PathBuf {
    let mut common: Option<PathBuf> = None;
    for entry in entries {
        let parent = entry
            .original
            .parent()
            .unwrap_or_else(|| std::path::Path::new(""));
        match &mut common {
            None => common = Some(parent.to_path_buf()),
            Some(current) => {
                let mut shared = PathBuf::new();
                for (left, right) in current.components().zip(parent.components()) {
                    if left != right {
                        break;
                    }
                    shared.push(left.as_os_str());
                }
                *current = shared;
            }
        }
        if common
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            break;
        }
    }
    common.unwrap_or_default()
}

/// 把相对路径拆成“灰色父目录 / 深色文件名”，视觉落点优先文件名。
fn trash_path_parts(path: &std::path::Path) -> (String, String) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| format!("{}/", parent.display()))
        .unwrap_or_default();
    (parent, name)
}

/// 移动端长文件名：中间省略，扩展名始终保留。
fn middle_elide_name(name: &str, max_chars: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max_chars {
        return name.to_owned();
    }
    let extension_start = name.rfind('.').filter(|index| *index > 0);
    let (stem, extension) = match extension_start {
        Some(index) => (&name[..index], &name[index..]),
        None => (name, ""),
    };
    let extension_len = extension.chars().count();
    let budget = max_chars.saturating_sub(extension_len + 1);
    if budget < 6 {
        return chars
            .into_iter()
            .rev()
            .take(max_chars.saturating_sub(1))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>()
            + "…";
    }
    let stem_chars: Vec<char> = stem.chars().collect();
    let head = budget.div_ceil(2);
    let tail = budget - head;
    let mut out: String = stem_chars.iter().take(head).collect();
    out.push('…');
    if tail > 0 {
        out.extend(
            stem_chars
                .iter()
                .skip(stem_chars.len().saturating_sub(tail)),
        );
    }
    out.push_str(extension);
    out
}

/// 移动端分段：已过期 / 7 天内到期 / 保留中。
fn trash_section(entry: &TrashView, now: i64) -> i32 {
    if entry.expires_at <= now {
        0
    } else if entry.expires_at <= now.saturating_add(7 * 86_400_000) {
        1
    } else {
        2
    }
}

fn trash_section_title(section: i32) -> String {
    match section {
        0 => t!("Expired"),
        1 => t!("Expiring soon"),
        _ => t!("Retained"),
    }
}

fn trash_section_counts(entries: &[&TrashView], now: i64) -> [usize; 3] {
    let mut counts = [0usize; 3];
    for entry in entries {
        counts[trash_section(entry, now).clamp(0, 2) as usize] += 1;
    }
    counts
}

fn trash_entry_row(
    entry: &TrashView,
    selection: &HashSet<i64>,
    now: i64,
    prefix: &std::path::Path,
    section: i32,
    section_closed: bool,
) -> TrashRow {
    let (badge, tone) = match entry.state {
        TrashStateView::Unknown => (String::new(), 0),
        TrashStateView::Restorable => (String::new(), 0),
        TrashStateView::TargetOccupied => (t!("Target exists"), 3),
        TrashStateView::Missing => (t!("Copy missing"), 4),
        // 已过期由分段与倒计时文案表达，避免右侧出现两个“已过期”。
        TrashStateView::Expired => (String::new(), 0),
    };
    // 目录条目不再展示到期时间：目录的保留期由分段标题统一说明。
    let countdown = if entry.kind == EntryKind::Dir {
        TrashCountdownParts {
            text: String::new(),
            prefix: String::new(),
            value: String::new(),
            unit: String::new(),
            tone: 0,
        }
    } else {
        trash_countdown(entry.expires_at, now)
    };
    let relative = if prefix.as_os_str().is_empty() {
        entry.original.as_path()
    } else {
        entry
            .original
            .strip_prefix(prefix)
            .unwrap_or(&entry.original)
    };
    let (parent, name) = trash_path_parts(relative);
    let display_name = middle_elide_name(&name, 30);
    let title_chars = parent.chars().count() + display_name.chars().count();
    let wide = parent
        .chars()
        .chain(display_name.chars())
        .any(|ch| !ch.is_ascii());
    let tall = title_chars > 26 || (wide && title_chars > 16);
    // 详情 / 悬停显示完整路径；列表仍只显示相对父目录与文件名。
    let full_path = entry
        .directory_root
        .as_ref()
        .map(|root| root.join(&entry.original).display().to_string())
        .unwrap_or_else(|| entry.original.display().to_string());
    TrashRow {
        id: entry.trash_id.to_string().into(),
        title: full_path.into(),
        parent: parent.into(),
        name: name.clone().into(),
        display_name: display_name.into(),
        detail: format!(
            "{} · {}",
            trash_entry_meta(entry),
            relative_time(now, entry.deleted_at)
        )
        .into(),
        badge: badge.into(),
        badge_tone: tone,
        countdown: countdown.text.into(),
        countdown_prefix: countdown.prefix.into(),
        countdown_value: countdown.value.into(),
        countdown_unit: countdown.unit.into(),
        countdown_tone: countdown.tone,
        selected: entry.state.is_restorable() && selection.contains(&entry.trash_id),
        selectable: entry.state.is_restorable(),
        section,
        section_header: false,
        section_title: String::new().into(),
        section_count: String::new().into(),
        section_closed,
        is_dir: entry.kind == EntryKind::Dir,
        tall,
    }
}

fn trash_entry_rows(
    entries: &[&TrashView],
    selection: &HashSet<i64>,
    now: i64,
    prefix: &std::path::Path,
) -> Vec<TrashRow> {
    entries
        .iter()
        .map(|entry| {
            trash_entry_row(
                entry,
                selection,
                now,
                prefix,
                trash_section(entry, now),
                false,
            )
        })
        .collect()
}

/// 移动端带分段标题的条目模型；折叠段的条目仍留在模型里，由 Slint 跳过渲染。
fn trash_mobile_rows(
    entries: &[&TrashView],
    selection: &HashSet<i64>,
    now: i64,
    prefix: &std::path::Path,
    collapsed: &HashSet<i32>,
    counts: [usize; 3],
) -> Vec<TrashRow> {
    let mut rows = Vec::with_capacity(entries.len() + 3);
    let mut current = None;
    for entry in entries {
        let section = trash_section(entry, now);
        if current != Some(section) {
            current = Some(section);
            let closed = collapsed.contains(&section);
            rows.push(TrashRow {
                id: format!("section-{section}").into(),
                title: String::new().into(),
                parent: String::new().into(),
                name: String::new().into(),
                display_name: String::new().into(),
                detail: String::new().into(),
                badge: String::new().into(),
                badge_tone: 0,
                countdown: String::new().into(),
                countdown_prefix: String::new().into(),
                countdown_value: String::new().into(),
                countdown_unit: String::new().into(),
                countdown_tone: 0,
                selected: false,
                selectable: false,
                section,
                section_header: true,
                section_title: trash_section_title(section).into(),
                section_count: t!(
                    "Items: {}",
                    counts
                        .get(section.clamp(0, 2) as usize)
                        .copied()
                        .unwrap_or(0)
                )
                .into(),
                section_closed: closed,
                is_dir: false,
                tall: false,
            });
        }
        rows.push(trash_entry_row(
            entry,
            selection,
            now,
            prefix,
            section,
            collapsed.contains(&section),
        ));
    }
    rows
}

/// 当前分段是否展开；桌面不分段，始终视为展开。
fn trash_section_open(window: &MainWindow, state: &UiState, entry: &TrashView, now: i64) -> bool {
    !window.get_mobile() || !state.trash_collapsed.contains(&trash_section(entry, now))
}

/// 目录总览的聚合中间态。
struct TrashGroupAccum {
    directory_id: i64,
    name: String,
    root: Option<PathBuf>,
    count: usize,
    size: u64,
    latest: i64,
    earliest_expires: i64,
    expired: usize,
}

/// 目录总览：按本机目录聚合，只统计时间 / 搜索过滤后的条目。
fn trash_group_rows(
    entries: &[TrashView],
    filter: &TrashFilterState,
    now: i64,
    limit: usize,
) -> (Vec<TrashGroupRow>, bool) {
    let query = trash_query_bytes(&filter.search);
    let mut groups: Vec<TrashGroupAccum> = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| trash_matches(entry, filter, now, &query))
    {
        let index = match groups
            .iter()
            .position(|group| group.directory_id == entry.directory_id)
        {
            Some(index) => index,
            None => {
                groups.push(TrashGroupAccum {
                    directory_id: entry.directory_id,
                    name: entry.directory_name.clone(),
                    root: entry.directory_root.clone(),
                    count: 0,
                    size: 0,
                    latest: entry.deleted_at,
                    earliest_expires: entry.expires_at,
                    expired: 0,
                });
                groups.len() - 1
            }
        };
        let group = &mut groups[index];
        group.count += 1;
        group.size = group.size.saturating_add(entry.size);
        group.latest = group.latest.max(entry.deleted_at);
        group.earliest_expires = group.earliest_expires.min(entry.expires_at);
        if entry.expires_at <= now {
            group.expired += 1;
        }
    }
    if filter.sort == TrashSort::Expiring {
        groups.sort_by(|left, right| {
            left.earliest_expires
                .cmp(&right.earliest_expires)
                .then_with(|| left.directory_id.cmp(&right.directory_id))
        });
    } else {
        groups.sort_by(|left, right| {
            right
                .latest
                .cmp(&left.latest)
                .then_with(|| left.directory_id.cmp(&right.directory_id))
        });
    }
    let has_more = groups.len() > limit;
    let rows = groups
        .into_iter()
        .take(limit)
        .map(|group| {
            let location = group
                .root
                .as_ref()
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| group.name.clone());
            TrashGroupRow {
                id: group.directory_id.to_string().into(),
                title: group.name.into(),
                detail: t!(
                    "{location} · {} · Known size {}",
                    location,
                    if filter.sort == TrashSort::Expiring {
                        t!(
                            "Soonest {}",
                            trash_countdown(group.earliest_expires, now).text
                        )
                    } else {
                        t!("Latest {}", relative_time(now, group.latest))
                    },
                    format_bytes(group.size)
                )
                .into(),
                count: t!("Entries: {}", group.count).into(),
                badge: if group.expired > 0 {
                    t!("Expired entries: {}", group.expired)
                } else {
                    String::new()
                }
                .into(),
                badge_tone: if group.expired > 0 { 3 } else { 0 },
            }
        })
        .collect();
    (rows, has_more)
}

fn trash_summary(state: &UiState, now: i64) -> String {
    let size: u64 = state.trash.iter().map(|entry| entry.size).sum();
    let expiring = state
        .trash
        .iter()
        .filter(|entry| entry.expires_at > now && entry.expires_at <= now + 7 * 86_400_000)
        .count();
    let expired = state
        .trash
        .iter()
        .filter(|entry| entry.expires_at <= now)
        .count();
    let older = state.trash_filter.range.since(now).map_or(0, |since| {
        state
            .trash
            .iter()
            .filter(|entry| entry.deleted_at < since)
            .count()
    });
    let mut text = t!(
        "Entries: {} · Known size {}",
        state.trash_pending,
        format_bytes(size)
    );
    if expiring > 0 {
        text.push_str(&t!(" · Expiring within 7 days: {expiring}", expiring));
    }
    if expired > 0 {
        text.push_str(&t!(" · {expired} expired", expired));
    }
    if older > 0 {
        text.push_str(&t!(" · {older} older entries", older));
    }
    text
}

fn reset_trash_state(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.trash.clear();
    state.trash_pending = 0;
    state.trash_open = None;
    state.trash_visible = TRASH_PAGE;
    state.trash_group_visible = TRASH_GROUP_PAGE;
    state.trash_filter = TrashFilterState::default();
    state.trash_selection.clear();
    state.trash_classify_pending.clear();
    state.trash_classify_queue.clear();
    state.trash_refresh_toast = false;
    state.trash_collapsed.clear();
    clear_trash_confirm(window, state, models);
    clear_trash_delete(window, state);
    window.set_trash_filter_open(false);
    window.set_trash_warning_open(false);
    window.set_trash_warning_dismissed(false);
    window.set_trash_search_open(false);
    window.set_trash_menu_open(false);
    window.set_trash_selection_mode(false);
    window.set_trash_open_count(0);
    window.set_trash_directory_count(0);
    window.set_trash_partial_selected(false);
    window.set_trash_detail_id("".into());
    window.set_trash_detail_title("".into());
    window.set_trash_detail_name("".into());
    window.set_trash_detail_path("".into());
    window.set_trash_detail_size("".into());
    window.set_trash_detail_deleted("".into());
    window.set_trash_detail_source("".into());
    window.set_trash_detail_reason("".into());
    window.set_trash_detail_meta("".into());
    window.set_trash_detail_badge("".into());
    window.set_trash_detail_missing(false);
    window.set_trash_detail_expired(false);
    window.set_trash_detail_countdown("".into());
    window.set_trash_detail_location_open(false);
    window.set_trash_detail_menu_open(false);
    refresh_trash_view(window, state, models);
}

/// 刷新回收站视图；列表阶段不做文件系统探测，状态由 `TrashClassify` 回填。
fn refresh_trash_view(window: &MainWindow, state: &UiState, models: &Models) {
    let now = now_ms();
    let mobile = window.get_mobile();
    window.set_trash_pending_count(i32::try_from(state.trash_pending).unwrap_or(i32::MAX));
    window.set_trash_expiring_only(state.trash_filter.expiring_only);
    let preset = if state.trash_filter.sort == TrashSort::Expiring {
        3
    } else {
        state.trash_filter.range.index()
    };
    window.set_trash_filter_preset(preset);
    window.set_trash_filter_status(state.trash_filter.status.index());
    window.set_trash_sort(state.trash_filter.sort.index());
    window.set_trash_summary(
        if state.trash.is_empty() {
            String::new()
        } else {
            trash_summary(state, now)
        }
        .into(),
    );

    // 详情页打开时，条目可能已被恢复 / 删除；详情框不能停在已经不存在的行上。
    let detail_id = window.get_trash_detail_id();
    if !detail_id.is_empty()
        && !state
            .trash
            .iter()
            .any(|entry| entry.trash_id.to_string() == detail_id.as_str())
    {
        window.set_trash_detail_id("".into());
    }

    if let Some(directory_id) = state.trash_open {
        let entries = trash_filtered_entries(state, now);
        let total = entries.len();
        // 「清空本目录」按未过滤的全部条目计数，筛选不改变删除范围。
        let directory_count = state
            .trash
            .iter()
            .filter(|entry| entry.directory_id == directory_id)
            .count();
        if total == 0 && directory_count == 0 {
            window.set_trash_open(false);
            window.set_trash_open_count(0);
            window.set_trash_directory_count(0);
            window.set_trash_partial_selected(false);
            window.set_trash_selection_mode(false);
            window.set_trash_selection_bar_height(0.0);
            models.trash_groups.set_vec(Vec::new());
            models.trash.set_vec(Vec::new());
            return;
        }
        let prefix = trash_common_prefix(&entries);
        let mut sorted = entries;
        sort_trash_entries(&mut sorted, state.trash_filter.sort);
        // 移动端先按「已过期 / 即将到期 / 保留中」分段，段内保持用户选择的排序。
        if mobile {
            sorted.sort_by_key(|entry| trash_section(entry, now));
        }
        let section_counts = trash_section_counts(&sorted, now);
        let visible: Vec<&TrashView> = sorted.iter().take(state.trash_visible).copied().collect();
        let name = state
            .trash
            .iter()
            .find(|entry| entry.directory_id == directory_id)
            .map(|entry| entry.directory_name.clone())
            .unwrap_or_else(|| t!("Folder"));
        let root = state
            .trash
            .iter()
            .find(|entry| entry.directory_id == directory_id)
            .and_then(|entry| entry.directory_root.as_ref())
            .map(|root| root.display().to_string())
            .unwrap_or_default();
        let group_size: u64 = sorted.iter().map(|entry| entry.size).sum();
        let group_expiring = section_counts[1];
        let group_expired = section_counts[0];
        let prefix_label = if prefix.as_os_str().is_empty() {
            String::new()
        } else {
            format!("{}/", prefix.display())
        };
        let location = if root.is_empty() {
            prefix_label
        } else if prefix_label.is_empty() {
            root
        } else {
            format!("{}/{prefix_label}", root.trim_end_matches('/'))
        };
        let detail = t!("Entries: {} · {}", total, format_bytes(group_size));
        if group_expiring > 0 || group_expired > 0 {
            let short = match (group_expiring, group_expired) {
                (0, expired) => t!("{expired} expired", expired),
                (expiring, 0) => t!("{expiring} expiring", expiring),
                (expiring, expired) => {
                    t!("{expiring} expiring · {expired} expired", expiring, expired)
                }
            };
            let mut full = String::new();
            if group_expiring > 0 {
                full.push_str(&t!(
                    "Expiring within 7 days: {group_expiring}",
                    group_expiring
                ));
            }
            if group_expired > 0 {
                if !full.is_empty() {
                    full.push('；');
                }
                full.push_str(&t!("Expired items: {group_expired}", group_expired));
            }
            window.set_trash_warning_short(short.into());
            window.set_trash_warning_full(full.into());
            window.set_trash_warning_tone(3);
        } else {
            window.set_trash_warning_short("".into());
            window.set_trash_warning_full("".into());
            window.set_trash_warning_open(false);
        }
        window.set_trash_open(true);
        window.set_trash_open_count(i32::try_from(total).unwrap_or(i32::MAX));
        window.set_trash_directory_count(i32::try_from(directory_count).unwrap_or(i32::MAX));
        window.set_trash_open_title(name.into());
        window.set_trash_open_detail(detail.into());
        window.set_trash_open_path(location.into());
        window.set_trash_has_more(total > visible.len());

        // 折叠段的行不参与「全选 / 已选」计数，避免底部条显示看不见的选中项。
        let open_visible: Vec<&TrashView> = visible
            .iter()
            .copied()
            .filter(|entry| !mobile || !state.trash_collapsed.contains(&trash_section(entry, now)))
            .collect();
        let selectable_count = open_visible
            .iter()
            .filter(|entry| entry.state.is_restorable())
            .count();
        let selected_count = open_visible
            .iter()
            .filter(|entry| {
                entry.state.is_restorable() && state.trash_selection.contains(&entry.trash_id)
            })
            .count();
        window.set_trash_selectable_count(i32::try_from(selectable_count).unwrap_or(i32::MAX));
        window.set_trash_selected_count(i32::try_from(selected_count).unwrap_or(i32::MAX));
        window.set_trash_all_selected(selectable_count > 0 && selected_count == selectable_count);
        window.set_trash_partial_selected(
            selectable_count > 0 && selected_count > 0 && selected_count < selectable_count,
        );
        if selected_count == 0 {
            window.set_trash_selection_mode(false);
            // 选择条从布局中移除后不会再有 height 变更，显式归零供布局回归使用。
            window.set_trash_selection_bar_height(0.0);
        }
        if mobile {
            models.trash.set_vec(trash_mobile_rows(
                &visible,
                &state.trash_selection,
                now,
                &prefix,
                &state.trash_collapsed,
                section_counts,
            ));
        } else {
            models.trash.set_vec(trash_entry_rows(
                &visible,
                &state.trash_selection,
                now,
                &prefix,
            ));
        }
        models.trash_groups.set_vec(Vec::new());
    } else {
        window.set_trash_open(false);
        window.set_trash_open_count(0);
        window.set_trash_directory_count(0);
        window.set_trash_partial_selected(false);
        window.set_trash_selection_mode(false);
        let (groups, has_more) = trash_group_rows(
            &state.trash,
            &state.trash_filter,
            now,
            state.trash_group_visible,
        );
        window.set_trash_groups_has_more(has_more);
        models.trash_groups.set_vec(groups);
        models.trash.set_vec(Vec::new());
        window.set_trash_selected_count(0);
        window.set_trash_selectable_count(0);
        window.set_trash_all_selected(false);
        window.set_trash_selection_bar_height(0.0);
        window.set_trash_open_path("".into());
        // 总览同样给出临期汇总，移动端提示条在目录级也能直接筛选。
        let expired = state.trash.iter().filter(|e| e.expires_at <= now).count();
        let expiring = state
            .trash
            .iter()
            .filter(|e| e.expires_at > now && e.expires_at <= now + 7 * 86_400_000)
            .count();
        if expired > 0 || expiring > 0 {
            let mut full = String::new();
            if expiring > 0 {
                full.push_str(&t!("Expiring within 7 days: {expiring}", expiring));
            }
            if expired > 0 {
                if !full.is_empty() {
                    full.push('；');
                }
                full.push_str(&t!("Expired items: {expired}", expired));
            }
            window.set_trash_warning_short(
                match (expiring, expired) {
                    (0, expired) => t!("{expired} expired", expired),
                    (expiring, 0) => t!("{expiring} expiring", expiring),
                    (expiring, expired) => {
                        t!("{expiring} expiring · {expired} expired", expiring, expired)
                    }
                }
                .into(),
            );
            window.set_trash_warning_full(full.into());
            window.set_trash_warning_tone(3);
        } else {
            window.set_trash_warning_short("".into());
            window.set_trash_warning_full("".into());
        }
        window.set_trash_warning_open(false);
    }
}

/// 把当前可见但尚未校验的条目排进队列；真正的命令发送在 [`pump_trash_classification`]。
fn queue_visible_trash_classification(state: &mut UiState) {
    let now = now_ms();
    let missing: Vec<i64> = trash_candidate_entries(state, now)
        .into_iter()
        .filter(|entry| entry.state == TrashStateView::Unknown)
        .map(|entry| entry.trash_id)
        .filter(|trash_id| {
            !state.trash_classify_pending.contains(trash_id)
                && !state.trash_classify_queue.contains(trash_id)
        })
        .collect();
    state.trash_classify_queue.extend(missing);
}

/// 回收站目录内返回总览：页头「返回」与返回栈共用同一份实现。
fn trash_back(window: &MainWindow, state: &Rc<RefCell<UiState>>, models: &Models) {
    let mut st = state.borrow_mut();
    st.trash_open = None;
    st.trash_selection.clear();
    window.set_trash_warning_open(false);
    window.set_trash_search_open(false);
    window.set_trash_menu_open(false);
    window.set_trash_selection_mode(false);
    window.set_trash_detail_id("".into());
    clear_trash_confirm(window, &mut st, models);
    refresh_trash_view(window, &st, models);
}

/// 发送排队的校验命令；界面定时器与需要即时反馈的回调都会调用。
fn pump_trash_classification(host: &Rc<RefCell<HostHandle>>, state: &mut UiState) {
    if state.trash_classify_queue.is_empty() {
        return;
    }
    let ids = std::mem::take(&mut state.trash_classify_queue);
    state.trash_classify_pending.extend(ids.iter().copied());
    if !host
        .borrow()
        .send(HostCommand::TrashClassify { trash_ids: ids })
    {
        state.trash_classify_pending.clear();
    }
}

fn toggle_trash_selection(window: &MainWindow, state: &mut UiState, models: &Models, id: &str) {
    let Ok(trash_id) = id.parse::<i64>() else {
        return;
    };
    let now = now_ms();
    if !trash_visible_entries(state, now).iter().any(|entry| {
        entry.trash_id == trash_id
            && entry.state.is_restorable()
            && trash_section_open(window, state, entry, now)
    }) {
        return;
    }
    if !state.trash_selection.remove(&trash_id) {
        state.trash_selection.insert(trash_id);
    }
    refresh_trash_view(window, state, models);
}

fn select_all_trash(window: &MainWindow, state: &mut UiState, models: &Models) {
    let now = now_ms();
    let selectable: Vec<i64> = trash_visible_entries(state, now)
        .iter()
        .filter(|entry| entry.state.is_restorable())
        .filter(|entry| trash_section_open(window, state, entry, now))
        .map(|entry| entry.trash_id)
        .collect();
    let all_selected = !selectable.is_empty()
        && selectable
            .iter()
            .all(|id| state.trash_selection.contains(id));
    if all_selected {
        state.trash_selection.clear();
    } else {
        state.trash_selection.extend(selectable);
    }
    refresh_trash_view(window, state, models);
}

/// 批量恢复时折叠同一目录内被祖先覆盖的后代：恢复目录已经会带回整棵子树。
fn trash_restore_ids(entries: &[TrashView], selection: &HashSet<i64>) -> Vec<i64> {
    let mut selected: Vec<&TrashView> = entries
        .iter()
        .filter(|entry| entry.state.is_restorable() && selection.contains(&entry.trash_id))
        .collect();
    selected.sort_by(|left, right| {
        left.original
            .components()
            .count()
            .cmp(&right.original.components().count())
            .then_with(|| left.original.cmp(&right.original))
    });
    let mut kept: Vec<&TrashView> = Vec::new();
    for entry in selected {
        if kept.iter().any(|ancestor| {
            ancestor.directory_id == entry.directory_id
                && entry.original.starts_with(&ancestor.original)
        }) {
            continue;
        }
        kept.push(entry);
    }
    kept.iter().map(|entry| entry.trash_id).collect()
}

/// 恢复预览：提交 ID（已折叠祖先）与逐行明细；跳过项只在选中行已不再可恢复时出现。
fn trash_restore_plan(state: &UiState) -> (Vec<i64>, Vec<TrashRestoreRow>, usize) {
    let restore_ids = trash_restore_ids(&state.trash, &state.trash_selection);
    let restore_entries: Vec<&TrashView> = restore_ids
        .iter()
        .filter_map(|trash_id| state.trash.iter().find(|entry| entry.trash_id == *trash_id))
        .collect();
    let mut rows: Vec<TrashRestoreRow> = restore_entries
        .iter()
        .map(|entry| TrashRestoreRow {
            title: entry.original.display().to_string().into(),
            detail: t!("To restore · {}", trash_entry_meta(entry)).into(),
            skip: false,
        })
        .collect();
    let mut skipped = 0;
    for entry in &state.trash {
        if !state.trash_selection.contains(&entry.trash_id) || entry.state.is_restorable() {
            continue;
        }
        // 已被选中的父目录覆盖的后代随目录恢复，不再单列为跳过。
        if restore_entries.iter().any(|ancestor| {
            ancestor.directory_id == entry.directory_id
                && entry.original.starts_with(&ancestor.original)
        }) {
            continue;
        }
        let reason = match entry.state {
            TrashStateView::TargetOccupied => t!("Target exists"),
            TrashStateView::Missing => t!("Copy missing"),
            TrashStateView::Expired => t!("Expired"),
            TrashStateView::Unknown => t!("Status not checked"),
            TrashStateView::Restorable => continue,
        };
        skipped += 1;
        rows.push(TrashRestoreRow {
            title: entry.original.display().to_string().into(),
            detail: t!("Skip · {reason}", reason).into(),
            skip: true,
        });
    }
    (restore_ids, rows, skipped)
}

/// 关闭彻底删除 / 清空确认框并复位文案，避免下一次打开残留上一次的范围。
fn clear_trash_delete(window: &MainWindow, state: &mut UiState) {
    state.trash_delete_ids.clear();
    state.trash_empty_scope = None;
    window.set_trash_delete_open(false);
    window.set_trash_delete_count(0);
    window.set_trash_delete_title(t!("Delete trash items?").into());
    window.set_trash_delete_name("".into());
    window.set_trash_delete_path("".into());
    window.set_trash_delete_countdown("".into());
    window.set_trash_delete_expired(false);
    window.set_trash_delete_scope("".into());
    window.set_trash_delete_size("".into());
}

/// 打开「清空回收站 / 清空本目录」确认框。
///
/// 条数取界面当前快照中的全部条目，不受时间 / 状态 / 搜索筛选影响：清空的
/// 是范围本身。实际删除由宿主按执行时的全量行重新查询，界面分页不参与范围。
fn open_trash_empty(window: &MainWindow, state: &mut UiState, scope: TrashEmptyScope) {
    let entries: Vec<&TrashView> = state
        .trash
        .iter()
        .filter(|entry| match scope {
            TrashEmptyScope::All => true,
            TrashEmptyScope::Directory(directory_id) => entry.directory_id == directory_id,
        })
        .collect();
    let count = match scope {
        // 列表尚未加载时，待恢复计数仍是可用的下界；目录作用域没有这个来源。
        TrashEmptyScope::All => entries.len().max(state.trash_pending),
        TrashEmptyScope::Directory(_) => entries.len(),
    };
    if count == 0 {
        show_toast(window, state, t!("Trash is now empty"), false);
        return;
    }
    let loaded = entries.len();
    let size: u64 = entries.iter().map(|entry| entry.size).sum();
    let (title, label) = match scope {
        TrashEmptyScope::All => (t!("Empty trash?"), t!("All folders")),
        TrashEmptyScope::Directory(directory_id) => {
            let name = state
                .trash
                .iter()
                .find(|entry| entry.directory_id == directory_id)
                .map(|entry| entry.directory_name.clone())
                .unwrap_or_else(|| t!("Folder {directory_id}", directory_id));
            (t!("Empty this folder?"), name)
        }
    };
    let single = entries
        .first()
        .map(|entry| (trash_entry_name(entry), trash_entry_full_path(entry)));
    clear_trash_delete(window, state);
    state.trash_empty_scope = Some(scope);
    window.set_trash_delete_title(title.into());
    window.set_trash_delete_scope(label.into());
    window.set_trash_delete_count(i32::try_from(count).unwrap_or(i32::MAX));
    if loaded == count {
        window.set_trash_delete_size(format_bytes(size).into());
    }
    if count == 1
        && let Some((name, path)) = single
    {
        window.set_trash_delete_name(name.into());
        window.set_trash_delete_path(path.into());
    }
    window.set_trash_delete_open(true);
}

/// 执行确认后的彻底删除：清空范围发 `TrashEmpty`，勾选删除发 `TrashDelete`。
fn confirm_trash_delete(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
) {
    let empty_scope = state.trash_empty_scope.take();
    let trash_ids = std::mem::take(&mut state.trash_delete_ids);
    clear_trash_delete(window, state);
    let (command, message) = match empty_scope {
        Some(TrashEmptyScope::All) => (
            HostCommand::TrashEmpty { directory_id: None },
            t!("Emptying trash…"),
        ),
        Some(TrashEmptyScope::Directory(directory_id)) => (
            HostCommand::TrashEmpty {
                directory_id: Some(directory_id),
            },
            t!("Emptying this folder…"),
        ),
        None if !trash_ids.is_empty() => (
            HostCommand::TrashDelete { trash_ids },
            t!("Deleting trash items…"),
        ),
        None => return,
    };
    if host.borrow().send(command) {
        state.trash_selection.clear();
        window.set_trash_selection_mode(false);
        refresh_trash_view(window, state, models);
        window.set_status_kind(0);
        window.set_status_error(false);
        window.set_status(message.into());
    } else {
        window.set_status(t!("Host stopped; cannot delete").into());
        window.set_status_error(true);
    }
}

/// 关闭恢复确认并清空预览，避免下一次打开残留上一次的 ID / 行。
fn clear_trash_confirm(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.trash_confirm_ids.clear();
    models.trash_confirm_items.set_vec(Vec::new());
    window.set_trash_confirm_count(0);
    window.set_trash_confirm_skipped(0);
    window.set_trash_confirm_open(false);
}

fn open_trash_restore_dialog(window: &MainWindow, state: &mut UiState, models: &Models) {
    if !window.get_mapping_actions_enabled() {
        return;
    }
    let (restore_ids, rows, skipped) = trash_restore_plan(state);
    if restore_ids.is_empty() {
        return;
    }
    let count = restore_ids.len();
    state.trash_confirm_ids = restore_ids;
    window.set_trash_confirm_count(i32::try_from(count).unwrap_or(i32::MAX));
    window.set_trash_confirm_skipped(i32::try_from(skipped).unwrap_or(i32::MAX));
    models.trash_confirm_items.set_vec(rows);
    window.set_trash_confirm_open(true);
}

fn confirm_restore_trash(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
) {
    window.set_trash_confirm_open(false);
    let trash_ids = std::mem::take(&mut state.trash_confirm_ids);
    let count = trash_ids.len();
    models.trash_confirm_items.set_vec(Vec::new());
    if trash_ids.is_empty() {
        return;
    }
    if host.borrow().send(HostCommand::TrashRestore { trash_ids }) {
        state.trash_selection.clear();
        refresh_trash_view(window, state, models);
        window.set_status_kind(0);
        window.set_status_error(false);
        window.set_status(
            if count == 1 {
                t!("Restoring trash items…")
            } else {
                t!("Restoring trash items: {count}…", count)
            }
            .into(),
        );
    } else {
        window.set_status(t!("Host stopped; cannot restore").into());
        window.set_status_error(true);
    }
}

/// 用户主动离开预演：释放同步方向租约并清空视图。
fn close_preview(
    window: &MainWindow,
    state: &mut UiState,
    host: &Rc<RefCell<HostHandle>>,
    models: &Models,
) {
    if state.preview.is_some() && !state.syncing {
        let _ = host.borrow().send(HostCommand::SyncCancel);
    }
    clear_preview(window, state, models);
}

/// 退出设备详情回到设备列表：清空选中设备与预演视图。
///
/// 返回是否需要向宿主发送 `SyncCancel`（详情页仍持有预演 / 同步方向租约时）。
/// 详情页的返回按钮与「再次点击设备导航项」共用这一份实现；调用方负责先拦下
/// 同步 / 预演进行中的操作。
fn leave_device_detail(window: &MainWindow, state: &mut UiState, models: &Models) -> bool {
    let needs_cancel = state.preview.is_some();
    clear_preview(window, state, models);
    clear_remote(window, state, models);
    state.selected = None;
    state.selected_device = None;
    state.selected_directory = None;
    window.set_tech_open(false);
    refresh_views(window, state, models);
    needs_cancel
}

/// `leave_device_detail` 的回调包装：需要时向宿主释放预演租约。
fn leave_device_detail_with_host(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &Rc<RefCell<UiState>>,
    models: &Models,
) {
    let mut st = state.borrow_mut();
    let _ = host
        .borrow()
        .send(HostCommand::SetDetailPeer { peer: None });
    if leave_device_detail(window, &mut st, models) {
        let _ = host.borrow().send(HostCommand::SyncCancel);
    }
}

/// 切换页签：导航点击与返回栈共用同一份实现。
///
/// 同步 / 预演进行中不切页（返回栈会跳过这一层，由末级弹退出确认）。
fn switch_tab(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &Rc<RefCell<UiState>>,
    models: &Models,
    index: i32,
) {
    if !(0..=3).contains(&index) {
        return;
    }
    if state.borrow().syncing || state.borrow().previewing || state.borrow().transfer_active {
        clear_toast(window, &mut state.borrow_mut());
        window.set_status_kind(2);
        window.set_status(
            t!("Sync or checking is in progress; switch pages after it finishes.").into(),
        );
        return;
    }
    // 再次点击当前页：回到该页根视图（设备页即设备列表），不重建会话状态。
    if nav_pops_to_root(window, &state.borrow(), index) {
        leave_device_detail_with_host(window, host, state, models);
        return;
    }
    window.set_tab(index);
    // 离开回收站页签：回到目录总览并清空选择，避免下次进入停在旧分组。
    if index != 3 {
        let mut st = state.borrow_mut();
        st.trash_open = None;
        st.trash_selection.clear();
        clear_trash_confirm(window, &mut st, models);
        clear_trash_delete(window, &mut st);
        window.set_trash_filter_open(false);
        window.set_trash_search_open(false);
        window.set_trash_menu_open(false);
        window.set_trash_selection_mode(false);
        window.set_trash_open_count(0);
        window.set_trash_partial_selected(false);
        window.set_trash_detail_id("".into());
    }
    // 详情页只在设备页签可见：离开时通知宿主停止即时刷新，回来时恢复。
    if index != 0 {
        let _ = host
            .borrow()
            .send(HostCommand::SetDetailPeer { peer: None });
    } else if let Some(peer) = state.borrow().selected_device {
        let _ = host
            .borrow()
            .send(HostCommand::SetDetailPeer { peer: Some(peer) });
    }
    // 预演属于设备详情（页签 0）；离开该页签即释放预演 / 同步方向租约。
    if index != 0 {
        let mut st = state.borrow_mut();
        close_preview(window, &mut st, host, models);
        window.set_conflict_dialog_open(false);
        window.set_delete_dialog_open(false);
    }
    if index == 3 && window.get_mapping_actions_enabled() {
        request_trash(window, host, &mut state.borrow_mut(), models, false);
    }
}

/// 导航项被点击时是否应当回到当前页根视图：再次点击设备页且正处于设备详情。
fn nav_pops_to_root(window: &MainWindow, state: &UiState, index: i32) -> bool {
    index == 0 && window.get_tab() == 0 && state.selected_device.is_some()
}

/// 预演请求已发出、结果尚未到达：清空旧结果，避免误执行上一轮。
fn create_preview_placeholder(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.preview = None;
    state.summary_view = None;
    state.preview_filter = 0;
    models.preview.set_vec(Vec::new());
    models.preview_filters.set_vec(Vec::new());
    models.summary_stats.set_vec(Vec::new());
    window.set_preview_open(false);
    window.set_preview_filter(0);
    window.set_preview_total("".into());
    window.set_preview_same("".into());
    window.set_preview_warning("".into());
    window.set_can_execute(false);
    window.set_can_execute_reason("".into());
    window.set_summary_open(false);
    window.set_summary_text("".into());
    window.set_summary_title("".into());
    window.set_summary_subtitle("".into());
    window.set_progress(0.0);
    window.set_progress_label("".into());
    window.set_progress_count("".into());
    window.set_progress_bytes("".into());
    window.set_progress_speed("".into());
    window.set_progress_eta("".into());
    window.set_previewing(true);
}

/// 标签尺寸与 `main.slint` 的 `FilterChip` 保持一致：高 28px、间距 6px，
/// 两段式结构（内容 + ×）固定占位 39px；每个 chip 按名称内容自适应宽度。
const NAME_FILTER_CHIP_HEIGHT: f32 = 28.0;
const NAME_FILTER_CHIP_GAP: f32 = 6.0;
const NAME_FILTER_CHIP_CHROME: f32 = 39.0;
const NAME_FILTER_CHIP_MIN_WIDTH: f32 = 52.0;
const NAME_FILTER_CHIP_MAX_WIDTH: f32 = 220.0;
/// 末尾虚线幽灵 chip 的固定宽度（与 `main.slint` 的 `AddFilterChip` 一致）。
const NAME_FILTER_ADD_WIDTH: f32 = 80.0;
const NAME_FILTER_INPUT_MIN_WIDTH: f32 = 96.0;
const NAME_FILTER_INPUT_MAX_WIDTH: f32 = 240.0;
const NAME_FILTER_INPUT_CHROME: f32 = 28.0;
/// 折叠时默认最多显示的行数。
const NAME_FILTER_MAX_LINES: usize = 3;

/// 估算标签文本宽度（12px 字体，略偏保守，避免正常名称被提前截断）。
fn name_filter_text_width(name: &str) -> f32 {
    name.chars()
        .map(|ch| {
            if ch.is_ascii() {
                if matches!(ch, 'M' | 'W') {
                    11.2
                } else if matches!(ch, 'm' | 'w' | '@' | '%') {
                    9.6
                } else if ch.is_ascii_uppercase() {
                    8.2
                } else if matches!(
                    ch,
                    'i' | 'l' | 'I' | '1' | 't' | 'f' | 'j' | 'r' | '.' | ',' | ':' | ';' | '!'
                ) {
                    3.8
                } else if ch.is_ascii_whitespace() {
                    3.6
                } else if ch.is_ascii_digit() {
                    6.8
                } else if ch.is_ascii_lowercase() {
                    6.2
                } else {
                    6.0
                }
            } else {
                14.0
            }
        })
        .sum()
}

fn name_filter_chip_width(name: &str) -> f32 {
    (name_filter_text_width(name) + NAME_FILTER_CHIP_CHROME)
        .clamp(NAME_FILTER_CHIP_MIN_WIDTH, NAME_FILTER_CHIP_MAX_WIDTH)
}

fn name_filter_input_width(text: &str) -> f32 {
    (name_filter_text_width(text) + NAME_FILTER_INPUT_CHROME)
        .clamp(NAME_FILTER_INPUT_MIN_WIDTH, NAME_FILTER_INPUT_MAX_WIDTH)
}

fn sanitize_filter_width(available_width: f32) -> f32 {
    if available_width.is_finite() && available_width > 1.0 {
        available_width
    } else {
        720.0
    }
}

fn name_filter_wrapped_lines(widths: impl IntoIterator<Item = f32>, available: f32) -> usize {
    let available = sanitize_filter_width(available);
    let mut lines = 0_usize;
    let mut used = 0.0_f32;
    for width in widths {
        let width = width.min(available);
        if lines == 0 {
            lines = 1;
            used = width;
            continue;
        }
        if used + NAME_FILTER_CHIP_GAP + width > available {
            lines += 1;
            used = width;
        } else {
            used += NAME_FILTER_CHIP_GAP + width;
        }
    }
    lines.max(1)
}

#[derive(Debug, Clone, PartialEq)]
struct NameFilterMetrics {
    widths: Vec<f32>,
    visible: usize,
    overflow: usize,
    total_lines: usize,
    collapsed_lines: usize,
}

/// 按内容宽度把名称与末尾添加/输入 chip 排成流；折叠最多 3 行并保留末尾槽位。
fn name_filter_metrics(
    names: &[String],
    add_width: f32,
    available_width: f32,
) -> NameFilterMetrics {
    let available = sanitize_filter_width(available_width);
    let widths: Vec<f32> = names
        .iter()
        .map(|name| name_filter_chip_width(name))
        .collect();
    let total_lines = name_filter_wrapped_lines(
        widths.iter().copied().chain(std::iter::once(add_width)),
        available,
    );
    let mut visible = names.len();
    let mut overflow = 0_usize;
    let mut collapsed_lines = total_lines;
    if total_lines > NAME_FILTER_MAX_LINES {
        visible = 0;
        collapsed_lines = 0;
        for count in 0..=names.len() {
            let lines = name_filter_wrapped_lines(
                widths[..count]
                    .iter()
                    .copied()
                    .chain(std::iter::once(add_width)),
                available,
            );
            if lines <= NAME_FILTER_MAX_LINES {
                visible = count;
                collapsed_lines = lines;
            } else {
                break;
            }
        }
        overflow = names.len() - visible;
    }
    NameFilterMetrics {
        widths,
        visible,
        overflow,
        total_lines,
        collapsed_lines,
    }
}

fn name_filter_flow_height(lines: usize) -> f32 {
    if lines == 0 {
        return 0.0;
    }
    #[allow(clippy::cast_precision_loss)]
    let lines = lines as f32;
    lines * NAME_FILTER_CHIP_HEIGHT + (lines - 1.0) * NAME_FILTER_CHIP_GAP
}

fn name_filter_effective_width(window: &MainWindow) -> f32 {
    let measured = window.get_name_filter_width();
    if measured.is_finite() && measured > 1.0 {
        return measured;
    }
    // 未切到本机页或尚未完成布局时给稳定回退值；卡片宽度上报后由定时器重算。
    if window.get_mobile() {
        304.0
    } else if window.get_narrow() {
        520.0
    } else {
        720.0
    }
}

/// 在默认 3 行折叠与全量展开之间切换；不发送宿主命令。
fn toggle_name_filters(window: &MainWindow, state: &mut UiState, models: &Models) {
    if state.name_filters.is_empty() {
        return;
    }
    state.name_filters_expanded = !state.name_filters_expanded;
    refresh_name_filter_chips(window, state, models);
}

/// 按当前卡片宽度与展开状态刷新可见标签模型、溢出数与展开标记。
fn refresh_name_filter_chips(window: &MainWindow, state: &UiState, models: &Models) {
    let width = name_filter_effective_width(window);
    let editing = window.get_name_filter_editing();
    let input_width = name_filter_input_width(window.get_name_filter_input().as_str());
    window.set_name_filter_input_width(input_width);
    let add_width = if editing {
        input_width
    } else {
        NAME_FILTER_ADD_WIDTH
    };
    let metrics = name_filter_metrics(&state.name_filters, add_width, width);
    let shown = if state.name_filters_expanded {
        state.name_filters.len()
    } else {
        metrics.visible
    };
    let lines = if state.name_filters_expanded {
        metrics.total_lines
    } else {
        metrics.collapsed_lines
    };
    models.name_filter_chips.set_vec(
        state
            .name_filters
            .iter()
            .zip(&metrics.widths)
            .take(shown)
            .map(|(name, width)| NameFilterRow {
                name: name.clone().into(),
                width: *width,
            })
            .collect::<Vec<_>>(),
    );
    window.set_name_filters_expanded(state.name_filters_expanded);
    window.set_name_filters_overflow(i32::try_from(metrics.overflow).unwrap_or(i32::MAX));
    window.set_name_filters_flow_height(name_filter_flow_height(lines));
}

/// 刷新所有由宿主事件派生的视图：设备列表、设备详情、公开目录、映射与回收站。
/// 应用语言偏好并重建所有由 Rust 生成的界面文案；Slint 的 `@tr` 由
/// `select_bundled_translation` 自动刷新绑定。
fn apply_ui_locale(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
    preference: LocalePreference,
) {
    state.locale_preference = preference;
    let locale = i18n::resolve(preference, localsync_platform::system_locale().as_deref());
    i18n::set_locale(locale);
    if let Err(error) = i18n::apply_slint_locale() {
        eprintln!("[localsync-ui] 加载界面翻译失败：{error}");
    }
    window.set_language_index(preference.index());
    sync_app_version(window);
    sync_storage_permission(window);
    sync_notification_permission(window);
    refresh_views(window, state, models);
    refresh_remote_view(window, state, models);
    refresh_rule_editor_view(window, state, models);
    if let Some(preview) = &state.preview {
        let title = preview_title(&preview.view, &state.mappings, &state.trusted);
        window.set_preview_title(title.into());
        window.set_preview_mode(mode_label(preview.view.mode).into());
        window.set_preview_mirror(preview.view.mode == SyncMode::Strict);
        if window.get_preview_open() {
            refresh_preview_state(window, state, models);
        }
    }
    if window.get_summary_open()
        && let Some(summary) = &state.summary_view
    {
        window.set_summary_text(summary_text(summary).into());
        models.summary_stats.set_vec(summary_stats(summary));
        window.set_summary_title(
            match summary.terminal {
                SyncTerminalView::Cancelled => t!("Sync stopped"),
                _ => t!("Sync complete · {}", terminal_label(summary.terminal)),
            }
            .into(),
        );
        window.set_summary_subtitle(summary_subtitle(summary).into());
    }
    if state.syncing {
        window.set_status(t!("Syncing…").into());
    } else if state.previewing {
        window.set_status(t!("Checking for changes…").into());
    } else {
        window.set_status_kind(0);
        window.set_status_error(false);
        window.set_status(default_status(state).into());
    }
}

fn refresh_views(window: &MainWindow, state: &UiState, models: &Models) {
    models.trusted.set_vec(trusted_rows(state, now_ms()));
    models.trusted_names.set_vec(
        state
            .trusted
            .iter()
            .map(|device| SharedString::from(device.name.clone()))
            .collect::<Vec<_>>(),
    );
    let pending_prefixes: HashSet<String> = state
        .pair_requests
        .iter()
        .map(|request| hex_bytes(&request.peer.as_bytes()[..8]))
        .collect();
    models
        .pair_requests
        .set_vec(pair_request_rows(&state.pair_requests));
    window.set_pair_request_count(i32::try_from(state.pair_requests.len()).unwrap_or(i32::MAX));
    models
        .peers
        .set_vec(peer_rows(&state.peers, &state.trusted, &pending_prefixes));
    window.set_nearby_count(i32::try_from(state.peers.len()).unwrap_or(i32::MAX));
    refresh_device_header(window, state);
    refresh_mapping_models(window, state, models);
    refresh_directories(window, state, models);
    refresh_directory_options(window, state, models);
    models.name_filters.set_vec(
        state
            .name_filters
            .iter()
            .map(|name| NameFilterRow {
                name: name.clone().into(),
                width: name_filter_chip_width(name),
            })
            .collect::<Vec<_>>(),
    );
    refresh_name_filter_chips(window, state, models);
    refresh_trash_view(window, state, models);
    window.set_mapping_count(
        i32::try_from(
            state
                .mappings
                .iter()
                .filter(|mapping| !mapping.created_locally)
                .count(),
        )
        .unwrap_or(i32::MAX),
    );
    update_selected(window, state);
    refresh_can_execute(window, state);
}

/// 设备详情的头部信息：已连接、已发现、离线是三个不同状态。
fn refresh_device_header(window: &MainWindow, state: &UiState) {
    let Some(peer) = state.selected_device else {
        clear_device_header(window);
        return;
    };
    let connected = state.connected_peer == Some(peer);
    let record = state.trusted.iter().find(|device| device.device_id == peer);
    let prefix = hex_bytes(&peer.as_bytes()[..8]);
    let discovered = state
        .peers
        .iter()
        .find(|view| hex_bytes(&view.device_id_prefix) == prefix);
    let online = connected || discovered.is_some();
    let title = if connected {
        state
            .connected_name
            .clone()
            .unwrap_or_else(|| peer_label(peer, &state.trusted))
    } else {
        peer_label(peer, &state.trusted)
    };
    let last_addr = record
        .and_then(|device| device.last_addr.clone())
        .or_else(|| discovered.and_then(|view| view.addresses.first().map(ToString::to_string)));
    let addr = if connected {
        state.connected_addr.clone().unwrap_or_default()
    } else if let Some(view) = discovered {
        view.addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("  ")
    } else {
        last_addr.clone().map_or_else(
            || t!("No available address"),
            |addr| t!("Last address: {addr}", addr),
        )
    };
    let mapping_count = state
        .mappings
        .iter()
        .filter(|mapping| mapping.peer == peer && !mapping.created_locally)
        .count();
    window.set_selected_device(peer.to_hex().into());
    window.set_peer_title(title.into());
    window.set_peer_id(short_hex(&peer.to_hex()).into());
    window.set_peer_id_full(peer.to_hex().into());
    window.set_peer_addr(addr.into());
    window.set_peer_online(online);
    window.set_peer_connected(connected);
    window.set_peer_prefix(prefix.into());
    window.set_peer_last_addr(last_addr.unwrap_or_default().into());
    window.set_peer_outbound(state.outbound && connected);
    window.set_peer_file_transfer(connected && state.file_transfer_capable);
    window.set_peer_mapping_count(i32::try_from(mapping_count).unwrap_or(i32::MAX));
}

fn clear_device_header(window: &MainWindow) {
    window.set_selected_device("".into());
    window.set_peer_title("".into());
    window.set_peer_id("".into());
    window.set_peer_id_full("".into());
    window.set_peer_addr("".into());
    window.set_peer_online(false);
    window.set_peer_connected(false);
    window.set_peer_prefix("".into());
    window.set_peer_last_addr("".into());
    window.set_peer_outbound(false);
    window.set_peer_file_transfer(false);
    window.set_peer_mapping_count(0);
}

/// 设备详情左侧的目录映射列表；按当前选中设备过滤。
fn refresh_mapping_models(_window: &MainWindow, state: &UiState, models: &Models) {
    let rows = state.selected_device.map_or_else(Vec::new, |peer| {
        device_mapping_rows(&state.mappings, peer, state.selected)
    });
    models.mappings.set_vec(rows);
}

/// 本机页的「我的目录」：本地设置，不对应具体连接或目标设备。
fn refresh_directories(_window: &MainWindow, state: &UiState, models: &Models) {
    models
        .directories
        .set_vec(directory_rows(&state.directories, state.selected_directory));
}

/// 设备详情选择本机目录：只列“我的目录”，并标明不可用项。
fn refresh_directory_options(window: &MainWindow, state: &UiState, models: &Models) {
    let current = state.selected.and_then(|id| {
        state
            .mappings
            .iter()
            .find(|mapping| mapping.mapping_id == id)
    });
    let current_root = window.get_mapping_root();
    models.directory_options.set_vec(directory_option_rows(
        &state.directories,
        &state.mappings,
        current,
        current_root.as_str(),
    ));
}

/// 手机端返回目录列表：清空详情选择，不发送宿主命令。
fn clear_mapping_selection(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.selected = None;
    state.selected_directory = None;
    clear_remote(window, state, models);
    clear_selected(window);
    refresh_mapping_models(window, state, models);
    refresh_directories(window, state, models);
    refresh_directory_options(window, state, models);
    refresh_can_execute(window, state);
}

fn clear_selected(window: &MainWindow) {
    window.set_selected_mapping("".into());
    window.set_selected_title("".into());
    window.set_selected_role("".into());
    window.set_selected_root("".into());
    window.set_selected_meta("".into());
    window.set_selected_tech("".into());
    window.set_selected_state("".into());
    window.set_selected_needs_root(false);
    window.set_selected_ready(false);
    window.set_selected_created(false);
    window.set_selected_revoked(false);
    window.set_selected_can_preview(false);
    window.set_selected_ignored_count(0);
}

fn update_selected(window: &MainWindow, state: &UiState) {
    if state.selected.is_none()
        && let Some(directory) = state.selected_directory.and_then(|directory_id| {
            state
                .directories
                .iter()
                .find(|directory| directory.directory_id == directory_id)
        })
    {
        clear_selected(window);
        window.set_selected_title(directory_title(directory).into());
        window.set_selected_role(directory_role(directory).into());
        window.set_selected_root(directory.root.display().to_string().into());
        window.set_selected_meta(directory_meta(directory).into());
        window.set_selected_tech(directory_tech(directory).into());
        window.set_selected_state(directory_state_label(directory).to_owned().into());
        window.set_selected_needs_root(false);
        window.set_selected_ready(false);
        window.set_selected_created(false);
        window.set_selected_revoked(directory.paused);
        window.set_selected_can_preview(false);
        window.set_selected_ignored_count(0);
        return;
    }

    let Some(mapping) = state.selected.and_then(|id| {
        state
            .mappings
            .iter()
            .find(|mapping| mapping.mapping_id == id)
    }) else {
        clear_selected(window);
        return;
    };
    window.set_selected_mapping(mapping.mapping_id.to_hex().into());
    window.set_selected_title(mapping_folder(mapping).into());
    window.set_selected_role(mapping_role(mapping).into());
    window.set_selected_root(
        mapping
            .root
            .as_ref()
            .map_or_else(
                || t!("No local folder selected"),
                |root| root.display().to_string(),
            )
            .into(),
    );
    window.set_selected_meta(mapping_meta(mapping).into());
    window.set_selected_tech(mapping_tech(mapping).into());
    window.set_selected_state(state_label(mapping).into());
    window.set_selected_needs_root(!mapping.accepted);
    window.set_selected_ready(mapping.accepted && !mapping.grant_revoked);
    window.set_selected_created(mapping.created_locally);
    window.set_selected_revoked(mapping.grant_revoked);
    let can_preview_now = can_preview(state, mapping);
    window.set_selected_can_preview(can_preview_now);
    window
        .set_selected_ignored_count(i32::try_from(mapping.ignored_paths.len()).unwrap_or(i32::MAX));
}

fn refresh_can_execute(window: &MainWindow, state: &UiState) {
    let executable = can_execute(state);
    window.set_can_execute(executable);
    window.set_can_execute_reason(
        if executable {
            String::new()
        } else if state.syncing {
            t!("Sync is in progress.")
        } else if state
            .conflicts
            .iter()
            .any(|conflict| conflict.choice.is_none())
        {
            t!("Some conflicts are unresolved.")
        } else if state
            .preview
            .as_ref()
            .is_some_and(|preview| preview.executed)
        {
            t!("Check for changes again.")
        } else if state.connected_peer.is_none() {
            t!("Device is not connected.")
        } else {
            t!("Cannot run sync right now.")
        }
        .into(),
    );
}

/// 预演结果可执行：冲突已全部选择、映射仍有效、会话仍连着同一设备。
/// G3 删除确认不在这里拦截，由执行前的删除确认对话框负责。
fn can_execute(state: &UiState) -> bool {
    state.preview.as_ref().is_some_and(|preview| {
        !preview.executed
            && !state.syncing
            && state
                .conflicts
                .iter()
                .all(|conflict| conflict.choice.is_some())
            && state.mappings.iter().any(|mapping| {
                mapping.mapping_id == preview.view.mapping_id
                    && mapping.accepted
                    && !mapping.grant_revoked
                    && state.connected_peer == Some(mapping.peer)
            })
    })
}

/// 发送执行命令：逐路径冲突选择 + 预演快照由宿主消费。
fn execute_with_choices(
    window: &MainWindow,
    state: &mut UiState,
    host: &Rc<RefCell<HostHandle>>,
    models: &Models,
) -> bool {
    if !can_execute(state) {
        window.set_status(t!("Cannot sync now; check the connection and conflict choices.").into());
        window.set_status_error(true);
        return false;
    }
    let choices: Vec<(PathKey, ConflictChoice)> = state
        .conflicts
        .iter()
        .filter_map(|conflict| conflict.choice.map(|choice| (conflict.key.clone(), choice)))
        .collect();
    if host.borrow().send(HostCommand::SyncExecute {
        choices,
        default_choice: None,
    }) {
        if let Some(preview) = state.preview.as_mut() {
            preview.executed = true;
        }
        state.syncing = true;
        window.set_syncing(true);
        window.set_stopping(false);
        window.set_can_execute(false);
        window.set_summary_open(false);
        window.set_progress(0.0);
        window.set_progress_label(t!("Preparing transfer…").into());
        window.set_status(t!("Syncing…").into());
        refresh_views(window, state, models);
        true
    } else {
        window.set_status(t!("Host stopped; cannot run sync").into());
        window.set_status_error(true);
        false
    }
}

/// 打开 G3 删除确认：方向 + 待删清单；确认后才发送执行命令。
fn open_delete_dialog(
    window: &MainWindow,
    state: &UiState,
    confirmation: &DeletePreviewView,
    models: &Models,
) {
    let Some(preview) = state.preview.as_ref() else {
        return;
    };
    let mapping = state
        .mappings
        .iter()
        .find(|mapping| mapping.mapping_id == preview.view.mapping_id);
    let peer = mapping.map_or_else(
        || t!("Remote device"),
        |mapping| peer_label(mapping.peer, &state.trusted),
    );
    let root = mapping
        .and_then(|mapping| mapping.root.as_ref())
        .map_or_else(
            || t!("(No folder selected)"),
            |root| root.display().to_string(),
        );
    models.delete_paths.set_vec(
        confirmation
            .deletions
            .iter()
            .map(|path| delete_row(path))
            .collect::<Vec<_>>(),
    );
    window.set_delete_total(i32::try_from(confirmation.total_entries).unwrap_or(i32::MAX));
    window.set_delete_percent(
        delete_percent(confirmation.deletions.len(), confirmation.total_entries).into(),
    );
    window.set_delete_peer(peer.into());
    window.set_delete_root(root.into());
    window.set_delete_first_sync(confirmation.first_strict_sync);
    window.set_delete_dialog_open(true);
}

/// 删除清单的一行：文件名与父目录分开，避免长路径只能整行省略。
fn delete_row(path: &std::path::Path) -> DeleteRow {
    let full = path.display().to_string();
    let name = path
        .file_name()
        .map_or_else(|| full.clone(), |name| name.to_string_lossy().into_owned());
    let parent = path.parent().map_or_else(String::new, |parent| {
        if parent.as_os_str().is_empty() {
            String::new()
        } else {
            parent.display().to_string()
        }
    });
    DeleteRow {
        path: full.into(),
        name: name.into(),
        parent: parent.into(),
    }
}

/// 待删占比：`0` 只用于确实没有待删项；有删除但不足 1% 时显示 `<1%`。
fn delete_percent(deletions: usize, total_entries: usize) -> String {
    if total_entries == 0 {
        return "0%".to_owned();
    }
    let percent = deletions
        .saturating_mul(100)
        .checked_div(total_entries)
        .unwrap_or(0)
        .min(100);
    if deletions > 0 && percent == 0 {
        "<1%".to_owned()
    } else {
        format!("{percent}%")
    }
}

fn request_trash(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
    manual: bool,
) {
    state.trash_selection.clear();
    state.trash_visible = TRASH_PAGE;
    clear_trash_confirm(window, state, models);
    window.set_trash_filter_open(false);
    window.set_trash_warning_open(false);
    refresh_trash_view(window, state, models);
    state.trash_refresh_toast = manual;
    if host
        .borrow()
        .send(HostCommand::TrashList { mapping_id: None })
    {
        if manual {
            show_toast(window, state, t!("Refreshing trash…"), false);
        }
    } else {
        state.trash_refresh_toast = false;
        window.set_status_kind(3);
        window.set_status(t!("Host stopped; cannot refresh trash").into());
        window.set_status_error(true);
    }
}

/// 首次检查变化时隐式完成本机目录选择（内部 `AcceptMapping`），不单设接受步骤。
fn preview_commands(
    mapping_id: MappingId,
    accepted: bool,
    mode: SyncMode,
    compare: CompareMode,
    root: &str,
) -> Result<Vec<HostCommand>, String> {
    let preview = HostCommand::SyncPreview {
        mapping_id,
        mode,
        compare,
    };
    if accepted {
        return Ok(vec![preview]);
    }
    let root = root.trim();
    if root.is_empty() {
        return Err(t!("Choose a local folder first."));
    }
    Ok(vec![
        HostCommand::AcceptMapping {
            mapping_id,
            root: PathBuf::from(root),
            mode,
        },
        preview,
    ])
}

fn can_preview(state: &UiState, mapping: &MappingView) -> bool {
    // 会话双向：入站与出站两侧都可预演 / 执行，只要求对端仍是当前会话。
    // 尚未选择本机目录的对端共享也可预演：首次点击时由 UI 隐式完成目录选择。
    !mapping.grant_revoked
        && state.connected_peer == Some(mapping.peer)
        && !state.previewing
        && !state.syncing
}

fn peer_initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|character| character.to_uppercase().collect::<String>())
        .filter(|initial| !initial.is_empty())
        .unwrap_or_else(|| "?".to_owned())
}

fn mapping_folder(mapping: &MappingView) -> String {
    if !mapping.name.trim().is_empty() {
        return mapping.name.clone();
    }
    mapping
        .root
        .as_ref()
        .and_then(|root| root.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| t!("No local folder selected"))
}

fn mapping_role(mapping: &MappingView) -> String {
    if mapping.created_locally {
        t!("I share with remote")
    } else {
        t!("Remote shares with me")
    }
}

fn mapping_meta(mapping: &MappingView) -> String {
    format!("{} · {}", mode_label(mapping.mode), state_label(mapping))
}

fn mapping_tech(mapping: &MappingView) -> String {
    t!(
        "Local generation {} · digest {} · Remote generation {} · digest {}",
        mapping.generation,
        mapping.digest.as_deref().unwrap_or("—"),
        mapping.peer_generation,
        mapping.peer_digest.as_deref().unwrap_or("—")
    )
}

/// 待处理请求单独成组，不再重复出现在“附近设备”里。
fn pair_request_rows(requests: &[PairRequestView]) -> Vec<PairRequestRow> {
    requests
        .iter()
        .map(|request| PairRequestRow {
            prefix: hex_bytes(&request.peer.as_bytes()[..8]).into(),
            title: request.name.clone().into(),
            code: request.code.clone().into(),
        })
        .collect()
}

/// 「附近设备」只列未配对的发现结果：已配对设备在设备页管理与连接，
/// 待处理的配对请求单独成组，都不在这里重复出现。
fn peer_rows(
    peers: &[PeerView],
    trusted: &[TrustedDeviceView],
    pending_prefixes: &HashSet<String>,
) -> Vec<PeerRow> {
    let paired_prefixes: HashSet<String> = trusted
        .iter()
        .map(|device| hex_bytes(&device.device_id.as_bytes()[..8]))
        .collect();
    peers
        .iter()
        .filter(|peer| {
            let prefix = hex_bytes(&peer.device_id_prefix);
            !pending_prefixes.contains(&prefix) && !paired_prefixes.contains(&prefix)
        })
        .map(|peer| PeerRow {
            prefix: hex_bytes(&peer.device_id_prefix).into(),
            title: peer_display_name(&peer.instance).to_owned().into(),
            host: peer.host.trim_end_matches('.').to_owned().into(),
            addresses: peer
                .addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("  ")
                .into(),
        })
        .collect()
}

/// 信任库设备行：离线也保留；在线状态同时参考发现列表与当前会话。
fn trusted_rows(state: &UiState, now: i64) -> Vec<TrustedRow> {
    let discovered: HashSet<String> = state
        .peers
        .iter()
        .map(|peer| hex_bytes(&peer.device_id_prefix))
        .collect();
    let mut rows: Vec<TrustedRow> = state
        .trusted
        .iter()
        .map(|device| {
            let full = device.device_id.to_hex();
            let prefix = hex_bytes(&device.device_id.as_bytes()[..8]);
            let connected = state.connected_peer == Some(device.device_id);
            let online = connected || discovered.contains(&prefix);
            let mapping_count = state
                .mappings
                .iter()
                .filter(|mapping| mapping.peer == device.device_id && !mapping.created_locally)
                .count();
            let summary = if mapping_count == 0 {
                t!("No shared folders yet")
            } else {
                t!("Shared folders: {mapping_count}", mapping_count)
            };
            let title = if connected {
                state
                    .connected_name
                    .clone()
                    .unwrap_or_else(|| device.name.clone())
            } else {
                device.name.clone()
            };
            TrustedRow {
                prefix: prefix.into(),
                title: title.clone().into(),
                id: short_hex(&full).into(),
                id_full: full.into(),
                initial: peer_initial(&title).into(),
                paired: device
                    .paired_at
                    .map_or_else(
                        || t!("Pairing time unknown"),
                        |at| t!("Paired: {}", relative_time(now, at)),
                    )
                    .into(),
                seen: device
                    .last_seen_at
                    .map_or_else(
                        || t!("Never connected"),
                        |at| t!("Last connected: {}", relative_time(now, at)),
                    )
                    .into(),
                addr: device.last_addr.clone().unwrap_or_default().into(),
                online,
                connected,
                state: if connected {
                    t!("Connected")
                } else if online {
                    t!("Online")
                } else {
                    t!("Offline")
                }
                .into(),
                summary: summary.into(),
                direction: if connected {
                    if state.outbound {
                        t!("Local initiated")
                    } else {
                        t!("Remote initiated")
                    }
                } else {
                    String::new()
                }
                .into(),
                hint: "".into(),
            }
        })
        .collect();
    // 已连接优先，其次是在线设备；同组保持信任库顺序。
    rows.sort_by(|left, right| {
        right
            .connected
            .cmp(&left.connected)
            .then_with(|| right.online.cmp(&left.online))
    });
    rows
}

/// 设备详情只列对方共享的目录；本端共享目录统一在本机页管理。
/// 角色 + 映射标识 + 本机目录 + 双方代数 / 摘要。
fn device_mapping_rows(
    mappings: &[MappingView],
    peer: DeviceId,
    selected: Option<MappingId>,
) -> Vec<MappingRow> {
    mappings
        .iter()
        .filter(|mapping| mapping.peer == peer && !mapping.created_locally)
        .map(|mapping| MappingRow {
            id: mapping.mapping_id.to_hex().into(),
            title: mapping_folder(mapping).into(),
            role: mapping_role(mapping).into(),
            root: mapping
                .root
                .as_ref()
                .map_or_else(
                    || t!("No local folder selected"),
                    |root| root.display().to_string(),
                )
                .into(),
            meta: mapping_meta(mapping).into(),
            state: state_label(mapping).into(),
            state_tone: if mapping.grant_revoked { 0 } else { 2 },
            tech: mapping_tech(mapping).into(),
            selected: selected == Some(mapping.mapping_id),
            ignored_count: i32::try_from(mapping.ignored_paths.len()).unwrap_or(i32::MAX),
        })
        .collect()
}

/// 清单路径 -> 归一化键。编解码失败（损坏路径）时返回 `None`，只影响忽略标记。
fn remote_entry_key(path: &Path) -> Option<PathKey> {
    localsync_platform::encode_relative_path(path)
        .ok()
        .map(|bytes| bytes.key(localsync_platform::path_style()))
}

/// 当前映射的忽略规则集 + 全局名称过滤；选中映射缺失时路径规则为空，名称过滤仍生效。
fn remote_ignore_sets(state: &UiState) -> (IgnoreRules, HashSet<PathKey>) {
    let (rules, exact) = state
        .selected
        .and_then(|mapping_id| state.mappings.iter().find(|m| m.mapping_id == mapping_id))
        .map_or_else(
            || (Vec::new(), HashSet::new()),
            |mapping| {
                (
                    mapping
                        .ignored_paths
                        .iter()
                        .map(|rule| rule.path_key.clone())
                        .collect::<Vec<_>>(),
                    mapping
                        .ignored_paths
                        .iter()
                        .map(|rule| rule.path_key.clone())
                        .collect(),
                )
            },
        );
    let names = state.name_filters.iter().filter_map(|name| {
        localsync_proto::PathBytes::from_utf8(name)
            .ok()
            .map(|path| path.key(localsync_platform::path_style()))
    });
    (IgnoreRules::with_names(rules, names), exact)
}

/// 当前过滤器下某行能否进入多选：
/// - “全部”视图只显示未忽略行，均可加入规则；
/// - “已忽略”视图只允许规则正好落在本行且未被祖先规则覆盖的行，
///   祖先目录只是入口，不能整棵子树加入或取消规则。
fn remote_entry_selectable(
    filter: RemoteFilter,
    scope: IgnoreScope,
    key: Option<&PathKey>,
    exact_ignores: &HashSet<PathKey>,
    ignores: &IgnoreRules,
) -> bool {
    let Some(key) = key else {
        return false;
    };
    match filter {
        RemoteFilter::All => scope != IgnoreScope::Ignored,
        RemoteFilter::Ignored => exact_ignores.contains(key) && !ignores.has_covering_ancestor(key),
    }
}

/// 批量忽略前去掉被选中祖先覆盖的路径，避免为一个目录下的每个文件都写规则。
fn collapse_selected_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut ordered: Vec<(usize, PathBuf)> = paths
        .into_iter()
        .map(|path| (path.components().count(), path))
        .collect();
    ordered.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    ordered.dedup_by(|left, right| left.1 == right.1);

    let mut kept: Vec<PathBuf> = Vec::new();
    for (_, path) in ordered {
        if kept.iter().any(|ancestor| path.starts_with(ancestor)) {
            continue;
        }
        kept.push(path);
    }
    kept
}

/// 当前过滤器下已勾选且可操作的行对应的路径（保持树中顺序）。
fn remote_selected_paths(
    entries: &[RemoteFileView],
    expanded: &HashSet<PathBuf>,
    selection: &HashSet<PathBuf>,
    ignores: &IgnoreRules,
    exact_ignores: &HashSet<PathKey>,
    filter: RemoteFilter,
) -> Vec<PathBuf> {
    let tree = remote_tree_rows(entries, expanded, ignores, exact_ignores, selection, filter);
    tree.rows
        .iter()
        .filter(|row| row.selected && row.selectable)
        .filter_map(|row| usize::try_from(row.id).ok())
        .filter_map(|index| entries.get(index))
        .map(|entry| entry.path.clone())
        .collect()
}

/// 把宿主给的平铺清单组织成可展开的树行。
///
/// 清单可能很大（协议上限 100 万条），因此只渲染已展开的目录，并设置行数上限；
/// `id` 始终指向原始条目，展开 / 收起不依赖路径字符串。
fn remote_tree_rows(
    entries: &[RemoteFileView],
    expanded: &HashSet<PathBuf>,
    ignores: &IgnoreRules,
    exact_ignores: &HashSet<PathKey>,
    selection: &HashSet<PathBuf>,
    filter: RemoteFilter,
) -> RemoteTree {
    let converted: Vec<RuleEntry> = entries
        .iter()
        .map(|entry| RuleEntry {
            path: entry.path.clone(),
            kind: entry.kind,
            size: entry.size,
            rule_only: false,
        })
        .collect();
    rule_tree_rows(
        &converted,
        expanded,
        ignores,
        exact_ignores,
        selection,
        filter,
        &t!("Not found in folder"),
    )
}

/// 规则树：对方清单、共享范围与不同步规则编辑面共用的唯一树行实现。
fn rule_tree_rows(
    entries: &[RuleEntry],
    expanded: &HashSet<PathBuf>,
    ignores: &IgnoreRules,
    exact_ignores: &HashSet<PathKey>,
    selection: &HashSet<PathBuf>,
    filter: RemoteFilter,
    rule_only_detail: &str,
) -> RemoteTree {
    let keys: Vec<Option<PathKey>> = entries
        .iter()
        .map(|entry| remote_entry_key(&entry.path))
        .collect();
    let scope_map = ignores.scopes(keys.iter().filter_map(Option::as_ref));
    let scopes: Vec<IgnoreScope> = keys
        .iter()
        .map(|key| {
            key.as_ref()
                .and_then(|key| scope_map.get(key))
                .copied()
                .unwrap_or(IgnoreScope::None)
        })
        .collect();

    // 汇总始终按**完整清单**统计：切换过滤器只改变列表可见行，目录规模 /
    // “已忽略 N 项”保持稳定，用户能判断过滤器隐藏了多少内容。
    let mut dir_count = 0_usize;
    let mut file_count = 0_usize;
    let mut total_bytes = 0_u64;
    let mut ignored_count = 0_usize;
    for (index, entry) in entries.iter().enumerate() {
        if entry.kind == EntryKind::Dir {
            dir_count += 1;
        } else {
            file_count += 1;
            total_bytes = total_bytes.saturating_add(entry.size);
        }
        if scopes[index] == IgnoreScope::Ignored {
            ignored_count += 1;
        }
    }

    let names: Vec<String> = entries
        .iter()
        .map(|entry| {
            if entry.rule_only {
                entry.path.display().to_string()
            } else {
                entry.path.file_name().map_or_else(
                    || entry.path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                )
            }
        })
        .collect();
    let lower_names: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let mut children: HashMap<PathBuf, Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if !filter.keeps(scopes[index]) {
            continue;
        }
        // 规则补出的失效条目直接挂在根级，避免缺少祖先目录时永远不可见。
        let parent = if entry.rule_only {
            PathBuf::new()
        } else {
            entry
                .path
                .parent()
                .map(Path::to_path_buf)
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_default()
        };
        children.entry(parent).or_default().push(index);
    }
    for list in children.values_mut() {
        list.sort_by(|&left, &right| {
            let left_dir = entries[left].kind == EntryKind::Dir && !entries[left].rule_only;
            let right_dir = entries[right].kind == EntryKind::Dir && !entries[right].rule_only;
            // 目录在前；同名比较用不区分大小写的展示名，最后用路径兜底保证稳定。
            right_dir
                .cmp(&left_dir)
                .then_with(|| lower_names[left].cmp(&lower_names[right]))
                .then_with(|| names[left].cmp(&names[right]))
                .then_with(|| entries[left].path.cmp(&entries[right].path))
        });
    }

    let mut rows = Vec::new();
    let mut truncated = false;
    // 迭代 DFS：对端可构造很深的路径，递归会冒栈风险。
    let mut stack: Vec<(PathBuf, usize, usize)> = vec![(PathBuf::new(), 0, 0)];
    while let Some(frame) = stack.last_mut() {
        let parent = frame.0.clone();
        let depth = frame.1;
        let next = frame.2;
        let Some(index) = children
            .get(&parent)
            .and_then(|list| list.get(next))
            .copied()
        else {
            stack.pop();
            continue;
        };
        frame.2 += 1;
        if rows.len() >= REMOTE_ROW_LIMIT {
            truncated = true;
            break;
        }

        let entry = &entries[index];
        let is_dir = entry.kind == EntryKind::Dir && !entry.rule_only;
        let detail = if entry.rule_only {
            rule_only_detail.to_owned()
        } else if is_dir {
            t!("Items: {}", children.get(&entry.path).map_or(0, Vec::len))
        } else {
            format_bytes(entry.size)
        };
        let expanded_here = is_dir && expanded.contains(&entry.path);
        // `ignored` 表示自身或上级命中规则；`contains_ignored` 只表示本行是规则祖先。
        let scope = scopes[index];
        let ignored = scope == IgnoreScope::Ignored;
        let contains_ignored = scope == IgnoreScope::AncestorOfIgnored;
        let selectable =
            remote_entry_selectable(filter, scope, keys[index].as_ref(), exact_ignores, ignores);
        rows.push(RemoteFileRow {
            id: i32::try_from(index).unwrap_or(i32::MAX),
            name: names[index].clone().into(),
            detail: detail.into(),
            // 对端可构造极深路径；缩进只用于展示，封顶避免行内容被挤出可视区。
            depth: i32::try_from(depth.min(24)).unwrap_or(i32::MAX),
            is_dir,
            expanded: expanded_here,
            ignored,
            contains_ignored,
            selected: selectable && selection.contains(&entry.path),
            selectable,
            rule_only: entry.rule_only,
        });
        if expanded_here {
            let path = entry.path.clone();
            stack.push((path, depth + 1, 0));
        }
    }

    RemoteTree {
        rows,
        dir_count,
        file_count,
        total_bytes,
        ignored_count,
        truncated,
    }
}

/// 用当前状态刷新对方目录卡片；没有选中映射或状态不属于当前映射时清空。
fn refresh_remote_view(window: &MainWindow, state: &UiState, models: &Models) {
    window.set_remote_open(state.remote_open);
    window.set_remote_filter(state.remote_filter.index());
    window.set_remote_has_entries(false);
    window.set_remote_empty_text(state.remote_filter.empty_text().into());
    window.set_remote_selected_count(0);
    window.set_remote_selectable_count(0);
    window.set_remote_all_selected(false);
    let Some(remote) = state
        .remote
        .as_ref()
        .filter(|remote| remote.mapping_id == state.selected)
    else {
        window.set_remote_loading(false);
        window.set_remote_error("".into());
        window.set_remote_summary("".into());
        window.set_remote_truncated(false);
        models.remote_files.set_vec(Vec::new());
        return;
    };

    window.set_remote_loading(remote.loading);
    if let Some(error) = &remote.error {
        window.set_remote_error(error.clone().into());
        window.set_remote_summary("".into());
        window.set_remote_truncated(false);
        models.remote_files.set_vec(Vec::new());
        return;
    }
    window.set_remote_error("".into());
    if remote.loading {
        window.set_remote_summary("".into());
        window.set_remote_truncated(false);
        models.remote_files.set_vec(Vec::new());
        return;
    }
    window.set_remote_has_entries(!remote.entries.is_empty());
    window.set_remote_empty_text(
        if remote.entries.is_empty() {
            t!("Remote folder is empty")
        } else {
            state.remote_filter.empty_text()
        }
        .into(),
    );

    let (ignores, exact_ignores) = remote_ignore_sets(state);
    let tree = remote_tree_rows(
        &remote.entries,
        &remote.expanded,
        &ignores,
        &exact_ignores,
        &remote.selection,
        state.remote_filter,
    );
    let selected_count = tree.rows.iter().filter(|row| row.selected).count();
    let selectable_count = tree.rows.iter().filter(|row| row.selectable).count();
    window.set_remote_summary(
        if remote.entries.is_empty() {
            String::new()
        } else {
            let ignored = if tree.ignored_count > 0 {
                t!(" · Excluded: {}", tree.ignored_count)
            } else {
                String::new()
            };
            let summary = t!(
                "Folders: {} · Files: {} · {}{ignored}",
                tree.dir_count,
                tree.file_count,
                format_bytes(tree.total_bytes),
                ignored
            );
            // 选择数量放进标题汇总，操作栏不再单独占一行文字。
            if selected_count == 0 {
                summary
            } else {
                t!(
                    "{selected_count} selected · {summary}",
                    selected_count,
                    summary
                )
            }
        }
        .into(),
    );
    window.set_remote_truncated(tree.truncated);
    window.set_remote_selected_count(i32::try_from(selected_count).unwrap_or(i32::MAX));
    window.set_remote_selectable_count(i32::try_from(selectable_count).unwrap_or(i32::MAX));
    window.set_remote_all_selected(selectable_count > 0 && selected_count == selectable_count);
    models.remote_files.set_vec(tree.rows);
}

fn clear_remote(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.remote = None;
    state.pending_remote = None;
    state.remote_open = false;
    if state
        .rule_editor
        .as_ref()
        .is_some_and(|editor| editor.mode == RuleEditorMode::MappingRules)
    {
        state.rule_editor = None;
        state.pending_share_scope = None;
        window.set_share_scope_confirm_open(false);
        refresh_rule_editor_view(window, state, models);
    }
    refresh_remote_view(window, state, models);
}

/// 文件结构卡片的展开 / 收起只改变面板可见性，不影响已拉取的清单。
fn toggle_remote_open(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.remote_open = !state.remote_open;
    refresh_remote_view(window, state, models);
}

/// 选中映射后请求对方清单；离线时只记下待办，连接建立后由定时器补发。
fn request_remote_browse(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
    mapping_id: MappingId,
) {
    let Some(mapping) = state
        .mappings
        .iter()
        .find(|mapping| mapping.mapping_id == mapping_id)
    else {
        clear_remote(window, state, models);
        return;
    };

    let error = if mapping.grant_revoked {
        Some(t!(
            "Access revoked; the remote folder can no longer be viewed."
        ))
    } else if state.connected_peer != Some(mapping.peer) {
        Some(t!(
            "Device is not connected; connect to view the remote file tree."
        ))
    } else {
        None
    };
    if let Some(error) = error {
        state.pending_remote = if state.connected_peer != Some(mapping.peer) {
            Some(mapping_id)
        } else {
            None
        };
        state.remote = Some(RemoteBrowse {
            mapping_id: Some(mapping_id),
            error: Some(error.to_owned()),
            ..RemoteBrowse::default()
        });
        refresh_remote_view(window, state, models);
        return;
    }

    if host
        .borrow()
        .send(HostCommand::BrowseMapping { mapping_id })
    {
        state.pending_remote = None;
        state.remote = Some(RemoteBrowse {
            mapping_id: Some(mapping_id),
            loading: true,
            ..RemoteBrowse::default()
        });
    } else {
        state.pending_remote = None;
        state.remote = Some(RemoteBrowse {
            mapping_id: Some(mapping_id),
            error: Some(t!("Host stopped; cannot read the remote folder.")),
            ..RemoteBrowse::default()
        });
    }
    refresh_remote_view(window, state, models);
}

/// 定时器只在会话与映射都就绪时取走待办，离线时保留，避免每 100ms 重试。
fn take_ready_remote(state: &mut UiState) -> Option<MappingId> {
    if state.previewing || state.syncing {
        return None;
    }
    let mapping_id = state.pending_remote?;
    if state.selected != Some(mapping_id) {
        state.pending_remote = None;
        return None;
    }
    let ready = state.mappings.iter().any(|mapping| {
        mapping.mapping_id == mapping_id
            && state.connected_peer == Some(mapping.peer)
            && !mapping.grant_revoked
    });
    if ready {
        state.pending_remote = None;
        Some(mapping_id)
    } else {
        None
    }
}

fn toggle_remote_row(window: &MainWindow, state: &mut UiState, models: &Models, row_id: i32) {
    let Ok(index) = usize::try_from(row_id) else {
        return;
    };
    {
        let Some(remote) = state.remote.as_mut() else {
            return;
        };
        if remote.loading || remote.error.is_some() {
            return;
        }
        let Some(entry) = remote.entries.get(index) else {
            return;
        };
        if entry.kind != EntryKind::Dir {
            return;
        }
        let path = entry.path.clone();
        if remote.expanded.remove(&path) {
            // 收起目录后，后代行不可见，不能再带着隐藏选择执行批量操作。
            let hidden: Vec<PathBuf> = remote
                .selection
                .iter()
                .filter(|selected| *selected != &path && selected.starts_with(&path))
                .cloned()
                .collect();
            for selected in hidden {
                remote.selection.remove(&selected);
            }
        } else {
            remote.expanded.insert(path);
        }
    }
    refresh_remote_view(window, state, models);
}

/// 勾选 / 取消勾选一行；不可操作的行（已忽略视图里的祖先目录等）不改变选择。
fn toggle_remote_selection(window: &MainWindow, state: &mut UiState, models: &Models, row_id: i32) {
    let Ok(index) = usize::try_from(row_id) else {
        return;
    };
    let filter = state.remote_filter;
    let selected = state.selected;
    let (ignores, exact_ignores) = remote_ignore_sets(state);
    {
        let Some(remote) = state.remote.as_mut() else {
            return;
        };
        if remote.mapping_id != selected || remote.loading || remote.error.is_some() {
            return;
        }
        let Some(entry) = remote.entries.get(index) else {
            return;
        };
        let key = remote_entry_key(&entry.path);
        let scope = key
            .as_ref()
            .map_or(IgnoreScope::None, |key| ignores.scope(key));
        if !remote_entry_selectable(filter, scope, key.as_ref(), &exact_ignores, &ignores) {
            return;
        }
        let path = entry.path.clone();
        if !remote.selection.remove(&path) {
            remote.selection.insert(path);
        }
    }
    refresh_remote_view(window, state, models);
}

/// 全选 / 清除当前过滤器下所有可操作的行；只作用于可见行。
fn select_all_remote(window: &MainWindow, state: &mut UiState, models: &Models) {
    let filter = state.remote_filter;
    let selected = state.selected;
    let (ignores, exact_ignores) = remote_ignore_sets(state);
    let (all_selected, selectable) = {
        let Some(remote) = state
            .remote
            .as_ref()
            .filter(|remote| remote.mapping_id == selected)
        else {
            return;
        };
        if remote.loading || remote.error.is_some() {
            return;
        }
        let tree = remote_tree_rows(
            &remote.entries,
            &remote.expanded,
            &ignores,
            &exact_ignores,
            &remote.selection,
            filter,
        );
        let mut selectable = Vec::new();
        let mut selected_count = 0_usize;
        for row in &tree.rows {
            if !row.selectable {
                continue;
            }
            if row.selected {
                selected_count += 1;
            }
            if let Ok(index) = usize::try_from(row.id)
                && let Some(entry) = remote.entries.get(index)
            {
                selectable.push(entry.path.clone());
            }
        }
        (
            !selectable.is_empty() && selected_count == selectable.len(),
            selectable,
        )
    };
    let Some(remote) = state.remote.as_mut() else {
        return;
    };
    if all_selected {
        remote.selection.clear();
    } else {
        remote.selection.extend(selectable);
    }
    refresh_remote_view(window, state, models);
}

/// 切换忽略过滤器时清空选择：勾选只对当前可见列表有效。
fn set_remote_filter(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
    filter: RemoteFilter,
) {
    state.remote_filter = filter;
    if let Some(remote) = state.remote.as_mut() {
        remote.selection.clear();
    }
    refresh_remote_view(window, state, models);
}

/// 批量新增 / 取消忽略规则。只处理当前过滤器下已勾选且可操作的行。
fn apply_remote_ignore(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
    ignored: bool,
) {
    if state.syncing || state.previewing || state.transfer_active {
        return;
    }
    let Some(mapping_id) = state.selected else {
        return;
    };
    let expected = if ignored {
        RemoteFilter::All
    } else {
        RemoteFilter::Ignored
    };
    if state.remote_filter != expected {
        return;
    }
    let (ignores, exact_ignores) = remote_ignore_sets(state);
    let (paths, selected_count) = {
        let Some(remote) = state
            .remote
            .as_ref()
            .filter(|remote| remote.mapping_id == Some(mapping_id))
        else {
            return;
        };
        if remote.loading || remote.error.is_some() {
            return;
        }
        let paths = remote_selected_paths(
            &remote.entries,
            &remote.expanded,
            &remote.selection,
            &ignores,
            &exact_ignores,
            state.remote_filter,
        );
        if paths.is_empty() {
            return;
        }
        let selected_count = paths.len();
        let paths = if ignored {
            // 选中目录时不再为它的每个后代重复写规则。
            collapse_selected_paths(paths)
        } else {
            paths
        };
        (paths, selected_count)
    };

    // 规则变化会让已预演的计划失效：先释放宿主的方向租约，再发命令。
    if state.preview.is_some() {
        let _ = host.borrow().send(HostCommand::SyncCancel);
    }
    clear_preview(window, state, models);
    let sent = host.borrow().send(HostCommand::SetIgnore {
        mapping_id,
        paths: paths.clone(),
        ignored,
    });
    if sent {
        if let Some(remote) = state.remote.as_mut() {
            remote.selection.clear();
        }
        refresh_remote_view(window, state, models);
        let label = paths
            .first()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let message = if ignored {
            if selected_count == 1 {
                t!("Excluded {label} locally. Restore it in Excluded.", label)
            } else {
                t!(
                    "Excluded locally: {selected_count} item(s). Restore them in Excluded.",
                    selected_count
                )
            }
        } else if selected_count == 1 {
            t!(
                "Restored sync for {label}; it will return on the next preview.",
                label
            )
        } else {
            t!(
                "Sync restored for selected items: {selected_count}; they will return on the next preview.",
                selected_count
            )
        };
        show_toast(window, state, &message, false);
    } else {
        show_toast(
            window,
            state,
            t!("Host stopped; rules were not saved"),
            true,
        );
    }
}

fn rule_entry_key(entry: &RuleEntry) -> Option<PathKey> {
    remote_entry_key(&entry.path)
}

/// 从对方清单条目构造编辑面条目。
fn rule_entries_from_remote(entries: &[RemoteFileView]) -> Vec<RuleEntry> {
    entries
        .iter()
        .map(|entry| RuleEntry {
            path: entry.path.clone(),
            kind: entry.kind,
            size: entry.size,
            rule_only: false,
        })
        .collect()
}

/// 从本机共享范围视图构造编辑面条目。
fn rule_entries_from_scope(entries: &[ShareScopeEntryView]) -> Vec<RuleEntry> {
    entries
        .iter()
        .map(|entry| RuleEntry {
            path: entry.path.clone(),
            kind: entry.kind,
            size: entry.size,
            rule_only: false,
        })
        .collect()
}

/// 实际条目 + 已保存但目录中不存在的规则（失效规则仍可查看与恢复）。
fn effective_rule_entries(editor: &RuleEditor) -> Vec<RuleEntry> {
    let mut entries = editor.entries.clone();
    let known: HashSet<PathKey> = entries.iter().filter_map(rule_entry_key).collect();
    for rule in &editor.rules {
        if !known.contains(&rule.path_key) {
            entries.push(RuleEntry {
                path: rule.path.clone(),
                kind: EntryKind::File,
                size: 0,
                rule_only: true,
            });
        }
    }
    entries
}

/// 编辑面当前生效的规则集合：源端只看路径规则；接收端同时带上全局名称过滤
/// 以标记不可在本面板恢复的条目。
fn rule_editor_sets(state: &UiState, editor: &RuleEditor) -> (IgnoreRules, HashSet<PathKey>) {
    let path_keys: Vec<PathKey> = editor
        .rules
        .iter()
        .map(|rule| rule.path_key.clone())
        .collect();
    let exact: HashSet<PathKey> = path_keys.iter().cloned().collect();
    let ignores = if editor.mode == RuleEditorMode::MappingRules {
        let names = state.name_filters.iter().filter_map(|name| {
            localsync_proto::PathBytes::from_utf8(name)
                .ok()
                .map(|path| path.key(localsync_platform::path_style()))
        });
        IgnoreRules::with_names(path_keys, names)
    } else {
        IgnoreRules::new(path_keys)
    };
    (ignores, exact)
}

fn rule_editor_missing_hint(mode: RuleEditorMode) -> String {
    match mode {
        RuleEditorMode::ShareScope => t!("Not found in local folder"),
        RuleEditorMode::MappingRules => t!("Not found in remote folder"),
    }
}

fn rule_editor_empty_text(mode: RuleEditorMode, filter: RemoteFilter) -> String {
    match (mode, filter) {
        (RuleEditorMode::ShareScope, RemoteFilter::All) => t!("No items available to share"),
        (RuleEditorMode::ShareScope, RemoteFilter::Ignored) => t!("No not-shared items"),
        (RuleEditorMode::MappingRules, RemoteFilter::All) => t!("No items available to sync"),
        (RuleEditorMode::MappingRules, RemoteFilter::Ignored) => t!("No excluded items"),
    }
}

/// 当前过滤器下编辑面已勾选且可操作的路径（保持树中顺序）。
fn rule_editor_selected_paths(
    editor: &RuleEditor,
    entries: &[RuleEntry],
    ignores: &IgnoreRules,
    exact: &HashSet<PathKey>,
) -> Vec<PathBuf> {
    let tree = rule_tree_rows(
        entries,
        &editor.expanded,
        ignores,
        exact,
        &editor.selection,
        editor.filter,
        &rule_editor_missing_hint(editor.mode),
    );
    tree.rows
        .iter()
        .filter(|row| row.selected && row.selectable)
        .filter_map(|row| usize::try_from(row.id).ok())
        .filter_map(|index| entries.get(index))
        .map(|entry| entry.path.clone())
        .collect()
}

/// 刷新共享范围 / 不同步规则编辑面；关闭时清空模型并让焦点回根层。
fn refresh_rule_editor_view(window: &MainWindow, state: &UiState, models: &Models) {
    let Some(editor) = state.rule_editor.as_ref() else {
        window.set_rule_editor_open(false);
        window.set_rule_editor_loading(false);
        window.set_rule_editor_error("".into());
        window.set_rule_editor_has_entries(false);
        window.set_rule_editor_selected_count(0);
        window.set_rule_editor_selectable_count(0);
        window.set_rule_editor_all_selected(false);
        window.set_rule_editor_truncated(false);
        models.rule_editor_rows.set_vec(Vec::new());
        return;
    };

    let mode = editor.mode;
    let (filters, action_all, action_restore) = match mode {
        RuleEditorMode::ShareScope => (
            vec![t!("All"), t!("Don't share")],
            t!("Don't share"),
            t!("Restore sharing"),
        ),
        RuleEditorMode::MappingRules => (
            vec![t!("All"), t!("Excluded")],
            t!("Exclude"),
            t!("Restore"),
        ),
    };
    models.rule_editor_filters.set_vec(
        filters
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    );
    let action_text = if editor.filter == RemoteFilter::All {
        action_all
    } else {
        action_restore
    };
    let action_hint = match (mode, editor.filter) {
        (RuleEditorMode::ShareScope, RemoteFilter::All) => {
            t!(
                "Stop sharing the selected files and folders; they will disappear from the remote shared folder."
            )
        }
        (RuleEditorMode::ShareScope, RemoteFilter::Ignored) => {
            t!("Restore sharing; the remote includes these items again on the next check.")
        }
        (RuleEditorMode::MappingRules, RemoteFilter::All) => {
            t!("Exclude these files / folders locally only; the remote folder is unchanged.")
        }
        (RuleEditorMode::MappingRules, RemoteFilter::Ignored) => {
            t!("Remove exclusion rules; these items return on the next preview.")
        }
    };
    window.set_rule_editor_open(true);
    window.set_rule_editor_mode(match mode {
        RuleEditorMode::ShareScope => 0,
        RuleEditorMode::MappingRules => 1,
    });
    window.set_rule_editor_title(
        match mode {
            RuleEditorMode::ShareScope => t!("Not shared content"),
            RuleEditorMode::MappingRules => t!("Excluded content"),
        }
        .into(),
    );
    let base_subtitle = match mode {
        RuleEditorMode::ShareScope => {
            if editor.directory_root.is_empty() {
                editor.directory_name.clone()
            } else {
                format!("{} · {}", editor.directory_name, editor.directory_root)
            }
        }
        RuleEditorMode::MappingRules => editor.mapping_subtitle.clone(),
    };
    window.set_rule_editor_rules_count(i32::try_from(editor.rules.len()).unwrap_or(i32::MAX));
    window.set_rule_editor_loading(editor.loading);
    window.set_rule_editor_error(editor.error.clone().unwrap_or_default().into());
    window.set_rule_editor_filter(editor.filter.index());
    window.set_rule_editor_action_text(action_text.into());
    window.set_rule_editor_action_hint(action_hint.into());
    window.set_rule_editor_empty_text(rule_editor_empty_text(mode, editor.filter).into());

    if editor.loading {
        window.set_rule_editor_open(true);
        window.set_rule_editor_has_entries(false);
        window.set_rule_editor_selected_count(0);
        window.set_rule_editor_selectable_count(0);
        window.set_rule_editor_all_selected(false);
        window.set_rule_editor_truncated(false);
        window.set_rule_editor_subtitle(base_subtitle.into());
        models.rule_editor_rows.set_vec(Vec::new());
        return;
    }

    let entries = effective_rule_entries(editor);
    let has_entries = !entries.is_empty();
    window.set_rule_editor_has_entries(has_entries);
    let (ignores, exact) = rule_editor_sets(state, editor);
    let tree = rule_tree_rows(
        &entries,
        &editor.expanded,
        &ignores,
        &exact,
        &editor.selection,
        editor.filter,
        &rule_editor_missing_hint(mode),
    );
    let selected_count = tree.rows.iter().filter(|row| row.selected).count();
    let selectable_count = tree.rows.iter().filter(|row| row.selectable).count();
    let subtitle = if selected_count > 0 {
        t!(
            "{base_subtitle} · {selected_count} selected",
            base_subtitle,
            selected_count
        )
    } else {
        base_subtitle
    };
    window.set_rule_editor_subtitle(subtitle.into());
    window.set_rule_editor_selected_count(i32::try_from(selected_count).unwrap_or(i32::MAX));
    window.set_rule_editor_selectable_count(i32::try_from(selectable_count).unwrap_or(i32::MAX));
    window.set_rule_editor_all_selected(selectable_count > 0 && selected_count == selectable_count);
    window.set_rule_editor_truncated(tree.truncated);
    models.rule_editor_rows.set_vec(tree.rows);
}

/// 打开本机目录的共享范围编辑面：先建立加载态，再向宿主读取目录树与规则。
fn open_share_scope_editor(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
    directory_id: i64,
) {
    if state.syncing || state.previewing || state.transfer_active {
        return;
    }
    let Some(directory) = state
        .directories
        .iter()
        .find(|directory| directory.directory_id == directory_id)
        .cloned()
    else {
        return;
    };
    state.pending_share_scope = None;
    window.set_share_scope_confirm_open(false);
    state.rule_editor = Some(RuleEditor {
        mode: RuleEditorMode::ShareScope,
        directory_id: Some(directory_id),
        mapping_id: None,
        directory_name: directory_title(&directory),
        directory_root: directory.root.display().to_string(),
        directory_published: directory.published,
        mapping_subtitle: String::new(),
        entries: Vec::new(),
        rules: Vec::new(),
        expanded: HashSet::new(),
        selection: HashSet::new(),
        filter: RemoteFilter::All,
        loading: true,
        error: None,
    });
    refresh_rule_editor_view(window, state, models);
    if !host
        .borrow()
        .send(HostCommand::BrowseShareScope { directory_id })
        && let Some(editor) = state.rule_editor.as_mut()
    {
        editor.loading = false;
        editor.error = Some(t!("Host stopped; cannot read share scope"));
        refresh_rule_editor_view(window, state, models);
    }
}

/// 打开当前选中共享目录的「不同步规则」编辑面；复用已加载的对方清单。
fn open_mapping_rule_editor(window: &MainWindow, state: &mut UiState, models: &Models) {
    if state.syncing || state.previewing || state.transfer_active {
        return;
    }
    let Some(mapping) = state
        .selected
        .and_then(|id| {
            state
                .mappings
                .iter()
                .find(|mapping| mapping.mapping_id == id)
        })
        .cloned()
    else {
        return;
    };
    let remote = state
        .remote
        .as_ref()
        .filter(|remote| remote.mapping_id == Some(mapping.mapping_id));
    let entries = remote
        .map(|remote| rule_entries_from_remote(&remote.entries))
        .unwrap_or_default();
    let loading = remote.is_some_and(|remote| remote.loading)
        || (remote.is_none()
            && state.pending_remote == Some(mapping.mapping_id)
            && state.connected_peer == Some(mapping.peer));
    let error = match remote {
        Some(remote) if remote.loading => None,
        Some(remote) => remote.error.clone(),
        None if loading => None,
        None if state.connected_peer != Some(mapping.peer) => Some(t!(
            "Device is not connected; you can remove existing rules and refresh the folder after connecting."
        )),
        None => Some(t!(
            "Remote folder not loaded yet; connect to choose items to exclude."
        )),
    };
    let filter = if entries.is_empty() && !mapping.ignored_paths.is_empty() {
        RemoteFilter::Ignored
    } else {
        RemoteFilter::All
    };
    let title = mapping_folder(&mapping);
    let subtitle = format!("{} · {}", title, peer_label(mapping.peer, &state.trusted));
    state.pending_share_scope = None;
    window.set_share_scope_confirm_open(false);
    state.rule_editor = Some(RuleEditor {
        mode: RuleEditorMode::MappingRules,
        directory_id: None,
        mapping_id: Some(mapping.mapping_id),
        directory_name: String::new(),
        directory_root: String::new(),
        directory_published: false,
        mapping_subtitle: subtitle,
        entries,
        rules: mapping.ignored_paths,
        expanded: HashSet::new(),
        selection: HashSet::new(),
        filter,
        loading,
        error,
    });
    refresh_rule_editor_view(window, state, models);
}

/// 关闭规则编辑面；不改变已保存规则。
fn close_rule_editor(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.rule_editor = None;
    state.pending_share_scope = None;
    window.set_share_scope_confirm_open(false);
    refresh_rule_editor_view(window, state, models);
}

fn rule_editor_toggle_row(window: &MainWindow, state: &mut UiState, models: &Models, row_id: i32) {
    if state.syncing || state.previewing || state.transfer_active {
        return;
    }
    let Ok(index) = usize::try_from(row_id) else {
        return;
    };
    let changed = {
        let Some(editor) = state.rule_editor.as_mut() else {
            return;
        };
        if editor.loading || editor.error.is_some() && editor.entries.is_empty() {
            return;
        }
        let entries = effective_rule_entries(editor);
        let Some(entry) = entries.get(index) else {
            return;
        };
        if entry.kind != EntryKind::Dir || entry.rule_only {
            return;
        }
        let path = entry.path.clone();
        if editor.expanded.remove(&path) {
            let hidden: Vec<PathBuf> = editor
                .selection
                .iter()
                .filter(|selected| *selected != &path && selected.starts_with(&path))
                .cloned()
                .collect();
            for selected in hidden {
                editor.selection.remove(&selected);
            }
        } else {
            editor.expanded.insert(path);
        }
        true
    };
    if changed {
        refresh_rule_editor_view(window, state, models);
    }
}

fn rule_editor_toggle_selection(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
    row_id: i32,
) {
    if state.syncing || state.previewing || state.transfer_active {
        return;
    }
    let Ok(index) = usize::try_from(row_id) else {
        return;
    };
    let changed = {
        let Some(editor) = state.rule_editor.as_ref() else {
            return;
        };
        if editor.loading {
            return;
        }
        let entries = effective_rule_entries(editor);
        let Some(entry) = entries.get(index) else {
            return;
        };
        let (ignores, exact) = rule_editor_sets(state, editor);
        let key = rule_entry_key(entry);
        let scope = key
            .as_ref()
            .map_or(IgnoreScope::None, |key| ignores.scope(key));
        if !remote_entry_selectable(editor.filter, scope, key.as_ref(), &exact, &ignores) {
            return;
        }
        let path = entry.path.clone();
        let Some(editor) = state.rule_editor.as_mut() else {
            return;
        };
        if !editor.selection.remove(&path) {
            editor.selection.insert(path);
        }
        true
    };
    if changed {
        refresh_rule_editor_view(window, state, models);
    }
}

fn rule_editor_select_all(window: &MainWindow, state: &mut UiState, models: &Models) {
    if state.syncing || state.previewing || state.transfer_active {
        return;
    }
    let (all_selected, selectable) = {
        let Some(editor) = state.rule_editor.as_ref() else {
            return;
        };
        if editor.loading {
            return;
        }
        let entries = effective_rule_entries(editor);
        let (ignores, exact) = rule_editor_sets(state, editor);
        let tree = rule_tree_rows(
            &entries,
            &editor.expanded,
            &ignores,
            &exact,
            &editor.selection,
            editor.filter,
            &rule_editor_missing_hint(editor.mode),
        );
        let mut selectable = Vec::new();
        let mut selected_count = 0_usize;
        for row in &tree.rows {
            if !row.selectable {
                continue;
            }
            if row.selected {
                selected_count += 1;
            }
            if let Ok(index) = usize::try_from(row.id)
                && let Some(entry) = entries.get(index)
            {
                selectable.push(entry.path.clone());
            }
        }
        (
            !selectable.is_empty() && selected_count == selectable.len(),
            selectable,
        )
    };
    let Some(editor) = state.rule_editor.as_mut() else {
        return;
    };
    if all_selected {
        editor.selection.clear();
    } else {
        editor.selection.extend(selectable);
    }
    refresh_rule_editor_view(window, state, models);
}

fn set_rule_editor_filter(
    window: &MainWindow,
    state: &mut UiState,
    models: &Models,
    filter: RemoteFilter,
) {
    let Some(editor) = state.rule_editor.as_mut() else {
        return;
    };
    editor.filter = filter;
    editor.selection.clear();
    refresh_rule_editor_view(window, state, models);
}

fn cancel_preview_for_rule_edit(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
) {
    if state.preview.is_some() {
        let _ = host.borrow().send(HostCommand::SyncCancel);
        clear_preview(window, state, models);
    }
}

fn send_share_exclusions(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
    directory_id: i64,
    paths: Vec<PathBuf>,
    excluded: bool,
) {
    cancel_preview_for_rule_edit(window, host, state, models);
    if let Some(editor) = state.rule_editor.as_mut() {
        editor.selection.clear();
    }
    refresh_rule_editor_view(window, state, models);
    if host.borrow().send(HostCommand::SetShareExclusions {
        directory_id,
        paths,
        excluded,
    }) {
        state.pending_status = Some(PendingStatus::UpdateShareScope);
        window.set_status_error(false);
        window.set_status_kind(0);
        window.set_status(t!("Updating share scope…").into());
    } else {
        show_toast(
            window,
            state,
            t!("Host stopped; share scope was not saved"),
            true,
        );
    }
}

/// 规则编辑面的提交意图：已发布目录的新增排除会先停在确认框，其余直接下发。
enum RuleEditRequest {
    Share {
        directory_id: i64,
        paths: Vec<PathBuf>,
        excluded: bool,
    },
    Mapping {
        mapping_id: MappingId,
        paths: Vec<PathBuf>,
        excluded: bool,
    },
}

/// 把编辑面当前勾选转成命令意图；已发布目录新增排除只打开确认框并返回 `None`。
fn stage_rule_editor_apply(
    window: &MainWindow,
    state: &mut UiState,
    excluded: bool,
) -> Option<RuleEditRequest> {
    if state.syncing || state.previewing || state.transfer_active {
        return None;
    }
    let editor = state.rule_editor.as_ref()?;
    let expected = if excluded {
        RemoteFilter::All
    } else {
        RemoteFilter::Ignored
    };
    if editor.filter != expected || editor.loading {
        return None;
    }
    let mode = editor.mode;
    let directory_id = editor.directory_id;
    let mapping_id = editor.mapping_id;
    let directory_published = editor.directory_published;
    let directory_name = editor.directory_name.clone();
    let entries = effective_rule_entries(editor);
    let (ignores, exact) = rule_editor_sets(state, editor);
    let paths = rule_editor_selected_paths(editor, &entries, &ignores, &exact);
    if paths.is_empty() {
        return None;
    }
    let paths = if excluded {
        collapse_selected_paths(paths)
    } else {
        paths
    };
    match mode {
        RuleEditorMode::ShareScope => {
            let directory_id = directory_id?;
            if excluded && directory_published {
                let count = i32::try_from(paths.len()).unwrap_or(i32::MAX);
                window.set_share_scope_confirm_count(count);
                window.set_share_scope_confirm_name(directory_name.into());
                window.set_share_scope_confirm_open(true);
                state.pending_share_scope = Some(PendingShareScope {
                    directory_id,
                    paths,
                });
                return None;
            }
            Some(RuleEditRequest::Share {
                directory_id,
                paths,
                excluded,
            })
        }
        RuleEditorMode::MappingRules => {
            let mapping_id = mapping_id?;
            Some(RuleEditRequest::Mapping {
                mapping_id,
                paths,
                excluded,
            })
        }
    }
}

fn apply_rule_editor_selected(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
    excluded: bool,
) {
    let Some(request) = stage_rule_editor_apply(window, state, excluded) else {
        return;
    };
    match request {
        RuleEditRequest::Share {
            directory_id,
            paths,
            excluded,
        } => send_share_exclusions(window, host, state, models, directory_id, paths, excluded),
        RuleEditRequest::Mapping {
            mapping_id,
            paths,
            excluded,
        } => {
            cancel_preview_for_rule_edit(window, host, state, models);
            if let Some(editor) = state.rule_editor.as_mut() {
                editor.selection.clear();
            }
            refresh_rule_editor_view(window, state, models);
            if host.borrow().send(HostCommand::SetIgnore {
                mapping_id,
                paths,
                ignored: excluded,
            }) {
                state.pending_status = Some(PendingStatus::UpdateIgnoreRules);
                window.set_status_error(false);
                window.set_status_kind(0);
                window.set_status(t!("Updating exclusion rules…").into());
            } else {
                show_toast(
                    window,
                    state,
                    t!("Host stopped; rules were not saved"),
                    true,
                );
            }
        }
    }
}

fn confirm_share_scope_pending(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &mut UiState,
    models: &Models,
) {
    window.set_share_scope_confirm_open(false);
    let Some(pending) = state.pending_share_scope.take() else {
        return;
    };
    send_share_exclusions(
        window,
        host,
        state,
        models,
        pending.directory_id,
        pending.paths,
        true,
    );
}

fn cancel_share_scope_pending(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.pending_share_scope = None;
    window.set_share_scope_confirm_open(false);
    refresh_rule_editor_view(window, state, models);
}

/// 目录的状态：未共享 / 已暂停 / 已共享。
fn directory_state_label(directory: &DirectoryView) -> String {
    if !directory.published {
        t!("Not shared")
    } else if directory.paused {
        t!("Paused")
    } else {
        t!("Shared")
    }
}

fn directory_state_tone(directory: &DirectoryView) -> i32 {
    if !directory.published {
        0
    } else if directory.paused {
        3
    } else {
        2
    }
}

fn directory_role(directory: &DirectoryView) -> String {
    if directory.published && !directory.paused {
        if directory.peer_count == 0 {
            t!("Not shared with any device yet")
        } else {
            t!("Shared with all paired devices: {}", directory.peer_count)
        }
    } else if directory.published && directory.paused {
        t!("Reuses the same mapping when re-enabled")
    } else if directory.mirror_count > 0 {
        t!("Local sync target for a remote folder")
    } else {
        t!("Stored on this device only")
    }
}

fn directory_meta(directory: &DirectoryView) -> String {
    let mut parts = Vec::new();
    if directory.mapping_count > 0 {
        parts.push(t!("Mappings: {}", directory.mapping_count));
    }
    if directory.mirror_count > 0 {
        parts.push(t!("Mirrors: {}", directory.mirror_count));
    }
    parts.join(" · ")
}

fn directory_scope_label(directory: &DirectoryView) -> String {
    if directory.excluded_count == 0 {
        t!("Share scope · All shared")
    } else {
        t!("Share scope · {} not shared", directory.excluded_count)
    }
}

fn directory_title(directory: &DirectoryView) -> String {
    if !directory.name.trim().is_empty() {
        return directory.name.clone();
    }
    directory
        .root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| directory.root.display().to_string())
}

fn directory_tech(directory: &DirectoryView) -> String {
    t!(
        "Folder #{} · Shared mappings: {} · Paired devices: {}",
        directory.directory_id,
        directory.mapping_count,
        directory.peer_count
    )
}

fn directory_remove_hint(directory: &DirectoryView) -> String {
    if directory.published && !directory.paused {
        t!("Disable sharing first")
    } else if directory.mirror_count > 0 {
        t!("In use as a local folder; cannot remove")
    } else if directory.pending_trash > 0 {
        t!("Trash still has items for this folder")
    } else {
        String::new()
    }
}

fn directory_can_remove(directory: &DirectoryView) -> bool {
    (!directory.published || directory.paused)
        && directory.mirror_count == 0
        && directory.pending_trash == 0
}

/// 本机页的目录行：以本地目录为单位，不按设备拆行。
fn directory_rows(directories: &[DirectoryView], selected: Option<i64>) -> Vec<DirectoryRow> {
    directories
        .iter()
        .map(|directory| DirectoryRow {
            id: directory.directory_id.to_string().into(),
            title: directory_title(directory).into(),
            root: directory.root.display().to_string().into(),
            role: directory_role(directory).into(),
            meta: directory_meta(directory).into(),
            state: directory_state_label(directory).into(),
            state_tone: directory_state_tone(directory),
            tech: directory_tech(directory).into(),
            selected: selected == Some(directory.directory_id),
            shared: directory.published && !directory.paused,
            can_remove: directory_can_remove(directory),
            remove_hint: directory_remove_hint(directory).into(),
            selectable: true,
            select_hint: "".into(),
            scope_label: directory_scope_label(directory).into(),
        })
        .collect()
}

/// 设备详情选目录时的候选行：禁用并说明不可选原因。
fn directory_option_rows(
    directories: &[DirectoryView],
    mappings: &[MappingView],
    current: Option<&MappingView>,
    current_root: &str,
) -> Vec<DirectoryRow> {
    directories
        .iter()
        .map(|directory| {
            let root = directory.root.display().to_string();
            let hint = if current.is_some_and(|mapping| {
                mapping.accepted && mapping.root.as_deref() == Some(directory.root.as_path())
            }) {
                t!("In use")
            } else if mappings.iter().any(|mapping| {
                !mapping.created_locally
                    && mapping.accepted
                    && Some(mapping.mapping_id) != current.map(|item| item.mapping_id)
                    && mapping.root.as_deref() == Some(directory.root.as_path())
            }) {
                t!("Already in use")
            } else {
                String::new()
            };
            DirectoryRow {
                id: directory.directory_id.to_string().into(),
                title: directory_title(directory).into(),
                root: root.clone().into(),
                role: directory_role(directory).into(),
                meta: directory_meta(directory).into(),
                state: directory_state_label(directory).into(),
                state_tone: directory_state_tone(directory),
                tech: directory_tech(directory).into(),
                selected: hint.is_empty() && current_root.trim() == root,
                shared: directory.published && !directory.paused,
                can_remove: false,
                remove_hint: "".into(),
                selectable: hint.is_empty(),
                select_hint: hint.into(),
                scope_label: directory_scope_label(directory).into(),
            }
        })
        .collect()
}

fn preview_category(action: PreviewAction) -> i32 {
    match action {
        PreviewAction::Pull => 2,
        PreviewAction::PullOverwrite | PreviewAction::ArchiveAndPull => 3,
        PreviewAction::Trash => 4,
        PreviewAction::Conflict => 5,
        PreviewAction::MarkPending | PreviewAction::SkipCollision => 1,
        PreviewAction::Skip | PreviewAction::KeepLocal => 0,
    }
}

/// 预演面板计数的唯一口径：每条差异只归一类，彼此不重叠。
///
/// 不能直接相加宿主下发的 `PreviewCounts`：`pulls` 已含覆盖、`pending`
/// 已含冲突，再相加会把更新与冲突各算两次。面板统一使用本结构，保证
/// `全部 = 将变化 + 保留`、`将变化 = 新增 + 更新 + 删除 + 待处理`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PreviewTally {
    total: usize,
    added: usize,
    updated: usize,
    deleted: usize,
    conflicts: usize,
    pending: usize,
    collisions: usize,
    retained: usize,
}

impl PreviewTally {
    /// 从预演条目归类；`Same` 条目不在预演清单里，统计时也要跳过。
    fn from_items(items: &[PreviewItemView]) -> Self {
        let mut tally = Self::default();
        for item in items.iter().filter(|item| item.class != PreviewClass::Same) {
            tally.total += 1;
            match item.action {
                PreviewAction::Pull => tally.added += 1,
                PreviewAction::PullOverwrite | PreviewAction::ArchiveAndPull => tally.updated += 1,
                PreviewAction::Trash => tally.deleted += 1,
                PreviewAction::Conflict => tally.conflicts += 1,
                PreviewAction::MarkPending => tally.pending += 1,
                PreviewAction::SkipCollision => tally.collisions += 1,
                PreviewAction::Skip | PreviewAction::KeepLocal => tally.retained += 1,
            }
        }
        tally
    }

    /// 「待处理」chip：冲突、待定与折叠碰撞。
    fn attention(self) -> usize {
        self.conflicts + self.pending + self.collisions
    }

    /// 「将变化」与状态行的「N 项待处理」：等于各动作 chip 之和。
    fn actionable(self) -> usize {
        self.added + self.updated + self.deleted + self.attention()
    }
}

fn preview_group(path: &std::path::Path) -> String {
    path.parent()
        .and_then(|parent| parent.components().next())
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .filter(|group| !group.is_empty())
        .unwrap_or_else(|| t!("Root folder"))
}

/// 生成全部差异行；同一目录组的条目排在一起，便于连续阅读。
fn preview_rows(items: &[PreviewItemView], conflicts: &[ConflictState]) -> Vec<PreviewRow> {
    let mut rows: Vec<(String, PreviewRow)> = items
        .iter()
        .filter(|item| item.class != PreviewClass::Same)
        .map(|item| {
            let category = preview_category(item.action);
            let conflict_index = conflicts
                .iter()
                .position(|conflict| conflict.key == item.path_key);
            let choice = conflict_index
                .and_then(|index| conflicts.get(index))
                .and_then(|conflict| conflict.choice)
                .map_or(0, |choice| choice_index(Some(choice)));
            (
                preview_group(&item.path),
                PreviewRow {
                    path: item.path.display().to_string().into(),
                    detail: item_detail(item, conflicts).into(),
                    size: size_label(item.local_size, item.remote_size).into(),
                    warning: matches!(
                        item.action,
                        PreviewAction::Trash
                            | PreviewAction::PullOverwrite
                            | PreviewAction::ArchiveAndPull
                            | PreviewAction::Conflict
                            | PreviewAction::SkipCollision
                            | PreviewAction::MarkPending
                    ),
                    filter: category,
                    conflict_index: conflict_index
                        .map_or(-1, |index| i32::try_from(index).unwrap_or(-1)),
                    choice,
                    is_dir: item.kind == Some(EntryKind::Dir),
                },
            )
        })
        .collect();
    rows.sort_by(|(left_group, left), (right_group, right)| {
        left_group.cmp(right_group).then(left.path.cmp(&right.path))
    });
    rows.into_iter().map(|(_, row)| row).collect()
}

fn preview_filter_labels(tally: PreviewTally) -> Vec<SharedString> {
    vec![
        t!("All {}", tally.total).into(),
        t!("Pending {}", tally.attention()).into(),
        t!("Added {}", tally.added).into(),
        t!("Updated {}", tally.updated).into(),
        t!("Deleted {}", tally.deleted).into(),
        t!("Conflicts {}", tally.conflicts).into(),
    ]
}

fn item_detail(item: &PreviewItemView, conflicts: &[ConflictState]) -> String {
    // 冲突行右侧已经有三选项按钮，顶部还有待解决数量；逐项重复
    // “双方都有修改 · 需要你选择”没有信息量。这里改为显示该条目的
    // 本机 / 对方大小（与冲突对话框一致），已选择时补上选择结果。
    if item.action == PreviewAction::Conflict {
        let mut detail = size_label(item.local_size, item.remote_size);
        if let Some(choice) = conflicts
            .iter()
            .find(|conflict| conflict.key == item.path_key)
            .and_then(|conflict| conflict.choice)
        {
            detail.push_str(&t!(" · Chosen: {}", conflict_choice_label(choice)));
        }
        return detail;
    }
    let mut detail = format!(
        "{} · {}",
        class_label(item.class),
        action_label(item.action)
    );
    if item.kind == Some(EntryKind::Dir) {
        detail.push_str(&t!(" · Folder"));
    }
    detail
}

fn conflict_choice_label(choice: ConflictChoice) -> String {
    match choice {
        ConflictChoice::KeepRemote => t!("Keep remote"),
        ConflictChoice::KeepBoth => t!("Keep both"),
        ConflictChoice::KeepLocal => t!("Keep local"),
    }
}

fn unresolved_conflicts(state: &UiState) -> usize {
    state
        .conflicts
        .iter()
        .filter(|conflict| conflict.choice.is_none())
        .count()
}

/// 预演面板提示：严格删除确认 + 尚未选择的冲突数。
///
/// 冲突选择保存后必须重算，否则会一直显示「待决策」。
fn preview_warning(state: &UiState) -> String {
    let Some(preview) = &state.preview else {
        return String::new();
    };
    if preview.executed {
        return String::new();
    }
    let mut warning = String::new();
    if preview.view.compare == CompareMode::NameOnly {
        warning.push_str(&t!("Compare by name is on: same name and path counts as identical without checking contents"));
        if preview.view.mode == SyncMode::Strict {
            warning.push_str(&t!(
                "; mirror mode still deletes items that exist only locally"
            ));
        }
        warning.push('。');
    }
    if let Some(confirmation) = &preview.view.confirmation {
        if !warning.is_empty() {
            warning.push(' ');
        }
        warning.push_str(&t!(
            "Mirror mode deletion count: {}; the deletion list is confirmed before syncing.",
            confirmation.deletions.len()
        ));
    }
    let unresolved = unresolved_conflicts(state);
    if unresolved > 0 {
        if !warning.is_empty() {
            warning.push(' ');
        }
        warning.push_str(&t!(
            "Conflicts remaining: {unresolved}; choose per item or apply to all.",
            unresolved
        ));
    }
    warning
}

/// 预演状态行：冲突全部选择后不再显示「待处理」；执行 / 失败后由会话事件接管。
fn preview_status(state: &UiState, tally: PreviewTally) -> Option<String> {
    let preview = state.preview.as_ref()?;
    if preview.executed {
        return None;
    }
    let actionable = tally.actionable();
    let unresolved = unresolved_conflicts(state);
    if unresolved == 0 {
        Some(t!(
            "Check complete: pending items: {actionable}; all conflicts chosen",
            actionable
        ))
    } else {
        Some(t!(
            "Check complete: pending items: {actionable}; conflicts remaining: {unresolved}",
            actionable,
            unresolved
        ))
    }
}

/// 预演结果到达或冲突选择保存后：统一刷新逐项文案、警告、状态行与执行门禁。
fn refresh_preview_state(window: &MainWindow, state: &UiState, models: &Models) {
    let Some(preview) = &state.preview else {
        return;
    };
    let all = preview_rows(&preview.view.items, &state.conflicts);
    let tally = PreviewTally::from_items(&preview.view.items);
    let filtered: Vec<PreviewRow> = if state.preview_filter == 0 {
        all.clone()
    } else {
        all.iter()
            .filter(|row| {
                if state.preview_filter == 1 {
                    row.filter == 5 || row.filter == 1
                } else {
                    row.filter == state.preview_filter
                }
            })
            .cloned()
            .collect()
    };
    models.preview_filters.set_vec(preview_filter_labels(tally));
    models.preview.set_vec(filtered);
    window.set_preview_filter(state.preview_filter);
    window.set_preview_total(tally.total.to_string().into());
    window.set_preview_counts(tally.actionable().to_string().into());
    window.set_preview_counts_detail(preview_detail(&preview.view, tally).into());
    window.set_preview_same(preview.view.counts.same.to_string().into());
    window.set_preview_warning(preview_warning(state).into());
    if let Some(status) = preview_status(state, tally) {
        window.set_status_error(false);
        window.set_status_kind(0);
        window.set_status(status.into());
    }
    refresh_can_execute(window, state);
}

/// 冲突对话框保存：全部选择后才写回，并立即刷新预演面板。
fn save_conflict_choices(window: &MainWindow, state: &mut UiState, models: &Models) -> bool {
    if state.conflict_draft.len() != state.conflicts.len()
        || state.conflict_draft.iter().any(Option::is_none)
    {
        return false;
    }
    let choices = state.conflict_draft.clone();
    for (conflict, choice) in state.conflicts.iter_mut().zip(choices.iter().copied()) {
        conflict.choice = choice;
    }
    window.set_conflict_chosen(chosen_count(&state.conflict_draft));
    window.set_conflict_dialog_open(false);
    refresh_preview_state(window, state, models);
    true
}

/// 预演头部悬停提示：完整分类，与 chip 使用同一份 [`PreviewTally`]。
///
/// 常规窗口（900×600）下头部必须保持单行：完整分类放在悬停提示里。
fn preview_detail(view: &SyncPreviewView, tally: PreviewTally) -> String {
    let mut detail = t!(
        "Added {} · Updated {} · Deleted {} (to Trash first) · Conflicts {} · Pending {} · Collisions {} · Retained {} · Unchanged {}",
        tally.added,
        tally.updated,
        tally.deleted,
        tally.conflicts,
        tally.pending,
        tally.collisions,
        tally.retained,
        view.counts.same
    );
    if view.compare == CompareMode::NameOnly {
        detail.push_str(&t!(
            " · Compare by name: same name and path, contents not checked"
        ));
    }
    detail
}

fn preview_title(
    view: &SyncPreviewView,
    mappings: &[MappingView],
    _trusted: &[TrustedDeviceView],
) -> String {
    mappings
        .iter()
        .find(|mapping| mapping.mapping_id == view.mapping_id)
        .map_or_else(
            || t!("Shared folder {}", view.mapping_id.short()),
            mapping_folder,
        )
}

fn summary_text(summary: &SyncSummaryView) -> String {
    t!(
        "Result: {}\nPulled {} files / {} (resumed {})\nCreated folders {}\nDeleted {} files / {} folders / {}\nConflict archives {} · Conflicts handled {} · Pending {} · Collisions {} · Verification differences {} · Compare mode {}",
        terminal_label(summary.terminal),
        summary.pulled_files,
        format_bytes(summary.pulled_bytes),
        summary.resumed_files,
        summary.created_dirs,
        summary.deleted_files,
        summary.deleted_dirs,
        format_bytes(summary.deleted_bytes),
        summary.archived_conflicts,
        summary.conflicts_resolved,
        summary.pending,
        summary.collisions,
        summary.verify_diff,
        compare_label(summary.compare)
    )
}

/// 判等口径的用户面文案。
fn compare_label(compare: CompareMode) -> String {
    match compare {
        CompareMode::Hash => t!("By content (hash)"),
        CompareMode::NameOnly => t!("By name (contents not verified)"),
    }
}

fn peer_label(peer: DeviceId, trusted: &[TrustedDeviceView]) -> String {
    trusted
        .iter()
        .find(|device| device.device_id == peer)
        .map_or_else(
            || t!("Device {}", peer.short()),
            |device| device.name.clone(),
        )
}

fn mode_label(mode: SyncMode) -> String {
    match mode {
        SyncMode::Loose => t!("Merge"),
        SyncMode::Strict => t!("Mirror"),
    }
}

fn mode_index(mode: SyncMode) -> i32 {
    match mode {
        SyncMode::Loose => 0,
        SyncMode::Strict => 1,
    }
}

fn mode_from_index(index: i32) -> SyncMode {
    if index == 1 {
        SyncMode::Strict
    } else {
        SyncMode::Loose
    }
}

fn state_label(mapping: &MappingView) -> String {
    if mapping.grant_revoked {
        t!("Paused")
    } else {
        // 对端共享目录是否存在本机目录属于内部状态，界面统一显示为已共享。
        t!("Shared")
    }
}

fn class_label(class: PreviewClass) -> String {
    match class {
        PreviewClass::Same => t!("In sync"),
        PreviewClass::RemoteOnly => t!("Added remotely"),
        PreviewClass::LocalOnly => t!("Local only"),
        PreviewClass::PathCollision => t!("Name collision"),
        PreviewClass::DifferentBoth => t!("Changed on both sides"),
        PreviewClass::LocalChanged => t!("Changed locally"),
        PreviewClass::RemoteChanged => t!("Updated remotely"),
    }
}

fn action_label(action: PreviewAction) -> String {
    match action {
        PreviewAction::Skip => t!("Skip"),
        PreviewAction::Pull => t!("Download locally"),
        PreviewAction::Trash => t!("Move to Trash"),
        PreviewAction::KeepLocal => t!("Keep local item"),
        PreviewAction::PullOverwrite => t!("Replace with remote"),
        PreviewAction::ArchiveAndPull => t!("Archive old version and download"),
        PreviewAction::Conflict => t!("Needs your choice"),
        PreviewAction::MarkPending => t!("Pending"),
        PreviewAction::SkipCollision => t!("Skip name collision"),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn kind_label(kind: Option<EntryKind>) -> Option<String> {
    match kind {
        Some(EntryKind::File) => Some(t!("File")),
        Some(EntryKind::Dir) => Some(t!("Folder")),
        None => None,
    }
}

fn size_label(local: Option<u64>, remote: Option<u64>) -> String {
    match (local, remote) {
        (Some(local), Some(remote)) => {
            t!(
                "Local {} → Remote {}",
                format_bytes(local),
                format_bytes(remote)
            )
        }
        (Some(local), None) => t!("Local {}", format_bytes(local)),
        (None, Some(remote)) => t!("Remote {}", format_bytes(remote)),
        (None, None) => String::new(),
    }
}

/// 把入站直传清单格式化为对话框正文。
fn transfer_offer_text(files: &[TransferFileView]) -> String {
    files
        .iter()
        .map(|file| format!("{} · {}", file.name, format_bytes(file.size)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.1} KiB", value / KIB)
    } else if value < KIB * KIB * KIB {
        format!("{:.1} MiB", value / (KIB * KIB))
    } else {
        format!("{:.1} GiB", value / (KIB * KIB * KIB))
    }
}

/// 解析定长十六进制 ID；设备 ID 与映射 ID 共用同一实现。
fn parse_hex_id<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 {
        return None;
    }
    let mut bytes = [0_u8; N];
    let (pairs, _) = text.as_bytes().as_chunks::<2>();
    for (index, chunk) in pairs.iter().enumerate() {
        let high = (chunk[0] as char).to_digit(16)?;
        let low = (chunk[1] as char).to_digit(16)?;
        bytes[index] = u8::try_from(high * 16 + low).ok()?;
    }
    Some(bytes)
}

fn parse_device_id(text: &str) -> Option<DeviceId> {
    parse_hex_id::<{ DeviceId::LEN }>(text).map(DeviceId::from)
}

fn parse_mapping_id(text: &str) -> Option<MappingId> {
    parse_hex_id::<{ MappingId::LEN }>(text).map(MappingId::from)
}

/// mDNS 实例名带服务类型后缀，界面上只保留可读部分。
fn peer_display_name(instance: &str) -> &str {
    instance
        .strip_suffix("._localsync._udp.local.")
        .or_else(|| instance.strip_suffix("._localsync._udp.local"))
        .unwrap_or(instance)
}

/// 设备 ID 在界面上只显示前 8 字节；完整值通过 tooltip 提供。
fn short_hex(hex: &str) -> String {
    const PREFIX_HEX: usize = 16;
    match hex.char_indices().nth(PREFIX_HEX) {
        Some((index, _)) => format!("{}…", &hex[..index]),
        None => hex.to_owned(),
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 6 位短码按 3 + 3 分组，便于两端口头核对。
fn format_code(code: &str) -> String {
    if code.len() == 6 && code.is_ascii() {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_owned()
    }
}

/// 相对时间只用于展示，不参与任何同步判定。
fn relative_time(now: i64, then: i64) -> String {
    let elapsed = now.saturating_sub(then).max(0);
    if elapsed < 60_000 {
        t!("Just now")
    } else if elapsed < 3_600_000 {
        t!("{} min ago", elapsed / 60_000)
    } else if elapsed < 86_400_000 {
        t!("{} h ago", elapsed / 3_600_000)
    } else {
        t!("{}d ago", elapsed / 86_400_000)
    }
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// 条目详情显示的本地精确时间；异常时间戳退回“未知时间”。
fn exact_time(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|time| time.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| t!("Unknown time"))
}

fn trash_entry_name(entry: &TrashView) -> String {
    entry.original.file_name().map_or_else(
        || entry.original.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// 原位置完整路径；目录根缺失时退回协议路径。
fn trash_entry_full_path(entry: &TrashView) -> String {
    entry.directory_root.as_ref().map_or_else(
        || entry.original.display().to_string(),
        |root| root.join(&entry.original).display().to_string(),
    )
}

fn trash_state_reason(state: TrashStateView) -> String {
    match state {
        TrashStateView::Restorable => String::new(),
        TrashStateView::TargetOccupied => {
            t!("An item with the same name exists at the original location")
        }
        TrashStateView::Missing => t!("Trash copy missing"),
        TrashStateView::Expired => t!("Past retention"),
        TrashStateView::Unknown => t!("Status not checked yet"),
    }
}

/// 条目产生时的映射对端；没有映射的本地条目显示为本机。
fn trash_source_label(state: &UiState, entry: &TrashView) -> String {
    let Some(mapping_id) = entry.mapping_id else {
        return t!("This device");
    };
    state
        .mappings
        .iter()
        .find(|mapping| mapping.mapping_id == mapping_id)
        .map_or_else(
            || t!("Unknown device"),
            |mapping| peer_label(mapping.peer, &state.trusted),
        )
}

fn protection_label(protection: KeyProtectionView) -> String {
    match protection {
        KeyProtectionView::Dpapi => "DPAPI".to_owned(),
        KeyProtectionView::SecretService => "Secret Service".to_owned(),
        KeyProtectionView::Keystore => "Android Keystore".to_owned(),
        KeyProtectionView::FilePermissions => t!("File permissions (0600)"),
    }
}

fn terminal_label(terminal: SyncTerminalView) -> String {
    match terminal {
        SyncTerminalView::Consistent => t!("In sync"),
        SyncTerminalView::Pending => t!("Pending items"),
        SyncTerminalView::Inconsistent => t!("Verification failed"),
        SyncTerminalView::Cancelled => t!("Stopped"),
    }
}

/// 默认设备名：优先系统主机名，截到协议上限（64 字节）并去掉控制字符。
fn default_peer_name() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let mut name = String::new();
    for character in raw.chars().filter(|character| !character.is_control()) {
        if name.len() + character.len_utf8() > 64 {
            break;
        }
        name.push(character);
    }
    if name.trim().is_empty() {
        "localsync".to_owned()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localsync_engine::{
        ConnectionView, DeletePreviewView, PreviewCounts, RemoteFilesView, ShareScopeEntryView,
        ShareScopeView, TrashStateEntryView,
    };
    use slint::Model as _;
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    /// Slint 的平台是线程局部的；每个测试线程初始化自己的无头后端。
    /// 软件渲染器让 `take_snapshot` 可用。已初始化时忽略 `AlreadySet`。
    fn init_headless_backend() {
        let _ =
            slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
                i_slint_backend_testing::TestingBackendOptions {
                    mock_time: true,
                    threading: false,
                    renderer_name: Some("software".into()),
                },
            )));
    }

    /// 测试默认使用中文（与既有可见文案断言一致）；需要英文的用例显式切换。
    fn new_test_window() -> MainWindow {
        i18n::set_locale(i18n::Locale::ZhCn);
        let window = MainWindow::new().unwrap();
        let _ = i18n::apply_slint_locale();
        sync_app_version(&window);
        window
    }

    struct Harness {
        window: MainWindow,
        models: Models,
        state: UiState,
    }

    impl Harness {
        fn new() -> Self {
            let window = new_test_window();
            let models = Models::new();
            window.set_peers(ModelRc::from(Rc::clone(&models.peers)));
            window.set_pair_requests(ModelRc::from(Rc::clone(&models.pair_requests)));
            window.set_trusted(ModelRc::from(Rc::clone(&models.trusted)));
            window.set_mappings(ModelRc::from(Rc::clone(&models.mappings)));
            window.set_directories(ModelRc::from(Rc::clone(&models.directories)));
            window.set_directory_options(ModelRc::from(Rc::clone(&models.directory_options)));
            window.set_name_filters(ModelRc::from(Rc::clone(&models.name_filters)));
            window.set_name_filter_chips(ModelRc::from(Rc::clone(&models.name_filter_chips)));
            window.set_remote_files(ModelRc::from(Rc::clone(&models.remote_files)));
            window.set_rule_editor_rows(ModelRc::from(Rc::clone(&models.rule_editor_rows)));
            window.set_rule_editor_filters(ModelRc::from(Rc::clone(&models.rule_editor_filters)));
            window.set_preview_items(ModelRc::from(Rc::clone(&models.preview)));
            window.set_trusted_names(ModelRc::from(Rc::clone(&models.trusted_names)));
            window.set_trash(ModelRc::from(Rc::clone(&models.trash)));
            window.set_trash_groups(ModelRc::from(Rc::clone(&models.trash_groups)));
            window.set_trash_confirm_items(ModelRc::from(Rc::clone(&models.trash_confirm_items)));
            window.set_conflicts(ModelRc::from(Rc::clone(&models.conflicts)));
            window.set_delete_paths(ModelRc::from(Rc::clone(&models.delete_paths)));
            window.set_summary_stats(ModelRc::from(Rc::clone(&models.summary_stats)));
            window.set_picker_entries(ModelRc::from(Rc::clone(&models.picker_entries)));
            window.set_preview_filters(ModelRc::from(Rc::clone(&models.preview_filters)));
            Self {
                window,
                models,
                state: UiState::default(),
            }
        }

        fn apply(&mut self, event: HostEvent) {
            apply_event(&self.window, &mut self.state, &self.models, event);
        }

        fn open_device(&mut self, peer: DeviceId) {
            self.state.selected_device = Some(peer);
            self.state.selected = None;
            refresh_views(&self.window, &self.state, &self.models);
        }

        fn select(&mut self, mapping_id: MappingId) {
            self.state.selected = Some(mapping_id);
            if let Some((peer, mode, root)) = self
                .state
                .mappings
                .iter()
                .find(|mapping| mapping.mapping_id == mapping_id)
                .map(|mapping| {
                    (
                        mapping.peer,
                        mapping.mode,
                        mapping
                            .root
                            .as_ref()
                            .map(|root| root.display().to_string())
                            .unwrap_or_default(),
                    )
                })
            {
                self.state.selected_device = Some(peer);
                self.window.set_sync_mode_index(mode_index(mode));
                self.window.set_mapping_root(root.into());
            }
            refresh_views(&self.window, &self.state, &self.models);
        }

        /// 按窗口逻辑尺寸渲染到内存位图，供布局回归断言使用（不落盘）。
        fn render(&self, width: f32, height: f32) -> image::RgbaImage {
            apply_layout_flags(&self.window, width, height);
            self.window.show().unwrap();
            self.window
                .window()
                .set_size(slint::LogicalSize::new(width, height));
            let buffer = self.window.window().take_snapshot().unwrap();
            image::RgbaImage::from_raw(buffer.width(), buffer.height(), buffer.as_bytes().to_vec())
                .unwrap()
        }
    }

    /// 危险色描边 / 文字判定：`Theme.danger` 及其抗锯齿过渡都满足。
    fn is_danger_ink(pixel: &image::Rgba<u8>) -> bool {
        let [r, g, b, _] = pixel.0;
        let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
        r > 120 && r - g > 60 && r - b > 60
    }

    /// 主色像素判定：`Theme.accent`、`success` 这类青绿在浅色 / 深色下都满足。
    fn is_teal(pixel: &image::Rgba<u8>) -> bool {
        let [r, g, b, _] = pixel.0;
        let (r, g, b) = (u16::from(r), u16::from(g), u16::from(b));
        g > 90 && g > r + 40 && b > r + 30 && b < g + 20
    }

    /// 统计矩形区域内所有主色像素的坐标。
    fn teal_pixels(
        image: &image::RgbaImage,
        x0: u32,
        x1: u32,
        y0: u32,
        y1: u32,
    ) -> Vec<(u32, u32)> {
        let mut hits = Vec::new();
        for y in y0..y1.min(image.height()) {
            for x in x0..x1.min(image.width()) {
                if is_teal(image.get_pixel(x, y)) {
                    hits.push((x, y));
                }
            }
        }
        hits
    }

    fn ready_event() -> HostEvent {
        HostEvent::Ready {
            device_id: DeviceId::from_bytes([0x11; 32]),
            listen: "192.168.1.5:47001".parse().unwrap(),
            data_dir: PathBuf::from("unused"),
            key_protection: KeyProtectionView::Dpapi,
            peer_name: PeerName::new("laptop").unwrap(),
        }
    }

    fn displayed_peer(prefix: u8, name: &str, address: &str) -> PeerView {
        PeerView {
            device_id_prefix: [prefix; 8],
            instance: format!("{name}._localsync._udp.local."),
            host: format!("{name}.local."),
            addresses: vec![address.parse().unwrap()],
            protocol_version: 2,
        }
    }

    fn peer(prefix: u8, address: &str) -> PeerView {
        PeerView {
            device_id_prefix: [prefix; 8],
            instance: format!("device-{prefix}._localsync._udp.local."),
            host: format!("host-{prefix}.local."),
            addresses: vec![address.parse().unwrap()],
            protocol_version: 2,
        }
    }

    fn trusted(prefix: u8, name: &str) -> TrustedDeviceView {
        TrustedDeviceView {
            device_id: DeviceId::from_bytes([prefix; 32]),
            name: name.to_owned(),
            paired_at: Some(1_000_000),
            last_seen_at: None,
            last_addr: None,
        }
    }

    fn mapping(
        id_byte: u8,
        peer_prefix: u8,
        created_locally: bool,
        accepted: bool,
        grant_revoked: bool,
        mode: SyncMode,
    ) -> MappingView {
        let root = PathBuf::from("D:/sync/docs");
        MappingView {
            mapping_id: MappingId::from_bytes([id_byte; 16]),
            name: "docs".to_owned(),
            peer: DeviceId::from_bytes([peer_prefix; 32]),
            root: accepted.then_some(root),
            mode,
            created_locally,
            accepted,
            grant_revoked,
            pending_accept: !accepted,
            generation: 3,
            digest: Some("0123456789abcdef".to_owned()),
            peer_generation: 2,
            peer_digest: Some("fedcba9876543210".to_owned()),
            ignored_paths: Vec::new(),
        }
    }

    fn share(
        directory_id: i64,
        name: &str,
        root: &str,
        paused: bool,
        peer_count: usize,
        mapping_count: usize,
    ) -> DirectoryView {
        DirectoryView {
            directory_id,
            name: name.to_owned(),
            root: PathBuf::from(root),
            published: true,
            paused,
            peer_count,
            mapping_count,
            mirror_count: 0,
            pending_trash: 0,
            excluded_count: 0,
        }
    }

    fn item(
        path: &str,
        class: PreviewClass,
        action: PreviewAction,
        local: Option<u64>,
        remote: Option<u64>,
    ) -> PreviewItemView {
        PreviewItemView {
            path_key: PathKey::from_bytes(path.as_bytes().to_vec()),
            path: PathBuf::from(path),
            kind: Some(EntryKind::File),
            class,
            action,
            local_size: local,
            remote_size: remote,
        }
    }

    fn preview_event(
        mapping_id: MappingId,
        counts: PreviewCounts,
        items: Vec<PreviewItemView>,
        confirmation: Option<DeletePreviewView>,
    ) -> HostEvent {
        preview_event_with(mapping_id, counts, items, confirmation, CompareMode::Hash)
    }

    fn preview_event_with(
        mapping_id: MappingId,
        counts: PreviewCounts,
        items: Vec<PreviewItemView>,
        confirmation: Option<DeletePreviewView>,
        compare: CompareMode,
    ) -> HostEvent {
        preview_event_full(
            mapping_id,
            SyncMode::Loose,
            compare,
            counts,
            items,
            confirmation,
        )
    }

    fn preview_event_full(
        mapping_id: MappingId,
        mode: SyncMode,
        compare: CompareMode,
        counts: PreviewCounts,
        items: Vec<PreviewItemView>,
        confirmation: Option<DeletePreviewView>,
    ) -> HostEvent {
        HostEvent::Preview(SyncPreviewView {
            mapping_id,
            mode,
            compare,
            total_entries: counts.total,
            counts,
            items,
            confirmation,
        })
    }

    fn connected_event(prefix: u8, name: &str) -> HostEvent {
        connection_event(prefix, name, true)
    }

    fn connection_event(prefix: u8, name: &str, outbound: bool) -> HostEvent {
        HostEvent::Connected(ConnectionView {
            peer: DeviceId::from_bytes([prefix; 32]),
            name: name.to_owned(),
            address: "192.168.1.20:47001".parse().unwrap(),
            trusted: true,
            outbound,
            file_transfer: true,
        })
    }

    /// 进程内点击：直接派发指针事件，不依赖系统合成输入。
    fn click_at(window: &MainWindow, x: f32, y: f32) {
        let w = window.window();
        let position = slint::LogicalPosition::new(x, y);
        w.dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
        w.dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
        // Flickable 会暂存按下事件 100ms 再交给内部 TouchArea；推进模拟时钟，
        // 否则列表内的点击会被当成滚动候选而丢掉。
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
        w.dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
    }

    fn show_sized(window: &MainWindow, width: f32, height: f32) {
        apply_layout_flags(window, width, height);
        window.show().unwrap();
        window
            .window()
            .set_size(slint::LogicalSize::new(width, height));
    }

    fn loose_counts() -> PreviewCounts {
        PreviewCounts {
            total: 17,
            same: 10,
            remote_only: 2,
            local_only: 1,
            different: 3,
            pulls: 2,
            overwrites: 3,
            trashes: 1,
            retains: 1,
            ..PreviewCounts::default()
        }
    }

    fn press_key(window: &MainWindow, key: slint::platform::Key) {
        window
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: key.into() });
    }

    fn press_escape(window: &MainWindow) {
        press_key(window, slint::platform::Key::Escape);
    }

    fn press_back(window: &MainWindow) {
        press_key(window, slint::platform::Key::Back);
    }

    /// M7ak：根 FocusScope 兜底 Android 返回键；Esc 仍只由浮层自己处理。
    #[test]
    fn back_key_reaches_root_back_callback_but_escape_does_not() {
        init_headless_backend();
        let h = Harness::new();
        show_sized(&h.window, 900.0, 600.0);
        let backs = Rc::new(Cell::new(0));
        {
            let flag = Rc::clone(&backs);
            h.window.on_back(move || flag.set(flag.get() + 1));
        }
        press_back(&h.window);
        assert_eq!(backs.get(), 1, "返回键应到达根级入口");
        press_escape(&h.window);
        assert_eq!(backs.get(), 1, "Esc 不应触发返回栈");
        let _ = h.window.window().take_snapshot();
    }

    /// M7ak：浮层关闭后焦点被清空时，返回键仍要能到达根级入口。
    #[test]
    fn back_key_still_reaches_root_after_a_dialog_closed() {
        init_headless_backend();
        let h = Harness::new();
        show_sized(&h.window, 900.0, 600.0);
        let backs = Rc::new(Cell::new(0));
        {
            let flag = Rc::clone(&backs);
            h.window.on_back(move || flag.set(flag.get() + 1));
        }
        h.window.set_dialog("delete".into());
        let _ = h.window.window().take_snapshot();
        press_back(&h.window);
        assert_eq!(backs.get(), 0, "对话框自己处理返回键，不进返回栈");
        h.window.set_dialog("".into());
        let _ = h.window.window().take_snapshot();
        press_back(&h.window);
        assert_eq!(backs.get(), 1, "关闭对话框后返回键仍应到达根级入口");
    }

    /// M7ak 真机回归：点设备卡片会把焦点交给卡片自己的 FocusScope，进入详情后
    /// 列表隐藏、焦点悬空；视图变化必须把焦点交还根层，否则返回键无人接收。
    #[test]
    fn clicking_device_card_keeps_back_key_reachable_after_navigation() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        h.apply(HostEvent::Mappings(Vec::new()));
        h.apply(connected_event(0xab, "laptop"));
        h.window.set_mobile(true);
        show_sized(&h.window, 420.0, 900.0);
        let _ = h.window.window().take_snapshot();

        // 点击卡片只模拟导航：真正进入详情由 `selected-device` 驱动，和宿主无关。
        let opened = Rc::new(Cell::new(false));
        {
            let weak = h.window.as_weak();
            let flag = Rc::clone(&opened);
            h.window.on_select_device(move |peer| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.set_selected_device(peer.clone());
                flag.set(true);
            });
        }
        // 从页头动作区下方开始探测，避免点到「添加设备」打开发现子窗口。
        'probe: for y in (160..=600).step_by(6) {
            for x in (20..=400).step_by(8) {
                click_at(&h.window, x as f32, y as f32);
                if opened.get() {
                    break 'probe;
                }
            }
        }
        assert!(opened.get(), "应能点中设备卡片");

        let backs = Rc::new(Cell::new(0));
        {
            let flag = Rc::clone(&backs);
            h.window.on_back(move || flag.set(flag.get() + 1));
        }
        press_back(&h.window);
        assert_eq!(backs.get(), 1, "视图切换后返回键仍应到达根层");
    }

    /// 返回栈各层的动作回调；测试里只记录调用，不执行真实迁移。
    #[derive(Default)]
    struct BackCalls {
        trash_selection: Cell<u32>,
        preview: Cell<u32>,
        mapping: Cell<u32>,
        device: Cell<u32>,
        trash_back: Cell<u32>,
        tab: RefCell<Vec<i32>>,
        quit: Cell<u32>,
    }

    fn wire_back_calls(window: &MainWindow) -> Rc<BackCalls> {
        let calls = Rc::new(BackCalls::default());
        {
            let c = Rc::clone(&calls);
            window.on_trash_clear_selection(move || {
                c.trash_selection.set(c.trash_selection.get() + 1)
            });
        }
        {
            let c = Rc::clone(&calls);
            window.on_leave_preview(move || c.preview.set(c.preview.get() + 1));
        }
        {
            let c = Rc::clone(&calls);
            window.on_clear_mapping_selection(move || c.mapping.set(c.mapping.get() + 1));
        }
        {
            let c = Rc::clone(&calls);
            window.on_clear_device_selection(move || c.device.set(c.device.get() + 1));
        }
        {
            let c = Rc::clone(&calls);
            window.on_trash_back(move || c.trash_back.set(c.trash_back.get() + 1));
        }
        {
            let c = Rc::clone(&calls);
            window.on_switch_tab(move |index| c.tab.borrow_mut().push(index));
        }
        {
            let c = Rc::clone(&calls);
            window.on_request_quit(move || c.quit.set(c.quit.get() + 1));
        }
        calls
    }

    fn back_state() -> Rc<RefCell<UiState>> {
        Rc::new(RefCell::new(UiState::default()))
    }

    /// M7ak：返回栈按可见界面从内到外，设备详情在设备列表之上一级。
    #[test]
    fn back_layer_walks_from_innermost_view_outward() {
        init_headless_backend();
        let window = new_test_window();
        let state = back_state();
        let peer = DeviceId::from_bytes([0xab; 32]);
        let mapping_id = MappingId::from_bytes([0x03; 16]);

        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Quit);

        state.borrow_mut().selected_device = Some(peer);
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Device);

        // 桌面两栏：目录详情是选中项而不是导航层，返回仍退设备详情。
        state.borrow_mut().selected = Some(mapping_id);
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Device);

        // 单栏：目录详情叠在设备详情之上。
        window.set_mobile(true);
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Mapping);

        // 预演叠在目录详情之上。
        window.set_preview_open(true);
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Preview);
    }

    /// M7ak：同步 / 预演进行中跳过导航层，直接落到末级（退出确认）。
    #[test]
    fn back_layer_skips_navigation_while_sync_or_preview_is_running() {
        init_headless_backend();
        let window = new_test_window();
        let state = back_state();
        {
            let mut st = state.borrow_mut();
            st.selected_device = Some(DeviceId::from_bytes([0xab; 32]));
            st.selected = Some(MappingId::from_bytes([0x03; 16]));
            st.syncing = true;
        }
        window.set_mobile(true);
        window.set_preview_open(true);
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Quit);

        state.borrow_mut().syncing = false;
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Preview);

        state.borrow_mut().previewing = true;
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Quit);
    }

    /// M7ak：回收站页签内部先退菜单 / 多选 / 目录，再回设备页签。
    #[test]
    fn back_layer_pops_trash_layers_before_leaving_the_tab() {
        init_headless_backend();
        let window = new_test_window();
        let state = back_state();
        window.set_tab(3);
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Tab);

        window.set_trash_menu_open(true);
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::TrashMenu);
        window.set_trash_menu_open(false);

        window.set_trash_selection_mode(true);
        assert_eq!(
            back_layer(&window, &state.borrow()),
            BackLayer::TrashSelection
        );
        window.set_trash_selection_mode(false);

        state.borrow_mut().trash_open = Some(7);
        assert_eq!(
            back_layer(&window, &state.borrow()),
            BackLayer::TrashDirectory
        );
    }

    /// M7ak：别的页签残留的选中设备不参与判定，返回只回设备页签。
    #[test]
    fn back_layer_ignores_selection_kept_by_other_tabs() {
        init_headless_backend();
        let window = new_test_window();
        let state = back_state();
        let mut st = state.borrow_mut();
        st.selected_device = Some(DeviceId::from_bytes([0xab; 32]));
        st.trash_open = Some(7);
        st.selected = Some(MappingId::from_bytes([0x03; 16]));
        drop(st);

        window.set_tab(1);
        assert_eq!(back_layer(&window, &state.borrow()), BackLayer::Tab);
        window.set_tab(3);
        assert_eq!(
            back_layer(&window, &state.borrow()),
            BackLayer::TrashDirectory
        );
    }

    /// M7ak：返回键执行的是该层自己的动作回调，与界面按钮共用同一条路径。
    #[test]
    fn back_step_invokes_the_action_of_the_innermost_layer() {
        init_headless_backend();
        let window = new_test_window();
        show_sized(&window, 900.0, 600.0);
        let calls = wire_back_calls(&window);
        let state = back_state();
        let peer = DeviceId::from_bytes([0xab; 32]);
        let mapping_id = MappingId::from_bytes([0x03; 16]);

        // 移动端回收站 ⋯ 菜单：直接收起，不走回调。
        window.set_tab(3);
        window.set_trash_menu_open(true);
        assert_eq!(back_step(&window, &state), BackLayer::TrashMenu);
        assert!(!window.get_trash_menu_open());

        window.set_trash_selection_mode(true);
        assert_eq!(back_step(&window, &state), BackLayer::TrashSelection);
        assert_eq!(calls.trash_selection.get(), 1);

        window.set_trash_selection_mode(false);
        state.borrow_mut().trash_open = Some(7);
        assert_eq!(back_step(&window, &state), BackLayer::TrashDirectory);
        assert_eq!(calls.trash_back.get(), 1);

        state.borrow_mut().trash_open = None;
        window.set_tab(1);
        assert_eq!(back_step(&window, &state), BackLayer::Tab);
        assert_eq!(calls.tab.borrow().as_slice(), &[0]);

        // 预演 → 目录详情 → 设备详情。
        window.set_tab(0);
        window.set_mobile(true);
        {
            let mut st = state.borrow_mut();
            st.selected_device = Some(peer);
            st.selected = Some(mapping_id);
        }
        window.set_preview_open(true);
        assert_eq!(back_step(&window, &state), BackLayer::Preview);
        assert_eq!(calls.preview.get(), 1);

        window.set_preview_open(false);
        assert_eq!(back_step(&window, &state), BackLayer::Mapping);
        assert_eq!(calls.mapping.get(), 1);

        window.set_mobile(false);
        assert_eq!(back_step(&window, &state), BackLayer::Device);
        assert_eq!(calls.device.get(), 1);

        // 末级：设备页根由退出判定接手。
        state.borrow_mut().selected_device = None;
        assert_eq!(back_step(&window, &state), BackLayer::Quit);
        assert_eq!(calls.quit.get(), 1);
    }

    /// M7ak：设备页根按返回时，忙则弹退出确认；空闲直接退出（此处不触发，
    /// 否则会结束事件循环）。
    #[test]
    fn request_quit_confirms_while_sync_or_preview_is_running() {
        init_headless_backend();
        let window = new_test_window();
        let state = back_state();
        state.borrow_mut().syncing = true;
        request_quit(&window, &state);
        assert!(window.get_quit_confirm_open(), "同步中按返回应先确认");

        window.set_quit_confirm_open(false);
        state.borrow_mut().syncing = false;
        state.borrow_mut().previewing = true;
        request_quit(&window, &state);
        assert!(window.get_quit_confirm_open(), "检查变化中按返回应先确认");
    }

    /// 原生窗口没有“测试后端”句柄时标题栏同步必须是空操作。
    #[test]
    fn title_bar_sync_is_a_no_op_without_native_window() {
        init_headless_backend();
        let window = new_test_window();
        sync_title_bar(&window, true);
        sync_title_bar(&window, false);
    }

    /// 原生标题栏关闭不能绕过退出确认：同步或预演进行中先拦下关闭请求，
    /// 由退出确认框决定是否真正退出。
    #[test]
    fn native_close_confirms_while_sync_or_preview_is_running() {
        init_headless_backend();
        let window = new_test_window();
        let state = Rc::new(RefCell::new(UiState::default()));
        wire_close_request(&window, &state);
        show_sized(&window, 900.0, 600.0);
        let _ = window.window().take_snapshot();

        state.borrow_mut().syncing = true;
        window
            .window()
            .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        assert!(window.get_quit_confirm_open(), "同步中关闭原生窗口应先确认");

        window.set_quit_confirm_open(false);
        state.borrow_mut().syncing = false;
        state.borrow_mut().previewing = true;
        window
            .window()
            .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        assert!(window.get_quit_confirm_open(), "预演中关闭原生窗口应先确认");
    }

    /// 自定义对话框按 Esc 关闭；提交 / 配对进行中不响应，避免中途丢失状态。
    /// 自定义对话框在 Esc / Android 返回键下走同一条关闭路径；提交 / 配对
    /// 进行中不响应，避免请求已发出后界面状态与宿主不一致。
    fn assert_custom_dialogs_close_with(key: slint::platform::Key, label: &str) {
        init_headless_backend();
        let h = Harness::new();
        show_sized(&h.window, 900.0, 600.0);

        let mapping_cancels = Rc::new(Cell::new(0));
        {
            let flag = Rc::clone(&mapping_cancels);
            h.window
                .on_mapping_dialog_cancel(move || flag.set(flag.get() + 1));
        }
        h.window.set_dialog("delete".into());
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert_eq!(mapping_cancels.get(), 1, "映射对话框应响应 {label}");

        // 提交中：不关闭，避免请求已发出后界面状态与宿主不一致。
        h.window.set_dialog_busy(true);
        press_key(&h.window, key);
        assert_eq!(
            mapping_cancels.get(),
            1,
            "提交中的映射对话框不应响应 {label}"
        );
        h.window.set_dialog_busy(false);
        h.window.set_dialog("".into());

        let conflict_cancels = Rc::new(Cell::new(false));
        {
            let flag = Rc::clone(&conflict_cancels);
            h.window.on_conflict_dialog_cancel(move || flag.set(true));
        }
        h.window.set_conflict_dialog_open(true);
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert!(conflict_cancels.get(), "冲突对话框应响应 {label}");
        h.window.set_conflict_dialog_open(false);

        let delete_cancels = Rc::new(Cell::new(false));
        {
            let flag = Rc::clone(&delete_cancels);
            h.window.on_delete_dialog_cancel(move || flag.set(true));
        }
        h.window.set_delete_dialog_open(true);
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert!(delete_cancels.get(), "删除确认应响应 {label}");
        h.window.set_delete_dialog_open(false);

        // 清理应用数据确认同样只关闭当前浮层。
        h.window.set_dialog("clear-data".into());
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert_eq!(mapping_cancels.get(), 2, "清理确认应响应 {label}");
        h.window.set_dialog("".into());

        let pair_cancels = Rc::new(Cell::new(0));
        {
            let flag = Rc::clone(&pair_cancels);
            h.window.on_pair_cancel(move || flag.set(flag.get() + 1));
        }
        h.window.set_pairing(true);
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert_eq!(pair_cancels.get(), 1, "配对浮层应响应 {label}");

        h.window.set_pair_busy(true);
        press_key(&h.window, key);
        assert_eq!(pair_cancels.get(), 1, "配对进行中不应响应 {label}");
        h.window.set_pair_busy(false);
        h.window.set_pairing(false);

        // 退出确认：只取消，不能绕过确认直接退出。
        let quit_cancels = Rc::new(Cell::new(0));
        {
            let flag = Rc::clone(&quit_cancels);
            h.window.on_cancel_quit(move || flag.set(flag.get() + 1));
        }
        let quit_confirms = Rc::new(Cell::new(false));
        {
            let flag = Rc::clone(&quit_confirms);
            h.window.on_confirm_quit(move || flag.set(true));
        }
        h.window.set_quit_confirm_open(true);
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert_eq!(quit_cancels.get(), 1, "退出确认应响应 {label}");
        assert!(!quit_confirms.get(), "{label} 不能绕过退出确认直接退出");
        h.window.set_quit_confirm_open(false);

        // 目录选择器。
        let picker_cancels = Rc::new(Cell::new(0));
        {
            let flag = Rc::clone(&picker_cancels);
            h.window.on_picker_cancel(move || flag.set(flag.get() + 1));
        }
        h.window.set_picker_open(true);
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert_eq!(picker_cancels.get(), 1, "目录选择器应响应 {label}");
        h.window.set_picker_open(false);

        // 发现子窗口由键盘处理直接关闭，没有回调。
        h.window.set_discovery_open(true);
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert!(!h.window.get_discovery_open(), "发现子窗口应响应 {label}");

        // DialogShell（回收站删除确认）同样走这条全局路径。
        let trash_deletes = Rc::new(Cell::new(0));
        {
            let flag = Rc::clone(&trash_deletes);
            h.window
                .on_trash_cancel_delete(move || flag.set(flag.get() + 1));
        }
        h.window.set_trash_delete_open(true);
        let _ = h.window.window().take_snapshot();
        press_key(&h.window, key);
        assert_eq!(trash_deletes.get(), 1, "回收站删除确认应响应 {label}");
        h.window.set_trash_delete_open(false);
    }

    #[test]
    fn escape_closes_custom_dialogs() {
        assert_custom_dialogs_close_with(slint::platform::Key::Escape, "Esc");
    }

    /// M7aj：Android 返回键（`Key::Back`）与 Esc 走同一条关闭路径，
    /// 不能穿透到 Activity 把应用退出。
    #[test]
    fn android_back_closes_custom_dialogs_like_escape() {
        assert_custom_dialogs_close_with(slint::platform::Key::Back, "返回键");
    }

    /// 创建 / 接受映射的路径输入框打开即聚焦，Esc 仍会冒泡到对话框。
    #[test]
    fn create_dialog_focuses_path_input_and_keeps_escape() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        show_sized(&h.window, 900.0, 600.0);

        h.window.set_dialog("create".into());
        h.window.set_mapping_root("".into());
        let _ = h.window.window().take_snapshot();
        h.window
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: "D:/sync".into(),
            });
        assert_eq!(h.window.get_mapping_root(), "D:/sync");

        let cancelled = Rc::new(Cell::new(false));
        {
            let flag = Rc::clone(&cancelled);
            h.window.on_mapping_dialog_cancel(move || flag.set(true));
        }
        press_escape(&h.window);
        assert!(cancelled.get(), "输入框聚焦时 Esc 仍应取消对话框");
    }

    /// 手机端单栏：详情返回列表只改本地选择，不发宿主命令。
    #[test]
    fn clearing_mapping_selection_returns_to_list() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![accepted.clone()]));
        h.window.set_tab(0);
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        h.select(accepted.mapping_id);
        assert_eq!(
            h.window.get_selected_mapping(),
            accepted.mapping_id.to_hex()
        );

        clear_mapping_selection(&h.window, &mut h.state, &h.models);
        assert_eq!(h.window.get_selected_mapping(), "");
        assert_eq!(h.models.mappings.row_count(), 1);
    }

    /// 手机端（360×760）单栏布局：紧凑模式，选择 / 返回切换列表与详情。
    #[test]
    fn mobile_layout_uses_single_pane() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        h.apply(HostEvent::Peers(vec![displayed_peer(
            0xab,
            "laptop",
            "192.168.1.20:47001",
        )]));
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![accepted.clone()]));
        h.window.set_tab(0);
        show_sized(&h.window, 360.0, 760.0);
        let _ = h.window.window().take_snapshot();
        assert!(h.window.get_compact(), "手机端必须进入紧凑布局");

        h.window.set_tab(0);
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        show_sized(&h.window, 360.0, 760.0);
        let _ = h.window.window().take_snapshot();
        h.select(accepted.mapping_id);
        show_sized(&h.window, 360.0, 760.0);
        let _ = h.window.window().take_snapshot();
        assert_eq!(
            h.window.get_selected_mapping(),
            accepted.mapping_id.to_hex()
        );
    }

    /// 移动端单栏必须铺满窗口：底部导航的内容宽度曾把整列压到 224px，
    /// 320–360 宽的手机上右侧留下大片空白。
    #[test]
    fn mobile_column_fills_window_width() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        for (width, height) in [(360.0_f32, 760.0_f32), (500.0, 800.0)] {
            show_sized(&h.window, width, height);
            // 布局在渲染时结算；先渲染一帧再读度量。
            let _ = h.window.window().take_snapshot();
            assert_eq!(
                h.window.get_page_width(),
                width,
                "{width} 宽的手机窗口内容列没有铺满"
            );
        }
    }

    /// 移动端底部导航三个 Tab 必须等分底栏：NavTab 的内容宽度曾把它们压成
    /// 64px 靠左排列，360 宽的手机上右侧空出 144px。
    #[test]
    fn mobile_bottom_nav_tabs_split_bar_evenly() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        for (width, height) in [(360.0_f32, 760.0_f32), (500.0, 800.0)] {
            for (index, tab) in [(0_i32, 0_i32), (1, 1), (2, 3)] {
                h.window.set_tab(tab);
                let image = h.render(width, height);
                // 选中指示器固定贴在底栏最后两行，用主色像素定位 Tab 中心。
                let row = image.height() - 2;
                let xs: Vec<u32> = (0..image.width())
                    .filter(|x| is_teal(image.get_pixel(*x, row)))
                    .collect();
                let (first, last) = (
                    *xs.first().expect("底部导航没有渲染选中指示器"),
                    *xs.last().expect("底部导航没有渲染选中指示器"),
                );
                let center = (first + last) as f32 / 2.0;
                let expected = width * (index as f32 + 0.5) / 3.0;
                assert!(
                    (center - expected).abs() <= 2.0,
                    "{width} 宽时第 {} 个 Tab 没有等分底栏：中心 {center}，期望 {expected}",
                    index + 1
                );
            }
        }
    }

    /// 移动端不再常驻品牌顶栏：页面直接从状态栏安全区下方开始，把高度留给内容。
    #[test]
    fn mobile_pages_have_no_constant_top_bar() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        let image = h.render(360.0, 760.0);
        let [r, g, b, _] = image.get_pixel(0, 0).0;
        assert!(
            r < 250 && g < 250 && b < 250,
            "顶部不应再绘制白色品牌栏：rgb=({r}, {g}, {b})"
        );
        let title_top = (0..60).find(|y| {
            (0..120).any(|x| {
                let [r, g, b, _] = image.get_pixel(x, *y).0;
                u32::from(r) + u32::from(g) + u32::from(b) < 300
            })
        });
        assert!(
            title_top.is_some(),
            "页头标题应直接出现在顶部 60px 内，不被 52px 顶栏下推"
        );
    }

    /// 360 宽时「添加设备」列表行的操作按钮必须留在卡片内：
    /// 文本列不可压缩曾把「配对」按钮挤出卡片、压到滚动条上。
    #[test]
    fn discover_action_button_stays_inside_card_on_phone() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        h.apply(HostEvent::Peers(vec![
            displayed_peer(0xab, "laptop", "192.168.1.20:47001"),
            displayed_peer(0x01, "phone", "192.168.1.21:47001"),
        ]));
        h.window.set_discovery_open(true);
        let image = h.render(360.0, 760.0);
        // 卡片内容右边界 ≈ 308（16 对话框 + 24 内边距 + 280 卡片 − 12 卡片内边距），
        // 滚动条在 314 左右；按钮任何主色像素都不该越过 310。
        let action = teal_pixels(&image, 0, 360, 300, 650);
        assert!(!action.is_empty(), "没有找到列表行的主操作按钮");
        let right = action.iter().map(|(x, _)| *x).max().unwrap();
        assert!(right < 310, "「配对」按钮越过卡片内容右边界：x={right}");
    }

    /// 预演头部重排后，900×600 常规窗口要能看到 ≥5 行差异。
    #[test]
    fn preview_header_leaves_room_for_five_rows() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![accepted.clone()]));
        h.apply(connected_event(0xab, "laptop"));
        h.window.set_tab(0);
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        h.select(accepted.mapping_id);
        let items = (0..7)
            .map(|index| {
                item(
                    &format!("docs/reports/2026-12-plan-{index}.md"),
                    PreviewClass::RemoteOnly,
                    PreviewAction::Pull,
                    None,
                    Some(4096),
                )
            })
            .collect();
        h.apply(preview_event(
            accepted.mapping_id,
            loose_counts(),
            items,
            None,
        ));
        show_sized(&h.window, 900.0, 600.0);
        let _ = h.window.window().take_snapshot();

        let viewport = h.window.get_detail_viewport_height();
        let header = h.window.get_preview_header_height();
        let space = h.window.get_preview_list_space();
        let pitch = h.window.get_preview_row_pitch();
        assert!(header > 0.0, "预演头部高度未随布局更新");
        assert!(pitch > 0.0, "预演行距未随布局更新");
        eprintln!(
            "pane={} footer={} list={} header={}",
            h.window.get_preview_pane_height(),
            h.window.get_preview_footer_height(),
            space,
            header
        );
        assert!(
            space >= 5.0 * pitch,
            "常规窗口差异列表不足 5 行：viewport={viewport} header={header} list={space} pitch={pitch}"
        );

        // 最小窗口允许滚动，但头部与列表都必须有可用空间。
        show_sized(&h.window, 640.0, 420.0);
        let _ = h.window.window().take_snapshot();
        let space = h.window.get_preview_list_space();
        eprintln!(
            "min list={space} header={}",
            h.window.get_preview_header_height()
        );
        assert!(space > 0.0, "640×420 下不能把差异列表压没");
    }

    /// 预演面板里的按钮必须能被鼠标点中（面板已包在 ScrollView 里）。
    #[test]
    fn preview_actions_respond_to_pointer() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![accepted.clone()]));
        h.apply(connected_event(0xab, "laptop"));
        h.window.set_tab(0);
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        h.select(accepted.mapping_id);
        h.apply(preview_event(
            accepted.mapping_id,
            loose_counts(),
            vec![item(
                "docs/reports/2026-12-plan.md",
                PreviewClass::RemoteOnly,
                PreviewAction::Pull,
                None,
                Some(4096),
            )],
            None,
        ));
        show_sized(&h.window, 900.0, 600.0);

        let fired = Rc::new(Cell::new(false));
        let flag = Rc::clone(&fired);
        h.window.on_leave_preview(move || flag.set(true));

        // 面板布局可能随字体微调：在预演页脚「取消」按钮附近扫描。
        'probe: for y in (515..=565).step_by(4) {
            for x in (600..=880).step_by(8) {
                let (x, y) = (f64::from(x) as f32, f64::from(y) as f32);
                click_at(&h.window, x, y);
                if fired.get() {
                    break 'probe;
                }
            }
        }
        assert!(fired.get(), "预演面板内的按钮必须响应鼠标点击");
    }

    /// 尚未选择本机目录的对方共享：只能从「我的目录」选择，且不可用项带原因。
    #[test]
    fn unset_peer_mapping_selects_from_my_directories() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0x01, "phone")]));
        let pending = mapping(0x03, 0x01, false, false, false, SyncMode::Strict);
        let mut mirror = mapping(0x04, 0x01, false, true, false, SyncMode::Loose);
        mirror.root = Some(PathBuf::from("D:/sync/busy"));
        h.apply(HostEvent::Mappings(vec![pending.clone(), mirror]));
        h.apply(HostEvent::Directories(vec![
            share(7, "docs", "D:/sync/docs", false, 1, 0),
            share(8, "busy", "D:/sync/busy", true, 1, 1),
            DirectoryView {
                directory_id: 9,
                name: "local".to_owned(),
                root: PathBuf::from("D:/sync/local"),
                published: false,
                paused: false,
                peer_count: 0,
                mapping_count: 0,
                mirror_count: 1,
                pending_trash: 0,
                excluded_count: 0,
            },
        ]));
        h.apply(connection_event(0x01, "phone", false));
        h.window.set_tab(0);
        h.open_device(DeviceId::from_bytes([0x01; 32]));
        h.select(pending.mapping_id);
        h.window.set_dialog("pick-root".into());
        refresh_views(&h.window, &h.state, &h.models);

        assert_eq!(h.models.directory_options.row_count(), 3);
        let first = h.models.directory_options.row_data(0).unwrap();
        assert!(first.selectable);
        assert_eq!(first.select_hint, "");
        let second = h.models.directory_options.row_data(1).unwrap();
        assert!(!second.selectable, "已被其他镜像占用的目录不可选");
        assert_eq!(second.select_hint, "已被使用");
        assert!(!second.shared, "暂停的共享在界面上视为未共享");
        let third = h.models.directory_options.row_data(2).unwrap();
        assert!(third.selectable);
        assert_eq!(third.state, "未共享");

        // 当前映射已选择的目录显示“正在使用”，同样不可重复选择。
        let dirs = vec![share(7, "docs", "D:/sync/docs", false, 1, 0)];
        let current = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        let rows = directory_option_rows(
            &dirs,
            std::slice::from_ref(&current),
            Some(&current),
            "D:/sync/docs",
        );
        assert!(!rows[0].selectable);
        assert!(!rows[0].selected, "不可选项不使用选中态强调");
        assert_eq!(rows[0].select_hint, "正在使用");
    }

    #[test]
    fn pairing_and_trust_events_drive_the_window_state() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        assert_eq!(harness.window.get_device_id(), "1111111111111111…");
        assert_eq!(harness.window.get_protection(), "DPAPI");
        assert!(!harness.window.get_pairing());

        let peer_id = DeviceId::from_bytes([0xab; 32]);
        let discovered = displayed_peer(0xab, "peer", "192.168.1.20:47001");
        harness.apply(HostEvent::Peers(vec![discovered.clone()]));
        assert_eq!(harness.models.peers.row_count(), 1);
        assert_eq!(harness.models.peers.row_data(0).unwrap().title, "peer");
        assert_eq!(harness.window.get_nearby_count(), 1);

        // 短码到达：浮层打开，界面按 3 + 3 分组显示。
        harness.apply(HostEvent::PairCode {
            peer: peer_id,
            name: "peer".to_owned(),
            code: "042817".to_owned(),
        });
        assert!(harness.window.get_pairing());
        assert_eq!(harness.window.get_pair_code(), "042 817");
        assert_eq!(harness.window.get_pair_title(), "与 peer 配对");
        assert_eq!(harness.window.get_status(), "配对短码：042 817");

        // 配对中的发现事件不得覆盖短码状态行。
        harness.apply(HostEvent::Peers(vec![discovered]));
        assert_eq!(harness.window.get_status(), "配对短码：042 817");

        harness.apply(HostEvent::Paired {
            peer: peer_id,
            name: "peer".to_owned(),
            initiator: true,
        });
        assert!(!harness.window.get_pairing());
        assert_eq!(harness.window.get_status(), "已配对：peer");

        // 信任列表到达后，该设备从「附近设备」移出（已配对设备在设备页管理）。
        harness.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: peer_id,
            name: "peer".to_owned(),
            paired_at: Some(now_ms() - 60_000),
            last_seen_at: None,
            last_addr: None,
        }]));
        assert_eq!(harness.models.trusted.row_count(), 1);
        assert_eq!(harness.models.peers.row_count(), 0);
        assert_eq!(harness.window.get_nearby_count(), 1);

        // 连接 / 断开复位按钮状态。
        harness.apply(connected_event(0xab, "peer"));
        assert!(harness.window.get_connected());
        assert_eq!(harness.window.get_connected_name(), "peer");

        harness.apply(HostEvent::Disconnected {
            peer: peer_id,
            detail: "已断开".to_owned(),
        });
        assert!(!harness.window.get_connected());
        assert!(!harness.window.get_connecting());
    }

    #[test]
    fn inbound_service_keeps_local_actions_and_connection_status() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let accepted = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![accepted.clone()]));
        // 入站服务中：本机不发起同步，但本地映射与回收站操作不受影响。
        harness.apply(connection_event(0xab, "peer", false));
        assert!(harness.window.get_mapping_actions_enabled());
        assert_eq!(
            harness.window.get_status(),
            "对端已连接：peer（192.168.1.20:47001）"
        );

        // 打开「回收站」页签：不再出现会话期禁用提示，也不抢状态行。
        harness.window.set_tab(3);
        harness.apply(HostEvent::Mappings(vec![accepted]));
        assert_eq!(
            harness.window.get_status(),
            "对端已连接：peer（192.168.1.20:47001）"
        );

        // 离开「回收站」页签：页内提示为空，状态行仍然不变。
        harness.window.set_tab(0);
        harness.apply(HostEvent::Peers(vec![displayed_peer(
            0xab,
            "peer",
            "192.168.1.20:47001",
        )]));
        assert_eq!(
            harness.window.get_status(),
            "对端已连接：peer（192.168.1.20:47001）"
        );
    }

    #[test]
    fn disconnect_keeps_local_shared_directories_manageable() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let local = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![local.clone()]));
        harness.apply(HostEvent::Directories(vec![share(
            7,
            "docs",
            "D:/sync/docs",
            false,
            1,
            1,
        )]));
        harness.apply(connected_event(0xab, "laptop"));
        assert!(harness.window.get_mapping_actions_enabled());

        harness.apply(HostEvent::Disconnected {
            peer: DeviceId::from_bytes([0xab; 32]),
            detail: "连接断开".to_owned(),
        });
        assert_eq!(harness.state.mappings.len(), 1);
        assert_eq!(harness.state.directories.len(), 1);
        assert_eq!(harness.models.directories.row_count(), 1);
        assert_eq!(harness.models.directories.row_data(0).unwrap().id, "7");
        assert!(harness.window.get_mapping_actions_enabled());
        assert!(!harness.window.get_connected());
    }

    #[test]
    fn disconnected_status_names_the_local_initiator() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(connected_event(0xab, "peer"));
        harness.apply(HostEvent::Disconnected {
            peer: DeviceId::from_bytes([0xab; 32]),
            detail: "本机主动断开".to_owned(),
        });
        assert_eq!(harness.window.get_status(), "已断开：本机主动断开");
        assert_eq!(harness.window.get_status_kind(), 2);
        assert_eq!(
            harness.window.get_toast(),
            "",
            "连接断开只保留通知条一条可见通道"
        );
    }

    /// 常驻通知条出现时，同因或此前的瞬时 Toast 必须退场，不能同屏叠两条提示。
    #[test]
    fn notice_bar_replaces_pending_toast_instead_of_stacking() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let peer = DeviceId::from_bytes([0xab; 32]);

        // 对端清空数据后重配：先弹配对成功 Toast，紧接着旧连接断开。
        h.apply(HostEvent::Paired {
            peer,
            name: "peer".to_owned(),
            initiator: true,
        });
        assert!(h.window.get_toast().contains("已配对"));
        h.apply(HostEvent::Disconnected {
            peer,
            detail: "配对完成，正在重新连接".to_owned(),
        });
        assert_eq!(h.window.get_status_kind(), 2);
        assert_eq!(
            h.window.get_toast(),
            "",
            "断开通知条出现后旧配对 Toast 不得滞留"
        );

        // 入站配对确认失败：宿主先发 PairRequestClosed（Toast）再发 PairFailed。
        h.apply(HostEvent::PairRequestClosed {
            peer,
            detail: "短码不一致".to_owned(),
        });
        assert_eq!(h.window.get_toast(), "短码不一致");
        h.apply(HostEvent::PairFailed {
            detail: "短码不一致".to_owned(),
        });
        assert_eq!(h.window.get_status_kind(), 3);
        assert!(h.window.get_status().contains("配对失败"));
        assert_eq!(h.window.get_toast(), "", "失败的红色通知条不得叠同因 Toast");

        // 规则保存的乐观 Toast 之后到达写入失败通知：成功 Toast 不能留在屏上。
        show_toast(&h.window, &mut h.state, "已排除", false);
        h.apply(HostEvent::Error {
            detail: "写入失败".to_owned(),
        });
        assert_eq!(h.window.get_status_kind(), 3);
        assert_eq!(h.window.get_toast(), "");
    }

    /// 提示是悬浮层：出现 / 关闭都不改变页面内容位置，不把页头与列表推下去。
    /// 用「添加设备」按钮的纵坐标作为页面内容位置基准。
    #[test]
    fn notice_overlay_does_not_shift_page_content() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());

        let action_top = |image: &image::RgbaImage| {
            let action = teal_pixels(image, 600, 900, 0, 600);
            assert!(!action.is_empty(), "页面缺少「添加设备」按钮");
            *action.iter().map(|(_, y)| y).min().unwrap()
        };
        let before = action_top(&harness.render(900.0, 600.0));

        harness.apply(HostEvent::Error {
            detail: "连接超时：对端无响应，设备可能已离线".to_owned(),
        });
        assert_eq!(harness.window.get_status_kind(), 3);
        let with_notice = action_top(&harness.render(900.0, 600.0));
        assert_eq!(
            before, with_notice,
            "提示条把页面内容推了下去：无提示 y={before}，有提示 y={with_notice}"
        );

        // 关闭提示同样不能让内容跳一下。
        dismiss_notice(&harness.window, &harness.state);
        let after = action_top(&harness.render(900.0, 600.0));
        assert_eq!(
            after, before,
            "关闭提示后页面内容位置变化：{after} != {before}"
        );
    }

    /// 侧栏状态摘要只占一行：长错误曾把「本机」与「退出」挤出侧栏。
    #[test]
    fn long_status_keeps_sidebar_footer_visible() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.window.set_status(
            "连接失败：证书链校验未通过，对端证书与信任库中的设备身份不一致，请删除后重新配对。"
                .repeat(8)
                .into(),
        );
        harness.window.set_status_kind(3);

        let _ = harness.render(900.0, 600.0);
        let height = harness.window.get_session_card_height();
        assert!(
            height > 0.0 && height < 120.0,
            "侧栏会话卡片被长状态撑高：height={height}"
        );
    }

    /// 预演失败摘要必须铺满右栏：没有统计卡片时，隐式 max-width 曾把
    /// 长错误挤成一条窄列。
    #[test]
    fn summary_error_notice_fills_the_preview_pane() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![accepted.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.open_device(DeviceId::from_bytes([0xab; 32]));
        harness.select(accepted.mapping_id);
        harness.apply(preview_event(
            accepted.mapping_id,
            PreviewCounts::default(),
            Vec::new(),
            None,
        ));
        harness.apply(HostEvent::Error {
            detail:
                "同步失败：证书链校验未通过，对端证书与信任库中的设备身份不一致，请删除后重新配对。"
                    .repeat(8),
        });
        assert!(harness.window.get_summary_open());

        let _ = harness.render(900.0, 600.0);
        let width = harness.window.get_summary_notice_width();
        assert!(width > 300.0, "预演失败提示被挤成窄列：width={width}");
    }

    #[test]
    fn mapping_dialog_completion_restores_connection_status() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(connection_event(0xab, "peer", true));
        assert_eq!(
            harness.window.get_status(),
            "已连接：peer（192.168.1.20:47001）"
        );

        // 模拟本地共享提交：对话框关闭后状态行回到真实结果。
        harness.window.set_dialog("create".into());
        harness.window.set_dialog_busy(true);
        harness.window.set_status("正在保存共享设置……".into());
        harness.state.dialog_pending = true;

        harness.apply(HostEvent::Mappings(Vec::new()));

        assert_eq!(harness.window.get_dialog(), "");
        assert!(!harness.window.get_dialog_busy());
        assert_eq!(harness.window.get_status(), "已添加到我的目录");
        // 已连接时侧栏不显示状态行，Toast 是唯一可见反馈。
        assert_eq!(harness.window.get_toast(), "已添加到我的目录");
    }

    /// 宽屏未连接时侧栏状态行可见，同文 Toast 不再重复弹出。
    #[test]
    fn mapping_dialog_completion_skips_duplicate_toast_when_status_line_visible() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_dialog("create".into());
        h.window.set_dialog_busy(true);
        h.window.set_status("正在保存共享设置……".into());
        h.state.dialog_pending = true;

        h.apply(HostEvent::Mappings(Vec::new()));

        assert_eq!(h.window.get_status(), "已添加到我的目录");
        assert_eq!(h.window.get_status_kind(), 1);
        assert_eq!(
            h.window.get_toast(),
            "",
            "状态行已显示同文结果时不再叠 Toast"
        );
    }

    #[test]
    fn pair_failure_closes_overlay_and_clears_cancel_state() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.window.set_pairing(true);

        harness.apply(HostEvent::PairFailed {
            detail: "短码不一致".to_owned(),
        });
        assert!(!harness.window.get_pairing());
        assert_eq!(harness.window.get_status_kind(), 3);
        // 失败只留红色通知条；同文 Toast 不再叠一层（取消是例外：状态行清空，
        // 没有页内落点，才用 Toast 告知）。
        assert!(harness.window.get_status().contains("短码不一致"));
        assert_eq!(harness.window.get_toast(), "");

        // 用户取消后，失败事件同样关闭浮层，但按“已取消”而不是错误提示。
        harness.window.set_pairing(true);
        harness.window.set_pair_cancelling(true);
        harness.apply(HostEvent::PairFailed {
            detail: "配对已取消".to_owned(),
        });
        assert!(!harness.window.get_pairing());
        assert_eq!(harness.window.get_status(), "");
        assert_eq!(harness.window.get_status_kind(), 0);
        assert!(!harness.window.get_status_error());
        assert_eq!(harness.window.get_toast(), "已取消配对");
    }

    #[test]
    fn pair_request_only_hints_and_groups_into_add_device_list() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let peer = DeviceId::from_bytes([0xab; 32]);
        harness.apply(HostEvent::Peers(vec![displayed_peer(
            0xab,
            "laptop",
            "192.168.1.20:47001",
        )]));

        harness.apply(HostEvent::PairRequest {
            peer,
            name: "laptop".to_owned(),
            code: "042817".to_owned(),
        });

        // 不弹配对浮层，只留下提示、计数与请求行。
        assert!(!harness.window.get_pairing());
        assert_eq!(harness.window.get_pair_request_count(), 1);
        assert!(!harness.window.get_pair_request_busy());
        assert_eq!(harness.models.pair_requests.row_count(), 1);
        let request = harness.models.pair_requests.row_data(0).unwrap();
        assert_eq!(request.title, "laptop");
        assert_eq!(request.prefix, "ab".repeat(8));
        assert_eq!(request.code, "042 817");
        assert!(harness.window.get_toast().contains("请求配对"));
        // 请求设备从“附近设备”移出，避免重复显示。
        assert_eq!(harness.models.peers.row_count(), 0);

        // 关闭请求后回到普通发现列表。
        harness.apply(HostEvent::PairRequestClosed {
            peer,
            detail: "已拒绝配对请求".to_owned(),
        });
        assert_eq!(harness.window.get_pair_request_count(), 0);
        assert_eq!(harness.models.pair_requests.row_count(), 0);
        assert_eq!(harness.models.peers.row_count(), 1);
        assert!(!harness.window.get_pairing());
    }

    #[test]
    fn pair_request_dialog_renders_without_pairing_overlay() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Peers(vec![displayed_peer(
            0xab,
            "laptop",
            "192.168.1.20:47001",
        )]));
        harness.apply(HostEvent::PairRequest {
            peer: DeviceId::from_bytes([0xab; 32]),
            name: "laptop".to_owned(),
            code: "042817".to_owned(),
        });
        harness.window.set_discovery_open(true);
        show_sized(&harness.window, 900.0, 600.0);
        let buffer = harness.window.window().take_snapshot().unwrap();
        assert!(buffer.width() > 0 && buffer.height() > 0);
        assert!(!harness.window.get_pairing());

        harness.window.set_mobile(true);
        apply_layout_flags(&harness.window, 360.0, 760.0);
        harness
            .window
            .window()
            .set_size(slint::LogicalSize::new(360.0, 760.0));
        let buffer = harness.window.window().take_snapshot().unwrap();
        assert!(buffer.width() > 0 && buffer.height() > 0);
    }

    /// 入站请求的常驻提示必须保持单行：手机上曾用多行 Notice，提示条本身
    /// 会换行占掉一大块原本属于列表的纵向空间。打开「添加设备」后提示条让位。
    #[test]
    fn pair_request_hint_stays_compact_and_steps_aside_for_dialog() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::PairRequest {
            peer: DeviceId::from_bytes([0xab; 32]),
            name: "laptop".to_owned(),
            code: "042817".to_owned(),
        });

        for (mobile, width, height) in [(false, 900.0, 600.0), (true, 360.0, 760.0)] {
            harness.window.set_mobile(mobile);
            show_sized(&harness.window, width, height);
            let _ = harness.window.window().take_snapshot();
            let hint = harness.window.get_pair_hint_height();
            assert!(
                (hint - 32.0).abs() < 0.5,
                "{width}x{height} 配对提示条没有保持单行紧凑高度：{hint}"
            );
            let viewport_with_hint = harness.window.get_detail_viewport_height();

            // 子窗口已经展示请求行，提示条不再重复占位，把空间还给列表。
            harness.window.set_discovery_open(true);
            let _ = harness.window.window().take_snapshot();
            let viewport_with_dialog = harness.window.get_detail_viewport_height();
            assert!(
                viewport_with_dialog >= viewport_with_hint + 31.0,
                "{width}x{height} 打开添加设备后提示条仍占位：{viewport_with_hint} -> {viewport_with_dialog}"
            );

            harness.window.set_discovery_open(false);
            let _ = harness.window.window().take_snapshot();
            assert!(
                (harness.window.get_detail_viewport_height() - viewport_with_hint).abs() < 0.5,
                "{width}x{height} 关闭添加设备后提示条没有恢复"
            );
        }
    }

    /// 「添加设备」子窗口不超出可见区域；正文整块共享滚动条，
    /// 小窗口下把溢出的内容交给滚动条，而不是压扁或裁掉请求行与按钮。
    #[test]
    fn pair_request_dialog_fits_minimum_windows() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Peers(vec![
            displayed_peer(0xab, "laptop", "192.168.1.20:47001"),
            displayed_peer(0x01, "phone", "192.168.1.21:47001"),
            displayed_peer(0x02, "tablet", "192.168.1.22:47001"),
        ]));
        harness.apply(HostEvent::PairRequest {
            peer: DeviceId::from_bytes([0xab; 32]),
            name: "laptop".to_owned(),
            code: "042817".to_owned(),
        });
        harness.window.set_discovery_open(true);

        for (mobile, width, height) in [
            (false, 900.0, 600.0),
            (false, 640.0, 420.0),
            (true, 360.0, 760.0),
            (true, 320.0, 640.0),
        ] {
            harness.window.set_mobile(mobile);
            show_sized(&harness.window, width, height);
            let _ = harness.window.window().take_snapshot();
            let panel = harness.window.get_discovery_panel_height();
            let content = harness.window.get_discovery_content_height();
            let viewport = harness.window.get_discovery_viewport_height();
            let available = height - 40.0;
            assert!(panel > 0.0, "{width}x{height} 子窗口没有渲染");
            assert!(content > 0.0, "{width}x{height} 子窗口正文高度未结算");
            assert!(viewport > 0.0, "{width}x{height} 子窗口正文可视区未结算");
            assert!(
                panel <= available + 1.0,
                "{width}x{height} 子窗口超出窗口：panel={panel} available={available}"
            );
            assert!(
                viewport <= panel + 0.5,
                "{width}x{height} 正文可视区超出面板：viewport={viewport} panel={panel}"
            );
            // 正文自然高度不低于可视区：内容不被压缩，溢出时改由滚动条承载。
            assert!(
                content + 0.5 >= viewport,
                "{width}x{height} 正文被压到可视区以下：content={content} viewport={viewport}"
            );
            if height < SHORT_HEIGHT {
                assert!(
                    content > viewport + 0.5,
                    "{width}x{height} 溢出正文没有进入共享滚动条：content={content} viewport={viewport}"
                );
            }
        }
    }

    /// 「添加设备」子窗口放大到 800 宽并提供上限高度；附近设备多时整块正文
    /// 共用一个滚动条，不再把设备列表挤进三行的小列表。
    #[test]
    fn discovery_dialog_grows_and_shares_one_scrollbar() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Peers(
            (0..8)
                .map(|index| {
                    displayed_peer(
                        0x10 + index,
                        &format!("peer-{index}"),
                        &format!("192.168.1.{}:47001", 20 + index),
                    )
                })
                .collect(),
        ));
        harness.window.set_discovery_open(true);
        show_sized(&harness.window, 900.0, 600.0);
        let _ = harness.window.window().take_snapshot();

        let width = harness.window.get_discovery_panel_width();
        let panel = harness.window.get_discovery_panel_height();
        let content = harness.window.get_discovery_content_height();
        let viewport = harness.window.get_discovery_viewport_height();
        assert!(
            (width - 800.0).abs() < 0.5,
            "900 宽窗口下子窗口应放大到 800 宽：{width}"
        );
        assert!(
            (panel - 560.0).abs() < 0.5,
            "900×600 下子窗口应取可用高度上限 560：{panel}"
        );
        assert!(
            viewport > 0.0 && viewport < panel,
            "正文可视区应小于面板：viewport={viewport} panel={panel}"
        );
        assert!(
            content > viewport,
            "八个附近设备应超出可视区并由共享滚动条承载：content={content} viewport={viewport}"
        );
    }

    /// 已配对设备只留在设备页：「添加设备」不再列它，连接入口转到设备详情。
    #[test]
    fn paired_device_connects_from_detail_after_leaving_discovery() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Peers(vec![displayed_peer(
            0xab,
            "laptop",
            "192.168.1.20:47001",
        )]));
        h.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: DeviceId::from_bytes([0xab; 32]),
            name: "laptop".to_owned(),
            paired_at: Some(1_000_000),
            last_seen_at: None,
            last_addr: Some("192.168.1.20:47001".to_owned()),
        }]));
        assert_eq!(
            h.models.peers.row_count(),
            0,
            "已配对设备不应出现在「添加设备」的附近设备里"
        );
        assert_eq!(h.window.get_nearby_count(), 1);

        h.window.set_tab(0);
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        let image = h.render(900.0, 600.0);
        // 详情左栏地址行右侧的连接按钮：主色填充，点击必须带上设备前缀与最近地址。
        let hits = teal_pixels(&image, 300, 480, 50, 120);
        assert!(!hits.is_empty(), "设备详情缺少连接按钮");
        let (x, y) = hits[hits.len() / 2];

        let fired = Rc::new(RefCell::new(None::<(String, String)>));
        let sink = Rc::clone(&fired);
        h.window.on_connect_trusted(move |prefix, addr, _title| {
            *sink.borrow_mut() = Some((prefix.to_string(), addr.to_string()));
        });
        click_at(&h.window, x as f32, y as f32);
        assert_eq!(
            fired.borrow().clone(),
            Some(("ab".repeat(8), "192.168.1.20:47001".to_owned())),
            "详情页连接按钮必须发出连接请求"
        );
    }

    #[test]
    fn paired_event_removes_matching_pair_request() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let peer = DeviceId::from_bytes([0xab; 32]);
        harness.apply(HostEvent::PairRequest {
            peer,
            name: "laptop".to_owned(),
            code: "042817".to_owned(),
        });
        harness.window.set_pair_request_busy(true);
        harness.state.pair_request_busy = true;

        harness.apply(HostEvent::Paired {
            peer,
            name: "laptop".to_owned(),
            initiator: false,
        });
        assert_eq!(harness.window.get_pair_request_count(), 0);
        assert!(!harness.window.get_pair_request_busy());
        assert!(!harness.state.pair_request_busy);
        assert!(
            harness.state.pending_auto_connect.is_none(),
            "被动接受的请求不应反向拨号"
        );
    }

    #[test]
    fn matching_paired_event_queues_auto_connect_for_initiated_pairing() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let peer = DeviceId::from_bytes([0xab; 32]);
        let fallback = HostTarget::Direct("192.168.1.99:47001".parse().unwrap());
        harness.state.pair_connect_after = Some(("ab".repeat(8), fallback));

        harness.apply(HostEvent::Paired {
            peer,
            name: "laptop".to_owned(),
            initiator: true,
        });
        assert_eq!(harness.state.auto_connect_peer, Some(peer));
        assert!(
            harness.state.pending_auto_connect.is_none(),
            "必须等信任列表带回最近地址后再拨号"
        );

        harness.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: peer,
            name: "laptop".to_owned(),
            paired_at: Some(now_ms()),
            last_seen_at: None,
            last_addr: Some("192.168.1.20:47001".to_owned()),
        }]));
        assert_eq!(
            harness.state.pending_auto_connect,
            Some(HostTarget::Direct("192.168.1.20:47001".parse().unwrap()))
        );
        assert!(harness.state.pair_connect_after.is_none());
        assert!(harness.state.auto_connect_peer.is_none());
    }

    /// 对端清空数据后仍信任本机：本机在普通连接里补完配对没有用户配对目标，
    /// 同样要在配对成功并断开旧连接后自动回连。
    #[test]
    fn re_pair_completion_without_pair_target_auto_connects_after_disconnect() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let peer = DeviceId::from_bytes([0xab; 32]);
        let addr = "192.168.1.20:47001".parse().unwrap();
        assert!(harness.state.pair_connect_after.is_none());

        harness.apply(HostEvent::Paired {
            peer,
            name: "laptop".to_owned(),
            initiator: true,
        });
        assert_eq!(harness.state.auto_connect_peer, Some(peer));
        harness.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: peer,
            name: "laptop".to_owned(),
            paired_at: Some(now_ms()),
            last_seen_at: None,
            last_addr: Some("192.168.1.20:47001".to_owned()),
        }]));
        assert_eq!(
            harness.state.pending_auto_connect,
            Some(HostTarget::Direct(addr)),
        );

        harness.apply(HostEvent::Disconnected {
            peer,
            detail: "配对完成，正在重新连接".to_owned(),
        });
        assert_eq!(
            harness.state.pending_auto_connect,
            Some(HostTarget::Direct("192.168.1.20:47001".parse().unwrap())),
            "配对成功后的旧连接断开不得清掉自动回连"
        );
    }

    #[test]
    fn server_side_of_simultaneous_pairing_does_not_auto_connect() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let peer = DeviceId::from_bytes([0xef; 32]);
        harness.state.pair_connect_after = Some((
            "ef".repeat(8),
            HostTarget::Direct("192.168.1.30:47001".parse().unwrap()),
        ));

        harness.apply(HostEvent::Paired {
            peer,
            name: "peer".to_owned(),
            initiator: false,
        });
        assert!(
            harness.state.auto_connect_peer.is_none(),
            "同时配对时只有 client 一侧拨号，server 一侧不能重复连接"
        );

        harness.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: peer,
            name: "peer".to_owned(),
            paired_at: Some(now_ms()),
            last_seen_at: None,
            last_addr: Some("192.168.1.30:47002".to_owned()),
        }]));
        assert!(harness.state.pending_auto_connect.is_none());
    }

    #[test]
    fn auto_connect_falls_back_to_pairing_target_without_last_addr() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let peer = DeviceId::from_bytes([0xcd; 32]);
        let fallback = HostTarget::Direct("10.0.0.7:47001".parse().unwrap());
        harness.state.pair_connect_after = Some(("cd".repeat(8), fallback.clone()));

        harness.apply(HostEvent::Paired {
            peer,
            name: "phone".to_owned(),
            initiator: true,
        });
        harness.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: peer,
            name: "phone".to_owned(),
            paired_at: Some(now_ms()),
            last_seen_at: None,
            last_addr: None,
        }]));
        assert_eq!(harness.state.pending_auto_connect, Some(fallback));
    }

    /// 授权撤销是可解释状态：目录仍可见，但不能再预演 / 浏览，
    /// 界面给出“已暂停”和撤销原因，而不是空列表或裸错误码。
    #[test]
    fn revoked_mapping_is_paused_and_blocks_preview() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let revoked = mapping(0x03, 0xab, false, true, true, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![revoked.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.select(revoked.mapping_id);

        assert!(harness.window.get_selected_revoked());
        assert_eq!(harness.window.get_selected_state(), "已暂停");
        assert!(!harness.window.get_selected_ready());
        assert!(
            !harness.window.get_selected_can_preview(),
            "授权撤销后不能再发起预演"
        );
    }

    #[test]
    fn mapping_rows_label_state_origin_and_selection() {
        let peer = DeviceId::from_bytes([0xab; 32]);
        let unset = mapping(0x01, 0xab, false, false, false, SyncMode::Loose);
        let ready = mapping(0x02, 0xab, false, true, false, SyncMode::Strict);
        let local = mapping(0x04, 0xab, true, true, false, SyncMode::Loose);

        // 设备详情只列对方共享的目录；本端物化映射不出现在设备详情。
        let rows = device_mapping_rows(
            &[unset.clone(), ready.clone(), local],
            peer,
            Some(ready.mapping_id),
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "docs", "接收端只看到共享目录名称");
        assert_eq!(rows[0].role, "对方共享给我");
        assert_eq!(rows[0].state, "已共享", "不再区分待接受与就绪");
        assert_eq!(rows[0].root, "未选择本机目录");
        assert!(!rows[0].selected);
        assert_eq!(rows[0].meta, "合并 · 已共享");
        assert_eq!(rows[1].title, "docs");
        assert_eq!(rows[1].role, "对方共享给我");
        assert_eq!(rows[1].state, "已共享");
        assert!(rows[1].selected);

        // 本机页：以本地目录为单位，标题是本机目录名。
        let dirs = vec![
            share(9, "docs", "D:/sync/docs", false, 2, 2),
            share(10, "old", "D:/sync/old", true, 1, 1),
            share(11, "new", "D:/sync/new", false, 0, 0),
            DirectoryView {
                directory_id: 12,
                name: "local".to_owned(),
                root: PathBuf::from("D:/sync/local"),
                published: false,
                paused: false,
                peer_count: 0,
                mapping_count: 0,
                mirror_count: 0,
                pending_trash: 0,
                excluded_count: 0,
            },
        ];
        let rows = directory_rows(&dirs, Some(9));
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].title, "docs");
        assert_eq!(rows[0].role, "共享给所有已配对设备（2 台）");
        assert_eq!(rows[0].meta, "2 条映射");
        assert_eq!(rows[0].state, "已共享");
        assert!(rows[0].shared);
        assert!(rows[0].selected);
        assert_eq!(rows[1].state, "已暂停");
        assert!(!rows[1].shared);
        assert_eq!(rows[2].role, "尚未共享给任何设备");
        assert_eq!(rows[2].state, "已共享");
        assert_eq!(rows[2].meta, "");
        assert_eq!(rows[3].state, "未共享");
        assert_eq!(rows[3].role, "仅保存在本机");
        assert!(!rows[3].shared);

        let revoked = mapping(0x03, 0xab, false, true, true, SyncMode::Loose);
        let rows = device_mapping_rows(std::slice::from_ref(&revoked), peer, None);
        assert_eq!(rows[0].state, "已暂停");
    }

    #[test]
    fn directory_rows_disable_remove_with_reason() {
        let active = share(1, "active", "D:/sync/active", false, 1, 1);
        let paused = share(2, "paused", "D:/sync/paused", true, 1, 1);
        let mut mirrored = share(3, "mirror", "D:/sync/mirror", false, 0, 0);
        mirrored.published = false;
        mirrored.mirror_count = 1;
        let mut trashed = share(4, "trash", "D:/sync/trash", false, 0, 0);
        trashed.published = false;
        trashed.pending_trash = 1;
        let rows = directory_rows(&[active, paused, mirrored, trashed], None);
        assert!(!rows[0].can_remove);
        assert_eq!(rows[0].remove_hint, "先关闭共享");
        assert!(rows[1].can_remove, "暂停的共享可移除，同时删除出向关系");
        assert_eq!(rows[1].remove_hint, "");
        assert!(!rows[2].can_remove);
        assert_eq!(rows[2].remove_hint, "正在作为本机目录使用，不能移除");
        assert!(!rows[3].can_remove);
        assert_eq!(rows[3].remove_hint, "回收站还有该目录的条目");
        assert_eq!(rows[2].role, "作为对方目录的本机同步目标");
        assert_eq!(rows[2].meta, "1 个镜像");
        assert_eq!(rows[3].role, "仅保存在本机");
    }

    #[test]
    fn remote_files_event_fills_the_selected_mapping_only() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let selected = MappingId::from_bytes([0x02; 16]);
        let other = MappingId::from_bytes([0x03; 16]);
        harness.state.selected = Some(selected);

        harness.apply(HostEvent::RemoteFiles(RemoteFilesView {
            mapping_id: selected,
            entries: vec![
                RemoteFileView {
                    path: PathBuf::from("docs"),
                    kind: EntryKind::Dir,
                    size: 0,
                },
                RemoteFileView {
                    path: PathBuf::from("docs/plan.md"),
                    kind: EntryKind::File,
                    size: 2048,
                },
                RemoteFileView {
                    path: PathBuf::from("readme.txt"),
                    kind: EntryKind::File,
                    size: 12,
                },
            ],
            error: None,
        }));
        let remote = harness.state.remote.as_ref().expect("应保存对方清单");
        assert_eq!(remote.entries.len(), 3);
        assert!(!remote.loading);
        assert!(remote.error.is_none());
        assert!(
            harness.models.remote_files.row_count() == 2,
            "默认只展开根级"
        );
        assert!(harness.window.get_remote_summary().as_str() == "1 个目录 · 2 个文件 · 2.0 KiB");

        // 迟到的其他映射事件不得覆盖当前详情。
        harness.apply(HostEvent::RemoteFiles(RemoteFilesView {
            mapping_id: other,
            entries: vec![RemoteFileView {
                path: PathBuf::from("stale.txt"),
                kind: EntryKind::File,
                size: 1,
            }],
            error: None,
        }));
        assert_eq!(
            harness
                .state
                .remote
                .as_ref()
                .expect("仍保留当前清单")
                .entries
                .len(),
            3
        );
    }

    #[test]
    fn remote_tree_rows_expand_collapse_and_count() {
        fn dir(path: &str) -> RemoteFileView {
            RemoteFileView {
                path: PathBuf::from(path),
                kind: EntryKind::Dir,
                size: 0,
            }
        }
        fn file(path: &str, size: u64) -> RemoteFileView {
            RemoteFileView {
                path: PathBuf::from(path),
                kind: EntryKind::File,
                size,
            }
        }

        let entries = vec![
            file("readme.txt", 5),
            dir("docs"),
            file("docs/guide.md", 10),
            dir("docs/nested"),
            file("docs/nested/note.txt", 3),
            file("a.txt", 1),
            dir("empty"),
        ];
        let mut expanded = HashSet::new();
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &IgnoreRules::default(),
            &HashSet::new(),
            &HashSet::new(),
            RemoteFilter::All,
        );
        assert_eq!(tree.dir_count, 3);
        assert_eq!(tree.file_count, 4);
        assert_eq!(tree.total_bytes, 19);
        assert!(!tree.truncated);
        assert_eq!(
            tree.rows
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["docs", "empty", "a.txt", "readme.txt"],
            "根级先目录后文件，默认全部折叠"
        );
        assert!(tree.rows.iter().all(|row| row.depth == 0));
        assert_eq!(tree.rows[0].id, 1, "目录行的 id 指向原始清单条目");
        assert_eq!(tree.rows[0].detail, "2 项");
        assert_eq!(tree.rows[1].detail, "0 项");
        assert_eq!(tree.rows[2].detail, "1 B");

        expanded.insert(PathBuf::from("docs"));
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &IgnoreRules::default(),
            &HashSet::new(),
            &HashSet::new(),
            RemoteFilter::All,
        );
        assert_eq!(
            tree.rows
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["docs", "nested", "guide.md", "empty", "a.txt", "readme.txt"]
        );
        assert_eq!(tree.rows[0].depth, 0);
        assert!(tree.rows[0].expanded);
        assert_eq!(tree.rows[1].depth, 1);
        assert_eq!(tree.rows[2].depth, 1);
        assert_eq!(tree.rows[3].depth, 0);

        expanded.insert(PathBuf::from("docs/nested"));
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &IgnoreRules::default(),
            &HashSet::new(),
            &HashSet::new(),
            RemoteFilter::All,
        );
        let note = tree
            .rows
            .iter()
            .find(|row| row.name == "note.txt")
            .expect("展开嵌套目录后应出现 note.txt");
        assert_eq!(note.depth, 2);
        assert_eq!(note.detail, "3 B");
    }

    #[test]
    fn remote_tree_marks_ignored_entries_and_their_ancestors() {
        fn dir(path: &str) -> RemoteFileView {
            RemoteFileView {
                path: PathBuf::from(path),
                kind: EntryKind::Dir,
                size: 0,
            }
        }
        fn file(path: &str, size: u64) -> RemoteFileView {
            RemoteFileView {
                path: PathBuf::from(path),
                kind: EntryKind::File,
                size,
            }
        }
        fn key(path: &str) -> PathKey {
            PathBytes::from_utf8(path)
                .unwrap()
                .key(localsync_platform::path_style())
        }

        let entries = vec![
            dir("docs"),
            file("docs/keep.txt", 1),
            file("docs/a.txt", 2),
            dir("other"),
            file("other/x.txt", 3),
        ];
        let ignored_key = key("docs/a.txt");
        let ignores = IgnoreRules::new([ignored_key.clone()]);
        let exact: HashSet<PathKey> = [ignored_key].into_iter().collect();

        let mut expanded = HashSet::new();
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &ignores,
            &exact,
            &HashSet::new(),
            RemoteFilter::All,
        );
        let docs = tree
            .rows
            .iter()
            .find(|row| row.name == "docs")
            .expect("根级应有 docs");
        assert!(!docs.ignored, "目录本身没有被忽略");
        assert!(
            docs.contains_ignored,
            "目录含被忽略的子项时必须提示，避免用户误以为会整体同步"
        );
        assert!(docs.selectable, "全部视图中的未忽略行都可勾选");
        let other = tree
            .rows
            .iter()
            .find(|row| row.name == "other")
            .expect("根级应有 other");
        assert!(!other.contains_ignored);

        expanded.insert(PathBuf::from("docs"));
        let ignored_tree = remote_tree_rows(
            &entries,
            &expanded,
            &ignores,
            &exact,
            &HashSet::new(),
            RemoteFilter::Ignored,
        );
        let a = ignored_tree
            .rows
            .iter()
            .find(|row| row.name == "a.txt")
            .expect("已忽略视图应看到规则行");
        assert!(a.ignored);
        assert!(a.selectable, "规则正好落在该行，可勾选取消忽略");
        assert!(
            !ignored_tree.rows.iter().any(|row| row.name == "keep.txt"),
            "已忽略视图隐藏未忽略的兄弟文件"
        );
        let all_tree = remote_tree_rows(
            &entries,
            &expanded,
            &ignores,
            &exact,
            &HashSet::new(),
            RemoteFilter::All,
        );
        let keep = all_tree
            .rows
            .iter()
            .find(|row| row.name == "keep.txt")
            .expect("全部视图应显示未忽略的兄弟文件");
        assert!(!keep.ignored);
        assert!(
            !all_tree.rows.iter().any(|row| row.name == "a.txt"),
            "全部视图不显示已忽略文件"
        );

        // 忽略整个目录后，树中的全部子项都标为已忽略，但只有目录本身可取消。
        let folder_key = key("docs");
        let folder_rules = IgnoreRules::new([folder_key.clone()]);
        let folder_exact: HashSet<PathKey> = [folder_key.clone()].into_iter().collect();
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &folder_rules,
            &folder_exact,
            &HashSet::new(),
            RemoteFilter::Ignored,
        );
        let docs = tree.rows.iter().find(|row| row.name == "docs").unwrap();
        assert!(docs.ignored && docs.selectable);
        let keep = tree.rows.iter().find(|row| row.name == "keep.txt").unwrap();
        assert!(keep.ignored, "子项继承目录规则");
        assert!(!keep.selectable, "子项没有自己的规则，不能直接取消");

        // 父子规则同时存在（先忽略子项、再忽略整个目录）时，子项仍不可单独取消：
        // 取消后它还会被父规则覆盖，界面不应给出会失效的入口。
        let keep_key = key("docs/keep.txt");
        let nested_exact: HashSet<PathKey> = [folder_key, keep_key].into_iter().collect();
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &folder_rules,
            &nested_exact,
            &HashSet::new(),
            RemoteFilter::Ignored,
        );
        let keep = tree.rows.iter().find(|row| row.name == "keep.txt").unwrap();
        assert!(keep.ignored);
        assert!(!keep.selectable, "父规则仍覆盖该行，不能选择取消");
    }

    #[test]
    fn remote_tree_filters_by_ignored_state_and_keeps_ancestors() {
        fn dir(path: &str) -> RemoteFileView {
            RemoteFileView {
                path: PathBuf::from(path),
                kind: EntryKind::Dir,
                size: 0,
            }
        }
        fn file(path: &str, size: u64) -> RemoteFileView {
            RemoteFileView {
                path: PathBuf::from(path),
                kind: EntryKind::File,
                size,
            }
        }
        fn key(path: &str) -> PathKey {
            PathBytes::from_utf8(path)
                .unwrap()
                .key(localsync_platform::path_style())
        }

        let entries = vec![
            dir("docs"),
            file("docs/keep.txt", 1),
            file("docs/a.txt", 2),
            dir("other"),
            file("other/x.txt", 3),
        ];
        let ignored_key = key("docs/a.txt");
        let ignores = IgnoreRules::new([ignored_key.clone()]);
        let exact: HashSet<PathKey> = [ignored_key].into_iter().collect();
        let mut expanded = HashSet::new();
        expanded.insert(PathBuf::from("docs"));

        let names = |filter| {
            remote_tree_rows(
                &entries,
                &expanded,
                &ignores,
                &exact,
                &HashSet::new(),
                filter,
            )
            .rows
            .iter()
            .map(|row| row.name.to_string())
            .collect::<Vec<_>>()
        };

        assert_eq!(
            names(RemoteFilter::All),
            ["docs", "keep.txt", "other"],
            "全部：隐藏规则子树，保留未忽略的兄弟项"
        );
        assert_eq!(
            names(RemoteFilter::Ignored),
            ["docs", "a.txt"],
            "已忽略：只保留规则子树与通向它的父目录"
        );

        // 汇总按完整清单统计，不随过滤器变化。
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &ignores,
            &exact,
            &HashSet::new(),
            RemoteFilter::All,
        );
        assert_eq!(tree.dir_count, 2);
        assert_eq!(tree.file_count, 3);
        assert_eq!(tree.total_bytes, 6);
        assert_eq!(tree.ignored_count, 1);
    }

    #[test]
    fn global_name_filters_are_marked_ignored_in_the_remote_tree() {
        fn dir(path: &str) -> RemoteFileView {
            RemoteFileView {
                path: PathBuf::from(path),
                kind: EntryKind::Dir,
                size: 0,
            }
        }
        fn file(path: &str, size: u64) -> RemoteFileView {
            RemoteFileView {
                path: PathBuf::from(path),
                kind: EntryKind::File,
                size,
            }
        }

        let entries = vec![
            dir("docs"),
            file("docs/keep.txt", 1),
            file("docs/Thumbs.db", 2),
        ];
        let mut state = UiState {
            name_filters: vec!["Thumbs.db".to_owned()],
            ..UiState::default()
        };
        let (ignores, exact) = remote_ignore_sets(&state);
        assert!(exact.is_empty(), "名称过滤不是关系路径规则");
        let mut expanded = HashSet::new();
        expanded.insert(PathBuf::from("docs"));
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &ignores,
            &exact,
            &HashSet::new(),
            RemoteFilter::All,
        );
        assert!(
            !tree.rows.iter().any(|row| row.name == "Thumbs.db"),
            "同名条目应按名称过滤隐藏"
        );
        let docs = tree.rows.iter().find(|row| row.name == "docs").unwrap();
        assert!(docs.contains_ignored, "父目录提示含被过滤内容");
        assert!(tree.rows.iter().any(|row| row.name == "keep.txt"));

        let ignored = remote_tree_rows(
            &entries,
            &expanded,
            &ignores,
            &exact,
            &HashSet::new(),
            RemoteFilter::Ignored,
        );
        let row = ignored
            .rows
            .iter()
            .find(|row| row.name == "Thumbs.db")
            .expect("已忽略视图应显示按名称过滤的文件");
        assert!(row.ignored);
        assert!(
            !row.selectable,
            "名称过滤只能在过滤卡片移除，不能在对方目录里单独恢复"
        );

        state.name_filters.clear();
        let (ignores, _) = remote_ignore_sets(&state);
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &ignores,
            &HashSet::new(),
            &HashSet::new(),
            RemoteFilter::All,
        );
        assert!(tree.rows.iter().any(|row| row.name == "Thumbs.db"));
    }

    #[test]
    fn global_name_filters_follow_platform_case_normalization() {
        let entries = vec![
            RemoteFileView {
                path: PathBuf::from("docs"),
                kind: EntryKind::Dir,
                size: 0,
            },
            RemoteFileView {
                path: PathBuf::from("docs/Thumbs.db"),
                kind: EntryKind::File,
                size: 2,
            },
        ];
        let state = UiState {
            name_filters: vec!["thumbs.db".to_owned()],
            ..UiState::default()
        };
        let (ignores, exact) = remote_ignore_sets(&state);
        let mut expanded = HashSet::new();
        expanded.insert(PathBuf::from("docs"));
        let tree = remote_tree_rows(
            &entries,
            &expanded,
            &ignores,
            &exact,
            &HashSet::new(),
            RemoteFilter::All,
        );
        let docs = tree.rows.iter().find(|row| row.name == "docs").unwrap();
        let thumb = tree.rows.iter().find(|row| row.name == "Thumbs.db");
        if localsync_platform::path_style() == PathStyle::Insensitive {
            assert!(thumb.is_none(), "大小写不敏感平台应折叠大小写后命中过滤");
            assert!(docs.contains_ignored, "父目录提示含被过滤内容");
        } else {
            let thumb = thumb.expect("大小写敏感平台不同大小写是不同名称");
            assert!(!thumb.ignored);
            assert!(!docs.contains_ignored);
        }
    }

    #[test]
    fn local_name_filter_card_updates_from_events_and_clears_with_app_data() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_tab(1);
        show_sized(&h.window, 900.0, 600.0);
        // 先渲染空页并下发一次目录建立高度基线，再下发名称验证过滤卡片参与布局。
        let _ = h.window.window().take_snapshot();
        h.apply(HostEvent::Directories(vec![
            share(7, "docs", "D:/sync/docs", false, 1, 1),
            share(8, "photos", "D:/sync/photos", false, 1, 1),
            share(9, "music", "D:/sync/music", false, 1, 1),
            share(10, "archive", "D:/sync/archive", false, 1, 1),
        ]));
        let _ = h.window.window().take_snapshot();
        h.apply(HostEvent::NameFilters(vec![
            "Thumbs.db".to_owned(),
            "desktop.ini".to_owned(),
        ]));
        assert_eq!(h.state.name_filters.len(), 2);
        assert_eq!(h.models.name_filters.row_count(), 2);
        assert_eq!(
            h.models.name_filters.row_data(0).unwrap().name.as_str(),
            "Thumbs.db"
        );
        let _ = h.window.window().take_snapshot();
        assert!(
            h.window.get_local_content_height() > 0.0,
            "过滤卡片应参与本机页布局"
        );

        // 操作中的状态提示在列表事件到达后收敛为可读结果。
        h.state.pending_status = Some(PendingStatus::UpdateNameFilters);
        h.window.set_status("正在更新过滤名称……".into());
        h.apply(HostEvent::NameFilters(vec!["Thumbs.db".to_owned()]));
        assert_eq!(h.models.name_filters.row_count(), 1);
        assert_eq!(h.window.get_status(), "过滤名称已更新；下次同步时生效");
        assert_eq!(h.models.name_filter_chips.row_count(), 1);
        assert_eq!(h.window.get_name_filters_overflow(), 0);
        assert!(!h.window.get_name_filters_expanded());

        h.apply(HostEvent::AppDataCleared {
            peer_name: PeerName::new("laptop").unwrap(),
            trash_failed: 0,
            trash_error: None,
        });
        assert!(h.state.name_filters.is_empty());
        assert_eq!(h.models.name_filters.row_count(), 0);
    }

    #[test]
    fn name_filters_wrap_into_three_lines_with_expand_more_and_collapse() {
        let names: Vec<String> = (0..20)
            .map(|index| format!("long-file-name-{index:02}.tmp"))
            .collect();

        // 纯布局：移动端卡宽 304 下按内容宽度换行，并把末尾幽灵 chip 算入 3 行。
        let metrics = name_filter_metrics(&names, NAME_FILTER_ADD_WIDTH, 304.0);
        assert!(
            metrics.visible > 0 && metrics.visible < names.len(),
            "移动端卡宽应折叠并保留可见标签：visible={}",
            metrics.visible
        );
        assert_eq!(metrics.visible + metrics.overflow, names.len());
        assert!(
            metrics.total_lines > NAME_FILTER_MAX_LINES,
            "长列表必然溢出 3 行"
        );
        assert!(metrics.collapsed_lines <= NAME_FILTER_MAX_LINES);
        assert_eq!(name_filter_flow_height(1), 28.0);
        assert_eq!(
            name_filter_flow_height(NAME_FILTER_MAX_LINES),
            96.0,
            "3 行 = 3 × 28px + 2 × 6px，不额外留白"
        );
        // 名称按内容自适应宽度，长名称到上限截断并由 Tooltip 显示全名。
        assert!(name_filter_chip_width("a.tmp") < name_filter_chip_width("a-longer-name.tmp"));
        assert_eq!(
            name_filter_chip_width(&"x".repeat(500)),
            NAME_FILTER_CHIP_MAX_WIDTH
        );
        assert_eq!(name_filter_input_width("a"), NAME_FILTER_INPUT_MIN_WIDTH);
        assert!(name_filter_input_width("long-filter-name.tmp") > name_filter_input_width("a.tmp"));
        let wide = name_filter_metrics(&names[..2], NAME_FILTER_ADD_WIDTH, 1200.0);
        assert_eq!((wide.visible, wide.overflow, wide.total_lines), (2, 0, 1));

        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_tab(1);
        show_sized(&h.window, 900.0, 700.0);
        let _ = h.window.window().take_snapshot();
        h.apply(HostEvent::NameFilters(names.clone()));
        let _ = h.window.window().take_snapshot();
        let visible_count = h.models.name_filter_chips.row_count();
        let first_width = h.models.name_filter_chips.row_data(0).unwrap().width;
        assert!(first_width > 0.0);
        let overflow_count = h.window.get_name_filters_overflow();
        assert!(
            visible_count > 0 && visible_count < 20,
            "默认应折叠并保留可见标签：visible={visible_count}"
        );
        assert_eq!(visible_count + usize::try_from(overflow_count).unwrap(), 20);
        assert!(!h.window.get_name_filters_expanded());
        assert_eq!(
            h.window.get_name_filters_flow_height(),
            96.0,
            "折叠时标签流高度固定在 3 行"
        );
        let collapsed_height = h.window.get_local_content_height();

        // 展开后全部标签参与流式换行，页面内容高度随之增加；仍可收起。
        toggle_name_filters(&h.window, &mut h.state, &h.models);
        let _ = h.window.window().take_snapshot();
        assert_eq!(h.models.name_filter_chips.row_count(), 20);
        assert!(h.window.get_name_filters_expanded());
        assert!(
            h.window.get_name_filters_flow_height() > 96.0,
            "展开后标签流按全量行数增高"
        );
        let expanded_height = h.window.get_local_content_height();
        assert!(
            expanded_height > collapsed_height,
            "展开更多后应显示更多标签行：collapsed={collapsed_height} expanded={expanded_height}"
        );
        toggle_name_filters(&h.window, &mut h.state, &h.models);
        let _ = h.window.window().take_snapshot();
        assert!(!h.window.get_name_filters_expanded());
        assert_eq!(h.window.get_local_content_height(), collapsed_height);
    }

    #[test]
    fn remote_filter_drives_rows_summary_and_empty_text() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));

        let ignored_key = PathBytes::from_utf8("docs/a.txt")
            .unwrap()
            .key(localsync_platform::path_style());
        let mut mapping = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        mapping.ignored_paths = vec![localsync_engine::IgnoredPathView {
            path: PathBuf::from("docs/a.txt"),
            path_key: ignored_key,
        }];
        h.apply(HostEvent::Mappings(vec![mapping.clone()]));
        h.state.selected = Some(mapping.mapping_id);
        h.apply(HostEvent::RemoteFiles(RemoteFilesView {
            mapping_id: mapping.mapping_id,
            entries: vec![
                RemoteFileView {
                    path: PathBuf::from("docs"),
                    kind: EntryKind::Dir,
                    size: 0,
                },
                RemoteFileView {
                    path: PathBuf::from("docs/a.txt"),
                    kind: EntryKind::File,
                    size: 2,
                },
                RemoteFileView {
                    path: PathBuf::from("docs/keep.txt"),
                    kind: EntryKind::File,
                    size: 1,
                },
            ],
            error: None,
        }));
        h.state
            .remote
            .as_mut()
            .unwrap()
            .expanded
            .insert(PathBuf::from("docs"));

        h.state.remote_filter = RemoteFilter::All;
        refresh_remote_view(&h.window, &h.state, &h.models);
        assert_eq!(h.window.get_remote_filter(), 0);
        assert!(
            h.window.get_remote_summary().contains("已不同步 1 项"),
            "汇总仍要提示被过滤掉的数量：{}",
            h.window.get_remote_summary()
        );
        let names: Vec<String> = (0..h.models.remote_files.row_count())
            .filter_map(|index| h.models.remote_files.row_data(index))
            .map(|row| row.name.to_string())
            .collect();
        assert_eq!(names, ["docs", "keep.txt"]);

        h.state.remote_filter = RemoteFilter::Ignored;
        refresh_remote_view(&h.window, &h.state, &h.models);
        assert_eq!(h.window.get_remote_filter(), 1);
        let names: Vec<String> = (0..h.models.remote_files.row_count())
            .filter_map(|index| h.models.remote_files.row_data(index))
            .map(|row| row.name.to_string())
            .collect();
        assert_eq!(names, ["docs", "a.txt"]);
        assert_eq!(h.window.get_remote_empty_text(), "没有已不同步的条目");

        // 规则被删除后仍停在“已忽略”视图：列表为空，但过滤入口不能消失，
        // 否则用户无法切回“全部”。
        h.state.mappings[0].ignored_paths.clear();
        refresh_remote_view(&h.window, &h.state, &h.models);
        assert_eq!(h.models.remote_files.row_count(), 0);
        assert!(h.window.get_remote_has_entries());
        assert_eq!(h.window.get_remote_empty_text(), "没有已不同步的条目");
    }

    #[test]
    fn batch_ignore_collapses_selected_descendants() {
        let paths = vec![
            PathBuf::from("docs/keep.txt"),
            PathBuf::from("docs"),
            PathBuf::from("root.txt"),
            PathBuf::from("docs/a.txt"),
            PathBuf::from("root.txt"),
        ];
        assert_eq!(
            collapse_selected_paths(paths),
            vec![PathBuf::from("docs"), PathBuf::from("root.txt")],
            "选中目录后不再为后代重复写规则，重复路径只保留一条"
        );
    }

    #[test]
    fn remote_selection_is_scoped_to_the_filter_and_visible_rows() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));

        let ignored_key = PathBytes::from_utf8("docs/a.txt")
            .unwrap()
            .key(localsync_platform::path_style());
        let mut mapping = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        mapping.ignored_paths = vec![localsync_engine::IgnoredPathView {
            path: PathBuf::from("docs/a.txt"),
            path_key: ignored_key,
        }];
        h.apply(HostEvent::Mappings(vec![mapping.clone()]));
        h.state.selected = Some(mapping.mapping_id);
        h.state.remote_open = true;
        h.apply(HostEvent::RemoteFiles(RemoteFilesView {
            mapping_id: mapping.mapping_id,
            entries: vec![
                RemoteFileView {
                    path: PathBuf::from("docs"),
                    kind: EntryKind::Dir,
                    size: 0,
                },
                RemoteFileView {
                    path: PathBuf::from("docs/a.txt"),
                    kind: EntryKind::File,
                    size: 2,
                },
                RemoteFileView {
                    path: PathBuf::from("docs/keep.txt"),
                    kind: EntryKind::File,
                    size: 1,
                },
                RemoteFileView {
                    path: PathBuf::from("root.txt"),
                    kind: EntryKind::File,
                    size: 4,
                },
            ],
            error: None,
        }));
        h.state
            .remote
            .as_mut()
            .unwrap()
            .expanded
            .insert(PathBuf::from("docs"));
        refresh_remote_view(&h.window, &h.state, &h.models);

        let row_id = |name: &str| {
            (0..h.models.remote_files.row_count())
                .filter_map(|index| h.models.remote_files.row_data(index))
                .find(|row| row.name == name)
                .map_or_else(|| panic!("缺少行 {name}"), |row| row.id)
        };
        assert_eq!(h.window.get_remote_selected_count(), 0);
        assert_eq!(h.window.get_remote_selectable_count(), 3);
        assert!(!h.window.get_remote_all_selected());

        // “全部”视图：勾选目录后，顶部按钮按选择个数批量操作。
        toggle_remote_selection(&h.window, &mut h.state, &h.models, row_id("docs"));
        assert_eq!(h.window.get_remote_selected_count(), 1);
        assert!(
            h.window.get_remote_summary().contains("已选 1 项"),
            "选择数量并入标题汇总：{}",
            h.window.get_remote_summary()
        );
        let docs = h
            .models
            .remote_files
            .row_data(0)
            .expect("docs 应在根级第一行");
        assert!(docs.selected);
        select_all_remote(&h.window, &mut h.state, &h.models);
        assert_eq!(h.window.get_remote_selected_count(), 3);
        assert!(h.window.get_remote_all_selected());
        assert!(
            h.window.get_remote_summary().contains("已选 3 项"),
            "选择数量并入标题汇总：{}",
            h.window.get_remote_summary()
        );

        // 收起目录后，后代选择失效；目录本身与同级的根文件仍然选中。
        toggle_remote_row(&h.window, &mut h.state, &h.models, row_id("docs"));
        assert_eq!(h.window.get_remote_selected_count(), 2);
        assert!(
            !h.state
                .remote
                .as_ref()
                .unwrap()
                .selection
                .contains(Path::new("docs/keep.txt")),
            "不可见的后代不能继续参与批量操作"
        );
        select_all_remote(&h.window, &mut h.state, &h.models);
        assert_eq!(
            h.window.get_remote_selected_count(),
            0,
            "已全选时再点一次应清除"
        );

        // 切换过滤器清空选择；已忽略视图只允许规则行被勾选。
        set_remote_filter(&h.window, &mut h.state, &h.models, RemoteFilter::Ignored);
        assert_eq!(h.window.get_remote_selected_count(), 0);
        let ignored_docs = h.models.remote_files.row_data(0).expect("祖先目录仍保留");
        assert_eq!(ignored_docs.name, "docs");
        assert!(!ignored_docs.selectable, "祖先目录只是入口，不可取消");
        toggle_remote_selection(&h.window, &mut h.state, &h.models, ignored_docs.id);
        assert_eq!(h.window.get_remote_selected_count(), 0);
        h.state
            .remote
            .as_mut()
            .unwrap()
            .expanded
            .insert(PathBuf::from("docs"));
        refresh_remote_view(&h.window, &h.state, &h.models);
        toggle_remote_selection(&h.window, &mut h.state, &h.models, row_id("a.txt"));
        assert_eq!(h.window.get_remote_selected_count(), 1);

        let (ignores, exact) = remote_ignore_sets(&h.state);
        let remote = h.state.remote.as_ref().unwrap();
        assert_eq!(
            remote_selected_paths(
                &remote.entries,
                &remote.expanded,
                &remote.selection,
                &ignores,
                &exact,
                RemoteFilter::Ignored,
            ),
            vec![PathBuf::from("docs/a.txt")],
            "批量取消只提交规则正好落在选中行且未被祖先覆盖的路径"
        );
    }

    /// 文件结构卡片默认折叠：选中映射只显示标题与汇总，展开后树行仍在；
    /// 离开目录详情时重新回到折叠。
    #[test]
    fn remote_panel_defaults_collapsed_and_toggles_without_dropping_rows() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));

        let mapping = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![mapping.clone()]));
        h.state.selected = Some(mapping.mapping_id);
        h.apply(HostEvent::RemoteFiles(RemoteFilesView {
            mapping_id: mapping.mapping_id,
            entries: vec![
                RemoteFileView {
                    path: PathBuf::from("docs"),
                    kind: EntryKind::Dir,
                    size: 0,
                },
                RemoteFileView {
                    path: PathBuf::from("readme.txt"),
                    kind: EntryKind::File,
                    size: 12,
                },
            ],
            error: None,
        }));

        assert!(!h.window.get_remote_open(), "选中映射后文件结构应默认折叠");
        let rows = h.models.remote_files.row_count();
        assert_eq!(rows, 2, "折叠只隐藏面板，清单仍已就绪");

        toggle_remote_open(&h.window, &mut h.state, &h.models);
        assert!(h.window.get_remote_open(), "点标题应展开文件结构");
        assert_eq!(
            h.models.remote_files.row_count(),
            rows,
            "展开 / 收起不重建清单"
        );

        toggle_remote_open(&h.window, &mut h.state, &h.models);
        assert!(!h.window.get_remote_open());

        h.state.remote_open = true;
        refresh_remote_view(&h.window, &h.state, &h.models);
        clear_remote(&h.window, &mut h.state, &h.models);
        assert!(!h.window.get_remote_open(), "离开目录详情后回到折叠");
    }

    #[test]
    fn connected_device_list_opens_device_detail_and_scopes_mappings() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![
            trusted(0xab, "laptop"),
            trusted(0x01, "phone"),
        ]));
        let local = mapping(0x02, 0xab, false, false, false, SyncMode::Loose);
        let peer = mapping(0x03, 0x01, true, true, false, SyncMode::Strict);
        h.apply(HostEvent::Mappings(vec![local.clone(), peer]));
        h.apply(HostEvent::Directories(vec![share(
            7,
            "docs",
            "D:/sync/docs",
            false,
            2,
            1,
        )]));
        h.apply(connected_event(0xab, "laptop"));

        // 主界面是持久设备列表：已连接设备置顶并带方向，离线设备仍在。
        assert_eq!(h.models.trusted.row_count(), 2);
        let row = h.models.trusted.row_data(0).unwrap();
        assert_eq!(row.title, "laptop");
        assert!(row.connected);
        assert!(row.online);
        assert_eq!(row.direction, "本机发起");
        assert_eq!(row.summary, "1 个共享目录");
        let offline = h.models.trusted.row_data(1).unwrap();
        assert_eq!(offline.title, "phone");
        assert!(!offline.connected);
        assert!(!offline.online);

        // 进入详情后只显示该设备共享给本机的目录；本机页只列本端公开目录。
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        assert_eq!(h.window.get_peer_title(), "laptop");
        assert!(h.window.get_peer_online());
        assert!(h.window.get_peer_connected());
        assert_eq!(h.models.mappings.row_count(), 1);
        assert_eq!(
            h.models.mappings.row_data(0).unwrap().id,
            local.mapping_id.to_hex()
        );
        assert_eq!(h.models.directories.row_count(), 1);

        // 断开后设备仍在列表中，详情保留离线状态与目录。
        h.apply(HostEvent::Disconnected {
            peer: DeviceId::from_bytes([0xab; 32]),
            detail: "连接断开".to_owned(),
        });
        assert_eq!(h.models.trusted.row_count(), 2);
        let laptop = h.models.trusted.row_data(0).unwrap();
        assert_eq!(laptop.title, "laptop");
        assert!(!laptop.connected);
        assert!(!h.window.get_peer_online());
        assert!(!h.window.get_peer_connected());
        assert_eq!(h.models.mappings.row_count(), 1);
    }

    #[test]
    fn mappings_event_adds_remote_row_without_reconnect() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        h.apply(HostEvent::Mappings(Vec::new()));
        h.apply(connected_event(0xab, "laptop"));
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        assert_eq!(h.models.mappings.row_count(), 0);

        // 会话内收到新列表（对端新增共享）：详情列表直接多一行，不需要重连。
        let added = mapping(0x03, 0xab, false, false, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![added.clone()]));
        assert_eq!(h.models.mappings.row_count(), 1);
        let row = h.models.mappings.row_data(0).unwrap();
        assert_eq!(row.id, added.mapping_id.to_hex());
        assert_eq!(row.title, "docs");
        assert_eq!(h.window.get_peer_mapping_count(), 1);

        // 对端删除：新列表到达后行消失，详情不留悬挂选择。
        h.state.selected = Some(added.mapping_id);
        h.apply(HostEvent::Mappings(Vec::new()));
        assert_eq!(h.models.mappings.row_count(), 0);
        assert_eq!(h.state.selected, None);
    }

    #[test]
    fn discovery_modal_closes_on_connect_and_ready() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_discovery_open(true);
        h.apply(connected_event(0xab, "laptop"));
        assert!(!h.window.get_discovery_open());

        h.window.set_discovery_open(true);
        h.apply(ready_event());
        assert!(!h.window.get_discovery_open());
    }

    #[test]
    fn switching_tabs_keeps_window_size() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.show().unwrap();
        h.window
            .window()
            .set_size(slint::LogicalSize::new(1600.0, 1000.0));
        let before = h.window.window().size();
        for tab in [1, 2, 3, 0] {
            h.window.set_tab(tab);
            let _ = h.window.window().take_snapshot();
            assert_eq!(
                h.window.window().size(),
                before,
                "tab {tab} changed window size"
            );
        }
    }

    /// 侧边导航：点击三个入口分别发出 0 / 1 / 3；上下方向键按 设备 → 本机 → 回收站 循环。
    #[test]
    fn sidebar_navigation_switches_pages_by_pointer_and_keys() {
        init_headless_backend();
        let h = Harness::new();
        show_sized(&h.window, 900.0, 600.0);
        let _ = h.window.window().take_snapshot();

        let hits = Rc::new(RefCell::new(Vec::new()));
        {
            let sink = Rc::clone(&hits);
            h.window
                .on_switch_tab(move |index| sink.borrow_mut().push(index));
        }

        // 导航项的纵向位置随字体微调：自上而下扫描，命中顺序即导航顺序。
        let mut order: Vec<i32> = Vec::new();
        for y in (60..=260).step_by(6) {
            hits.borrow_mut().clear();
            click_at(&h.window, 60.0, f64::from(y) as f32);
            for index in hits.borrow().iter().copied() {
                if order.last() != Some(&index) {
                    order.push(index);
                }
            }
        }
        assert_eq!(
            order,
            vec![0, 1, 3],
            "侧边导航点击顺序应为 设备 / 本机 / 回收站"
        );

        // 方向键：点击后焦点落在被点的导航项上，上下键按当前页签移动并首尾相接。
        for (tab, down, up) in [(0, 1, 3), (1, 3, 0), (3, 0, 1)] {
            h.window.set_tab(tab);
            click_at(&h.window, 60.0, 120.0);
            hits.borrow_mut().clear();
            press_key(&h.window, slint::platform::Key::DownArrow);
            press_key(&h.window, slint::platform::Key::UpArrow);
            assert_eq!(
                *hits.borrow(),
                vec![down, up],
                "页签 {tab} 的方向键顺序不对"
            );
        }
    }

    /// 主按钮（实心强调色）获得键盘焦点时必须有可见焦点环；
    /// 焦点环与填充同色时 Tab 到页头「添加设备」会看不到当前位置。
    #[test]
    fn focused_primary_button_draws_a_visible_ring() {
        init_headless_backend();
        let h = Harness::new();
        show_sized(&h.window, 900.0, 600.0);
        let _ = h.window.window().take_snapshot();

        let is_accent = |pixel: &image::Rgba<u8>| {
            let [r, g, b, _] = pixel.0;
            r < 60 && (60..160).contains(&g) && b < 140
        };
        let unfocused = h.render(900.0, 600.0);
        let mut left = u32::MAX;
        let mut right = 0;
        let mut top = u32::MAX;
        for y in 20..90 {
            for x in 650..890 {
                if is_accent(unfocused.get_pixel(x, y)) {
                    left = left.min(x);
                    right = right.max(x);
                    top = top.min(y);
                }
            }
        }
        assert!(right > left, "未找到页头主按钮");
        let center_x = left.midpoint(right);
        assert!(
            is_accent(unfocused.get_pixel(center_x, top)),
            "主按钮未聚焦时顶部应为强调色填充"
        );

        // Tab 顺序：设备 → 本机 → 回收站 → 退出 → 添加设备；
        // 逐次渲染，找到焦点环覆盖按钮上边缘的那一帧。
        let mut ring_visible = false;
        for _ in 0..8 {
            press_key(&h.window, slint::platform::Key::Tab);
            let focused = h.render(900.0, 600.0);
            let [r, g, b, _] = focused.get_pixel(center_x, top).0;
            if r > 248 && g > 248 && b > 248 {
                ring_visible = true;
                break;
            }
        }
        assert!(ring_visible, "主按钮获得焦点后应绘制与强调色不同的焦点环");
    }

    /// 侧边导航宽度跟随布局断点：桌面展开、窄窗口收成图标栏、移动端不渲染。
    #[test]
    fn sidebar_width_follows_layout_breakpoints() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());

        show_sized(&h.window, 900.0, 600.0);
        assert!(!h.window.get_narrow());
        assert_eq!(h.window.get_sidebar_width(), 192.0, "桌面默认展开侧边导航");

        show_sized(&h.window, 640.0, 420.0);
        assert!(h.window.get_narrow());
        assert_eq!(h.window.get_sidebar_width(), 64.0, "窄窗口收成图标栏");
        let _ = h.window.window().take_snapshot();
        assert!(
            h.window.get_nav_label_height() > 0.0,
            "窄窗口导航必须显示可见短标签，不能只靠 Tooltip"
        );

        h.window.set_mobile(true);
        show_sized(&h.window, 360.0, 760.0);
        assert_eq!(h.window.get_sidebar_width(), 0.0, "移动端不渲染侧边导航");
    }

    /// 再次点击「设备」导航项回到设备列表；离开详情会清空选中设备与预演视图。
    #[test]
    fn device_nav_pops_detail_back_to_list() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![accepted.clone()]));
        h.apply(connected_event(0xab, "laptop"));
        h.window.set_tab(0);
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        h.select(accepted.mapping_id);
        h.apply(preview_event(
            accepted.mapping_id,
            loose_counts(),
            vec![item(
                "docs/reports/2026-12-plan.md",
                PreviewClass::RemoteOnly,
                PreviewAction::Pull,
                None,
                Some(4096),
            )],
            None,
        ));

        assert!(
            nav_pops_to_root(&h.window, &h.state, 0),
            "详情页点击设备应回退"
        );
        assert!(
            !nav_pops_to_root(&h.window, &h.state, 1),
            "其它页签不触发回退"
        );
        assert!(h.state.preview.is_some());

        // 详情页仍持有预演租约：需要通知宿主取消。
        assert!(leave_device_detail(&h.window, &mut h.state, &h.models));
        assert!(h.state.selected_device.is_none());
        assert!(h.state.selected.is_none());
        assert!(h.state.preview.is_none());
        assert_eq!(h.window.get_selected_device(), "");
        assert_eq!(h.window.get_selected_mapping(), "");
        assert!(!h.window.get_preview_open());
        assert!(!nav_pops_to_root(&h.window, &h.state, 0));

        // 列表页再次点击不再触发回退，也没有需要释放的租约。
        assert!(!leave_device_detail(&h.window, &mut h.state, &h.models));
    }

    #[test]
    fn home_keeps_offline_trusted_devices_without_a_session() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![accepted]));
        h.apply(HostEvent::Directories(vec![share(
            7,
            "docs",
            "D:/sync/docs",
            false,
            1,
            1,
        )]));

        // 没有会话时设备页仍列出信任库设备，并给出共享目录概况。
        assert_eq!(h.models.trusted.row_count(), 1);
        let row = h.models.trusted.row_data(0).unwrap();
        assert_eq!(row.title, "laptop");
        assert!(!row.connected);
        assert!(!row.online);
        assert_eq!(row.state, "离线");
        assert_eq!(row.summary, "1 个共享目录");
        assert_eq!(h.window.get_mapping_count(), 1);
        assert!(!h.window.get_connected());
    }

    #[test]
    fn published_page_lists_local_shares_without_peers() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Directories(vec![share(
            7,
            "docs",
            "D:/sync/docs",
            false,
            0,
            0,
        )]));
        h.window.set_tab(1);
        assert_eq!(h.models.directories.row_count(), 1);
        let row = h.models.directories.row_data(0).unwrap();
        assert_eq!(row.title, "docs");
        assert_eq!(row.role, "尚未共享给任何设备");
        assert_eq!(row.id, "7");
        assert_eq!(row.state, "已共享");
        assert_eq!(row.meta, "");
    }

    /// 本机页整页一个滚动条：共享目录行计入页面内容高度，不再嵌独立列表滚动。
    #[test]
    fn local_page_scrolls_all_shares_as_one_page() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_tab(1);
        show_sized(&h.window, 900.0, 600.0);
        // change tracker 在元素创建时不会上报初始高度；先渲染空页并下发一次
        // 共享目录建立基线，再下发最终列表读取整页内容高度。
        let _ = h.window.window().take_snapshot();
        h.apply(HostEvent::Directories(vec![share(
            7,
            "docs",
            "D:/sync/docs",
            false,
            1,
            1,
        )]));
        let _ = h.window.window().take_snapshot();

        h.apply(HostEvent::Directories(vec![
            share(7, "docs", "D:/sync/docs", false, 1, 1),
            share(8, "photos", "D:/sync/photos", false, 1, 1),
            share(9, "music", "D:/sync/music", false, 1, 1),
            share(10, "archive", "D:/sync/archive", false, 1, 1),
        ]));
        let _ = h.window.window().take_snapshot();
        let content = h.window.get_local_content_height();

        // 900×600 窗口下四行共享目录超过窗口高度：滚动条属于整页，而不是列表内部。
        assert!(
            content > 600.0,
            "多个共享目录应由整页滚动承载：content={content}"
        );
    }

    /// 设备列表页整页一个滚动条：设备行计入页面内容高度，不再嵌独立列表滚动。
    #[test]
    fn device_page_scrolls_all_devices_as_one_page() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_tab(0);
        show_sized(&h.window, 900.0, 600.0);
        // 与 local_page_scrolls_all_shares_as_one_page 相同：先渲染空页，再下发列表，
        // 让 change tracker 上报内容高度。
        let _ = h.window.window().take_snapshot();
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let _ = h.window.window().take_snapshot();

        h.apply(HostEvent::Trusted(vec![
            trusted(0xab, "laptop"),
            trusted(0xac, "phone"),
            trusted(0xad, "tablet"),
            trusted(0xae, "desktop"),
            trusted(0xaf, "nas"),
        ]));
        let _ = h.window.window().take_snapshot();
        let content = h.window.get_device_content_height();

        // 900×600 窗口下五行设备超过窗口高度：滚动条属于整页，而不是列表内部。
        assert!(
            content > 600.0,
            "多个设备应由整页滚动承载：content={content}"
        );
    }

    /// 找设备列表里的首字母头像块：背景是 `Theme.surface-muted`（离线设备）。
    /// 先按宽度 46px 的整行色段定出左右边界，再用左右内侧各 1px 的列
    /// 扫出方块的行范围——那两列不会被居中的字形盖住。
    fn avatar_block(image: &image::RgbaImage) -> (u32, u32, u32, u32) {
        let muted = |x: u32, y: u32| {
            let [r, g, b, _] = image.get_pixel(x, y).0;
            (r as i32 - 240).abs() <= 3
                && (g as i32 - 240).abs() <= 3
                && (b as i32 - 236).abs() <= 3
        };
        // 头像块是 46×46：取内容区（侧栏右侧）里宽度正好 46 的整行色段。
        let mut candidate: Option<(u32, u32, u32)> = None;
        for y in 0..image.height() {
            let mut x = 200;
            while x < image.width() {
                if !muted(x, y) {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < image.width() && muted(x, y) {
                    x += 1;
                }
                let (left, right) = (start, x - 1);
                if right - left + 1 == 46 {
                    candidate = Some((left, right, y));
                    break;
                }
            }
            if candidate.is_some() {
                break;
            }
        }
        let (left, right, middle) = candidate.expect("设备列表里没有找到首字母头像块");
        let inside = |y: u32| muted(left + 1, y) && muted(right - 1, y);
        let mut top = middle;
        while top > 0 && inside(top - 1) {
            top -= 1;
        }
        let mut bottom = middle;
        while bottom + 1 < image.height() && inside(bottom + 1) {
            bottom += 1;
        }
        (left, right, top, bottom)
    }

    #[test]
    fn device_avatar_initial_is_centered_in_its_block() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_tab(0);
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "Laptop")]));
        let image = h.render(900.0, 600.0);

        let (left, right, top, bottom) = avatar_block(&image);
        let block_center_x = (left + right + 1) as i32 / 2;
        let block_center_y = (top + bottom + 1) as i32 / 2;

        // 字母墨水：块内明显暗于底色的像素；剔掉右下角的状态点区域。
        let mut ink = (u32::MAX, 0, u32::MAX, 0);
        for y in top + 2..=bottom.saturating_sub(2) {
            for x in left + 2..=right.saturating_sub(2) {
                if x + 14 > right && y + 14 > bottom {
                    continue;
                }
                let [r, g, b, _] = image.get_pixel(x, y).0;
                if u32::from(r) + u32::from(g) + u32::from(b) > 600 {
                    continue;
                }
                ink.0 = ink.0.min(x);
                ink.1 = ink.1.max(x);
                ink.2 = ink.2.min(y);
                ink.3 = ink.3.max(y);
            }
        }
        assert!(ink.0 <= ink.1, "头像块里没有找到首字母");
        let ink_center_x = (ink.0 + ink.1 + 1) as i32 / 2;
        let ink_center_y = (ink.2 + ink.3 + 1) as i32 / 2;
        assert!(
            (ink_center_x - block_center_x).abs() <= 2,
            "首字母水平方向未居中：块中心 {block_center_x}，墨水中心 {ink_center_x}"
        );
        assert!(
            (ink_center_y - block_center_y).abs() <= 2,
            "首字母垂直方向未居中：块中心 {block_center_y}，墨水中心 {ink_center_y}"
        );
    }

    #[test]
    fn selecting_unset_peer_mapping_offers_local_directory() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let pending = mapping(0x01, 0xab, false, false, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![pending.clone()]));
        harness.select(pending.mapping_id);

        assert_eq!(
            harness.window.get_selected_mapping(),
            pending.mapping_id.to_hex()
        );
        assert_eq!(harness.window.get_selected_title(), "docs");
        assert_eq!(harness.window.get_selected_role(), "对方共享给我");
        assert_eq!(harness.window.get_selected_state(), "已共享");
        assert!(harness.window.get_selected_needs_root());
        assert!(!harness.window.get_selected_ready());
        assert!(!harness.window.get_selected_created());
        assert!(!harness.window.get_selected_can_preview());
        assert!(harness.window.get_selected_tech().contains("代数 3"));
    }

    /// 「按名称判断变化」是开关，且开关行与「检查变化」按钮同宽：标题 / 说明左缘对齐按钮左缘，
    /// 开关右缘对齐按钮右缘；点开关能切换。像素断言防止布局改回去。
    #[test]
    fn name_only_switch_aligns_with_the_preview_button() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![accepted.clone()]));
        h.apply(connected_event(0xab, "laptop"));
        h.open_device(DeviceId::from_bytes([0xab; 32]));
        h.select(accepted.mapping_id);
        h.window.set_name_only_compare(true);
        let image = h.render(900.0, 600.0);
        assert_eq!(image.width(), 900);
        assert_eq!(image.height(), 600);

        // 主按钮：整行最宽的青绿实心带。按行分组，取最宽取样避免圆角。
        let mut rows: std::collections::BTreeMap<u32, (u32, u32)> =
            std::collections::BTreeMap::new();
        for (x, y) in teal_pixels(&image, 440, 900, 0, 600) {
            let span = rows.entry(y).or_insert((x, x));
            span.0 = span.0.min(x);
            span.1 = span.1.max(x);
        }
        let button_rows: Vec<(u32, u32, u32)> = rows
            .into_iter()
            .filter(|(_, (left, right))| right - left > 300)
            .map(|(y, (left, right))| (y, left, right))
            .collect();
        assert!(!button_rows.is_empty(), "没找到「检查变化」主按钮");
        let button_top = button_rows.first().unwrap().0;
        let button_bottom = button_rows.last().unwrap().0;
        let button_left = button_rows.iter().map(|row| row.1).min().unwrap();
        assert!(
            button_bottom - button_top >= 28,
            "主按钮高度异常：{button_top}..{button_bottom}"
        );

        // 开关：按钮上方、左侧的青绿小块（开启态的轨道）。只扫按钮上方最近的一段，
        // 避开「同步方式」分段控件里的主色文字。
        let switch_pixels = teal_pixels(
            &image,
            button_left,
            button_left + 60,
            button_top.saturating_sub(80),
            button_top.saturating_sub(8),
        );
        assert!(!switch_pixels.is_empty(), "没找到「按名称判断变化」开关");
        let switch_left = switch_pixels.iter().map(|(x, _)| *x).min().unwrap();
        let switch_right = switch_pixels.iter().map(|(x, _)| *x).max().unwrap();
        let switch_top = switch_pixels.iter().map(|(_, y)| *y).min().unwrap();
        let switch_bottom = switch_pixels.iter().map(|(_, y)| *y).max().unwrap();
        assert!(
            switch_bottom - switch_top >= 14 && switch_right - switch_left >= 24,
            "开关尺寸异常：{switch_left},{switch_top}..{switch_right},{switch_bottom}"
        );
        assert!(
            switch_left.abs_diff(button_left) <= 2,
            "开关左缘 {switch_left} 与按钮左缘 {button_left} 未对齐"
        );
        assert!(switch_bottom < button_top, "开关应位于按钮上方");

        // 标题与说明：开关右侧的文本块；标题深色、说明灰色，两者左缘一致。
        let text_left = switch_right + 2;
        // 标题是正文色（#1d1d1a），说明是弱化色（#83837c）：阈值取 90 把两者分开。
        let dark = |x: u32, y: u32| {
            let [r, g, b, _] = image.get_pixel(x, y).0;
            r < 90 && g < 90 && b < 90
        };
        let muted = |x: u32, y: u32| {
            let [r, g, b, _] = image.get_pixel(x, y).0;
            (60..220).contains(&r) && (60..220).contains(&g) && (60..220).contains(&b)
        };
        let label_rows: Vec<u32> = (switch_top.saturating_sub(10)..switch_bottom + 10)
            .filter(|y| (text_left..800).any(|x| dark(x, *y)))
            .collect();
        assert!(!label_rows.is_empty(), "没找到开关标题");
        let label_top = *label_rows.first().unwrap();
        let label_bottom = *label_rows.last().unwrap();
        let label_left = (text_left..800)
            .find(|x| (label_top..=label_bottom).any(|y| dark(*x, y)))
            .expect("没找到开关标题");
        assert!(
            label_left > switch_right,
            "标题左缘 {label_left} 应位于开关右缘 {switch_right} 的右侧"
        );

        let hint_left = (text_left..800)
            .find(|x| (label_bottom + 2..switch_bottom + 10).any(|y| muted(*x, y)))
            .expect("没找到开关说明");
        assert!(
            hint_left.abs_diff(label_left) <= 1,
            "说明左缘 {hint_left} 未与标题左缘 {label_left} 对齐"
        );

        // 点开关切换（整行可点，开关自身优先，不应被重复触发）。
        let center = (
            (switch_left + switch_right) as f32 / 2.0,
            (switch_top + switch_bottom) as f32 / 2.0,
        );
        click_at(&h.window, center.0, center.1);
        assert!(
            !h.window.get_name_only_compare(),
            "点击开关应关闭「按名称判断变化」"
        );
        click_at(&h.window, center.0, center.1);
        assert!(h.window.get_name_only_compare(), "再次点击应重新开启");
    }

    #[test]
    fn first_preview_implicitly_selects_root_then_previews() {
        let mapping_id = MappingId::from_bytes([0x01; 16]);
        let commands = preview_commands(
            mapping_id,
            false,
            SyncMode::Strict,
            CompareMode::Hash,
            "D:/sync/docs",
        )
        .unwrap();
        assert!(matches!(
            commands[0],
            HostCommand::AcceptMapping { mapping_id: id, ref root, mode }
                if id == mapping_id && root.as_path() == Path::new("D:/sync/docs") && mode == SyncMode::Strict
        ));
        assert!(matches!(
            commands[1],
            HostCommand::SyncPreview { mapping_id: id, mode, compare }
                if id == mapping_id && mode == SyncMode::Strict && compare == CompareMode::Hash
        ));
        assert_eq!(
            preview_commands(mapping_id, false, SyncMode::Loose, CompareMode::Hash, "  ")
                .unwrap_err(),
            "请先选择本机目录。"
        );

        let commands =
            preview_commands(mapping_id, true, SyncMode::Loose, CompareMode::NameOnly, "").unwrap();
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            commands[0],
            HostCommand::SyncPreview { mapping_id: id, mode, compare }
                if id == mapping_id && mode == SyncMode::Loose && compare == CompareMode::NameOnly
        ));
    }

    #[test]
    fn name_only_preview_is_forwarded_and_flagged_in_the_panel() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let ready = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connection_event(0xab, "laptop", false));
        harness.apply(preview_event_with(
            ready.mapping_id,
            PreviewCounts {
                total: 1,
                same: 1,
                ..PreviewCounts::default()
            },
            Vec::new(),
            None,
            CompareMode::NameOnly,
        ));
        assert!(
            harness
                .window
                .get_preview_counts_detail()
                .contains("按名称比较"),
            "统计悬停说明必须标出口径"
        );
        assert!(
            harness.window.get_preview_warning().contains("不校验内容"),
            "按名称比较必须在预演面板明确提示"
        );
        assert!(harness.window.get_can_execute());

        // 镜像模式下还要说明删除仍然生效。
        harness.apply(preview_event_full(
            ready.mapping_id,
            SyncMode::Strict,
            CompareMode::NameOnly,
            PreviewCounts {
                total: 1,
                same: 1,
                ..PreviewCounts::default()
            },
            Vec::new(),
            None,
        ));
        assert!(
            harness.window.get_preview_warning().contains("仍会删除"),
            "镜像模式必须说明仅本机存在的条目仍会删除"
        );

        // 终局摘要：按名称口径不能写「所有条目已一致」。
        harness.apply(HostEvent::Finished(localsync_engine::SyncSummaryView {
            mapping_id: ready.mapping_id,
            terminal: SyncTerminalView::Consistent,
            compare: CompareMode::NameOnly,
            pulled_files: 0,
            pulled_bytes: 0,
            resumed_files: 0,
            created_dirs: 0,
            retained_local: 0,
            deleted_files: 0,
            deleted_dirs: 0,
            deleted_bytes: 0,
            archived_conflicts: 0,
            conflicts_resolved: 0,
            pending: 0,
            collisions: 0,
            verify_diff: 0,
        }));
        let subtitle = harness.window.get_summary_subtitle();
        assert!(
            subtitle.contains("未校验内容") && !subtitle.contains("所有条目已一致"),
            "按名称口径的终局摘要必须标注未校验内容：{subtitle}"
        );
        assert!(
            harness
                .window
                .get_summary_text()
                .contains("口径 按名称（未校验内容）")
        );
    }

    #[test]
    fn inbound_session_can_preview_and_execute() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let ready = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connection_event(0xab, "laptop", false));
        harness.select(ready.mapping_id);
        assert!(!harness.state.outbound, "对端发起时必须标记为入站会话");
        assert!(can_preview(&harness.state, &ready), "入站会话也必须能预演");

        let counts = PreviewCounts {
            total: 2,
            same: 1,
            remote_only: 1,
            pulls: 1,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(
            ready.mapping_id,
            counts,
            vec![item(
                "docs/a.txt",
                PreviewClass::RemoteOnly,
                PreviewAction::Pull,
                None,
                Some(2048),
            )],
            None,
        ));
        assert!(
            harness.window.get_can_execute(),
            "入站会话也必须能执行预演结果"
        );
    }

    #[test]
    fn preview_gates_execute_on_conflicts_and_delete_confirmation() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.select(ready.mapping_id);

        // 无冲突 / 无删除确认：可直接执行。
        let counts = PreviewCounts {
            total: 5,
            same: 2,
            remote_only: 2,
            local_only: 1,
            pulls: 2,
            retains: 1,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(
            ready.mapping_id,
            counts,
            vec![
                item(
                    "docs/a.txt",
                    PreviewClass::RemoteOnly,
                    PreviewAction::Pull,
                    None,
                    Some(2048),
                ),
                item(
                    "docs/b.txt",
                    PreviewClass::LocalOnly,
                    PreviewAction::KeepLocal,
                    Some(1024),
                    None,
                ),
            ],
            None,
        ));
        assert!(harness.window.get_preview_open());
        assert!(harness.window.get_can_execute());
        assert!(!harness.window.get_needs_delete_confirm());
        assert_eq!(harness.window.get_conflict_total(), 0);
        assert_eq!(harness.models.preview.row_count(), 2);

        // 冲突未决策：禁止执行；全部选择后恢复。
        let counts = PreviewCounts {
            total: 2,
            different: 2,
            conflicts: 2,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(
            ready.mapping_id,
            counts,
            vec![
                item(
                    "docs/a.txt",
                    PreviewClass::DifferentBoth,
                    PreviewAction::Conflict,
                    Some(1024),
                    Some(2048),
                ),
                item(
                    "docs/b.txt",
                    PreviewClass::DifferentBoth,
                    PreviewAction::Conflict,
                    Some(3),
                    Some(4),
                ),
            ],
            None,
        ));
        assert_eq!(harness.window.get_conflict_total(), 2);
        assert_eq!(harness.window.get_conflict_chosen(), 0);
        assert!(!harness.window.get_can_execute());
        assert!(harness.window.get_preview_warning().contains("冲突待解决"));
        for conflict in &mut harness.state.conflicts {
            conflict.choice = Some(ConflictChoice::KeepRemote);
        }
        refresh_can_execute(&harness.window, &harness.state);
        assert!(harness.window.get_can_execute());

        // G3 删除确认：仍可执行，但执行前必须经过删除确认对话框。
        let confirmation = DeletePreviewView {
            deletions: vec![PathBuf::from("docs/old.txt")],
            total_entries: 2,
            first_strict_sync: true,
        };
        let counts = PreviewCounts {
            total: 2,
            trashes: 1,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(
            ready.mapping_id,
            counts,
            Vec::new(),
            Some(confirmation.clone()),
        ));
        assert!(harness.window.get_can_execute());
        assert!(harness.window.get_needs_delete_confirm());
        assert!(
            harness
                .window
                .get_preview_warning()
                .contains("确认删除清单")
        );

        open_delete_dialog(
            &harness.window,
            &harness.state,
            &confirmation,
            &harness.models,
        );
        assert!(harness.window.get_delete_dialog_open());
        assert!(harness.window.get_delete_first_sync());
        assert_eq!(harness.window.get_delete_total(), 2);
        assert_eq!(harness.window.get_delete_percent(), "50%");
        assert_eq!(harness.window.get_delete_peer(), "laptop");
        assert_eq!(harness.window.get_delete_root(), "D:/sync/docs");
        assert_eq!(harness.models.delete_paths.row_count(), 1);
        let row = harness.models.delete_paths.row_data(0).unwrap();
        assert_eq!(row.name, "old.txt");
        assert_eq!(row.parent, "docs");

        // 首次严格同步但零待删项：仍确认方向，清单区明确显示「没有待删除条目」。
        let empty = DeletePreviewView {
            deletions: Vec::new(),
            total_entries: 12,
            first_strict_sync: true,
        };
        open_delete_dialog(&harness.window, &harness.state, &empty, &harness.models);
        assert!(harness.window.get_delete_dialog_open());
        assert_eq!(harness.models.delete_paths.row_count(), 0);
        assert_eq!(harness.window.get_delete_percent(), "0%");
        assert_eq!(harness.window.get_delete_total(), 12);
    }

    #[test]
    fn conflict_rows_and_choice_mapping() {
        let conflicts = vec![
            ConflictState {
                key: PathKey::from_bytes(b"a".to_vec()),
                path: PathBuf::from("docs/a.txt"),
                local_size: Some(1024),
                remote_size: Some(2048),
                choice: None,
            },
            ConflictState {
                key: PathKey::from_bytes(b"b".to_vec()),
                path: PathBuf::from("docs/b.txt"),
                local_size: Some(3),
                remote_size: Some(4),
                choice: None,
            },
        ];
        let draft = vec![Some(ConflictChoice::KeepBoth), None];
        let rows = conflict_rows(&conflicts, &draft);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].path, "docs/a.txt");
        assert_eq!(rows[0].choice, 2);
        assert!(rows[0].detail.contains("1.0 KiB"));
        assert_eq!(rows[1].choice, 0);
        assert_eq!(choice_index(Some(ConflictChoice::KeepRemote)), 1);
        assert_eq!(choice_index(Some(ConflictChoice::KeepBoth)), 2);
        assert_eq!(choice_index(Some(ConflictChoice::KeepLocal)), 3);
        assert_eq!(choice_from_index(1), Some(ConflictChoice::KeepRemote));
        assert_eq!(choice_from_index(2), Some(ConflictChoice::KeepBoth));
        assert_eq!(choice_from_index(3), Some(ConflictChoice::KeepLocal));
        assert_eq!(choice_from_index(0), None);
        assert_eq!(chosen_count(&draft), 1);
    }

    fn trash_entry(
        trash_id: i64,
        directory_id: i64,
        path: &str,
        size: u64,
        deleted_at: i64,
        state: TrashStateView,
    ) -> TrashView {
        TrashView {
            trash_id,
            mapping_id: None,
            directory_id,
            directory_name: match directory_id {
                10 => "Documents".to_owned(),
                20 => "Photos".to_owned(),
                30 => "reports".to_owned(),
                _ => "archive".to_owned(),
            },
            directory_root: Some(PathBuf::from(format!("/root/{directory_id}"))),
            path_key: PathBytes::from_utf8(path)
                .unwrap()
                .key(localsync_platform::path_style()),
            original: PathBuf::from(path),
            kind: EntryKind::File,
            size,
            deleted_at,
            expires_at: deleted_at.saturating_add(30 * 86_400_000),
            state,
        }
    }

    fn trash_states(updates: &[(i64, TrashStateView)]) -> HostEvent {
        HostEvent::TrashStates {
            states: updates
                .iter()
                .map(|(trash_id, state)| TrashStateEntryView {
                    trash_id: *trash_id,
                    state: *state,
                })
                .collect(),
        }
    }

    fn trash_event(entries: Vec<TrashView>) -> HostEvent {
        HostEvent::Trash {
            pending: entries.len(),
            entries,
        }
    }

    #[test]
    fn trash_countdown_tones_track_the_retention_window() {
        let day = 86_400_000;
        let now = 100 * day;
        for (expires_at, text, tone) in [
            (now - 1, "已过期", 4),
            (now + 1, "不足 1 小时", 4),
            (now + 30 * 60_000, "不足 1 小时", 4),
            (now + 5 * 3_600_000, "剩余 5 小时", 4),
            (now + day, "剩余 1 天", 3),
            (now + 2 * day, "剩余 2 天", 3),
            (now + 7 * day, "剩余 7 天", 3),
            (now + 20 * day, "剩余 20 天", 0),
        ] {
            let mut entry = trash_entry(1, 10, "docs/a.txt", 1, now, TrashStateView::Restorable);
            entry.expires_at = expires_at;
            let rows = trash_entry_rows(&[&entry], &HashSet::new(), now, std::path::Path::new(""));
            assert_eq!(rows[0].countdown, text);
            assert_eq!(rows[0].countdown_tone, tone);
        }
    }

    #[test]
    fn trash_expiring_sort_puts_urgent_rows_first() {
        let day = 86_400_000;
        let now = 100 * day;
        let entries = [
            {
                let mut entry = trash_entry(1, 10, "a.txt", 1, now, TrashStateView::Restorable);
                entry.expires_at = now + 20 * day;
                entry
            },
            {
                let mut entry = trash_entry(2, 10, "b.txt", 1, now, TrashStateView::Restorable);
                entry.expires_at = now + 2 * 3_600_000;
                entry
            },
            {
                let mut entry = trash_entry(3, 10, "c.txt", 1, now, TrashStateView::Restorable);
                entry.expires_at = now + 5 * day;
                entry
            },
        ];
        let mut rows: Vec<&TrashView> = entries.iter().collect();
        sort_trash_entries(&mut rows, TrashSort::Expiring);
        assert_eq!(
            rows.iter().map(|entry| entry.trash_id).collect::<Vec<_>>(),
            vec![2, 3, 1]
        );
    }

    #[test]
    fn trash_common_prefix_collapses_repeated_directories() {
        let now = 100 * 86_400_000;
        let entries = [
            trash_entry(
                1,
                10,
                "docs/reports/a.md",
                1,
                now,
                TrashStateView::Restorable,
            ),
            trash_entry(
                2,
                10,
                "docs/reports/sub/b.md",
                1,
                now - 1,
                TrashStateView::Restorable,
            ),
        ];
        let refs: Vec<&TrashView> = entries.iter().collect();
        let prefix = trash_common_prefix(&refs);
        assert_eq!(prefix, PathBuf::from("docs/reports"));
        let rows = trash_entry_rows(&refs, &HashSet::new(), now, &prefix);
        assert_eq!(rows[0].parent, "");
        assert_eq!(rows[0].name, "a.md");
        assert_eq!(rows[1].parent, "sub/");
        assert_eq!(rows[1].name, "b.md");
    }

    #[test]
    fn trash_rows_split_path_and_countdown_columns() {
        let day = 86_400_000;
        let now = 100 * day;
        let mut entry = trash_entry(
            1,
            10,
            "docs/reports/2026-12-plan.md",
            4096,
            now,
            TrashStateView::Restorable,
        );
        entry.expires_at = now + 5 * day + 60_000;
        let rows = trash_entry_rows(&[&entry], &HashSet::new(), now, std::path::Path::new(""));
        assert_eq!(rows[0].parent, "docs/reports/");
        assert_eq!(rows[0].name, "2026-12-plan.md");
        assert!(!rows[0].detail.contains("文件"));
        assert!(rows[0].detail.contains("4.0 KiB"));
        assert_eq!(rows[0].countdown_prefix, "剩余");
        assert_eq!(rows[0].countdown_value, "6");
        assert_eq!(rows[0].countdown_unit, "天");
    }

    #[test]
    fn trash_group_rows_aggregate_by_directory_and_filter() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let now = now_ms();
        h.apply(trash_event(vec![
            trash_entry(
                1,
                10,
                "docs/a.txt",
                2048,
                now - 1_000,
                TrashStateView::Unknown,
            ),
            trash_entry(
                2,
                10,
                "docs/b.txt",
                1024,
                now - 2_000,
                TrashStateView::Unknown,
            ),
            trash_entry(
                3,
                20,
                "photos/c.jpg",
                4096,
                now - 3_000,
                TrashStateView::Unknown,
            ),
        ]));
        assert_eq!(h.window.get_trash_pending_count(), 3);
        assert_eq!(h.models.trash_groups.row_count(), 2);
        let group = h.models.trash_groups.row_data(0).unwrap();
        assert_eq!(group.id, "10");
        assert_eq!(group.count, "2 条");
        assert!(group.detail.contains("/root/10"));
        assert!(group.detail.contains("3.0 KiB"));
        assert_eq!(h.models.trash_groups.row_data(1).unwrap().id, "20");

        // 打开目录：只渲染该目录；列表阶段状态未知，不允许勾选。
        h.state.trash_open = Some(10);
        h.state.trash_visible = TRASH_PAGE;
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.models.trash.row_count(), 2);
        assert_eq!(h.window.get_trash_selectable_count(), 0);
        assert_eq!(
            h.models.trash.row_data(0).unwrap().badge,
            "",
            "未校验行不显示噪声徽标，仍通过禁用勾选框表达不可操作"
        );

        // 先选「可恢复」过滤时列表为空，但候选行仍要排队校验，否则永远不显示。
        h.state.trash_filter.status = TrashStatus::Restorable;
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.models.trash.row_count(), 0);
        h.state.trash_classify_queue.clear();
        queue_visible_trash_classification(&mut h.state);
        assert_eq!(h.state.trash_classify_queue, vec![1, 2]);
        h.state.trash_filter.status = TrashStatus::All;
        refresh_trash_view(&h.window, &h.state, &h.models);

        // 状态回填后：可恢复行可勾选，目标已存在行保留原因徽标。
        h.apply(trash_states(&[
            (1, TrashStateView::Restorable),
            (2, TrashStateView::TargetOccupied),
        ]));
        assert_eq!(h.window.get_trash_selectable_count(), 1);
        assert_eq!(h.models.trash.row_data(0).unwrap().badge, "");
        assert_eq!(h.models.trash.row_data(1).unwrap().badge, "目标已存在");

        // 状态过滤只保留异常行；切换排序后最近删除仍在最前。
        h.state.trash_filter.status = TrashStatus::Blocked;
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.models.trash.row_count(), 1);
        assert_eq!(h.models.trash.row_data(0).unwrap().id, "2");

        h.state.trash_filter.status = TrashStatus::All;
        h.state.trash_filter.search = "a.txt".to_owned();
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.models.trash.row_count(), 1);
        assert_eq!(h.models.trash.row_data(0).unwrap().id, "1");
    }

    #[test]
    fn trash_pages_limit_rendered_rows_and_groups() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let now = now_ms();

        h.apply(trash_event(vec![
            trash_entry(1, 10, "a.txt", 1, now, TrashStateView::Unknown),
            trash_entry(2, 10, "b.txt", 1, now - 1, TrashStateView::Unknown),
            trash_entry(3, 10, "c.txt", 1, now - 2, TrashStateView::Unknown),
        ]));
        h.state.trash_open = Some(10);
        h.state.trash_visible = 1;
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.models.trash.row_count(), 1);
        assert!(h.window.get_trash_has_more());
        h.state.trash_visible = TRASH_PAGE;
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.models.trash.row_count(), 3);
        assert!(!h.window.get_trash_has_more());

        // 目录总览同样按页渲染，避免一次创建上百个分组。
        h.state.trash_open = None;
        h.state.trash_group_visible = TRASH_GROUP_PAGE;
        let many = (1..=TRASH_GROUP_PAGE as i64 + 1)
            .map(|directory_id| {
                trash_entry(
                    directory_id + 100,
                    directory_id,
                    "a.txt",
                    1,
                    now,
                    TrashStateView::Unknown,
                )
            })
            .collect();
        h.apply(trash_event(many));
        assert_eq!(h.models.trash_groups.row_count(), TRASH_GROUP_PAGE);
        assert!(h.window.get_trash_groups_has_more());
    }

    #[test]
    fn trash_restore_dialog_counts_only_selectable_rows() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let now = now_ms();
        h.apply(trash_event(vec![
            trash_entry(1, 10, "a.txt", 1, now, TrashStateView::Restorable),
            trash_entry(2, 10, "b.txt", 1, now - 1, TrashStateView::TargetOccupied),
        ]));
        h.state.trash_open = Some(10);
        refresh_trash_view(&h.window, &h.state, &h.models);
        toggle_trash_selection(&h.window, &mut h.state, &h.models, "1");
        toggle_trash_selection(&h.window, &mut h.state, &h.models, "2");
        open_trash_restore_dialog(&h.window, &mut h.state, &h.models);
        assert!(h.window.get_trash_confirm_open());
        assert_eq!(h.window.get_trash_confirm_count(), 1);
        assert_eq!(h.window.get_trash_confirm_skipped(), 0);
        assert_eq!(h.state.trash_selection.len(), 1);
        assert_eq!(h.models.trash_confirm_items.row_count(), 1);
        let row = h.models.trash_confirm_items.row_data(0).unwrap();
        assert!(!row.skip);
        assert!(row.detail.contains("将恢复"));
        // 确认框必须能实际渲染：DialogShell 的焦点与高度都依赖真实布局。
        show_sized(&h.window, 900.0, 600.0);
        let _ = h.window.window().take_snapshot();
    }

    #[test]
    fn trash_restore_dialog_marks_skipped_rows_and_warns() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let now = now_ms();
        h.apply(trash_event(vec![
            trash_entry(1, 10, "a.txt", 1, now, TrashStateView::Restorable),
            trash_entry(2, 10, "b.txt", 1, now - 1, TrashStateView::TargetOccupied),
            trash_entry(3, 10, "c.txt", 1, now - 2, TrashStateView::Missing),
        ]));
        h.state.trash_open = Some(10);
        refresh_trash_view(&h.window, &h.state, &h.models);
        // 模拟状态在勾选后变化：被选中的行不再可恢复，确认框必须显式标为跳过。
        h.state.trash_selection.extend([1, 2, 3]);
        open_trash_restore_dialog(&h.window, &mut h.state, &h.models);
        assert!(h.window.get_trash_confirm_open());
        assert_eq!(h.window.get_trash_confirm_count(), 1);
        assert_eq!(h.window.get_trash_confirm_skipped(), 2);
        assert_eq!(h.models.trash_confirm_items.row_count(), 3);
        let rows: Vec<_> = (0..3)
            .map(|index| h.models.trash_confirm_items.row_data(index).unwrap())
            .collect();
        assert!(!rows[0].skip);
        assert!(rows[0].detail.contains("将恢复"));
        assert!(rows[1].skip);
        assert!(rows[1].detail.contains("目标已存在"));
        assert!(rows[2].skip);
        assert!(rows[2].detail.contains("副本缺失"));
        // 有跳过项时标题旁显示警示图标。
        assert_eq!(h.window.get_trash_confirm_skipped(), 2);
    }

    #[test]
    fn trash_selection_skips_blocked_and_collapses_ancestors() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let now = now_ms();
        let entries = vec![
            trash_entry(1, 10, "docs/old.txt", 10, now, TrashStateView::Restorable),
            trash_entry(
                2,
                10,
                "docs/existing.txt",
                20,
                now - 1,
                TrashStateView::TargetOccupied,
            ),
            trash_entry(3, 10, "docs", 0, now - 2, TrashStateView::Restorable),
            trash_entry(4, 20, "docs", 0, now - 3, TrashStateView::Restorable),
        ];
        h.apply(trash_event(entries));
        h.state.trash_open = Some(10);
        h.state.trash_visible = TRASH_PAGE;
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.window.get_trash_selectable_count(), 2);

        toggle_trash_selection(&h.window, &mut h.state, &h.models, "1");
        assert_eq!(h.window.get_trash_selected_count(), 1);
        assert!(
            h.window.get_trash_partial_selected(),
            "部分选中时全选应显示半选态"
        );
        assert!(!h.window.get_trash_all_selected());
        toggle_trash_selection(&h.window, &mut h.state, &h.models, "2");
        assert_eq!(
            h.window.get_trash_selected_count(),
            1,
            "目标已存在的行不可勾选"
        );
        toggle_trash_selection(&h.window, &mut h.state, &h.models, "4");
        assert_eq!(
            h.window.get_trash_selected_count(),
            1,
            "不在当前目录的行不可勾选"
        );

        select_all_trash(&h.window, &mut h.state, &h.models);
        assert_eq!(h.window.get_trash_selected_count(), 2);
        assert!(h.window.get_trash_all_selected());
        assert!(!h.window.get_trash_partial_selected());

        // 同一目录内父目录覆盖子项；不同目录的同名路径分别恢复。
        let mut selection = HashSet::new();
        selection.extend([1, 3, 4]);
        let ids = trash_restore_ids(&h.state.trash, &selection);
        assert_eq!(ids, vec![3, 4]);

        select_all_trash(&h.window, &mut h.state, &h.models);
        assert_eq!(
            h.window.get_trash_selected_count(),
            0,
            "已全选时再点一次应清除"
        );
    }

    /// 一键清空：范围固定为全部目录或当前目录，不受筛选影响。
    #[test]
    fn trash_empty_dialog_scopes_all_or_current_directory() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let now = now_ms();
        h.apply(trash_event(vec![
            trash_entry(1, 10, "docs/a.txt", 1024, now, TrashStateView::Restorable),
            trash_entry(
                2,
                10,
                "docs/b.txt",
                2048,
                now - 1,
                TrashStateView::TargetOccupied,
            ),
            trash_entry(
                3,
                20,
                "photos/c.jpg",
                4096,
                now - 2,
                TrashStateView::Missing,
            ),
        ]));
        assert_eq!(h.window.get_trash_pending_count(), 3);

        open_trash_empty(&h.window, &mut h.state, TrashEmptyScope::All);
        assert!(h.window.get_trash_delete_open());
        assert_eq!(h.window.get_trash_delete_title(), "清空回收站？");
        assert_eq!(h.window.get_trash_delete_count(), 3);
        assert_eq!(h.window.get_trash_delete_scope(), "全部目录");
        assert_eq!(h.window.get_trash_delete_size(), "7.0 KiB");
        assert_eq!(h.window.get_trash_delete_name(), "");

        // 进入目录后只清空本目录；计数取未过滤的全部条目。
        h.state.trash_open = Some(10);
        h.state.trash_filter.status = TrashStatus::Restorable;
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.window.get_trash_directory_count(), 2);
        open_trash_empty(&h.window, &mut h.state, TrashEmptyScope::Directory(10));
        assert_eq!(h.window.get_trash_delete_title(), "清空本目录？");
        assert_eq!(h.window.get_trash_delete_count(), 2);
        assert_eq!(h.window.get_trash_delete_scope(), "Documents");
        assert_eq!(h.window.get_trash_delete_size(), "3.0 KiB");

        // 结果事件复位确认框，避免下一次打开残留上一次的范围。
        h.apply(HostEvent::TrashDeleted {
            deleted: 2,
            failed: 0,
            detail: None,
        });
        assert!(!h.window.get_trash_delete_open());
        assert!(h.state.trash_empty_scope.is_none());
        assert_eq!(h.window.get_trash_delete_scope(), "");

        // 范围内没有条目时只提示，不打开空确认框。
        open_trash_empty(&h.window, &mut h.state, TrashEmptyScope::Directory(99));
        assert!(!h.window.get_trash_delete_open());
        assert_eq!(h.window.get_toast(), "回收站已为空");
    }

    #[test]
    fn trash_events_replace_the_matching_snapshot() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let now = now_ms();
        harness.apply(trash_event(vec![
            trash_entry(
                1,
                10,
                "a/old-1.txt",
                10,
                now - 1_000,
                TrashStateView::Unknown,
            ),
            trash_entry(
                2,
                10,
                "a/old-2.txt",
                20,
                now - 2_000,
                TrashStateView::Unknown,
            ),
            trash_entry(3, 20, "b/old.txt", 30, now - 3_000, TrashStateView::Unknown),
        ]));
        assert_eq!(harness.models.trash_groups.row_count(), 2);
        assert_eq!(harness.window.get_trash_pending_count(), 3);

        // 刷新事件整体替换列表，不做按目录合并；旧分组不会残留。
        harness.apply(trash_event(vec![trash_entry(
            4,
            10,
            "a/old-3.txt",
            40,
            now,
            TrashStateView::Unknown,
        )]));
        assert_eq!(harness.models.trash_groups.row_count(), 1);
        assert_eq!(harness.window.get_trash_pending_count(), 1);
        assert_eq!(harness.models.trash_groups.row_data(0).unwrap().id, "10");

        // 徽标计数独立于列表：启动 / 同步结束只更新数字，不要求先打开页签。
        harness.apply(HostEvent::TrashCounts { pending: 7 });
        assert_eq!(harness.window.get_trash_pending_count(), 7);
        assert_eq!(harness.models.trash_groups.row_count(), 1);
    }

    /// 移动端文件名中间省略：扩展名必须留在末尾，冲突标签优先于到期标签。
    #[test]
    fn trash_mobile_rows_keep_extensions_and_prioritize_conflict_badges() {
        let day = 86_400_000;
        let now = 100 * day;
        let long = trash_entry(
            1,
            10,
            "docs/reports/2026-12-plan-with-a-very-long-name.md",
            2048,
            now,
            TrashStateView::TargetOccupied,
        );
        let mut folder = trash_entry(
            2,
            10,
            "docs/reports/archive-folder",
            0,
            now - 1,
            TrashStateView::Restorable,
        );
        folder.kind = EntryKind::Dir;
        folder.expires_at = now + 2 * day;
        let rows = trash_entry_rows(&[&long, &folder], &HashSet::new(), now, Path::new(""));
        assert!(rows[0].display_name.contains('…'), "长文件名应中间省略");
        assert!(
            rows[0].display_name.ends_with(".md"),
            "中间省略必须保留扩展名：{}",
            rows[0].display_name
        );
        assert_eq!(rows[0].badge, "目标已存在");
        assert_eq!(rows[0].section, 2, "默认 30 天保留期应落在保留中");
        assert!(rows[0].countdown.starts_with("剩余"));
        assert!(rows[1].is_dir, "目录条目必须可识别");
        assert_eq!(rows[1].countdown, "", "目录条目不显示到期倒计时");
        assert_eq!(rows[1].badge, "");
    }

    /// 移动端按「已过期 / 即将到期 / 保留中」分段；标题计数与分段行一致。
    #[test]
    fn trash_mobile_sections_group_rows_and_counts() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        let day = 86_400_000;
        let now = now_ms();
        let mut expired = trash_entry(
            1,
            10,
            "docs/expired.txt",
            10,
            now - 3_000,
            TrashStateView::Restorable,
        );
        expired.expires_at = now - 1_000;
        let mut soon = trash_entry(
            2,
            10,
            "docs/soon.txt",
            20,
            now - 2_000,
            TrashStateView::Restorable,
        );
        soon.expires_at = now + 2 * day;
        let later = trash_entry(
            3,
            10,
            "docs/later.txt",
            30,
            now - 1_000,
            TrashStateView::TargetOccupied,
        );
        h.apply(trash_event(vec![expired, soon, later]));
        h.state.trash_open = Some(10);
        refresh_trash_view(&h.window, &h.state, &h.models);

        let rows: Vec<TrashRow> = (0..h.models.trash.row_count())
            .map(|index| h.models.trash.row_data(index).unwrap())
            .collect();
        assert!(rows[0].section_header);
        assert_eq!(rows[0].section_title, "已过期");
        assert_eq!(rows[0].section_count, "1 项");
        assert_eq!(rows[1].section, 0);
        assert!(rows[2].section_header);
        assert_eq!(rows[2].section_title, "即将到期");
        assert_eq!(rows[2].section_count, "1 项");
        assert_eq!(rows[3].section, 1);
        assert_eq!(rows[4].section_title, "保留中");
        assert_eq!(rows[4].section_count, "1 项");
        assert_eq!(rows[5].section, 2);
    }

    /// 临期提示条的「直接筛选」保留已过期与 7 天内到期，保留中条目仍可通过提示条切回。
    #[test]
    fn trash_expiring_filter_keeps_expired_and_week_window() {
        let day = 86_400_000;
        let now = 100 * day;
        let mut expired = trash_entry(1, 10, "a.txt", 1, now, TrashStateView::Restorable);
        expired.expires_at = now - 1;
        let mut soon = trash_entry(2, 10, "b.txt", 1, now, TrashStateView::Restorable);
        soon.expires_at = now + 2 * day;
        let later = trash_entry(3, 10, "c.txt", 1, now, TrashStateView::Restorable);
        let mut filter = TrashFilterState {
            range: TrashRange::All,
            ..TrashFilterState::default()
        };
        filter.expiring_only = true;
        let ids: Vec<i64> = [&expired, &soon, &later]
            .into_iter()
            .filter(|entry| trash_matches(entry, &filter, now, b""))
            .map(|entry| entry.trash_id)
            .collect();
        assert_eq!(ids, vec![1, 2]);
    }

    /// 折叠分段后，隐藏行不再计入已选 / 全选；选择条高度回到 0。
    #[test]
    fn trash_mobile_collapsed_section_drops_hidden_selection() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        h.window.set_tab(3);
        let day = 86_400_000;
        let now = now_ms();
        let mut soon = trash_entry(1, 10, "docs/soon.txt", 10, now, TrashStateView::Restorable);
        soon.expires_at = now + 2 * day;
        h.apply(trash_event(vec![soon]));
        h.state.trash_open = Some(10);
        refresh_trash_view(&h.window, &h.state, &h.models);
        // 先渲染一次，让固定选择条以 0 高度实例化；之后勾选才会触发高度变化。
        let _ = h.render(360.0, 760.0);
        toggle_trash_selection(&h.window, &mut h.state, &h.models, "1");
        assert_eq!(h.window.get_trash_selected_count(), 1);
        let image = h.render(360.0, 760.0);
        assert!(image.width() == 360 && image.height() == 760);
        assert_eq!(h.window.get_trash_selection_bar_height(), 56.0);

        h.state.trash_collapsed.insert(1);
        h.state.trash_selection.clear();
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.window.get_trash_selected_count(), 0);
        assert_eq!(h.window.get_trash_selection_bar_height(), 0.0);
        let rows: Vec<TrashRow> = (0..h.models.trash.row_count())
            .map(|index| h.models.trash.row_data(index).unwrap())
            .collect();
        assert!(
            rows.iter()
                .any(|row| row.section_header && row.section_closed)
        );
        assert!(
            rows.iter()
                .filter(|row| !row.section_header)
                .all(|row| row.section_closed),
            "折叠段的行仍保留在模型中，但必须标记为折叠"
        );
    }

    /// 底部回收站徽标与导航计数同源；空计数不显示，大数压成 99+。
    #[test]
    fn trash_tab_badge_tracks_pending_count() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        assert_eq!(h.window.get_trash_tab_badge(), "");
        h.apply(HostEvent::TrashCounts { pending: 7 });
        assert_eq!(h.window.get_trash_tab_badge(), "7");
        assert_eq!(h.window.get_trash_pending_count(), 7);
        h.apply(HostEvent::TrashCounts { pending: 120 });
        assert_eq!(h.window.get_trash_tab_badge(), "99+");
        h.apply(HostEvent::TrashCounts { pending: 0 });
        assert_eq!(h.window.get_trash_tab_badge(), "");

        // 打开目录后徽标跟随当前目录计数，与副标题同口径；回到总览恢复全局数。
        let now = now_ms();
        h.apply(trash_event(vec![
            trash_entry(1, 10, "a.txt", 1, now, TrashStateView::Restorable),
            trash_entry(2, 20, "b.txt", 1, now - 1, TrashStateView::Restorable),
            trash_entry(3, 20, "c.txt", 1, now - 2, TrashStateView::Restorable),
        ]));
        assert_eq!(h.window.get_trash_tab_badge(), "3");
        h.state.trash_open = Some(20);
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.window.get_trash_open_count(), 2);
        assert_eq!(h.window.get_trash_tab_badge(), "2");
        h.state.trash_open = None;
        refresh_trash_view(&h.window, &h.state, &h.models);
        assert_eq!(h.window.get_trash_tab_badge(), "3");
    }

    /// 彻底删除结果只留一条 Toast，不弹全屏结果页。
    #[test]
    fn trash_delete_result_uses_a_toast() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::TrashDeleted {
            deleted: 2,
            failed: 0,
            detail: None,
        });
        assert_eq!(h.window.get_toast(), "已删除 2 项回收站条目");
        h.apply(HostEvent::TrashDeleted {
            deleted: 1,
            failed: 1,
            detail: Some("权限不足".to_owned()),
        });
        assert!(h.window.get_toast().contains("1 项失败"));
        assert!(h.window.get_toast().contains("权限不足"));
    }

    /// 移动端回收站页头沿用通用 PageHeader：统计进副标题，选择条仍固定。
    #[test]
    fn trash_mobile_header_stays_compact_and_selection_bar_is_fixed() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        h.window.set_tab(3);
        h.state.trash_open = Some(10);
        h.apply(trash_event(vec![trash_entry(
            1,
            10,
            "docs/a.txt",
            1,
            now_ms(),
            TrashStateView::Restorable,
        )]));
        h.state.trash_open = Some(10);
        refresh_trash_view(&h.window, &h.state, &h.models);
        let _ = h.render(360.0, 760.0);
        let header = h.window.get_trash_header_height();
        assert!(
            header > 0.0 && header <= 110.0,
            "移动端回收站页头应保持紧凑：{header}"
        );
        assert_eq!(
            h.window.get_trash_selection_bar_height(),
            0.0,
            "未选择时选择条不占位"
        );
        toggle_trash_selection(&h.window, &mut h.state, &h.models, "1");
        let _ = h.render(360.0, 760.0);
        assert_eq!(
            h.window.get_trash_selection_bar_height(),
            56.0,
            "选择条必须固定并提供可点热区"
        );
    }

    /// 移动端三个页签共用页内标题排版且无品牌顶栏，回收站不再自绘页头。
    #[test]
    fn mobile_tabs_share_page_header_alignment_without_top_bar() {
        init_headless_backend();
        let mut h = Harness::new();
        h.window.set_mobile(true);
        h.apply(ready_event());
        h.window.set_tab(0);
        let devices = h.render(360.0, 760.0);
        let device_title = (
            h.window.get_device_title_left(),
            h.window.get_device_title_top(),
            h.window.get_device_title_font_size(),
        );
        h.window.set_tab(1);
        let local = h.render(360.0, 760.0);
        let local_title = (
            h.window.get_local_title_left(),
            h.window.get_local_title_top(),
            h.window.get_local_title_font_size(),
        );
        h.window.set_tab(3);
        let trash = h.render(360.0, 760.0);
        let trash_title = (
            h.window.get_trash_title_left(),
            h.window.get_trash_title_top(),
            h.window.get_trash_title_font_size(),
        );

        // 三页顶部都是同一页面背景，不再有白色品牌栏。
        let background = devices.get_pixel(0, 0);
        assert_eq!(local.get_pixel(0, 0), background);
        assert_eq!(trash.get_pixel(0, 0), background);
        let [r, g, b, _] = background.0;
        assert!(r < 250 && g < 250 && b < 250, "顶部仍有常驻顶栏背景");

        // 标题布局原点与字号应一致；用布局坐标避免不同字形墨迹差异。
        assert!(
            device_title.0 > 0.0 && device_title.1 > 0.0 && device_title.2 > 0.0,
            "设备页标题坐标未随布局更新：{device_title:?}"
        );
        for (name, origin) in [("本机页", local_title), ("回收站页", trash_title)] {
            assert!(
                (origin.1 - device_title.1).abs() < 0.5,
                "{name}标题顶距漂移：{origin:?} vs {device_title:?}"
            );
            assert!(
                (origin.0 - device_title.0).abs() < 0.5,
                "{name}标题左边距漂移：{origin:?} vs {device_title:?}"
            );
            assert!(
                (origin.2 - device_title.2).abs() < 0.5,
                "{name}标题字号漂移：{origin:?} vs {device_title:?}"
            );
        }

        // 连接状态在设备页页头展示，且不额外占用页面高度。
        h.apply(connected_event(0xab, "laptop"));
        h.window.set_tab(0);
        let connected = h.render(360.0, 760.0);
        assert!(
            connected.as_raw() != devices.as_raw(),
            "设备页应展示连接状态与断开入口"
        );
        let connected_title = (
            h.window.get_device_title_left(),
            h.window.get_device_title_top(),
            h.window.get_device_title_font_size(),
        );
        assert!(
            (connected_title.1 - device_title.1).abs() < 0.5
                && (connected_title.0 - device_title.0).abs() < 0.5
                && (connected_title.2 - device_title.2).abs() < 0.5,
            "连接状态不应挤动页头标题：{connected_title:?} vs {device_title:?}"
        );
    }

    /// 空公开目录页不能把标题行撑高：`公开新目录` 按钮必须保持普通按钮高度。
    #[test]
    fn empty_published_page_keeps_create_button_compact() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        harness.window.set_tab(1);
        show_sized(&harness.window, 900.0, 600.0);
        let _ = harness.window.window().take_snapshot();

        let height = harness.window.get_create_button_height();
        assert!(height > 0.0, "按钮高度未随布局更新，无法作为回归断言");
        assert!(
            height <= 40.0,
            "空公开目录页标题行被拉伸，按钮高度 {height}"
        );

        // 最小窗口同样不能把标题行撑高。
        show_sized(&harness.window, 640.0, 420.0);
        let _ = harness.window.window().take_snapshot();
        let height = harness.window.get_create_button_height();
        assert!(
            height > 0.0 && height <= 40.0,
            "640×420 空映射页按钮高度异常：{height}"
        );
    }

    /// 回收站列表事件只更新页内数据，不能覆盖全局连接状态行。
    #[test]
    fn trash_list_keeps_connection_status() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let accepted = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![accepted.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        assert_eq!(
            harness.window.get_status(),
            "已连接：laptop（192.168.1.20:47001）"
        );

        harness.window.set_tab(3);
        let now = now_ms();
        harness.apply(trash_event(vec![trash_entry(
            1,
            10,
            "docs/old.txt",
            10,
            now - 1_000,
            TrashStateView::Unknown,
        )]));
        assert_eq!(harness.models.trash_groups.row_count(), 1);
        assert_eq!(
            harness.window.get_status(),
            "已连接：laptop（192.168.1.20:47001）"
        );
    }

    /// 用户关过临期提醒后，列表刷新不能把同一会话的关闭状态重新打开。
    #[test]
    fn trash_refresh_keeps_dismissed_warning_hidden() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.window.set_mobile(true);
        harness.window.set_trash_warning_dismissed(true);
        let now = now_ms();
        harness.apply(trash_event(vec![trash_entry(
            1,
            10,
            "docs/soon.txt",
            10,
            now,
            TrashStateView::Restorable,
        )]));
        assert!(
            harness.window.get_trash_warning_dismissed(),
            "刷新列表后已关闭的临期提醒重新出现"
        );
    }

    /// 冲突选择保存后：警告、状态行与逐项文案立即更新；执行结束清空预演操作。
    #[test]
    fn saving_conflict_choices_refreshes_warning_and_rows() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.select(ready.mapping_id);

        let confirmation = DeletePreviewView {
            deletions: vec![PathBuf::from("docs/old.txt")],
            total_entries: 3,
            first_strict_sync: true,
        };
        let counts = PreviewCounts {
            total: 3,
            different: 2,
            trashes: 1,
            conflicts: 2,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(
            ready.mapping_id,
            counts,
            vec![
                item(
                    "docs/a.txt",
                    PreviewClass::DifferentBoth,
                    PreviewAction::Conflict,
                    Some(10),
                    Some(20),
                ),
                item(
                    "docs/b.txt",
                    PreviewClass::DifferentBoth,
                    PreviewAction::Conflict,
                    Some(30),
                    Some(40),
                ),
            ],
            Some(confirmation),
        ));
        assert!(harness.window.get_preview_warning().contains("冲突待解决"));
        assert!(
            harness
                .window
                .get_preview_warning()
                .contains("确认删除清单")
        );
        assert!(harness.window.get_status().contains("冲突待解决"));
        assert!(harness.window.get_needs_delete_confirm());

        harness.state.conflict_draft = vec![
            Some(ConflictChoice::KeepRemote),
            Some(ConflictChoice::KeepLocal),
        ];
        assert!(save_conflict_choices(
            &harness.window,
            &mut harness.state,
            &harness.models
        ));
        assert!(!harness.window.get_preview_warning().contains("冲突待解决"));
        assert!(
            harness
                .window
                .get_preview_warning()
                .contains("确认删除清单")
        );
        assert!(harness.window.get_status().contains("冲突已全部选择"));
        assert!(harness.window.get_can_execute());
        assert_eq!(harness.window.get_conflict_chosen(), 2);
        let rows = &harness.models.preview;
        assert_eq!(rows.row_count(), 2);
        assert!(rows.row_data(0).unwrap().detail.contains("已选：保留对方"));
        assert!(rows.row_data(1).unwrap().detail.contains("已选：保留本地"));

        harness.apply(HostEvent::Finished(localsync_engine::SyncSummaryView {
            mapping_id: ready.mapping_id,
            terminal: SyncTerminalView::Pending,
            compare: CompareMode::Hash,
            pulled_files: 2,
            pulled_bytes: 60,
            resumed_files: 0,
            created_dirs: 0,
            retained_local: 0,
            deleted_files: 1,
            deleted_dirs: 0,
            deleted_bytes: 10,
            archived_conflicts: 1,
            conflicts_resolved: 2,
            pending: 1,
            collisions: 0,
            verify_diff: 0,
        }));
        assert_eq!(harness.window.get_preview_warning(), "");
        assert!(!harness.window.get_needs_delete_confirm());
        assert!(harness.window.get_summary_open());
        assert!(!harness.window.get_can_execute());
        assert!(harness.window.get_status().starts_with("同步结束："));
    }

    /// 入站服务期间不能提示「去连接」：同步命令仍属于出站方向。
    #[test]
    fn progress_and_finish_update_sync_state() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.select(ready.mapping_id);
        let counts = PreviewCounts {
            total: 1,
            remote_only: 1,
            pulls: 1,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(ready.mapping_id, counts, Vec::new(), None));
        assert!(harness.window.get_can_execute());

        harness.apply(HostEvent::Progress(localsync_engine::ProgressView {
            mapping_id: ready.mapping_id,
            path: PathBuf::from("docs/a.txt"),
            received: 512,
            total: 1024,
            resumed_from: 0,
            file_index: 0,
            files_total: 1,
            bytes_done: 512,
            bytes_total: 1024,
        }));
        assert!(harness.window.get_syncing());
        assert!((harness.window.get_progress() - 0.5).abs() < f32::EPSILON);
        assert_eq!(harness.window.get_progress_count(), "1 / 1 个文件");
        assert_eq!(harness.window.get_progress_bytes(), "512 B / 1.0 KiB");

        harness.apply(HostEvent::Finished(localsync_engine::SyncSummaryView {
            mapping_id: ready.mapping_id,
            terminal: SyncTerminalView::Consistent,
            compare: CompareMode::Hash,
            pulled_files: 1,
            pulled_bytes: 1024,
            resumed_files: 0,
            created_dirs: 0,
            retained_local: 0,
            deleted_files: 0,
            deleted_dirs: 0,
            deleted_bytes: 0,
            archived_conflicts: 0,
            conflicts_resolved: 0,
            pending: 0,
            collisions: 0,
            verify_diff: 0,
        }));
        assert!(!harness.window.get_syncing());
        assert!(harness.window.get_summary_open());
        assert!(harness.window.get_summary_text().contains("终局：一致"));
        assert_eq!(harness.window.get_summary_title(), "同步完成 · 一致");
        assert_eq!(harness.window.get_summary_tone(), 1);
        assert!(harness.models.summary_stats.row_count() >= 1);
        assert!(!harness.window.get_can_execute());
    }

    /// 「校验失败」是可读终局：标题、状态行与统计都要说明差异数，
    /// 不能只留在底层错误码 / 完成态里。
    #[test]
    fn verification_failure_summary_names_the_difference_count() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Strict);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connected_event(0xab, "laptop"));

        harness.apply(HostEvent::Finished(localsync_engine::SyncSummaryView {
            mapping_id: ready.mapping_id,
            terminal: SyncTerminalView::Inconsistent,
            compare: CompareMode::Hash,
            pulled_files: 3,
            pulled_bytes: 2048,
            resumed_files: 0,
            created_dirs: 0,
            retained_local: 0,
            deleted_files: 0,
            deleted_dirs: 0,
            deleted_bytes: 0,
            archived_conflicts: 0,
            conflicts_resolved: 0,
            pending: 0,
            collisions: 0,
            verify_diff: 2,
        }));

        assert_eq!(harness.window.get_summary_title(), "同步完成 · 校验未通过");
        assert_eq!(harness.window.get_summary_tone(), 3);
        assert_eq!(
            harness.window.get_status(),
            "同步结束：校验未通过",
            "状态行不能把校验失败写成成功"
        );
        assert!(
            harness
                .window
                .get_summary_subtitle()
                .contains("校验有 2 处差异"),
            "终局副标题应给出差异数：{}",
            harness.window.get_summary_subtitle()
        );
        assert!(
            harness.window.get_summary_text().contains("校验差异"),
            "统计区应包含校验差异"
        );
    }

    /// M7ai：同步中提供「停止同步」，点击触发回调；取消终局写成「已停止」，
    /// 不把用户主动停止误报成失败。
    #[test]
    fn stop_sync_is_available_while_running_and_reports_stopped() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.select(ready.mapping_id);
        let counts = PreviewCounts {
            total: 1,
            remote_only: 1,
            pulls: 1,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(ready.mapping_id, counts, Vec::new(), None));
        harness.apply(HostEvent::Progress(localsync_engine::ProgressView {
            mapping_id: ready.mapping_id,
            path: PathBuf::from("docs/a.txt"),
            received: 512,
            total: 1024,
            resumed_from: 0,
            file_index: 0,
            files_total: 1,
            bytes_done: 512,
            bytes_total: 1024,
        }));
        assert!(harness.window.get_syncing());
        assert!(harness.window.get_can_stop_sync(), "同步中必须提供停止入口");
        // 已请求停止后按钮置灰，避免重复发送。
        harness.window.set_stopping(true);
        assert!(!harness.window.get_can_stop_sync());
        harness.window.set_stopping(false);

        let fired = Rc::new(Cell::new(false));
        let flag = Rc::clone(&fired);
        harness.window.on_cancel_sync(move || flag.set(true));
        show_sized(&harness.window, 900.0, 600.0);
        'probe: for y in (470..=600).step_by(4) {
            for x in (540..=890).step_by(8) {
                let (x, y) = (f64::from(x) as f32, f64::from(y) as f32);
                click_at(&harness.window, x, y);
                if fired.get() {
                    break 'probe;
                }
            }
        }
        assert!(fired.get(), "同步中的停止按钮必须响应鼠标点击");

        harness.apply(HostEvent::Finished(localsync_engine::SyncSummaryView {
            mapping_id: ready.mapping_id,
            terminal: SyncTerminalView::Cancelled,
            compare: CompareMode::Hash,
            pulled_files: 1,
            pulled_bytes: 1024,
            resumed_files: 0,
            created_dirs: 0,
            retained_local: 0,
            deleted_files: 0,
            deleted_dirs: 0,
            deleted_bytes: 0,
            archived_conflicts: 0,
            conflicts_resolved: 0,
            pending: 0,
            collisions: 0,
            verify_diff: 0,
        }));
        assert!(!harness.window.get_syncing());
        assert!(!harness.window.get_can_stop_sync());
        assert_eq!(harness.window.get_summary_title(), "同步已停止");
        assert_eq!(harness.window.get_summary_tone(), 2);
        assert_eq!(harness.window.get_status(), "同步已停止");
        assert!(
            harness
                .window
                .get_summary_subtitle()
                .contains("重新检查变化"),
            "停止后要提示可继续，而不是只报终局"
        );
        assert!(
            !harness.window.get_can_execute(),
            "必须重新检查后才能再执行"
        );
    }

    /// 错误状态行只展示可执行原因；红色提示条本身已表达“错误”，
    /// 不再拼接前缀和泛化建议，避免手机上多占两行。
    #[test]
    fn error_status_keeps_detail_without_verbose_suffix() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Error {
            detail: "剩余空间不足：需要 1 KB".to_owned(),
        });
        assert_eq!(harness.window.get_status(), "剩余空间不足：需要 1 KB");
        assert_eq!(harness.window.get_status_kind(), 3);
        assert!(harness.window.get_status_error());
        // 页内通知条已经常驻显示同一句话，不再叠一个同文 Toast。
        assert_eq!(harness.window.get_toast(), "");
    }

    /// 连接失败只留一条可见通道：红色页内通知条常驻，不叠 Toast。
    #[test]
    fn connect_failure_uses_the_notice_bar_without_a_second_toast() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        harness.open_device(DeviceId::from_bytes([0xab; 32]));
        harness.window.set_connecting(true);
        harness.window.set_status("正在连接：laptop".into());

        harness.apply(HostEvent::Error {
            detail: "连接超时：对端无响应，设备可能已离线".to_owned(),
        });
        assert!(!harness.window.get_connecting());
        assert_eq!(
            harness.window.get_status(),
            "连接超时：对端无响应，设备可能已离线"
        );
        assert_eq!(harness.window.get_status_kind(), 3);
        assert_eq!(
            harness.window.get_toast(),
            "",
            "同一条失败不得同时用通知条与 Toast 提示"
        );
    }

    /// 通知条里的图标与文字共用一条中线：图标曾贴顶，与单行文字差 6px。
    #[test]
    fn notice_icon_and_text_share_a_vertical_center() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Error {
            detail: "连接超时：对端无响应，设备可能已离线".to_owned(),
        });
        let image = harness.render(900.0, 600.0);

        // 通知条是页面顶部唯一的长条红色描边：先找上下边框行，再取内部。
        let ink_rows: Vec<u32> = (0..600)
            .filter(|y| {
                (0..900)
                    .filter(|x| is_danger_ink(image.get_pixel(*x, *y)))
                    .count()
                    > 300
            })
            .collect();
        assert_eq!(ink_rows.len(), 2, "没找到通知条边框：{ink_rows:?}");
        let (top, bottom) = (ink_rows[0], ink_rows[1]);
        let left = (0..900)
            .find(|x| is_danger_ink(image.get_pixel(*x, top)))
            .unwrap();
        let right = (0..900)
            .rev()
            .find(|x| is_danger_ink(image.get_pixel(*x, top)))
            .unwrap();

        let rows_with_ink = |x0: u32, x1: u32| -> Vec<u32> {
            (top + 1..bottom)
                .filter(|y| (x0..x1).any(|x| is_danger_ink(image.get_pixel(x, *y))))
                .collect()
        };
        // 图标在左内边距内（宽 16px），文字从图标右侧 8px 处开始。
        let icon = rows_with_ink(left + 8, left + 30);
        let text = rows_with_ink(left + 38, right - 48);
        assert!(!icon.is_empty(), "通知条里没有图标");
        assert!(!text.is_empty(), "通知条里没有文字");
        let center = |rows: &[u32]| (f64::from(rows[0]) + f64::from(rows[rows.len() - 1])) / 2.0;
        let diff = (center(&icon) - center(&text)).abs();
        assert!(
            diff <= 1.5,
            "图标与文字没有共用中线（Δ={diff}px）：icon={icon:?} text={text:?}"
        );
    }

    /// 页内通知可手动关闭：关闭后回到真实空闲状态，错误样式一并清掉。
    #[test]
    fn dismissing_notice_restores_idle_status() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Error {
            detail: "连接超时：对端无响应，设备可能已离线".to_owned(),
        });
        assert_eq!(harness.window.get_status_kind(), 3);
        assert!(harness.window.get_status_error());

        dismiss_notice(&harness.window, &harness.state);
        assert_eq!(harness.window.get_status_kind(), 0);
        assert!(!harness.window.get_status_error());
        assert_eq!(harness.window.get_status(), "正在搜索同一网络下的设备…");
    }

    /// 错误通知不被 mDNS 设备进出冲掉：只有用户关闭、下一次操作或会话事件才替换。
    #[test]
    fn error_notice_survives_discovery_churn() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        harness.apply(HostEvent::Error {
            detail: "连接超时：对端无响应，设备可能已离线".to_owned(),
        });

        harness.apply(HostEvent::Peers(vec![displayed_peer(
            0xab,
            "laptop",
            "192.168.1.20:47001",
        )]));
        assert_eq!(harness.window.get_status_kind(), 3);
        assert_eq!(
            harness.window.get_status(),
            "连接超时：对端无响应，设备可能已离线"
        );

        // 关闭后普通状态仍随发现刷新（不能因为错误保护把发现状态锁死）。
        dismiss_notice(&harness.window, &harness.state);
        assert_eq!(harness.window.get_status(), "已发现 1 台设备");
    }

    #[test]
    fn dialog_keeps_input_on_error_and_closes_after_mappings() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.window.set_dialog("create".into());
        harness.window.set_dialog_busy(true);
        harness.state.dialog_pending = true;

        harness.apply(HostEvent::Error {
            detail: "目录不存在".to_owned(),
        });
        assert_eq!(harness.window.get_dialog(), "create");
        assert_eq!(harness.window.get_dialog_error(), "目录不存在");
        assert!(!harness.window.get_dialog_busy());
        assert!(!harness.state.dialog_pending);

        harness.window.set_dialog_busy(true);
        harness.state.dialog_pending = true;
        harness.apply(HostEvent::Mappings(Vec::new()));
        assert_eq!(harness.window.get_dialog(), "");
        assert!(!harness.window.get_dialog_busy());
    }

    #[test]
    fn dialog_command_maps_ui_fields_to_commands() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());

        // 没有任何已配对设备也能把目录加入「我的目录」。
        harness.window.set_dialog("create".into());
        harness.window.set_mapping_name("文档".into());
        harness.window.set_mapping_root("D:/sync/docs".into());
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        let HostCommand::AddDirectory { root, name, shared } = command else {
            panic!("应为 AddDirectory");
        };
        assert_eq!(root, PathBuf::from("D:/sync/docs"));
        assert_eq!(name, "文档");
        assert!(!shared, "添加目录默认不共享");
        harness.window.set_add_shared(true);
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        assert!(matches!(
            command,
            HostCommand::AddDirectory { shared: true, .. }
        ));
        harness.window.set_add_shared(false);

        harness.window.set_mapping_root("  ".into());
        assert_eq!(
            dialog_command(&harness.window, &harness.state).unwrap_err(),
            "请输入本机目录"
        );

        // 修改目录 / 删除 / 撤销都使用当前选中的映射。
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.state.selected = Some(ready.mapping_id);

        harness.window.set_dialog("change-root".into());
        harness.window.set_mapping_root("D:/sync/new".into());
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        assert!(matches!(
            command,
            HostCommand::ChangeMappingRoot { mapping_id, root }
                if mapping_id == ready.mapping_id && root.as_path() == Path::new("D:/sync/new")
        ));

        harness.window.set_dialog("delete".into());
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        assert!(matches!(
            command,
            HostCommand::DeleteMapping { mapping_id } if mapping_id == ready.mapping_id
        ));

        harness.window.set_dialog("revoke".into());
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        assert!(matches!(
            command,
            HostCommand::RevokeGrant { mapping_id } if mapping_id == ready.mapping_id
        ));

        // 目录修改 / 移除走目录本身，不依赖任何映射。
        harness.state.selected_directory = Some(9);
        harness.window.set_dialog("change-share".into());
        harness.window.set_mapping_name("新名称".into());
        harness.window.set_mapping_root("D:/sync/new-share".into());
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        assert!(matches!(
            command,
            HostCommand::UpdateDirectory { directory_id, root, name }
                if directory_id == 9
                    && root.as_path() == Path::new("D:/sync/new-share")
                    && name == "新名称"
        ));

        harness.window.set_dialog("remove-directory".into());
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        assert!(matches!(
            command,
            HostCommand::RemoveDirectory { directory_id } if directory_id == 9
        ));

        // 一键清理应用数据不需要选中任何目录 / 映射，确认后直接下发命令。
        harness.state.selected = None;
        harness.state.selected_directory = None;
        harness.window.set_dialog("clear-data".into());
        assert!(matches!(
            dialog_command(&harness.window, &harness.state).unwrap(),
            HostCommand::ClearAppData
        ));
    }

    /// 本机页「清理应用数据」入口打开二次确认，确认后清理事件清空设备 / 目录 /
    /// 映射 / 回收站并回到初始界面，同时保留附近的发现列表。
    #[test]
    fn clear_app_data_button_opens_confirm_and_event_resets_views() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Peers(vec![displayed_peer(
            0xab,
            "laptop",
            "192.168.1.20:47001",
        )]));
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let ready = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(HostEvent::Directories(vec![share(
            7,
            "docs",
            "D:/sync/docs",
            false,
            1,
            1,
        )]));
        harness.apply(trash_event(vec![trash_entry(
            1,
            7,
            "old.txt",
            10,
            now_ms() - 1_000,
            TrashStateView::Restorable,
        )]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.window.set_tab(1);
        show_sized(&harness.window, 900.0, 600.0);

        // 点击本机页的危险按钮（唯一红底主按钮）应打开确认框，而不是直接清理。
        let image = harness.render(900.0, 600.0);
        let hits = (192..image.width())
            .flat_map(|x| (40..image.height()).map(move |y| (x, y)))
            .filter(|(x, y)| is_danger_ink(image.get_pixel(*x, *y)))
            .collect::<Vec<_>>();
        assert!(!hits.is_empty(), "本机页没有渲染「清理应用数据」按钮");
        let center_x = hits.iter().map(|(x, _)| *x).sum::<u32>() as f32 / hits.len() as f32;
        let center_y = hits.iter().map(|(_, y)| *y).sum::<u32>() as f32 / hits.len() as f32;
        click_at(&harness.window, center_x, center_y);
        assert_eq!(harness.window.get_dialog(), "clear-data");

        harness.window.set_dialog_busy(true);
        harness.state.selected = Some(ready.mapping_id);
        harness.state.selected_device = Some(ready.peer);
        harness.state.previewing = true;
        harness.apply(HostEvent::AppDataCleared {
            peer_name: PeerName::new("laptop").unwrap(),
            trash_failed: 0,
            trash_error: None,
        });

        assert_eq!(harness.window.get_dialog(), "");
        assert!(!harness.window.get_dialog_busy());
        assert_eq!(harness.window.get_tab(), 0);
        assert_eq!(harness.window.get_device_name(), "laptop");
        assert!(!harness.window.get_connected());
        assert!(!harness.window.get_previewing());
        assert_eq!(harness.models.trusted.row_count(), 0);
        assert_eq!(harness.models.mappings.row_count(), 0);
        assert_eq!(harness.models.directories.row_count(), 0);
        assert_eq!(harness.models.trash.row_count(), 0);
        assert_eq!(harness.window.get_trash_pending_count(), 0);
        assert!(harness.state.trusted.is_empty());
        assert!(harness.state.mappings.is_empty());
        assert!(harness.state.directories.is_empty());
        assert!(harness.state.trash.is_empty());
        assert!(harness.state.selected.is_none());
        assert!(harness.state.selected_device.is_none());
        assert_eq!(harness.models.peers.row_count(), 1, "附近发现列表保留");
        assert_eq!(harness.window.get_status_kind(), 1);
        assert_eq!(
            harness.window.get_status(),
            "应用数据已清理；目录内容未删除"
        );
        assert!(!harness.window.get_status_error());

        // 回收站副本删除失败不能静默成功，状态行要显示数量与原因。
        harness.apply(HostEvent::AppDataCleared {
            peer_name: PeerName::new("laptop").unwrap(),
            trash_failed: 1,
            trash_error: Some("拒绝访问".to_owned()),
        });
        assert_eq!(harness.window.get_status_kind(), 2);
        assert_eq!(
            harness.window.get_status(),
            "应用数据已清理，但有 1 项回收站副本未删除：拒绝访问"
        );
    }

    /// 紧凑布局不增加新卡片：「清除数据」与「导出日志」在身份卡片底部单独一行，
    /// 且 360 宽下留在内容区内可点。
    #[test]
    fn clear_data_button_stays_inside_identity_card_on_phone() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.window.set_mobile(true);
        harness.apply(ready_event());
        harness.window.set_tab(1);
        show_sized(&harness.window, 360.0, 760.0);
        let image = harness.render(360.0, 760.0);
        let hits = (0..image.width())
            .flat_map(|x| (0..image.height()).map(move |y| (x, y)))
            .filter(|(x, y)| is_danger_ink(image.get_pixel(*x, *y)))
            .collect::<Vec<_>>();
        assert!(!hits.is_empty(), "360 宽下没有渲染「清除数据」按钮");
        let right = hits.iter().map(|(x, _)| *x).max().unwrap();
        assert!(right < 344, "「清除数据」按钮超出内容区：x={right}");
        let center_x = hits.iter().map(|(x, _)| *x).sum::<u32>() as f32 / hits.len() as f32;
        let center_y = hits.iter().map(|(_, y)| *y).sum::<u32>() as f32 / hits.len() as f32;
        click_at(&harness.window, center_x, center_y);
        assert_eq!(harness.window.get_dialog(), "clear-data");
    }

    /// 本机页身份卡片在「导出日志」左侧显示当前应用版本，并随界面语言切换。
    #[test]
    fn local_identity_shows_app_version_and_follows_language() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        assert_eq!(
            h.window.get_app_version(),
            format!("版本 {}", env!("CARGO_PKG_VERSION"))
        );
        h.window.set_tab(1);
        show_sized(&h.window, 360.0, 760.0);
        let _ = h.window.window().take_snapshot();

        apply_ui_locale(&h.window, &mut h.state, &h.models, LocalePreference::En);
        assert_eq!(
            h.window.get_app_version(),
            format!("Version {}", env!("CARGO_PKG_VERSION"))
        );
        apply_ui_locale(&h.window, &mut h.state, &h.models, LocalePreference::ZhCn);
        assert_eq!(
            h.window.get_app_version(),
            format!("版本 {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn disconnect_clears_preview_and_connect_permission() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.select(ready.mapping_id);
        assert!(harness.window.get_selected_can_preview());
        harness.apply(preview_event(
            ready.mapping_id,
            PreviewCounts {
                total: 1,
                remote_only: 1,
                pulls: 1,
                ..PreviewCounts::default()
            },
            Vec::new(),
            None,
        ));
        assert!(harness.window.get_preview_open());
        assert!(harness.window.get_can_execute());

        harness.apply(HostEvent::Disconnected {
            peer: DeviceId::from_bytes([0xab; 32]),
            detail: "连接断开".to_owned(),
        });
        assert!(!harness.window.get_preview_open());
        assert!(!harness.window.get_can_execute());
        assert!(!harness.window.get_selected_can_preview());
    }

    #[test]
    fn clearing_preview_restores_preview_gate_for_selected_mapping() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![ready.clone()]));
        h.apply(connected_event(0xab, "laptop"));
        h.select(ready.mapping_id);
        assert!(h.window.get_selected_can_preview());

        // 预演请求发出后 previewing=true；此时到达的映射刷新会关掉按钮门禁，
        // 而预演结果到达时不再重算，这正是离开预演后按钮仍禁用的来源。
        h.state.previewing = true;
        h.apply(HostEvent::Mappings(vec![ready.clone()]));
        assert!(!h.window.get_selected_can_preview());
        h.apply(preview_event(
            ready.mapping_id,
            loose_counts(),
            vec![item(
                "docs/new.txt",
                PreviewClass::RemoteOnly,
                PreviewAction::Pull,
                None,
                Some(10),
            )],
            None,
        ));
        assert!(h.window.get_preview_open());
        assert!(!h.window.get_selected_can_preview());

        // 离开预演（取消 / 返回目录）后必须重新允许同一个映射再次预演。
        clear_preview(&h.window, &mut h.state, &h.models);
        assert!(!h.window.get_preview_open());
        assert!(h.window.get_selected_can_preview());
    }

    #[test]
    fn preview_rows_skip_same_and_mark_destructive_actions() {
        let items = vec![
            item(
                "docs/same.txt",
                PreviewClass::Same,
                PreviewAction::Skip,
                Some(1),
                Some(1),
            ),
            item(
                "docs/new.txt",
                PreviewClass::RemoteOnly,
                PreviewAction::Pull,
                None,
                Some(2048),
            ),
            item(
                "docs/old.txt",
                PreviewClass::LocalOnly,
                PreviewAction::Trash,
                Some(1024),
                None,
            ),
            item(
                "docs/conflict.txt",
                PreviewClass::DifferentBoth,
                PreviewAction::Conflict,
                Some(3),
                Some(4),
            ),
        ];
        let rows = preview_rows(&items, &[]);
        assert_eq!(rows.len(), 3);
        let new = rows
            .iter()
            .find(|row| row.path == "docs/new.txt")
            .expect("new.txt 应出现在差异行中");
        assert!(!new.warning);
        assert_eq!(new.detail, "对方新增 · 下载到本机");
        assert!(new.size.contains("对方"));
        let old = rows
            .iter()
            .find(|row| row.path == "docs/old.txt")
            .expect("old.txt 应出现在差异行中");
        assert!(old.warning);
        assert_eq!(old.detail, "本机独有 · 移入回收站");
        let conflict = rows
            .iter()
            .find(|row| row.path == "docs/conflict.txt")
            .expect("conflict.txt 应出现在差异行中");
        assert!(conflict.warning);
        assert_eq!(conflict.detail, "本机 3 B → 对方 4 B");
    }

    #[test]
    fn conflict_rows_show_item_sizes_instead_of_a_repeated_hint() {
        let items = vec![
            item(
                "docs/a.txt",
                PreviewClass::DifferentBoth,
                PreviewAction::Conflict,
                Some(1),
                Some(2),
            ),
            item(
                "docs/b.txt",
                PreviewClass::DifferentBoth,
                PreviewAction::Conflict,
                Some(3),
                Some(4),
            ),
        ];
        let rows = preview_rows(&items, &[]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].detail, "本机 1 B → 对方 2 B");
        assert_eq!(rows[1].detail, "本机 3 B → 对方 4 B");
        assert!(
            rows.iter().all(|row| !row.detail.contains("需要你选择")),
            "同一句提示不应逐项重复；每行显示自己的大小"
        );
    }

    #[test]
    fn directory_picker_lists_directories_and_selects_root() {
        init_headless_backend();
        let base = std::env::temp_dir().join(format!(
            "localsync-ui-picker-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let alpha = base.join("alpha");
        let beta = base.join("beta");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        std::fs::write(base.join("file.txt"), b"x").unwrap();

        let mut h = Harness::new();
        h.window.set_mapping_root(base.display().to_string().into());
        open_directory_picker(&h.window, &mut h.state, &h.models);
        assert!(h.window.get_picker_open());
        let names: Vec<String> = (0..h.models.picker_entries.row_count())
            .filter_map(|index| h.models.picker_entries.row_data(index))
            .map(|row| row.name.to_string())
            .collect();
        assert!(names.iter().any(|name| name == "alpha"));
        assert!(names.iter().any(|name| name == "beta"));
        assert!(!names.iter().any(|name| name == "file.txt"));

        load_picker_directory(&h.window, &mut h.state, &h.models, &alpha);
        assert!(h.window.get_picker_path().ends_with("alpha"));
        h.window.set_dialog_error("旧的路径错误".into());
        select_picker_directory(&h.window, &mut h.state, &h.models);
        assert!(!h.window.get_picker_open());
        assert!(h.window.get_mapping_root().ends_with("alpha"));
        assert_eq!(
            h.window.get_dialog_error(),
            "",
            "选择目录后应清掉旧的校验提示"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn preview_filter_narrows_rows_and_keeps_counts() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![ready.clone()]));
        h.apply(connected_event(0xab, "laptop"));
        h.select(ready.mapping_id);
        h.apply(preview_event(
            ready.mapping_id,
            PreviewCounts {
                total: 3,
                remote_only: 1,
                local_only: 1,
                different: 1,
                pulls: 1,
                trashes: 1,
                conflicts: 1,
                ..PreviewCounts::default()
            },
            vec![
                item(
                    "docs/new.txt",
                    PreviewClass::RemoteOnly,
                    PreviewAction::Pull,
                    None,
                    Some(10),
                ),
                item(
                    "docs/old.txt",
                    PreviewClass::LocalOnly,
                    PreviewAction::Trash,
                    Some(20),
                    None,
                ),
                item(
                    "docs/conflict.txt",
                    PreviewClass::DifferentBoth,
                    PreviewAction::Conflict,
                    Some(1),
                    Some(2),
                ),
            ],
            None,
        ));
        assert_eq!(h.models.preview.row_count(), 3);
        h.state.preview_filter = 4;
        refresh_preview_state(&h.window, &h.state, &h.models);
        assert_eq!(h.models.preview.row_count(), 1);
        assert_eq!(h.models.preview.row_data(0).unwrap().path, "docs/old.txt");
        assert!(
            h.window
                .get_preview_filters()
                .row_data(4)
                .unwrap()
                .contains("1")
        );
        h.state.preview_filter = 1;
        refresh_preview_state(&h.window, &h.state, &h.models);
        assert_eq!(h.models.preview.row_count(), 1);
        assert_eq!(
            h.models.preview.row_data(0).unwrap().path,
            "docs/conflict.txt"
        );
    }

    /// 面板计数只能来自逐行动作，不能直接相加宿主统计：
    /// `pulls` 含覆盖、`pending` 含冲突，相加会重复计数。
    #[test]
    fn preview_counts_come_from_distinct_rows() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        h.apply(HostEvent::Mappings(vec![ready.clone()]));
        h.apply(connected_event(0xab, "laptop"));
        h.select(ready.mapping_id);
        // 宿主统计故意与逐行清单不一致：面板必须以逐行清单为准。
        h.apply(preview_event(
            ready.mapping_id,
            PreviewCounts {
                total: 99,
                same: 8,
                pulls: 50,
                overwrites: 40,
                trashes: 30,
                conflicts: 20,
                pending: 10,
                retains: 5,
                ..PreviewCounts::default()
            },
            vec![
                item(
                    "docs/new.txt",
                    PreviewClass::RemoteOnly,
                    PreviewAction::Pull,
                    None,
                    Some(10),
                ),
                item(
                    "docs/updated.txt",
                    PreviewClass::RemoteChanged,
                    PreviewAction::PullOverwrite,
                    Some(5),
                    Some(6),
                ),
                item(
                    "docs/old.txt",
                    PreviewClass::LocalOnly,
                    PreviewAction::Trash,
                    Some(7),
                    None,
                ),
                item(
                    "docs/conflict.txt",
                    PreviewClass::DifferentBoth,
                    PreviewAction::Conflict,
                    Some(1),
                    Some(2),
                ),
                item(
                    "docs/pending.txt",
                    PreviewClass::DifferentBoth,
                    PreviewAction::MarkPending,
                    Some(3),
                    Some(4),
                ),
                item(
                    "docs/collision.txt",
                    PreviewClass::PathCollision,
                    PreviewAction::SkipCollision,
                    None,
                    None,
                ),
                item(
                    "docs/keep.txt",
                    PreviewClass::LocalOnly,
                    PreviewAction::KeepLocal,
                    Some(8),
                    None,
                ),
            ],
            None,
        ));

        // 全部 7 = 将变化 6 + 保留 1；将变化 6 = 新增 1 + 更新 1 + 删除 1 + 待处理 3。
        assert_eq!(h.window.get_preview_total(), "7");
        assert_eq!(h.window.get_preview_counts(), "6");
        let filters: Vec<String> = (0..6)
            .filter_map(|index| h.window.get_preview_filters().row_data(index))
            .map(|label| label.to_string())
            .collect();
        assert_eq!(
            filters,
            ["全部 7", "待处理 3", "新增 1", "更新 1", "删除 1", "冲突 1"]
        );
        assert_eq!(
            h.window.get_status(),
            "检查完成：6 项待处理，1 个冲突待解决"
        );
        let detail = h.window.get_preview_counts_detail();
        for part in [
            "新增 1 项",
            "更新 1 项",
            "删除 1 项",
            "冲突 1 项",
            "待定 1 项",
            "碰撞 1 项",
            "保留 1 项",
            "无变化 8 项",
        ] {
            assert!(detail.contains(part), "统计口径缺少 {part}：{detail}");
        }
    }

    #[test]
    fn format_bytes_covers_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024 / 2), "1.5 GiB");
    }

    #[test]
    fn delete_rows_split_parent_and_name() {
        let row = delete_row(Path::new("docs/archive/2025/plan.md"));
        assert_eq!(row.path, "docs/archive/2025/plan.md");
        assert_eq!(row.name, "plan.md");
        assert_eq!(row.parent, "docs/archive/2025");

        let row = delete_row(Path::new("top.txt"));
        assert_eq!(row.name, "top.txt");
        assert_eq!(row.parent, "");
    }

    #[test]
    fn delete_percent_handles_zero_and_small_shares() {
        assert_eq!(delete_percent(0, 0), "0%");
        assert_eq!(delete_percent(0, 12), "0%");
        assert_eq!(delete_percent(2, 12), "16%");
        assert_eq!(delete_percent(1, 1000), "<1%");
        assert_eq!(delete_percent(20, 12), "100%");
    }

    #[test]
    fn trusted_name_update_refreshes_connected_name_and_status() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let peer_id = DeviceId::from_bytes([0xab; 32]);
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "旧名字")]));
        harness.apply(connected_event(0xab, "旧名字"));
        assert_eq!(harness.window.get_connected_name(), "旧名字");
        let before = harness.window.get_status();

        // 对端在会话中改名后，信任列表带来新名字并同步到会话展示。
        harness.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: peer_id,
            name: "工作机".to_owned(),
            paired_at: Some(1_000_000),
            last_seen_at: None,
            last_addr: None,
        }]));
        assert_eq!(harness.window.get_connected_name(), "工作机");
        assert_eq!(harness.models.trusted.row_data(0).unwrap().title, "工作机");
        assert!(harness.window.get_status().contains("工作机"));
        assert_ne!(harness.window.get_status(), before);
    }

    #[test]
    fn parse_mapping_id_roundtrips_hex() {
        let id = MappingId::from_bytes([0xab; 16]);
        assert_eq!(parse_mapping_id(&id.to_hex()), Some(id));
        assert_eq!(parse_mapping_id("00"), None);
        assert_eq!(parse_mapping_id(&format!("{}zz", "00".repeat(15))), None);

        let device = DeviceId::from_bytes([0xcd; 32]);
        assert_eq!(parse_device_id(&device.to_hex()), Some(device));
        assert_eq!(parse_device_id("00"), None);
    }

    #[test]
    fn peer_rows_strip_service_suffix_and_keep_addresses() {
        let rows = peer_rows(
            &[
                peer(0xab, "192.168.1.10:47001"),
                peer(0x01, "10.0.0.2:47001"),
            ],
            &[],
            &HashSet::new(),
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "device-171");
        assert_eq!(rows[0].host, "host-171.local");
        assert!(rows[0].addresses.contains("192.168.1.10:47001"));
        assert!(rows[1].addresses.contains("10.0.0.2:47001"));
        assert_eq!(rows[0].prefix, "ab".repeat(8));
    }

    #[test]
    fn peer_rows_hide_paired_devices() {
        let rows = peer_rows(
            &[
                peer(0xab, "192.168.1.10:47001"),
                peer(0x01, "10.0.0.2:47001"),
            ],
            &[trusted(0x01, "laptop")],
            &HashSet::new(),
        );
        assert_eq!(rows.len(), 1, "已配对设备不应留在「附近设备」里");
        assert_eq!(rows[0].prefix, "ab".repeat(8));
    }

    #[test]
    fn trusted_rows_use_relative_time_and_short_id() {
        let now = 10 * 86_400_000;
        let state = UiState {
            trusted: vec![
                TrustedDeviceView {
                    device_id: DeviceId::from_bytes([0xab; 32]),
                    name: "laptop".to_owned(),
                    paired_at: Some(now - 3 * 86_400_000),
                    last_seen_at: Some(now - 120_000),
                    last_addr: Some("192.168.1.20:47001".to_owned()),
                },
                TrustedDeviceView {
                    device_id: DeviceId::from_bytes([0x01; 32]),
                    name: "phone".to_owned(),
                    paired_at: None,
                    last_seen_at: None,
                    last_addr: None,
                },
            ],
            ..UiState::default()
        };
        let rows = trusted_rows(&state, now);
        assert_eq!(rows[0].title, "laptop");
        assert_eq!(rows[0].id, "abababababababab…");
        assert_eq!(rows[0].paired, "配对：3 天前");
        assert_eq!(rows[0].seen, "最近连接：2 分钟前");
        assert_eq!(rows[0].addr, "192.168.1.20:47001");
        assert!(!rows[0].online);
        assert!(!rows[0].connected);
        assert_eq!(rows[0].state, "离线");
        assert_eq!(rows[0].summary, "还没有共享目录");
        assert_eq!(rows[1].paired, "配对时间未知");
        assert_eq!(rows[1].seen, "从未连接");
    }

    #[test]
    fn home_device_rows_track_connection_and_online() {
        let now = 10 * 86_400_000;
        let state = UiState {
            trusted: vec![trusted(0xab, "laptop"), trusted(0x01, "phone")],
            peers: vec![displayed_peer(0x01, "phone", "192.168.1.21:47001")],
            mappings: vec![
                mapping(0x02, 0xab, false, false, false, SyncMode::Loose),
                mapping(0x03, 0xab, false, true, false, SyncMode::Loose),
            ],
            connected_peer: Some(DeviceId::from_bytes([0xab; 32])),
            connected_name: Some("laptop".to_owned()),
            connected_addr: Some("192.168.1.20:47001".to_owned()),
            outbound: true,
            ..UiState::default()
        };

        let rows = trusted_rows(&state, now);
        // 已连接设备排第一；另一台设备即使没连接，只要被发现就显示在线。
        assert_eq!(rows[0].title, "laptop");
        assert!(rows[0].online);
        assert!(rows[0].connected);
        assert_eq!(rows[0].state, "已连接");
        assert_eq!(rows[0].summary, "2 个共享目录");
        assert_eq!(rows[1].title, "phone");
        assert!(rows[1].online);
        assert!(!rows[1].connected);
        assert_eq!(rows[1].state, "在线");
    }

    #[test]
    fn pair_code_is_grouped_for_reading() {
        assert_eq!(format_code("042817"), "042 817");
        assert_eq!(format_code("12345"), "12345");
        assert_eq!(format_code(""), "");
    }

    #[test]
    fn relative_time_covers_boundaries() {
        let now = 1_000_000_000_000;
        assert_eq!(relative_time(now, now + 5), "刚刚");
        assert_eq!(relative_time(now, now - 59_999), "刚刚");
        assert_eq!(relative_time(now, now - 60_000), "1 分钟前");
        assert_eq!(relative_time(now, now - 3_600_000), "1 小时前");
        assert_eq!(relative_time(now, now - 86_400_000), "1 天前");
    }

    #[test]
    fn peer_display_name_falls_back_to_raw_instance() {
        assert_eq!(peer_display_name("plain-instance"), "plain-instance");
        assert_eq!(peer_display_name("device._localsync._udp.local"), "device");
    }

    #[test]
    fn short_hex_keeps_ascii_prefix() {
        assert_eq!(short_hex("00112233"), "00112233");
        assert_eq!(short_hex("00112233445566778899"), "0011223344556677…");
    }

    #[test]
    fn logs_exported_event_reports_path_in_status() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(HostEvent::LogsExported {
            path: PathBuf::from("/tmp/localsync-logs-1.txt"),
        });
        assert_eq!(
            harness.window.get_status(),
            "会话日志已导出：/tmp/localsync-logs-1.txt"
        );
        assert!(!harness.window.get_status_error());
    }

    #[test]
    fn labels_cover_every_variant() {
        assert_eq!(protection_label(KeyProtectionView::Dpapi), "DPAPI");
        assert_eq!(
            protection_label(KeyProtectionView::SecretService),
            "Secret Service"
        );
        assert_eq!(
            protection_label(KeyProtectionView::Keystore),
            "Android Keystore"
        );
        assert_eq!(
            protection_label(KeyProtectionView::FilePermissions),
            "文件权限（0600）"
        );
        assert_eq!(terminal_label(SyncTerminalView::Consistent), "一致");
        assert_eq!(terminal_label(SyncTerminalView::Pending), "有未决项");
        assert_eq!(terminal_label(SyncTerminalView::Inconsistent), "校验未通过");
        assert_eq!(terminal_label(SyncTerminalView::Cancelled), "已停止");
        assert_eq!(mode_label(SyncMode::Loose), "合并");
        assert_eq!(mode_label(SyncMode::Strict), "镜像");
        assert_eq!(mode_index(SyncMode::Loose), 0);
        assert_eq!(mode_index(SyncMode::Strict), 1);
        assert_eq!(mode_from_index(0), SyncMode::Loose);
        assert_eq!(mode_from_index(1), SyncMode::Strict);
        assert_eq!(class_label(PreviewClass::Same), "一致");
        assert_eq!(class_label(PreviewClass::RemoteOnly), "对方新增");
        assert_eq!(class_label(PreviewClass::LocalOnly), "本机独有");
        assert_eq!(class_label(PreviewClass::PathCollision), "同名冲突");
        assert_eq!(class_label(PreviewClass::DifferentBoth), "双方都有修改");
        assert_eq!(class_label(PreviewClass::LocalChanged), "本机已修改");
        assert_eq!(class_label(PreviewClass::RemoteChanged), "对方已更新");
        assert_eq!(action_label(PreviewAction::Skip), "跳过");
        assert_eq!(action_label(PreviewAction::Pull), "下载到本机");
        assert_eq!(action_label(PreviewAction::Trash), "移入回收站");
        assert_eq!(action_label(PreviewAction::KeepLocal), "保留本机");
        assert_eq!(action_label(PreviewAction::PullOverwrite), "用对方版本替换");
        assert_eq!(
            action_label(PreviewAction::ArchiveAndPull),
            "归档旧版本后下载"
        );
        assert_eq!(action_label(PreviewAction::Conflict), "需要你选择");
        assert_eq!(action_label(PreviewAction::MarkPending), "暂不处理");
        assert_eq!(action_label(PreviewAction::SkipCollision), "跳过同名冲突");
        assert_eq!(kind_label(Some(EntryKind::File)).as_deref(), Some("文件"));
        assert_eq!(kind_label(Some(EntryKind::Dir)).as_deref(), Some("目录"));
        assert_eq!(kind_label(None), None);
    }

    #[test]
    fn default_peer_name_is_non_empty_and_within_limit() {
        let name = default_peer_name();
        assert!(!name.trim().is_empty());
        assert!(name.len() <= 64);
    }

    #[test]
    fn ready_carries_the_local_device_name() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        assert_eq!(h.window.get_device_name(), "laptop");
    }

    #[test]
    fn edit_device_name_opens_the_dialog_with_the_current_name() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_dialog_error("旧的错误".into());
        open_device_name_dialog(&h.window);
        assert_eq!(h.window.get_dialog(), "rename-device");
        assert_eq!(h.window.get_device_name_input(), "laptop");
        assert_eq!(h.window.get_dialog_error(), "");
        assert!(!h.window.get_dialog_busy());
    }

    #[test]
    fn device_name_dialog_trims_and_rejects_invalid_input() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.window.set_dialog("rename-device".into());

        h.window.set_device_name_input("   ".into());
        assert_eq!(
            dialog_command(&h.window, &h.state).unwrap_err(),
            "请输入设备名"
        );

        // 协议上限是 64 字节：32 个汉字已超限。
        h.window.set_device_name_input("名字".repeat(16).into());
        assert_eq!(
            dialog_command(&h.window, &h.state).unwrap_err(),
            "设备名最多 64 字节，且不能包含控制字符"
        );

        h.window.set_device_name_input("客厅主机".into());
        match dialog_command(&h.window, &h.state).unwrap() {
            HostCommand::SetDeviceName { name } => assert_eq!(name.as_str(), "客厅主机"),
            other => panic!("期望 SetDeviceName，实际 {other:?}"),
        }
    }

    #[test]
    fn device_name_event_updates_the_row_and_closes_the_dialog() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.state.dialog_pending = true;
        h.window.set_dialog("rename-device".into());
        h.window.set_device_name_input("旧名字".into());

        h.apply(HostEvent::DeviceName(PeerName::new("新名字").unwrap()));

        assert_eq!(h.window.get_device_name(), "新名字");
        assert_eq!(h.window.get_dialog(), "");
        assert!(!h.state.dialog_pending);
        assert_eq!(h.window.get_toast(), "设备名已保存");
    }
    fn path_key(text: &str) -> PathKey {
        PathBytes::from_utf8(text)
            .unwrap()
            .key(localsync_platform::path_style())
    }

    fn scope_rule(path: &str) -> IgnoredPathView {
        IgnoredPathView {
            path: PathBuf::from(path),
            path_key: path_key(path),
        }
    }

    fn scope_entry(path: &str, kind: EntryKind, size: u64) -> ShareScopeEntryView {
        ShareScopeEntryView {
            path: PathBuf::from(path),
            kind,
            size,
        }
    }

    #[test]
    fn share_scope_editor_reads_rules_filters_and_confirms_published_changes() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        let mut directory = share(7, "docs", "D:/sync/docs", false, 1, 1);
        directory.excluded_count = 2;
        h.apply(HostEvent::Directories(vec![directory.clone()]));
        assert!(
            h.models.directories.row_data(0).unwrap().scope_label == "共享范围 · 不共享 2 项",
            "目录卡片必须显示共享范围计数"
        );

        h.state.rule_editor = Some(RuleEditor {
            mode: RuleEditorMode::ShareScope,
            directory_id: Some(7),
            mapping_id: None,
            directory_name: "docs".to_owned(),
            directory_root: "D:/sync/docs".to_owned(),
            directory_published: true,
            mapping_subtitle: String::new(),
            entries: Vec::new(),
            rules: Vec::new(),
            expanded: HashSet::new(),
            selection: HashSet::new(),
            filter: RemoteFilter::All,
            loading: true,
            error: None,
        });
        refresh_rule_editor_view(&h.window, &h.state, &h.models);
        assert!(h.window.get_rule_editor_open());
        assert_eq!(h.window.get_rule_editor_title(), "不共享的内容");
        assert!(h.window.get_rule_editor_loading());

        h.apply(HostEvent::ShareScope(ShareScopeView {
            directory_id: 7,
            entries: vec![
                scope_entry("cache", EntryKind::Dir, 0),
                scope_entry("cache/secret.bin", EntryKind::File, 6),
                scope_entry("keep.txt", EntryKind::File, 4),
            ],
            rules: vec![scope_rule("cache")],
            error: None,
        }));
        assert!(!h.window.get_rule_editor_loading());
        assert_eq!(h.window.get_rule_editor_rules_count(), 1);
        assert!(h.window.get_rule_editor_has_entries());
        assert_eq!(
            h.models.rule_editor_rows.row_data(0).unwrap().name.as_str(),
            "keep.txt",
            "全部视图隐藏已不共享的子树"
        );

        set_rule_editor_filter(&h.window, &mut h.state, &h.models, RemoteFilter::Ignored);
        assert_eq!(h.window.get_rule_editor_filter(), 1);
        assert_eq!(h.window.get_rule_editor_action_text(), "恢复共享");
        let cache_row = h.models.rule_editor_rows.row_data(0).unwrap();
        assert_eq!(cache_row.name, "cache");
        assert!(cache_row.selectable, "规则正好落在目录行，可恢复");
        let cache_id = cache_row.id;
        rule_editor_toggle_selection(&h.window, &mut h.state, &h.models, cache_id);
        assert_eq!(h.window.get_rule_editor_selected_count(), 1);
        assert!(h.window.get_rule_editor_subtitle().contains("已选 1 项"));
        let restore = stage_rule_editor_apply(&h.window, &mut h.state, false);
        assert!(matches!(
            restore,
            Some(RuleEditRequest::Share { directory_id: 7, ref paths, excluded: false })
                if paths == &vec![PathBuf::from("cache")]
        ));

        // 已发布目录新增排除：先弹确认框，不立刻下发；取消后保持规则不变。
        set_rule_editor_filter(&h.window, &mut h.state, &h.models, RemoteFilter::All);
        let keep_id = h
            .models
            .rule_editor_rows
            .row_data(0)
            .expect("全部视图保留 keep.txt")
            .id;
        rule_editor_toggle_selection(&h.window, &mut h.state, &h.models, keep_id);
        assert!(
            stage_rule_editor_apply(&h.window, &mut h.state, true).is_none(),
            "已发布目录新增排除必须先确认"
        );
        assert!(h.window.get_share_scope_confirm_open());
        assert_eq!(h.window.get_share_scope_confirm_count(), 1);
        assert_eq!(h.window.get_share_scope_confirm_name(), "docs");
        cancel_share_scope_pending(&h.window, &mut h.state, &h.models);
        assert!(!h.window.get_share_scope_confirm_open());
        assert!(h.state.pending_share_scope.is_none());

        // 未发布目录新增排除不需要确认，直接形成命令意图。
        if let Some(editor) = h.state.rule_editor.as_mut() {
            editor.directory_published = false;
        }
        let request = stage_rule_editor_apply(&h.window, &mut h.state, true);
        assert!(matches!(
            request,
            Some(RuleEditRequest::Share { directory_id: 7, ref paths, excluded: true })
                if paths == &vec![PathBuf::from("keep.txt")]
        ));
        assert!(!h.window.get_share_scope_confirm_open());

        // 目录事件刷新共享范围计数与状态。
        directory.excluded_count = 1;
        h.state.pending_status = Some(PendingStatus::UpdateShareScope);
        h.window.set_status("正在更新共享范围……".into());
        h.apply(HostEvent::Directories(vec![directory]));
        assert_eq!(
            h.window.get_status(),
            "共享范围已更新；对端下次检查变化时生效"
        );
        assert_eq!(
            h.models.directories.row_data(0).unwrap().scope_label,
            "共享范围 · 不共享 1 项"
        );
    }

    #[test]
    fn rule_editor_filter_switch_keeps_toolbar_and_tree_area_height_stable() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.state.rule_editor = Some(RuleEditor {
            mode: RuleEditorMode::ShareScope,
            directory_id: Some(7),
            mapping_id: None,
            directory_name: "docs".to_owned(),
            directory_root: "D:/sync/docs".to_owned(),
            directory_published: false,
            mapping_subtitle: String::new(),
            entries: vec![RuleEntry {
                path: PathBuf::from("keep.txt"),
                kind: EntryKind::File,
                size: 4,
                rule_only: false,
            }],
            rules: Vec::new(),
            expanded: HashSet::new(),
            selection: HashSet::new(),
            filter: RemoteFilter::All,
            loading: false,
            error: None,
        });
        refresh_rule_editor_view(&h.window, &h.state, &h.models);
        show_sized(&h.window, 900.0, 600.0);
        let _ = h.window.window().take_snapshot();
        let all_list = h.window.get_rule_editor_list_height();
        let all_toolbar = h.window.get_rule_editor_toolbar_height();
        assert!(all_list > 0.0, "全部视图树区域应有可见高度");
        assert!(all_toolbar > 0.0, "工具栏应有自然高度");

        // 切到空的“不共享”视图：树容器必须仍占据同一区域，不能把剩余高度
        // 均摊给标题 / 工具栏造成整块面板重排。
        set_rule_editor_filter(&h.window, &mut h.state, &h.models, RemoteFilter::Ignored);
        show_sized(&h.window, 900.0, 600.0);
        let _ = h.window.window().take_snapshot();
        assert_eq!(h.models.rule_editor_rows.row_count(), 0);
        assert_eq!(h.window.get_rule_editor_empty_text(), "没有已不共享的条目");
        assert!(
            (h.window.get_rule_editor_toolbar_height() - all_toolbar).abs() < 0.5,
            "切换空视图不应拉伸工具栏：before={all_toolbar} after={}",
            h.window.get_rule_editor_toolbar_height()
        );
        assert!(
            (h.window.get_rule_editor_list_height() - all_list).abs() < 0.5,
            "切换空视图不应改变树区域高度：before={all_list} after={}",
            h.window.get_rule_editor_list_height()
        );

        set_rule_editor_filter(&h.window, &mut h.state, &h.models, RemoteFilter::All);
        show_sized(&h.window, 900.0, 600.0);
        let _ = h.window.window().take_snapshot();
        assert_eq!(h.models.rule_editor_rows.row_count(), 1);
        assert!(
            (h.window.get_rule_editor_toolbar_height() - all_toolbar).abs() < 0.5,
            "切回全部视图工具栏高度保持稳定"
        );
        assert!(
            (h.window.get_rule_editor_list_height() - all_list).abs() < 0.5,
            "切回全部视图树区域高度保持稳定"
        );
    }

    #[test]
    fn mapping_rule_editor_shows_saved_rules_offline_and_name_filter_hits_readonly() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let mut mapping = mapping(0x02, 0xab, false, true, false, SyncMode::Loose);
        mapping.ignored_paths = vec![scope_rule("docs/old/cache.bin")];
        let mapping_id = mapping.mapping_id;
        h.apply(HostEvent::Mappings(vec![mapping]));
        h.state.selected = Some(mapping_id);
        h.state.connected_peer = Some(DeviceId::from_bytes([0xab; 32]));
        h.state.remote = Some(RemoteBrowse {
            mapping_id: Some(mapping_id),
            error: Some("设备未连接；连接后可查看对方文件结构。".to_owned()),
            ..RemoteBrowse::default()
        });

        open_mapping_rule_editor(&h.window, &mut h.state, &h.models);
        assert!(h.window.get_rule_editor_open());
        assert_eq!(h.window.get_rule_editor_mode(), 1);
        assert_eq!(h.window.get_rule_editor_title(), "不同步的内容");
        assert!(
            h.window.get_rule_editor_error() != "",
            "离线时仍显示原因，但已保存规则必须可管理"
        );
        assert_eq!(h.window.get_rule_editor_filter(), 1);
        let row = h.models.rule_editor_rows.row_data(0).unwrap();
        assert_eq!(row.name, "docs/old/cache.bin");
        assert!(row.rule_only);
        assert_eq!(row.detail, "对方目录中未找到");
        assert!(row.selectable);
        let row_id = row.id;
        rule_editor_toggle_selection(&h.window, &mut h.state, &h.models, row_id);
        assert_eq!(h.window.get_rule_editor_selected_count(), 1);
        let request = stage_rule_editor_apply(&h.window, &mut h.state, false);
        assert!(matches!(
            request,
            Some(RuleEditRequest::Mapping { mapping_id: id, ref paths, excluded: false })
                if id == mapping_id && paths == &vec![PathBuf::from("docs/old/cache.bin")]
        ));

        // 重新连接后收到清单：实际条目替换失效规则；全局名称过滤命中只读。
        h.state.name_filters = vec!["Thumbs.db".to_owned()];
        h.apply(HostEvent::RemoteFiles(RemoteFilesView {
            mapping_id,
            entries: vec![
                RemoteFileView {
                    path: PathBuf::from("docs"),
                    kind: EntryKind::Dir,
                    size: 0,
                },
                RemoteFileView {
                    path: PathBuf::from("docs/old"),
                    kind: EntryKind::Dir,
                    size: 0,
                },
                RemoteFileView {
                    path: PathBuf::from("docs/old/cache.bin"),
                    kind: EntryKind::File,
                    size: 5,
                },
                RemoteFileView {
                    path: PathBuf::from("nested"),
                    kind: EntryKind::Dir,
                    size: 0,
                },
                RemoteFileView {
                    path: PathBuf::from("nested/Thumbs.db"),
                    kind: EntryKind::File,
                    size: 3,
                },
            ],
            error: None,
        }));
        assert_eq!(h.window.get_rule_editor_error(), "");
        assert_eq!(h.window.get_rule_editor_subtitle(), "docs · laptop");
        let row_names: Vec<String> = (0..h.models.rule_editor_rows.row_count())
            .filter_map(|index| h.models.rule_editor_rows.row_data(index))
            .map(|row| row.name.to_string())
            .collect();
        assert!(
            !row_names.iter().any(|name| name == "docs/old/cache.bin"),
            "规则路径在对方目录中存在时不再合成失效行：{row_names:?}"
        );
        assert!(
            row_names.iter().any(|name| name == "nested"),
            "全局名称过滤命中的祖先应出现在已不同步视图：{row_names:?}"
        );
        // 展开 docs → old 后规则行仍可恢复；展开 nested 后 Thumbs.db 只读。
        let docs = (0..h.models.rule_editor_rows.row_count())
            .filter_map(|index| h.models.rule_editor_rows.row_data(index))
            .find(|row| row.name == "docs")
            .expect("应显示通向规则条目的祖先目录");
        assert!(!docs.selectable);
        rule_editor_toggle_row(&h.window, &mut h.state, &h.models, docs.id);
        let old = (0..h.models.rule_editor_rows.row_count())
            .filter_map(|index| h.models.rule_editor_rows.row_data(index))
            .find(|row| row.name == "old")
            .expect("展开 docs 后应出现 old");
        rule_editor_toggle_row(&h.window, &mut h.state, &h.models, old.id);
        let cache = (0..h.models.rule_editor_rows.row_count())
            .filter_map(|index| h.models.rule_editor_rows.row_data(index))
            .find(|row| row.name == "cache.bin")
            .expect("展开 old 后应出现规则行");
        assert!(cache.selectable, "实际存在的规则行可恢复");
        let nested = (0..h.models.rule_editor_rows.row_count())
            .filter_map(|index| h.models.rule_editor_rows.row_data(index))
            .find(|row| row.name == "nested")
            .expect("应显示通向名称过滤条目的祖先目录");
        rule_editor_toggle_row(&h.window, &mut h.state, &h.models, nested.id);
        let thumbs = (0..h.models.rule_editor_rows.row_count())
            .filter_map(|index| h.models.rule_editor_rows.row_data(index))
            .find(|row| row.name == "Thumbs.db")
            .expect("展开后应出现名称过滤命中行");
        assert!(thumbs.ignored);
        assert!(!thumbs.selectable, "全局名称过滤命中不能在本面板恢复");
        let before = h.window.get_rule_editor_selected_count();
        rule_editor_toggle_selection(&h.window, &mut h.state, &h.models, thumbs.id);
        assert_eq!(h.window.get_rule_editor_selected_count(), before);

        show_sized(&h.window, 360.0, 720.0);
        let _ = h.window.window().take_snapshot();
        assert!(h.window.get_rule_editor_open());
        assert!(
            h.window.get_rule_editor_list_height() > 0.0,
            "规则编辑面的树列表必须获得可见高度：{}",
            h.window.get_rule_editor_list_height()
        );
    }

    #[test]
    fn language_switch_relocalizes_static_and_dynamic_text() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Directories(vec![share(
            7,
            "docs",
            "D:/sync/docs",
            false,
            1,
            1,
        )]));
        assert_eq!(h.window.get_status(), "正在搜索同一网络下的设备…");
        assert_eq!(
            h.models.directories.row_data(0).unwrap().scope_label,
            "共享范围 · 全部共享"
        );
        assert_eq!(h.window.get_picker_title(), "选择目录");

        apply_ui_locale(&h.window, &mut h.state, &h.models, LocalePreference::En);
        assert_eq!(i18n::current_locale(), i18n::Locale::En);
        assert_eq!(h.window.get_language_index(), 2);
        assert_eq!(
            h.window.get_status(),
            "Searching for devices on the same network…"
        );
        assert_eq!(
            h.models.directories.row_data(0).unwrap().scope_label,
            "Share scope · All shared"
        );
        assert_eq!(h.window.get_picker_title(), "Choose folder");

        // 宿主回发相同语言设置时不再重建界面，避免选择后二次刷新造成抖动。
        h.window.set_status("keep".into());
        h.apply(HostEvent::UiLocale {
            locale: Some("en".to_owned()),
        });
        assert_eq!(h.window.get_status(), "keep");

        apply_ui_locale(&h.window, &mut h.state, &h.models, LocalePreference::ZhCn);
        assert_eq!(i18n::current_locale(), i18n::Locale::ZhCn);
        assert_eq!(h.window.get_language_index(), 1);
        assert_eq!(h.window.get_status(), "正在搜索同一网络下的设备…");
        assert_eq!(
            h.models.directories.row_data(0).unwrap().scope_label,
            "共享范围 · 全部共享"
        );
        assert_eq!(h.window.get_picker_title(), "选择目录");
    }

    #[test]
    fn english_ui_renders_at_mobile_width() {
        init_headless_backend();
        let mut h = Harness::new();
        h.apply(ready_event());
        h.apply(HostEvent::Directories(vec![share(
            7,
            "docs",
            "D:/sync/docs",
            false,
            1,
            1,
        )]));
        apply_ui_locale(&h.window, &mut h.state, &h.models, LocalePreference::En);
        h.window.set_tab(1);
        show_sized(&h.window, 360.0, 720.0);
        let snapshot = h.window.window().take_snapshot().unwrap();
        assert!(snapshot.width() > 0 && snapshot.height() > 0);
        assert_eq!(h.window.get_language_index(), 2);
        assert_eq!(
            h.window.get_status(),
            "Searching for devices on the same network…"
        );
        assert_eq!(
            h.models.directories.row_data(0).unwrap().scope_label,
            "Share scope · All shared"
        );
        assert_eq!(h.window.get_picker_title(), "Choose folder");
        show_sized(&h.window, 960.0, 640.0);
        let snapshot = h.window.window().take_snapshot().unwrap();
        assert!(snapshot.width() > 0 && snapshot.height() > 0);
    }
    #[test]
    fn download_dir_setting_updates_local_page_state() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        assert_eq!(harness.window.get_download_dir(), "");
        harness.apply(HostEvent::DownloadDir {
            path: Some(PathBuf::from("D:/Downloads/LocalSync")),
        });
        assert_eq!(harness.window.get_download_dir(), "D:/Downloads/LocalSync");
        assert_eq!(
            harness.state.download_dir,
            Some(PathBuf::from("D:/Downloads/LocalSync"))
        );
        harness.apply(HostEvent::DownloadDir { path: None });
        assert_eq!(harness.window.get_download_dir(), "");
        assert!(harness.state.download_dir.is_none());
    }

    #[test]
    fn incoming_transfer_offer_opens_dialog_and_progress_closes_it() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        let transfer_id = localsync_proto::TransferId::from_bytes([0x44; 16]);
        harness.apply(HostEvent::TransferOffered {
            transfer_id,
            files: vec![TransferFileView {
                name: "report.txt".to_owned(),
                size: 5,
            }],
            default_dir: Some(PathBuf::from("D:/Downloads")),
            default_error: None,
        });
        assert_eq!(harness.window.get_dialog(), "accept-transfer");
        assert_eq!(harness.window.get_transfer_dir(), "D:/Downloads");
        assert!(
            harness
                .window
                .get_transfer_offer_files()
                .contains("report.txt")
        );

        harness.apply(HostEvent::TransferProgress {
            transfer_id,
            outgoing: false,
            name: "report.txt".to_owned(),
            file_index: 0,
            files_total: 1,
            received: 5,
            file_total: 5,
            bytes_done: 2,
            bytes_total: 5,
        });
        assert_eq!(harness.window.get_dialog(), "");
        assert!(harness.window.get_transfer_active());
        assert_eq!(harness.window.get_transfer_title(), "正在接收文件");
        assert!((harness.window.get_transfer_progress() - 0.4).abs() < 0.001);

        harness.apply(HostEvent::TransferFinished {
            transfer_id,
            outgoing: false,
            cancelled: false,
            directory: Some(PathBuf::from("D:/Downloads")),
            files: 1,
            bytes: 5,
            detail: None,
        });
        assert!(!harness.window.get_transfer_active());
        assert!(harness.window.get_status().contains("已保存 1 个文件"));
    }

    #[test]
    fn accept_dialog_keeps_input_on_host_error() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::TransferOffered {
            transfer_id: localsync_proto::TransferId::from_bytes([0x45; 16]),
            files: vec![TransferFileView {
                name: "a.txt".to_owned(),
                size: 1,
            }],
            default_dir: None,
            default_error: None,
        });
        harness.window.set_transfer_dir("bad/path".into());
        harness.window.set_dialog_busy(true);
        harness.apply(HostEvent::Error {
            detail: "无法创建保存目录".to_owned(),
        });
        assert_eq!(harness.window.get_dialog(), "accept-transfer");
        assert_eq!(harness.window.get_transfer_dir(), "bad/path");
        assert!(!harness.window.get_dialog_busy());
        assert_eq!(harness.window.get_dialog_error(), "无法创建保存目录");
    }

    #[test]
    fn file_picker_multi_select_returns_selected_paths() {
        init_headless_backend();
        let dir = std::env::temp_dir().join(format!(
            "localsync-ui-files-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("one.txt");
        let second = dir.join("two.txt");
        std::fs::write(&first, b"1").unwrap();
        std::fs::write(&second, b"2").unwrap();

        let mut harness = Harness::new();
        harness.window.set_picker_mode(1);
        harness.state.picker_target = PickerTarget::MappingRoot;
        load_picker_directory(&harness.window, &mut harness.state, &harness.models, &dir);
        let rows: Vec<DirRow> = (0..harness.models.picker_entries.row_count())
            .filter_map(|index| harness.models.picker_entries.row_data(index))
            .collect();
        assert!(
            rows.iter()
                .any(|row| row.path.ends_with("one.txt") && row.is_file)
        );

        harness.state.picker_files.insert(first.clone());
        harness.state.picker_files.insert(second.clone());
        let command =
            select_picker_command(&harness.window, &mut harness.state, &harness.models).unwrap();
        let HostCommand::SendFiles { paths } = command else {
            panic!("应返回 SendFiles");
        };
        let mut expected = vec![first, second];
        expected.sort();
        assert_eq!(paths, expected);
        assert!(!harness.window.get_picker_open());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connected_peer_file_transfer_capability_controls_entry() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.open_device(DeviceId::from_bytes([0xab; 32]));
        assert!(harness.window.get_peer_connected());
        assert!(harness.window.get_peer_file_transfer());

        harness.apply(HostEvent::Disconnected {
            peer: DeviceId::from_bytes([0xab; 32]),
            detail: "本机主动断开".to_owned(),
        });
        assert!(!harness.window.get_peer_file_transfer());
    }
}
