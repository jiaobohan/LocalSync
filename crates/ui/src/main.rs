//! M7d Slint 界面：设备发现与配对（M7c）、映射管理、差异预演与同步进度。
//!
//! 只使用宿主已经提供的命令 / 事件通道；冲突三选项、严格删除确认与回收站
//! 撤销按 M7e 接入。Slint 在主线程，`HostHandle` 自带宿主线程，UI 定时器
//! 非阻塞取事件。

// Slint 生成的代码需要 `#[allow(unsafe_code)]`，因此这里用 deny 而不是 forbid。
#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::{
    cell::RefCell,
    collections::HashSet,
    path::PathBuf,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use localsync_engine::{
    HostCommand, HostConfig, HostEvent, HostHandle, HostTarget, KeyProtectionView, MappingView,
    PeerView, PreviewAction, PreviewClass, PreviewItemView, SyncPreviewView, SyncSummaryView,
    SyncTerminalView, TrustedDeviceView,
};
use localsync_proto::{DeviceId, EntryKind, MappingId, PeerName, SyncMode};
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

use generated::{MainWindow, MappingRow, PeerRow, PreviewRow, TrustedRow};

const LISTEN_ADDR: &str = "0.0.0.0:0";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = HostConfig {
        data_dir: localsync_platform::default_data_dir()?,
        peer_name: PeerName::new(default_peer_name())?,
        listen: LISTEN_ADDR.parse()?,
        discovery: true,
    };
    let host = Rc::new(RefCell::new(HostHandle::spawn(config)?));

    let window = MainWindow::new()?;
    let state = Rc::new(RefCell::new(UiState::default()));
    let models = Models::new();
    window.set_peers(ModelRc::from(Rc::clone(&models.peers)));
    window.set_trusted(ModelRc::from(Rc::clone(&models.trusted)));
    window.set_mappings(ModelRc::from(Rc::clone(&models.mappings)));
    window.set_preview_items(ModelRc::from(Rc::clone(&models.preview)));
    window.set_trusted_names(ModelRc::from(Rc::clone(&models.trusted_names)));
    window.set_status("正在等待宿主就绪……".into());

    wire_callbacks(&window, &host, &state, &models);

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
            let scale = window.window().scale_factor();
            #[allow(clippy::cast_precision_loss)]
            let logical_height = window.window().size().height as f32 / scale;
            window.set_compact(logical_height < 520.0);
            loop {
                let Ok(event) = host.borrow_mut().try_next_event() else {
                    break;
                };
                apply_event(&window, &mut state.borrow_mut(), &models, event);
            }
        });
    }

    let weak = window.as_weak();
    window.on_quit(move || {
        if let Some(window) = weak.upgrade() {
            let _ = window.hide();
        }
        let _ = slint::quit_event_loop();
    });

    window.run()?;

    // 先停事件泵，再显式关闭宿主（停止 mDNS、关闭端点、等待线程收尾）。
    drop(timer);
    if let Ok(host) = Rc::try_unwrap(host) {
        host.into_inner().shutdown();
    }
    Ok(())
}

/// 界面侧缓存的宿主事件数据。
#[derive(Default)]
struct UiState {
    peers: Vec<PeerView>,
    trusted: Vec<TrustedDeviceView>,
    mappings: Vec<MappingView>,
    connected_peer: Option<DeviceId>,
    /// 当前会话是否由本端主动拨号；入站服务期间本地命令不会被处理。
    outbound: bool,
    selected: Option<MappingId>,
    preview: Option<PreviewState>,
    previewing: bool,
    syncing: bool,
    dialog_pending: bool,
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
    trusted: Rc<VecModel<TrustedRow>>,
    mappings: Rc<VecModel<MappingRow>>,
    preview: Rc<VecModel<PreviewRow>>,
    trusted_names: Rc<VecModel<SharedString>>,
}

impl Models {
    fn new() -> Self {
        Self {
            peers: Rc::new(VecModel::default()),
            trusted: Rc::new(VecModel::default()),
            mappings: Rc::new(VecModel::default()),
            preview: Rc::new(VecModel::default()),
            trusted_names: Rc::new(VecModel::default()),
        }
    }
}

fn wire_callbacks(
    window: &MainWindow,
    host: &Rc<RefCell<HostHandle>>,
    state: &Rc<RefCell<UiState>>,
    models: &Models,
) {
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_connect_peer(move |prefix, title| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(target) = HostTarget::parse(prefix.as_str()) else {
            window.set_status("设备地址无效，无法连接".into());
            window.set_status_error(true);
            return;
        };
        if handle.borrow().send(HostCommand::Connect { target }) {
            window.set_connecting(true);
            window.set_status_error(false);
            window.set_status(format!("正在连接：{title}").into());
        } else {
            window.set_status("宿主已停止，无法连接".into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_pair_peer(move |prefix, title| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(target) = HostTarget::parse(prefix.as_str()) else {
            window.set_status("设备地址无效，无法配对".into());
            window.set_status_error(true);
            return;
        };
        if handle.borrow().send(HostCommand::Pair {
            target: Some(target),
        }) {
            window.set_pairing(true);
            window.set_pair_busy(false);
            window.set_pair_wait_mode(false);
            window.set_pair_cancelling(false);
            window.set_pair_code("".into());
            window.set_pair_title(format!("与 {title} 配对").into());
            window.set_pair_hint("已向对端发起配对，等待短码……".into());
            window.set_status_error(false);
            window.set_status(format!("正在与 {title} 配对").into());
        } else {
            window.set_status("宿主已停止，无法配对".into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_wait_pair(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if handle.borrow().send(HostCommand::Pair { target: None }) {
            window.set_pairing(true);
            window.set_pair_busy(false);
            window.set_pair_wait_mode(true);
            window.set_pair_cancelling(false);
            window.set_pair_code("".into());
            window.set_pair_title("等待对端配对".into());
            window.set_pair_hint("让对端选择本机并发起配对；短码出现后双方核对。".into());
            window.set_status_error(false);
            window.set_status("等待对端发起配对".into());
        } else {
            window.set_status("宿主已停止，无法配对".into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_pair_respond(move |accept| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !handle.borrow().send(HostCommand::PairRespond { accept }) {
            window.set_status("宿主已停止，无法回复配对".into());
            window.set_status_error(true);
            return;
        }
        window.set_pair_busy(true);
        window.set_pair_hint(if accept {
            "已确认，等待对端确认……".into()
        } else {
            "正在取消配对……".into()
        });
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_pair_cancel(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let sent = handle.borrow().send(HostCommand::CancelPair);
        // 等待对端模式下宿主只处理 CancelPair；短码确认阶段还需要回绝。
        let responded = handle
            .borrow()
            .send(HostCommand::PairRespond { accept: false });
        if sent || responded {
            window.set_pair_cancelling(true);
            window.set_pair_busy(true);
            window.set_pair_hint("正在取消配对……".into());
        } else {
            window.set_status("宿主已停止，无法取消配对".into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_disconnect(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if handle.borrow().send(HostCommand::Disconnect) {
            window.set_status("正在断开……".into());
        } else {
            window.set_status("宿主已停止".into());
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
        if index != 0 && index != 1 {
            return;
        }
        if shared.borrow().syncing || shared.borrow().previewing {
            return;
        }
        window.set_tab(index);
        if index == 0 {
            let mut st = shared.borrow_mut();
            close_preview(&window, &mut st, &handle, &tab_models);
        }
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
            if st.syncing || st.previewing {
                return;
            }
            if st.preview.is_some() {
                let _ = handle.borrow().send(HostCommand::SyncCancel);
            }
            clear_preview(&window, &mut st, &select_models);
            st.selected = Some(mapping_id);
            if let Some(mapping) = st.mappings.iter().find(|m| m.mapping_id == mapping_id) {
                window.set_sync_mode_index(mode_index(mapping.mode));
            }
            select_models
                .mappings
                .set_vec(mapping_rows(&st.mappings, &st.trusted, st.selected));
            update_selected(&window, &st);
        }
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
            window.set_status("请先连接该映射的对端设备".into());
            window.set_status_error(true);
            return;
        }
        let mode = mode_from_index(window.get_sync_mode_index());
        drop(st);
        if handle
            .borrow()
            .send(HostCommand::SyncPreview { mapping_id, mode })
        {
            let mut st = shared.borrow_mut();
            st.previewing = true;
            create_preview_placeholder(&window, &mut st, &preview_models);
            window.set_status_error(false);
            window.set_status("正在预演……".into());
        } else {
            window.set_status("宿主已停止，无法预演".into());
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
        {
            let st = shared.borrow();
            let Some(preview) = st.preview.as_ref() else {
                return;
            };
            if preview.executed
                || st.syncing
                || preview.view.confirmation.is_some()
                || preview.view.counts.conflicts > 0
            {
                return;
            }
        }
        if handle.borrow().send(HostCommand::SyncExecute {
            choices: Vec::new(),
            default_choice: None,
        }) {
            let mut st = shared.borrow_mut();
            if let Some(preview) = st.preview.as_mut() {
                preview.executed = true;
            }
            st.syncing = true;
            window.set_syncing(true);
            window.set_can_execute(false);
            window.set_summary_open(false);
            window.set_progress(0.0);
            window.set_progress_label("准备传输……".into());
            window.set_status("同步中……".into());
            execute_models
                .mappings
                .set_vec(mapping_rows(&st.mappings, &st.trusted, st.selected));
        } else {
            window.set_status("宿主已停止，无法执行".into());
            window.set_status_error(true);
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
            shared.borrow_mut().dialog_pending = true;
            window.set_dialog_error("".into());
            window.set_dialog_busy(true);
            window.set_status("正在提交映射操作……".into());
        } else {
            window.set_dialog_error("宿主已停止".into());
        }
    });

    let weak = window.as_weak();
    let shared = Rc::clone(state);
    window.on_mapping_dialog_cancel(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if window.get_dialog_busy() {
            return;
        }
        shared.borrow_mut().dialog_pending = false;
        window.set_dialog("".into());
        window.set_dialog_error("".into());
    });
}

fn dialog_command(window: &MainWindow, state: &UiState) -> Result<HostCommand, &'static str> {
    let root_text = window.get_mapping_root().trim().to_owned();
    let selected = state.selected;
    match window.get_dialog().as_str() {
        "create" => {
            let index = usize::try_from(window.get_create_peer_index()).unwrap_or(usize::MAX);
            let device = state
                .trusted
                .get(index)
                .map(|device| device.device_id)
                .ok_or("请选择一个已配对设备")?;
            if root_text.is_empty() {
                return Err("请输入本机目录");
            }
            Ok(HostCommand::CreateMapping {
                peer: device,
                root: PathBuf::from(root_text),
                mode: mode_from_index(window.get_create_mode_index()),
            })
        }
        "accept" => {
            let mapping_id = selected.ok_or("请选择一个待接受的映射")?;
            if root_text.is_empty() {
                return Err("请输入本机目录");
            }
            Ok(HostCommand::AcceptMapping {
                mapping_id,
                root: PathBuf::from(root_text),
            })
        }
        "delete" => Ok(HostCommand::DeleteMapping {
            mapping_id: selected.ok_or("请选择一个映射")?,
        }),
        "revoke" => Ok(HostCommand::RevokeGrant {
            mapping_id: selected.ok_or("请选择一个映射")?,
        }),
        _ => Err("未知操作"),
    }
}

fn apply_event(window: &MainWindow, state: &mut UiState, models: &Models, event: HostEvent) {
    window.set_status_error(matches!(
        &event,
        HostEvent::PairFailed { .. } | HostEvent::Error { .. }
    ));

    match event {
        HostEvent::Ready {
            device_id,
            listen,
            key_protection,
            ..
        } => {
            let full_id = device_id.to_hex();
            window.set_device_id_full(full_id.clone().into());
            window.set_device_id(short_hex(&full_id).into());
            window.set_listen(listen.to_string().into());
            window.set_protection(protection_label(key_protection).into());
            window.set_connected(false);
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_pair_wait_mode(false);
            window.set_pair_cancelling(false);
            window.set_tab(0);
            window.set_outbound(false);
            state.connected_peer = None;
            state.outbound = false;
            state.selected = None;
            state.mappings.clear();
            state.previewing = false;
            state.syncing = false;
            state.dialog_pending = false;
            clear_preview(window, state, models);
            clear_selected(window);
            models.mappings.set_vec(Vec::new());
            window.set_mapping_count(0);
            window.set_syncing(false);
            window.set_previewing(false);
            window.set_dialog("".into());
            window.set_dialog_busy(false);
            window.set_dialog_error("".into());
            window.set_status("发现已启动，等待对端上线".into());
        }
        HostEvent::Peers(list) => {
            state.peers = list;
            models
                .peers
                .set_vec(peer_rows(&state.peers, &state.trusted));
            if !window.get_pairing() && !window.get_connected() && !window.get_connecting() {
                window.set_status(format!("已发现 {} 台设备", state.peers.len()).into());
            }
        }
        HostEvent::Trusted(list) => {
            state.trusted = list;
            models
                .trusted
                .set_vec(trusted_rows(&state.trusted, now_ms()));
            models.trusted_names.set_vec(
                state
                    .trusted
                    .iter()
                    .map(|device| SharedString::from(device.name.clone()))
                    .collect::<Vec<_>>(),
            );
            models
                .peers
                .set_vec(peer_rows(&state.peers, &state.trusted));
            models.mappings.set_vec(mapping_rows(
                &state.mappings,
                &state.trusted,
                state.selected,
            ));
            if usize::try_from(window.get_create_peer_index()).unwrap_or(0) >= state.trusted.len() {
                window.set_create_peer_index(0);
            }
            update_selected(window, state);
            refresh_can_execute(window, state);
        }
        HostEvent::Connected(connection) => {
            state.connected_peer = Some(connection.peer);
            state.outbound = connection.outbound;
            window.set_outbound(connection.outbound);
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_connected(true);
            window.set_connected_name(connection.name.clone().into());
            let status = if connection.outbound {
                format!("已连接：{}（{}）", connection.name, connection.address)
            } else {
                format!("对端已连接：{}（{}）", connection.name, connection.address)
            };
            window.set_status(status.into());
            update_selected(window, state);
            refresh_can_execute(window, state);
        }
        HostEvent::Disconnected { detail, .. } => {
            state.connected_peer = None;
            state.outbound = false;
            state.previewing = false;
            state.syncing = false;
            window.set_outbound(false);
            window.set_connected(false);
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_syncing(false);
            window.set_previewing(false);
            clear_preview(window, state, models);
            update_selected(window, state);
            refresh_can_execute(window, state);
            window.set_status(format!("已断开：{detail}").into());
        }
        HostEvent::PairCode { name, code, .. } => {
            let code = format_code(&code);
            window.set_pairing(true);
            window.set_pair_busy(false);
            window.set_pair_title(format!("与 {name} 配对").into());
            window.set_pair_code(code.clone().into());
            window.set_pair_hint("两端显示一致后，各自点击「短码一致，确认」。".into());
            window.set_status(format!("配对短码：{code}").into());
        }
        HostEvent::Paired { name, .. } => {
            window.set_pairing(false);
            window.set_pair_busy(false);
            window.set_pair_wait_mode(false);
            window.set_pair_cancelling(false);
            window.set_connecting(false);
            window.set_status(format!("已配对：{name}").into());
        }
        HostEvent::PairFailed { detail } => {
            window.set_connecting(false);
            window.set_pair_busy(false);
            if window.get_pair_wait_mode() && !window.get_pair_cancelling() {
                // 等待模式沿用 CLI 语义：一次失败后宿主继续等待，浮层保留。
                window.set_pair_code("".into());
                window.set_pair_hint(format!("配对失败：{detail}；继续等待对端……").into());
            } else {
                window.set_pairing(false);
                window.set_pair_wait_mode(false);
                window.set_pair_cancelling(false);
            }
            window.set_status(format!("配对失败：{detail}").into());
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
                clear_selected(window);
                clear_preview(window, state, models);
            }
            models.mappings.set_vec(mapping_rows(
                &state.mappings,
                &state.trusted,
                state.selected,
            ));
            window.set_mapping_count(i32::try_from(state.mappings.len()).unwrap_or(i32::MAX));
            update_selected(window, state);
            refresh_can_execute(window, state);
            if state.dialog_pending {
                state.dialog_pending = false;
                window.set_dialog("".into());
                window.set_dialog_busy(false);
                window.set_dialog_error("".into());
            }
        }
        HostEvent::Preview(preview) => {
            state.previewing = false;
            window.set_previewing(false);
            let (line1, line2, warning, note) = preview_texts(&preview);
            let title = preview_title(&preview, &state.mappings, &state.trusted);
            models.preview.set_vec(preview_rows(&preview.items));
            window.set_preview_title(title.into());
            window.set_preview_mode(mode_label(preview.mode).into());
            window.set_preview_counts_line1(line1.into());
            window.set_preview_counts_line2(line2.into());
            window.set_preview_counts_compact(
                format!(
                    "共 {} 项 · 拉取 {} · 覆盖 {} · 删除 {} · 冲突 {} · 待定 {}",
                    preview.counts.total,
                    preview.counts.pulls,
                    preview.counts.overwrites,
                    preview.counts.trashes,
                    preview.counts.conflicts,
                    preview.counts.pending
                )
                .into(),
            );
            window.set_preview_warning(warning.into());
            window.set_preview_note(note.into());
            window.set_preview_open(true);
            window.set_summary_open(false);
            window.set_summary_text("".into());
            window.set_progress(0.0);
            window.set_progress_label("".into());
            window.set_status_error(false);
            window.set_status(format!("预演完成：{} 项待拉取", preview.counts.pulls).into());
            state.preview = Some(PreviewState {
                view: preview,
                executed: false,
            });
            refresh_can_execute(window, state);
        }
        HostEvent::Progress(progress) => {
            state.syncing = true;
            window.set_syncing(true);
            let ratio = if progress.total == 0 {
                0.0
            } else {
                (progress.received as f64 / progress.total as f64).clamp(0.0, 1.0)
            };
            #[allow(clippy::cast_possible_truncation)]
            window.set_progress(ratio as f32);
            let resumed = if progress.resumed_from > 0 {
                format!(" · 续传自 {}", format_bytes(progress.resumed_from))
            } else {
                String::new()
            };
            window.set_progress_label(
                format!(
                    "{} · {} / {}{resumed}",
                    progress.path.display(),
                    format_bytes(progress.received),
                    format_bytes(progress.total)
                )
                .into(),
            );
            window.set_status(format!("同步中：{}", progress.path.display()).into());
        }
        HostEvent::Finished(summary) => {
            state.syncing = false;
            window.set_syncing(false);
            if let Some(preview) = state.preview.as_mut() {
                preview.executed = true;
            }
            window.set_summary_open(true);
            window.set_summary_text(summary_text(&summary).into());
            window.set_progress(1.0);
            window.set_progress_label("".into());
            window.set_can_execute(false);
            window.set_status(format!("同步结束：{}", terminal_label(summary.terminal)).into());
            models.mappings.set_vec(mapping_rows(
                &state.mappings,
                &state.trusted,
                state.selected,
            ));
        }
        HostEvent::Trash { entries, .. } => {
            window.set_status(format!("回收站 {} 条", entries.len()).into());
        }
        HostEvent::Error { detail } => {
            window.set_connecting(false);
            window.set_previewing(false);
            window.set_syncing(false);
            state.previewing = false;
            state.syncing = false;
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
                window.set_summary_text(format!("同步失败：{detail}").into());
                window.set_can_execute(false);
            }
            window.set_status(format!("错误：{detail}").into());
            update_selected(window, state);
            refresh_can_execute(window, state);
        }
        HostEvent::Shutdown => {
            state.connected_peer = None;
            state.outbound = false;
            state.selected = None;
            state.previewing = false;
            state.syncing = false;
            state.dialog_pending = false;
            window.set_connected(false);
            window.set_connecting(false);
            window.set_outbound(false);
            window.set_pairing(false);
            window.set_pair_wait_mode(false);
            window.set_pair_cancelling(false);
            window.set_syncing(false);
            window.set_previewing(false);
            clear_preview(window, state, models);
            clear_selected(window);
            window.set_dialog("".into());
            window.set_dialog_busy(false);
            window.set_dialog_error("".into());
            window.set_status("宿主已停止".into());
        }
    }
}

/// 清空预演视图但不向宿主发取消命令（宿主已结束会话 / 映射已删除）。
fn clear_preview(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.preview = None;
    state.previewing = false;
    models.preview.set_vec(Vec::new());
    window.set_preview_open(false);
    window.set_previewing(false);
    window.set_can_execute(false);
    window.set_summary_open(false);
    window.set_progress(0.0);
    window.set_progress_label("".into());
}

/// 用户主动离开预演：释放严格方向租约并清空视图。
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

/// 预演请求已发出、结果尚未到达：清空旧结果，避免误执行上一轮。
fn create_preview_placeholder(window: &MainWindow, state: &mut UiState, models: &Models) {
    state.preview = None;
    models.preview.set_vec(Vec::new());
    window.set_preview_open(false);
    window.set_can_execute(false);
    window.set_summary_open(false);
    window.set_progress(0.0);
    window.set_progress_label("".into());
    window.set_previewing(true);
}

fn clear_selected(window: &MainWindow) {
    window.set_selected_mapping("".into());
    window.set_selected_title("".into());
    window.set_selected_root("".into());
    window.set_selected_meta("".into());
    window.set_selected_state("".into());
    window.set_selected_pending(false);
    window.set_selected_ready(false);
    window.set_selected_created(false);
    window.set_selected_revoked(false);
    window.set_selected_can_preview(false);
}

fn update_selected(window: &MainWindow, state: &UiState) {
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
    window.set_selected_title(peer_label(mapping.peer, &state.trusted).into());
    window.set_selected_root(
        mapping
            .root
            .as_ref()
            .map_or_else(
                || "（未选择目录）".to_owned(),
                |root| root.display().to_string(),
            )
            .into(),
    );
    let mut meta = format!("{} · 代数 {}", origin_label(mapping), mapping.generation);
    if let Some(digest) = &mapping.digest {
        meta.push_str(&format!(" · 摘要 {digest}"));
    }
    window.set_selected_meta(meta.into());
    window.set_selected_state(state_label(mapping).into());
    window.set_selected_pending(!mapping.accepted);
    window.set_selected_ready(mapping.accepted && !mapping.grant_revoked);
    window.set_selected_created(mapping.created_locally);
    window.set_selected_revoked(mapping.grant_revoked);
    window.set_selected_can_preview(can_preview(state, mapping));
}

fn refresh_can_execute(window: &MainWindow, state: &UiState) {
    let can_execute = state.preview.as_ref().is_some_and(|preview| {
        !preview.executed
            && !state.syncing
            && preview.view.confirmation.is_none()
            && preview.view.counts.conflicts == 0
            && state.mappings.iter().any(|mapping| {
                mapping.mapping_id == preview.view.mapping_id
                    && mapping.accepted
                    && !mapping.grant_revoked
                    && state.connected_peer == Some(mapping.peer)
            })
    });
    window.set_can_execute(can_execute);
}

fn can_preview(state: &UiState, mapping: &MappingView) -> bool {
    // 入站服务期间宿主不处理命令；只有主动拨号的会话可发起预演 / 执行。
    mapping.accepted
        && !mapping.grant_revoked
        && state.outbound
        && state.connected_peer == Some(mapping.peer)
        && !state.previewing
        && !state.syncing
}

fn peer_rows(peers: &[PeerView], trusted: &[TrustedDeviceView]) -> Vec<PeerRow> {
    let trusted_prefixes: HashSet<String> = trusted
        .iter()
        .map(|device| hex_bytes(&device.device_id.as_bytes()[..8]))
        .collect();
    peers
        .iter()
        .map(|peer| {
            let prefix = hex_bytes(&peer.device_id_prefix);
            PeerRow {
                trusted: trusted_prefixes.contains(&prefix),
                prefix: prefix.into(),
                title: peer_display_name(&peer.instance).to_owned().into(),
                host: peer.host.trim_end_matches('.').to_owned().into(),
                addresses: peer
                    .addresses
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("  ")
                    .into(),
            }
        })
        .collect()
}

fn trusted_rows(devices: &[TrustedDeviceView], now: i64) -> Vec<TrustedRow> {
    devices
        .iter()
        .map(|device| {
            let full = device.device_id.to_hex();
            TrustedRow {
                title: device.name.clone().into(),
                id: short_hex(&full).into(),
                id_full: full.into(),
                paired: device
                    .paired_at
                    .map_or_else(
                        || "配对时间未知".to_owned(),
                        |at| format!("配对：{}", relative_time(now, at)),
                    )
                    .into(),
                seen: device
                    .last_seen_at
                    .map_or_else(
                        || "从未连接".to_owned(),
                        |at| format!("最近连接：{}", relative_time(now, at)),
                    )
                    .into(),
                addr: device.last_addr.clone().unwrap_or_default().into(),
            }
        })
        .collect()
}

fn mapping_rows(
    mappings: &[MappingView],
    trusted: &[TrustedDeviceView],
    selected: Option<MappingId>,
) -> Vec<MappingRow> {
    mappings
        .iter()
        .map(|mapping| MappingRow {
            id: mapping.mapping_id.to_hex().into(),
            title: peer_label(mapping.peer, trusted).into(),
            root: mapping
                .root
                .as_ref()
                .map_or_else(
                    || "（未选择目录）".to_owned(),
                    |root| root.display().to_string(),
                )
                .into(),
            meta: format!("{} · {}", mode_label(mapping.mode), origin_label(mapping)).into(),
            state: state_label(mapping).to_owned().into(),
            selected: selected == Some(mapping.mapping_id),
        })
        .collect()
}

fn preview_rows(items: &[PreviewItemView]) -> Vec<PreviewRow> {
    items
        .iter()
        .filter(|item| item.class != PreviewClass::Same)
        .map(|item| PreviewRow {
            path: item.path.display().to_string().into(),
            detail: item_detail(item).into(),
            size: size_label(item.local_size, item.remote_size).into(),
            warning: matches!(
                item.action,
                PreviewAction::Trash
                    | PreviewAction::PullOverwrite
                    | PreviewAction::ArchiveAndPull
                    | PreviewAction::Conflict
                    | PreviewAction::SkipCollision
            ),
        })
        .collect()
}

fn item_detail(item: &PreviewItemView) -> String {
    let mut detail = format!(
        "{} · {}",
        class_label(item.class),
        action_label(item.action)
    );
    if let Some(kind) = kind_label(item.kind) {
        detail.push_str(" · ");
        detail.push_str(kind);
    }
    detail
}

fn preview_texts(view: &SyncPreviewView) -> (String, String, String, String) {
    let counts = &view.counts;
    let line1 = format!(
        "共 {} 项 · 仅源端 {} · 仅本机 {} · 双方不同 {} · 碰撞 {}",
        counts.total, counts.remote_only, counts.local_only, counts.different, counts.collisions
    );
    let line2 = format!(
        "拉取 {} · 覆盖 {} · 删除 {} · 保留 {} · 冲突 {} · 待定 {}",
        counts.pulls,
        counts.overwrites,
        counts.trashes,
        counts.retains,
        counts.conflicts,
        counts.pending
    );
    let mut warning = String::new();
    if let Some(confirmation) = &view.confirmation {
        warning.push_str(&format!(
            "严格模式有 {} 项待删，需要用户确认；删除确认在 M7e 接入，本轮不能执行。",
            confirmation.deletions.len()
        ));
    }
    if counts.conflicts > 0 {
        if !warning.is_empty() {
            warning.push(' ');
        }
        warning.push_str(&format!(
            "存在 {} 项冲突待决策；冲突三选项在 M7e 接入，本轮不能执行。",
            counts.conflicts
        ));
    }
    let note = format!("一致 {} 项未列出 · 共 {} 项", counts.same, counts.total);
    (line1, line2, warning, note)
}

fn preview_title(
    view: &SyncPreviewView,
    mappings: &[MappingView],
    trusted: &[TrustedDeviceView],
) -> String {
    mappings
        .iter()
        .find(|mapping| mapping.mapping_id == view.mapping_id)
        .map_or_else(
            || format!("映射 {}", view.mapping_id.short()),
            |mapping| {
                format!(
                    "{} · {}",
                    peer_label(mapping.peer, trusted),
                    mapping.root.as_ref().map_or_else(
                        || "（未选择目录）".to_owned(),
                        |root| root.display().to_string()
                    )
                )
            },
        )
}

fn summary_text(summary: &SyncSummaryView) -> String {
    format!(
        "终局：{}\n拉取 {} 个文件 / {}（续传 {}）\n新建目录 {}\n删除 {} 个文件 / {} 个目录 / {}\n冲突归档 {} · 冲突处理 {} · 待定 {} · 碰撞 {} · 校验差异 {}",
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
        summary.verify_diff
    )
}

fn peer_label(peer: DeviceId, trusted: &[TrustedDeviceView]) -> String {
    trusted
        .iter()
        .find(|device| device.device_id == peer)
        .map_or_else(
            || format!("设备 {}", peer.short()),
            |device| device.name.clone(),
        )
}

fn mode_label(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::Loose => "宽松",
        SyncMode::Strict => "严格",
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

fn origin_label(mapping: &MappingView) -> &'static str {
    if mapping.created_locally {
        "本端创建"
    } else {
        "对端创建"
    }
}

fn state_label(mapping: &MappingView) -> &'static str {
    if !mapping.accepted {
        "待接受"
    } else if mapping.grant_revoked {
        "授权已撤销"
    } else {
        "已就绪"
    }
}

fn class_label(class: PreviewClass) -> &'static str {
    match class {
        PreviewClass::Same => "一致",
        PreviewClass::RemoteOnly => "仅源端",
        PreviewClass::LocalOnly => "仅本机",
        PreviewClass::PathCollision => "路径碰撞",
        PreviewClass::DifferentBoth => "双方不同",
        PreviewClass::LocalChanged => "本机修改",
        PreviewClass::RemoteChanged => "源端修改",
    }
}

fn action_label(action: PreviewAction) -> &'static str {
    match action {
        PreviewAction::Skip => "跳过",
        PreviewAction::Pull => "拉取",
        PreviewAction::Trash => "删除（入回收站）",
        PreviewAction::KeepLocal => "保留本机",
        PreviewAction::PullOverwrite => "覆盖（旧版入回收站）",
        PreviewAction::ArchiveAndPull => "归档后拉取",
        PreviewAction::Conflict => "冲突待决策",
        PreviewAction::MarkPending => "标记待定",
        PreviewAction::SkipCollision => "碰撞跳过",
    }
}

fn kind_label(kind: Option<EntryKind>) -> Option<&'static str> {
    match kind {
        Some(EntryKind::File) => Some("文件"),
        Some(EntryKind::Dir) => Some("目录"),
        None => None,
    }
}

fn size_label(local: Option<u64>, remote: Option<u64>) -> String {
    match (local, remote) {
        (Some(local), Some(remote)) => {
            format!("{} → {}", format_bytes(local), format_bytes(remote))
        }
        (Some(local), None) => format!("{} 本地", format_bytes(local)),
        (None, Some(remote)) => format!("{} 源端", format_bytes(remote)),
        (None, None) => String::new(),
    }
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

fn parse_mapping_id(text: &str) -> Option<MappingId> {
    if text.len() != MappingId::LEN * 2 {
        return None;
    }
    let mut bytes = [0_u8; MappingId::LEN];
    let (pairs, _) = text.as_bytes().as_chunks::<2>();
    for (index, chunk) in pairs.iter().enumerate() {
        let high = (chunk[0] as char).to_digit(16)?;
        let low = (chunk[1] as char).to_digit(16)?;
        bytes[index] = u8::try_from(high * 16 + low).ok()?;
    }
    Some(MappingId::from(bytes))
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
        "刚刚".to_owned()
    } else if elapsed < 3_600_000 {
        format!("{} 分钟前", elapsed / 60_000)
    } else if elapsed < 86_400_000 {
        format!("{} 小时前", elapsed / 3_600_000)
    } else {
        format!("{} 天前", elapsed / 86_400_000)
    }
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

fn protection_label(protection: KeyProtectionView) -> &'static str {
    match protection {
        KeyProtectionView::Dpapi => "DPAPI",
        KeyProtectionView::SecretService => "Secret Service",
        KeyProtectionView::FilePermissions => "文件权限（0600）",
    }
}

fn terminal_label(terminal: SyncTerminalView) -> &'static str {
    match terminal {
        SyncTerminalView::Consistent => "一致",
        SyncTerminalView::Pending => "有未决项",
        SyncTerminalView::Inconsistent => "校验未通过",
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
    use localsync_engine::{ConnectionView, DeletePreviewView, PreviewCounts};
    use slint::Model as _;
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

    struct Harness {
        window: MainWindow,
        models: Models,
        state: UiState,
    }

    impl Harness {
        fn new() -> Self {
            let window = MainWindow::new().unwrap();
            let models = Models::new();
            window.set_peers(ModelRc::from(Rc::clone(&models.peers)));
            window.set_trusted(ModelRc::from(Rc::clone(&models.trusted)));
            window.set_mappings(ModelRc::from(Rc::clone(&models.mappings)));
            window.set_preview_items(ModelRc::from(Rc::clone(&models.preview)));
            window.set_trusted_names(ModelRc::from(Rc::clone(&models.trusted_names)));
            Self {
                window,
                models,
                state: UiState::default(),
            }
        }

        fn apply(&mut self, event: HostEvent) {
            apply_event(&self.window, &mut self.state, &self.models, event);
        }

        fn select(&mut self, mapping_id: MappingId) {
            self.state.selected = Some(mapping_id);
            if let Some(mapping) = self
                .state
                .mappings
                .iter()
                .find(|mapping| mapping.mapping_id == mapping_id)
            {
                self.window.set_sync_mode_index(mode_index(mapping.mode));
            }
            self.models.mappings.set_vec(mapping_rows(
                &self.state.mappings,
                &self.state.trusted,
                self.state.selected,
            ));
            update_selected(&self.window, &self.state);
        }

        fn snapshot(&self, path: &Path, width: f32, height: f32) {
            self.window.set_compact(height < 520.0);
            self.window.show().unwrap();
            self.window
                .window()
                .set_size(slint::LogicalSize::new(width, height));
            let buffer = self.window.window().take_snapshot().unwrap();
            let image = image::RgbaImage::from_raw(
                buffer.width(),
                buffer.height(),
                buffer.as_bytes().to_vec(),
            )
            .unwrap();
            image.save(path).unwrap();
        }
    }

    fn ready_event() -> HostEvent {
        HostEvent::Ready {
            device_id: DeviceId::from_bytes([0x11; 32]),
            listen: "192.168.1.5:47001".parse().unwrap(),
            data_dir: PathBuf::from("unused"),
            key_protection: KeyProtectionView::Dpapi,
        }
    }

    fn displayed_peer(prefix: u8, name: &str, address: &str) -> PeerView {
        PeerView {
            device_id_prefix: [prefix; 8],
            instance: format!("{name}._localsync._udp.local."),
            host: format!("{name}.local."),
            addresses: vec![address.parse().unwrap()],
            protocol_version: 1,
        }
    }

    fn peer(prefix: u8, address: &str) -> PeerView {
        PeerView {
            device_id_prefix: [prefix; 8],
            instance: format!("device-{prefix}._localsync._udp.local."),
            host: format!("host-{prefix}.local."),
            addresses: vec![address.parse().unwrap()],
            protocol_version: 1,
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
            peer: DeviceId::from_bytes([peer_prefix; 32]),
            root: accepted.then_some(root),
            mode,
            created_locally,
            accepted,
            grant_revoked,
            pending_accept: !accepted,
            generation: 3,
            digest: Some("0123456789abcdef".to_owned()),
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
        HostEvent::Preview(SyncPreviewView {
            mapping_id,
            mode: SyncMode::Loose,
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
        })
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
        assert!(!harness.models.peers.row_data(0).unwrap().trusted);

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
        });
        assert!(!harness.window.get_pairing());
        assert_eq!(harness.window.get_status(), "已配对：peer");

        // 信任列表到达后，发现行出现「已配对」标记。
        harness.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: peer_id,
            name: "peer".to_owned(),
            paired_at: Some(now_ms() - 60_000),
            last_seen_at: None,
            last_addr: None,
        }]));
        assert_eq!(harness.models.trusted.row_count(), 1);
        assert!(harness.models.peers.row_data(0).unwrap().trusted);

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
    fn wait_mode_keeps_overlay_after_failure_until_cancel() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.window.set_pairing(true);
        harness.window.set_pair_wait_mode(true);

        // 等待模式：一次失败后宿主仍在等待，浮层保留并清空短码。
        harness.apply(HostEvent::PairFailed {
            detail: "短码不一致".to_owned(),
        });
        assert!(harness.window.get_pairing());
        assert_eq!(harness.window.get_pair_code(), "");
        assert!(harness.window.get_pair_hint().contains("继续等待"));

        // 通用错误同样不关闭等待浮层。
        harness.apply(HostEvent::Error {
            detail: "发现事件错误".to_owned(),
        });
        assert!(harness.window.get_pairing());

        // 用户取消后，失败事件关闭浮层。
        harness.window.set_pair_cancelling(true);
        harness.apply(HostEvent::PairFailed {
            detail: "配对已取消".to_owned(),
        });
        assert!(!harness.window.get_pairing());
        assert!(!harness.window.get_pair_wait_mode());
    }

    #[test]
    fn mapping_rows_label_state_origin_and_selection() {
        let devices = vec![trusted(0xab, "laptop")];
        let pending = mapping(0x01, 0xab, false, false, false, SyncMode::Loose);
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Strict);
        let rows = mapping_rows(&[pending, ready.clone()], &devices, Some(ready.mapping_id));
        assert_eq!(rows[0].title, "laptop");
        assert_eq!(rows[0].state, "待接受");
        assert_eq!(rows[0].meta, "宽松 · 对端创建");
        assert_eq!(rows[0].root, "（未选择目录）");
        assert!(!rows[0].selected);
        assert_eq!(rows[1].state, "已就绪");
        assert_eq!(rows[1].meta, "严格 · 本端创建");
        assert!(rows[1].selected);

        let revoked = mapping(0x03, 0xab, true, true, true, SyncMode::Loose);
        let rows = mapping_rows(&[revoked], &devices, None);
        assert_eq!(rows[0].state, "授权已撤销");
    }

    #[test]
    fn selecting_pending_mapping_shows_accept_state() {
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
        assert_eq!(harness.window.get_selected_title(), "laptop");
        assert_eq!(harness.window.get_selected_state(), "待接受");
        assert!(harness.window.get_selected_pending());
        assert!(!harness.window.get_selected_ready());
        assert!(!harness.window.get_selected_created());
        assert!(!harness.window.get_selected_can_preview());
        assert!(harness.window.get_selected_meta().contains("代数 3"));
    }

    #[test]
    fn preview_blocks_execute_for_confirmation_and_conflicts() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connected_event(0xab, "laptop"));
        harness.select(ready.mapping_id);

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
        assert!(
            harness
                .window
                .get_preview_counts_line1()
                .contains("仅源端 2")
        );
        assert_eq!(harness.models.preview.row_count(), 2);

        // 冲突未决策：禁止执行。
        let counts = PreviewCounts {
            total: 2,
            different: 2,
            conflicts: 2,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(ready.mapping_id, counts, Vec::new(), None));
        assert!(!harness.window.get_can_execute());
        assert!(harness.window.get_preview_warning().contains("冲突"));

        // 严格首次同步 / 删除阈值：需要 G3 确认，同样禁止执行。
        let counts = PreviewCounts {
            total: 2,
            trashes: 1,
            ..PreviewCounts::default()
        };
        harness.apply(preview_event(
            ready.mapping_id,
            counts,
            Vec::new(),
            Some(DeletePreviewView {
                deletions: vec![PathBuf::from("docs/old.txt")],
                total_entries: 2,
                first_strict_sync: true,
            }),
        ));
        assert!(!harness.window.get_can_execute());
        assert!(harness.window.get_preview_warning().contains("删除确认"));
    }

    #[test]
    fn inbound_session_disables_mapping_actions() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.apply(HostEvent::Trusted(vec![trusted(0xab, "laptop")]));
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.apply(connection_event(0xab, "laptop", false));
        harness.select(ready.mapping_id);

        assert!(!harness.window.get_outbound());
        assert!(!harness.window.get_selected_can_preview());
        assert!(!harness.window.get_mapping_actions_enabled());
        assert!(harness.window.get_status().contains("对端已连接"));
    }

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
        }));
        assert!(harness.window.get_syncing());
        assert!((harness.window.get_progress() - 0.5).abs() < f32::EPSILON);

        harness.apply(HostEvent::Finished(localsync_engine::SyncSummaryView {
            mapping_id: ready.mapping_id,
            terminal: SyncTerminalView::Consistent,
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
        assert!(!harness.window.get_can_execute());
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
        harness.apply(HostEvent::Trusted(vec![
            trusted(0xab, "laptop"),
            trusted(0x01, "phone"),
        ]));

        harness.window.set_dialog("create".into());
        harness.window.set_create_peer_index(1);
        harness.window.set_create_mode_index(1);
        harness.window.set_mapping_root("D:/sync/docs".into());
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        let HostCommand::CreateMapping { peer, root, mode } = command else {
            panic!("应为 CreateMapping");
        };
        assert_eq!(peer, DeviceId::from_bytes([0x01; 32]));
        assert_eq!(root, PathBuf::from("D:/sync/docs"));
        assert_eq!(mode, SyncMode::Strict);

        harness.window.set_mapping_root("  ".into());
        assert_eq!(
            dialog_command(&harness.window, &harness.state).unwrap_err(),
            "请输入本机目录"
        );

        // 接受 / 删除 / 撤销都使用当前选中的映射。
        let ready = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        harness.apply(HostEvent::Mappings(vec![ready.clone()]));
        harness.state.selected = Some(ready.mapping_id);

        harness.window.set_dialog("accept".into());
        harness.window.set_mapping_root("D:/sync/other".into());
        let command = dialog_command(&harness.window, &harness.state).unwrap();
        assert!(matches!(
            command,
            HostCommand::AcceptMapping { mapping_id, .. } if mapping_id == ready.mapping_id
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

        harness.window.set_dialog("create".into());
        harness.window.set_create_peer_index(9);
        assert_eq!(
            dialog_command(&harness.window, &harness.state).unwrap_err(),
            "请选择一个已配对设备"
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
        let rows = preview_rows(&items);
        assert_eq!(rows.len(), 3);
        assert!(!rows[0].warning);
        assert_eq!(rows[0].detail, "仅源端 · 拉取 · 文件");
        assert!(rows[0].size.contains("源端"));
        assert!(rows[1].warning);
        assert_eq!(rows[1].detail, "仅本机 · 删除（入回收站） · 文件");
        assert!(rows[2].warning);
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
    fn parse_mapping_id_roundtrips_hex() {
        let id = MappingId::from_bytes([0xab; 16]);
        assert_eq!(parse_mapping_id(&id.to_hex()), Some(id));
        assert_eq!(parse_mapping_id("00"), None);
        assert_eq!(parse_mapping_id(&format!("{}zz", "00".repeat(15))), None);
    }

    #[test]
    fn peer_rows_strip_service_suffix_and_keep_addresses() {
        let rows = peer_rows(
            &[
                peer(0xab, "192.168.1.10:47001"),
                peer(0x01, "10.0.0.2:47001"),
            ],
            &[],
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "device-171");
        assert_eq!(rows[0].host, "host-171.local");
        assert!(rows[0].addresses.contains("192.168.1.10:47001"));
        assert!(rows[1].addresses.contains("10.0.0.2:47001"));
        assert!(!rows[0].trusted);
        assert_eq!(rows[0].prefix, "ab".repeat(8));
    }

    #[test]
    fn peer_rows_mark_trusted_prefix() {
        let rows = peer_rows(
            &[
                peer(0xab, "192.168.1.10:47001"),
                peer(0x01, "10.0.0.2:47001"),
            ],
            &[trusted(0x01, "laptop")],
        );
        assert!(!rows[0].trusted);
        assert!(rows[1].trusted);
    }

    #[test]
    fn trusted_rows_use_relative_time_and_short_id() {
        let now = 10 * 86_400_000;
        let devices = vec![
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
        ];
        let rows = trusted_rows(&devices, now);
        assert_eq!(rows[0].title, "laptop");
        assert_eq!(rows[0].id, "abababababababab…");
        assert_eq!(rows[0].paired, "配对：3 天前");
        assert_eq!(rows[0].seen, "最近连接：2 分钟前");
        assert_eq!(rows[0].addr, "192.168.1.20:47001");
        assert_eq!(rows[1].paired, "配对时间未知");
        assert_eq!(rows[1].seen, "从未连接");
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
    fn labels_cover_every_variant() {
        assert_eq!(protection_label(KeyProtectionView::Dpapi), "DPAPI");
        assert_eq!(
            protection_label(KeyProtectionView::SecretService),
            "Secret Service"
        );
        assert_eq!(
            protection_label(KeyProtectionView::FilePermissions),
            "文件权限（0600）"
        );
        assert_eq!(terminal_label(SyncTerminalView::Consistent), "一致");
        assert_eq!(terminal_label(SyncTerminalView::Pending), "有未决项");
        assert_eq!(terminal_label(SyncTerminalView::Inconsistent), "校验未通过");
        assert_eq!(mode_label(SyncMode::Loose), "宽松");
        assert_eq!(mode_label(SyncMode::Strict), "严格");
        assert_eq!(mode_index(SyncMode::Loose), 0);
        assert_eq!(mode_index(SyncMode::Strict), 1);
        assert_eq!(mode_from_index(0), SyncMode::Loose);
        assert_eq!(mode_from_index(1), SyncMode::Strict);
        assert_eq!(class_label(PreviewClass::Same), "一致");
        assert_eq!(class_label(PreviewClass::RemoteOnly), "仅源端");
        assert_eq!(class_label(PreviewClass::LocalOnly), "仅本机");
        assert_eq!(class_label(PreviewClass::PathCollision), "路径碰撞");
        assert_eq!(class_label(PreviewClass::DifferentBoth), "双方不同");
        assert_eq!(class_label(PreviewClass::LocalChanged), "本机修改");
        assert_eq!(class_label(PreviewClass::RemoteChanged), "源端修改");
        assert_eq!(action_label(PreviewAction::Skip), "跳过");
        assert_eq!(action_label(PreviewAction::Pull), "拉取");
        assert_eq!(action_label(PreviewAction::Trash), "删除（入回收站）");
        assert_eq!(action_label(PreviewAction::KeepLocal), "保留本机");
        assert_eq!(
            action_label(PreviewAction::PullOverwrite),
            "覆盖（旧版入回收站）"
        );
        assert_eq!(action_label(PreviewAction::ArchiveAndPull), "归档后拉取");
        assert_eq!(action_label(PreviewAction::Conflict), "冲突待决策");
        assert_eq!(action_label(PreviewAction::MarkPending), "标记待定");
        assert_eq!(action_label(PreviewAction::SkipCollision), "碰撞跳过");
        assert_eq!(kind_label(Some(EntryKind::File)), Some("文件"));
        assert_eq!(kind_label(Some(EntryKind::Dir)), Some("目录"));
        assert_eq!(kind_label(None), None);
    }

    #[test]
    fn default_peer_name_is_non_empty_and_within_limit() {
        let name = default_peer_name();
        assert!(!name.trim().is_empty());
        assert!(name.len() <= 64);
    }

    /// 生成 M7c / M7d 布局截图（人工视觉验收用）：
    /// `cargo test -p localsync-ui --offline render_m7_screenshots -- --ignored`。
    #[test]
    #[ignore = "生成 M7 无头布局截图；需要时手动运行"]
    fn render_m7_screenshots() {
        init_headless_backend();
        let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/m7-screenshots");
        std::fs::create_dir_all(&out).unwrap();

        // M7c：空态 / 发现态 / 配对浮层。
        let mut empty = Harness::new();
        empty.apply(ready_event());
        empty.snapshot(&out.join("m7c-empty-900x600.png"), 900.0, 600.0);

        let mut discovered = Harness::new();
        discovered.apply(ready_event());
        discovered.apply(HostEvent::Peers(vec![
            displayed_peer(0xab, "laptop", "192.168.1.20:47001"),
            displayed_peer(0x01, "phone", "192.168.1.21:47001"),
        ]));
        discovered.apply(HostEvent::Trusted(vec![
            trusted(0x01, "phone"),
            trusted(0xab, "laptop"),
        ]));
        discovered.snapshot(&out.join("m7c-discovered-900x600.png"), 900.0, 600.0);
        discovered.snapshot(&out.join("m7c-discovered-min-640x420.png"), 640.0, 420.0);
        discovered.apply(HostEvent::PairCode {
            peer: DeviceId::from_bytes([0xab; 32]),
            name: "laptop".to_owned(),
            code: "042817".to_owned(),
        });
        discovered.snapshot(&out.join("m7c-pairing-900x600.png"), 900.0, 600.0);
        discovered.snapshot(&out.join("m7c-pairing-min-640x420.png"), 640.0, 420.0);

        // M7d：映射列表与详情。
        let mut mappings = Harness::new();
        mappings.apply(ready_event());
        mappings.apply(HostEvent::Trusted(vec![
            trusted(0x01, "phone"),
            trusted(0xab, "laptop"),
        ]));
        let accepted = mapping(0x02, 0xab, true, true, false, SyncMode::Loose);
        let pending = mapping(0x03, 0x01, false, false, false, SyncMode::Strict);
        mappings.apply(HostEvent::Mappings(vec![accepted.clone(), pending.clone()]));
        mappings.apply(connected_event(0xab, "laptop"));
        mappings.window.set_tab(1);

        // 待接受映射：目录输入与接受对话框。
        mappings.select(pending.mapping_id);
        mappings.snapshot(&out.join("m7d-pending-accept-900x600.png"), 900.0, 600.0);
        mappings.window.set_dialog("accept".into());
        mappings.window.set_dialog_title("接受映射：phone".into());
        mappings
            .window
            .set_dialog_hint("为对端创建的映射选择本机目录；接受后双方都可作为源端被拉取。".into());
        mappings.snapshot(&out.join("m7d-accept-dialog-900x600.png"), 900.0, 600.0);
        mappings.window.set_dialog("".into());

        mappings.select(accepted.mapping_id);
        mappings.snapshot(&out.join("m7d-mappings-900x600.png"), 900.0, 600.0);
        mappings.snapshot(&out.join("m7d-mappings-min-640x420.png"), 640.0, 420.0);

        // M7d：预演结果。
        let counts = PreviewCounts {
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
        };
        let items = vec![
            item(
                "docs/reports/2026-12-plan.md",
                PreviewClass::RemoteOnly,
                PreviewAction::Pull,
                None,
                Some(4096),
            ),
            item(
                "docs/notes/local-only.txt",
                PreviewClass::LocalOnly,
                PreviewAction::Trash,
                Some(1024),
                None,
            ),
            item(
                "docs/config.json",
                PreviewClass::RemoteChanged,
                PreviewAction::PullOverwrite,
                Some(2048),
                Some(3072),
            ),
            item(
                "docs/shared/readme.md",
                PreviewClass::DifferentBoth,
                PreviewAction::Conflict,
                Some(512),
                Some(640),
            ),
        ];
        mappings.apply(preview_event(
            accepted.mapping_id,
            counts,
            items.clone(),
            None,
        ));
        mappings.snapshot(&out.join("m7d-preview-900x600.png"), 900.0, 600.0);
        mappings.snapshot(&out.join("m7d-preview-min-640x420.png"), 640.0, 420.0);

        // M7d：同步进度与终局。
        mappings.apply(HostEvent::Progress(localsync_engine::ProgressView {
            mapping_id: accepted.mapping_id,
            path: PathBuf::from("docs/reports/2026-12-plan.md"),
            received: 2048,
            total: 4096,
            resumed_from: 0,
        }));
        mappings.snapshot(&out.join("m7d-progress-900x600.png"), 900.0, 600.0);
        mappings.apply(HostEvent::Finished(localsync_engine::SyncSummaryView {
            mapping_id: accepted.mapping_id,
            terminal: SyncTerminalView::Consistent,
            pulled_files: 2,
            pulled_bytes: 4096,
            resumed_files: 1,
            created_dirs: 1,
            retained_local: 1,
            deleted_files: 0,
            deleted_dirs: 0,
            deleted_bytes: 0,
            archived_conflicts: 0,
            conflicts_resolved: 0,
            pending: 0,
            collisions: 0,
            verify_diff: 0,
        }));
        mappings.snapshot(&out.join("m7d-finished-900x600.png"), 900.0, 600.0);

        // M7d：创建映射对话框。
        mappings.window.set_dialog("create".into());
        mappings.window.set_dialog_title("创建映射".into());
        mappings
            .window
            .set_dialog_hint("把本机目录授权给已配对设备；对端接受后即可互相拉取。".into());
        mappings.window.set_mapping_root("D:/sync/docs".into());
        mappings.snapshot(&out.join("m7d-create-dialog-900x600.png"), 900.0, 600.0);
    }
}
