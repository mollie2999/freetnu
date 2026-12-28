//! The PC's old interrupt controller: not here. PCI's lines are polled where
//! a device has no messages (drivers/irq.rs).
pub fn init() {}
pub fn unmask(_: u8) {}
pub fn eoi(_: u8) {}
pub fn mask(_: u8) {}
pub fn in_service(_: u8) -> bool { false }
pub fn level_triggered(_: u8) -> bool { true }
pub fn save() -> [u8; 4] { [0; 4] }
pub fn restore(_: [u8; 4]) {}
pub fn spurious(_: u8) {}
