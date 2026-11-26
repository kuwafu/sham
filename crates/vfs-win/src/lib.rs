//! Windows Cloud Filter API (`cldflt.sys` / `cfapi`) VFS アダプター。
//! 非 Windows 環境では空モジュールとしてコンパイルされ、ワークスペース全体の統一性を保つ。

#[cfg(windows)]
pub mod callbacks;
#[cfg(windows)]
pub mod cfapi_sync;

#[cfg(windows)]
pub use cfapi_sync::{
    dehydrate_placeholder, mark_in_sync, mount_cfapi, set_pin_state, sync_placeholders_from_db,
    CfapiSession,
};
