fn main() {
    if let Err(error) = slint_build::compile("ui/main.slint") {
        panic!("编译 Slint UI 失败：{error}");
    }
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/theme.slint");
    println!("cargo:rerun-if-changed=ui/components.slint");
}
