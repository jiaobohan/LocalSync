//! 文件监听：把映射根下的变化报告为脏路径。
//!
//! 规格：`doc/Design.md`「变更检测」、`doc/StateMachine.md`「会话状态机」。定位：
//!
//! - 本模块只负责"哪个路径变了"，不扫描、不哈希、不判定差异；
//! - 事件只用于触发增量刷新与给对端的 `ChangesHint`；**正确性地板仍是全扫**
//!   （监听漏报、队列溢出、watch 上限都会由调用方按全扫兜底）；
//! - 平台差异（`inotify` / `ReadDirectoryChangesW`）集中在本模块，业务层只见 [`Watcher`]。
//!
//! 监听不可用时返回 [`crate::PlatformError::WatchUnavailable`]，调用方降级为
//! "每次刷新全扫"——不会因此漏判。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

/// 兜底全扫的建议间隔（监听不可用或事件洪峰时）。
pub const WATCH_FALLBACK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// 映射根的文件监听。`Drop` 时停止后台线程。
#[derive(Debug)]
pub struct Watcher {
    receiver: Receiver<PathBuf>,
    // 只为 `Drop` 而持有：停止后台线程。
    _backend: backend::Backend,
}

impl Watcher {
    /// 取一条待处理事件（非阻塞）。
    #[must_use]
    pub fn try_recv(&self) -> Option<PathBuf> {
        self.receiver.try_recv().ok()
    }

    /// 取走当前已排队的全部事件（去重由调用方完成）。
    #[must_use]
    pub fn drain(&self) -> Vec<PathBuf> {
        self.receiver.try_iter().collect()
    }
}

/// 开始监听 `root`（递归）。
///
/// `root` 必须已存在且是目录；不跟随符号链接。
pub fn watch(root: &Path) -> crate::Result<Watcher> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let backend = backend::start(root, sender)?;
    Ok(Watcher {
        receiver,
        _backend: backend,
    })
}

#[cfg(unix)]
mod backend {
    use std::{
        collections::HashMap,
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt as _,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc::Sender,
        },
        thread,
        time::Duration,
    };

    use rustix::{
        fd::OwnedFd,
        fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
        io::Errno,
    };

    use crate::{PlatformError, Result};

    const FLAGS: WatchFlags = WatchFlags::CREATE
        .union(WatchFlags::DELETE)
        .union(WatchFlags::MODIFY)
        .union(WatchFlags::ATTRIB)
        .union(WatchFlags::MOVED_FROM)
        .union(WatchFlags::MOVED_TO)
        .union(WatchFlags::DELETE_SELF)
        .union(WatchFlags::MOVE_SELF);

    /// Linux / Android 后端：inotify + 后台线程轮询（50ms 粒度）。
    pub(super) struct Backend {
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl std::fmt::Debug for Backend {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("InotifyBackend").finish_non_exhaustive()
        }
    }

    impl Drop for Backend {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(super) fn start(root: &Path, sender: Sender<PathBuf>) -> Result<Backend> {
        let inotify = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
            .map_err(|error| unavailable(error.to_string()))?;
        let mut watches: HashMap<i32, PathBuf> = HashMap::new();
        add_tree(&inotify, root, &mut watches)?;

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("localsync-watch".to_owned())
            .spawn(move || run(inotify, watches, sender, thread_stop))
            .map_err(|error| unavailable(error.to_string()))?;

        Ok(Backend {
            stop,
            thread: Some(thread),
        })
    }

    fn run(
        inotify: OwnedFd,
        mut watches: HashMap<i32, PathBuf>,
        sender: Sender<PathBuf>,
        stop: Arc<AtomicBool>,
    ) {
        let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 16 * 1024];
        while !stop.load(Ordering::Relaxed) {
            let mut got_events = false;
            {
                let mut reader = inotify::Reader::new(&inotify, &mut buffer);
                loop {
                    let event = match reader.next() {
                        Ok(event) => event,
                        Err(Errno::AGAIN) => break,
                        Err(_) => return,
                    };
                    got_events = true;

                    let Some(directory) = watches.get(&event.wd()).cloned() else {
                        continue;
                    };
                    let flags = event.events();
                    let path = match event.file_name() {
                        Some(name) => directory.join(os_str(name)),
                        None => directory.clone(),
                    };

                    if flags.contains(ReadFlags::ISDIR)
                        && (flags.contains(ReadFlags::CREATE)
                            || flags.contains(ReadFlags::MOVED_TO))
                    {
                        let _ = add_tree(&inotify, &path, &mut watches);
                    }
                    if flags.contains(ReadFlags::IGNORED) {
                        watches.remove(&event.wd());
                    }

                    if sender.send(path).is_err() {
                        return;
                    }
                }
            }
            if !got_events {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    /// 为 `root` 及全部子目录添加 watch（不跟随符号链接）。
    fn add_tree(inotify: &OwnedFd, root: &Path, watches: &mut HashMap<i32, PathBuf>) -> Result<()> {
        let mut stack = vec![root.to_path_buf()];
        while let Some(directory) = stack.pop() {
            match inotify::add_watch(inotify, &directory, FLAGS) {
                Ok(wd) => {
                    watches.insert(wd, directory.clone());
                }
                Err(error) => {
                    // 根目录失败才是致命错误；子目录权限不足只影响该子树，
                    // 由调用方的全扫兜底。
                    if directory == root {
                        return Err(unavailable(error.to_string()));
                    }
                    continue;
                }
            }
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    stack.push(entry.path());
                }
            }
        }
        Ok(())
    }

    fn os_str(name: &CStr) -> &OsStr {
        OsStr::from_bytes(name.to_bytes())
    }

    fn unavailable(detail: String) -> PlatformError {
        PlatformError::WatchUnavailable {
            detail: format!("inotify：{detail}"),
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod backend {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt as _, OsStringExt as _},
        path::{Path, PathBuf},
        ptr,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc::Sender,
        },
        thread,
    };

    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
            FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION,
            FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
            FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            ReadDirectoryChangesW,
        },
        System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject},
    };

    use crate::{PlatformError, Result};

    const FILTERS: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_ATTRIBUTES
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_CREATION;
    /// `ERROR_IO_PENDING`
    const ERROR_IO_PENDING: u32 = 997;

    /// Windows 后端：overlapped `ReadDirectoryChangesW`（递归）+ 可取消的后台线程。
    pub(super) struct Backend {
        handle: Arc<Handle>,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl std::fmt::Debug for Backend {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ReadDirectoryChangesBackend")
                .finish_non_exhaustive()
        }
    }

    impl Drop for Backend {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // 取消挂起的 overlapped 操作，再等线程退出。
            self.handle.cancel();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            self.handle.close();
        }
    }

    /// 目录句柄 + 事件句柄。只在本模块内跨线程使用。
    struct Handle {
        directory: std::sync::Mutex<Option<HANDLE>>,
        event: std::sync::Mutex<Option<HANDLE>>,
    }

    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}

    impl std::fmt::Debug for Handle {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ReadDirectoryChangesHandle")
                .finish_non_exhaustive()
        }
    }

    impl Handle {
        fn directory(&self) -> Option<HANDLE> {
            match self.directory.lock() {
                Ok(guard) => *guard,
                Err(poisoned) => *poisoned.into_inner(),
            }
        }

        fn event(&self) -> Option<HANDLE> {
            match self.event.lock() {
                Ok(guard) => *guard,
                Err(poisoned) => *poisoned.into_inner(),
            }
        }

        fn cancel(&self) {
            if let Some(directory) = self.directory() {
                // SAFETY: 句柄在本结构关闭前一直有效；取消全部挂起 I/O 是幂等的。
                unsafe {
                    CancelIoEx(directory, ptr::null());
                }
            }
        }

        fn close(&self) {
            {
                let mut directory = match self.directory.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if let Some(handle) = directory.take()
                    && handle != INVALID_HANDLE_VALUE
                {
                    // SAFETY: 句柄由本结构独占持有，只在这里关闭一次。
                    unsafe {
                        CloseHandle(handle);
                    }
                }
            }
            {
                let mut event = match self.event.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if let Some(handle) = event.take()
                    && handle != INVALID_HANDLE_VALUE
                {
                    // SAFETY: 同上。
                    unsafe {
                        CloseHandle(handle);
                    }
                }
            }
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            self.close();
        }
    }

    pub(super) fn start(root: &Path, sender: Sender<PathBuf>) -> Result<Backend> {
        let wide: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` 以 NUL 结尾；参数均为值类型，句柄由返回值持有。
        let directory = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if directory == INVALID_HANDLE_VALUE {
            return Err(PlatformError::WatchUnavailable {
                detail: format!("ReadDirectoryChangesW：无法打开目录 {}", root.display()),
            });
        }

        // SAFETY: 手工重置事件；无安全属性，返回的句柄由本结构持有并关闭。
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            // SAFETY: 上面刚创建并独占。
            unsafe {
                CloseHandle(directory);
            }
            return Err(PlatformError::WatchUnavailable {
                detail: "CreateEventW 失败".to_owned(),
            });
        }

        let handle = Arc::new(Handle {
            directory: std::sync::Mutex::new(Some(directory)),
            event: std::sync::Mutex::new(Some(event)),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread_handle = Arc::clone(&handle);
        let thread_stop = Arc::clone(&stop);
        let root = root.to_path_buf();
        let thread = thread::Builder::new()
            .name("localsync-watch".to_owned())
            .spawn(move || run(&thread_handle, &root, &sender, &thread_stop))
            .map_err(|error| PlatformError::WatchUnavailable {
                detail: error.to_string(),
            })?;

        Ok(Backend {
            handle,
            stop,
            thread: Some(thread),
        })
    }

    #[allow(unsafe_code)]
    fn run(handle: &Handle, root: &Path, sender: &Sender<PathBuf>, stop: &AtomicBool) {
        let (Some(directory), Some(event)) = (handle.directory(), handle.event()) else {
            return;
        };
        let mut buffer = vec![0_u8; 64 * 1024];

        while !stop.load(Ordering::Relaxed) {
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event;
            // 必须在发起新操作前重置：操作可能在调用返回前就完成并点亮事件。
            // SAFETY: 事件句柄由本线程持有。
            unsafe {
                ResetEvent(event);
            }

            // SAFETY: 句柄有效；缓冲区在整个调用完成前有效；overlapped 指向栈上结构，
            // 完成（或被取消）后才会离开本轮循环。异步调用的 lpBytesReturned 必须为 null。
            let ok = unsafe {
                ReadDirectoryChangesW(
                    directory,
                    buffer.as_mut_ptr().cast(),
                    u32::try_from(buffer.len()).unwrap_or(u32::MAX),
                    1,
                    FILTERS,
                    ptr::null_mut(),
                    &mut overlapped,
                    None,
                )
            };
            if ok == 0 {
                // SAFETY: GetLastError 无参数。
                let error = unsafe { GetLastError() };
                if error != ERROR_IO_PENDING {
                    return;
                }
            }

            // 事件可能已在本轮等待前点亮；超时用于定期检查退出标志。
            loop {
                if stop.load(Ordering::Relaxed) {
                    // SAFETY: 取消同一句柄上的挂起 I/O；overlapped 仍在本栈上。
                    unsafe {
                        CancelIoEx(directory, &overlapped);
                    }
                    break;
                }
                // SAFETY: 事件句柄有效；50ms 超时用于检查退出标志。
                let wait = unsafe { WaitForSingleObject(event, 50) };
                if wait == WAIT_OBJECT_0 {
                    break;
                }
                if wait == WAIT_TIMEOUT {
                    continue;
                }
                return;
            }

            let mut transferred = 0_u32;
            // SAFETY: overlapped 已就绪（完成或取消），结果写入本地变量。
            let completed =
                unsafe { GetOverlappedResult(directory, &overlapped, &mut transferred, 1) };
            if completed == 0 {
                // 取消 / 关闭句柄都会走到这里；退出即可。
                return;
            }
            let returned = transferred;

            if stop.load(Ordering::Relaxed) {
                return;
            }
            if returned == 0 {
                continue;
            }

            // SAFETY: 缓冲区由系统写入 `returned` 字节，内部是
            // FILE_NOTIFY_INFORMATION 链表；偏移由系统给出且不越界。
            unsafe {
                let base = buffer.as_ptr();
                let mut offset = 0_usize;
                loop {
                    let info = &*base.add(offset).cast::<FILE_NOTIFY_INFORMATION>();
                    let name_len = (info.FileNameLength / 2) as usize;
                    let name_units = std::slice::from_raw_parts(info.FileName.as_ptr(), name_len);
                    let path = root.join(PathBuf::from(OsString::from_wide(name_units)));
                    if sender.send(path).is_err() {
                        return;
                    }
                    if info.NextEntryOffset == 0 {
                        break;
                    }
                    offset += info.NextEntryOffset as usize;
                }
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod backend {
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::Sender;

    use crate::{PlatformError, Result};

    #[derive(Debug)]
    pub(super) struct Backend;

    pub(super) fn start(_root: &Path, _sender: Sender<PathBuf>) -> Result<Backend> {
        Err(PlatformError::WatchUnavailable {
            detail: "当前平台未实现文件监听".to_owned(),
        })
    }
}
