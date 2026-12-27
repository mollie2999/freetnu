//! On a processor the C code is not built for: nobody asks for a device, and
//! nothing is there.
pub mod bsd {
    use crate::drivers::pci;
    pub struct Task;
    impl Task {
        pub const fn none() -> Task { Task }
        pub fn ptr(&self) -> u64 { 0 }
    }
    pub fn tick() {}
    pub fn init() {}
    pub fn claim(_: &pci::PciDevice, _: &'static str) {}
    pub fn claimed(_: u8, _: u8, _: u8) -> Option<&'static str> { None }
    pub fn on_mains(_: bool) {}
    pub fn activate(_: i32) -> bool { true }
    pub fn up() -> bool { false }
}
pub mod gfx {
    use crate::fs::vfs::Node;
    use alloc::{string::String, sync::Arc};
    pub enum Vt { Back, Away, Text }
    pub fn active() -> bool { false }
    pub fn release_dead() {}
    pub fn open(_: &Arc<Node>, _: bool, _: u32) -> i64 { -19 }
    pub fn switch(_: Vt) {}
    pub fn export_symbols() {}
    pub fn report() -> String { String::new() }
}
pub mod nvidia {
    use crate::fs::vfs::Node;
    use alloc::{string::String, sync::Arc};
    pub const VERSION: &str = env!("NVIDIA_VERSION");
    pub fn open(_: &Arc<Node>, _: u8, _: u32) -> i64 { -19 }
    pub fn power(_: bool) {}
    pub fn export_symbols() {}
    pub fn report() -> String { String::new() }
}
/// What the C code gives the kernel.
#[no_mangle] extern "C" fn freetnu_survived() {}
#[no_mangle] extern "C" fn freetnu_usb_intr() {}
