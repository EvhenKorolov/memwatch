// Иконка, сведения о версии и манифест (чёткий текст на HiDPI).
fn main() {
    println!("cargo:rerun-if-changed=memwatch.manifest");
    println!("cargo:rerun-if-changed=assets/memwatch.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon_with_id("assets/memwatch.ico", "1")
        .set_manifest_file("memwatch.manifest")
        .set("FileDescription", "MemWatch - монитор памяти")
        .set("ProductName", "MemWatch");
    res.compile()
        .expect("не удалось собрать ресурсы (нужен Windows SDK)");
}
