//! Native Win32 window-frame (system menu) integration.
//!
//! Right-clicking the window title bar / border (or pressing Alt+Space) opens
//! the native Windows system menu where settings live without any UI buttons.

use tokio::sync::mpsc::UnboundedSender;

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub enum MenuAction {
    ToggleAlwaysOnTop,
    ToggleShowAvatars,
    PasteUrl,
    ChangeUrl,
    ClearChat,
}

#[cfg(target_os = "windows")]
mod imp {
    use super::MenuAction;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc::UnboundedSender;
    use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CheckMenuItem, GetSystemMenu, GetSystemMetrics, HMENU, HWND_NOTOPMOST,
        HWND_TOPMOST, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MF_BYCOMMAND,
        MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SM_CXICON, SM_CXSMICON, SM_CYICON,
        SM_CYSMICON, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetWindowPos,
        WM_INITMENUPOPUP, WM_SETICON, WM_SYSCOMMAND,
    };
    use windows::core::PCWSTR;

    // Win32 reserves the low 4 bits of WM_SYSCOMMAND wParam values.
    const CMD_ALWAYS_ON_TOP: usize = 0x1010;
    const CMD_SHOW_AVATARS: usize = 0x1020;
    const CMD_PASTE_URL: usize = 0x1030;
    const CMD_CHANGE_URL: usize = 0x1040;
    const CMD_CLEAR_CHAT: usize = 0x1050;
    const SUBCLASS_ID: usize = 0x5954_4C43; // "YTLC"

    struct HookState {
        always_on_top: AtomicBool,
        show_avatars: AtomicBool,
        tx: UnboundedSender<MenuAction>,
    }

    static HOOK_STATE: OnceLock<HookState> = OnceLock::new();

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn install(
        hwnd_raw: isize,
        always_on_top: bool,
        show_avatars: bool,
        tx: UnboundedSender<MenuAction>,
    ) {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);

        let _ = HOOK_STATE.set(HookState {
            always_on_top: AtomicBool::new(always_on_top),
            show_avatars: AtomicBool::new(show_avatars),
            tx,
        });

        unsafe {
            let menu = GetSystemMenu(hwnd, false);
            if !menu.0.is_null() {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

                let lbl_top = wide("Always on Top");
                let lbl_pfp = wide("Show Profile Pictures");
                let lbl_paste = wide("Paste Stream URL");
                let lbl_change = wide("Change Stream URL");
                let lbl_clear = wide("Clear Chat");

                let top_flags = MF_STRING
                    | if always_on_top {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    };
                let pfp_flags = MF_STRING
                    | if show_avatars {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    };

                let _ = AppendMenuW(menu, top_flags, CMD_ALWAYS_ON_TOP, PCWSTR(lbl_top.as_ptr()));
                let _ = AppendMenuW(menu, pfp_flags, CMD_SHOW_AVATARS, PCWSTR(lbl_pfp.as_ptr()));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                let _ = AppendMenuW(menu, MF_STRING, CMD_PASTE_URL, PCWSTR(lbl_paste.as_ptr()));
                let _ = AppendMenuW(menu, MF_STRING, CMD_CHANGE_URL, PCWSTR(lbl_change.as_ptr()));
                let _ = AppendMenuW(menu, MF_STRING, CMD_CLEAR_CHAT, PCWSTR(lbl_clear.as_ptr()));
            }

            apply_window_icon(hwnd);
            apply_topmost(hwnd, always_on_top);
            let _ = SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0);
        }
    }

    unsafe fn apply_window_icon(hwnd: HWND) {
        let Ok(hmod): Result<HMODULE, _> = (unsafe { GetModuleHandleW(None) }) else {
            return;
        };
        let hinst = Some(windows::Win32::Foundation::HINSTANCE(hmod.0));
        // winresource embeds the app icon with ordinal resource ID 1.
        let icon_id = PCWSTR(core::ptr::without_provenance::<u16>(1));

        let sm_w = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let sm_h = unsafe { GetSystemMetrics(SM_CYSMICON) };
        if let Ok(small) =
            unsafe { LoadImageW(hinst, icon_id, IMAGE_ICON, sm_w, sm_h, LR_DEFAULTCOLOR) }
        {
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(small.0 as isize)),
                )
            };
        }

        let lg_w = unsafe { GetSystemMetrics(SM_CXICON) };
        let lg_h = unsafe { GetSystemMetrics(SM_CYICON) };
        if let Ok(big) =
            unsafe { LoadImageW(hinst, icon_id, IMAGE_ICON, lg_w, lg_h, LR_DEFAULTCOLOR) }
        {
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(big.0 as isize)),
                )
            };
        }
    }

    pub fn set_always_on_top(hwnd_raw: isize, enabled: bool) {
        if let Some(state) = HOOK_STATE.get() {
            state.always_on_top.store(enabled, Ordering::Relaxed);
        }
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        unsafe {
            apply_topmost(hwnd, enabled);
        }
    }

    pub fn set_show_avatars(enabled: bool) {
        if let Some(state) = HOOK_STATE.get() {
            state.show_avatars.store(enabled, Ordering::Relaxed);
        }
    }

    unsafe fn apply_topmost(hwnd: HWND, topmost: bool) {
        let insert_after = if topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                Some(insert_after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
    }

    unsafe fn sync_checkmarks(menu: HMENU, state: &HookState) {
        let top_flag = (MF_BYCOMMAND
            | if state.always_on_top.load(Ordering::Relaxed) {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            })
        .0;
        let pfp_flag = (MF_BYCOMMAND
            | if state.show_avatars.load(Ordering::Relaxed) {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            })
        .0;
        unsafe {
            CheckMenuItem(menu, CMD_ALWAYS_ON_TOP as u32, top_flag);
            CheckMenuItem(menu, CMD_SHOW_AVATARS as u32, pfp_flag);
        }
    }

    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _ref_data: usize,
    ) -> LRESULT {
        match msg {
            WM_INITMENUPOPUP => {
                if let Some(state) = HOOK_STATE.get() {
                    let sys_menu = unsafe { GetSystemMenu(hwnd, false) };
                    if !sys_menu.0.is_null() {
                        unsafe { sync_checkmarks(sys_menu, state) };
                    }
                }
            }
            WM_SYSCOMMAND => {
                let cmd = wparam.0 & 0xFFF0;
                if let Some(state) = HOOK_STATE.get() {
                    match cmd {
                        CMD_ALWAYS_ON_TOP => {
                            let _ = state.tx.send(MenuAction::ToggleAlwaysOnTop);
                            return LRESULT(0);
                        }
                        CMD_SHOW_AVATARS => {
                            let _ = state.tx.send(MenuAction::ToggleShowAvatars);
                            return LRESULT(0);
                        }
                        CMD_PASTE_URL => {
                            let _ = state.tx.send(MenuAction::PasteUrl);
                            return LRESULT(0);
                        }
                        CMD_CHANGE_URL => {
                            let _ = state.tx.send(MenuAction::ChangeUrl);
                            return LRESULT(0);
                        }
                        CMD_CLEAR_CHAT => {
                            let _ = state.tx.send(MenuAction::ClearChat);
                            return LRESULT(0);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }
}

pub fn install(
    hwnd_raw: isize,
    always_on_top: bool,
    show_avatars: bool,
    tx: UnboundedSender<MenuAction>,
) {
    #[cfg(target_os = "windows")]
    imp::install(hwnd_raw, always_on_top, show_avatars, tx);
    #[cfg(not(target_os = "windows"))]
    let _ = (hwnd_raw, always_on_top, show_avatars, tx);
}

pub fn set_always_on_top(hwnd_raw: isize, enabled: bool) {
    #[cfg(target_os = "windows")]
    imp::set_always_on_top(hwnd_raw, enabled);
    #[cfg(not(target_os = "windows"))]
    let _ = (hwnd_raw, enabled);
}

pub fn set_show_avatars(enabled: bool) {
    #[cfg(target_os = "windows")]
    imp::set_show_avatars(enabled);
    #[cfg(not(target_os = "windows"))]
    let _ = enabled;
}
