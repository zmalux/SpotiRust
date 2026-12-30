//! Ícone das janelas no Windows.
//!
//! O Slint só define o ícone pequeno, da barra de título, quando a janela nasce. Sem o
//! grande, a barra de tarefas mostra um quadrado genérico.

use std::ffi::c_void;

type Handle = *mut c_void;

const WM_SETICON: u32 = 0x80;
const IMAGE_ICON: u32 = 1;
const LR_SHARED: u32 = 0x8000;
/// Número que o `winresource` dá ao ícone dentro do executável.
const ICON_ID: usize = 1;

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumThreadWindows(thread: u32, f: extern "system" fn(Handle, isize) -> i32, arg: isize) -> i32;
    fn SendMessageW(w: Handle, msg: u32, wp: usize, lp: isize) -> isize;
    fn LoadImageW(module: Handle, name: *const u16, kind: u32, w: i32, h: i32, flags: u32) -> Handle;
    fn GetSystemMetrics(i: i32) -> i32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetModuleHandleW(name: *const u16) -> Handle;
}

extern "system" fn set(w: Handle, _: isize) -> i32 {
    // (tipo, métrica do lado): pequeno na barra de título, grande na barra de tarefas.
    for (kind, metric) in [(0, 49), (1, 11)] {
        // SAFETY: a janela é desta thread; com LR_SHARED o Windows cuida do ícone.
        unsafe {
            let px = GetSystemMetrics(metric);
            let icon = LoadImageW(GetModuleHandleW(std::ptr::null()), ICON_ID as *const u16, IMAGE_ICON, px, px, LR_SHARED);
            if icon.is_null() {
                log::warn!("ícone: {}", std::io::Error::last_os_error());
            } else {
                SendMessageW(w, WM_SETICON, kind, icon as isize);
            }
        }
    }
    1
}

/// Aplica o ícone do executável a todas as janelas da thread da interface.
pub fn set_icons() {
    // SAFETY: só percorre as janelas da própria thread.
    unsafe { EnumThreadWindows(GetCurrentThreadId(), set, 0) };
}
