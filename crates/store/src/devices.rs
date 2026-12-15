//! 信任库：`devices` 表的读写。
//!
//! 只服务于"这台设备是否可信、上次何时见过"；授权（`grants`）与映射（`mappings`）
//! 属于 M3，本模块不提前实现。

use localsync_proto::DeviceId;
use rusqlite::{OptionalExtension, Row};

use crate::{Result, Store, StoreError};

/// 信任状态，与 `devices.trust_state` 的取值一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    /// 待配对：只允许触发配对流程。
    Pending = 0,
    /// 已信任：免打扰连接。
    Trusted = 1,
    /// 已撤销：必须重新配对。
    Revoked = 2,
}

impl TrustState {
    fn from_int(value: i64) -> Result<Self> {
        match value {
            0 => Ok(Self::Pending),
            1 => Ok(Self::Trusted),
            2 => Ok(Self::Revoked),
            other => Err(StoreError::CorruptRow {
                column: "trust_state",
                detail: format!("未知取值 {other}"),
            }),
        }
    }

    const fn as_int(self) -> i64 {
        self as i64
    }
}

/// 一条设备记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRecord {
    /// 设备 ID（SPKI 指纹）。
    pub device_id: DeviceId,
    /// SubjectPublicKeyInfo 公钥字节，用于 M2 的 SPKI 固定与短码派生。
    pub public_key: Vec<u8>,
    /// 展示名。
    pub display_name: String,
    /// 信任状态。
    pub trust_state: TrustState,
    /// 配对完成时间（Unix 毫秒）。
    pub paired_at: Option<i64>,
    /// 最近成功连接时间。
    pub last_seen_at: Option<i64>,
    /// 最近成功连接地址。
    pub last_addr: Option<String>,
    /// 首次入库时间。
    pub created_at: i64,
}

/// 新设备入库的入参。
#[derive(Debug, Clone)]
pub struct NewDevice {
    /// 设备 ID。
    pub device_id: DeviceId,
    /// 公钥字节（32~128 字节）。
    pub public_key: Vec<u8>,
    /// 展示名（≤64 字符）。
    pub display_name: String,
    /// 初始信任状态。
    pub trust_state: TrustState,
    /// 入库时间（Unix 毫秒）。
    pub now_ms: i64,
}

const COLUMNS: &str = "device_id, public_key, display_name, trust_state, paired_at, last_seen_at, last_addr, created_at";

impl Store {
    /// 插入或更新设备。已存在的设备只刷新公钥与展示名，**不覆盖**信任状态与配对时间。
    pub fn upsert_device(&mut self, device: &NewDevice) -> Result<()> {
        upsert(&self.connection, device)
    }

    /// 记录一次连接：设备不存在则以 `Pending` 入库，刷新名称 / 公钥 / 最近连接，
    /// 返回**现有**信任状态（不会被本次连接改写）。
    ///
    /// 客户端与服务端都在握手成功后调用：待配对设备因此能出现在信任库里，
    /// 后续 `pair` 只需把状态改成 `Trusted`。
    pub fn note_connection(
        &mut self,
        device: &NewDevice,
        addr: &str,
        now_ms: i64,
    ) -> Result<TrustState> {
        let tx = self.connection.transaction()?;
        upsert(&tx, device)?;
        tx.execute(
            "UPDATE devices SET last_seen_at = ?2, last_addr = ?3 WHERE device_id = ?1",
            rusqlite::params![device.device_id.as_bytes().to_vec(), now_ms, addr],
        )?;
        let trust_state: i64 = tx.query_row(
            "SELECT trust_state FROM devices WHERE device_id = ?1",
            [device.device_id.as_bytes().to_vec()],
            |row| row.get(0),
        )?;
        tx.commit()?;
        TrustState::from_int(trust_state)
    }

    /// 配对成功：入库并以同一事务转为 `Trusted`（写 `paired_at` 与最近连接地址）。
    pub fn pair_device(&mut self, device: &NewDevice, addr: &str, now_ms: i64) -> Result<()> {
        let tx = self.connection.transaction()?;
        upsert(&tx, device)?;
        let changed = tx.execute(
            "UPDATE devices
                SET trust_state = 1,
                    paired_at = COALESCE(paired_at, ?2),
                    last_seen_at = ?2,
                    last_addr = ?3
              WHERE device_id = ?1",
            rusqlite::params![device.device_id.as_bytes().to_vec(), now_ms, addr],
        )?;
        if changed == 0 {
            return Err(StoreError::UnknownDevice {
                device_id: device.device_id.to_hex(),
            });
        }
        tx.commit()?;
        Ok(())
    }

    /// 按设备 ID 取一条记录。
    pub fn device(&self, device_id: DeviceId) -> Result<Option<DeviceRecord>> {
        let record = self
            .connection
            .query_row(
                &format!("SELECT {COLUMNS} FROM devices WHERE device_id = ?1"),
                [device_id.as_bytes().to_vec()],
                map_row,
            )
            .optional()?;
        Ok(record)
    }

    /// 列出全部设备（按最近连接时间倒序，从未连接过的排最后）。
    pub fn devices(&self) -> Result<Vec<DeviceRecord>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {COLUMNS} FROM devices ORDER BY last_seen_at IS NULL, last_seen_at DESC, created_at ASC"
        ))?;
        let records = statement
            .query_map([], map_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(records)
    }

    /// 改变信任状态。转为 `Trusted` 时记录配对时间。
    pub fn set_trust(&mut self, device_id: DeviceId, state: TrustState, now_ms: i64) -> Result<()> {
        let changed = self.connection.execute(
            "UPDATE devices
                SET trust_state = ?2,
                    paired_at = CASE WHEN ?2 = 1 THEN COALESCE(paired_at, ?3) ELSE paired_at END
              WHERE device_id = ?1",
            rusqlite::params![device_id.as_bytes().to_vec(), state.as_int(), now_ms],
        )?;

        if changed == 0 {
            return Err(StoreError::UnknownDevice {
                device_id: device_id.to_hex(),
            });
        }
        Ok(())
    }

    /// 更新已有设备的展示名（对端在会话中改名时用）。
    ///
    /// 返回是否真的改到了行：设备尚未入库时返回 `false`，由后续握手 / 配对入库。
    pub fn update_device_display_name(
        &mut self,
        device_id: DeviceId,
        display_name: &str,
    ) -> Result<bool> {
        validate_display_name(display_name)?;
        let changed = self.connection.execute(
            "UPDATE devices SET display_name = ?2
              WHERE device_id = ?1 AND display_name <> ?2",
            rusqlite::params![device_id.as_bytes().to_vec(), display_name],
        )?;
        Ok(changed > 0)
    }

    /// 记录最近一次成功连接。
    pub fn mark_seen(&mut self, device_id: DeviceId, addr: &str, now_ms: i64) -> Result<()> {
        let changed = self.connection.execute(
            "UPDATE devices SET last_seen_at = ?2, last_addr = ?3 WHERE device_id = ?1",
            rusqlite::params![device_id.as_bytes().to_vec(), now_ms, addr],
        )?;

        if changed == 0 {
            return Err(StoreError::UnknownDevice {
                device_id: device_id.to_hex(),
            });
        }
        Ok(())
    }

    /// 删除设备（级联清理授权与映射）。
    pub fn remove_device(&mut self, device_id: DeviceId) -> Result<()> {
        self.connection.execute(
            "DELETE FROM devices WHERE device_id = ?1",
            [device_id.as_bytes().to_vec()],
        )?;
        Ok(())
    }
}

fn upsert(connection: &rusqlite::Connection, device: &NewDevice) -> Result<()> {
    validate(&device.public_key, &device.display_name)?;

    connection.execute(
        "INSERT INTO devices (device_id, public_key, display_name, trust_state, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(device_id) DO UPDATE SET
             public_key = excluded.public_key,
             display_name = excluded.display_name",
        rusqlite::params![
            device.device_id.as_bytes().to_vec(),
            device.public_key,
            device.display_name,
            device.trust_state.as_int(),
            device.now_ms,
        ],
    )?;
    Ok(())
}

fn validate(public_key: &[u8], display_name: &str) -> Result<()> {
    if public_key.len() < 32 || public_key.len() > 128 {
        return Err(StoreError::InvalidDeviceField {
            field: "public_key",
            detail: format!("长度 {} 不在 32..=128", public_key.len()),
        });
    }
    validate_display_name(display_name)
}

fn validate_display_name(display_name: &str) -> Result<()> {
    if display_name.chars().count() > 64 {
        return Err(StoreError::InvalidDeviceField {
            field: "display_name",
            detail: format!("长度 {} > 64", display_name.chars().count()),
        });
    }
    Ok(())
}

fn map_row(row: &Row<'_>) -> rusqlite::Result<DeviceRecord> {
    let device_id: Vec<u8> = row.get(0)?;
    let device_id = DeviceId::try_from(device_id.as_slice()).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, Box::new(error))
    })?;

    let trust_state: i64 = row.get(3)?;
    let trust_state = TrustState::from_int(trust_state).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })?;

    Ok(DeviceRecord {
        device_id,
        public_key: row.get(1)?,
        display_name: row.get(2)?,
        trust_state,
        paired_at: row.get(4)?,
        last_seen_at: row.get(5)?,
        last_addr: row.get(6)?,
        created_at: row.get(7)?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn device(seed: u8) -> DeviceId {
        DeviceId::from_bytes([seed; 32])
    }

    fn new_device(seed: u8, name: &str) -> NewDevice {
        NewDevice {
            device_id: device(seed),
            public_key: vec![seed; 44],
            display_name: name.to_owned(),
            trust_state: TrustState::Pending,
            now_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn inserts_and_reads_back() {
        let mut store = Store::open_in_memory().unwrap();
        store.upsert_device(&new_device(1, "笔记本")).unwrap();

        let record = store.device(device(1)).unwrap().unwrap();
        assert_eq!(record.display_name, "笔记本");
        assert_eq!(record.trust_state, TrustState::Pending);
        assert_eq!(record.public_key, vec![1_u8; 44]);
        assert_eq!(record.paired_at, None);

        assert!(store.device(device(9)).unwrap().is_none());
    }

    #[test]
    fn upsert_refreshes_name_but_keeps_trust() {
        let mut store = Store::open_in_memory().unwrap();
        store.upsert_device(&new_device(1, "旧名")).unwrap();
        store
            .set_trust(device(1), TrustState::Trusted, 1_700_000_001_000)
            .unwrap();

        store.upsert_device(&new_device(1, "新名")).unwrap();
        let record = store.device(device(1)).unwrap().unwrap();

        assert_eq!(record.display_name, "新名");
        assert_eq!(
            record.trust_state,
            TrustState::Trusted,
            "重复入库不得把已信任设备打回待配对"
        );
        assert_eq!(record.paired_at, Some(1_700_000_001_000));
    }

    #[test]
    fn trust_transitions() {
        let mut store = Store::open_in_memory().unwrap();
        store.upsert_device(&new_device(2, "phone")).unwrap();

        store
            .set_trust(device(2), TrustState::Trusted, 100)
            .unwrap();
        store
            .set_trust(device(2), TrustState::Revoked, 200)
            .unwrap();

        let record = store.device(device(2)).unwrap().unwrap();
        assert_eq!(record.trust_state, TrustState::Revoked);
        assert_eq!(record.paired_at, Some(100), "撤销不清除配对历史");

        assert!(matches!(
            store.set_trust(device(3), TrustState::Trusted, 300),
            Err(StoreError::UnknownDevice { .. })
        ));
    }

    #[test]
    fn lists_most_recent_first() {
        let mut store = Store::open_in_memory().unwrap();
        store.upsert_device(&new_device(1, "a")).unwrap();
        store.upsert_device(&new_device(2, "b")).unwrap();
        store.upsert_device(&new_device(3, "c")).unwrap();

        store
            .mark_seen(device(2), "192.168.1.2:5000", 2_000)
            .unwrap();
        store
            .mark_seen(device(1), "192.168.1.1:5000", 1_000)
            .unwrap();

        let order: Vec<String> = store
            .devices()
            .unwrap()
            .into_iter()
            .map(|device| device.display_name)
            .collect();
        assert_eq!(order, vec!["b", "a", "c"]);
    }

    #[test]
    fn mark_seen_updates_address() {
        let mut store = Store::open_in_memory().unwrap();
        store.upsert_device(&new_device(4, "d")).unwrap();
        store.mark_seen(device(4), "10.0.0.4:9000", 42).unwrap();

        let record = store.device(device(4)).unwrap().unwrap();
        assert_eq!(record.last_seen_at, Some(42));
        assert_eq!(record.last_addr.as_deref(), Some("10.0.0.4:9000"));
    }

    #[test]
    fn rejects_invalid_fields() {
        let mut store = Store::open_in_memory().unwrap();

        let mut short_key = new_device(5, "x");
        short_key.public_key = vec![0_u8; 31];
        assert!(matches!(
            store.upsert_device(&short_key),
            Err(StoreError::InvalidDeviceField {
                field: "public_key",
                ..
            })
        ));

        let long_name = new_device(6, &"名".repeat(65));
        assert!(matches!(
            store.upsert_device(&long_name),
            Err(StoreError::InvalidDeviceField {
                field: "display_name",
                ..
            })
        ));
    }

    #[test]
    fn remove_device_cleans_up() {
        let mut store = Store::open_in_memory().unwrap();
        store.upsert_device(&new_device(7, "gone")).unwrap();
        store.remove_device(device(7)).unwrap();
        assert!(store.device(device(7)).unwrap().is_none());
        assert!(store.devices().unwrap().is_empty());
    }

    #[test]
    fn note_connection_registers_pending_device_and_keeps_trust() {
        let mut store = Store::open_in_memory().unwrap();

        let state = store
            .note_connection(&new_device(8, "未配对"), "10.0.0.8:9000", 100)
            .unwrap();
        assert_eq!(state, TrustState::Pending);
        let record = store.device(device(8)).unwrap().unwrap();
        assert_eq!(record.last_addr.as_deref(), Some("10.0.0.8:9000"));
        assert_eq!(record.last_seen_at, Some(100));

        store
            .pair_device(&new_device(8, "未配对"), "10.0.0.8:9000", 200)
            .unwrap();
        let record = store.device(device(8)).unwrap().unwrap();
        assert_eq!(record.paired_at, Some(200));
        assert_eq!(record.last_addr.as_deref(), Some("10.0.0.8:9000"));

        let state = store
            .note_connection(&new_device(8, "改名"), "10.0.0.9:9000", 300)
            .unwrap();
        assert_eq!(state, TrustState::Trusted, "再次连接不得改变信任状态");
        let record = store.device(device(8)).unwrap().unwrap();
        assert_eq!(record.display_name, "改名");
        assert_eq!(record.paired_at, Some(200));
        assert_eq!(record.last_addr.as_deref(), Some("10.0.0.9:9000"));
    }

    #[test]
    fn update_device_display_name_only_touches_existing_rows() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .pair_device(&new_device(10, "旧名"), "10.0.0.10:9000", 100)
            .unwrap();

        assert!(
            store
                .update_device_display_name(device(10), "工作机")
                .unwrap()
        );
        let record = store.device(device(10)).unwrap().unwrap();
        assert_eq!(record.display_name, "工作机");
        assert_eq!(record.trust_state, TrustState::Trusted);
        assert_eq!(record.paired_at, Some(100));

        // 同名不再报告变化；未入库设备不凭空插入。
        assert!(
            !store
                .update_device_display_name(device(10), "工作机")
                .unwrap()
        );
        assert!(
            !store
                .update_device_display_name(device(11), "未知")
                .unwrap()
        );
        assert!(store.device(device(11)).unwrap().is_none());
    }

    #[test]
    fn pair_device_sets_trust_and_pairing_time_once() {
        let mut store = Store::open_in_memory().unwrap();

        store
            .pair_device(&new_device(9, "新设备"), "10.0.0.9:9000", 1_000)
            .unwrap();
        let record = store.device(device(9)).unwrap().unwrap();
        assert_eq!(record.trust_state, TrustState::Trusted);
        assert_eq!(record.paired_at, Some(1_000));
        assert_eq!(record.last_seen_at, Some(1_000));
        assert_eq!(record.last_addr.as_deref(), Some("10.0.0.9:9000"));

        // 已配对设备再次配对：保留最早的配对时间，刷新最近连接。
        store
            .pair_device(&new_device(9, "新设备"), "10.0.0.10:9000", 2_000)
            .unwrap();
        let record = store.device(device(9)).unwrap().unwrap();
        assert_eq!(record.paired_at, Some(1_000));
        assert_eq!(record.last_addr.as_deref(), Some("10.0.0.10:9000"));
    }
}
