//! `settings` 表：本机设置。
//!
//! 规格：`doc/Database.md` 第 9 表。本机偏好只存在本机，不参与对账、不跨设备同步；
//! 跨设备可见的展示名仍以握手时的 `Hello.device_name` 为准。
//!
//! 当前只有展示用设备名一项：默认值由边界层按系统主机名生成，用户改名后写这里，
//! 下次启动优先于默认值。

use rusqlite::{OptionalExtension, params};

use crate::{Result, Store, StoreError};

/// 本机设备名的 key。
const DEVICE_NAME: &str = "device_name";

/// 与 `devices.display_name` 同口径：最多 64 个字符。
const MAX_NAME_CHARS: usize = 64;

impl Store {
    /// 读取用户设置的本机设备名；没有设置过时为 `None`。
    pub fn device_name(&self) -> Result<Option<String>> {
        self.setting(DEVICE_NAME)
    }

    /// 保存本机设备名（覆盖旧值）。
    pub fn set_device_name(&mut self, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(StoreError::InvalidDeviceField {
                field: "device_name",
                detail: "不能为空".to_owned(),
            });
        }
        let chars = name.chars().count();
        if chars > MAX_NAME_CHARS {
            return Err(StoreError::InvalidDeviceField {
                field: "device_name",
                detail: format!("长度 {chars} > {MAX_NAME_CHARS}"),
            });
        }
        if name.chars().any(char::is_control) {
            return Err(StoreError::InvalidDeviceField {
                field: "device_name",
                detail: "含控制字符".to_owned(),
            });
        }
        self.set_setting(DEVICE_NAME, name)
    }

    /// 读取任意设置项；不存在时为 `None`。
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    /// 写入任意设置项（覆盖旧值）。
    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<()> {
        self.connection.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn device_name_round_trips() {
        let mut store = Store::open_in_memory().unwrap();
        assert_eq!(store.device_name().unwrap(), None);

        store.set_device_name("工作机").unwrap();
        assert_eq!(store.device_name().unwrap().as_deref(), Some("工作机"));

        // 覆盖而不是追加。
        store.set_device_name("客厅主机").unwrap();
        assert_eq!(store.device_name().unwrap().as_deref(), Some("客厅主机"));
        let rows: i64 = store
            .connection
            .query_row("SELECT COUNT(*) FROM settings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn device_name_rejects_empty_long_or_control_names() {
        let mut store = Store::open_in_memory().unwrap();
        for name in ["", "名".repeat(65).as_str(), "a\nb"] {
            match store.set_device_name(name) {
                Err(StoreError::InvalidDeviceField { field, .. }) => {
                    assert_eq!(field, "device_name");
                }
                other => panic!("期望拒绝非法设备名，实际 {other:?}"),
            }
        }
        assert_eq!(store.device_name().unwrap(), None, "非法值不得入库");
    }

    #[test]
    fn settings_survive_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "localsync-store-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("localsync.db");
        {
            let mut store = Store::open(&path).unwrap();
            store.set_device_name("书房电脑").unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.device_name().unwrap().as_deref(), Some("书房电脑"));
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
