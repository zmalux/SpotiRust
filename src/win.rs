//! Integração com o Windows: ícone das janelas e abertura junto com o sistema.
//!
//! O Slint só define o ícone pequeno, da barra de título, quando a janela nasce. Sem o
//! grande, a barra de tarefas mostra um quadrado genérico.

use std::{ffi::c_void, io::Error};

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

// Abrir junto com o Windows

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// O instalador usa o mesmo nome, e o desinstalador o apaga.
pub const NAME: &str = "SpotiRust";
const CURRENT_USER: Handle = 0x8000_0001_u32 as i32 as isize as Handle;
const REG_SZ: u32 = 1;
const NOT_FOUND: i32 = 2;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegSetKeyValueW(key: Handle, sub: *const u16, name: *const u16, kind: u32, data: *const u16, len: u32) -> i32;
    fn RegGetValueW(key: Handle, sub: *const u16, name: *const u16, flags: u32, kind: *mut u32, data: *mut u16, len: *mut u32) -> i32;
    fn RegDeleteKeyValueW(key: Handle, sub: *const u16, name: *const u16) -> i32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(attrs: *const c_void, owner: i32, name: *const u16) -> Handle;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn check(code: i32) -> std::io::Result<()> {
    if code == 0 { Ok(()) } else { Err(Error::from_raw_os_error(code)) }
}

/// O registro é a única fonte: a pessoa também pode mudar pelo instalador.
pub fn starts_with_windows(name: &str) -> bool {
    const ANY_TEXT: u32 = 2;
    let mut len = 0;
    // SAFETY: sem destino, a função só informa o tamanho.
    unsafe { RegGetValueW(CURRENT_USER, wide(RUN).as_ptr(), wide(name).as_ptr(), ANY_TEXT, std::ptr::null_mut(), std::ptr::null_mut(), &mut len) == 0 }
}

pub fn start_with_windows(name: &str, on: bool) -> std::io::Result<()> {
    let (run, name) = (wide(RUN), wide(name));
    if on {
        let cmd = wide(&format!("\"{}\" {}", std::env::current_exe()?.display(), crate::QUIET));
        // SAFETY: os textos terminam em zero e vivem até a chamada voltar; o tamanho é em bytes.
        check(unsafe { RegSetKeyValueW(CURRENT_USER, run.as_ptr(), name.as_ptr(), REG_SZ, cmd.as_ptr(), cmd.len() as u32 * 2) })
    } else {
        // SAFETY: idem.
        match unsafe { RegDeleteKeyValueW(CURRENT_USER, run.as_ptr(), name.as_ptr()) } {
            NOT_FOUND => Ok(()),
            code => check(code),
        }
    }
}

/// Deixa o instalador saber que o app está aberto. O Windows solta ao fechar o processo.
pub fn announce() {
    // SAFETY: o nome vive durante a chamada; o handle fica aberto de propósito.
    unsafe { CreateMutexW(std::ptr::null(), 0, wide("SpotiRust-aberto").as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_startup_on_and_off() {
        // Um nome próprio, para não mexer na escolha de quem roda os testes.
        let name = format!("SpotiRust-teste-{}", std::process::id());
        assert!(!starts_with_windows(&name));
        start_with_windows(&name, true).unwrap();
        assert!(starts_with_windows(&name));
        start_with_windows(&name, false).unwrap();
        start_with_windows(&name, false).unwrap();
        assert!(!starts_with_windows(&name));
    }
}
