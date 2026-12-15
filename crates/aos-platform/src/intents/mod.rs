//! Intent registration split out of `aos-platformd` (P09.7).

pub mod audit;
pub mod device;
pub mod device_usb;
pub mod fs;
pub mod health;
pub mod helpers;
pub mod host_folder;
pub mod mix;
pub mod speech;
pub mod system_hardware;
pub mod workspace;
pub mod workspace_execution;
pub mod workspace_inventory;
pub mod workspace_debug;
pub mod workspace_refactor;
pub mod workspace_brain;

use crate::subsystem::PlatformSubsystem;
use aos_ipc::BusService;
use std::sync::Arc;

pub fn register_audit_and_fs(svc: &mut BusService, sub: &Arc<PlatformSubsystem>) {
    audit::register(svc, sub.clone());
    device::register(svc, sub.clone());
    device_usb::register(svc, sub.clone());
    host_folder::register(svc, sub.clone());
    workspace::register(svc, sub.clone());
    workspace_execution::register(svc, sub.clone());
    mix::register(svc, sub.clone());
    speech::register(svc, sub.clone());
    system_hardware::register(svc, sub.clone());
    fs::register(svc, sub.clone());
    health::register(svc, sub.clone());
}
