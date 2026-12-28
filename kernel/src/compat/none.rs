//! On a processor the graphics drivers are not built for: nobody asks for a
//! device, and nothing is there.
pub mod gfx {
    use crate::fs::vfs::Node;
    use alloc::{string::String, sync::Arc};
    pub enum Vt { Back, Away, Text }
    pub fn active() -> bool { false }
    pub fn renders() -> bool { false }
    pub fn card_down() {}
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
