//! 私钥字节的封装与解封装。
//!
//! Windows 用 DPAPI（当前用户），Unix 依赖文件权限（见 [`crate::storage`]）。
//! 这里的函数只处理字节，不碰路径也不做日志。

#[cfg(windows)]
mod imp {
    use std::ptr;

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    use crate::{PlatformError, Result};

    /// 把明文封装为 DPAPI 密文（绑定当前 Windows 用户）。
    ///
    /// 这是本仓库唯一的 `unsafe` 边界：`windows-sys` 的 FFI 调用与
    /// `LocalFree` 释放，输入输出都在本次调用内拷贝完成。
    #[allow(unsafe_code)]
    pub(crate) fn protect(plaintext: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plaintext);
        let mut output = empty_blob();

        // SAFETY: `input` 指向本函数内有效的明文；`output` 由 DPAPI 分配，
        // 成功后立即拷贝并在 `take_output` 中释放。没有跨调用保存的指针。
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(PlatformError::Protect {
                detail: std::io::Error::last_os_error().to_string(),
            });
        }
        // SAFETY: DPAPI 成功时 `output.pbData` 指向 `output.cbData` 字节的有效缓冲。
        Ok(unsafe { take_output(output) })
    }

    /// 解开 DPAPI 密文。
    #[allow(unsafe_code)]
    pub(crate) fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>> {
        let input = blob(ciphertext);
        let mut output = empty_blob();
        let mut description = ptr::null_mut();

        // SAFETY: 同 `protect`；`description` 由 DPAPI 分配，紧接着释放。
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                &mut description,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if !description.is_null() {
            // SAFETY: 非空即 DPAPI 分配的字符串，释放一次。
            unsafe {
                LocalFree(description.cast());
            }
        }
        if ok == 0 {
            return Err(PlatformError::Unprotect {
                detail: std::io::Error::last_os_error().to_string(),
            });
        }
        // SAFETY: 同 `protect`。
        Ok(unsafe { take_output(output) })
    }

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr().cast_mut(),
        }
    }

    const fn empty_blob() -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        }
    }

    /// 拷贝 DPAPI 输出并释放其内存。
    ///
    /// # Safety
    ///
    /// `blob.pbData` 必须指向 DPAPI 分配、尚未释放的 `blob.cbData` 字节。
    #[allow(unsafe_code)]
    unsafe fn take_output(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if blob.pbData.is_null() {
            return Vec::new();
        }
        let owned = if blob.cbData == 0 {
            Vec::new()
        } else {
            // SAFETY: 由调用方保证指针与长度有效。
            unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize) }.to_vec()
        };
        // SAFETY: 同一块内存只释放一次，释放后不再使用 `blob`。
        unsafe {
            LocalFree(blob.pbData.cast());
        }
        owned
    }
}

#[cfg(unix)]
mod imp {
    use crate::Result;

    /// Unix 上没有进程级密钥保护：依赖 `0700` 目录 + `0600` 文件。
    pub(crate) fn protect(plaintext: &[u8]) -> Result<Vec<u8>> {
        Ok(plaintext.to_vec())
    }

    /// 与 [`protect`] 对称，原样返回。
    pub(crate) fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>> {
        Ok(ciphertext.to_vec())
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    use crate::{PlatformError, Result};

    pub(crate) fn protect(_plaintext: &[u8]) -> Result<Vec<u8>> {
        Err(PlatformError::UnsupportedOs)
    }

    pub(crate) fn unprotect(_ciphertext: &[u8]) -> Result<Vec<u8>> {
        Err(PlatformError::UnsupportedOs)
    }
}

pub(crate) use imp::{protect, unprotect};
