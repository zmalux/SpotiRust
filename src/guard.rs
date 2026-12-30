//! Proteções do processo e dos dados: carregamento de DLLs, links e credencial.

use anyhow::{Result, bail};

/// Liga as proteções do Windows antes de qualquer outra coisa. Cada uma é independente: se
/// uma versão antiga não conhecer alguma, as demais continuam valendo.
pub fn harden() {
    #[cfg(windows)]
    sys::harden();
}

/// Só links https dos serviços conhecidos e sem caractere que um shell interprete.
/// Parte destes endereços vem de respostas da internet.
pub fn safe_url(url: &str) -> bool {
    const HOSTS: [&str; 7] = ["developer.spotify.com", "discord.com", "open.spotify.com", "youtube.com", "www.youtube.com", "music.youtube.com", "soundcloud.com"];
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split('/').next().unwrap_or_default();
    HOSTS.contains(&host) && url.len() < 2048 && url.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~/:?=%".contains(&b))
}

/// Abre no navegador padrão, sem passar por `cmd` nem PowerShell.
pub fn open_url(url: &str) -> Result<()> {
    if !safe_url(url) {
        bail!("link recusado por segurança");
    }
    #[cfg(windows)]
    return sys::open_url(url);
    #[cfg(not(windows))]
    Ok(open::that_detached(url)?)
}

/// Cifra com a chave da conta do Windows (DPAPI): o arquivo copiado para outro computador
/// ou lido por outro usuário não serve para nada. Fora do Windows vale a permissão do
/// arquivo, que só o dono lê.
pub fn seal(data: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    return sys::dpapi(data, true);
    #[cfg(not(windows))]
    Ok(data.to_vec())
}

pub fn unseal(data: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    return sys::dpapi(data, false);
    #[cfg(not(windows))]
    Ok(data.to_vec())
}

/// Empresa que assina um executável, se a assinatura for válida e o arquivo não mudou.
#[cfg(windows)]
pub fn signer(exe: &std::path::Path) -> Result<String> {
    sys::signer(exe)
}

/// Prende um processo filho a este: se o app cair, o Windows encerra o filho junto.
pub struct Job {
    #[cfg(windows)]
    _handle: Option<std::os::windows::io::OwnedHandle>,
}

impl Job {
    #[cfg_attr(not(windows), allow(unused_variables))]
    pub fn holding(child: &tokio::process::Child) -> Job {
        Job {
            #[cfg(windows)]
            _handle: child.raw_handle().and_then(|h| sys::job(h).inspect_err(|e| log::warn!("processo filho: {e}")).ok()),
        }
    }
}

/// Tenta criar memória executável, como um shellcode faria.
#[cfg(all(test, windows))]
pub fn blocks_new_code() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(at: *mut std::ffi::c_void, len: usize, kind: u32, protect: u32) -> *mut std::ffi::c_void;
    }
    // SAFETY: só reserva uma página; se conseguir, ela fica sem uso.
    unsafe { VirtualAlloc(std::ptr::null_mut(), 4096, 0x3000, 0x40).is_null() }
}

#[cfg(windows)]
mod sys {
    use anyhow::{Context, Result, bail};
    use std::{ffi::c_void, io::Error, ptr::null_mut};

    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }

    type Dpapi = unsafe extern "system" fn(*const Blob, *mut c_void, *const Blob, *mut c_void, *mut c_void, u32, *mut Blob) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetDefaultDllDirectories(flags: u32) -> i32;
        fn SetProcessMitigationPolicy(policy: i32, buffer: *const u32, len: usize) -> i32;
        fn HeapSetInformation(heap: *mut c_void, class: i32, info: *const c_void, len: usize) -> i32;
        fn LocalFree(p: *mut c_void) -> *mut c_void;
        fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(i: *const Blob, d: *mut c_void, e: *const Blob, r: *mut c_void, p: *mut c_void, f: u32, o: *mut Blob) -> i32;
        fn CryptUnprotectData(i: *const Blob, d: *mut c_void, e: *const Blob, r: *mut c_void, p: *mut c_void, f: u32, o: *mut Blob) -> i32;
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(w: *mut c_void, verb: *const u16, file: *const u16, args: *const u16, dir: *const u16, show: i32) -> isize;
    }

    pub fn harden() {
        const SYSTEM32: u32 = 0x800;
        /// (política, opções, nome)
        const POLICIES: [(i32, u32, &str); 3] = [
            // Memória executável não pode ser criada nem alterada: barra shellcode.
            (2, 1, "código dinâmico"),
            // Sem AppInit_DLLs, ganchos globais e outros pontos antigos de injeção.
            (6, 1, "pontos de extensão"),
            // Nada de DLL vinda da rede ou de baixa integridade; System32 primeiro.
            (10, 1 | 2 | 4, "carga de imagens"),
        ];
        // SAFETY: chamadas simples, com ponteiros válidos durante a chamada.
        unsafe {
            // Uma DLL plantada na pasta de Downloads, ao lado do app, não é carregada.
            if SetDefaultDllDirectories(SYSTEM32) == 0 {
                log::warn!("busca de DLLs: {}", Error::last_os_error());
            }
            // Encerra o processo se a memória do heap for corrompida.
            HeapSetInformation(null_mut(), 1, null_mut(), 0);
            for (id, flags, name) in POLICIES {
                if SetProcessMitigationPolicy(id, &flags, 4) == 0 {
                    log::warn!("proteção de {name}: {}", Error::last_os_error());
                }
            }
        }
    }

    /// JOBOBJECT_EXTENDED_LIMIT_INFORMATION; só as opções são usadas.
    #[repr(C)]
    #[derive(Default)]
    struct Limits {
        times: [i64; 2],
        flags: u32,
        sizes: [usize; 2],
        processes: u32,
        affinity: usize,
        classes: [u32; 2],
        io: [u64; 6],
        memory: [usize; 4],
    }

    pub fn job(process: *mut c_void) -> std::io::Result<std::os::windows::io::OwnedHandle> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        const EXTENDED: i32 = 9;
        const KILL_ON_CLOSE: u32 = 0x2000;
        let limits = Limits { flags: KILL_ON_CLOSE, ..Default::default() };
        // SAFETY: o tamanho informado é o da estrutura, e o dono do handle passa a ser `job`.
        unsafe {
            let h = CreateJobObjectW(null_mut(), null_mut());
            if h.is_null() {
                return Err(Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(h);
            if SetInformationJobObject(job.as_raw_handle(), EXTENDED, (&raw const limits).cast(), size_of::<Limits>() as u32) == 0
                || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
            {
                return Err(Error::last_os_error());
            }
            Ok(job)
        }
    }

    #[repr(C)]
    struct FileInfo {
        size: u32,
        path: *const u16,
        file: *mut c_void,
        subject: *const c_void,
    }

    /// WINTRUST_DATA
    #[repr(C)]
    struct Trust {
        size: u32,
        policy: *mut c_void,
        sip: *mut c_void,
        ui: u32,
        revocation: u32,
        choice: u32,
        file: *const FileInfo,
        action: u32,
        state: *mut c_void,
        url: *const u16,
        flags: u32,
        context: u32,
        settings: *mut c_void,
    }

    /// Início de CRYPT_PROVIDER_CERT; o resto não interessa.
    #[repr(C)]
    struct ProviderCert {
        size: u32,
        cert: *const c_void,
    }

    #[link(name = "wintrust")]
    unsafe extern "system" {
        fn WinVerifyTrust(w: *mut c_void, action: *const [u8; 16], data: *mut Trust) -> i32;
        fn WTHelperProvDataFromStateData(state: *mut c_void) -> *mut c_void;
        fn WTHelperGetProvSignerFromChain(data: *mut c_void, i: u32, counter: i32, j: u32) -> *mut c_void;
        fn WTHelperGetProvCertFromChain(signer: *mut c_void, i: u32) -> *const ProviderCert;
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CertGetNameStringW(cert: *const c_void, kind: u32, flags: u32, para: *const c_void, name: *mut u16, len: u32) -> u32;
    }

    pub fn signer(exe: &std::path::Path) -> Result<String> {
        use std::os::windows::ffi::OsStrExt;
        // WINTRUST_ACTION_GENERIC_VERIFY_V2, na ordem dos bytes da memória.
        const VERIFY: [u8; 16] = [0x6b, 0xc5, 0xaa, 0, 0x44, 0xcd, 0xd0, 0x11, 0x8c, 0xc2, 0, 0xc0, 0x4f, 0xc2, 0x95, 0xee];
        const NO_WINDOW: *mut c_void = -1isize as *mut c_void;
        const ORGANIZATION: &std::ffi::CStr = c"2.5.4.10";
        let path: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        let file = FileInfo { size: size_of::<FileInfo>() as u32, path: path.as_ptr(), file: null_mut(), subject: null_mut() };
        let mut t = Trust {
            size: size_of::<Trust>() as u32,
            policy: null_mut(),
            sip: null_mut(),
            ui: 2,
            revocation: 0,
            choice: 1,
            file: &file,
            action: 1,
            state: null_mut(),
            url: null_mut(),
            flags: 0,
            context: 0,
            settings: null_mut(),
        };
        // SAFETY: as estruturas vivem até a segunda chamada, que libera o estado da primeira;
        // o nome é copiado antes disso, e cada ponteiro devolvido é conferido.
        unsafe {
            let code = WinVerifyTrust(NO_WINDOW, &VERIFY, &mut t);
            let mut name = [0u16; 256];
            let mut n = 0;
            if code == 0 {
                let data = WTHelperProvDataFromStateData(t.state);
                let who = if data.is_null() { null_mut() } else { WTHelperGetProvSignerFromChain(data, 0, 0, 0) };
                let cert = if who.is_null() { std::ptr::null() } else { WTHelperGetProvCertFromChain(who, 0) };
                if !cert.is_null() {
                    n = CertGetNameStringW((*cert).cert, 3, 0, ORGANIZATION.as_ptr().cast(), name.as_mut_ptr(), name.len() as u32);
                }
            }
            t.action = 2;
            WinVerifyTrust(NO_WINDOW, &VERIFY, &mut t);
            if code != 0 {
                bail!("assinatura digital inválida ({code:#x})");
            }
            Ok(String::from_utf16_lossy(&name[..(n as usize).saturating_sub(1)]))
        }
    }

    pub fn open_url(url: &str) -> Result<()> {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (verb, url) = (wide("open"), wide(url));
        // SAFETY: as duas strings terminam em zero e vivem até a chamada voltar.
        let r = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), url.as_ptr(), null_mut(), null_mut(), 1) };
        if r <= 32 {
            bail!("código {r}");
        }
        Ok(())
    }

    pub fn dpapi(data: &[u8], seal: bool) -> Result<Vec<u8>> {
        const NO_UI: u32 = 1;
        let f: Dpapi = if seal { CryptProtectData } else { CryptUnprotectData };
        let mut salt = *b"SpotiRust";
        let input = Blob { len: data.len().try_into()?, data: data.as_ptr().cast_mut() };
        let salt = Blob { len: salt.len() as u32, data: salt.as_mut_ptr() };
        let mut out = Blob { len: 0, data: null_mut() };
        // SAFETY: a função só lê as entradas; a saída é copiada e devolvida ao Windows.
        unsafe {
            if f(&input, null_mut(), &salt, null_mut(), null_mut(), NO_UI, &mut out) == 0 {
                return Err(Error::last_os_error()).context("proteção de dados do Windows");
            }
            let v = std::slice::from_raw_parts(out.data, out.len as usize).to_vec();
            LocalFree(out.data.cast());
            Ok(v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_links_reach_the_system() {
        for ok in ["https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC", "https://www.youtube.com/watch?v=a-B_1", "https://soundcloud.com/a/b"] {
            assert!(safe_url(ok), "{ok}");
        }
        for bad in [
            "https://soundcloud.com/a\" & calc & \"",
            "https://soundcloud.com/a&calc",
            "https://soundcloud.com/$(calc)",
            "https://soundcloud.com.evil.net/a",
            "https://soundcloud.com@evil.net/a",
            "https://evil.net/soundcloud.com",
            "http://soundcloud.com/a",
            "file:///C:/Windows/System32/calc.exe",
            "C:\\Windows\\System32\\calc.exe",
            "https://soundcloud.com/a\r\nb",
        ] {
            assert!(!safe_url(bad), "{bad}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn knows_who_signed_a_program() {
        let windows = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert_eq!(signer(&windows.join("explorer.exe")).unwrap(), "Microsoft Corporation");
        assert!(signer(&std::env::current_exe().unwrap()).is_err(), "o teste não é assinado");
    }

    #[test]
    fn sealed_data_comes_back() {
        let s = seal(b"credencial").unwrap();
        assert_eq!(unseal(&s).unwrap(), b"credencial");
        if cfg!(windows) {
            assert!(!s.windows(10).any(|w| w == b"credencial"));
            let mut broken = s.clone();
            *broken.last_mut().unwrap() ^= 1;
            assert!(unseal(&broken).is_err());
        }
    }
}
