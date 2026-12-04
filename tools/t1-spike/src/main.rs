fn main() -> Result<(), slint::PlatformError> {
    println!("T1 探针（桌面）：mtime / 监听使用临时目录");
    localsync_t1_spike::ui::run()
}
