//! 原生窗口外观适配：标题栏跟随应用深浅色。
//!
//! 平台差异集中在本 crate；界面层只传原始窗口句柄，不引入平台类型。
//!
//! Windows 的 Win32 标题栏默认不跟随应用主题，需要显式打开
//! `DWMWA_USE_IMMERSIVE_DARK_MODE`（Windows 10 1809 起）。Linux / Android
//! 的标题栏由桌面环境绘制，应用侧无操作。

/// 让原生窗口标题栏跟随主题。
///
/// - Windows：依次尝试 `DWMWA_USE_IMMERSIVE_DARK_MODE`（20，Win10 20H1+）
///   与旧属性号 19（1809）；两者都失败时返回 `false`；
/// - 其它平台：标题栏由桌面环境统一绘制，直接返回 `false`。
///
/// 句柄来自界面层当前窗口；非法句柄不会 panic，只是返回 `false`，界面继续
/// 使用系统默认标题栏。返回值表示是否已由平台层处理，不参与业务逻辑。
#[must_use]
pub fn set_dark_title_bar(raw_handle: isize, dark: bool) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::Graphics::Dwm::{
            DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
        };

        if raw_handle == 0 {
            return false;
        }
        let value: i32 = i32::from(dark);
        let size = u32::try_from(std::mem::size_of_val(&value)).unwrap_or(0);
        // SAFETY: 句柄由界面层从当前进程的 winit 窗口取得；属性缓冲区指向
        // 有效的栈内存，大小与 DWM 约定的 `BOOL` 一致。
        #[allow(unsafe_code)]
        let set = |attribute: u32| unsafe {
            DwmSetWindowAttribute(
                raw_handle as HWND,
                attribute,
                std::ptr::from_ref(&value).cast(),
                size,
            )
        };
        // 20 是 Win10 20H1+ 的属性号；1809–1909 只认 19。
        set(DWMWA_USE_IMMERSIVE_DARK_MODE.unsigned_abs()) >= 0 || set(19) >= 0
    }
    #[cfg(not(windows))]
    {
        let _ = (raw_handle, dark);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非法句柄不能 panic；界面层在无原生窗口（测试后端）时也会走到这里。
    #[test]
    fn invalid_handle_is_a_no_op() {
        assert!(!set_dark_title_bar(0, true));
        assert!(!set_dark_title_bar(0, false));
    }
}
