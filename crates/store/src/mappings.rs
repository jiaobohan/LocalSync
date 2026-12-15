//! 目录、目录关系与读授权。
//!
//! 模型（v5）：
//! - `directories` 是唯一目录实体：本地目录有 `local_path`，远端共享目录用
//!   `(peer_device_id, mapping_id)` 标识；两者都带扫描 / 对端代数与摘要；
//! - `mappings` 是目录关系：`source_directory_id → target_directory_id`；
//!   本端创建的关系源是本机目录，镜像关系的目标才是本机目录；
//! - 授权按关系一条（`grants.directory_id` 可随目录删除置空，保留审计）；
//! - 基线（`sync_state`）按关系，哈希缓存与回收站按目录。
//!
//! 本模块只做持久化与事务边界，不判定同步方向、不执行扫描。

use std::collections::HashSet;

use localsync_proto::{
    DeviceId, Digest, MAX_MAPPINGS, MAX_SHARE_NAME_BYTES, MappingId, MappingsListing, SyncMode,
};
use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};

use crate::{Result, Store, StoreError};

/// 关系来源：本端创建 / 从对端学到的镜像。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingOrigin {
    /// 本端创建：源是本机目录，目标是远端目录。
    Created = 0,
    /// 对端创建：源是远端目录，目标是本机目录（选择目录前为空）。
    Mirrored = 1,
}

/// 一个目录节点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryRecord {
    /// 目录 ID。
    pub directory_id: i64,
    /// 本地目录的平台编码路径；远端目录为 `None`。
    pub local_path: Option<Vec<u8>>,
    /// 远端目录所属设备；本地目录为 `None`。
    pub peer_device_id: Option<DeviceId>,
    /// 远端目录的关系 ID；本地目录为 `None`。
    pub mapping_id: Option<MappingId>,
    /// 展示名。本地目录是发布名，远端目录是对端共享名。
    pub name: String,
    /// 本地目录的扫描代数 / 远端目录的对端代数。
    pub generation: u64,
    /// 本地目录清单摘要 / 远端目录对端摘要。
    pub manifest_digest: Option<Digest>,
    /// 本地目录是否作为共享发布。
    pub published: bool,
    /// 本地共享是否已暂停。
    pub paused: bool,
    /// 创建时间。
    pub created_at: i64,
    /// 最近更新时间。
    pub updated_at: i64,
}

/// 一条目录关系（对外仍叫映射）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingRecord {
    /// 关系 ID，双端同值。
    pub mapping_id: MappingId,
    /// 对端设备。
    pub peer_device_id: DeviceId,
    /// 本机目录的平台编码字节；待接受时为空。
    pub local_root: Vec<u8>,
    /// 本机目录节点；待接受时为空。
    pub local_directory_id: Option<i64>,
    /// 远端目录节点。
    pub remote_directory_id: i64,
    /// 本机对创建端的授权；待接受时为 `None`。
    pub grant_id: Option<i64>,
    /// 本端共享目录 ID（即本地目录 ID）；镜像关系为 `None`。
    pub share_id: Option<i64>,
    /// 展示名；来自远端目录节点。
    pub name: String,
    /// 本机同步模式；由本机在接收时设置，不从对端列表覆盖。
    pub default_mode: SyncMode,
    /// 本机目录代数。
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
    /// 是否已接受；镜像关系接受前为 `false`。
    pub accepted: bool,
    /// 对端镜像连续缺失完整列表的次数。
    pub missing_listings: u32,
    /// 本端授权是否已撤销。
    pub grant_revoked: bool,
}

impl MappingRecord {
    /// 是否是本端创建的关系。
    #[must_use]
    pub const fn is_created(&self) -> bool {
        matches!(self.origin, MappingOrigin::Created)
    }

    /// 是否是等待本机选择目录的镜像。
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        !self.accepted
    }
}

/// 一个已发布的本机目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRecord {
    /// 目录 ID（兼容旧字段名）。
    pub share_id: i64,
    /// 本机目录的平台编码字节。
    pub root_path: Vec<u8>,
    /// 展示名。
    pub name: String,
    /// 是否已暂停共享。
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
    /// 本轮首次进入缺失计数的镜像数（下一轮完整列表仍缺失才会删除）。
    pub missing: usize,
    /// 对账后该对端的待接受总数。
    pub pending_total: usize,
    /// 本轮列表中标记为 `GrantRevoked` 的关系数。
    pub revoked: usize,
}

const COLUMNS: &str = "m.mapping_id, m.peer_device_id, \
     COALESCE(ld.local_path, x''), m.grant_id, \
     CASE WHEN m.origin = 0 THEN m.source_directory_id ELSE NULL END, \
     COALESCE(rd.name, ld.name, ''), m.default_mode, \
     COALESCE(ld.generation, 0), ld.manifest_digest, \
     COALESCE(rd.generation, 0), rd.manifest_digest, \
     m.created_at, m.updated_at, m.origin, m.accepted, m.missing_listings, \
     g.revoked_at, m.source_directory_id, m.target_directory_id";

impl Store {
    // ------------------------------------------------------------------
    // 目录
    // ------------------------------------------------------------------

    /// 列出全部本地目录（带发布属性）。
    pub fn local_directories(&self) -> Result<Vec<DirectoryRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT directory_id, local_path, peer_device_id, mapping_id, name, generation,
                    manifest_digest, published, paused, created_at, updated_at
               FROM directories
              WHERE local_path IS NOT NULL
              ORDER BY directory_id ASC",
        )?;
        let rows = statement.query_map([], map_directory_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 取一个目录。
    pub fn directory(&self, directory_id: i64) -> Result<Option<DirectoryRecord>> {
        let record = self
            .connection
            .query_row(
                "SELECT directory_id, local_path, peer_device_id, mapping_id, name, generation,
                        manifest_digest, published, paused, created_at, updated_at
                   FROM directories WHERE directory_id = ?1",
                [directory_id],
                map_directory_row,
            )
            .optional()?;
        Ok(record)
    }

    /// 某目录上已接受的镜像关系（同一目录最多一条）。
    pub fn mirror_on_directory(
        &self,
        directory_id: i64,
        except: Option<MappingId>,
    ) -> Result<Option<MappingId>> {
        let conflict: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT mapping_id FROM mappings
                  WHERE origin = 1 AND target_directory_id = ?1
                    AND accepted = 1
                    AND (?2 IS NULL OR mapping_id <> ?2)
                  LIMIT 1",
                params![directory_id, except.map(|id| id.as_bytes().to_vec()),],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match conflict {
            Some(bytes) => Some(MappingId::try_from(bytes.as_slice()).map_err(|error| {
                StoreError::CorruptRow {
                    column: "mapping_id",
                    detail: error.to_string(),
                }
            })?),
            None => None,
        })
    }

    /// 目录上任意一条关系（错误展示用）。
    pub fn first_mapping_on_directory(&self, directory_id: i64) -> Result<Option<MappingId>> {
        let bytes: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT mapping_id FROM mappings
                  WHERE source_directory_id = ?1 OR target_directory_id = ?1
                  LIMIT 1",
                [directory_id],
                |row| row.get(0),
            )
            .optional()?;
        match bytes {
            Some(bytes) => Ok(Some(MappingId::try_from(bytes.as_slice()).map_err(
                |error| StoreError::CorruptRow {
                    column: "mapping_id",
                    detail: error.to_string(),
                },
            )?)),
            None => Ok(None),
        }
    }

    // ------------------------------------------------------------------
    // 关系
    // ------------------------------------------------------------------

    /// 创建本端关系：本地目录作为源，目标是对端目录。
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
        let (local_dir, name) = ensure_local_directory(&tx, local_root, None, true, now_ms)?;
        let remote_dir = ensure_remote_directory(&tx, peer, mapping_id, &name, 0, None, now_ms)?;
        let grant_id = create_grant(&tx, peer, local_dir, now_ms)?;
        insert_relation(
            &tx,
            NewRelation {
                mapping_id,
                peer,
                source: local_dir,
                target: Some(remote_dir),
                grant_id: Some(grant_id),
                mode,
                origin: MappingOrigin::Created,
                accepted: true,
                missing_listings: 0,
                now_ms,
            },
        )?;
        tx.commit()?;

        self.mapping(mapping_id)?
            .ok_or_else(|| StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            })
    }

    /// 接受镜像关系：写本机目录 + 反向授权 + `accepted = 1`，同事务。
    pub fn accept_mapping(
        &mut self,
        mapping_id: MappingId,
        local_root: &[u8],
        now_ms: i64,
    ) -> Result<MappingRecord> {
        self.accept_mapping_with_mode(mapping_id, local_root, SyncMode::Loose, now_ms)
    }

    /// 接受镜像关系，并由接收端写入自己的同步模式。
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
                detail: "只有对端创建的关系可以被接受".to_owned(),
            });
        }
        if record.accepted {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "关系已经接受".to_owned(),
            });
        }

        let (local_dir, _) = ensure_local_directory(&tx, local_root, None, false, now_ms)?;
        if let Some(existing) = mirror_on_directory(&tx, local_dir, Some(mapping_id))? {
            return Err(StoreError::MappingRootConflict {
                mapping_id: existing.to_hex(),
            });
        }

        let grant_id = create_grant(&tx, record.peer_device_id, local_dir, now_ms)?;
        tx.execute(
            "UPDATE mappings
                SET target_directory_id = ?2, grant_id = ?3, default_mode = ?4,
                    accepted = 1, updated_at = ?5
              WHERE mapping_id = ?1",
            params![
                mapping_id.as_bytes().to_vec(),
                local_dir,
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

    /// 删除一条关系并撤销授权；远端目录节点随关系清理。
    pub fn delete_mapping(&mut self, mapping_id: MappingId, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        remove_relation(&tx, mapping_id, now_ms)?;
        tx.commit()?;
        Ok(())
    }

    /// 撤销关系对应的本端授权，但保留关系行（对端列表将降级为 `GrantRevoked`）。
    pub fn revoke_mapping_grant(&mut self, mapping_id: MappingId, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        let record = load(&tx, mapping_id)?.ok_or_else(|| StoreError::MappingNotFound {
            mapping_id: mapping_id.to_hex(),
        })?;
        let Some(grant_id) = record.grant_id else {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "关系没有可撤销的授权".to_owned(),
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

    /// 修改镜像关系选择的本机目录：换授权、清基线，同事务。
    ///
    /// 本端共享关系的目录由共享目录统一管理，不能单条修改。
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
        if record.origin != MappingOrigin::Mirrored {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "本端共享关系的目录由共享目录统一修改".to_owned(),
            });
        }
        if !record.accepted {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "待接受的关系需要先选择目录，不能用修改目录代替接受".to_owned(),
            });
        }
        if record.grant_revoked {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "授权已撤销；请先删除关系再重新公开，不能通过修改目录恢复授权".to_owned(),
            });
        }

        let (new_dir, _) = ensure_local_directory(&tx, local_root, None, false, now_ms)?;
        if let Some(existing) = mirror_on_directory(&tx, new_dir, Some(mapping_id))? {
            return Err(StoreError::MappingRootConflict {
                mapping_id: existing.to_hex(),
            });
        }

        let old_dir = record.local_directory_id;
        if let Some(old_dir) = old_dir
            && old_dir != new_dir
            && directory_is_unreferenced_except(&tx, old_dir, mapping_id)?
            && pending_trash(&tx, old_dir)? > 0
        {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "旧目录还有未恢复的回收站条目；请先恢复或删除关系".to_owned(),
            });
        }

        if let Some(old_grant) = record.grant_id {
            tx.execute(
                "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
                params![old_grant, now_ms],
            )?;
        }
        let grant_id = create_grant(&tx, record.peer_device_id, new_dir, now_ms)?;
        tx.execute(
            "UPDATE mappings
                SET target_directory_id = ?2, grant_id = ?3, updated_at = ?4
              WHERE mapping_id = ?1",
            params![mapping_id.as_bytes().to_vec(), new_dir, grant_id, now_ms],
        )?;
        tx.execute(
            "DELETE FROM sync_state WHERE mapping_id = ?1",
            [mapping_id.as_bytes().to_vec()],
        )?;
        if let Some(old_dir) = old_dir
            && old_dir != new_dir
        {
            cleanup_directory(&tx, old_dir)?;
        }
        tx.commit()?;

        self.mapping(mapping_id)?
            .ok_or_else(|| StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            })
    }

    /// 取一条关系。
    pub fn mapping(&self, mapping_id: MappingId) -> Result<Option<MappingRecord>> {
        load(&self.connection, mapping_id)
    }

    /// 列出某对端相关的全部关系。
    pub fn mappings_for_peer(&self, peer: DeviceId) -> Result<Vec<MappingRecord>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {COLUMNS}
               FROM mappings m
               LEFT JOIN directories ld ON ld.directory_id = CASE
                    WHEN m.origin = 0 THEN m.source_directory_id ELSE m.target_directory_id END
               LEFT JOIN directories rd ON rd.directory_id = CASE
                    WHEN m.origin = 0 THEN m.target_directory_id ELSE m.source_directory_id END
               LEFT JOIN grants g ON g.grant_id = m.grant_id
              WHERE m.peer_device_id = ?1
              ORDER BY m.created_at ASC, m.mapping_id ASC"
        ))?;
        let rows = statement.query_map([peer.as_bytes().to_vec()], map_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 列出全部关系（CLI 展示用）。
    pub fn mappings(&self) -> Result<Vec<MappingRecord>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {COLUMNS}
               FROM mappings m
               LEFT JOIN directories ld ON ld.directory_id = CASE
                    WHEN m.origin = 0 THEN m.source_directory_id ELSE m.target_directory_id END
               LEFT JOIN directories rd ON rd.directory_id = CASE
                    WHEN m.origin = 0 THEN m.target_directory_id ELSE m.source_directory_id END
               LEFT JOIN grants g ON g.grant_id = m.grant_id
              ORDER BY m.created_at ASC, m.mapping_id ASC"
        ))?;
        let rows = statement.query_map([], map_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 应用一轮完整列表。整轮一个事务，失败回滚，不做部分增删。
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
            let remote = ensure_remote_directory(
                &tx,
                peer,
                info.mapping_id,
                info.name.as_str(),
                info.generation,
                info.digest,
                now_ms,
            )?;
            match load(&tx, info.mapping_id)? {
                None => {
                    insert_relation(
                        &tx,
                        NewRelation {
                            mapping_id: info.mapping_id,
                            peer,
                            source: remote,
                            target: None,
                            grant_id: None,
                            mode: SyncMode::Loose,
                            origin: MappingOrigin::Mirrored,
                            accepted: false,
                            missing_listings: 0,
                            now_ms,
                        },
                    )?;
                    change.added += 1;
                }
                Some(record) => {
                    if record.peer_device_id != peer || record.origin != MappingOrigin::Mirrored {
                        return Err(StoreError::InvalidListing {
                            detail: format!(
                                "列表包含不属于该对端或本端创建的关系 {}",
                                info.mapping_id
                            ),
                        });
                    }
                    tx.execute(
                        "UPDATE mappings
                            SET missing_listings = 0, updated_at = ?2
                          WHERE mapping_id = ?1",
                        params![info.mapping_id.as_bytes().to_vec(), now_ms],
                    )?;
                    change.updated += 1;
                }
            }
        }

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
                remove_relation(&tx, id, now_ms)?;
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
                remove_relation(&tx, id, now_ms)?;
                change.deleted += 1;
            } else {
                tx.execute(
                    "UPDATE mappings SET missing_listings = ?2, updated_at = ?3 WHERE mapping_id = ?1",
                    params![id.as_bytes().to_vec(), next, now_ms],
                )?;
                change.missing += 1;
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
    pub fn set_local_manifest(
        &mut self,
        mapping_id: MappingId,
        generation: u64,
        digest: Digest,
        now_ms: i64,
    ) -> Result<()> {
        let directory_id: Option<i64> = self
            .connection
            .query_row(
                "SELECT CASE WHEN origin = 0 THEN source_directory_id ELSE target_directory_id END
                   FROM mappings WHERE mapping_id = ?1",
                [mapping_id.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(directory_id) = directory_id else {
            return Err(StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            });
        };
        self.connection.execute(
            "UPDATE directories
                SET generation = ?2, manifest_digest = ?3, updated_at = ?4
              WHERE directory_id = ?1",
            params![
                directory_id,
                u64_to_i64(generation)?,
                digest.as_bytes().to_vec(),
                now_ms,
            ],
        )?;
        Ok(())
    }

    /// 记录对端最近一次清单的代数与摘要（远端目录节点）。
    pub fn set_peer_manifest(
        &mut self,
        mapping_id: MappingId,
        generation: u64,
        digest: Digest,
        now_ms: i64,
    ) -> Result<()> {
        let directory_id: Option<i64> = self
            .connection
            .query_row(
                "SELECT CASE WHEN origin = 0 THEN target_directory_id ELSE source_directory_id END
                   FROM mappings WHERE mapping_id = ?1",
                [mapping_id.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(directory_id) = directory_id else {
            return Err(StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            });
        };
        self.connection.execute(
            "UPDATE directories
                SET generation = ?2, manifest_digest = ?3, updated_at = ?4
              WHERE directory_id = ?1",
            params![
                directory_id,
                u64_to_i64(generation)?,
                digest.as_bytes().to_vec(),
                now_ms,
            ],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // 本地共享（已发布的本机目录）
    // ------------------------------------------------------------------

    /// 列出已发布的本机目录。
    pub fn shares(&self) -> Result<Vec<ShareRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT directory_id, local_path, name, paused, created_at, updated_at
               FROM directories
              WHERE published = 1 AND local_path IS NOT NULL
              ORDER BY created_at ASC, directory_id ASC",
        )?;
        let rows = statement.query_map([], map_share_row)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 取一个已发布的本机目录。
    pub fn share(&self, share_id: i64) -> Result<Option<ShareRecord>> {
        load_share(&self.connection, share_id)
    }

    /// 关系所属的共享目录；镜像关系返回 `None`。
    pub fn share_id_for_mapping(&self, mapping_id: MappingId) -> Result<Option<i64>> {
        let share_id: Option<Option<i64>> = self
            .connection
            .query_row(
                "SELECT CASE WHEN origin = 0 THEN source_directory_id ELSE NULL END
                   FROM mappings WHERE mapping_id = ?1",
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

    /// 一个共享目录物化出的关系 ID。
    pub fn mapping_ids_for_share(&self, share_id: i64) -> Result<Vec<MappingId>> {
        let mut statement = self.connection.prepare(
            "SELECT mapping_id FROM mappings
              WHERE origin = 0 AND source_directory_id = ?1
              ORDER BY mapping_id ASC",
        )?;
        let rows = statement.query_map([share_id], |row| {
            let bytes: Vec<u8> = row.get(0)?;
            MappingId::try_from(bytes.as_slice())
                .map_err(|error| row_error("mapping_id", error.to_string()))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 创建本地共享目录，并在同一事务内为给定设备建关系。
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
        if let Some(existing) = find_local_directory(&tx, root_path)?
            && existing.2
        {
            return Err(StoreError::ShareExists {
                share_id: existing.0,
            });
        }
        let (share_id, _) = ensure_local_directory(&tx, root_path, Some(name), true, now_ms)?;
        for (peer, mapping_id) in mappings {
            add_outgoing_relation(&tx, share_id, name, *peer, *mapping_id, now_ms)?;
        }
        tx.commit()?;

        self.share(share_id)?
            .ok_or(StoreError::ShareNotFound { share_id })
    }

    /// 为一个新配对设备补一条共享关系。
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
                detail: "已暂停的共享目录不能新增关系".to_owned(),
            });
        }
        add_outgoing_relation(&tx, share_id, &share.name, peer, mapping_id, now_ms)?;
        tx.commit()?;

        self.mapping(mapping_id)?
            .ok_or_else(|| StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            })
    }

    /// 修改共享目录的本机路径，名称保持不变。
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

    /// 添加一个本地目录（不发布共享）；路径已存在时复用并更新展示名。
    pub fn add_local_directory(
        &mut self,
        root_path: &[u8],
        name: &str,
        now_ms: i64,
    ) -> Result<DirectoryRecord> {
        validate_root(root_path)?;
        if !name.is_empty() {
            validate_share_name(name)?;
        }
        let tx = self.connection.transaction()?;
        let directory_id = match find_local_directory(&tx, root_path)? {
            Some((directory_id, existing_name, _)) => {
                let chosen = if name.is_empty() {
                    existing_name.clone()
                } else {
                    name.to_owned()
                };
                if chosen != existing_name {
                    tx.execute(
                        "UPDATE directories SET name = ?2, updated_at = ?3 WHERE directory_id = ?1",
                        params![directory_id, chosen, now_ms],
                    )?;
                }
                directory_id
            }
            None => {
                tx.execute(
                    "INSERT INTO directories
                        (local_path, name, published, paused, created_at, updated_at)
                     VALUES (?1, ?2, 0, 0, ?3, ?3)",
                    params![root_path, name, now_ms],
                )?;
                tx.last_insert_rowid()
            }
        };
        tx.commit()?;
        self.directory(directory_id)?
            .ok_or(StoreError::DirectoryNotFound { directory_id })
    }

    /// 修改本地目录的本机路径与展示名；不要求目录已发布共享。
    ///
    /// 目录节点是一条记录：改路径就是移动该节点，所有引用它的关系（共享与镜像）
    /// 一起指向新路径；旧路径的哈希缓存与所有关系的基线作废。存在未恢复的
    /// 回收站条目时拒绝移动，避免恢复时把旧内容写进新根。
    pub fn update_local_directory(
        &mut self,
        directory_id: i64,
        root_path: &[u8],
        name: &str,
        now_ms: i64,
    ) -> Result<DirectoryRecord> {
        validate_root(root_path)?;
        let tx = self.connection.transaction()?;
        let record = load_local_directory(&tx, directory_id)?
            .ok_or(StoreError::DirectoryNotFound { directory_id })?;
        if record.published || !name.is_empty() {
            validate_share_name(name)?;
        }

        let mut final_id = directory_id;
        let path_changed = record.local_path.as_deref() != Some(root_path);
        if path_changed {
            match find_local_directory(&tx, root_path)? {
                Some((target, _, published)) if target != directory_id => {
                    if published {
                        return Err(StoreError::ShareExists { share_id: target });
                    }
                    if pending_trash(&tx, directory_id)? > 0 {
                        return Err(StoreError::InvalidShareField {
                            field: "root_path",
                            detail: "该目录还有未恢复的回收站条目；请先恢复或移除".to_owned(),
                        });
                    }
                    let old_mirror: Option<(Vec<u8>, Option<i64>)> = tx
                        .query_row(
                            "SELECT mapping_id, grant_id FROM mappings
                              WHERE origin = 1 AND target_directory_id = ?1 AND accepted = 1
                              LIMIT 1",
                            [directory_id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?;
                    if old_mirror.is_some()
                        && let Some(existing) = mirror_on_directory(&tx, target, None)?
                    {
                        return Err(StoreError::MappingRootConflict {
                            mapping_id: existing.to_hex(),
                        });
                    }
                    let relations: Vec<(Vec<u8>, Vec<u8>, Option<i64>)> = {
                        let mut statement = tx.prepare(
                            "SELECT mapping_id, peer_device_id, grant_id FROM mappings
                              WHERE origin = 0 AND source_directory_id = ?1",
                        )?;
                        statement
                            .query_map([directory_id], |row| {
                                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                            })?
                            .collect::<std::result::Result<Vec<_>, _>>()?
                    };
                    for (mapping_bytes, peer_bytes, old_grant) in &relations {
                        let mapping_id = MappingId::try_from(mapping_bytes.as_slice())
                            .map_err(|error| row_error("mapping_id", error.to_string()))?;
                        let peer = DeviceId::try_from(peer_bytes.as_slice())
                            .map_err(|error| row_error("peer_device_id", error.to_string()))?;
                        if let Some(existing) =
                            outgoing_on_directory(&tx, peer, target, Some(mapping_id))?
                        {
                            return Err(StoreError::MappingRootConflict {
                                mapping_id: existing.to_hex(),
                            });
                        }
                        if let Some(old_grant) = old_grant {
                            tx.execute(
                                "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2)
                                  WHERE grant_id = ?1",
                                params![old_grant, now_ms],
                            )?;
                        }
                        let grant_id = create_grant(&tx, peer, target, now_ms)?;
                        if record.paused {
                            tx.execute(
                                "UPDATE grants SET revoked_at = ?2 WHERE grant_id = ?1",
                                params![grant_id, now_ms],
                            )?;
                        }
                        tx.execute(
                            "UPDATE mappings
                                SET source_directory_id = ?2, grant_id = ?3, updated_at = ?4
                              WHERE mapping_id = ?1",
                            params![mapping_bytes, target, grant_id, now_ms],
                        )?;
                        tx.execute(
                            "DELETE FROM sync_state WHERE mapping_id = ?1",
                            [mapping_bytes.clone()],
                        )?;
                    }
                    if let Some((mirror_bytes, mirror_grant)) = &old_mirror {
                        if let Some(grant_id) = mirror_grant {
                            tx.execute(
                                "UPDATE grants SET directory_id = ?2 WHERE grant_id = ?1",
                                params![grant_id, target],
                            )?;
                        }
                        tx.execute(
                            "UPDATE mappings
                                SET target_directory_id = ?2, updated_at = ?3
                              WHERE mapping_id = ?1",
                            params![mirror_bytes, target, now_ms],
                        )?;
                        tx.execute(
                            "DELETE FROM sync_state WHERE mapping_id = ?1",
                            [mirror_bytes.clone()],
                        )?;
                    }
                    tx.execute(
                        "UPDATE directories
                            SET published = 0, paused = 0, name = '', updated_at = ?2
                          WHERE directory_id = ?1",
                        params![directory_id, now_ms],
                    )?;
                    tx.execute(
                        "UPDATE directories
                            SET published = ?2, paused = ?3, name = ?4, updated_at = ?5
                          WHERE directory_id = ?1",
                        params![
                            target,
                            i64::from(record.published),
                            i64::from(record.paused),
                            name,
                            now_ms
                        ],
                    )?;
                    cleanup_directory(&tx, directory_id)?;
                    final_id = target;
                }
                _ => {
                    if pending_trash(&tx, directory_id)? > 0 {
                        return Err(StoreError::InvalidShareField {
                            field: "root_path",
                            detail: "该目录还有未恢复的回收站条目；请先恢复或移除".to_owned(),
                        });
                    }
                    tx.execute(
                        "UPDATE directories
                            SET local_path = ?2, name = ?3, generation = 0,
                                manifest_digest = NULL, updated_at = ?4
                          WHERE directory_id = ?1",
                        params![directory_id, root_path, name, now_ms],
                    )?;
                    tx.execute(
                        "DELETE FROM hash_cache WHERE directory_id = ?1",
                        [directory_id],
                    )?;
                    tx.execute(
                        "DELETE FROM sync_state
                          WHERE mapping_id IN (
                              SELECT mapping_id FROM mappings
                               WHERE source_directory_id = ?1 OR target_directory_id = ?1
                          )",
                        [directory_id],
                    )?;
                }
            }
        } else {
            tx.execute(
                "UPDATE directories SET name = ?2, updated_at = ?3 WHERE directory_id = ?1",
                params![directory_id, name, now_ms],
            )?;
        }

        tx.execute(
            "UPDATE directories SET name = ?2, updated_at = ?3
              WHERE directory_id IN (
                  SELECT target_directory_id FROM mappings
                   WHERE origin = 0 AND source_directory_id = ?1
                     AND target_directory_id IS NOT NULL
              )",
            params![final_id, name, now_ms],
        )?;
        tx.commit()?;

        self.directory(final_id)?
            .ok_or(StoreError::DirectoryNotFound {
                directory_id: final_id,
            })
    }

    /// 修改共享目录的路径与展示名（仅限已发布目录）。
    pub fn update_share(
        &mut self,
        share_id: i64,
        root_path: &[u8],
        name: &str,
        now_ms: i64,
    ) -> Result<ShareRecord> {
        if self.share(share_id)?.is_none() {
            return Err(StoreError::ShareNotFound { share_id });
        }
        let updated = self.update_local_directory(share_id, root_path, name, now_ms)?;
        self.share(updated.directory_id)?
            .ok_or(StoreError::ShareNotFound {
                share_id: updated.directory_id,
            })
    }

    /// 恢复已暂停的共享：为每条出向关系换发新授权，保留关系与 `mapping_id`。
    pub fn resume_share(&mut self, share_id: i64, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        let share = load_share(&tx, share_id)?.ok_or(StoreError::ShareNotFound { share_id })?;
        if !share.paused {
            tx.commit()?;
            return Ok(());
        }
        tx.execute(
            "UPDATE directories SET paused = 0, updated_at = ?2 WHERE directory_id = ?1",
            params![share_id, now_ms],
        )?;
        let relations: Vec<(Vec<u8>, Vec<u8>, Option<i64>)> = {
            let mut statement = tx.prepare(
                "SELECT mapping_id, peer_device_id, grant_id FROM mappings
                  WHERE origin = 0 AND source_directory_id = ?1",
            )?;
            statement
                .query_map([share_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (mapping_bytes, peer_bytes, old_grant) in relations {
            let peer = device_id_from_bytes(&peer_bytes, "peer_device_id")?;
            if let Some(old_grant) = old_grant {
                tx.execute(
                    "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
                    params![old_grant, now_ms],
                )?;
            }
            let grant_id = create_grant(&tx, peer, share_id, now_ms)?;
            tx.execute(
                "UPDATE mappings SET grant_id = ?2, updated_at = ?3 WHERE mapping_id = ?1",
                params![mapping_bytes, grant_id, now_ms],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 从「我的目录」移除一条本地目录记录（不删除磁盘文件）。
    ///
    /// 仍在共享、被镜像关系使用或回收站还有未恢复条目时拒绝；已暂停共享的
    /// 目录会随记录一起删除出向关系与授权。
    pub fn remove_local_directory(&mut self, directory_id: i64, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        let record = load_local_directory(&tx, directory_id)?
            .ok_or(StoreError::DirectoryNotFound { directory_id })?;
        if record.published && !record.paused {
            return Err(StoreError::DirectoryNotRemovable {
                directory_id,
                detail: "目录仍在共享；请先关闭共享".to_owned(),
            });
        }
        if let Some(existing) = mirror_on_directory(&tx, directory_id, None)? {
            return Err(StoreError::DirectoryNotRemovable {
                directory_id,
                detail: format!("目录正作为镜像关系 {} 的本机目录", existing.to_hex()),
            });
        }
        if pending_trash(&tx, directory_id)? > 0 {
            return Err(StoreError::DirectoryNotRemovable {
                directory_id,
                detail: "回收站还有该目录的未恢复条目；请先处理回收站".to_owned(),
            });
        }
        if record.published && record.paused {
            let relations: Vec<Vec<u8>> = {
                let mut statement = tx.prepare(
                    "SELECT mapping_id FROM mappings
                      WHERE origin = 0 AND source_directory_id = ?1",
                )?;
                statement
                    .query_map([directory_id], |row| row.get(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            for mapping_bytes in relations {
                let mapping_id = MappingId::try_from(mapping_bytes.as_slice())
                    .map_err(|error| row_error("mapping_id", error.to_string()))?;
                remove_relation(&tx, mapping_id, now_ms)?;
            }
        }
        let references: i64 = tx.query_row(
            "SELECT COUNT(*) FROM mappings
              WHERE source_directory_id = ?1 OR target_directory_id = ?1",
            [directory_id],
            |row| row.get(0),
        )?;
        if references > 0 {
            return Err(StoreError::DirectoryNotRemovable {
                directory_id,
                detail: "目录仍被同步关系使用".to_owned(),
            });
        }
        tx.execute(
            "UPDATE directories
                SET published = 0, paused = 0, name = '', updated_at = ?2
              WHERE directory_id = ?1",
            params![directory_id, now_ms],
        )?;
        cleanup_directory(&tx, directory_id)?;
        tx.commit()?;
        Ok(())
    }

    /// 删除共享目录：删除出向关系并撤销授权；目录仍被镜像使用时保留。
    pub fn delete_share(&mut self, share_id: i64, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        load_share(&tx, share_id)?.ok_or(StoreError::ShareNotFound { share_id })?;

        let relations: Vec<Vec<u8>> = {
            let mut statement = tx.prepare(
                "SELECT mapping_id FROM mappings
                  WHERE origin = 0 AND source_directory_id = ?1",
            )?;
            statement
                .query_map([share_id], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for mapping_bytes in relations {
            let mapping_id = MappingId::try_from(mapping_bytes.as_slice())
                .map_err(|error| row_error("mapping_id", error.to_string()))?;
            remove_relation(&tx, mapping_id, now_ms)?;
        }
        tx.execute(
            "UPDATE directories
                SET published = 0, paused = 0, name = '', updated_at = ?2
              WHERE directory_id = ?1",
            params![share_id, now_ms],
        )?;
        cleanup_directory(&tx, share_id)?;
        tx.commit()?;
        Ok(())
    }

    /// 暂停共享：撤销全部出向关系的授权，保留关系供对端看到降级状态。
    pub fn revoke_share(&mut self, share_id: i64, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        load_share(&tx, share_id)?.ok_or(StoreError::ShareNotFound { share_id })?;

        tx.execute(
            "UPDATE directories SET paused = 1, updated_at = ?2 WHERE directory_id = ?1",
            params![share_id, now_ms],
        )?;
        let grants: Vec<i64> = {
            let mut statement = tx.prepare(
                "SELECT grant_id FROM mappings
                  WHERE origin = 0 AND source_directory_id = ?1 AND grant_id IS NOT NULL",
            )?;
            statement
                .query_map([share_id], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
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

// ----------------------------------------------------------------------
// 事务内辅助
// ----------------------------------------------------------------------

fn ensure_local_directory(
    connection: &Connection,
    root_path: &[u8],
    name: Option<&str>,
    publish: bool,
    now_ms: i64,
) -> Result<(i64, String)> {
    match find_local_directory(connection, root_path)? {
        Some((directory_id, existing_name, _)) => {
            if publish {
                let chosen = name
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| {
                        if existing_name.is_empty() {
                            "共享目录".to_owned()
                        } else {
                            existing_name.clone()
                        }
                    });
                connection.execute(
                    "UPDATE directories
                        SET name = ?2, published = 1, paused = 0, updated_at = ?3
                      WHERE directory_id = ?1",
                    params![directory_id, chosen, now_ms],
                )?;
                Ok((directory_id, chosen))
            } else {
                Ok((directory_id, existing_name))
            }
        }
        None => {
            let chosen = if publish {
                name.filter(|value| !value.is_empty())
                    .unwrap_or("共享目录")
                    .to_owned()
            } else {
                name.unwrap_or("").to_owned()
            };
            connection.execute(
                "INSERT INTO directories
                    (local_path, name, published, paused, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 0, ?4, ?4)",
                params![root_path, chosen, i64::from(publish), now_ms],
            )?;
            Ok((connection.last_insert_rowid(), chosen))
        }
    }
}

fn find_local_directory(
    connection: &Connection,
    root_path: &[u8],
) -> Result<Option<(i64, String, bool)>> {
    let record = connection
        .query_row(
            "SELECT directory_id, name, published FROM directories
              WHERE local_path = ?1",
            [root_path],
            |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? != 0)),
        )
        .optional()?;
    Ok(record)
}

fn ensure_remote_directory(
    connection: &Connection,
    peer: DeviceId,
    mapping_id: MappingId,
    name: &str,
    generation: u64,
    digest: Option<Digest>,
    now_ms: i64,
) -> Result<i64> {
    let existing: Option<i64> = connection
        .query_row(
            "SELECT directory_id FROM directories
              WHERE peer_device_id = ?1 AND mapping_id = ?2",
            params![peer.as_bytes().to_vec(), mapping_id.as_bytes().to_vec()],
            |row| row.get(0),
        )
        .optional()?;
    match existing {
        Some(directory_id) => {
            connection.execute(
                "UPDATE directories
                    SET name = ?2, generation = ?3, manifest_digest = ?4, updated_at = ?5
                  WHERE directory_id = ?1",
                params![
                    directory_id,
                    name,
                    u64_to_i64(generation)?,
                    digest_to_blob(digest),
                    now_ms,
                ],
            )?;
            Ok(directory_id)
        }
        None => {
            connection.execute(
                "INSERT INTO directories
                    (peer_device_id, mapping_id, name, generation, manifest_digest,
                     created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![
                    peer.as_bytes().to_vec(),
                    mapping_id.as_bytes().to_vec(),
                    name,
                    u64_to_i64(generation)?,
                    digest_to_blob(digest),
                    now_ms,
                ],
            )?;
            Ok(connection.last_insert_rowid())
        }
    }
}

fn create_grant(
    connection: &Connection,
    peer: DeviceId,
    directory_id: i64,
    now_ms: i64,
) -> Result<i64> {
    connection.execute(
        "INSERT INTO grants (peer_device_id, directory_id, created_at)
         VALUES (?1, ?2, ?3)",
        params![peer.as_bytes().to_vec(), directory_id, now_ms],
    )?;
    Ok(connection.last_insert_rowid())
}

struct NewRelation {
    mapping_id: MappingId,
    peer: DeviceId,
    source: i64,
    target: Option<i64>,
    grant_id: Option<i64>,
    mode: SyncMode,
    origin: MappingOrigin,
    accepted: bool,
    missing_listings: u32,
    now_ms: i64,
}

fn insert_relation(connection: &Connection, relation: NewRelation) -> Result<()> {
    let NewRelation {
        mapping_id,
        peer,
        source,
        target,
        grant_id,
        mode,
        origin,
        accepted,
        missing_listings,
        now_ms,
    } = relation;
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
    if origin == MappingOrigin::Created
        && let Some(existing) = outgoing_on_directory(connection, peer, source, Some(mapping_id))?
    {
        return Err(StoreError::MappingRootConflict {
            mapping_id: existing.to_hex(),
        });
    }
    if origin == MappingOrigin::Mirrored
        && let Some(target) = target
        && let Some(existing) = mirror_on_directory(connection, target, Some(mapping_id))?
    {
        return Err(StoreError::MappingRootConflict {
            mapping_id: existing.to_hex(),
        });
    }
    let missing = i64::from(missing_listings);
    connection.execute(
        "INSERT INTO mappings (
             mapping_id, peer_device_id, source_directory_id, target_directory_id,
             grant_id, default_mode, created_at, updated_at, origin, accepted,
             missing_listings
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10)",
        params![
            mapping_id.as_bytes().to_vec(),
            peer.as_bytes().to_vec(),
            source,
            target,
            grant_id,
            mode as i64,
            now_ms,
            origin as i64,
            i64::from(accepted),
            missing,
        ],
    )?;
    Ok(())
}

fn add_outgoing_relation(
    connection: &Connection,
    directory_id: i64,
    name: &str,
    peer: DeviceId,
    mapping_id: MappingId,
    now_ms: i64,
) -> Result<()> {
    ensure_device(connection, peer)?;
    if mapping_exists(connection, mapping_id)? {
        return Err(StoreError::MappingExists {
            mapping_id: mapping_id.to_hex(),
        });
    }
    if let Some(existing) = outgoing_on_directory(connection, peer, directory_id, None)? {
        return Err(StoreError::MappingRootConflict {
            mapping_id: existing.to_hex(),
        });
    }
    let remote = ensure_remote_directory(connection, peer, mapping_id, name, 0, None, now_ms)?;
    let grant_id = create_grant(connection, peer, directory_id, now_ms)?;
    insert_relation(
        connection,
        NewRelation {
            mapping_id,
            peer,
            source: directory_id,
            target: Some(remote),
            grant_id: Some(grant_id),
            mode: SyncMode::Loose,
            origin: MappingOrigin::Created,
            accepted: true,
            missing_listings: 0,
            now_ms,
        },
    )
}

/// 删除一条关系：撤销授权、删除关系、清理两端目录节点。
fn remove_relation(connection: &Connection, mapping_id: MappingId, now_ms: i64) -> Result<()> {
    let record = load(connection, mapping_id)?.ok_or_else(|| StoreError::MappingNotFound {
        mapping_id: mapping_id.to_hex(),
    })?;
    if let Some(grant_id) = record.grant_id {
        connection.execute(
            "UPDATE grants SET revoked_at = COALESCE(revoked_at, ?2) WHERE grant_id = ?1",
            params![grant_id, now_ms],
        )?;
    }
    connection.execute(
        "DELETE FROM mappings WHERE mapping_id = ?1",
        [mapping_id.as_bytes().to_vec()],
    )?;
    cleanup_directory(connection, record.remote_directory_id)?;
    if let Some(local) = record.local_directory_id {
        cleanup_directory(connection, local)?;
    }
    Ok(())
}

fn cleanup_directory(connection: &Connection, directory_id: i64) -> Result<()> {
    let published: Option<i64> = connection
        .query_row(
            "SELECT published FROM directories WHERE directory_id = ?1",
            [directory_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(published) = published else {
        return Ok(());
    };
    if published != 0 {
        return Ok(());
    }
    let references: i64 = connection.query_row(
        "SELECT COUNT(*) FROM mappings
          WHERE source_directory_id = ?1 OR target_directory_id = ?1",
        [directory_id],
        |row| row.get(0),
    )?;
    if references == 0 {
        connection.execute(
            "DELETE FROM directories WHERE directory_id = ?1",
            [directory_id],
        )?;
    }
    Ok(())
}

fn outgoing_on_directory(
    connection: &Connection,
    peer: DeviceId,
    directory_id: i64,
    except: Option<MappingId>,
) -> Result<Option<MappingId>> {
    let conflict: Option<Vec<u8>> = connection
        .query_row(
            "SELECT mapping_id FROM mappings
              WHERE origin = 0 AND peer_device_id = ?1 AND source_directory_id = ?2
                AND (?3 IS NULL OR mapping_id <> ?3)
              LIMIT 1",
            params![
                peer.as_bytes().to_vec(),
                directory_id,
                except.map(|id| id.as_bytes().to_vec()),
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match conflict {
        Some(bytes) => {
            Some(
                MappingId::try_from(bytes.as_slice()).map_err(|error| StoreError::CorruptRow {
                    column: "mapping_id",
                    detail: error.to_string(),
                })?,
            )
        }
        None => None,
    })
}

fn mirror_on_directory(
    connection: &Connection,
    directory_id: i64,
    except: Option<MappingId>,
) -> Result<Option<MappingId>> {
    let conflict: Option<Vec<u8>> = connection
        .query_row(
            "SELECT mapping_id FROM mappings
              WHERE origin = 1 AND target_directory_id = ?1
                AND (?2 IS NULL OR mapping_id <> ?2)
              LIMIT 1",
            params![directory_id, except.map(|id| id.as_bytes().to_vec()),],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match conflict {
        Some(bytes) => {
            Some(
                MappingId::try_from(bytes.as_slice()).map_err(|error| StoreError::CorruptRow {
                    column: "mapping_id",
                    detail: error.to_string(),
                })?,
            )
        }
        None => None,
    })
}

fn directory_is_unreferenced_except(
    connection: &Connection,
    directory_id: i64,
    except: MappingId,
) -> Result<bool> {
    let references: i64 = connection.query_row(
        "SELECT COUNT(*) FROM mappings
          WHERE mapping_id <> ?2
            AND (source_directory_id = ?1 OR target_directory_id = ?1)",
        params![directory_id, except.as_bytes().to_vec()],
        |row| row.get(0),
    )?;
    Ok(references == 0)
}

fn pending_trash(connection: &Connection, directory_id: i64) -> Result<i64> {
    Ok(connection.query_row(
        "SELECT COUNT(*) FROM trash_index
          WHERE directory_id = ?1 AND restored_at IS NULL",
        [directory_id],
        |row| row.get(0),
    )?)
}

fn validate_root(local_root: &[u8]) -> Result<()> {
    if local_root.is_empty() {
        return Err(StoreError::InvalidMappingField {
            field: "local_root",
            detail: "已接受关系的本地目录不能为空".to_owned(),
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

fn load_share(connection: &Connection, share_id: i64) -> Result<Option<ShareRecord>> {
    let record = connection
        .query_row(
            "SELECT directory_id, local_path, name, paused, created_at, updated_at
               FROM directories
              WHERE directory_id = ?1 AND published = 1",
            [share_id],
            map_share_row,
        )
        .optional()?;
    Ok(record)
}

fn load_local_directory(
    connection: &Connection,
    directory_id: i64,
) -> Result<Option<DirectoryRecord>> {
    let record = connection
        .query_row(
            "SELECT directory_id, local_path, peer_device_id, mapping_id, name, generation,
                    manifest_digest, published, paused, created_at, updated_at
               FROM directories
              WHERE directory_id = ?1 AND local_path IS NOT NULL",
            [directory_id],
            map_directory_row,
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

fn map_directory_row(row: &Row<'_>) -> rusqlite::Result<DirectoryRecord> {
    let peer_bytes: Option<Vec<u8>> = row.get(2)?;
    let mapping_bytes: Option<Vec<u8>> = row.get(3)?;
    let generation: i64 = row.get(5)?;
    let published: i64 = row.get(7)?;
    let paused: i64 = row.get(8)?;
    Ok(DirectoryRecord {
        directory_id: row.get(0)?,
        local_path: row.get(1)?,
        peer_device_id: match peer_bytes {
            Some(bytes) => Some(device_id_from_bytes(&bytes, "peer_device_id")?),
            None => None,
        },
        mapping_id: match mapping_bytes {
            Some(bytes) => Some(
                MappingId::try_from(bytes.as_slice())
                    .map_err(|error| row_error("mapping_id", error.to_string()))?,
            ),
            None => None,
        },
        name: row.get(4)?,
        generation: i64_to_u64(generation, "generation")?,
        manifest_digest: digest_from_column(row, 6, "manifest_digest")?,
        published: published != 0,
        paused: paused != 0,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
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

fn load(connection: &Connection, mapping_id: MappingId) -> Result<Option<MappingRecord>> {
    let record = connection
        .query_row(
            &format!(
                "SELECT {COLUMNS}
                   FROM mappings m
                   LEFT JOIN directories ld ON ld.directory_id = CASE
                        WHEN m.origin = 0 THEN m.source_directory_id ELSE m.target_directory_id END
                   LEFT JOIN directories rd ON rd.directory_id = CASE
                        WHEN m.origin = 0 THEN m.target_directory_id ELSE m.source_directory_id END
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

    let origin_raw: i64 = row.get(13)?;
    let origin = match origin_raw {
        0 => MappingOrigin::Created,
        1 => MappingOrigin::Mirrored,
        other => return Err(row_error("origin", format!("未知取值 {other}"))),
    };

    let mode_raw: i64 = row.get(6)?;
    let default_mode = sync_mode_from_i64(mode_raw)?;

    let accepted_raw: i64 = row.get(14)?;
    let accepted = accepted_raw != 0;

    let local_generation: i64 = row.get(7)?;
    let remote_generation: i64 = row.get(9)?;
    let missing_listings: i64 = row.get(15)?;

    let grant_id: Option<i64> = row.get(3)?;
    let revoked_at: Option<i64> = row.get(16)?;
    let share_id: Option<i64> = row.get(4)?;
    let name: String = row.get(5)?;
    let source_directory_id: i64 = row.get(17)?;
    let target_directory_id: Option<i64> = row.get(18)?;

    let local_directory_id = if origin == MappingOrigin::Created {
        Some(source_directory_id)
    } else {
        target_directory_id
    };
    let remote_directory_id = if origin == MappingOrigin::Created {
        target_directory_id.unwrap_or(source_directory_id)
    } else {
        source_directory_id
    };

    Ok(MappingRecord {
        mapping_id,
        peer_device_id,
        local_root: row.get(2)?,
        local_directory_id,
        remote_directory_id,
        grant_id,
        share_id,
        name,
        default_mode,
        generation: i64_to_u64(local_generation, "generation")?,
        manifest_digest: digest_from_column(row, 8, "manifest_digest")?,
        peer_generation: i64_to_u64(remote_generation, "peer_generation")?,
        peer_digest: digest_from_column(row, 10, "peer_digest")?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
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
    device_id_from_bytes(&bytes, name)
}

fn device_id_from_bytes(bytes: &[u8], name: &'static str) -> rusqlite::Result<DeviceId> {
    DeviceId::try_from(bytes).map_err(|error| row_error(name, error.to_string()))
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
    fn create_mapping_creates_directory_grant_and_is_listed() {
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
        assert!(record.local_directory_id.is_some());
        assert_eq!(record.share_id, record.local_directory_id);

        let directory = store
            .directory(record.local_directory_id.unwrap())
            .unwrap()
            .unwrap();
        assert!(directory.published);
        assert_eq!(directory.name, "共享目录");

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
        assert_eq!(shares.len(), 1, "同一目录只建立一个共享项");
        assert_eq!(a.share_id, b.share_id);
        assert_eq!(shares[0].name, "共享目录");
    }

    #[test]
    fn share_can_reuse_a_mirror_directory() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let mirror = mapping(1);
        store
            .apply_listing(peer, &listing(vec![info(mirror, "docs")]), 10)
            .unwrap();
        store.accept_mapping(mirror, b"/shared", 11).unwrap();

        let outgoing = mapping(2);
        let share = store
            .create_share(b"/shared", "再共享", &[(peer, outgoing)], 12)
            .unwrap();

        assert_eq!(share.root_path, b"/shared");
        let mirror_record = store.mapping(mirror).unwrap().unwrap();
        assert!(mirror_record.accepted);
        assert_eq!(mirror_record.local_root, b"/shared");
        assert_eq!(mirror_record.share_id, None);

        let outgoing_record = store.mapping(outgoing).unwrap().unwrap();
        assert!(outgoing_record.is_created());
        assert_eq!(outgoing_record.local_root, b"/shared");
        assert_eq!(outgoing_record.share_id, Some(share.share_id));
        assert_eq!(
            mirror_record.local_directory_id,
            outgoing_record.local_directory_id
        );
        assert_eq!(store.mappings().unwrap().len(), 2);
        assert_eq!(
            store.mapping_ids_for_share(share.share_id).unwrap(),
            vec![outgoing]
        );
    }

    #[test]
    fn share_can_move_onto_a_mirror_directory() {
        let mut store = store();
        let first = device(2);
        let second = device(3);
        add_device(&mut store, first);
        add_device(&mut store, second);

        let mirror = mapping(1);
        store
            .apply_listing(first, &listing(vec![info(mirror, "docs")]), 10)
            .unwrap();
        let accepted = store.accept_mapping(mirror, b"/mirror", 11).unwrap();
        let mirror_directory = accepted.local_directory_id.unwrap();

        let outgoing = mapping(2);
        let share = store
            .create_share(b"/shared", "共享", &[(second, outgoing)], 12)
            .unwrap();
        let moved = store
            .update_share(share.share_id, b"/mirror", "合并", 13)
            .unwrap();
        assert_eq!(moved.share_id, mirror_directory);
        assert_eq!(moved.root_path, b"/mirror");

        let outgoing_record = store.mapping(outgoing).unwrap().unwrap();
        assert_eq!(outgoing_record.local_root, b"/mirror");
        assert_eq!(outgoing_record.share_id, Some(mirror_directory));
        let mirror_record = store.mapping(mirror).unwrap().unwrap();
        assert_eq!(mirror_record.local_directory_id, Some(mirror_directory));
        assert_eq!(store.mappings().unwrap().len(), 2);
        assert!(store.directory(share.share_id).unwrap().is_none());
    }

    #[test]
    fn one_accepted_mirror_per_directory() {
        let mut store = store();
        let first = device(2);
        let second = device(3);
        add_device(&mut store, first);
        add_device(&mut store, second);

        let a = mapping(1);
        let b = mapping(2);
        store
            .apply_listing(first, &listing(vec![info(a, "a")]), 10)
            .unwrap();
        store
            .apply_listing(second, &listing(vec![info(b, "b")]), 11)
            .unwrap();
        store.accept_mapping(a, b"/shared", 12).unwrap();
        assert!(matches!(
            store.accept_mapping(b, b"/shared", 13),
            Err(StoreError::MappingRootConflict { .. })
        ));
    }

    #[test]
    fn share_root_change_keeps_identity_and_clears_state() {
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
        let directory = share.share_id;

        for id in [a, b] {
            store
                .connection
                .execute(
                    "INSERT INTO sync_state (mapping_id, path_key, size, mtime_ns, hash, synced_at)
                     VALUES (?1, ?2, 1, 0, ?3, 0)",
                    params![id.as_bytes().to_vec(), b"a.txt".to_vec(), vec![7_u8; 32]],
                )
                .unwrap();
        }
        store
            .connection
            .execute(
                "INSERT INTO hash_cache (directory_id, path_key, size, mtime_ns, hash, hashed_at)
                 VALUES (?1, ?2, 1, 0, ?3, 0)",
                params![directory, b"a.txt".to_vec(), vec![7_u8; 32]],
            )
            .unwrap();

        let changed = store
            .update_share(directory, b"/shared-new", "新名称", 20)
            .unwrap();
        assert_eq!(changed.share_id, directory);
        assert_eq!(changed.root_path, b"/shared-new");
        assert_eq!(changed.name, "新名称");
        for id in [a, b] {
            let record = store.mapping(id).unwrap().unwrap();
            assert_eq!(record.local_root, b"/shared-new");
            assert_eq!(record.name, "新名称");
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
        let cache: i64 = store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM hash_cache WHERE directory_id = ?1",
                [directory],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cache, 0, "移动目录后旧哈希缓存必须清空");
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
    fn change_mirror_root_revokes_old_grant_and_clears_baseline() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        store
            .apply_listing(peer, &listing(vec![info(id, "docs")]), 10)
            .unwrap();
        let accepted = store.accept_mapping(id, b"/a", 11).unwrap();
        let old_directory = accepted.local_directory_id.unwrap();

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
        assert_ne!(record.local_directory_id, Some(old_directory));

        let baselines: i64 = store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sync_state WHERE mapping_id = ?1",
                [id.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(baselines, 0, "旧目录的基线必须清空");

        let revoked: Option<i64> = store
            .connection
            .query_row(
                "SELECT revoked_at FROM grants WHERE peer_device_id = ?1 ORDER BY grant_id DESC LIMIT 1",
                [peer.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
            .flatten();
        assert!(revoked.is_none(), "新授权不应撤销");
        let previous: Option<i64> = store
            .connection
            .query_row(
                "SELECT revoked_at FROM grants WHERE peer_device_id = ?1 ORDER BY grant_id ASC LIMIT 1",
                [peer.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
            .flatten();
        assert!(previous.is_some(), "旧目录的授权必须撤销");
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
        assert!(!record.accepted);
        assert!(!record.grant_revoked);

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
        assert_eq!(change.missing, 1);
        assert_eq!(store.mapping(id).unwrap().unwrap().missing_listings, 1);

        let change = store.apply_listing(peer, &listing(Vec::new()), 13).unwrap();
        assert_eq!(change.deleted, 1);
        assert_eq!(change.missing, 0);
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
    fn duplicate_outgoing_root_is_rejected() {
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
    fn local_directory_lifecycle_pause_resume_and_remove() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let added = store.add_local_directory(b"/mine", "我的", 10).unwrap();
        assert_eq!(added.directory_id, 1);
        assert!(!added.published);
        let again = store.add_local_directory(b"/mine", "", 11).unwrap();
        assert_eq!(again.directory_id, added.directory_id);
        assert_eq!(again.name, "我的");
        let updated = store
            .update_local_directory(added.directory_id, b"/mine2", "改名", 12)
            .unwrap();
        assert_eq!(updated.local_path.as_deref(), Some(&b"/mine2"[..]));
        assert_eq!(updated.name, "改名");

        let outgoing = mapping(1);
        store
            .create_share(b"/mine2", "改名", &[(peer, outgoing)], 13)
            .unwrap();
        store.revoke_share(added.directory_id, 14).unwrap();
        assert!(store.mapping(outgoing).unwrap().unwrap().grant_revoked);
        store.resume_share(added.directory_id, 15).unwrap();
        assert!(!store.share(added.directory_id).unwrap().unwrap().paused);
        assert!(!store.mapping(outgoing).unwrap().unwrap().grant_revoked);

        assert!(matches!(
            store.remove_local_directory(added.directory_id, 16),
            Err(StoreError::DirectoryNotRemovable { .. })
        ));
        store.revoke_share(added.directory_id, 17).unwrap();
        store
            .remove_local_directory(added.directory_id, 18)
            .unwrap();
        assert!(store.directory(added.directory_id).unwrap().is_none());
        assert!(store.mappings().unwrap().is_empty());
    }

    #[test]
    fn revoke_and_delete_share() {
        let mut store = store();
        let peer = device(2);
        add_device(&mut store, peer);

        let id = mapping(1);
        let share = store
            .create_share(b"/shared", "docs", &[(peer, id)], 10)
            .unwrap();

        store.revoke_share(share.share_id, 20).unwrap();
        assert!(store.share(share.share_id).unwrap().unwrap().paused);
        assert!(store.mapping(id).unwrap().unwrap().grant_revoked);
        // 暂停期间仍可改名 / 改路径，但不能借此恢复授权。
        let moved = store
            .change_share_root(share.share_id, b"/blocked", 21)
            .unwrap();
        assert!(moved.paused);
        assert!(store.mapping(id).unwrap().unwrap().grant_revoked);

        store.delete_share(share.share_id, 30).unwrap();
        assert!(store.shares().unwrap().is_empty());
        assert!(store.mappings().unwrap().is_empty());
        assert!(store.directory(share.share_id).unwrap().is_none());
    }
}
