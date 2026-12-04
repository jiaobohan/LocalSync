//! 引擎：本机映射操作 + M3 会话驱动。
//!
//! 所有状态变更都经过 `store` 的事务；本模块只做协议编排与校验。
//! 请求槽约束：同一方向上同时最多一个未完成请求。M3 的 CLI 与测试按此串行使用，
//! 收到不属于当前请求的响应即视为协议错误。

use std::{
    collections::HashMap,
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use localsync_proto::{
    Capabilities, ChunkLimits, Digest, Fault, FaultCode, MAX_DETAIL_BYTES, MAX_MAPPINGS,
    ManifestBegin, ManifestChunk, ManifestChunker, ManifestEnd, ManifestNotModified, ManifestOpen,
    MappingId, MappingInfo, MappingState, MappingsGet, MappingsListing, Msg, SyncMode,
};
use localsync_store::{MappingRecord, Store};
use localsync_transport::Session;

use crate::{
    EngineError, ManifestSource, Result,
    receiver::{ManifestReceiver, ManifestSummary},
};

/// 一次清单请求的终局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestOutcome {
    /// 代数与摘要都没变，源端未发送清单。
    NotModified {
        /// 源端当前代数。
        generation: u64,
        /// 源端当前摘要。
        digest: Digest,
    },
    /// 收到完整清单并通过结构与计数校验。
    Received(ManifestSummary),
}

/// 编排引擎。持有持久化句柄与清单来源；会话状态由方法参数显式传入。
pub struct Engine {
    store: Store,
    source: Arc<dyn ManifestSource>,
    capabilities: Capabilities,
    /// 本进程内已完成接收的清单。M3 不持久化清单内容，因此只有真正收到过
    /// 完整清单后才允许发送 `known_*` 触发跳过；列表里的摘要不能单独作为跳过依据。
    received_manifests: HashMap<MappingId, Digest>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// 创建引擎。`capabilities` 是握手后的协商结果（决定能否使用 `MANIFEST_SKIP`）。
    #[must_use]
    pub fn new(store: Store, source: Arc<dyn ManifestSource>, capabilities: Capabilities) -> Self {
        Self {
            store,
            source,
            capabilities,
            received_manifests: HashMap::new(),
        }
    }

    /// 只读存储句柄。
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// 可变存储句柄（CLI 的本地命令用）。
    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    /// 创建映射并生成随机 `mapping_id`。
    pub fn create_mapping(
        &mut self,
        peer: localsync_proto::DeviceId,
        local_root: Vec<u8>,
        mode: SyncMode,
    ) -> Result<MappingRecord> {
        let mapping_id = generate_mapping_id()?;
        Ok(self
            .store
            .create_mapping(mapping_id, peer, &local_root, mode, now_ms())?)
    }

    /// 接受镜像映射。
    pub fn accept_mapping(
        &mut self,
        mapping_id: MappingId,
        local_root: Vec<u8>,
    ) -> Result<MappingRecord> {
        Ok(self
            .store
            .accept_mapping(mapping_id, &local_root, now_ms())?)
    }

    /// 删除映射（同事务撤销本端授权）。
    pub fn delete_mapping(&mut self, mapping_id: MappingId) -> Result<()> {
        Ok(self.store.delete_mapping(mapping_id, now_ms())?)
    }

    /// 只撤销本端授权，保留映射；对端下次对账会看到 `GrantRevoked`。
    pub fn revoke_grant(&mut self, mapping_id: MappingId) -> Result<()> {
        Ok(self.store.revoke_mapping_grant(mapping_id, now_ms())?)
    }

    /// 全部映射（CLI 展示）。
    pub fn mappings(&self) -> Result<Vec<MappingRecord>> {
        Ok(self.store.mappings()?)
    }

    /// 取一条映射。
    pub fn mapping(&self, mapping_id: MappingId) -> Result<Option<MappingRecord>> {
        Ok(self.store.mapping(mapping_id)?)
    }

    /// 构造发给某对端的列表：只含本端创建的映射。
    ///
    /// `generation` / `digest` 以 [`ManifestSource`] 为准（M3 夹具，M4 扫描结果）；
    /// 清单尚未就绪时退回数据库字段。
    pub fn build_listing(&self, peer: localsync_proto::DeviceId) -> Result<MappingsListing> {
        let records = self.store.mappings_for_peer(peer)?;
        let mut mappings = Vec::new();
        for record in records.iter().filter(|record| record.is_created()) {
            let header = self.source.header(record);
            mappings.push(MappingInfo {
                mapping_id: record.mapping_id,
                mode: record.default_mode,
                generation: header.map_or(record.generation, |value| value.generation),
                digest: header.map_or(record.manifest_digest, |value| Some(value.digest)),
                state: if record.grant_revoked {
                    MappingState::GrantRevoked
                } else {
                    MappingState::Active
                },
            });
        }

        if mappings.len() > MAX_MAPPINGS {
            return Err(EngineError::TooManyMappings {
                detail: format!("{} 条，上限 {MAX_MAPPINGS}", mappings.len()),
            });
        }
        Ok(MappingsListing { mappings })
    }

    /// 应用对端的一轮完整列表。
    pub fn apply_listing(
        &mut self,
        peer: localsync_proto::DeviceId,
        listing: &MappingsListing,
    ) -> Result<localsync_store::ListingChange> {
        Ok(self.store.apply_listing(peer, listing, now_ms())?)
    }

    /// 建立会话后的对账：双方对称发送 `MappingsGet`，各自回列表。
    ///
    /// 两个条件都满足才返回：本端收到列表、本端已回复对端的列表请求。
    pub async fn reconcile(&mut self, session: &Session) -> Result<localsync_store::ListingChange> {
        let peer = session.peer_device_id();
        session.send_message(&Msg::MappingsGet(MappingsGet)).await?;

        let mut change = localsync_store::ListingChange::default();
        let mut got_listing = false;
        let mut served_get = false;
        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::MappingsListing(listing) => {
                    if got_listing {
                        return Err(EngineError::Protocol(
                            "对端重复发送 MappingsListing".to_owned(),
                        ));
                    }
                    change = self.apply_listing(peer, &listing)?;
                    got_listing = true;
                }
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(peer)?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                    served_get = true;
                }
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
                }
                Msg::Fault(fault) => {
                    return Err(EngineError::PeerFault {
                        code: fault.code,
                        detail: fault.detail,
                    });
                }
                Msg::Bye(bye) => {
                    return Err(EngineError::PeerBye { reason: bye.reason });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "对账阶段收到 {}",
                        other.kind()
                    )));
                }
            }

            if got_listing && served_get {
                return Ok(change);
            }
        }
    }

    /// 服务入站请求，直到对端 `Bye` 或连接断开。
    pub async fn serve(&mut self, session: &Session) -> Result<()> {
        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(session.peer_device_id())?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                }
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
                }
                Msg::Bye(_) => return Ok(()),
                Msg::Fault(fault) => {
                    return Err(EngineError::PeerFault {
                        code: fault.code,
                        detail: fault.detail,
                    });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "服务阶段收到 {}",
                        other.kind()
                    )));
                }
            }
        }
    }

    /// 从对端拉取清单。调用前应先完成 [`Self::reconcile`]。
    pub async fn fetch_manifest(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
    ) -> Result<ManifestOutcome> {
        let mapping = self
            .store
            .mapping(mapping_id)?
            .ok_or(EngineError::UnknownMapping(mapping_id))?;

        if mapping.peer_device_id != session.peer_device_id() {
            return Err(EngineError::UnauthorizedMapping(mapping_id));
        }
        if !mapping.accepted {
            return Err(EngineError::MappingNotAccepted(mapping_id));
        }
        if mapping.grant_revoked {
            return Err(EngineError::UnauthorizedMapping(mapping_id));
        }

        let known = mapping
            .peer_digest
            .filter(|digest| self.received_manifests.get(&mapping_id) == Some(digest))
            .map(|digest| (mapping.peer_generation, digest));
        session
            .send_message(&Msg::ManifestOpen(ManifestOpen {
                mapping_id,
                known_generation: known.map(|(generation, _)| generation),
                known_digest: known.map(|(_, digest)| digest),
            }))
            .await?;

        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::ManifestNotModified(not_modified) => {
                    if not_modified.mapping_id != mapping_id {
                        return Err(EngineError::Protocol(format!(
                            "ManifestNotModified 映射不符：期望 {mapping_id}，收到 {}",
                            not_modified.mapping_id
                        )));
                    }
                    let (_, digest) = known.ok_or_else(|| {
                        EngineError::Protocol("对端回复未修改但本端没有已知摘要".to_owned())
                    })?;
                    self.store.set_peer_manifest(
                        mapping_id,
                        not_modified.generation,
                        digest,
                        now_ms(),
                    )?;
                    return Ok(ManifestOutcome::NotModified {
                        generation: not_modified.generation,
                        digest,
                    });
                }
                Msg::ManifestBegin(begin) => {
                    if begin.mapping_id != mapping_id {
                        return Err(EngineError::Protocol(format!(
                            "ManifestBegin 映射不符：期望 {mapping_id}，收到 {}",
                            begin.mapping_id
                        )));
                    }
                    let receiver = ManifestReceiver::begin(&begin)?;
                    return self.receive_manifest(session, mapping_id, receiver).await;
                }
                Msg::Fault(fault) => {
                    return Err(EngineError::PeerFault {
                        code: fault.code,
                        detail: fault.detail,
                    });
                }
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(session.peer_device_id())?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                }
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
                }
                Msg::Bye(bye) => {
                    return Err(EngineError::PeerBye { reason: bye.reason });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "等待清单响应时收到 {}",
                        other.kind()
                    )));
                }
            }
        }
    }

    async fn receive_manifest(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mut receiver: ManifestReceiver,
    ) -> Result<ManifestOutcome> {
        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::ManifestChunk(chunk) => {
                    receiver.push(&chunk)?;
                }
                Msg::ManifestEnd(end) => {
                    let summary = receiver.finish(&end)?;
                    self.store.set_peer_manifest(
                        mapping_id,
                        summary.generation,
                        summary.digest,
                        now_ms(),
                    )?;
                    self.received_manifests.insert(mapping_id, summary.digest);
                    return Ok(ManifestOutcome::Received(summary));
                }
                Msg::Fault(fault) => {
                    return Err(EngineError::PeerFault {
                        code: fault.code,
                        detail: fault.detail,
                    });
                }
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(session.peer_device_id())?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                }
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
                }
                Msg::Bye(bye) => {
                    return Err(EngineError::PeerBye { reason: bye.reason });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "接收清单时收到 {}",
                        other.kind()
                    )));
                }
            }
        }
    }

    async fn serve_manifest(&mut self, session: &Session, open: ManifestOpen) -> Result<()> {
        let mapping_id = open.mapping_id;
        let Some(mapping) = self.store.mapping(mapping_id)? else {
            return send_fault(
                session,
                FaultCode::UnknownMapping,
                &format!("映射 {mapping_id} 不存在"),
            )
            .await;
        };

        if mapping.peer_device_id != session.peer_device_id() {
            return send_fault(
                session,
                FaultCode::Unauthorized,
                &format!("映射 {mapping_id} 不属于当前对端"),
            )
            .await;
        }
        if !mapping.accepted || mapping.grant_revoked {
            return send_fault(
                session,
                FaultCode::Unauthorized,
                &format!("映射 {mapping_id} 未接受或授权已撤销"),
            )
            .await;
        }

        let Some(header) = self.source.header(&mapping) else {
            return send_fault(
                session,
                FaultCode::Internal,
                &format!("映射 {mapping_id} 的清单尚未就绪"),
            )
            .await;
        };

        if self.capabilities.contains(Capabilities::MANIFEST_SKIP)
            && open.known_generation == Some(header.generation)
            && open.known_digest == Some(header.digest)
        {
            session
                .send_message(&Msg::ManifestNotModified(ManifestNotModified {
                    mapping_id,
                    generation: header.generation,
                }))
                .await?;
            return Ok(());
        }

        let Some(mut stream) = self.source.stream(&mapping) else {
            return send_fault(
                session,
                FaultCode::Internal,
                &format!("映射 {mapping_id} 的清单流不可用"),
            )
            .await;
        };
        if stream.header() != header {
            return Err(EngineError::ManifestInconsistent {
                detail: "清单头与流头不一致".to_owned(),
            });
        }

        session
            .send_message(&Msg::ManifestBegin(ManifestBegin {
                mapping_id,
                generation: header.generation,
                entry_count: header.entry_count,
                total_bytes: header.total_bytes,
                digest: header.digest,
            }))
            .await?;

        let mut chunker = ManifestChunker::new(ChunkLimits::default())?;
        let mut chunk_count = 0_u32;
        let mut entries = 0_u64;
        let mut bytes = 0_u64;

        while let Some(entry) = stream.next_entry()? {
            entries = entries.saturating_add(1);
            if !entry.is_dir() {
                bytes = bytes.saturating_add(entry.size);
            }
            if let Some(chunk_entries) = chunker.push(entry)? {
                session
                    .send_message(&Msg::ManifestChunk(ManifestChunk {
                        seq: chunk_count,
                        entries: chunk_entries,
                    }))
                    .await?;
                chunk_count = chunk_count.checked_add(1).ok_or_else(|| {
                    EngineError::ManifestInconsistent {
                        detail: "块数溢出".to_owned(),
                    }
                })?;
            }
        }
        if let Some(chunk_entries) = chunker.finish() {
            session
                .send_message(&Msg::ManifestChunk(ManifestChunk {
                    seq: chunk_count,
                    entries: chunk_entries,
                }))
                .await?;
            chunk_count =
                chunk_count
                    .checked_add(1)
                    .ok_or_else(|| EngineError::ManifestInconsistent {
                        detail: "块数溢出".to_owned(),
                    })?;
        }

        if entries != header.entry_count || bytes != header.total_bytes {
            return Err(EngineError::ManifestInconsistent {
                detail: format!(
                    "清单源实际 {entries} 条 / {bytes} 字节，头部声明 {} 条 / {} 字节",
                    header.entry_count, header.total_bytes
                ),
            });
        }

        session
            .send_message(&Msg::ManifestEnd(ManifestEnd {
                mapping_id,
                generation: header.generation,
                digest: header.digest,
                chunk_count,
            }))
            .await?;
        Ok(())
    }
}

async fn send_fault(session: &Session, code: FaultCode, detail: &str) -> Result<()> {
    session
        .send_message(&Msg::Fault(Fault {
            code,
            detail: truncate_detail(detail),
        }))
        .await?;
    Ok(())
}

pub fn generate_mapping_id() -> Result<MappingId> {
    use ring::rand::SecureRandom as _;

    let random = ring::rand::SystemRandom::new();
    let mut bytes = [0_u8; 16];
    random.fill(&mut bytes).map_err(|_| EngineError::Random)?;
    Ok(MappingId::from_bytes(bytes))
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

fn truncate_detail(detail: &str) -> String {
    let mut end = 0;
    for (index, character) in detail.char_indices() {
        let next = index + character.len_utf8();
        if next > MAX_DETAIL_BYTES {
            break;
        }
        end = next;
    }
    detail[..end].to_owned()
}
