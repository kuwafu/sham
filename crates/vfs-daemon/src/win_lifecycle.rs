#![cfg(windows)]

use std::os::windows::ffi::OsStrExt;
use std::sync::OnceLock;
use std::thread;
use tokio::sync::watch;
use tracing::{info, warn};
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    WPARAM,
};
use windows::Win32::System::Console::{
    AttachConsole, SetConsoleCtrlHandler, ATTACH_PARENT_PROCESS, CTRL_BREAK_EVENT,
    CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW, CW_USEDEFAULT,
    MSG, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW, WS_EX_NOACTIVATE, WS_OVERLAPPED,
};

static SHUTDOWN_TX: OnceLock<watch::Sender<bool>> = OnceLock::new();

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// カーネルオブジェクト Local\SHAM_DAEMON_MUTEX で多重起動を防止する
pub fn acquire_single_instance_mutex() -> Option<SingleInstanceGuard> {
    let name = to_wide("Local\\SHAM_DAEMON_MUTEX");
    unsafe {
        let Ok(handle) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) else {
            return None;
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(SingleInstanceGuard { handle })
    }
}

/// --foreground 指定時に親コンソールへアタッチしてログ出力を見えるようにする
pub fn attach_parent_console_if_requested(foreground: bool) {
    if foreground {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            if let Some(tx) = SHUTDOWN_TX.get() {
                let _ = tx.send(true);
            }
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

unsafe extern "system" fn hidden_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION => {
            // 問い合わせ段階では終了を発火せず許可のみ返す（他アプリによるキャンセルに備える）
            info!("received WM_QUERYENDSESSION; acknowledging without initiating shutdown");
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                info!("received confirmed WM_ENDSESSION; triggering graceful shutdown");
                if let Some(tx) = SHUTDOWN_TX.get() {
                    let _ = tx.send(true);
                }
            } else {
                info!("received WM_ENDSESSION with wparam=0 (shutdown cancelled)");
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// コンソール制御イベント + WM_QUERYENDSESSION / WM_ENDSESSION の両方をフックする
pub fn install_shutdown_hooks(tx: watch::Sender<bool>) {
    let _ = SHUTDOWN_TX.set(tx);
    unsafe {
        if let Err(e) = SetConsoleCtrlHandler(Some(console_ctrl_handler), true) {
            warn!(error = %e, "SetConsoleCtrlHandler failed");
        }
    }

    let _ = thread::Builder::new()
        .name("sham-win-session-hook".into())
        .spawn(|| unsafe {
            let Ok(hmod) = GetModuleHandleW(None) else {
                return;
            };
            let class_name = to_wide("SHAMDaemonShutdownHookClass");
            let wnd_title = to_wide("SHAMDaemonShutdownHook");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(hidden_wnd_proc),
                hInstance: HINSTANCE(hmod.0),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let Ok(_hwnd) = CreateWindowExW(
                WS_EX_NOACTIVATE,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(wnd_title.as_ptr()),
                WS_OVERLAPPED,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                0,
                0,
                None,
                None,
                Some(HINSTANCE(hmod.0)),
                None,
            ) else {
                return;
            };
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                DispatchMessageW(&msg);
            }
        });
}
