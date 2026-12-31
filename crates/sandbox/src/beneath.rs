//! Ouvrir un chemin sous un dossier qu'une sandbox écrit, sans suivre de lien.

use std::{
    ffi::CString,
    io::{Error, ErrorKind, Result},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
};

pub fn cstr(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| Error::from(ErrorKind::InvalidInput))
}

/// Ouvre `dir` (dossier de travail) une fois, sans suivre de lien final.
pub fn open_root(dir: &Path) -> Result<OwnedFd> {
    let c = cstr(&dir.display().to_string())?;
    // SAFETY: chemin C valide ; le descripteur rendu est possédé par OwnedFd.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: fd vient d'être ouvert et n'appartient à personne d'autre.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Ouvre `rel` sous `root` sans jamais suivre de lien symbolique ni sortir
/// du dossier (`openat2`). `rel` vide = le dossier lui-même.
pub fn open_beneath(root: &OwnedFd, rel: &str, flags: i32) -> Result<OwnedFd> {
    let path = if rel.is_empty() { "." } else { rel };
    let c = cstr(path)?;
    // SAFETY: open_how est une structure C simple, tout à zéro est valide.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: appel système openat2 avec une structure open_how valide.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            c.as_ptr(),
            &how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    } as i32;
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: fd vient d'être ouvert et n'appartient à personne d'autre.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}
