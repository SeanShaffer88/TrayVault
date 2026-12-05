//! Self-install (`trayvault.exe --install`): copy the running executable into
//! `%LOCALAPPDATA%\Programs\TrayVault`, create a desktop shortcut, and launch the
//! installed copy. Silent — no UI, no setup package.

use std::mem;
use std::ptr;

use crate::error::{ClipError, Result};
use crate::log;
use crate::win32::{last_error, wide};

use crate::win32::ffi::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CopyFileW, CreateDirectoryW,
    GetEnvironmentVariableW, GetModuleFileNameW, ShellExecuteW, CLSCTX_INPROC_SERVER,
    CLSID_SHELL_LINK, COINIT_APARTMENTTHREADED, ERROR_ALREADY_EXISTS, GUID, HRESULT,
    IID_IPERSISTFILE, IID_ISHELLLINKW, LPCWSTR, LPVOID, SW_SHOWNORMAL, S_OK,
};

/// Install directory under `%LOCALAPPDATA%`.
const INSTALL_SUBDIR: &str = r"Programs\TrayVault";
/// Installed executable file name.
const EXE_NAME: &str = "trayvault.exe";
/// Desktop shortcut file name.
const SHORTCUT_NAME: &str = "TrayVault.lnk";

/// True when the running executable is the installed copy under
/// `%LOCALAPPDATA%\Programs\TrayVault` (such a copy runs the app normally instead of
/// re-installing).
pub fn is_running_from_install_dir() -> bool {
    match (current_exe_path(), env_var("LOCALAPPDATA")) {
        (Ok(current), Ok(appdata)) => {
            current.eq_ignore_ascii_case(&format!(r"{appdata}\{INSTALL_SUBDIR}\{EXE_NAME}"))
        }
        _ => false,
    }
}

/// Run the self-install sequence. Returns `Ok(())` when the app is installed
/// (or was already installed) and the desktop shortcut exists.
pub fn self_install() -> Result<()> {
    let current_exe = current_exe_path()?;
    let local_appdata = env_var("LOCALAPPDATA")?;
    let install_dir = format!(r"{local_appdata}\{INSTALL_SUBDIR}");
    let target_exe = format!(r"{install_dir}\{EXE_NAME}");

    let already_installed = current_exe.eq_ignore_ascii_case(&target_exe);
    if !already_installed {
        create_dir(&format!(r"{local_appdata}\Programs"))?;
        create_dir(&install_dir)?;
        copy_self(&current_exe, &target_exe)?;
        log::info(&format!("copied {current_exe} -> {target_exe}"));
    } else {
        log::info("already running from the install directory; skipping copy");
    }

    let desktop = format!(r"{}\Desktop", env_var("USERPROFILE")?);
    let shortcut = format!(r"{desktop}\{SHORTCUT_NAME}");
    create_desktop_shortcut(&shortcut, &target_exe)?;
    log::info(&format!("created desktop shortcut {shortcut}"));

    if !already_installed {
        launch(&target_exe)?;
        log::info(&format!("launched {target_exe}"));
    }
    Ok(())
}

fn current_exe_path() -> Result<String> {
    let mut buf = [0u16; 1024];
    // SAFETY: `buf` is valid for `buf.len()` wide chars; null module = this exe.
    let len = unsafe { GetModuleFileNameW(0, buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return Err(last_error("GetModuleFileNameW"));
    }
    if len as usize >= buf.len() {
        return Err(ClipError::Other("exe path too long".into()));
    }
    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}

fn env_var(name: &str) -> Result<String> {
    let name_w = wide(name);
    let mut buf = [0u16; 1024];
    // SAFETY: `buf` is valid for `buf.len()` wide chars.
    let len =
        unsafe { GetEnvironmentVariableW(name_w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return Err(last_error("GetEnvironmentVariableW"));
    }
    if len as usize >= buf.len() {
        return Err(ClipError::Other(format!("env var {name} too long")));
    }
    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}

fn create_dir(path: &str) -> Result<()> {
    let path_w = wide(path);
    // SAFETY: `path_w` is NUL-terminated; null security attributes.
    let ok = unsafe { CreateDirectoryW(path_w.as_ptr(), ptr::null_mut()) };
    if ok == 0 {
        let err = last_error("CreateDirectoryW");
        if matches!(&err, ClipError::Win32 { code, .. } if *code == ERROR_ALREADY_EXISTS) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

fn copy_self(from: &str, to: &str) -> Result<()> {
    let from_w = wide(from);
    let to_w = wide(to);
    // SAFETY: both paths are NUL-terminated; overwrite if present.
    let ok = unsafe { CopyFileW(from_w.as_ptr(), to_w.as_ptr(), 0) };
    if ok == 0 {
        return Err(last_error("CopyFileW"));
    }
    Ok(())
}

fn launch(exe: &str) -> Result<()> {
    let exe_w = wide(exe);
    let open_w = wide("open");
    // SAFETY: all string pointers are NUL-terminated; null hwnd/parameters/directory.
    let ret = unsafe {
        ShellExecuteW(
            0,
            open_w.as_ptr(),
            exe_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns a value > 32 on success.
    if ret <= 32 {
        return Err(ClipError::Other(format!(
            "ShellExecuteW failed (ret={ret}) for {exe}"
        )));
    }
    Ok(())
}

/// Create a `.lnk` desktop shortcut via COM `IShellLinkW` + `IPersistFile::Save`.
fn create_desktop_shortcut(link_path: &str, target_path: &str) -> Result<()> {
    // SAFETY: COM calls on this thread; vtables read via raw slot indices below.
    unsafe {
        let hr = CoInitializeEx(ptr::null_mut(), COINIT_APARTMENTTHREADED);
        if hr != S_OK && hr != 1 {
            // 1 == S_FALSE (already initialized) is fine.
            return Err(ClipError::Other(format!(
                "CoInitializeEx failed (hr=0x{hr:08X})"
            )));
        }

        let mut link: LPVOID = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_SHELL_LINK,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_ISHELLLINKW,
            &mut link,
        );
        if hr != S_OK || link.is_null() {
            CoUninitialize();
            return Err(ClipError::Other(format!(
                "CoCreateInstance(ShellLink) failed (hr=0x{hr:08X})"
            )));
        }

        let result = (|| -> Result<()> {
            let vtbl = *(link as *const *const usize);
            // IUnknown::QueryInterface (slot 0) -> IPersistFile.
            let qi: unsafe extern "system" fn(LPVOID, *const GUID, *mut LPVOID) -> HRESULT =
                mem::transmute(*vtbl.add(0));
            let mut pf: LPVOID = ptr::null_mut();
            let hr = qi(link, &IID_IPERSISTFILE, &mut pf);
            if hr != S_OK || pf.is_null() {
                return Err(ClipError::Other(format!(
                    "QueryInterface(IPersistFile) failed (hr=0x{hr:08X})"
                )));
            }

            // IShellLinkW::SetPath (slot 20).
            let set_path: unsafe extern "system" fn(LPVOID, LPCWSTR) -> HRESULT =
                mem::transmute(*vtbl.add(20));
            let target_w = wide(target_path);
            let hr = set_path(link, target_w.as_ptr());
            if hr != S_OK {
                return Err(ClipError::Other(format!(
                    "IShellLinkW::SetPath failed (hr=0x{hr:08X})"
                )));
            }

            // IPersistFile::Save (slot 6), fRemember = TRUE.
            let pf_vtbl = *(pf as *const *const usize);
            let save: unsafe extern "system" fn(LPVOID, LPCWSTR, i32) -> HRESULT =
                mem::transmute(*pf_vtbl.add(6));
            let link_w = wide(link_path);
            let hr = save(pf, link_w.as_ptr(), 1);
            if hr != S_OK {
                return Err(ClipError::Other(format!(
                    "IPersistFile::Save failed (hr=0x{hr:08X})"
                )));
            }

            let pf_release: unsafe extern "system" fn(LPVOID) -> u32 =
                mem::transmute(*pf_vtbl.add(2));
            pf_release(pf);
            Ok(())
        })();

        let release: unsafe extern "system" fn(LPVOID) -> u32 =
            mem::transmute(*(*(link as *const *const usize)).add(2));
        release(link);
        CoUninitialize();
        result
    }
}
