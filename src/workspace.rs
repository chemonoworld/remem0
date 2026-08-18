use std::{
    ffi::CString,
    fs, io,
    path::{Path, PathBuf},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::{
    fd::{AsRawFd, FromRawFd, OwnedFd},
    unix::ffi::OsStrExt,
};

use color_eyre::eyre::{Result, WrapErr, eyre};

use crate::config::ProfileConfig;

#[derive(Clone, Debug)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn new(profile: &ProfileConfig) -> Self {
        Self {
            root: profile.root.clone(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn short_dir(&self) -> PathBuf {
        self.root.join("memories").join("short")
    }

    pub fn long_dir(&self) -> PathBuf {
        self.root.join("memories").join("long")
    }

    pub fn policies_dir(&self) -> PathBuf {
        self.root.join("policies")
    }

    pub fn inbox_dir(&self) -> PathBuf {
        self.root.join("inbox")
    }

    pub fn archive_dir(&self) -> PathBuf {
        self.root.join("archive")
    }

    pub fn conflicts_dir(&self) -> PathBuf {
        self.root.join("conflicts")
    }

    /// Tracked, append-only human-approval trust metadata.
    ///
    /// Unlike `.rem`, this directory is part of the vault's canonical Git
    /// history: enrolled anchors and approval proofs must survive cache
    /// rebuilds and be visible to reachable-history validation.
    pub fn approvals_dir(&self) -> PathBuf {
        self.root.join("approvals")
    }

    pub fn rem_dir(&self) -> PathBuf {
        self.root.join(".rem")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.rem_dir().join("cache")
    }

    pub fn tx_dir(&self) -> PathBuf {
        self.rem_dir().join("tx")
    }

    pub fn recovery_conflicts_dir(&self) -> PathBuf {
        self.rem_dir().join("recovery-conflicts")
    }

    pub fn retained_quarantines_dir(&self) -> PathBuf {
        self.rem_dir().join("retained-quarantines")
    }

    pub fn index_path(&self) -> PathBuf {
        self.cache_dir().join("index.sqlite")
    }

    pub fn ensure_layout(&self) -> Result<()> {
        for path in [
            self.root.join("memories"),
            self.short_dir(),
            self.long_dir(),
            self.policies_dir(),
            self.inbox_dir(),
            self.archive_dir(),
            self.conflicts_dir(),
            self.approvals_dir(),
        ] {
            ensure_regular_directory(&path, "vault")?;
        }
        ensure_metadata_layout(&self.root)?;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_metadata_layout(root: &Path) -> Result<()> {
    let root =
        CString::new(root.as_os_str().as_bytes()).map_err(|_| eyre!("vault root contains NUL"))?;
    // SAFETY: root is NUL-terminated; O_NOFOLLOW prevents a substituted vault
    // root from redirecting metadata creation.
    let root_fd = unsafe {
        libc::open(
            root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(io::Error::last_os_error()).wrap_err("failed to anchor vault root");
    }
    // SAFETY: root_fd is newly owned after successful open.
    let root_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };
    let rem = ensure_private_child_directory(&root_fd, ".rem")?;
    for child in ["cache", "tx", "recovery-conflicts", "retained-quarantines"] {
        let _ = ensure_private_child_directory(&rem, child)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_private_child_directory(parent: &OwnedFd, name: &str) -> Result<OwnedFd> {
    let name = CString::new(name).expect("fixed metadata directory contains no NUL");
    // SAFETY: parent is a live directory descriptor and name is one fixed
    // NUL-terminated component.
    let mut fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
        // SAFETY: mkdirat is descriptor anchored and creates a single private
        // component without following a symlink.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error())
                .wrap_err("failed to create private rem metadata directory");
        }
        // SAFETY: parent remains live for fsync.
        if unsafe { libc::fsync(parent.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error())
                .wrap_err("failed to sync rem metadata parent directory");
        }
        // SAFETY: reopen the newly created component without following links.
        fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
    }
    if fd < 0 {
        return Err(io::Error::last_os_error())
            .wrap_err("failed to open private rem metadata directory");
    }
    // SAFETY: fd is newly owned.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: fd is a descriptor-anchored directory owned by this vault.
    if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
        return Err(io::Error::last_os_error())
            .wrap_err("failed to restrict rem metadata directory");
    }
    Ok(fd)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ensure_metadata_layout(root: &Path) -> Result<()> {
    for path in [
        root.join(".rem"),
        root.join(".rem/cache"),
        root.join(".rem/tx"),
        root.join(".rem/recovery-conflicts"),
        root.join(".rem/retained-quarantines"),
    ] {
        ensure_regular_directory(&path, "vault")?;
    }
    Ok(())
}

pub(crate) fn ensure_regular_directory(path: &Path, label: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(eyre!(
                "refusing to use symlinked {label} directory {}",
                path.display()
            ));
        }
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(eyre!("{label} path {} must be a directory", path.display()));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    }

    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)
                .wrap_err_with(|| format!("failed to inspect {}", path.display()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                Err(eyre!(
                    "refusing to use non-regular {label} directory {}",
                    path.display()
                ))
            } else {
                Ok(())
            }
        }
        Err(err) => Err(err).wrap_err_with(|| format!("failed to create {}", path.display())),
    }
}
