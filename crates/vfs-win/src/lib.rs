//! Windows Cloud Filter API (`cldflt.sys` / `cfapi`) VFS アダプター。

#[cfg(windows)]
pub mod callbacks;
#[cfg(windows)]
pub mod cfapi_sync;

#[cfg(windows)]
pub use cfapi_sync::{
    dehydrate_placeholder, mark_in_sync, mark_in_sync_with_mtime, mount_cfapi, remove_local_entry,
    set_pin_state, sync_placeholders_from_db, CfapiSession,
};
