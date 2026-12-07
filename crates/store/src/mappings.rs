//! 映射与读授权：`mappings` / `grants` 表的读写与对账事务。
//!
//! 规格：`doc/Database.md` 第二、三节，`doc/Protocol.md`「映射发现与对账」。
//!
//! 本模块只做持久化与事务边界，不判定同步方向、不执行扫描：
//! - `apply_listing` 把一轮完整列表的增 / 删 / 更新放在**一个事务**里；
//! - 只有创建端（`origin = 0`）的行进入列表；
//! - 删除映射与撤销对应授权同事务；
//! - `local_root` / `root_path` 是平台编码的路径字节，由 `platform` 编解码。

use std::collections::HashSet;

use localsync_proto::{
    DeviceId, Digest, MAX_MAPPINGS, MAX_SHARE_NAME_BYTES, MappingId, MappingsListing, SyncMode,
};
use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};

use crate::{Result, Store, StoreError};

/// 映射来源：本端创建 / 从对端学到的镜像行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingOrigin {
    /// 本端创建，拥有 `mapping_id` 与模式，是列表的权威方。
    Created = 0,
    /// 对端创建，本端只拥有本地目录与是否接受。
    Mirrored = 1,
}

/// 一条映射记录。`grant_revoked` 由 `grants.revoked_at` 联接得出，不是独立列；
/// 只有「已接受」的映射才谈得上撤销。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingRecord {
    /// 映射标识，双端同值。
    pub mapping_id: MappingId,
    /// 对端设备。
    pub peer_device_id: DeviceId,
    /// 本机目录的平台编码字节；待接受时为空。
    pub local_root: Vec<u8>,
    /// 本机对创建端的授权；待接受时为 `None`。
    pub grant_id: Option<i64>,
    /// 本端共享项目；镜像行或旧命令行创建的目录为 `None`。
    pub share_id: Option<i64>,
    /// 展示名；本端共享映射与对端列表同步，镜像行来自对端名称。
    pub name: String,
    /// 本机同步模式；由本机在接收时设置，不从对端列表覆盖。
    pub default_mode: SyncMode,
    /// 本机目录代数（M4 由 `fs` 推进；M3 保留字段）。
    pub generation: u64,
    /// 本机目录清单摘要。
    pub manifest_digest: Option<Digest>,
    /// 对端上次报告的代数。
    pub peer_generation: u64,
    /// 对端上次报告的摘要。
    pub peer_digest: Option<Digest>,
    /// 创建时间。
    pub created_at: i64,
    /// 最近更新时间。
    pub updated_at: i64,
    /// 本端创建 / 对端镜像。
    pub origin: MappingOrigin,
    /// 是否已接受；镜像行接受前为 `false`。
    pub accepted: bool,
    /// 对端镜像行连续缺失完整列表的次数。
    pub missing_listings: u32,
    /// 本端授权是否已撤销（仅对已接受映射成立；待接受映射为 `false`）。
    pub grant_revoked: bool,
}

impl MappingRecord {
    /// 是否是本端创建的映射。
    #[must_use]
    pub const fn is_created(&self) -> bool {
        matches!(self.origin, MappingOrigin::Created)
    }

    /// 是否是等待本机选择目录的镜像行。
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        !self.accepted
    }
}

/// 一个本地共享项目。根目录只属于本机，按已配对设备物化成多条映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRecord {
    /// 本地共享项 ID。
    pub share_id: i64,
    /// 本机目录的平台编码字节。
    pub root_path: Vec<u8>,
    /// 展示名；接收端只看到这个名称，默认由本机路径生成。
    pub name: String,
    /// 是否已暂停共享（授权全部撤销，映射保留用于向对端展示降级）。
    pub paused: bool,
    /// 创建时间。
    pub created_at: i64,
    /// 最近更新时间。
    pub updated_at: i64,
}

/// 一轮完整列表对账的结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListingChange {
    /// 新建的待接受镜像数。
    pub added: usize,
    /// 已存在镜像的更新数。
    pub updated: usize,
    /// 因缺失被删除的镜像数。
    pub deleted: usize,
    /// 对账后该对端的待接受总数。
    pub pending_total: usize,
    /// 本轮列表中标记为 `GrantRevoked` 的映射数。
    pub revoked: usize,
}

const COLUMNS: &str = "m.mapping_id, m.peer_device_id, m.local_root, m.grant_id, m.default_mode, \
     m.generation, m.manifest_digest, m.peer_generation, m.peer_digest, m.created_at, \
     m.updated_at, m.origin, m.accepted, m.missing_listings, g.revoked_at, m.share_id, m.name";

impl Store {
    /// 创建映射：插映射 + 建 / 启用授权，同事务。
    ///
    /// 同一本机目录对应一个本地共享项；命令行对同一目录再建映射时复用该共享项。
    /// 同一对端、同一本机目录只允许一条映射，避免两条映射共享授权后
    /// 删除其中一条时误伤另一条。
    pub fn create_mapping(
        &mut self,
        mapping_id: MappingId,
        peer: DeviceId,
        local_root: &[u8],
        mode: SyncMode,
        now_ms: i64,
    ) -> Result<MappingRecord> {
        validate_root(local_root)?;

        let tx = self.connection.transaction()?;
        let (share_id, share_name) = ensure_share_for_root(&tx, local_root, "共享目录", now_ms)?;
        insert_share_mapping(
            &tx,
            NewShareMapping {
                share_id,
                root_path: local_root,
                name: &share_name,
                mode,
                peer,
                mapping_id,
                now_ms,
            },
        )?;
        tx.commit()?;

        self.mapping(mapping_id)?
            .ok_or_else(|| StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            })
    }

    /// 接受镜像映射：写本地目录 + 反向授权 + `accepted = 1`，同事务。
    pub fn accept_mapping(
        &mut self,
        mapping_id: MappingId,
        local_root: &[u8],
        now_ms: i64,
    ) -> Result<MappingRecord> {
        self.accept_mapping_with_mode(mapping_id, local_root, SyncMode::Loose, now_ms)
    }

    /// 接受镜像映射，并由接收端写入自己的同步模式。
    pub fn accept_mapping_with_mode(
        &mut self,
        mapping_id: MappingId,
        local_root: &[u8],
        mode: SyncMode,
        now_ms: i64,
    ) -> Result<MappingRecord> {
        validate_root(local_root)?;

        let tx = self.connection.transaction()?;
        let record = load(&tx, mapping_id)?.ok_or_else(|| StoreError::MappingNotFound {
            mapping_id: mapping_id.to_hex(),
        })?;

        if record.origin != MappingOrigin::Mirrored {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "只有对端创建的映射可以被接受".to_owned(),
            });
        }
        if record.accepted {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "映射已经接受".to_owned(),
            });
        }

        ensure_root_free(&tx, record.peer_device_id, local_root, Some(mapping_id))?;

        let grant_id = upsert_grant(&tx, record.peer_device_id, local_root, now_ms)?;
        tx.execute(
            "UPDATE mappings
                SET local_root = ?2, grant_id = ?3, default_mode = ?4, accepted = 1,
                    updated_at = ?5
              WHERE mapping_id = ?1",
            params![
                mapping_id.as_bytes().to_vec(),
                local_root,
                grant_id,
                mode as i64,
                now_ms,
            ],
        )?;
        tx.commit()?;

        self.mapping(mapping_id)?
            .ok_or_else(|| StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            })
    }

    /// 删除映射并撤销对应授权，同事务。
    pub fn delete_mapping(&mut self, mapping_id: MappingId, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        let record = load(&tx, mapping_id)?.ok_or_else(|| StoreError::MappingNotFound {
            mapping_id: mapping_id.to_hex(),
        })?;

        if let Some(grant_id) = record.grant_id {
            tx.execute(
                "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
                params![grant_id, now_ms],
            )?;
        }
        tx.execute(
            "DELETE FROM mappings WHERE mapping_id = ?1",
            [mapping_id.as_bytes().to_vec()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 撤销映射对应的本端授权，但保留映射行（对端列表将降级为 `GrantRevoked`）。
    pub fn revoke_mapping_grant(&mut self, mapping_id: MappingId, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        let record = load(&tx, mapping_id)?.ok_or_else(|| StoreError::MappingNotFound {
            mapping_id: mapping_id.to_hex(),
        })?;
        let Some(grant_id) = record.grant_id else {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "映射没有可撤销的授权".to_owned(),
            });
        };
        tx.execute(
            "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
            params![grant_id, now_ms],
        )?;
        tx.execute(
            "UPDATE mappings SET updated_at = ?2 WHERE mapping_id = ?1",
            params![mapping_id.as_bytes().to_vec(), now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 修改已接受映射的本机目录：换授权并清空旧目录的缓存与基线，同事务。
    ///
    /// 本机目录是本端私有字段，变更不涉及协议；但旧目录的哈希缓存与基线
    /// 只对旧目录成立，必须一起作废，否则下一次同步会拿旧基线判定新目录。
    /// 存在未恢复的回收站条目时拒绝变更，避免恢复时把旧目录内容写进新根。
    pub fn change_mapping_root(
        &mut self,
        mapping_id: MappingId,
        local_root: &[u8],
        now_ms: i64,
    ) -> Result<MappingRecord> {
        validate_root(local_root)?;

        let tx = self.connection.transaction()?;
        let record = load(&tx, mapping_id)?.ok_or_else(|| StoreError::MappingNotFound {
            mapping_id: mapping_id.to_hex(),
        })?;
        if !record.accepted {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "待接受的映射需要先选择目录，不能用修改目录代替接受".to_owned(),
            });
        }
        if record.grant_revoked {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "授权已撤销；请先删除映射再重新公开，不能通过修改目录恢复授权".to_owned(),
            });
        }

        ensure_root_free(&tx, record.peer_device_id, local_root, Some(mapping_id))?;

        let pending_trash: i64 = tx.query_row(
            "SELECT COUNT(*) FROM trash_index
              WHERE mapping_id = ?1 AND restored_at IS NULL",
            [mapping_id.as_bytes().to_vec()],
            |row| row.get(0),
        )?;
        if pending_trash > 0 {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: format!(
                    "该映射还有 {pending_trash} 条未恢复的回收站条目；请先在回收站恢复，或删除映射后重新公开"
                ),
            });
        }

        if let Some(old_grant) = record.grant_id {
            tx.execute(
                "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
                params![old_grant, now_ms],
            )?;
        }
        let grant_id = upsert_grant(&tx, record.peer_device_id, local_root, now_ms)?;
        tx.execute(
            "UPDATE mappings
                SET local_root = ?2, grant_id = ?3, generation = 0, manifest_digest = NULL,
                    updated_at = ?4
              WHERE mapping_id = ?1",
            params![mapping_id.as_bytes().to_vec(), local_root, grant_id, now_ms,],
        )?;
        tx.execute(
            "DELETE FROM hash_cache WHERE mapping_id = ?1",
            [mapping_id.as_bytes().to_vec()],
        )?;
        tx.execute(
            "DELETE FROM sync_state WHERE mapping_id = ?1",
            [mapping_id.as_bytes().to_vec()],
        )?;
        tx.commit()?;

        self.mapping(mapping_id)?
            .ok_or_else(|| StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            })
    }

    /// 取一条映射。
    pub fn mapping(&self, mapping_id: MappingId) -> Result<Option<MappingRecord>> {
        load(&self.connection, mapping_id)
    }

    /// 列出某对端相关的全部映射（本端创建 + 镜像）。
    pub fn mappings_for_peer(&self, peer: DeviceId) -> Result<Vec<MappingRecord>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {COLUMNS}
               FROM mappings m
               LEFT JOIN grants g ON g.grant_id = m.grant_id
              WHERE m.peer_device_id = ?1
              ORDER BY m.created_at ASC, m.mapping_id ASC"
        ))?;
        let rows = statement.query_map([peer.as_bytes().to_vec()], map_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 列出全部映射（CLI 展示用）。
    pub fn mappings(&self) -> Result<Vec<MappingRecord>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {COLUMNS}
               FROM mappings m
               LEFT JOIN grants g ON g.grant_id = m.grant_id
              ORDER BY m.created_at ASC, m.mapping_id ASC"
        ))?;
        let rows = statement.query_map([], map_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 应用一轮完整列表。整轮一个事务，失败回滚，不做部分增删。
    ///
    /// 规则见 `doc/Protocol.md`「映射发现与对账」：
    /// - 未知 `mapping_id` → 建待接受行；
    /// - 已知镜像 → 更新模式与对端代数 / 摘要、清零缺失计数；
    /// - 待接受行缺失 → 立即删除；
    /// - 已接受行缺失 → 计数 +1，连续两次才删除并撤销本端授权；
    /// - 列表中出现本端创建的行 → 协议错误，整轮作废。
    pub fn apply_listing(
        &mut self,
        peer: DeviceId,
        listing: &MappingsListing,
        now_ms: i64,
    ) -> Result<ListingChange> {
        if listing.mappings.len() > MAX_MAPPINGS {
            return Err(StoreError::InvalidListing {
                detail: format!(
                    "列表条目 {} 超过上限 {MAX_MAPPINGS}",
                    listing.mappings.len()
                ),
            });
        }

        let mut seen = HashSet::with_capacity(listing.mappings.len());
        for info in &listing.mappings {
            if !seen.insert(info.mapping_id) {
                return Err(StoreError::InvalidListing {
                    detail: format!("mapping_id {} 在列表中重复", info.mapping_id),
                });
            }
        }

        let tx = self.connection.transaction()?;
        ensure_device(&tx, peer)?;

        let mut change = ListingChange::default();
        for info in &listing.mappings {
            if matches!(info.state, localsync_proto::MappingState::GrantRevoked) {
                change.revoked += 1;
            }
            match load(&tx, info.mapping_id)? {
                None => {
                    tx.execute(
                        "INSERT INTO mappings (
                             mapping_id, peer_device_id, local_root, grant_id, share_id, name,
                             default_mode, generation, manifest_digest, peer_generation,
                             peer_digest, created_at, updated_at, origin, accepted, missing_listings
                         ) VALUES (?1, ?2, x'', NULL, NULL, ?3, 0, 0, NULL, ?4, ?5, ?6, ?6, 1, 0, 0)",
                        params![
                            info.mapping_id.as_bytes().to_vec(),
                            peer.as_bytes().to_vec(),
                            info.name.as_str(),
                            u64_to_i64(info.generation)?,
                            digest_to_blob(info.digest),
                            now_ms,
                        ],
                    )?;
                    change.added += 1;
                }
                Some(record) => {
                    if record.peer_device_id != peer || record.origin != MappingOrigin::Mirrored {
                        return Err(StoreError::InvalidListing {
                            detail: format!(
                                "列表包含不属于该对端或本端创建的映射 {}",
                                info.mapping_id
                            ),
                        });
                    }
                    tx.execute(
                        "UPDATE mappings
                            SET name = ?2,
                                peer_generation = ?3,
                                peer_digest = ?4,
                                missing_listings = 0,
                                updated_at = ?5
                          WHERE mapping_id = ?1",
                        params![
                            info.mapping_id.as_bytes().to_vec(),
                            info.name.as_str(),
                            u64_to_i64(info.generation)?,
                            digest_to_blob(info.digest),
                            now_ms,
                        ],
                    )?;
                    change.updated += 1;
                }
            }
        }

        // 收集缺失的镜像行后再改动，避免持有语句期间写同一张表。
        let missing: Vec<(Vec<u8>, bool, u32, Option<i64>)> = {
            let mut statement = tx.prepare(
                "SELECT mapping_id, accepted, missing_listings, grant_id
                   FROM mappings
                  WHERE peer_device_id = ?1 AND origin = 1",
            )?;
            statement
                .query_map([peer.as_bytes().to_vec()], |row| {
                    Ok((
                        row.get(0)?,
                        row.get::<_, i64>(1)? != 0,
                        row.get(2)?,
                        row.get(3)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };

        for (id_bytes, accepted, missing_count, grant_id) in missing {
            let id = MappingId::try_from(id_bytes.as_slice())?;
            if seen.contains(&id) {
                continue;
            }

            if !accepted {
                tx.execute(
                    "DELETE FROM mappings WHERE mapping_id = ?1",
                    [id.as_bytes().to_vec()],
                )?;
                change.deleted += 1;
                continue;
            }

            let next = missing_count.saturating_add(1);
            if next >= 2 {
                if let Some(grant_id) = grant_id {
                    tx.execute(
                        "UPDATE grants
                            SET revoked_at = COALESCE(revoked_at, ?2)
                          WHERE grant_id = ?1",
                        params![grant_id, now_ms],
                    )?;
                }
                tx.execute(
                    "DELETE FROM mappings WHERE mapping_id = ?1",
                    [id.as_bytes().to_vec()],
                )?;
                change.deleted += 1;
            } else {
                tx.execute(
                    "UPDATE mappings SET missing_listings = ?2, updated_at = ?3 WHERE mapping_id = ?1",
                    params![id.as_bytes().to_vec(), next, now_ms],
                )?;
            }
        }

        change.pending_total = tx.query_row(
            "SELECT COUNT(*) FROM mappings
              WHERE peer_device_id = ?1 AND origin = 1 AND accepted = 0",
            [peer.as_bytes().to_vec()],
            |row| row.get::<_, i64>(0),
        )? as usize;

        tx.commit()?;
        Ok(change)
    }

    /// 更新本机目录的代数与清单摘要。
    ///
    /// 规格 `doc/Database.md` 第三节「代数推进」：`generation + 1` 与
    /// `manifest_digest` 更新同事务。这里是单条 UPDATE，本身即一个事务。
    pub fn set_local_manifest(
        &mut self,
        mapping_id: MappingId,
        generation: u64,
        digest: Digest,
        now_ms: i64,
    ) -> Result<()> {
        let changed = self.connection.execute(
            "UPDATE mappings
                SET generation = ?2, manifest_digest = ?3, updated_at = ?4
              WHERE mapping_id = ?1",
            params![
                mapping_id.as_bytes().to_vec(),
                u64_to_i64(generation)?,
                digest.as_bytes().to_vec(),
                now_ms,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            });
        }
        Ok(())
    }

    /// 记录对端最近一次清单的代数与摘要（供下次 `ManifestOpen` 跳过交换）。
    pub fn set_peer_manifest(
        &mut self,
        mapping_id: MappingId,
        generation: u64,
        digest: Digest,
        now_ms: i64,
    ) -> Result<()> {
        let changed = self.connection.execute(
            "UPDATE mappings
                SET peer_generation = ?2, peer_digest = ?3, updated_at = ?4
              WHERE mapping_id = ?1",
            params![
                mapping_id.as_bytes().to_vec(),
                u64_to_i64(generation)?,
                digest.as_bytes().to_vec(),
                now_ms,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            });
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 本地共享项目
    // ------------------------------------------------------------------

    /// 列出本地共享项目。
    pub fn shares(&self) -> Result<Vec<ShareRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT share_id, root_path, name, paused, created_at, updated_at
               FROM shares ORDER BY created_at ASC, share_id ASC",
        )?;
        let rows = statement.query_map([], map_share_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 取一个共享项目。
    pub fn share(&self, share_id: i64) -> Result<Option<ShareRecord>> {
        load_share(&self.connection, share_id)
    }

    /// 映射所属的共享项目；镜像映射返回 `None`。
    pub fn share_id_for_mapping(&self, mapping_id: MappingId) -> Result<Option<i64>> {
        let share_id: Option<Option<i64>> = self
            .connection
            .query_row(
                "SELECT share_id FROM mappings WHERE mapping_id = ?1",
                [mapping_id.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()?;
        match share_id {
            None => Err(StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            }),
            Some(value) => Ok(value),
        }
    }

    /// 一个共享项目物化出的映射 ID。
    pub fn mapping_ids_for_share(&self, share_id: i64) -> Result<Vec<MappingId>> {
        let mut statement = self.connection.prepare(
            "SELECT mapping_id FROM mappings WHERE share_id = ?1 ORDER BY mapping_id ASC",
        )?;
        let rows = statement.query_map([share_id], |row| {
            let bytes: Vec<u8> = row.get(0)?;
            MappingId::try_from(bytes.as_slice())
                .map_err(|error| row_error("mapping_id", error.to_string()))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 创建本地共享项目，并在同一事务内为给定设备物化映射。
    pub fn create_share(
        &mut self,
        root_path: &[u8],
        name: &str,
        mappings: &[(DeviceId, MappingId)],
        now_ms: i64,
    ) -> Result<ShareRecord> {
        validate_root(root_path)?;
        validate_share_name(name)?;

        let tx = self.connection.transaction()?;
        let share_id = insert_share(&tx, root_path, name, now_ms)?;
        for (peer, mapping_id) in mappings {
            insert_share_mapping(
                &tx,
                NewShareMapping {
                    share_id,
                    root_path,
                    name,
                    mode: SyncMode::Loose,
                    peer: *peer,
                    mapping_id: *mapping_id,
                    now_ms,
                },
            )?;
        }
        tx.commit()?;

        self.share(share_id)?
            .ok_or(StoreError::ShareNotFound { share_id })
    }

    /// 为一个新配对设备物化共享映射；调用方负责先确认缺失。
    pub fn add_share_mapping(
        &mut self,
        share_id: i64,
        peer: DeviceId,
        mapping_id: MappingId,
        now_ms: i64,
    ) -> Result<MappingRecord> {
        let tx = self.connection.transaction()?;
        let share = load_share(&tx, share_id)?.ok_or(StoreError::ShareNotFound { share_id })?;
        if share.paused {
            return Err(StoreError::InvalidShareField {
                field: "paused",
                detail: "已暂停的共享项目不能新增映射".to_owned(),
            });
        }
        insert_share_mapping(
            &tx,
            NewShareMapping {
                share_id,
                root_path: &share.root_path,
                name: &share.name,
                mode: SyncMode::Loose,
                peer,
                mapping_id,
                now_ms,
            },
        )?;
        tx.commit()?;

        self.mapping(mapping_id)?
            .ok_or_else(|| StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            })
    }

    /// 修改共享项目的本机目录：同步所有物化映射并清空旧缓存与基线。
    pub fn change_share_root(
        &mut self,
        share_id: i64,
        root_path: &[u8],
        now_ms: i64,
    ) -> Result<ShareRecord> {
        let name = self
            .share(share_id)?
            .ok_or(StoreError::ShareNotFound { share_id })?
            .name;
        self.update_share(share_id, root_path, &name, now_ms)
    }

    /// 修改共享项目的路径与展示名；路径变化时同步所有物化映射。
    pub fn update_share(
        &mut self,
        share_id: i64,
        root_path: &[u8],
        name: &str,
        now_ms: i64,
    ) -> Result<ShareRecord> {
        validate_root(root_path)?;
        validate_share_name(name)?;

        let tx = self.connection.transaction()?;
        let share = load_share(&tx, share_id)?.ok_or(StoreError::ShareNotFound { share_id })?;
        if share.paused {
            return Err(StoreError::InvalidShareField {
                field: "paused",
                detail: "共享已暂停；不能通过修改目录恢复授权".to_owned(),
            });
        }

        let root_changed = share.root_path != root_path;
        if root_changed {
            let pending_trash: i64 = tx.query_row(
                "SELECT COUNT(*) FROM trash_index t
                   JOIN mappings m ON m.mapping_id = t.mapping_id
                  WHERE m.share_id = ?1 AND t.restored_at IS NULL",
                [share_id],
                |row| row.get(0),
            )?;
            if pending_trash > 0 {
                return Err(StoreError::InvalidShareField {
                    field: "root_path",
                    detail: format!(
                        "该共享目录还有 {pending_trash} 条未恢复的回收站条目；请先恢复或停止共享"
                    ),
                });
            }

            let mappings: Vec<(Vec<u8>, Vec<u8>, Option<i64>)> = {
                let mut statement = tx.prepare(
                    "SELECT mapping_id, peer_device_id, grant_id FROM mappings WHERE share_id = ?1",
                )?;
                statement
                    .query_map([share_id], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };

            for (mapping_bytes, peer_bytes, old_grant) in &mappings {
                let mapping_id = MappingId::try_from(mapping_bytes.as_slice())
                    .map_err(|error| row_error("mapping_id", error.to_string()))?;
                let peer = DeviceId::try_from(peer_bytes.as_slice())
                    .map_err(|error| row_error("peer_device_id", error.to_string()))?;
                ensure_root_free(&tx, peer, root_path, Some(mapping_id))?;
                if let Some(old_grant) = old_grant {
                    tx.execute(
                        "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
                        params![old_grant, now_ms],
                    )?;
                }
                let grant_id = upsert_grant(&tx, peer, root_path, now_ms)?;
                tx.execute(
                    "UPDATE mappings
                        SET local_root = ?2, grant_id = ?3, generation = 0,
                            manifest_digest = NULL, updated_at = ?4
                      WHERE mapping_id = ?1",
                    params![mapping_bytes, root_path, grant_id, now_ms],
                )?;
                tx.execute(
                    "DELETE FROM hash_cache WHERE mapping_id = ?1",
                    [mapping_bytes.clone()],
                )?;
                tx.execute(
                    "DELETE FROM sync_state WHERE mapping_id = ?1",
                    [mapping_bytes.clone()],
                )?;
            }
        }

        tx.execute(
            "UPDATE shares SET root_path = ?2, name = ?3, updated_at = ?4 WHERE share_id = ?1",
            params![share_id, root_path, name, now_ms],
        )?;
        tx.execute(
            "UPDATE mappings SET name = ?2, updated_at = ?3 WHERE share_id = ?1",
            params![share_id, name, now_ms],
        )?;
        tx.commit()?;

        self.share(share_id)?
            .ok_or(StoreError::ShareNotFound { share_id })
    }

    /// 删除共享项目；级联删除映射与缓存，并撤销各对端授权。
    pub fn delete_share(&mut self, share_id: i64, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        load_share(&tx, share_id)?.ok_or(StoreError::ShareNotFound { share_id })?;

        let mut statement = tx.prepare(
            "SELECT grant_id FROM mappings WHERE share_id = ?1 AND grant_id IS NOT NULL",
        )?;
        let grants = statement
            .query_map([share_id], |row| row.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        for grant_id in grants {
            tx.execute(
                "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
                params![grant_id, now_ms],
            )?;
        }
        tx.execute("DELETE FROM shares WHERE share_id = ?1", [share_id])?;
        tx.commit()?;
        Ok(())
    }

    /// 暂停共享：撤销所有物化映射的授权，保留行供对端看到降级状态。
    pub fn revoke_share(&mut self, share_id: i64, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        load_share(&tx, share_id)?.ok_or(StoreError::ShareNotFound { share_id })?;

        tx.execute(
            "UPDATE shares SET paused = 1, updated_at = ?2 WHERE share_id = ?1",
            params![share_id, now_ms],
        )?;
        let mut statement = tx.prepare(
            "SELECT grant_id FROM mappings WHERE share_id = ?1 AND grant_id IS NOT NULL",
        )?;
        let grants = statement
            .query_map([share_id], |row| row.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        for grant_id in grants {
            tx.execute(
                "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
                params![grant_id, now_ms],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn validate_root(local_root: &[u8]) -> Result<()> {
    if local_root.is_empty() {
        return Err(StoreError::InvalidMappingField {
            field: "local_root",
            detail: "已接受映射的本地目录不能为空".to_owned(),
        });
    }
    Ok(())
}

fn validate_share_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(StoreError::InvalidShareField {
            field: "name",
            detail: "共享目录名不能为空".to_owned(),
        });
    }
    if name.len() > MAX_SHARE_NAME_BYTES {
        return Err(StoreError::InvalidShareField {
            field: "name",
            detail: format!("长度 {} > {MAX_SHARE_NAME_BYTES}", name.len()),
        });
    }
    if name.chars().any(char::is_control) {
        return Err(StoreError::InvalidShareField {
            field: "name",
            detail: "共享目录名含控制字符".to_owned(),
        });
    }
    Ok(())
}

fn ensure_share_for_root(
    connection: &Connection,
    root_path: &[u8],
    name: &str,
    now_ms: i64,
) -> Result<(i64, String)> {
    if let Some(share) = load_share_by_root(connection, root_path)? {
        return Ok((share.share_id, share.name));
    }
    let share_id = insert_share(connection, root_path, name, now_ms)?;
    Ok((share_id, name.to_owned()))
}

fn insert_share(connection: &Connection, root_path: &[u8], name: &str, now_ms: i64) -> Result<i64> {
    connection.execute(
        "INSERT INTO shares (root_path, name, default_mode, paused, created_at, updated_at)
         VALUES (?1, ?2, 0, 0, ?3, ?3)",
        params![root_path, name, now_ms],
    )?;
    Ok(connection.last_insert_rowid())
}

struct NewShareMapping<'a> {
    share_id: i64,
    root_path: &'a [u8],
    name: &'a str,
    mode: SyncMode,
    peer: DeviceId,
    mapping_id: MappingId,
    now_ms: i64,
}

fn insert_share_mapping(connection: &Connection, mapping: NewShareMapping<'_>) -> Result<()> {
    let NewShareMapping {
        share_id,
        root_path,
        name,
        mode,
        peer,
        mapping_id,
        now_ms,
    } = mapping;
    ensure_device(connection, peer)?;
    if mapping_exists(connection, mapping_id)? {
        return Err(StoreError::MappingExists {
            mapping_id: mapping_id.to_hex(),
        });
    }
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM mappings WHERE peer_device_id = ?1 AND origin = 0",
        [peer.as_bytes().to_vec()],
        |row| row.get(0),
    )?;
    if count as usize >= MAX_MAPPINGS {
        return Err(StoreError::TooManyMappings {
            peer_device_id: peer.to_hex(),
            max: MAX_MAPPINGS,
        });
    }
    ensure_root_free(connection, peer, root_path, Some(mapping_id))?;
    let grant_id = upsert_grant(connection, peer, root_path, now_ms)?;
    connection.execute(
        "INSERT INTO mappings (
             mapping_id, peer_device_id, local_root, grant_id, share_id, name, default_mode,
             generation, manifest_digest, peer_generation, peer_digest,
             created_at, updated_at, origin, accepted, missing_listings
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, NULL, 0, NULL, ?8, ?8, 0, 1, 0)",
        params![
            mapping_id.as_bytes().to_vec(),
            peer.as_bytes().to_vec(),
            root_path,
            grant_id,
            share_id,
            name,
            mode as i64,
            now_ms,
        ],
    )?;
    Ok(())
}

fn load_share(connection: &Connection, share_id: i64) -> Result<Option<ShareRecord>> {
    let record = connection
        .query_row(
            "SELECT share_id, root_path, name, paused, created_at, updated_at
               FROM shares WHERE share_id = ?1",
            [share_id],
            map_share_row,
        )
        .optional()?;
    Ok(record)
}

fn load_share_by_root(connection: &Connection, root_path: &[u8]) -> Result<Option<ShareRecord>> {
    let record = connection
        .query_row(
            "SELECT share_id, root_path, name, paused, created_at, updated_at
               FROM shares WHERE root_path = ?1",
            [root_path],
            map_share_row,
        )
        .optional()?;
    Ok(record)
}

fn map_share_row(row: &Row<'_>) -> rusqlite::Result<ShareRecord> {
    let share_id: i64 = row.get(0)?;
    let paused: i64 = row.get(3)?;
    let paused = match paused {
        0 => false,
        1 => true,
        other => return Err(row_error("paused", format!("未知取值 {other}"))),
    };
    Ok(ShareRecord {
        share_id,
        root_path: row.get(1)?,
        name: row.get(2)?,
        paused,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn sync_mode_from_i64(value: i64) -> rusqlite::Result<SyncMode> {
    match value {
        0 => Ok(SyncMode::Loose),
        1 => Ok(SyncMode::Strict),
        other => Err(row_error("default_mode", format!("未知取值 {other}"))),
    }
}

fn ensure_device(connection: &Connection, peer: DeviceId) -> Result<()> {
    let exists: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM devices WHERE device_id = ?1",
            [peer.as_bytes().to_vec()],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(StoreError::UnknownDevice {
            device_id: peer.to_hex(),
        });
    }
    Ok(())
}

fn mapping_exists(connection: &Connection, mapping_id: MappingId) -> Result<bool> {
    let exists: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM mappings WHERE mapping_id = ?1",
            [mapping_id.as_bytes().to_vec()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn ensure_root_free(
    connection: &Connection,
    peer: DeviceId,
    local_root: &[u8],
    except: Option<MappingId>,
) -> Result<()> {
    let conflict: Option<Vec<u8>> = connection
        .query_row(
            "SELECT mapping_id FROM mappings
              WHERE peer_device_id = ?1 AND local_root = ?2 AND mapping_id <> ?3
              LIMIT 1",
            params![
                peer.as_bytes().to_vec(),
                local_root,
                except.map(|id| id.as_bytes().to_vec()).unwrap_or_default(),
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(bytes) = conflict {
        return Err(StoreError::MappingRootConflict {
            mapping_id: MappingId::try_from(bytes.as_slice())
                .map(|id| id.to_hex())
                .unwrap_or_else(|_| "<损坏>".to_owned()),
        });
    }
    Ok(())
}

fn upsert_grant(connection: &Connection, peer: DeviceId, root: &[u8], now_ms: i64) -> Result<i64> {
    let existing: Option<i64> = connection
        .query_row(
            "SELECT grant_id FROM grants WHERE peer_device_id = ?1 AND root_path = ?2",
            params![peer.as_bytes().to_vec(), root],
            |row| row.get(0),
        )
        .optional()?;

    match existing {
        Some(grant_id) => {
            connection.execute(
                "UPDATE grants SET revoked_at = NULL WHERE grant_id = ?1",
                [grant_id],
            )?;
            Ok(grant_id)
        }
        None => {
            connection.execute(
                "INSERT INTO grants (peer_device_id, root_path, created_at)
                 VALUES (?1, ?2, ?3)",
                params![peer.as_bytes().to_vec(), root, now_ms],
            )?;
            Ok(connection.last_insert_rowid())
        }
    }
}

fn load(connection: &Connection, mapping_id: MappingId) -> Result<Option<MappingRecord>> {
    let record = connection
        .query_row(
            &format!(
                "SELECT {COLUMNS}
                   FROM mappings m
                   LEFT JOIN grants g ON g.grant_id = m.grant_id
                  WHERE m.mapping_id = ?1"
            ),
            [mapping_id.as_bytes().to_vec()],
            map_row,
        )
        .optional()?;
    Ok(record)
}

fn map_row(row: &Row<'_>) -> rusqlite::Result<MappingRecord> {
    let mapping_id = mapping_id_from_column(row, 0, "mapping_id")?;
    let peer_device_id = device_id_from_column(row, 1, "peer_device_id")?;

    let origin_raw: i64 = row.get(11)?;
    let origin = match origin_raw {
        0 => MappingOrigin::Created,
        1 => MappingOrigin::Mirrored,
        other => return Err(row_error("origin", format!("未知取值 {other}"))),
    };

    let mode_raw: i64 = row.get(4)?;
    let default_mode = sync_mode_from_i64(mode_raw)?;

    let accepted_raw: i64 = row.get(12)?;
    let accepted = match accepted_raw {
        0 => false,
        1 => true,
        other => return Err(row_error("accepted", format!("未知取值 {other}"))),
    };

    let generation: i64 = row.get(5)?;
    let peer_generation: i64 = row.get(7)?;
    let missing_listings: i64 = row.get(13)?;

    let grant_id: Option<i64> = row.get(3)?;
    let revoked_at: Option<i64> = row.get(14)?;
    let share_id: Option<i64> = row.get(15)?;
    let name: String = row.get(16)?;

    Ok(MappingRecord {
        mapping_id,
        peer_device_id,
        local_root: row.get(2)?,
        grant_id,
        share_id,
        name,
        default_mode,
        generation: i64_to_u64(generation, "generation")?,
        manifest_digest: digest_from_column(row, 6, "manifest_digest")?,
        peer_generation: i64_to_u64(peer_generation, "peer_generation")?,
        peer_digest: digest_from_column(row, 8, "peer_digest")?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        origin,
        accepted,
        missing_listings: u32::try_from(missing_listings)
            .map_err(|_| row_error("missing_listings", "超出 u32"))?,
        grant_revoked: accepted && (grant_id.is_none() || revoked_at.is_some()),
    })
}

fn mapping_id_from_column(
    row: &Row<'_>,
    column: usize,
    name: &'static str,
) -> rusqlite::Result<MappingId> {
    let bytes: Vec<u8> = row.get(column)?;
    MappingId::try_from(bytes.as_slice()).map_err(|error| row_error(name, error.to_string()))
}

fn device_id_from_column(
    row: &Row<'_>,
    column: usize,
    name: &'static str,
) -> rusqlite::Result<DeviceId> {
    let bytes: Vec<u8> = row.get(column)?;
    DeviceId::try_from(bytes.as_slice()).map_err(|error| row_error(name, error.to_string()))
}

fn digest_from_column(
    row: &Row<'_>,
    column: usize,
    name: &'static str,
) -> rusqlite::Result<Option<Digest>> {
    let bytes: Option<Vec<u8>> = row.get(column)?;
    match bytes {
        None => Ok(None),
        Some(bytes) => Digest::try_from(bytes.as_slice())
            .map(Some)
            .map_err(|error| row_error(name, error.to_string())),
    }
}

fn digest_to_blob(digest: Option<Digest>) -> Option<Vec<u8>> {
    digest.map(|value| value.as_bytes().to_vec())
}

fn u64_to_i64(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| StoreError::InvalidMappingField {
        field: "generation",
        detail: "超出 SQLite INTEGER 范围".to_owned(),
    })
}

fn i64_to_u64(value: i64, field: &'static str) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| row_error(field, "不能为负数"))
}

fn row_error(column: &'static str, detail: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        Type::Null,
        Box::new(RowError {
            column,
            detail: detail.into(),
        }),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("列 {column} 损坏：{detail}")]
struct RowError {
    column: &'static str,
    detail: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{MappingState, MappingsListing};
    use rusqlite::OptionalExtension;

    use crate::{NewDevice, TrustState};

    fn store() -> Store {
        Store::open_in_memory().unwrap()
    }

    fn device(seed: u8) -> DeviceId {
        DeviceId::from_bytes([seed; 32])
    }

    fn mapping(seed: u8) -> MappingId {
        MappingId::from_bytes([seed; 16])
    }

    fn add_device(store: &mut Store, id: DeviceId) {
        store
            .upsert_device(&NewDevice {
                device_id: id,
                public_key: vec![seed_byte(id); 44],
                display_name: format!("peer-{}", id.short()),
                trust_state: TrustState::Trusted,
                now_ms: 0,
            })
            .unwrap();
    }

    fn seed_byte(id: DeviceId) -> u8 {
        id.as_bytes()[0]
    }

    fn info(id: MappingId, name: &str) -> localsync_proto::MappingInfo {
        localsync_proto::MappingInfo {
            mapping_id: id,
            name: localsync_proto::ShareName::new(name).unwrap(),
            generation: 3,
            digest: Some(Digest::from_bytes([7; 32])),
            state: MappingState::Active,
        }
    }

    fn listing(entries: Vec<localsync_proto::MappingInfo>) -> MappingsListing {
        MappingsListing { mappings: entries }
    }

    #[test]
    fn create_mapping_creates_grant_and_is_listed() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        let record = store
            .create_mapping(id, peer, b"/a", SyncMode::Strict, 10)
            .unwrap();

        assert_eq!(record.mapping_id, id);
        assert_eq!(record.peer_device_id, peer);
        assert!(record.is_created());
        assert!(record.accepted);
        assert!(record.grant_id.is_some());
        assert!(!record.grant_revoked);
        assert_eq!(record.default_mode, SyncMode::Strict);
        assert_eq!(record.local_root, b"/a");

        let all = store.mappings_for_peer(peer).unwrap();
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn same_root_maps_all_peers_to_one_share() {
        let mut store = store();
        let first = device(2);
        let second = device(3);
        add_device(&mut store, first);
        add_device(&mut store, second);

        let a = store
            .create_mapping(mapping(1), first, b"/shared", SyncMode::Loose, 10)
            .unwrap();
        let b = store
            .create_mapping(mapping(2), second, b"/shared", SyncMode::Strict, 11)
            .unwrap();

        let shares = store.shares().unwrap();
        assert_eq!(shares.len(), 1, "同一目录只建立一个本地共享项");
        assert_eq!(a.share_id, b.share_id);
        assert_eq!(shares[0].name, "共享目录");
    }

    #[test]
    fn share_root_change_revoke_and_delete_reach_all_mappings() {
        let mut store = store();
        let first = device(2);
        let second = device(3);
        add_device(&mut store, first);
        add_device(&mut store, second);

        let a = mapping(1);
        let b = mapping(2);
        let share = store
            .create_share(b"/shared", "共享目录", &[(first, a), (second, b)], 10)
            .unwrap();
        assert_eq!(
            store.mapping_ids_for_share(share.share_id).unwrap().len(),
            2
        );

        for id in [a, b] {
            store
                .connection
                .execute(
                    "INSERT INTO hash_cache (mapping_id, path_key, size, mtime_ns, hash, hashed_at)
                     VALUES (?1, ?2, 1, 0, ?3, 0)",
                    params![id.as_bytes().to_vec(), b"a.txt".to_vec(), vec![7_u8; 32]],
                )
                .unwrap();
            store
                .connection
                .execute(
                    "INSERT INTO sync_state (mapping_id, path_key, size, mtime_ns, hash, synced_at)
                     VALUES (?1, ?2, 1, 0, ?3, 0)",
                    params![id.as_bytes().to_vec(), b"a.txt".to_vec(), vec![7_u8; 32]],
                )
                .unwrap();
        }

        let changed = store
            .update_share(share.share_id, b"/shared-new", "新名称", 20)
            .unwrap();
        assert_eq!(changed.root_path, b"/shared-new");
        assert_eq!(changed.name, "新名称");
        for id in [a, b] {
            let record = store.mapping(id).unwrap().unwrap();
            assert_eq!(record.local_root, b"/shared-new");
            assert_eq!(record.name, "新名称");
            let cache: i64 = store
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM hash_cache WHERE mapping_id = ?1",
                    [id.as_bytes().to_vec()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(cache, 0);
            let baseline: i64 = store
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM sync_state WHERE mapping_id = ?1",
                    [id.as_bytes().to_vec()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(baseline, 0);
        }

        store.revoke_share(share.share_id, 30).unwrap();
        assert!(store.share(share.share_id).unwrap().unwrap().paused);
        for id in [a, b] {
            assert!(store.mapping(id).unwrap().unwrap().grant_revoked);
        }
        assert!(
            store
                .change_share_root(share.share_id, b"/blocked", 31)
                .is_err(),
            "暂停后不得靠改目录恢复授权"
        );

        store.delete_share(share.share_id, 40).unwrap();
        assert!(store.shares().unwrap().is_empty());
        assert!(store.mappings().unwrap().is_empty());
    }

    #[test]
    fn accept_mapping_creates_reverse_grant() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        store
            .apply_listing(peer, &listing(vec![info(id, "docs")]), 10)
            .unwrap();

        let pending = store.mapping(id).unwrap().unwrap();
        assert!(pending.is_pending());
        assert!(pending.local_root.is_empty());
        assert!(pending.grant_id.is_none());

        let accepted = store.accept_mapping(id, b"/b", 11).unwrap();
        assert!(accepted.accepted);
        assert_eq!(accepted.local_root, b"/b");
        assert!(accepted.grant_id.is_some());
        assert_eq!(accepted.default_mode, SyncMode::Loose);
    }

    #[test]
    fn changing_local_root_revokes_old_grant_and_clears_caches() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        store
            .create_mapping(id, peer, b"/a", SyncMode::Loose, 10)
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO hash_cache (mapping_id, path_key, size, mtime_ns, hash, hashed_at)
                 VALUES (?1, ?2, 1, 0, ?3, 0)",
                params![id.as_bytes().to_vec(), b"a.txt".to_vec(), vec![7_u8; 32]],
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO sync_state (mapping_id, path_key, size, mtime_ns, hash, synced_at)
                 VALUES (?1, ?2, 1, 0, ?3, 0)",
                params![id.as_bytes().to_vec(), b"a.txt".to_vec(), vec![7_u8; 32]],
            )
            .unwrap();

        let record = store.change_mapping_root(id, b"/new", 20).unwrap();
        assert_eq!(record.local_root, b"/new");
        assert_eq!(record.generation, 0);
        assert!(record.manifest_digest.is_none());
        assert!(record.grant_id.is_some());
        assert!(!record.grant_revoked);

        let caches: i64 = store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM hash_cache WHERE mapping_id = ?1",
                [id.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(caches, 0, "旧目录的哈希缓存必须清空");
        let baselines: i64 = store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sync_state WHERE mapping_id = ?1",
                [id.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(baselines, 0, "旧目录的基线必须清空");

        let old_grant_revoked: Option<i64> = store
            .connection
            .query_row(
                "SELECT revoked_at FROM grants WHERE peer_device_id = ?1 AND root_path = ?2",
                params![peer.as_bytes().to_vec(), b"/a".to_vec()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(old_grant_revoked.is_some(), "旧目录的授权必须撤销");
    }

    #[test]
    fn changing_root_is_rejected_for_pending_or_conflicting_mapping() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        store
            .apply_listing(peer, &listing(vec![info(id, "docs")]), 10)
            .unwrap();
        assert!(
            store.change_mapping_root(id, b"/b", 11).is_err(),
            "待接受映射必须先接受"
        );
        store.accept_mapping(id, b"/b", 12).unwrap();
        store.revoke_mapping_grant(id, 13).unwrap();
        assert!(
            store.change_mapping_root(id, b"/c", 14).is_err(),
            "已撤销授权不能通过修改目录静默恢复"
        );

        let other = mapping(2);
        store
            .create_mapping(other, peer, b"/other", SyncMode::Loose, 13)
            .unwrap();
        assert!(
            store.change_mapping_root(id, b"/other", 14).is_err(),
            "同一对端的本机目录不能重复"
        );
    }

    #[test]
    fn pending_listing_row_is_deleted_immediately_when_missing() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        store
            .apply_listing(peer, &listing(vec![info(id, "docs")]), 10)
            .unwrap();
        assert!(store.mapping(id).unwrap().is_some());

        let change = store.apply_listing(peer, &listing(Vec::new()), 11).unwrap();
        assert_eq!(change.deleted, 1);
        assert!(store.mapping(id).unwrap().is_none());
    }

    #[test]
    fn pending_mirror_is_not_reported_as_revoked() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        store
            .apply_listing(peer, &listing(vec![info(id, "docs")]), 10)
            .unwrap();
        let record = store.mapping(id).unwrap().unwrap();
        assert!(!record.accepted, "列表下发的镜像映射默认待接受");
        assert!(
            !record.grant_revoked,
            "待接受映射尚未建立授权，不得标记为已撤销"
        );

        store.accept_mapping(id, b"/b", 11).unwrap();
        let record = store.mapping(id).unwrap().unwrap();
        assert!(record.accepted);
        assert!(!record.grant_revoked);

        store.revoke_mapping_grant(id, 12).unwrap();
        assert!(store.mapping(id).unwrap().unwrap().grant_revoked);
    }

    #[test]
    fn accepted_mirror_survives_one_miss_and_is_deleted_on_second() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        store
            .apply_listing(peer, &listing(vec![info(id, "docs")]), 10)
            .unwrap();
        store.accept_mapping(id, b"/b", 11).unwrap();

        let change = store.apply_listing(peer, &listing(Vec::new()), 12).unwrap();
        assert_eq!(change.deleted, 0);
        let record = store.mapping(id).unwrap().unwrap();
        assert_eq!(record.missing_listings, 1);

        let change = store.apply_listing(peer, &listing(Vec::new()), 13).unwrap();
        assert_eq!(change.deleted, 1);
        assert!(store.mapping(id).unwrap().is_none());

        let revoked: Option<i64> = store
            .connection
            .query_row(
                "SELECT revoked_at FROM grants WHERE peer_device_id = ?1",
                [peer.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
            .flatten();
        assert!(revoked.is_some(), "删除镜像必须撤销本端授权");
    }

    #[test]
    fn reappearing_listing_resets_missing_counter() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        let entries = vec![info(id, "docs")];
        store
            .apply_listing(peer, &listing(entries.clone()), 10)
            .unwrap();
        store.accept_mapping(id, b"/b", 11).unwrap();
        store.apply_listing(peer, &listing(Vec::new()), 12).unwrap();
        assert_eq!(store.mapping(id).unwrap().unwrap().missing_listings, 1);

        store.apply_listing(peer, &listing(entries), 13).unwrap();
        let record = store.mapping(id).unwrap().unwrap();
        assert_eq!(record.missing_listings, 0);
        assert!(record.accepted);
    }

    #[test]
    fn delete_mapping_revokes_grant() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        store
            .create_mapping(id, peer, b"/a", SyncMode::Loose, 10)
            .unwrap();
        store.delete_mapping(id, 11).unwrap();

        assert!(store.mapping(id).unwrap().is_none());
        let revoked_at: Option<i64> = store
            .connection
            .query_row(
                "SELECT revoked_at FROM grants WHERE peer_device_id = ?1",
                [peer.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
            .flatten();
        assert!(revoked_at.is_some());
    }

    #[test]
    fn listing_containing_local_mapping_rolls_back_whole_round() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let local = mapping(1);
        store
            .create_mapping(local, peer, b"/a", SyncMode::Loose, 10)
            .unwrap();

        let fresh = mapping(2);
        let bad = listing(vec![info(fresh, "docs"), info(local, "docs")]);
        assert!(matches!(
            store.apply_listing(peer, &bad, 11),
            Err(StoreError::InvalidListing { .. })
        ));
        assert!(store.mapping(fresh).unwrap().is_none(), "整轮必须回滚");
    }

    #[test]
    fn duplicate_root_is_rejected() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        store
            .create_mapping(mapping(1), peer, b"/a", SyncMode::Loose, 10)
            .unwrap();
        assert!(matches!(
            store.create_mapping(mapping(2), peer, b"/a", SyncMode::Loose, 11),
            Err(StoreError::MappingRootConflict { .. })
        ));
    }

    #[test]
    fn stage_keeps_folded_path_collisions_as_two_rows() {
        use localsync_proto::{ManifestEntry, PathBytes};

        let mut stage = crate::ManifestStage::new().unwrap();
        let first = ManifestEntry::file(
            PathBytes::from_utf8("A.txt").unwrap(),
            1,
            0,
            Digest::from_bytes([1; 32]),
        );
        let second = ManifestEntry::file(
            PathBytes::from_utf8("a.txt").unwrap(),
            2,
            0,
            Digest::from_bytes([2; 32]),
        );
        stage.insert_chunk(0, &[first, second]).unwrap();
        assert_eq!(stage.entry_count().unwrap(), 2);
        assert_eq!(stage.total_file_bytes().unwrap(), 3);
        stage.clear().unwrap();
        assert_eq!(stage.entry_count().unwrap(), 0);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod revoke_tests {
    use super::*;
    use crate::{NewDevice, TrustState};

    #[test]
    fn revoke_keeps_mapping_and_marks_grant() {
        let mut store = Store::open_in_memory().unwrap();
        let peer = DeviceId::from_bytes([2; 32]);
        store
            .upsert_device(&NewDevice {
                device_id: peer,
                public_key: vec![2; 44],
                display_name: "peer".to_owned(),
                trust_state: TrustState::Trusted,
                now_ms: 0,
            })
            .unwrap();

        let id = MappingId::from_bytes([1; 16]);
        store
            .create_mapping(id, peer, b"/a", SyncMode::Loose, 10)
            .unwrap();
        store.revoke_mapping_grant(id, 11).unwrap();

        let record = store.mapping(id).unwrap().unwrap();
        assert!(record.grant_revoked);
        assert!(record.accepted);
    }
}
