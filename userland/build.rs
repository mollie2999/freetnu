fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    // (one linker script for all processors: only its first line differs)
    let out = std::env::var("OUT_DIR").unwrap();
    let mut script = std::fs::read_to_string(format!("{dir}/linker.ld")).unwrap();
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") { script = script.replace("elf64-x86-64", "elf64-littleaarch64"); println!("cargo:rustc-link-arg-bins=-zmax-page-size=4096"); }
    std::fs::write(format!("{out}/linker.ld"), script).unwrap();
    println!("cargo:rustc-link-arg-bins=-T{out}/linker.ld");
    println!("cargo:rerun-if-changed=linker.ld");
}
