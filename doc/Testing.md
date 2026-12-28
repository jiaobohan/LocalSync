# 测试基建

本文件是双引擎夹具、可控时钟、故障注入点、恶意清单语料与模型对照器的规格。功能语义以 `doc/Design.md` 为准，命令见 `doc/Dev.md`「定向回归」，里程碑进度与证据只写 `doc/Roadmap.md`。

## 一、范围

以下基建保留为持续回归：

| 基建 | 位置 | 用途 |
| --- | --- | --- |
| 双引擎夹具 | `crates/testkit`（`DualEngine` / `Peer`） | 两个真实 `Engine` + 真实 QUIC 回环 + 临时目录 + 已接受映射 |
| 可控时钟 | `engine::Clock` + `testkit::TestClock` | 固定 / 推进 Unix 毫秒，消除时间戳与回收站过期判定的抖动 |
| 故障注入 | `engine::EngineHooks` / `HookPoint` + `testkit::FaultScript` | 在持久化边界中止操作，验证崩溃后的续跑与收敛 |
| 模型对照器 | `testkit::model` | 独立最小参考实现，逐路径比对 `diff` 的分类 |
| 恶意清单语料 | `testkit::corpus` | 引擎级语义攻击 + 解码级线缆语料 + 确定性变异 |

`localsync-testkit` 只允许作为 `dev-dependencies`，不进入发布产物。

## 二、双引擎夹具

```rust
let mut fixture = localsync_testkit::DualEngine::new("case");
fixture.connect().await;
let mapping = fixture.create_mapping(SyncMode::Loose);

fixture.a.root.write("docs/a.txt", b"alpha");
let summary = fixture.sync_a_to_b(SyncMode::Loose).await?;
assert_eq!(fixture.b.root.read("docs/a.txt"), b"alpha");
```

约定：

- `a` 是映射创建端 / 默认源端，`b` 是接受端 / 默认目标端；`sync_b_to_a` 走反向；
- 两端都用内存 SQLite 信任库，把对端登记为 `Trusted`；不依赖磁盘数据目录；
- 根目录是 `TempDir`，`Drop` 时清理；测试不得引用仓库外路径；
- 会话由真实 QUIC 握手建立；`sync_*` 用 `select!` 同时驱动服务端 `serve` 与客户端 `sync_mapping`，不把引擎移出夹具；`sync_a_to_b_cancellable` 走 `prepare_sync` + `execute_sync_with_cancel`，测试在进度回调里触发取消，用于验证执行期停止；
- 需要脚本化服务端（恶意清单、非正常协议流）时，直接拿 `fixture.a.session` 收发消息，不要启动 `serve`。

## 三、可控时钟

- `engine::Clock` 只影响记录型时间：`created_at` / `updated_at` / `synced_at` / `deleted_at`、回收站过期判定、同步日志时间；
- 记录型时间之外不读取时钟，差异判定口径见 `doc/StateMachine.md`「输入」「不变量」；
- 默认生产实现是 `SystemClock`；夹具 `TestClock` 默认停在 `1_700_000_000_000`，用 `advance_ms` / `set_ms` 推进；
- `AttemptGate` 的冷却仍用 `Instant::now()`；配对限速测试直接调用 `AttemptGate` 并显式传入 `Instant`；
- `fs::cleanup_stale_temps` 的过期阈值（见 `doc/Design.md`「变更检测」）仍用 `SystemTime::now()`，测试按真实 mtime 构造旧临时文件；本时钟只覆盖引擎的 `now_ms` 记录型时间。

## 四、崩溃注入点

`EngineHooks::hit` 返回 `HookError` 即中止当前操作；引擎把它转成普通 `EngineError::Hook`。语义等价于“在该持久化边界进程崩溃”：不会执行的代码路径与崩溃一致，磁盘 / 数据库保留注入点当时的真实状态。测试随后重跑，必须自行收敛。

| 注入点 | 位置 | 中止后的持久化状态 | 重跑恢复 | 覆盖 |
| --- | --- | --- | --- | --- |
| `scan.before_hash_persist` | 扫描完成、写哈希缓存前 | 只有旧缓存 | 重扫重算 | `t2_crash::crash_before_hash_cache_write_recomputes_on_retry` |
| `scan.before_generation` | 哈希缓存写完后、推进代数前 | 缓存可能已更新，清单代数未变 | 重扫复用缓存并推进 | `t2_crash::crash_before_generation_reuses_cache_and_advances_once` |
| `scan.before_publish` | 代数 / 摘要落库后、发布内存快照前 | 数据库已推进，内存无快照 | 重扫同摘要不重复推进，发布快照 | `t2_crash::crash_after_scan_generation_does_not_advance_twice` |
| `manifest.before_store` | 清单完整校验后、写 `peer_generation` / `peer_digest` 前 | 暂存已丢弃，对端摘要未更新 | 重取完整清单 | `t2_crash::crash_before_peer_manifest_store_refetches_on_retry` |
| `manifest.before_chunk` | 清单块发送前 | 对端收到不完整清单并整轮作废 | 重连后重取清单 | `t2_crash::crash_before_manifest_chunk_or_end_retries_full_exchange` |
| `manifest.before_end` | 清单结束帧发送前 | 对端缺结束帧，整轮作废 | 重连后重取清单 | 同上 |
| `file.before_finalize` | 文件数据收完、校验 / 原子替换前 | 目标未出现，`.localsync/tmp` 保留临时文件 | 续传并完成校验 | `t2_crash::crash_before_file_finalize_keeps_temp_and_resumes` |
| `file.after_replace` | 原子替换后、写基线前 | 目标已是完整文件，基线缺失 | 下一轮 `Skip` 补写基线 | `t2_crash::crash_after_file_replace_repairs_baseline_on_retry` |
| `trash.after_move` | 文件移入回收站后、写索引前 | 文件在 `.localsync/trash`，磁盘元数据已写，索引缺失 | 启动 / 下一轮同步从元数据补记索引，可正常撤销 | `t2_crash::crash_after_trash_move_is_recovered_from_disk_metadata` |
| `sync.before_verify` | 执行完成、一致性校验前 | 本机写入已完成，未校验 | 下一轮重扫 / 重取清单并校验 | `t2_crash::crash_before_verify_repairs_on_next_sync` |

**批量持久化带来的残留状态**：`sync_state` 仍逐文件提交，`hash_cache` 要等批量 `fsync` 成功后才写。因此 `file.after_replace` 之后任意时刻中止——包括真实断电——都可能留下「基线已写、缓存缺失」。重跑按无缓存重算哈希：内容与基线一致则 `Skip` 补写缓存；内容已损坏则判为单方修改并重新拉取。缓存缺失只影响速度，不影响正确性；流水线预取的清理路径见 `m5_pipeline` 用例。

### 回收站崩溃恢复

`fs::move_to_trash` 在移动**之前**先写磁盘元数据 `.localsync/trash/<时间戳>[-序号]/.localsync`（原相对路径、类型、大小、删除时间）。移动成功但 `trash_index` 未写入时：

- 宿主启动 / CLI `trash list` 调用 `Engine::recover_trash_index()`；
- 每轮同步执行开头调用同一恢复逻辑（覆盖 CLI 直接执行同步的场景）；
- 恢复只补索引、不移动 / 删除用户文件；已有索引行的落点不会重复插入；
- 没有元数据的旧版目录（早期实现留下的孤儿）保持原状，不自动认领，避免误判用户文件。

已知边界：

- 注入点是**返回错误**而不是真实 `SIGKILL` / `TerminateProcess`；它能覆盖持久化边界的残留状态，但不能验证进程被强杀时文件系统缓存与 SQLite WAL 的落盘行为。真实强杀仍是手工验收项，不属于自动化范围。
- 新增注入点必须同时更新本表，并增加“崩溃后重跑可恢复”的测试；只加表不加测试视为未完成。

### 跨卷（嵌套挂载点）的测试边界

仓库内的测试必须能在无特权环境下跑：无法 `mount --bind`，也无法保证存在第二个卷。因此跨卷只测三层：

- `platform`：`volumes_differ` 的纯判定（四个组合）与 `volume_id` 在同一目录内的一致性（Unix 断言 `Some`，Windows 断言 `None`，固定“Windows 靠链接拒绝”这一取舍）；
- `fs`：`VolumeCheck` 的“哪一侧在根外卷上”（条目 / 保留区 / 两侧）用注入的卷标识逐条断言；`ScanIssueKind::OtherVolume` 不阻断完整性的表格；`.localsync` 三种占位（普通文件 / 符号链接 / 根外卷）的文案；同卷路径仍是移动 → 恢复的字节 roundtrip，且时间戳目录里只有元数据与结构；
- `engine`：在带 `.localsync` 文件的目录上创建共享 / 接受镜像被拒绝，换成普通目录后通过。

真实的嵌套挂载点只做真机手工验收（Debian `mount --bind` 一个目录到映射根下，确认预演 → 执行为 `Failed`、源文件不动、已入回收站的条目仍可撤销）。

## 五、恶意清单语料

`localsync_testkit::corpus` 分两层：

| 层 | 生成方式 | 验证目标 |
| --- | --- | --- |
| 语义语料 | 公开 `Msg` 构造 | 引擎在结构合法但内容有害时仍拒绝 / 跳过 |
| 线缆语料 | 影子结构直接 bincode 编码，绕过 `Msg::validate` | 解码层在进入引擎前拒绝结构非法输入 |
| 变异语料 | 对合法清单帧逐字节翻转 / 截断 | 解码器不 panic，非法输入不产生半状态 |

语义语料：

| 用例 | 预期 |
| --- | --- |
| `entry-count-mismatch` | 整轮 `ManifestInconsistent` |
| `total-bytes-overflow` | 整轮 `ManifestInconsistent` |
| `sequence-gap` | 整轮作废（`ManifestInconsistent` / `Protocol`） |
| `digest-mismatch` | 重算摘要不符，整轮作废 |
| `chunk-count-mismatch` | 结束帧块数不符，整轮作废 |
| `reserved-localsync-prefix` | 路径护栏拒绝，不写 `.localsync/` |
| `case-fold-collision` | 归一化键碰撞，`SkipCollision`，不覆盖任何一侧 |
| `windows-reserved-name` | Windows 兼容检查拒绝（仅 Windows / Android 卷生效） |

线缆语料覆盖：绝对路径、`..`、空段、`.` 段、反斜杠、尾随分隔符、控制字符、NUL、文件缺哈希、目录带 `size`、单块 513 条、尾部多余字节、截断帧、声明长度超上限。

## 五点五、临时直传回归

- 协议与校验：`crates/proto/src/message.rs::tests::transfer_messages_roundtrip_and_validate`、`transfer_rejects_path_like_and_reserved_names`；`crates/proto/src/version.rs::tests::file_transfer_is_optional_and_negotiated_by_intersection`；
- 宿主端到端：`crates/engine/tests/m11_direct_transfer.rs` 覆盖不依赖共享目录的直传与目录内同名不覆盖、默认下载目录设置 / 清理应用数据显式恢复为空、默认下载目录用于接收与拒绝不落盘；
- 文件系统与目录规划：`crates/engine/src/direct.rs::tests::plan_destination_names_never_overwrites`、`prepare_files_hashes_and_rejects_dirs`；
- 界面：`crates/ui/src/lib.rs::tests::download_dir_setting_updates_local_page_state`、`incoming_transfer_offer_opens_dialog_and_progress_closes_it`、`accept_dialog_keeps_input_on_host_error`、`file_picker_multi_select_returns_selected_paths`、`connected_peer_file_transfer_capability_controls_entry`；文案覆盖由 `crates/ui/src/i18n.rs::tests::zh_cn_catalog_covers_every_ui_message` 拦截。
- 真机验收（待做）：两端真机完成文件直传、拒绝、取消、默认下载目录保存与重启恢复、长文件名 / 大小写冲突，以及 Android 内置文件多选与目录选择。

## 六、界面多语言回归

- 目录覆盖：`crates/ui/src/i18n.rs::tests::zh_cn_catalog_covers_every_ui_message` 扫描 Slint `@tr` 与 Rust `t!` 用到的全部文案，断言 `zh-CN` 译文存在且占位符数量一致；
- 语言协商：`crates/ui/src/i18n.rs::tests::locale_tags_are_normalized` 与 `preference_overrides_system_locale` 覆盖系统标签规范化、偏好覆盖与不支持语言回退英文；
- 界面切换：`crates/ui/src/lib.rs::tests::language_switch_relocalizes_static_and_dynamic_text` 断言 Slint 静态文案、Rust 动态文案与语言分段下标同步刷新；
- 持久化：`crates/engine/tests/m7_host.rs::ui_locale_setting_round_trips_through_host` 覆盖保存后重启恢复；清理应用数据后 `UiLocale` 回到 `None`（跟随系统）；
- 英文界面验收补充真机视觉项：英文长文案在最小窗口与移动端不重叠 / 截断，切换语言后当前页可见文案同步变化。

## 七、模型对照器

`testkit::model` 是测试专用参考实现：

- `reference_class` 只回答四类差异，不复用 `diff::classify`；
- `Model` 维护内存目录树并与真实临时目录同步，用于验证测试执行器；
- `read_tree` 把真实目录读回模型，逐项断言；
- `random_bytes` 提供确定性 xorshift 语料。

生产实现仍只有一份：`crates/diff`。新增分类规则时先改生产实现与 `crates/diff/tests/matrix.rs`，再决定参考模型是否需要同步。

新增夹具时优先扩展 `crates/testkit`，不要在测试文件里复制 `TempDir`、端点 / 会话 / 信任库 / 映射对账的样板；测试专用的独立参考实现必须注明用途。
