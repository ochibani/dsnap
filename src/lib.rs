mod dsnapkg;
pub mod detect_distro;
mod tree;

use chrono::{Local, NaiveDateTime};
use configparser::ini::{Ini, WriteOptions};
use ctrlc;
use curl::easy::{Easy, HttpVersion, List};
use detect_distro as detect;
use nix::mount::{MntFlags, mount, MsFlags, umount2};
use nix::sched::{unshare, CloneFlags};
use nix::unistd::{chdir, chroot as sys_chroot, pivot_root};
use partition_identity::{PartitionID, PartitionSource};
use proc_mounts::MountIter;
use rustix::path::Arg;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{copy, DirBuilder, File, OpenOptions, Permissions, read_dir, read_to_string, symlink_metadata};
use std::io::{BufRead, BufReader, Error, ErrorKind, Read, stdin, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tempfile::TempDir;
use tree::*; // TODO Drop python-anytree
use walkdir::WalkDir;

//  Select file system foramt
// Default use btrfs
#[cfg(feature = "btrfs")]
mod btrfs;
#[cfg(feature = "btrfs")]
use btrfs::*;
//#[cfg(feature = "zfs")] //TODO
//mod zfs;
//#[cfg(feature = "zfs")] //TODO
//use zfs::*;

// Select bootloader
#[cfg(feature = "grub")]
pub mod grub;
#[cfg(feature = "grub")]
use grub::*;
//TODO add systemd-boot

// Select package manager
//#[cfg(feature = "apk")]
//use dsnapkg::apk::*; // TODO
#[cfg(feature = "apt")]
use dsnapkg::apt::*;
#[cfg(feature = "dnf")]
use dsnapkg::dnf::*;
//#[cfg(feature = "pkgtool")] // TODO
//use dsnapkg::pkgtool::*;
//#[cfg(feature = "portage")] // TODO
//use dsnapkg::portage::*;
//#[cfg(feature = "xbps")] // TODO
//use dsnapkg::xbps::*;
#[cfg(feature = "pacman")]
// Default
use dsnapkg::pacman::*;

// Check if directory mutable
fn allow_dir_mut(mount_path: &str) -> bool {
    let clean = mount_path.trim_end_matches('/');
    if clean.is_empty() || clean.starts_with('/') {
        return false;
    }
    if Path::new(clean).components().any(|component| {
        matches!(component, Component::ParentDir | Component::RootDir | Component::Prefix(_))
    }) {
        return false;
    }
    let top = clean.split('/').next().unwrap_or("");
    let not_allowed = ["bin", "boot", "dev", "etc", "home", "lib", "lib64",
                       "media", "mnt", "proc", "root", "run", "sbin", "sys",
                       "tmp", "usr", ".snapshots"];
    Path::new(&format!("/{}", clean)).is_dir() && !not_allowed.contains(&top)
}

// Devices that package-manager hooks in a prepared chroot normally need.
// Host block devices are deliberately not exposed to chroot commands.
const CHROOT_DEVICES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];

// Re-mount an existing bind mount read-only with additional hardening flags.
fn remount_read_only(path: &str, flags: MsFlags) -> nix::Result<()> {
    mount(Some("none"), path, Some("none"),
          MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY | flags,
          None::<&str>)
}

fn valid_token(value: &str, allowed: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.contains("..")
        && value.chars().all(|ch| {
            !ch.is_control() && !ch.is_whitespace()
                && (ch.is_ascii_alphanumeric() || allowed.contains(ch))
        })
}

pub fn validate_package_specs(pkgs: &[String]) -> Result<(), Error> {
    for pkg in pkgs {
        if !valid_token(pkg, "._-+~:=@/^") {
            return Err(Error::new(ErrorKind::InvalidInput,
                                  format!("Invalid package specification: {}", audit_escape(pkg))));
        }
    }
    Ok(())
}

pub fn validate_service_names(services: &[String]) -> Result<(), Error> {
    for service in services {
        if !valid_token(service, "._-@") {
            return Err(Error::new(ErrorKind::InvalidInput,
                                  format!("Invalid systemd unit name: {}", audit_escape(service))));
        }
    }
    Ok(())
}

pub fn validate_profile_name(profile: &str) -> Result<(), Error> {
    if !profile.is_empty() && !valid_token(profile, "._-") {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Invalid profile name: {}", audit_escape(profile))));
    }
    Ok(())
}

pub fn validate_input_path(path: &str) -> Result<(), Error> {
    if path.is_empty() || path.chars().any(|ch| ch.is_control()) {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Invalid path: {}", audit_escape(path))));
    }
    Ok(())
}

// Export destinations are where root creates the stream, checksum and
// signature. Reject symlinked or group/world-writable parent directories so
// another user cannot redirect those writes.
fn validate_export_dir(path: &str) -> Result<(), Error> {
    validate_input_path(path)?;
    let dir = Path::new(path);
    if !dir.is_absolute() || dir.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Invalid export directory: {}", audit_escape(path))));
    }
    for ancestor in dir.ancestors() {
        let meta = symlink_metadata(ancestor)?;
        if meta.file_type().is_symlink() || meta.mode() & 0o022 != 0 {
            return Err(Error::new(ErrorKind::PermissionDenied,
                                  format!("Unsafe export directory component: {}", ancestor.display())));
        }
    }
    if !dir.is_dir() {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Export directory does not exist: {}", audit_escape(path))));
    }
    Ok(())
}

// Reserve an output path exclusively before a helper writes to it. create_new
// fails if the path already exists, including as a symlink.
fn reserve_output_file(path: &str) -> Result<(), Error> {
    let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    drop(file);
    Ok(())
}

// User profiles are trusted configuration because they may contain command
// sections, so reject paths that another user could replace and paths that
// could traverse outside their parent directory.
pub fn validate_user_profile(path: &str) -> Result<(), Error> {
    if path.is_empty() {
        return Ok(());
    }
    if path.chars().any(|ch| ch.is_control()) {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Invalid user profile path: {}", audit_escape(path))));
    }
    let profile = Path::new(path);
    if !profile.is_absolute()
        || profile.components().any(|component| matches!(component, Component::ParentDir)) {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Invalid user profile path: {}", audit_escape(path))));
    }
    let meta = symlink_metadata(profile).map_err(|e| Error::new(ErrorKind::InvalidInput,
        format!("Cannot read user profile {}: {}", audit_escape(path), e)))?;
    if !meta.file_type().is_file() || meta.file_type().is_symlink() || meta.mode() & 0o022 != 0 {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Unsafe user profile path: {}", audit_escape(path))));
    }
    let mut parent = profile.parent().map(Path::to_path_buf);
    while let Some(dir) = parent {
        let dir_meta = symlink_metadata(&dir).map_err(|e| Error::new(ErrorKind::InvalidInput,
            format!("Cannot read profile directory {}: {}", dir.display(), e)))?;
        if dir_meta.file_type().is_symlink() || dir_meta.mode() & 0o022 != 0 {
            return Err(Error::new(ErrorKind::InvalidInput,
                                  format!("Unsafe profile directory: {}", dir.display())));
        }
        parent = dir.parent().map(Path::to_path_buf);
    }
    Ok(())
}

// Paths under these root-controlled directories are trusted without a
// detached profile signature.
const TRUSTED_PROFILE_KEYS_DIR: &str = "/etc/dsnap/profile-keys";
const ALLOWED_PROFILE_DIRS: [&str; 2] = ["/etc/dsnap/profiles.d", "/usr/share/dsnap/profiles"];

// Remove "." components so allowlist matching is stable. validate_user_profile
// has already rejected ".." and symlinks.
fn normalized_profile_path(path: &str) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::RootDir => normalized.push("/"),
            Component::Normal(part) => normalized.push(part),
            _ => {}
        }
    }
    normalized
}

fn profile_path_is_allowlisted(path: &str) -> bool {
    let normalized = normalized_profile_path(path);
    ALLOWED_PROFILE_DIRS.iter().any(|dir| normalized.starts_with(dir))
}

fn profile_path_root_owned(path: &str) -> Result<(), Error> {
    let meta = symlink_metadata(path)?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(Error::new(ErrorKind::PermissionDenied,
                              format!("Unsafe user profile {}: must be root-owned and not writable by group or others.",
                                      audit_escape(path))));
    }
    let mut parent = Path::new(path).parent();
    while let Some(dir) = parent {
        let dir_meta = symlink_metadata(dir)?;
        if dir_meta.uid() != 0 || dir_meta.mode() & 0o022 != 0 {
            return Err(Error::new(ErrorKind::PermissionDenied,
                                  format!("Unsafe profile directory {}: must be root-owned and not writable by group or others.",
                                          dir.display())));
        }
        parent = dir.parent();
    }
    Ok(())
}

// Verify a detached GPG signature against the profile trust store. The data
// path is the temporary copy that will be parsed, avoiding a swap between
// verification and loading.
fn verify_profile_signature(profile_path: &str, data_path: &str) -> Result<(), Error> {
    let signature = format!("{}.sig", profile_path);
    if !Path::new(&signature).is_file() {
        audit_log("verify-user-profile-signature", &[("path", profile_path), ("result", "missing")]);
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Missing signature file {}. Sign the profile or place it in an allowlisted directory.",
                                      audit_escape(&signature))));
    }
    profile_path_root_owned(&signature)?;

    secure_root_owned_dir(TRUSTED_PROFILE_KEYS_DIR)?;
    let home = TempDir::new()?;
    let mut imported = 0;
    for entry in read_dir(TRUSTED_PROFILE_KEYS_DIR)? {
        let entry = entry?;
        secure_root_owned_file(&entry.path())?;
        let status = Command::new("gpg")
            .args(["--batch", "--yes", "--homedir"])
            .arg(home.path())
            .arg("--import")
            .arg(entry.path())
            .status()?;
        if status.success() {
            imported += 1;
        }
    }
    if imported == 0 {
        audit_log("verify-user-profile-signature", &[("path", profile_path), ("result", "no-trusted-keys")]);
        return Err(Error::new(ErrorKind::PermissionDenied,
                              format!("No usable public keys found in {}.", TRUSTED_PROFILE_KEYS_DIR)));
    }

    let status = Command::new("gpg")
        .args(["--batch", "--homedir"])
        .arg(home.path())
        .arg("--verify")
        .arg(&signature)
        .arg(data_path)
        .status()?;
    if !status.success() {
        audit_log("verify-user-profile-signature", &[("path", profile_path), ("result", "invalid")]);
        return Err(Error::new(ErrorKind::InvalidData,
                              format!("Signature verification failed for {}.", audit_escape(profile_path))));
    }

    audit_log("verify-user-profile-signature", &[("path", profile_path), ("result", "verified")]);
    Ok(())
}

// Load a user profile through one trusted path: allowlisted or signed by
// default. --allow-unverified is an explicit audited escape hatch that still
// keeps the structural path checks.
fn load_user_profile(path: &str, allow_unverified: bool) -> Result<Ini, Error> {
    validate_user_profile(path)?;
    let allowlisted = profile_path_is_allowlisted(path);
    if allowlisted {
        profile_path_root_owned(path)?;
    }
    // Read once and parse the temporary copy so verification and parsing see
    // exactly the same bytes.
    let bytes = std::fs::read(path)?;
    let dir = TempDir::new()?;
    let temp = dir.path().join("profile.ini");
    let temp_str = temp.to_string_lossy().into_owned();
    let mut temp_file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
    temp_file.write_all(&bytes)?;
    drop(temp_file);

    if allowlisted {
        audit_log("user-profile", &[("path", path), ("result", "allowlisted")]);
    } else if allow_unverified {
        eprintln!("warning: loading {} without signed profile verification; use --allow-unverified only for trusted profiles.", path);
        audit_log("user-profile", &[("path", path), ("result", "unverified")]);
    } else {
        verify_profile_signature(path, &temp_str)?;
        audit_log("user-profile", &[("path", path), ("result", "signed")]);
    }

    let mut profconf = Ini::new_cs();
    profconf.set_comment_symbols(&['#']);
    profconf.set_multiline(true);
    profconf.load(&temp_str).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok(profconf)
}

// Paths listed under [system-configuration] are appended to snapshot roots.
pub fn validate_system_config_path(path: &str) -> Result<(), Error> {
    if path.is_empty() || path.chars().any(|ch| ch.is_control()) {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Invalid system configuration path: {}", audit_escape(path))));
    }
    let config = Path::new(path);
    if !config.is_absolute()
        || config.components().any(|component| matches!(component, Component::ParentDir)) {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Invalid system configuration path: {}", audit_escape(path))));
    }
    Ok(())
}

// Build a Command that enters root with chroot(2) and changes to / in the
// child before the program runs. This replaces the external chroot helper.
pub fn chroot_process(root: &str, program: &str) -> Result<Command, Error> {
    let root = CString::new(root).map_err(|_| {
        Error::new(ErrorKind::InvalidInput, "Invalid chroot root.")
    })?;
    let slash = CString::new("/").expect("static path has no NUL");
    let mut cmd = Command::new(program);
    unsafe {
        cmd.pre_exec(move || {
            if libc::chroot(root.as_ptr()) != 0 {
                return Err(Error::last_os_error());
            }
            if libc::chdir(slash.as_ptr()) != 0 {
                return Err(Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(cmd)
}

// Run a command inside a chroot with argv, never through a shell.
pub fn run_chroot(root: &str, program: &str, args: &[&str]) -> Result<(), Error> {
    let status = chroot_process(root, program)?.args(args).status()?;
    if !status.success() {
        return Err(Error::new(ErrorKind::Other,
                              format!("Command failed in {}: {} {}",
                                      root, program, args.join(" "))));
    }
    Ok(())
}

// A configured EDITOR must resolve to a root-owned executable in trusted
// directories. Absolute paths are checked directly. Bare command names are
// searched only in fixed system directories, never through PATH, so a
// user-owned editor cannot run with dsnap's root privileges.
fn trusted_editor_file(path: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let meta = symlink_metadata(&canonical).ok()?;
    if !meta.file_type().is_file() || meta.uid() != 0
        || meta.mode() & 0o022 != 0 || meta.mode() & 0o111 == 0 {
        return None;
    }
    for ancestor in canonical.ancestors() {
        let dir_meta = symlink_metadata(ancestor).ok()?;
        if dir_meta.uid() != 0 || dir_meta.mode() & 0o022 != 0 {
            return None;
        }
    }
    Some(canonical)
}

fn trusted_editor_path(program: &str, allow_bare_name: bool) -> Option<PathBuf> {
    if program.starts_with('/') {
        return trusted_editor_file(Path::new(program));
    }
    if !allow_bare_name || program.contains('/') {
        return None;
    }
    const TRUSTED_EDITOR_DIRS: [&str; 6] = [
        "/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin",
    ];
    for dir in TRUSTED_EDITOR_DIRS {
        if let Some(path) = trusted_editor_file(&Path::new(dir).join(program)) {
            return Some(path);
        }
    }
    None
}

// Launch the configured editor without shell expansion. EDITOR may contain
// arguments, but metacharacters are treated as literal path text.
fn run_editor(path: &str, allow_bare_name: bool) -> Result<(), Error> {
    let editor = std::env::var("EDITOR").unwrap_or_default();
    let candidates: Vec<String> = if editor.trim().is_empty() {
        ["nano", "vi", "vim", "nvim", "micro"].iter().map(|s| s.to_string()).collect()
    } else {
        vec![editor]
    };

    for candidate in candidates {
        let mut parts = candidate.split_whitespace();
        let Some(program) = parts.next() else { continue; };
        let Some(program) = trusted_editor_path(program, allow_bare_name) else { continue; };
        let mut command = Command::new(program);
        command.args(parts).arg(path);
        match command.status() {
            Ok(status) => {
                if !status.success() {
                    eprintln!("The editor exited with an error; committing the changes as it is.");
                }
                return Ok(());
            }
            Err(_) => continue,
        }
    }
    Err(Error::new(ErrorKind::NotFound, "No trusted text editor available!"))
}

// Trust anchor for verifying signed exports. Only root-owned keys here count.
const TRUSTED_EXPORT_KEYS_DIR: &str = "/etc/dsnap/export-keys";

// Reject a key directory that a non-root user could replace.
fn secure_root_owned_dir(path: &str) -> Result<(), Error> {
    let meta = symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir()
        || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(Error::new(ErrorKind::PermissionDenied,
                              format!("Unsafe root-owned key directory {}: must be a root-owned directory not writable by group or others.",
                                      audit_escape(path))));
    }
    Ok(())
}

// Apply the same ownership and write-permission checks to each key file.
fn secure_root_owned_file(path: &Path) -> Result<(), Error> {
    let meta = symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file()
        || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(Error::new(ErrorKind::PermissionDenied,
                              format!("Unsafe root-owned key file {}: must be a root-owned regular file not writable by group or others.",
                                      audit_escape(&path.to_string_lossy()))));
    }
    Ok(())
}

// SHA-512 emits 128 hexadecimal characters for a digest.
fn valid_sha512(value: &str) -> bool {
    value.len() == 128 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

// Compute SHA-512 in-process so privileged verification does not depend on a
// command resolved through PATH.
fn checksum_for(path: &str) -> Result<String, Error> {
    use sha2::{Digest, Sha512};

    let mut file = File::open(path).map_err(|e| Error::new(e.kind(),
        format!("Failed to open {} for checksum: {}", audit_escape(path), e)))?;
    let mut hasher = Sha512::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|e| Error::new(e.kind(),
            format!("Failed to checksum {}: {}", audit_escape(path), e)))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let hex = b"0123456789abcdef";
    let mut checksum = String::with_capacity(128);
    for byte in digest.iter() {
        checksum.push(hex[(byte >> 4) as usize] as char);
        checksum.push(hex[(byte & 0x0f) as usize] as char);
    }
    if !valid_sha512(&checksum) {
        return Err(Error::new(ErrorKind::InvalidData,
                              format!("Invalid checksum for {}.", audit_escape(path))));
    }
    Ok(checksum)
}

// Format a standard sha512sum-compatible sidecar line. Leading backslash and
// escaping match coreutils when the filename contains a backslash or newline.
fn checksum_line(checksum: &str, path: &str) -> String {
    if path.contains('\\') || path.contains('\n') {
        let mut escaped = String::with_capacity(path.len());
        for ch in path.chars() {
            match ch {
                '\\' => escaped.push_str("\\\\"),
                '\n' => escaped.push_str("\\n"),
                _ => escaped.push(ch),
            }
        }
        format!("\\{}  {}\n", checksum, escaped)
    } else {
        format!("{}  {}\n", checksum, path)
    }
}

// Write a standard sha512sum sidecar beside the exported stream.
fn write_checksum_file(path: &str) -> Result<(), Error> {
    let checksum = checksum_for(path)?;
    let line = checksum_line(&checksum, path);
    let sidecar = format!("{}.sha512", path);
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600)
                                     .open(&sidecar)?;
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

// Sign the checksum sidecar with the administrator-selected GPG key.
// --local-user= keeps the key argument from being parsed as another option.
fn sign_checksum_file(path: &str, signing_key: &str) -> Result<(), Error> {
    if signing_key.trim().is_empty() || signing_key.chars().any(|ch| ch.is_control()) {
        return Err(Error::new(ErrorKind::InvalidInput,
                              "Invalid GPG signing key."));
    }
    let signature = format!("{}.sig", path);
    reserve_output_file(&signature)?;
    let status = Command::new("gpg")
        .args(["--batch", "--yes", "--armor", "--detach-sign"])
        .arg(format!("--local-user={}", signing_key))
        .arg("--output").arg(&signature)
        .arg(path)
        .status()?;
    if !status.success() {
        let _ = std::fs::remove_file(&signature);
        return Err(Error::new(ErrorKind::Other,
                              format!("Failed to sign checksum file {}.", audit_escape(path))));
    }
    audit_log("sign-export-checksum", &[("checksum", path), ("key", signing_key)]);
    Ok(())
}

// Verify the detached signature against the local trust store.
// A temporary GNUPGHOME keeps root's normal keyring out of this decision.
fn verify_snapshot_signature(digest_path: &str, data_path: &str) -> Result<(), Error> {
    let signature = format!("{}.sig", digest_path);
    if !Path::new(&signature).is_file() {
        audit_log("verify-import-signature", &[("path", digest_path), ("result", "missing")]);
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Missing signature file {}. Re-export with dsnap export or pass --allow-unverified for a trusted legacy export.",
                                      audit_escape(&signature))));
    }

    secure_root_owned_dir(TRUSTED_EXPORT_KEYS_DIR)?;
    let home = TempDir::new()?;
    let mut imported = 0;
    // Import every trusted public key into the isolated homedir.
    for entry in read_dir(TRUSTED_EXPORT_KEYS_DIR)? {
        let entry = entry?;
        secure_root_owned_file(&entry.path())?;
        let status = Command::new("gpg")
            .args(["--batch", "--yes", "--homedir"])
            .arg(home.path())
            .arg("--import")
            .arg(entry.path())
            .status()?;
        if status.success() {
            imported += 1;
        }
    }
    if imported == 0 {
        audit_log("verify-import-signature", &[("path", digest_path), ("result", "no-trusted-keys")]);
        return Err(Error::new(ErrorKind::PermissionDenied,
                              format!("No usable public keys found in {}.", TRUSTED_EXPORT_KEYS_DIR)));
    }

    // The signature is over the checksum file, not the archive itself.
    let status = Command::new("gpg")
        .args(["--batch", "--homedir"])
        .arg(home.path())
        .arg("--verify")
        .arg(&signature)
        .arg(data_path)
        .status()?;
    if !status.success() {
        audit_log("verify-import-signature", &[("path", digest_path), ("result", "invalid")]);
        return Err(Error::new(ErrorKind::InvalidData,
                              format!("Signature verification failed for {}.", audit_escape(digest_path))));
    }

    audit_log("verify-import-signature", &[("path", digest_path), ("result", "verified")]);
    Ok(())
}

// Verify authenticity and integrity before an import reaches btrfs receive.
// --allow-unverified is an explicit, audited escape hatch for trusted legacy exports.
fn verify_snapshot_checksum_for(source_path: &str, data_path: &str,
                                allow_unverified: bool) -> Result<(), Error> {
    let sidecar = format!("{}.sha512", source_path);
    if allow_unverified {
        eprintln!("warning: importing {} without signed checksum verification; use --allow-unverified only for trusted legacy exports.", source_path);
        audit_log("verify-import-checksum", &[("path", source_path), ("result", "unverified")]);
        return Ok(());
    }
    if !Path::new(&sidecar).is_file() {
        return Err(Error::new(ErrorKind::InvalidInput,
                              format!("Missing checksum file {}. Re-export with dsnap export or pass --allow-unverified for a trusted legacy export.",
                                      audit_escape(&sidecar))));
    }

    // Pin both the checksum sidecar and the stream before verification. The
    // signature is checked against the pinned sidecar, and the digest is
    // computed over the pinned stream, so later path swaps cannot affect the
    // data that btrfs receive will consume.
    let sidecar_bytes = std::fs::read(&sidecar)?;
    let pin_dir = TempDir::new()?;
    let pinned_sidecar = pin_dir.path().join("checksum.sha512");
    let pinned_sidecar_str = pinned_sidecar.to_string_lossy().into_owned();
    let mut pinned = OpenOptions::new().write(true).create_new(true).mode(0o600)
                                       .open(&pinned_sidecar)?;
    pinned.write_all(&sidecar_bytes)?;
    drop(pinned);

    verify_snapshot_signature(&sidecar, &pinned_sidecar_str)?;

    let expected_line = read_to_string(&pinned_sidecar)?;
    let expected = expected_line.split_whitespace().next().unwrap_or("");
    if !valid_sha512(expected) {
        return Err(Error::new(ErrorKind::InvalidData,
                              format!("Invalid checksum file {}.", audit_escape(&sidecar))));
    }

    let actual = checksum_for(data_path)?;
    if !expected.eq_ignore_ascii_case(&actual) {
        audit_log("verify-import-checksum", &[("path", source_path), ("result", "mismatch")]);
        return Err(Error::new(ErrorKind::InvalidData,
                              format!("Checksum mismatch for {}. Expected {}, got {}. The export may be corrupt or tampered with.",
                                      audit_escape(source_path), expected, actual)));
    }

    audit_log("verify-import-checksum", &[("path", source_path), ("result", "verified")]);
    Ok(())
}

// Keep untrusted values from creating extra log records.
fn audit_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\\' => escaped.push_str("\\\\"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

// Append to a local audit trail. Logging is best-effort: a missing log mount
// must not prevent the underlying administrative operation from proceeding.
pub fn audit_log(action: &str, details: &[(&str, &str)]) {
    let dir = "/.snapshots/dsnap";
    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(0o700);
    if builder.create(dir).is_err() {
        return;
    }
    let _ = std::fs::set_permissions(dir, Permissions::from_mode(0o700));
    let timestamp = Local::now().format("%Y-%m-%dT%H:%M:%S%:z");
    let mut line = format!("{} dsnap[{}] action={}", timestamp,
                           std::process::id(), audit_escape(action));
    for (key, value) in details {
        line.push_str(&format!(" {}={}", audit_escape(key), audit_escape(value)));
    }
    line.push('\n');
    let path = format!("{}/audit.log", dir);
    if let Ok(mut file) = OpenOptions::new().mode(0o600).create(true).append(true)
                                           .open(&path) {
        let _ = file.write_all(line.as_bytes());
        let _ = std::fs::set_permissions(&path, Permissions::from_mode(0o600));
    }
}

fn secure_boot_enabled() -> Option<bool> {
    let path = "/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";
    let bytes = std::fs::read(path).ok()?;
    bytes.get(4).copied().or_else(|| bytes.last().copied()).map(|value| value != 0)
}

fn esp_mount_is_writable() -> Option<bool> {
    let iter = MountIter::new().ok()?;
    for mount in iter.flatten() {
        let dest = mount.dest.to_string_lossy();
        if matches!(dest.as_ref(), "/boot/efi" | "/efi" | "/boot/efiesp") {
            return Some(!mount.options.iter().any(|option| option == "ro"));
        }
    }
    None
}

fn warn_if_world_writable(path: &str, label: &str, warnings: &mut Vec<String>) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.permissions().mode() & 0o002 != 0 {
            warnings.push(format!("{} is world-writable", label));
        }
    }
}

// Print warnings for boot-state issues that weaken dsnap's immutability model.
pub fn boot_security_warnings() -> Vec<String> {
    let mut warnings = Vec::new();
    if Path::new("/sys/firmware/efi").is_dir() {
        match secure_boot_enabled() {
            Some(false) => warnings.push("Secure Boot is disabled".to_string()),
            None => warnings.push("Secure Boot state could not be read".to_string()),
            Some(true) => {}
        }
    }
    if esp_mount_is_writable() == Some(true) {
        warnings.push("EFI System Partition is mounted writable".to_string());
    }
    for (path, label) in [("/.snapshots", "dsnap snapshot root"),
                          ("/.snapshots/dsnap", "dsnap state directory"),
                          ("/.snapshots/boot", "dsnap boot state"),
                          ("/boot", "/boot")] {
        warn_if_world_writable(path, label, &mut warnings);
    }
    for path in ["/boot/grub/grub.cfg", "/boot/grub2/grub.cfg"] {
        warn_if_world_writable(path, path, &mut warnings);
    }
    warnings
}

pub fn print_boot_security_warnings() {
    for warning in boot_security_warnings() {
        eprintln!("security warning: {}", warning);
    }
}

// Linux sandbox primitives used for prepared and live chroots.
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JEQ_K: u16 = 0x15;
const BPF_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
// CAP_SYS_MODULE, CAP_SYS_RAWIO, CAP_SYS_CHROOT, CAP_SYS_PTRACE,
// CAP_SYS_ADMIN, CAP_SYS_BOOT, CAP_SYS_TIME, CAP_MKNOD, CAP_SYSLOG.
const CHROOT_DROP_CAPS: [u32; 9] = [16, 17, 18, 19, 21, 22, 25, 27, 34];

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapUserHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapUserData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

#[derive(Clone)]
struct MacTransition {
    attr: String,
}

fn nix_io_error(e: nix::Error) -> Error {
    Error::from_raw_os_error(e as i32)
}

// Validate an optional mandatory-access-control transition. AppArmor and
// SELinux both use /proc/self/attr/exec, but with different value syntax.
fn mac_transition_from_env() -> Result<Option<MacTransition>, Error> {
    fn valid_label(label: &str) -> bool {
        !label.trim().is_empty() && label.len() <= 4096
            && !label.chars().any(|ch| ch == '\0' || ch == '\n' || ch == '\r')
    }

    if let Ok(label) = std::env::var("DSNAP_APPARMOR_PROFILE") {
        if !valid_label(&label) {
            return Err(Error::new(ErrorKind::InvalidInput, "Invalid AppArmor profile name."));
        }
        audit_log("mac-transition", &[("system", "apparmor"), ("label", &label)]);
        return Ok(Some(MacTransition {
            attr: format!("exec {}", label),
        }));
    }

    if let Ok(label) = std::env::var("DSNAP_SELINUX_CONTEXT") {
        if !valid_label(&label) {
            return Err(Error::new(ErrorKind::InvalidInput, "Invalid SELinux context."));
        }
        audit_log("mac-transition", &[("system", "selinux"), ("label", &label)]);
        return Ok(Some(MacTransition {
            attr: label,
        }));
    }

    Ok(None)
}

// Apply the requested MAC transition just before the chroot shell or command
// is executed. A configured transition must succeed or the command is denied.
fn apply_mac_transition(transition: Option<&MacTransition>) -> Result<(), Error> {
    if let Some(transition) = transition {
        let mut attr = OpenOptions::new().write(true).open("/proc/self/attr/exec")?;
        attr.write_all(transition.attr.as_bytes())?;
    }
    Ok(())
}

// Drop capabilities that are never needed by package-manager hooks in a
// chroot. Administrative capabilities needed by the package manager itself
// are intentionally kept.
fn drop_chroot_capabilities() -> Result<(), Error> {
    let header = CapUserHeader { version: LINUX_CAPABILITY_VERSION_3, pid: 0 };
    let mut data = [CapUserData::default(); 2];
    if unsafe { libc::syscall(libc::SYS_capget, &header, data.as_mut_ptr()) } != 0 {
        return Err(Error::last_os_error());
    }
    for cap in CHROOT_DROP_CAPS {
        let word = (cap / 32) as usize;
        let mask = 1u32 << (cap % 32);
        data[word].effective &= !mask;
        data[word].permitted &= !mask;
        data[word].inheritable &= !mask;
    }
    if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

fn seccomp_arch() -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    {
        Some(AUDIT_ARCH_X86_64)
    }
    #[cfg(target_arch = "aarch64")]
    {
        Some(AUDIT_ARCH_AARCH64)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        None
    }
}

// Block kernel-level escape and reconfiguration primitives inside the chroot.
// This is a denylist so ordinary package-manager syscalls keep working.
fn install_chroot_seccomp() -> Result<(), Error> {
    let arch = match seccomp_arch() {
        Some(arch) => arch,
        None => {
            eprintln!("security warning: seccomp is not configured for this architecture");
            return Ok(());
        }
    };
    let blocked = [
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_ptrace,
        libc::SYS_init_module,
        libc::SYS_delete_module,
        libc::SYS_finit_module,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_userfaultfd,
        libc::SYS_syslog,
        libc::SYS_reboot,
    ];

    let mut filter = Vec::with_capacity(6 + blocked.len() * 3 + 1);
    // Reject syscalls from an ABI other than the one dsnap was built for.
    filter.push(SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 4 });
    filter.push(SockFilter { code: BPF_JEQ_K, jt: 1, jf: 0, k: arch });
    filter.push(SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_KILL_PROCESS });
    // Reject x32 syscalls on x86_64; the x32 bit can bypass number checks.
    filter.push(SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 0 });
    filter.push(SockFilter { code: BPF_JSET_K, jt: 0, jf: 1, k: X32_SYSCALL_BIT });
    filter.push(SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_KILL_PROCESS });
    for nr in blocked {
        filter.push(SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 0 });
        filter.push(SockFilter { code: BPF_JEQ_K, jt: 0, jf: 1, k: nr as u32 });
        filter.push(SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_KILL_PROCESS });
    }
    filter.push(SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW });

    let prog = SockFprog { len: filter.len() as u16, filter: filter.as_ptr() };
    if unsafe { libc::syscall(libc::SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog as *const SockFprog) } != 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

// Enter the target root in a child process: prefer pivot_root in a private
// mount namespace, fall back to chroot where the kernel disallows pivot_root.
fn harden_chroot_child(root: &str, put_old: &str, mac: Option<&MacTransition>) -> Result<(), Error> {
    let private = unshare(CloneFlags::CLONE_NEWNS).is_ok();
    if private {
        mount(None::<&str>, "/", None::<&str>,
              MsFlags::MS_PRIVATE | MsFlags::MS_REC, None::<&str>)
            .map_err(nix_io_error)?;
        if pivot_root(root, put_old).is_ok() {
            chdir("/").map_err(nix_io_error)?;
            let _ = umount2(Path::new("/.dsnap-oldroot"), MntFlags::MNT_DETACH);
        } else {
            eprintln!("security warning: pivot_root unavailable; using chroot fallback");
            sys_chroot(root).map_err(nix_io_error)?;
            chdir("/").map_err(nix_io_error)?;
        }
    } else {
        eprintln!("security warning: private mount namespace unavailable; using chroot fallback");
        sys_chroot(root).map_err(nix_io_error)?;
        chdir("/").map_err(nix_io_error)?;
    }

    apply_mac_transition(mac)?;
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(Error::last_os_error());
    }
    drop_chroot_capabilities()?;
    install_chroot_seccomp()?;
    Ok(())
}

// Run /bin/sh inside the target root with sandbox hardening applied in the
// child. The executable is resolved after pre_exec, so it comes from the
// target root, not the host.
fn run_sandboxed_chroot(path: &str, args: &[&str]) -> Result<ExitStatus, Error> {
    let mac = mac_transition_from_env()?;
    let root = path.to_string();
    let put_old = format!("{}/.dsnap-oldroot", path);
    DirBuilder::new().recursive(true).create(&put_old)?;

    let child_mac = mac.clone();
    let child_put_old = put_old.clone();
    let mut cmd = Command::new("/bin/sh");
    cmd.args(args);
    unsafe {
        cmd.pre_exec(move || harden_chroot_child(&root, &child_put_old, child_mac.as_ref()));
    }
    let status = cmd.status()?;
    let _ = std::fs::remove_dir(&put_old);
    Ok(status)
}

// dsnap chroot mounts
pub fn dsnap_mounts(i: &str, chr: &str) -> nix::Result<()> {
    #[cfg(feature = "btrfs")]
    let file_system = "btrfs";
    let snapshot_path = format!("/.snapshots/rootfs/snapshot-{}{}", chr, i);

    // Mount snapshot to itself as a bind mount
    mount(Some(snapshot_path.as_str()), snapshot_path.as_str(),
          Some(file_system), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    // Every chroot gets a minimal private /dev. Live shells no longer inherit
    // the host's full device directory.
    let dev_path = format!("{}/dev", snapshot_path);
    DirBuilder::new().recursive(true).create(&dev_path)
                     .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
    mount(Some("tmpfs"), dev_path.as_str(), Some("tmpfs"),
          MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
          Some("size=1m,mode=755"))?;
    for (link, target) in [("fd", "/proc/self/fd"),
                           ("stdin", "/proc/self/fd/0"),
                           ("stdout", "/proc/self/fd/1"),
                           ("stderr", "/proc/self/fd/2")] {
        let _ = symlink(target, format!("{}/{}", dev_path, link));
    }
    // Mount a private devpts instance inside the chroot
    DirBuilder::new().recursive(true)
                     .create(format!("{}/dev/pts", snapshot_path))
                     .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
    mount(Some("devpts"), format!("{}/dev/pts", snapshot_path).as_str(),
          Some("devpts"), MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
          Some("newinstance,ptmxmode=666,gid=5,mode=620"))?;
    // Point /dev/ptmx at this instance instead of the host's legacy ptmx.
    // The bind target must exist before mount(2); the fresh /dev tmpfs above
    // does not create it, so create an empty placeholder first.
    let ptmx = format!("{}/dev/ptmx", snapshot_path);
    File::create(&ptmx)
         .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
    mount(Some(format!("{}/dev/pts/ptmx", snapshot_path).as_str()),
          ptmx.as_str(), Some(file_system), MsFlags::MS_BIND, None::<&str>)?;
    // Mount private shared memory inside the chroot
    DirBuilder::new().recursive(true)
                     .create(format!("{}/dev/shm", snapshot_path))
                     .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
    mount(Some("tmpfs"), format!("{}/dev/shm", snapshot_path).as_str(),
          Some("tmpfs"), MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
          Some("size=64m,mode=1777"))?;
    // Bind only the required character devices into the chroot.
    for name in CHROOT_DEVICES {
        let source = format!("/dev/{}", name);
        if !Path::new(&source).exists() {
            continue;
        }
        let target = format!("{}/{}", dev_path, name);
        File::create(&target)
             .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
        mount(Some(source.as_str()), target.as_str(), Some(file_system),
              MsFlags::MS_BIND, None::<&str>)?;
    }
    // grub2-mkconfig resolves the mounted root/boot device via its /dev node.
    // Bind only those block devices into the private /dev directory.
    let mut block_devices: Vec<String> = Vec::new();
    if let Ok(mounts) = read_to_string("/proc/mounts") {
        for line in mounts.lines() {
            let mut fields = line.split_whitespace();
            let source = fields.next().unwrap_or("");
            let mountpoint = fields.next().unwrap_or("");
            if (mountpoint == "/" || mountpoint == "/boot")
                && source.starts_with("/dev/")
                && Path::new(source).exists() {
                block_devices.push(source.to_string());
            }
        }
    }
    if let Ok(part) = get_part() {
        if Path::new(&part).exists() {
            block_devices.push(part);
        }
    }
    block_devices.sort();
    block_devices.dedup();
    for device in block_devices {
        let rel = device.strip_prefix("/dev/").unwrap_or(device.trim_start_matches('/'));
        let target = format!("{}/{}", dev_path, rel);
        if let Some(parent) = Path::new(&target).parent() {
            DirBuilder::new().recursive(true).create(parent)
                             .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
        }
        if !Path::new(&target).exists() {
            File::create(&target)
                 .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
        }
        mount(Some(device.as_str()), target.as_str(), Some(file_system),
              MsFlags::MS_BIND, None::<&str>)?;
    }
    // grub2-mkconfig checks /dev/disk/by-uuid to decide whether to write a
    // UUID-based root= parameter instead of a kernel device name. Expose the
    // read-only symlink directories for the block devices bound above.
    for dir in ["/dev/disk/by-uuid", "/dev/disk/by-partuuid"] {
        if Path::new(dir).is_dir() {
            let target = format!("{}/{}", dev_path, dir.trim_start_matches("/dev/"));
            if let Some(parent) = Path::new(&target).parent() {
                DirBuilder::new().recursive(true).create(parent)
                                 .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
            }
            if !Path::new(&target).exists() {
                DirBuilder::new().recursive(true).create(&target)
                                 .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
            }
            mount(Some(dir), target.as_str(), Some(file_system),
                  MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
            let _ = remount_read_only(&target, MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC);
        }
    }
    // Prevent new device nodes and remounts from inside the chroot. Some
    // kernels reject read-only remounts of shared binds, so keep this
    // best-effort and report the missed hardening instead of aborting.
    if let Err(e) = remount_read_only(&dev_path, MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC) {
        eprintln!("security warning: failed to harden /dev: {}", e);
    }
    // Mount /etc
    if chr != "chr" {
        mount(Some("/etc"), format!("{}/etc", snapshot_path).as_str(),
              Some(file_system), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    }
    // Mount /home
    mount(Some("/home"), format!("{}/home", snapshot_path).as_str(),
          Some(file_system), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    // Mount /srv when it exists on the live system
    if Path::new("/srv").is_dir() {
        DirBuilder::new().recursive(true)
                         .create(format!("{}/srv", snapshot_path))
                         .map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
        mount(Some("/srv"), format!("{}/srv", snapshot_path).as_str(),
              Some(file_system), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    }
    // Mount /proc
    mount(Some("/proc"), format!("{}/proc", snapshot_path).as_str(),
          Some("proc"), MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV, None::<&str>)?;
    // Mount /root
    mount(Some("/root"), format!("{}/root", snapshot_path).as_str(),
          Some(file_system), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    // Every chroot gets private runtime directories. Host /run state is not
    // exposed, including for live shells.
    mount(Some("tmpfs"), format!("{}/run", snapshot_path).as_str(),
          Some("tmpfs"), MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
          Some("size=64m,mode=755"))?;
    // Mount /sys
    mount(Some("/sys"), format!("{}/sys", snapshot_path).as_str(),
          Some("sysfs"), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    if let Err(e) = remount_read_only(&format!("{}/sys", snapshot_path),
                                      MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV) {
        eprintln!("security warning: failed to harden /sys: {}", e);
    }
    // Mount a private /tmp in every chroot.
    mount(Some("tmpfs"), format!("{}/tmp", snapshot_path).as_str(),
          Some("tmpfs"), MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
          Some("size=256m,mode=1777"))?;
    // Mount /var
    if chr != "chr" {
    mount(Some("/var"), format!("{}/var", snapshot_path).as_str(),
          Some(file_system), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    }

    // Check EFI
    if is_efi() {
        // Mount /sys/firmware/efi/efivars
        mount(Some("/sys/firmware/efi/efivars"), format!("{}/sys/firmware/efi/efivars", snapshot_path).as_str(),
              Some("efivarfs"), MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_SLAVE, None::<&str>)?;
    }

    Ok(())
}

// Mount the host resolver configuration into a prepared chroot. This must run
// after the chroot's /etc has been populated: copying into a directory that
// already has the resolv.conf bind mount would overwrite the live file.
pub fn dsnap_mount_resolv(snapshot_path: &str) -> nix::Result<()> {
    #[cfg(feature = "btrfs")]
    let file_system = "btrfs";
    // Mount /etc/resolv.conf
    if Path::new(&format!("{}/etc/resolv.conf", snapshot_path)).try_exists().map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))? {
        mount(Some("/etc/resolv.conf"), format!("{}/etc/resolv.conf", snapshot_path).as_str(),
              Some(file_system), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    } else {
        // Fedora links file to /run/systemd/resolve/stub-resolv.conf
        DirBuilder::new().recursive(true)
                         .create(format!("{}/run/systemd/resolve", snapshot_path)).map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
        File::create(format!("{}/run/systemd/resolve/stub-resolv.conf", snapshot_path)).map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))?;
        mount(Some("/etc/resolv.conf"), format!("{}/run/systemd/resolve/stub-resolv.conf", snapshot_path).as_str(),
              Some(file_system), MsFlags::MS_BIND | MsFlags::MS_SLAVE, None::<&str>)?;
    }

    Ok(())
}

// dsnap chroot umounts
pub fn dsnap_umounts(i: &str, chr: &str) -> nix::Result<()> {
    dsnap_umounts_inner(i, chr, false)
}

// Tolerant variant for teardown paths: detaching a recursive live-root bind
// can also detach prepared chroot mounts, so EINVAL/ENOENT must not abort the
// rest of the unwind.
pub fn dsnap_umounts_quiet(i: &str, chr: &str) -> nix::Result<()> {
    dsnap_umounts_inner(i, chr, true)
}

fn umount_chroot(path: &str, flags: MntFlags, tolerant: bool) -> nix::Result<()> {
    match umount2(Path::new(path), flags) {
        Ok(()) => Ok(()),
        Err(nix::errno::Errno::EINVAL) | Err(nix::errno::Errno::ENOENT) if tolerant => Ok(()),
        Err(e) => Err(e),
    }
}

fn dsnap_umounts_inner(i: &str, chr: &str, tolerant: bool) -> nix::Result<()> {
    let snapshot_path = format!("/.snapshots/rootfs/snapshot-{}{}", chr, i);

    // Umount in reverse order
    // Umount /etc/resolv.conf. Only chroot flows mount a separate resolver
    // bind; live flows bind the host /etc directly, so there is nothing to
    // unmount here and an unmount would fail with EINVAL.
    if chr == "chr" {
        if Path::new(&format!("{}/etc/resolv.conf", snapshot_path)).try_exists().map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error().unwrap_or(5)))? {
            umount_chroot(&format!("{}/etc/resolv.conf", snapshot_path), MntFlags::empty(), tolerant)?;
        } else {
            umount_chroot(&format!("{}/run/systemd/resolve/stub-resolv.conf", snapshot_path),
                          MntFlags::empty(), tolerant)?;
            // Only remove the file we created; /run is a bind of the host's
            // /run (or a shared path), so removing the directory would
            // destroy the live host's systemd-resolved state
            let _ = std::fs::remove_file(format!("{}/run/systemd/resolve/stub-resolv.conf", snapshot_path));
        }
    }

    // Check EFI
    if is_efi() {
        // Umount /sys/firmware/efi/efivars
        umount_chroot(&format!("{}/sys/firmware/efi/efivars", snapshot_path),
                      MntFlags::empty(), tolerant)?;
    }

    // Umount /var
    if chr != "chr" {
        umount_chroot(&format!("{}/var", snapshot_path), MntFlags::empty(), tolerant)?;
    }
    // Umount chroot /tmp
    umount_chroot(&format!("{}/tmp", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /sys
    umount_chroot(&format!("{}/sys", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /run
    umount_chroot(&format!("{}/run", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /root
    umount_chroot(&format!("{}/root", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /proc
    umount_chroot(&format!("{}/proc", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /srv when present; EINVAL means it was never mounted
    umount_chroot(&format!("{}/srv", snapshot_path), MntFlags::MNT_DETACH, true)?;
    // Umount chroot /home
    umount_chroot(&format!("{}/home", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /etc
    if chr != "chr" {
        umount_chroot(&format!("{}/etc", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    }
    // Umount the minimal device binds before /dev itself
    for name in CHROOT_DEVICES {
        umount_chroot(&format!("{}/dev/{}", snapshot_path, name),
                      MntFlags::MNT_DETACH, true)?;
    }
    // Umount chroot /dev/shm
    umount_chroot(&format!("{}/dev/shm", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /dev/ptmx redirect
    umount_chroot(&format!("{}/dev/ptmx", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /dev/pts
    umount_chroot(&format!("{}/dev/pts", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot /dev
    umount_chroot(&format!("{}/dev", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;
    // Umount chroot directory
    umount_chroot(&format!("{}", snapshot_path), MntFlags::MNT_DETACH, tolerant)?;

    Ok(())
}

//dsnap version
pub fn dsnap_version() -> Result<String, Error> {
    let pkg = "distro-snapper";
    let version = pkg_query(pkg)?;
    Ok(version)
}

// Add node to branch
pub fn branch_create(snapshot: &str, desc: &str) -> Result<i32, Error> {
    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot branch as snapshot {} doesn't exist.", snapshot)));

    } else {
        // Find the next available snapshot number
        let i = find_new()?;
        // Check mutability
        let immutability = if check_mutability(snapshot) {
            false
        } else {
            true
        };

        // Create snapshot
        create_snapshot(&format!("/.snapshots/boot/boot-{}", snapshot),
                        &format!("/.snapshots/boot/boot-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/etc/etc-{}", snapshot),
                        &format!("/.snapshots/etc/etc-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/var/var-{}", snapshot),
                        &format!("/.snapshots/var/var-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-{}", snapshot),
                        &format!("/.snapshots/rootfs/snapshot-{}", i),
                        immutability)?;

        // Mark newly created snapshot as mutable
        if !immutability {
            File::create(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/mutable", i))?;
        }

        // Import tree file
        let tree = fstree()?;
        // Add child to node
        add_node_to_parent(&tree, snapshot, i)?;
        // Save tree to fstree
        write_tree(&tree)?;
        // Write description for snapshot
        if !desc.is_empty() {
            write_desc(&i.to_string(), &desc, true)?;
        }
        Ok(i)
    }
}

// Check if snapshot is mutable
pub fn check_mutability(snapshot: &str) -> bool {
    Path::new(&format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/mutable", snapshot))
        .try_exists()
        .unwrap_or(false)
}

// Check whether a snapshot or live root uses systemd. Detection is done
// inside the target, never on the host running dsnap.
pub fn has_systemd(snapshot: &str, chr: &str) -> Result<bool, Error> {
    let root = format!("/.snapshots/rootfs/snapshot-{}{}", chr, snapshot);
    Ok(Path::new(&format!("{}/usr/lib/systemd/system", root)).try_exists()?
       || Path::new(&format!("{}/etc/systemd/system", root)).try_exists()?)
}

// Check if snapshot profile was changed
fn check_profile(snapshot: &str) -> Result<(), Error> {
    println!("Saving the changes, Please wait.");
    let mut write_options = WriteOptions::default();
    write_options.blank_lines_between_sections = 1;

    fn section_keys(conf: &Ini, section: &str) -> Vec<String> {
        conf.get_map()
            .and_then(|m| m.get(section).cloned())
            .map(|s| s.keys().cloned().collect())
            .unwrap_or_default()
    }

    // Get values before edit
    let old_cfile = format!("/.snapshots/etc/etc-{}/dsnap/profile", snapshot);
    let mut old_profconf = Ini::new_cs();
    old_profconf.set_comment_symbols(&['#']);
    old_profconf.set_multiline(true);
    old_profconf.load(&old_cfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let old_system_pkgs = section_keys(&old_profconf, "system-packages");
    let old_pkgs = section_keys(&old_profconf, "profile-packages");
    let old_enable = section_keys(&old_profconf, "enable-services");

    // Get new values
    let cfile = format!("/.snapshots/rootfs/snapshot-chr{}/etc/dsnap/profile", snapshot);
    let mut profconf = Ini::new_cs();
    profconf.set_comment_symbols(&['#']);
    profconf.set_multiline(true);
    profconf.load(&cfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let new_system_pkgs = section_keys(&profconf, "system-packages");
    let new_pkgs = section_keys(&profconf, "profile-packages");
    let new_enable = section_keys(&profconf, "enable-services");

    // Apply changes
    // Install new system package(s)
    let mut system_pkgs_to_install: Vec<String> = Vec::new();
    for pkg in &new_system_pkgs {
        if !old_system_pkgs.contains(&pkg) {
            system_pkgs_to_install.push(pkg.to_string());
        }
    }
    if !system_pkgs_to_install.is_empty() && !is_system_locked() {
        install_package_helper_chroot(snapshot, &system_pkgs_to_install, true)?;
    } else if !system_pkgs_to_install.is_empty() && is_system_locked() {
        // Prevent install new system package(s)
        return Err(Error::new(ErrorKind::Unsupported, format!("Install system package(s) is not allowed.")));
    }

    // Install new profile package(s)
    let mut pkgs_to_install: Vec<String> = Vec::new();
    for pkg in &new_pkgs {
        if !old_pkgs.contains(&pkg) {
            pkgs_to_install.push(pkg.to_string());
        }
    }
    if !pkgs_to_install.is_empty() {
        install_package_helper_chroot(snapshot, &pkgs_to_install, true)?;
    }

    // Disable service(s) removed from enable-services
    let mut services_to_disable: Vec<String> = Vec::new();
    for service in &old_enable {
        if !new_enable.contains(service) {
            services_to_disable.push(service.to_string());
        }
    }
    if !services_to_disable.is_empty() {
        service_disable(snapshot, &services_to_disable, "chr")?;
    }

    // Enable new service(s)
    let mut services_to_enable: Vec<String> = Vec::new();
    for service in &new_enable {
        if !old_enable.contains(service) {
            services_to_enable.push(service.to_string());
        }
    }
    if !services_to_enable.is_empty() {
        service_enable(snapshot, &services_to_enable, "chr")?;
    }

    // Uninstall package(s) not in the new system-packages list
    let mut system_pkgs_to_uninstall: Vec<String> = Vec::new();
    for pkg in &old_system_pkgs {
        if !new_system_pkgs.contains(pkg) && !new_pkgs.contains(pkg) {
            system_pkgs_to_uninstall.push(pkg.to_string());
        }
    }
    if !system_pkgs_to_uninstall.is_empty() && !is_system_locked() {
        uninstall_package_helper_chroot(snapshot, &system_pkgs_to_uninstall, true)?;
    } else if !system_pkgs_to_uninstall.is_empty() && is_system_locked() {
        // Prevent remove of system package from profile
        return Err(Error::new(ErrorKind::Unsupported, "Remove system package(s) is not allowed.".to_string()));
    }

    // Uninstall package(s) not in the new profile-packages list
    let mut pkgs_to_uninstall: Vec<String> = Vec::new();
    for pkg in &old_pkgs {
        if !new_pkgs.contains(pkg) && !new_system_pkgs.contains(pkg) {
            pkgs_to_uninstall.push(pkg.to_string());
        }
    }
    if !pkgs_to_uninstall.is_empty() {
        uninstall_package_helper_chroot(snapshot, &pkgs_to_uninstall, true)?;
    }

    // Check database
    let pkg_list = no_dep_pkg_list(snapshot, "chr")?;
    for pkg in &pkg_list {
        let mut pkgs: Vec<String> = Vec::new();
        if profconf.sections().contains(&"system-packages".to_string()) {
            for sys_pkg in section_keys(&profconf, "system-packages") {
                if !pkg_list.contains(&sys_pkg) && !is_system_locked() {
                    profconf.remove_key("system-packages", &sys_pkg);
                } else if !pkg_list.contains(&sys_pkg) && is_system_locked() {
                    return Err(Error::new(ErrorKind::Unsupported, "Remove system package(s) is not allowed.".to_string()));
                }
            }
            profile_write(&cfile, &profconf, &write_options)?;
        }
        if profconf.sections().contains(&"profile-packages".to_string()) {
            for prof_pkg in section_keys(&profconf, "profile-packages") {
                if !pkg_list.contains(&prof_pkg) {
                    profconf.remove_key("profile-packages", &prof_pkg);
                } else {
                    pkgs.push(prof_pkg);
                }
            }
            profile_write(&cfile, &profconf, &write_options)?;
        }
        if !pkgs.contains(pkg) {
            profconf.set("profile-packages", pkg, None);
        }
        profile_write(&cfile, &profconf, &write_options)?;
    }

    // Keep enable-services in sync with the units actually enabled in the
    // snapshot, the same way profile-packages tracks installed packages.
    let enabled_units = service_list_enabled(snapshot, "chr")?;
    for unit in section_keys(&profconf, "enable-services") {
        if !enabled_units.contains(&unit) {
            profconf.remove_key("enable-services", &unit);
        }
    }
    for unit in &enabled_units {
        profconf.set("enable-services", unit, None);
    }
    profile_write(&cfile, &profconf, &write_options)?;

    // Prevent duplication
    let current_profile_pkgs = section_keys(&profconf, "profile-packages");
    for pkg in &new_system_pkgs {
        if current_profile_pkgs.contains(pkg) {
            profconf.remove_key("profile-packages", pkg);
        }
    }
    profile_write(&cfile, &profconf, &write_options)?;

    // Block automatic removal of system packages
    lockpkg(snapshot, &profconf)?;

    Ok(())
}

// Check if last update was successful
pub fn check_update() -> Result<(), Error> {
    // Open and read upstate file
    let upstate = File::open("/.snapshots/dsnap/upstate")?;
    let buf_read = BufReader::new(upstate);
    let mut read = buf_read.lines();

    // Read state line
    let line = read.next()
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Update state file is missing state."))??;
    // Read data line
    let data = read.next()
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Update state file is missing date."))??;

    // Check state line
    if line.contains("1") {
        println!("Last update on {} failed.", data);
    } else if line.contains("0") {
        println!("Last update on {} completed successfully.", data);
    }
    Ok(())
}

// Clean chroot mount directories for a snapshot
pub fn chr_delete(snapshot: &str) -> Result<(), Error> {
    let snapshot_path = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);
    let _ = unmount_private_pacman_db(&snapshot_path);
    // Path to mount directories
    let chr_path = vec!["boot", "etc", "var"];
    for path in chr_path {
        if Path::new(&format!("/.snapshots/{}/{}-chr{}", path,path,snapshot)).try_exists()? {
            // Copy cache back to tmp
            if path == "var" {
                cache_copy(snapshot, false)?;
            }
            // Delete boot,etc and var subvolumes
            delete_subvolume(&format!("/.snapshots/{}/{}-chr{}", path,path,snapshot))?;
        }
    }

    // Delete snapshot subvolume
    if Path::new(&snapshot_path).try_exists()? {
        // Try to remove directory contents if delete subvolume failed
        if delete_subvolume(&snapshot_path).is_err() {
            if path_is_mounted_or_under(Path::new(&snapshot_path))? {
                return Err(Error::new(ErrorKind::Other,
                                      format!("Cannot remove {} because it is still mounted.", snapshot_path)));
            }
            remove_dir_content(&snapshot_path)?;
            delete_subvolume(&snapshot_path)?;
        }
    }
    Ok(())
}

// Run command in snapshot
pub fn chroot(snapshot: &str, cmds: Vec<String>) -> Result<(), Error> {
    let path = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);

    // Make sure snapshot does exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot chroot as snapshot {} doesn't exist.", snapshot)));

    } else if Path::new(&path).try_exists()? {
        // Make sure snapshot is not in use by another dsnap process
        return Err(Error::new
                   (ErrorKind::Unsupported,
                    format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                            snapshot,snapshot)));

    } else if snapshot == "0" {
        // Make sure snapshot is not base snapshot
        return Err(Error::new(ErrorKind::Unsupported, format!("Changing base snapshot is not allowed.")));

    } else {
        // Prepare snapshot for chroot and run command if existed
        if !cmds.is_empty() {
            // Chroot to snapshot path
            for cmd in cmds {
                prepare(snapshot)?;
                // Run command in chroot
                if let Err(e) = chroot_exec(&path, &cmd) {
                    chr_delete(snapshot)?;
                    return Err(e);
                }
                // Check for profile changes
                if check_profile(snapshot).is_err() {
                    chr_delete(snapshot)?;
                    return Err(Error::new(ErrorKind::Other,
                                          "Profile check failed and changes discarded.".to_string()));
                }
                // Make sure post_transactions exit properly
                if let Err(error) = post_transactions(snapshot) {
                    let _ = chr_delete(snapshot);
                    return Err(Error::new(ErrorKind::Other,
                                          format!("post_transactions error: {}", error)));
                }
            }
        } else {
            prepare(snapshot)?;
            // Chroot
            let status = chroot_in(&path)?;
            if status.code().is_none() {
                chr_delete(snapshot)?;
                return Err(Error::new(ErrorKind::Interrupted,
                                      "Chroot process terminated by signal.".to_string()));
            }
            if !status.success() {
                chr_delete(snapshot)?;
                return Err(Error::new(ErrorKind::Other,
                                      format!("Chroot process exited with status {}.", status)));
            }
            // Check for profile changes
            if check_profile(snapshot).is_err() {
                chr_delete(snapshot)?;
                return Err(Error::new(ErrorKind::Other,
                                      "Profile check failed and changes discarded.".to_string()));
            }
            // Make sure post_transactions exit properly
            if let Err(error) = post_transactions(snapshot) {
                let _ = chr_delete(snapshot);
                return Err(Error::new(ErrorKind::Other,
                                      format!("post_transactions error: {}", error)));
            }
        }
    }
    Ok(())
}

// Check if inside chroot
pub fn chroot_check() -> Result<bool, Error> {
    let read = read_to_string("/proc/mounts")?;
    #[cfg(feature = "btrfs")]
    {
        Ok(!read.contains("/.snapshots btrfs"))
    }
    #[cfg(not(feature = "btrfs"))]
    {
        let _ = read;
        Ok(false)
    }
}

// Run command in chroot. Configured commands intentionally need shell
// semantics, but the shell must live inside the chroot so metacharacters
// cannot execute on the host before chroot starts.
pub fn chroot_exec(path: &str, cmd: &str) -> Result<(), Error> {
    audit_log("chroot-command", &[("root", path), ("command", cmd)]);
    let excode = run_sandboxed_chroot(path, &["-c", cmd])?;
    if !excode.success() {
        return Err(
            Error::new(
                ErrorKind::Other,
                format!("Failed to run {}.", cmd)));
    }
    Ok(())
}

// Enter the target root with sandbox hardening applied in the child.
pub fn chroot_in(path: &str) -> Result<ExitStatus, Error> {
    audit_log("chroot-shell", &[("root", path)]);
    run_sandboxed_chroot(path, &[])
}

// Clone tree
pub fn clone_as_tree(snapshot: &str, desc: &str) -> Result<i32, Error> {
    // Make sure snapshot does exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot clone as snapshot {} doesn't exist.", snapshot)));

    } else {
        // Find the next available snapshot number
        let i = find_new()?;
        // Make snapshot mutable or immutable
        let immutability = if check_mutability(snapshot) {
           false
        } else {
           true
        };

        // Create snapshot
        create_snapshot(&format!("/.snapshots/boot/boot-{}", snapshot),
                        &format!("/.snapshots/boot/boot-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/etc/etc-{}", snapshot),
                        &format!("/.snapshots/etc/etc-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/var/var-{}", snapshot),
                        &format!("/.snapshots/var/var-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-{}", snapshot),
                        &format!("/.snapshots/rootfs/snapshot-{}", i),
                        immutability)?;

        // Mark newly created snapshot as mutable
        if !immutability {
            File::create(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/mutable", i))?;
        }

        // Import tree file
        let tree = fstree()?;
        // Add to root tree
        append_base_tree(&tree, i)?;
        // Save tree to fstree
        write_tree(&tree)?;
        // Write description for snapshot
        if desc.is_empty() {
            let description = format!("clone of {}.", snapshot);
            write_desc(&i.to_string(), &description, true)?;
        } else {
            write_desc(&i.to_string(), &desc, true)?;
        }
        Ok(i)
    }
}

// Clone branch under same parent
pub fn clone_branch(snapshot: &str) -> Result<i32, Error> {
    // Make sure snapshot does exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot clone as snapshot {} doesn't exist.", snapshot)));

    } else {
        // Find the next available snapshot number
        let i = find_new()?;
        // Make snapshot mutable or immutable
        let immutability = if check_mutability(snapshot) {
           false
        } else {
           true
        };

        // Create snapshot
        create_snapshot(&format!("/.snapshots/boot/boot-{}", snapshot),
                        &format!("/.snapshots/boot/boot-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/etc/etc-{}", snapshot),
                        &format!("/.snapshots/etc/etc-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/var/var-{}", snapshot),
                        &format!("/.snapshots/var/var-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-{}", snapshot),
                        &format!("/.snapshots/rootfs/snapshot-{}", i),
                        immutability)?;

        // Mark newly created snapshot as mutable
        if !immutability {
            File::create(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/mutable", i))?;
        }

        // Import tree file
        let tree = fstree()?;
        // Clone within node
        add_node_to_level(&tree, snapshot, i)?;
        // Save tree to fstree
        write_tree(&tree)?;
        // Write description for snapshot
        let desc = format!("clone of {}.", snapshot);
        write_desc(&i.to_string(), &desc, true)?;
        Ok(i)
    }
}

// Recursively clone an entire tree
pub fn clone_recursive(snapshot: &str) -> Result<(), Error> {
    // Make sure snapshot does exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot clone as snapshot {} doesn't exist.", snapshot)));

    } else {
        // Import tree file
        let tree = fstree()?;
        // Clone its branch and replace the original child with the clone
        let mut children = return_children(&tree, snapshot)?;
        let ch = children.clone();
        children.insert(0, snapshot.to_string());
        let ntree = clone_branch(snapshot)?;
        let mut new_children = ch.clone();
        new_children.insert(0, ntree.to_string());

        // Clone each child's branch under the corresponding parent in the new children list
        for child in ch {
            let parent = get_parent(&tree, &child)?.to_string();
            let index = children.iter().position(|x| x == &parent)
                .ok_or_else(|| Error::new(ErrorKind::NotFound, format!("Parent {} not found in tree.", parent)))?;
            let i = clone_under(&new_children[index], &child)?;
            // Record the new id at the CHILD's position so the next child
            // of the same parent attaches to the clone, not to the
            // original node still in the list
            let child_index = children.iter().position(|x| x == &child)
                .ok_or_else(|| Error::new(ErrorKind::NotFound, format!("Child {} not found in tree.", child)))?;
            new_children[child_index] = i.to_string();
        }
    }
    Ok(())
}

// Clone under specified parent
pub fn clone_under(snapshot: &str, branch: &str) -> Result<i32, Error> {
    // Make sure snapshot does exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot clone as snapshot {} doesn't exist.", snapshot)));

        // Make sure branch does exist
        } else if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", branch)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot clone as snapshot {} doesn't exist.", branch)));

    } else {

        // Find the next available snapshot number
        let i = find_new()?;
        // Check mutability
        let immutability = if check_mutability(branch) {
           false
        } else {
           true
        };

        // Create snapshot: the new branch is a copy of branch, attached
        // under snapshot
        create_snapshot(&format!("/.snapshots/boot/boot-{}", branch),
                        &format!("/.snapshots/boot/boot-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/etc/etc-{}", branch),
                        &format!("/.snapshots/etc/etc-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/var/var-{}", branch),
                        &format!("/.snapshots/var/var-{}", i),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-{}", branch),
                        &format!("/.snapshots/rootfs/snapshot-{}", i),
                        immutability)?;

        // Mark newly created snapshot as mutable
        if !immutability {
            File::create(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/mutable", i))?;
        }

        // Import tree file
        let tree = fstree()?;
        // Add child to node
        add_node_to_parent(&tree, snapshot, i)?;
        // Save tree to fstree
        write_tree(&tree)?;
        // Write description for snapshot
        let desc = format!("clone of {}.", branch);
        write_desc(&i.to_string(), &desc, true)?;
        Ok(i)
    }
}

// Everything after '#' is a comment
fn comment_after_hash(line: &mut String) -> &str {
    match line.find('#') {
        Some(index) => &line[..index],
        None => line,
    }
}

// Delete tree or branch
pub fn delete_node(snapshots: &Vec<String>, quiet: bool, nuke: bool) -> Result<(), Error> {
    // Get some values
    let current_snapshot = get_current_snapshot()?;
    let next_snapshot = get_next_snapshot()?;
    let mut run = false;

    // Iterating over snapshots
    for snapshot in snapshots {
        // Make sure snapshot is not base snapshot
        if snapshot.as_str() == "0" {
            return Err(Error::new(ErrorKind::Unsupported, format!("Changing base snapshot is not allowed.")));

        // Make sure snapshot does exist
        } else if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
            return Err(Error::new(ErrorKind::NotFound, format!(
                "Cannot delete as snapshot {} doesn't exist.", snapshot)));
        }

        if !nuke {
            // Make sure snapshot is not current working snapshot
            if snapshot == &current_snapshot {
                return Err(Error::new(ErrorKind::Unsupported, format!(
                    "Cannot delete booted snapshot.")));
            // Make sure snapshot is not deploy snapshot
            } else if snapshot == &next_snapshot {
                return Err(Error::new(ErrorKind::Unsupported, format!(
                    "Cannot delete deployed snapshot.")));

            // Abort if not quiet and confirmation message is false
            } else if !quiet && !yes_no(&format!("Are you sure you want to delete snapshot {}?", snapshot)) {
                return Err(Error::new(ErrorKind::Interrupted, format!(
                    "Aborted.")));
            } else {
                run = true;
            }
        }

        if nuke | run {
            // Delete snapshot
            let tree = fstree()?;
            let children = return_children(&tree, &snapshot)?;
            let desc_path = format!("/.snapshots/dsnap/snapshots/{}-desc", snapshot);
            if Path::new(&desc_path).is_file() {
                std::fs::remove_file(desc_path)?;
            }
            if Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
                delete_subvolume(&format!("/.snapshots/boot/boot-{}", snapshot))?;
                delete_subvolume(&format!("/.snapshots/etc/etc-{}", snapshot))?;
                delete_subvolume(&format!("/.snapshots/var/var-{}", snapshot))?;
                delete_subvolume(&format!("/.snapshots/rootfs/snapshot-{}", snapshot))?;
            }

            // Make sure temporary chroot directories are deleted as well
            if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
                delete_subvolume(&format!("/.snapshots/boot/boot-chr{}", snapshot))?;
                delete_subvolume(&format!("/.snapshots/etc/etc-chr{}", snapshot))?;
                delete_subvolume(&format!("/.snapshots/var/var-chr{}", snapshot))?;
                delete_subvolume(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot))?;
            }

            for child in children {
                // This deletes the node itself along with its children
                let desc_path = format!("/.snapshots/dsnap/snapshots/{}-desc", child);
                if Path::new(&desc_path).is_file() {
                    std::fs::remove_file(desc_path)?;
                }
                if Path::new(&format!("/.snapshots/rootfs/snapshot-{}", child)).try_exists()? {
                    delete_subvolume(&format!("/.snapshots/boot/boot-{}", child))?;
                    delete_subvolume(&format!("/.snapshots/etc/etc-{}", child))?;
                    delete_subvolume(&format!("/.snapshots/var/var-{}", child))?;
                    delete_subvolume(&format!("/.snapshots/rootfs/snapshot-{}", child))?;
                }
                if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", child)).try_exists()? {
                    delete_subvolume(&format!("/.snapshots/boot/boot-chr{}", child))?;
                    delete_subvolume(&format!("/.snapshots/etc/etc-chr{}", child))?;
                    delete_subvolume(&format!("/.snapshots/var/var-chr{}", child))?;
                    delete_subvolume(&format!("/.snapshots/rootfs/snapshot-chr{}", child))?;
                }
            }

            // Remove node from tree or root
            remove_node(&tree, snapshot)?;
            write_tree(&tree)?;
        }
    }
    Ok(())
}

// Append a bind-mount entry to the deployment rootfs and /etc subvolume
// fstab copies unless that mount point already has an entry. Installing a
// second /var (or other) entry makes systemd-fstab-generator fail with
// "Duplicate entry in /etc/fstab", and on layouts that already have a
// dedicated /var subvolume the existing mount is the correct one.
fn append_fstab_mount(rootfs_fstab: &str, etc_fstab: &str, mount_path: &str,
                      line: &str) -> Result<(), Error> {
    let mountpoint = format!("/{}", mount_path.trim().trim_matches('/'));
    for path in [rootfs_fstab, etc_fstab] {
        if !Path::new(path).exists() {
            continue;
        }
        let contents = read_to_string(path).unwrap_or_default();
        let exists = contents.lines().any(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#')
                && t.split_whitespace().nth(1) == Some(mountpoint.as_str())
        });
        if !exists {
            let mut fstab_file = OpenOptions::new().append(true).open(path)?;
            fstab_file.write_all(format!("{}\n", line).as_bytes())?;
        }
    }
    Ok(())
}

// Deploy snapshot
pub fn deploy(snapshot: &str, secondary: bool, reset: bool) -> Result<String, Error> {
    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot deploy as snapshot {} doesn't exist.", snapshot)));

    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        // Make sure snapshot is not in use by another dsnap process
        return Err(
            Error::new(
                ErrorKind::Unsupported,
                format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                        snapshot,snapshot)));
    } else if Path::new("/.snapshots/rootfs/snapshot-chr0").try_exists()? {
        // Make sure base snapshot is not in use by another dsnap process
        return Err(
            Error::new(
                ErrorKind::Unsupported,
                "Snapshot 0 appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s 0'."));

    } else {
        // Create rollback snapshot
        let source_dep = get_tmp();
        let tmp = source_dep.clone();
        if Path::new("/.snapshots/rootfs/snapshot-rollback").try_exists()? {
            delete_subvolume("/.snapshots/rootfs/snapshot-rollback")?;
            delete_subvolume("/.snapshots/boot/boot-rollback")?;
            delete_subvolume("/.snapshots/etc/etc-rollback")?;
            delete_subvolume("/.snapshots/var/var-rollback")?;
        }
        create_snapshot(&format!("/.snapshots/boot/boot-{}", tmp),
                        "/.snapshots/boot/boot-rollback",
                        false)?;
        create_snapshot(&format!("/.snapshots/etc/etc-{}", tmp),
                        "/.snapshots/etc/etc-rollback",
                        false)?;
        create_snapshot(&format!("/.snapshots/var/var-{}", tmp),
                        "/.snapshots/var/var-rollback",
                        false)?;
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-{}", tmp),
                        "/.snapshots/rootfs/snapshot-rollback",
                        false)?;
        remove_dir_content("/.snapshots/rootfs/snapshot-rollback/var/tmp")?;

        // Update bootloader
        update_boot(snapshot, secondary)?;

        // Set default volume
        #[cfg(feature = "btrfs")]
        btrfs::set_default(&format!("/.snapshots/rootfs/snapshot-{}", tmp))?;

        // Delete old tmp
        tmp_delete(secondary)?;
        // Get new tmp
        let tmp = get_aux_tmp(tmp, secondary);

        // Special mutable directories
        let options = snapshot_config_get(snapshot);
        let mutable_dirs: Vec<&str> = options.get("mutable_dirs")
                                             .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                 if let Some(index) = dir.find("::") {
                                                     vec![&dir[..index], &dir[index + 2..]]
                                                 } else {
                                                     vec![dir]
                                                 }
                                             }).filter(|dir| !dir.trim().is_empty()).collect()})
                                             .unwrap_or_else(|| Vec::new());
        let mutable_dirs_shared: Vec<&str> = options.get("mutable_dirs_shared")
                                                    .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                        if let Some(index) = dir.find("::") {
                                                            vec![&dir[..index], &dir[index + 2..]]
                                                        } else {
                                                            vec![dir]
                                                        }
                                                    }).filter(|dir| !dir.trim().is_empty()).collect()})
                                                    .unwrap_or_else(|| Vec::new());

        // Snapshot operations
        create_snapshot(&format!("/.snapshots/boot/boot-{}", snapshot),
                        &format!("/.snapshots/boot/boot-{}", tmp),
                        false)?;
        create_snapshot(&format!("/.snapshots/etc/etc-{}", snapshot),
                        &format!("/.snapshots/etc/etc-{}", tmp),
                        false)?;
        create_snapshot(&format!("/.snapshots/var/var-{}", snapshot),
                        &format!("/.snapshots/var/var-{}", tmp),
                        false)?;
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-{}", snapshot),
                        &format!("/.snapshots/rootfs/snapshot-{}", tmp),
                        false)?;
        DirBuilder::new().recursive(true)
                         .create(format!("/.snapshots/rootfs/snapshot-{}/boot", tmp))?;
        DirBuilder::new().recursive(true)
                         .create(format!("/.snapshots/rootfs/snapshot-{}/etc", tmp))?;
        DirBuilder::new().recursive(true)
                         .create(format!("/.snapshots/rootfs/snapshot-{}/var", tmp))?;
                cp_reflink(format!("/.snapshots/boot/boot-{}/.", snapshot),
                   format!("/.snapshots/rootfs/snapshot-{}/boot", tmp))?;
                cp_reflink(format!("/.snapshots/etc/etc-{}/.", snapshot),
                   format!("/.snapshots/rootfs/snapshot-{}/etc", tmp))?;
                cp_reflink(format!("/.snapshots/var/var-{}/.", snapshot),
                   format!("/.snapshots/rootfs/snapshot-{}/var", tmp))?;

        // If snapshot is mutable, modify '/' entry in fstab to read-write
        if check_mutability(snapshot) {
            let mut fstab_file = File::open(format!("/.snapshots/rootfs/snapshot-{}/etc/fstab", tmp))?;
            let mut contents = String::new();
            fstab_file.read_to_string(&mut contents)?;

            // The root entry in the copied fstab still references the
            // old deployment slot; remove ",ro" from the mount options of
            // the root filesystem (mount point "/") instead of searching
            // for the not-yet-renamed slot name
            let mut new_lines: Vec<String> = Vec::new();
            for line in contents.lines() {
                let trimmed = line.trim_start();
                let is_root_mount = !trimmed.starts_with('#')
                    && line.split_whitespace().nth(1) == Some("/");
                if is_root_mount && line.contains(",ro") {
                    new_lines.push(line.replace(",ro", ""));
                } else {
                    new_lines.push(line.to_string());
                }
            }
            let mut new_contents = new_lines.join("\n");
            if contents.ends_with('\n') {
                new_contents.push('\n');
            }
            std::fs::write(format!("/.snapshots/rootfs/snapshot-{}/etc/fstab", tmp), new_contents)?;
        }

        // Add special user-defined mutable directories as bind-mounts into fstab
        let rootfs_fstab = format!("/.snapshots/rootfs/snapshot-{}/etc/fstab", tmp);
        let etc_fstab = format!("/.snapshots/etc/etc-{}/fstab", tmp);
        if !mutable_dirs.is_empty() {
            for mount_path in mutable_dirs {
                let source_path = format!("/.snapshots/mutable_dirs/snapshot-{}/{}", snapshot,mount_path);
                DirBuilder::new().recursive(true)
                                 .create(format!("/.snapshots/mutable_dirs/snapshot-{}/{}", snapshot,mount_path))?;
                DirBuilder::new().recursive(true)
                                 .create(format!("/.snapshots/rootfs/snapshot-{}/{}", tmp,mount_path))?;
                let fstab = format!("{} /{} none defaults,bind 0 0", source_path,mount_path);
                append_fstab_mount(&rootfs_fstab, &etc_fstab, mount_path, &fstab)?;
            }
        }

        // Same thing but for shared directories
        if !mutable_dirs_shared.is_empty() {
            for mount_path in mutable_dirs_shared {
                let source_path = format!("/.snapshots/mutable_dirs/{}", mount_path);
                DirBuilder::new().recursive(true)
                                 .create(format!("/.snapshots/mutable_dirs/{}", mount_path))?;
                DirBuilder::new().recursive(true)
                                 .create(format!("/.snapshots/rootfs/snapshot-{}/{}", tmp,mount_path))?;
                let fstab = format!("{} /{} none defaults,bind 0 0", source_path,mount_path);
                append_fstab_mount(&rootfs_fstab, &etc_fstab, mount_path, &fstab)?;
                if mount_path.trim().trim_matches('/') == "var"
                   && Path::new(&format!("/.snapshots/var/var-{}/lib/pacman", tmp)).try_exists()? {
                    let private_db = format!("/.snapshots/var/var-{}/lib/pacman", tmp);
                    let fstab = format!("{} /var/lib/pacman none defaults,bind 0 0", private_db);
                    append_fstab_mount(&rootfs_fstab, &etc_fstab, "/var/lib/pacman", &fstab)?;
                }
            }
        }

        let snap_num = format!("{}", snapshot);
        let mut snap_file = OpenOptions::new().truncate(true)
                                              .create(true)
                                              .read(true)
                                              .write(true)
                                              .open(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/snap", tmp))?;
        snap_file.write_all(snap_num.as_bytes())?;
        let target_dep = switch_tmp(snapshot, secondary, reset)?;
        // The /etc subvolume is mounted over the rootfs copy at boot, so its
        // fstab must be rewritten too; switch_tmp only updates the rootfs copy.
        fix_fstab_snapshot_paths(&format!("/.snapshots/etc/etc-{}/fstab", target_dep),
                                 &source_dep, &target_dep)?;

        // Set default volume
        #[cfg(feature = "btrfs")]
        btrfs::set_default(&format!("/.snapshots/rootfs/snapshot-{}", tmp))?;

        Ok(target_dep)
    }
}

// Deploy recovery snapshot
pub fn deploy_recovery(snapshot: &str) -> Result<(), Error> {
    let tmp = get_recovery_tmp();

    // Update boot
    update_boot("0", false)?;

    // Special mutable directories
    let options = snapshot_config_get("0");
    let mutable_dirs: Vec<&str> = options.get("mutable_dirs")
                                         .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                             if let Some(index) = dir.find("::") {
                                                 vec![&dir[..index], &dir[index + 2..]]
                                             } else {
                                                 vec![dir]
                                             }
                                         }).filter(|dir| !dir.trim().is_empty()).collect()})
                                         .unwrap_or_else(|| Vec::new());
    let mutable_dirs_shared: Vec<&str> = options.get("mutable_dirs_shared")
                                                .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                    if let Some(index) = dir.find("::") {
                                                        vec![&dir[..index], &dir[index + 2..]]
                                                    } else {
                                                        vec![dir]
                                                    }
                                                }).filter(|dir| !dir.trim().is_empty()).collect()})
                                                .unwrap_or_else(|| Vec::new());

    // Change recovery tmp
    let tmp = get_recovery_aux_tmp(&tmp);

    // Clean tmp
    if Path::new(&format!("/.snapshots/rootfs/snapshot-{}", tmp)).try_exists()? {
        delete_subvolume(&format!("/.snapshots/boot/boot-{}", tmp))?;
        delete_subvolume(&format!("/.snapshots/etc/etc-{}", tmp))?;
        delete_subvolume(&format!("/.snapshots/var/var-{}", tmp))?;
        delete_subvolume(&format!("/.snapshots/rootfs/snapshot-{}", tmp))?;
    }

    // Snapshot operations
    create_snapshot("/.snapshots/boot/boot-0",
                    &format!("/.snapshots/boot/boot-{}", tmp),
                    false)?;
    create_snapshot("/.snapshots/etc/etc-0",
                    &format!("/.snapshots/etc/etc-{}", tmp),
                    false)?;
    create_snapshot("/.snapshots/var/var-0",
                    &format!("/.snapshots/var/var-{}", tmp),
                    false)?;
    create_snapshot("/.snapshots/rootfs/snapshot-0",
                    &format!("/.snapshots/rootfs/snapshot-{}", tmp),
                    false)?;
    DirBuilder::new().recursive(true)
                     .create(format!("/.snapshots/rootfs/snapshot-{}/boot", tmp))?;
    DirBuilder::new().recursive(true)
                     .create(format!("/.snapshots/rootfs/snapshot-{}/etc", tmp))?;
    DirBuilder::new().recursive(true)
                     .create(format!("/.snapshots/rootfs/snapshot-{}/var", tmp))?;
        cp_reflink("/.snapshots/boot/boot-0/.",
               format!("/.snapshots/rootfs/snapshot-{}/boot", tmp))?;
        cp_reflink("/.snapshots/etc/etc-0/.",
               format!("/.snapshots/rootfs/snapshot-{}/etc", tmp))?;
        cp_reflink("/.snapshots/var/var-0/.",
               format!("/.snapshots/rootfs/snapshot-{}/var", tmp))?;

    // Update fstab for new deployment
    let fstab_file = format!("/.snapshots/rootfs/snapshot-{}/etc/fstab", tmp);
    // Read the contents of the file into a string
    let mut contents = String::new();
    let mut file = File::open(&fstab_file)?;
    file.read_to_string(&mut contents)?;

    let src_tmp = if contents.contains("deploy-aux") && !contents.contains("secondary") {
        "deploy-aux"
    } else if contents.contains("secondary") && !contents.contains("aux") {
        "deploy-secondary"
    } else if contents.contains("aux-secondary") {
        "deploy-aux-secondary"
    } else {
        "deploy"
    };

    let modified_boot_contents = contents.replace(&format!("@.snapshots_linux/boot/boot-{}", src_tmp),
                                                  &format!("@.snapshots_linux/boot/boot-{}", tmp));
    let modified_etc_contents = modified_boot_contents.replace(&format!("@.snapshots_linux/etc/etc-{}", src_tmp),
                                                               &format!("@.snapshots_linux/etc/etc-{}", tmp));
    let modified_var_contents = modified_etc_contents.replace(&format!("@.snapshots_linux/var/var-{}", src_tmp),
                                                               &format!("@.snapshots_linux/var/var-{}", tmp));
    let modified_rootfs_contents = modified_var_contents.replace(&format!("@.snapshots_linux/rootfs/snapshot-{}", src_tmp),
                                                                 &format!("@.snapshots_linux/rootfs/snapshot-{}", tmp));

    // Write the modified contents back to the file
    let mut file = File::create(fstab_file)?;
    file.write_all(modified_rootfs_contents.as_bytes())?;

    // If snapshot is mutable, modify '/' entry in fstab to read-write
    if check_mutability("0") {
        let mut fstab_file = File::open(format!("/.snapshots/rootfs/snapshot-{}/etc/fstab", tmp))?;
        let mut contents = String::new();
        fstab_file.read_to_string(&mut contents)?;

        let pattern = format!("snapshot-{}", tmp);
        if let Some(index) = contents.find(&pattern) {
            if let Some(end) = contents[index..].find(",ro") {
                let replace_index = index + end;
                let mut new_contents = String::with_capacity(contents.len());
                new_contents.push_str(&contents[..replace_index]);
                new_contents.push_str(&contents[replace_index + 3..]);
                std::fs::write(format!("/.snapshots/rootfs/snapshot-{}/etc/fstab", tmp), new_contents)?;
            }
        }
    }

    // Add special user-defined mutable directories as bind-mounts into fstab
    let rootfs_fstab = format!("/.snapshots/rootfs/snapshot-{}/etc/fstab", tmp);
    let etc_fstab = format!("/.snapshots/etc/etc-{}/fstab", tmp);
    if !mutable_dirs.is_empty() {
        for mount_path in mutable_dirs {
            let source_path = format!("/.snapshots/mutable_dirs/snapshot-0/{}", mount_path);
            DirBuilder::new().recursive(true)
                             .create(format!("/.snapshots/mutable_dirs/snapshot-0/{}", mount_path))?;
            DirBuilder::new().recursive(true)
                             .create(format!("/.snapshots/rootfs/snapshot-{}/{}", tmp,mount_path))?;
            let fstab = format!("{} /{} none defaults,bind 0 0", source_path,mount_path);
            append_fstab_mount(&rootfs_fstab, &etc_fstab, mount_path, &fstab)?;
        }
    }

    // Same thing but for shared directories
    if !mutable_dirs_shared.is_empty() {
        for mount_path in mutable_dirs_shared {
            let source_path = format!("/.snapshots/mutable_dirs/{}", mount_path);
            DirBuilder::new().recursive(true)
                             .create(format!("/.snapshots/mutable_dirs/{}", mount_path))?;
            DirBuilder::new().recursive(true)
                             .create(format!("/.snapshots/rootfs/snapshot-{}/{}", tmp,mount_path))?;
            let fstab = format!("{} /{} none defaults,bind 0 0", source_path,mount_path);
            append_fstab_mount(&rootfs_fstab, &etc_fstab, mount_path, &fstab)?;
            if mount_path.trim().trim_matches('/') == "var"
               && Path::new(&format!("/.snapshots/var/var-{}/lib/pacman", tmp)).try_exists()? {
                let private_db = format!("/.snapshots/var/var-{}/lib/pacman", tmp);
                let fstab = format!("{} /var/lib/pacman none defaults,bind 0 0", private_db);
                append_fstab_mount(&rootfs_fstab, &etc_fstab, "/var/lib/pacman", &fstab)?;
            }
        }
    }

    let snap_num = "0";
    let mut snap_file = OpenOptions::new().truncate(true)
                                          .create(true)
                                          .read(true)
                                          .write(true)
                                          .open(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/snap", tmp))?;
    snap_file.write_all(snap_num.as_bytes())?;

    // Update recovery tmp
    switch_recovery_tmp(&snap_num, snapshot)?;
    prepare("0")?;
    let mut recovery_tmp = OpenOptions::new().truncate(true)
                                             .create(true)
                                             .read(true)
                                             .write(true)
                                             .open("/.snapshots/rootfs/snapshot-chr0/usr/share/dsnap/rec-tmp")?;
    recovery_tmp.write_all(tmp.as_bytes())?;
    post_transactions("0")?;

    Ok(())
}

// Show diff of packages
pub fn diff(snapshot1: &str, snapshot2: &str) -> Result<(), Error> {
    snapshot_diff(snapshot1, snapshot2)
}

// Switch between installed distributions by editing the EFI boot order
pub fn efi_boot_order() -> Result<(), Error> {
    // Get efibootmgr output
    let efibootmgr_output = Command::new("efibootmgr").output()?;
    if !efibootmgr_output.status.success() {
        return Err(Error::new(ErrorKind::Other,
                              format!("Failed to run efibootmgr: {}",
                                      String::from_utf8_lossy(&efibootmgr_output.stderr).trim())));
    }
    let efibootmgr_str = String::from_utf8_lossy(&efibootmgr_output.stdout);

    // Parse boot entries, lines look like:
    //   Boot0004* dsnap
    //   Boot0001  Windows Boot Manager
    let mut entries: Vec<(String, String)> = Vec::new(); // (boot number, label)
    for line in efibootmgr_str.lines() {
        if let Some(rest) = line.strip_prefix("Boot") {
            if rest.len() >= 6
               && rest[..4].chars().all(|c| c.is_ascii_hexdigit())
               && (rest.as_bytes()[4] == b'*' || rest.as_bytes()[4] == b' ') {
                let bootnum = rest[..4].to_string();
                let label = rest[5..].trim().to_string();
                entries.push((bootnum, label));
            }
        }
    }

    if entries.is_empty() {
        return Err(Error::new(ErrorKind::Other, "No EFI boot entries found."));
    }

    // Parse the current boot order, falls back to the entry order if missing
    let boot_order: Vec<String> = efibootmgr_str.lines()
        .find(|line| line.starts_with("BootOrder: "))
        .map(|line| line["BootOrder: ".len()..]
             .split(',')
             .map(|num| num.trim().to_string())
             .collect())
        .unwrap_or_else(|| entries.iter().map(|(num, _)| num.clone()).collect());

    loop {
        // List the entries
        for (num, label) in &entries {
            println!("{} ({})", label, num);
        }

        println!("Type the name or boot number of a distribution to switch to: (type 'list' to list them, 'q' to quit)");
        let mut next_distro = String::new();
        stdin().read_line(&mut next_distro)?;
        let next_distro = next_distro.trim();

        if next_distro.eq_ignore_ascii_case("q") {
            break;
        } else if next_distro.eq_ignore_ascii_case("list") {
            continue;
        }

        // Find the entry by label or boot number
        let found = entries.iter()
            .find(|(num, label)| label.eq_ignore_ascii_case(next_distro) || num.eq_ignore_ascii_case(next_distro));

        match found {
            Some((bootnum, label)) => {
                // Move the target entry to the front, keep the rest of the order
                let mut new_boot_order: Vec<String> = vec![bootnum.clone()];
                for num in &boot_order {
                    if num != bootnum {
                        new_boot_order.push(num.clone());
                    }
                }
                let new_boot_order = new_boot_order.join(",");

                let efibootmgr_output = Command::new("efibootmgr")
                    .args(["--bootorder", &new_boot_order])
                    .output()?;

                if efibootmgr_output.status.success() {
                    println!("Done! Please reboot whenever you would like to switch to {}.", label);
                    break;
                } else {
                    eprintln!("Failed to switch boot order: {}",
                              String::from_utf8_lossy(&efibootmgr_output.stderr).trim());
                }
            },
            None => eprintln!("Invalid distribution!"),
        }
    }
    Ok(())
}

// Send snapshot to export directory
pub fn export(snapshot: &str, dest: &str, signing_key: &str) -> Result<(), Error> {
    validate_input_path(dest)?;
    if signing_key.trim().is_empty() || signing_key.chars().any(|ch| ch.is_control()) {
        return Err(Error::new(ErrorKind::InvalidInput, "Invalid GPG signing key."));
    }
    let dest = if dest.chars().all(|ch| ch == '/') {
        "/"
    } else {
        dest.trim_end_matches('/')
    };
    validate_export_dir(&dest)?;
    // Get current time
    let time = Local::now().naive_local();
    let formatted = time.format("%Y%m%d-%H%M%S%.9f").to_string();

    // Send btrfs to destination
    #[cfg(feature = "btrfs")]
    {
        let archive = format!("{}/snapshot-{}.{}.zst", dest, snapshot, formatted);
        let digest = format!("{}.sha512", archive);
        reserve_output_file(&archive)?;
        let result = (|| -> Result<(), Error> {
            let source = format!("/.snapshots/rootfs/snapshot-{}", snapshot);
            let mut sender = Command::new("btrfs")
                .arg("send")
                .arg(&source)
                .stdout(Stdio::piped())
                .spawn()?;
            let mut stdout = sender.stdout.take().ok_or_else(|| {
                Error::new(ErrorKind::Other, "Failed to read btrfs send output.")
            })?;
            let file = OpenOptions::new().write(true).truncate(true).open(&archive)?;
            let mut encoder = zstd::stream::write::Encoder::new(file, 3)?;
            let copy_result = std::io::copy(&mut stdout, &mut encoder);
            drop(stdout);
            let finish_result = encoder.finish();
            if copy_result.is_err() {
                let _ = sender.kill();
            }
            let status = sender.wait()?;
            copy_result.map_err(|e| {
                Error::new(e.kind(), format!("Failed to compress snapshot: {}", e))
            })?;
            finish_result?;
            if !status.success() {
                return Err(Error::new(ErrorKind::Other, "btrfs send failed."));
            }
            Ok(())
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&archive);
            return Err(Error::new(ErrorKind::Other,
                                  format!("Failed to export snapshot {} to {}: {}", snapshot, dest, e)));
        }
        write_checksum_file(&archive)?;
        sign_checksum_file(&digest, signing_key)?;
    }

    Ok(())
}

// Find new unused snapshot dir
pub fn find_new() -> Result<i32, Error> {
    fn collect(dir: &str) -> Result<Vec<PathBuf>, Error> {
        read_dir(dir)?
            .map(|entry| entry.map(|e| e.path()))
            .collect()
    }

    let mut snapshots = collect("/.snapshots/rootfs")?;
    snapshots.extend(collect("/.snapshots/var")?);
    snapshots.extend(collect("/.snapshots/etc")?);
    snapshots.extend(collect("/.snapshots/boot")?);

    let mut i = 0;
    loop {
        i += 1;
        if !snapshots.contains(&PathBuf::from(format!("/.snapshots/rootfs/snapshot-{}", i)))
            && !snapshots.contains(&PathBuf::from(format!("/.snapshots/var/var-{}", i)))
            && !snapshots.contains(&PathBuf::from(format!("/.snapshots/etc/etc-{}", i)))
            && !snapshots.contains(&PathBuf::from(format!("/.snapshots/boot/boot-{}", i)))
        {
            return Ok(i);
        }
    }
}

// FixDB
pub fn fixdb(_snapshot: &str) -> Result<(), Error> {
    #[cfg(feature = "pacman")]
    fix_package_db(_snapshot)?;
    Ok(())
}

// Get aux tmp
pub fn get_aux_tmp(tmp: String, secondary: bool) -> String {
    let tmp = if secondary {
        if tmp == "deploy-aux-secondary" {
            tmp.replace("deploy-aux-secondary", "deploy-secondary")
        } else if tmp == "deploy-aux" {
            tmp.replace("deploy-aux", "deploy-aux-secondary")
        } else if tmp == "deploy" {
            tmp.replace("deploy", "deploy-secondary")
        } else {
            tmp.replace("deploy-secondary", "deploy-aux-secondary")
        }
    } else {
        if tmp == "deploy-aux" {
            tmp.replace("deploy-aux", "deploy")
        } else if tmp == "deploy-aux-secondary" {
            tmp.replace("deploy-aux-secondary", "deploy-aux")
        } else if tmp == "deploy-secondary" {
            tmp.replace("deploy-secondary", "deploy")
        } else {
            tmp.replace("deploy", "deploy-aux")
        }
    };
    tmp
}

// Get current snapshot
pub fn get_current_snapshot() -> Result<String, Error> {
    let csnapshot = read_to_string("/usr/share/dsnap/snap")?;
    Ok(csnapshot.trim_end().to_string())
}

// Get snapshot name in tmp
fn get_import_snapshot_name(path: &Path) -> Result<String, Error> {
    for entry in WalkDir::new(path).max_depth(1) {
        let entry = entry.map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
        let entry_path = entry.path();
        if !entry_path.is_dir() {
            continue;
        }
        if let Some(name) = entry_path.file_name().and_then(|n| n.to_str()) {
            if name.contains("snapshot-") {
                return Ok(name.to_string());
            }
        }
    }
    Err(Error::new(
        ErrorKind::NotFound,
        format!("Could not find received snapshot in {}.", path.display()),
    ))
}

// Get deployed snapshot
pub fn get_next_snapshot() -> Result<String, Error> {
    let tmp = get_tmp();
    let file = match File::open("/.snapshots/dsnap/deploy-tmp") {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let mut d = String::new();
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        if line != tmp {
            d.push_str(&line);
            break;
        }
    }
    if d.is_empty() {
        return Ok(String::new());
    }

    // Make sure next snapshot exists
    let snap_path = format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/snap", d);
    Ok(read_to_string(&snap_path)?.trim().to_string())
}

// Get drive partition
pub fn get_part() -> Result<String, Error> {
    // Read part UUID
    let mut file = File::open("/.snapshots/dsnap/part")?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;

    // Get partition path from UUID
    let uuid = contents.trim_end().to_string();
    let cpart = PartitionID::new(PartitionSource::UUID, uuid.clone());
    match cpart.get_device_path() {
        Some(path) => Ok(path.to_string_lossy().into_owned()),
        None => Err(Error::new(ErrorKind::NotFound,
                               format!("Could not resolve partition with UUID {}.", uuid))),
    }
}

// Get recovery aux tmp
pub fn get_recovery_aux_tmp(tmp: &str) -> String {
    let tmp = if tmp == "recovery-deploy-aux" {
        tmp.replace("recovery-deploy-aux", "recovery-deploy")
    } else {
        tmp.replace("recovery-deploy", "recovery-deploy-aux")
    };
    tmp
}

// Get recovery tmp state
pub fn get_recovery_tmp() -> String {
    let path = "/.snapshots/rootfs/snapshot-0/usr/share/dsnap/rec-tmp";
    if Path::new(path).is_file() {
        if let Ok(contents) = read_to_string(path) {
            let tmp = contents.trim().to_string();
            if !tmp.is_empty() {
                return tmp;
            }
        }
    }
    "recovery-deploy".to_string()
}

// Get tmp partition state
pub fn get_tmp() -> String {
    // By default just return which deployment is running
    let mounts = read_to_string("/proc/mounts").unwrap_or_default();
    let mount: Vec<&str> = mounts
        .lines()
        .filter(|line| {
            #[cfg(feature = "btrfs")]
            { line.contains(" / btrfs") }
            #[cfg(not(feature = "btrfs"))]
            { let _ = line; false }
        })
        .collect();
    // Check recovery deployments first so they are not mistaken for
    // regular deploy slots by substring matches
    if mount.iter().any(|element| element.contains("recovery-deploy-aux")) {
        "recovery-deploy-aux".to_string()
    } else if mount.iter().any(|element| element.contains("recovery-deploy")) {
        "recovery-deploy".to_string()
    } else if mount.iter().any(|element| element.contains("deploy-aux-secondary")) {
        "deploy-aux-secondary".to_string()
    } else if mount.iter().any(|element| element.contains("deploy-secondary")) {
        "deploy-secondary".to_string()
    } else if mount.iter().any(|element| element.contains("deploy-aux")) {
        "deploy-aux".to_string()
    } else {
        "deploy".to_string()
    }
}

// Make a snapshot vulnerable to be modified even further (snapshot should be deployed as mutable)
pub fn hollow(snapshot: &str) -> Result<(), Error> {
    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot make hollow as snapshot {} doesn't exist.", snapshot)));

        // Make sure snapshot is not in use by another dsnap process
        } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(
            Error::new(
                ErrorKind::Unsupported,
                format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                        snapshot,snapshot)));

        // Make sure snapshot is not  base snapshot
        } else if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported, format!("Changing base snapshot is not allowed.")));

    } else {
        prepare(snapshot)?;
        // Mount root
        #[cfg(feature = "btrfs")]
        mount(Some("/"), format!("/.snapshots/rootfs/snapshot-chr{}", snapshot).as_str(),
              Some("btrfs"), MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_SLAVE, None::<&str>)?;
        // Deploy or not
        if yes_no(&format!("Snapshot {} is now hollow! Whenever done, type yes to deploy and no to discard.", snapshot)) {
            posttrans(snapshot)?;
            // A hollowed snapshot is meant to be editable, so ensure
            // it is mutable regardless of its previous state
            immutability_disable(snapshot)?;
            deploy(snapshot, false, false)?;
        } else {
            let teardown = hollow_teardown(snapshot);
            let cleanup = chr_delete(snapshot);
            teardown?;
            cleanup?;
            return Err(Error::new(ErrorKind::Interrupted,
                                  format!("No changes applied on snapshot {}.", snapshot)));
        }
    }
    Ok(())
}

// Make a node mutable
pub fn immutability_disable(snapshot: &str) -> Result<(), Error> {
    // If not base snapshot
    if snapshot != "0" {
        // Make sure snapshot exists
        if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
            return Err(Error::new(ErrorKind::NotFound, format!("Snapshot {} doesn't exist.", snapshot)));

        } else {
            // Make sure snapshot is not already mutable
            if check_mutability(snapshot) {
                return Err(Error::new(ErrorKind::AlreadyExists,
                                      format!("Snapshot {} is already mutable.", snapshot)));

            } else {
                // Disable immutability
                set_subvolume_read_only(&format!("/.snapshots/rootfs/snapshot-{}", snapshot), false)?;
                File::create(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/mutable", snapshot))?;
                // The description can still carry the marker from an earlier
                // mutable cycle while the subvolume itself is immutable again
                // (e.g. after hollow's post-transaction recreates it). Append
                // only when absent so repeated transitions cannot stack
                // duplicate markers.
                let descfile = format!("/.snapshots/dsnap/snapshots/{}-desc", snapshot);
                if !read_to_string(&descfile).unwrap_or_default().contains(" MUTABLE ") {
                    write_desc(snapshot, " MUTABLE ", false)?;
                }
            }
        }

    } else {
        // Base snapshot unsupported
        return Err(Error::new(ErrorKind::Unsupported, format!("Snapshot 0 (base) should not be modified.")));
    }
    Ok(())
}

//Make a node immutable
pub fn immutability_enable(snapshot: &str) -> Result<(), Error> {
    // If not base snapshot
    if snapshot != "0" {
        // Make sure snapshot exists
        if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
            return Err(Error::new(ErrorKind::NotFound, format!("Snapshot {} doesn't exist.", snapshot)));

        } else {
            // Make sure snapshot is not already immutable
            if !check_mutability(snapshot) {
                return Err(Error::new(ErrorKind::AlreadyExists,
                                      format!("Snapshot {} is already immutable.", snapshot)));
            } else {
                // Enable immutability
                std::fs::remove_file(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/mutable", snapshot))?;
                set_subvolume_read_only(&format!("/.snapshots/rootfs/snapshot-{}", snapshot), true)?;
                // Read the desc file into a string
                let mut contents = std::fs::read_to_string(format!("/.snapshots/dsnap/snapshots/{}-desc", snapshot))?;
                // Replace MUTABLE word with an empty string
                contents = contents.replace(" MUTABLE ", "");
                // Write the modified contents back to the file
                std::fs::write(format!("/.snapshots/dsnap/snapshots/{}-desc", snapshot), contents)?;
            }
        }

    } else {
        // Base snapshot unsupported
        return Err(Error::new(ErrorKind::Unsupported, format!("Snapshot 0 (base) should not be modified.")));
    }
    Ok(())
}

// Copy the import stream into the receive temp directory before verification.
// btrfs receive will consume this pinned copy instead of reopening the caller's
// path, closing the verify/receive TOCTOU window.
fn stage_import_stream(path: &str, tmp_dir: &TempDir) -> Result<String, Error> {
    let staged_name = if path.ends_with(".zst") {
        "import-stream.zst"
    } else {
        "import-stream"
    };
    let staged = tmp_dir.path().join(staged_name);
    let mut input = File::open(path)?;
    let mut output = OpenOptions::new().write(true).create_new(true).mode(0o600)
                                       .open(&staged)?;
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    Ok(staged.to_string_lossy().into_owned())
}

// Receive an exported snapshot stream, decompressing zstd exports on the fly
fn receive_snapshot(path: &str, tmp_path: &str) -> Result<(), Error> {
    #[cfg(feature = "btrfs")]
    {
        if path.ends_with(".zst") {
            let file = File::open(path)?;
            let mut decoder = zstd::stream::read::Decoder::new(file)?;
            let mut receiver = Command::new("btrfs")
                .arg("receive")
                .arg(tmp_path)
                .stdin(Stdio::piped())
                .spawn()?;
            let copy_result = {
                let mut stdin = receiver.stdin.take().ok_or_else(|| {
                    Error::new(ErrorKind::Other, "Failed to write to btrfs receive.")
                })?;
                std::io::copy(&mut decoder, &mut stdin)
            };
            if copy_result.is_err() {
                let _ = receiver.kill();
            }
            let status = receiver.wait()?;
            copy_result.map_err(|e| {
                Error::new(e.kind(), format!("Failed to decompress snapshot from {}: {}", path, e))
            })?;
            if !status.success() {
                return Err(Error::new(ErrorKind::Other,
                                      format!("Failed to receive snapshot from {}.", path)));
            }
        } else {
            let status = Command::new("btrfs")
                .arg("receive")
                .arg("-f")
                .arg(path)
                .arg(tmp_path)
                .status()?;
            if !status.success() {
                return Err(Error::new(ErrorKind::Other,
                                      format!("Failed to receive snapshot from {}.", path)));
            }
        }
    }

    #[cfg(not(feature = "btrfs"))]
    {
        let _ = (path, tmp_path);
    }

    Ok(())
}

// Import snapshot
pub fn import(snapshot: i32, path: &str, desc: &str, tmp_dir: &TempDir, allow_unverified: bool) -> Result<(), Error> {
    validate_input_path(path)?;
    validate_input_path(desc)?;
    // Make sure snapshot is not in use by another dsnap process
    if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(Error::new
                   (ErrorKind::Unsupported,
                    format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                            snapshot,snapshot)));

    // Make sure snapshot does exist
    } else if !Path::new(&format!("{}", path)).is_file() {
        return Err(Error::new(ErrorKind::NotFound, format!("The snapshot {} doesn't exist.", path)));

    } else {
        let staged_path = stage_import_stream(path, tmp_dir)?;
        verify_snapshot_checksum_for(path, &staged_path, allow_unverified)?;

        // AtomicBool flag to track if the process was interrupted
        let interrupted = Arc::new(AtomicBool::new(false));

        // Clone the Arc for use in the signal handler closure
        let interrupted_clone = Arc::clone(&interrupted);

        // Register the Ctrl+C signal handler
        ctrlc::set_handler(move || {
            // Set the interrupted flag to true if the signal is received
            interrupted_clone.store(true, Ordering::SeqCst);
        }).map_err(|e| Error::new(ErrorKind::Other,
                                format!("Error setting Ctrl+C handler: {}", e)))?;

        let tmp_path = tmp_dir.path().to_string_lossy().to_string();

        // Receive snapshot
        println!("Receiving a snapshot, please wait...");
        receive_snapshot(&staged_path, &tmp_path)?;

        // Get snapshot name
        let export_snapshot = get_import_snapshot_name(tmp_dir.path())?;
        let received_path = format!("{}/{}", tmp_path, export_snapshot);

        // Prepare snapshot
        create_snapshot(&received_path,
                        &format!("/.snapshots/rootfs/snapshot-chr{}", snapshot),
                        false)?;

        // Delete the folder if the process was interrupted
        if interrupted.load(Ordering::SeqCst) {
            // Clean tmp
            if Path::new(&received_path).try_exists().unwrap_or(false) {
                let _ = delete_subvolume(&received_path);
            }
            std::process::exit(1);
        }

        // Clean tmp
        delete_subvolume(&received_path)?;

        // Copy fstab
                cp_reflink("/.snapshots/rootfs/snapshot-0/etc/fstab",
                   &format!("/.snapshots/rootfs/snapshot-chr{}/etc/fstab", snapshot))?;

        // Mount chroot
        dsnap_mounts(&format!("{}", snapshot), "chr")?;

        // Special mutable directories
        let options = snapshot_config_get(&format!("{}", snapshot));
        let mutable_dirs: Vec<&str> = options.get("mutable_dirs")
                                             .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                 if let Some(index) = dir.find("::") {
                                                     vec![&dir[..index], &dir[index + 2..]]
                                                 } else {
                                                     vec![dir]
                                                 }
                                             }).filter(|dir| !dir.trim().is_empty()).collect()})
                                             .unwrap_or_else(|| Vec::new());
        let mutable_dirs_shared: Vec<&str> = options.get("mutable_dirs_shared")
                                                    .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                        if let Some(index) = dir.find("::") {
                                                            vec![&dir[..index], &dir[index + 2..]]
                                                        } else {
                                                            vec![dir]
                                                        }
                                                    }).filter(|dir| !dir.trim().is_empty()).collect()})
                                                    .unwrap_or_else(|| Vec::new());
        let shared_var = has_shared_var(&mutable_dirs_shared);
        if !mutable_dirs.is_empty() {
            // Clean old mutable_dirs
            if Path::new(&format!("/.snapshots/mutable_dirs/snapshot-{}", snapshot)).try_exists()? {
                remove_dir_content(&format!("/.snapshots/mutable_dirs/snapshot-{}", snapshot))?;
            }
            for mount_path in mutable_dirs {
                if allow_dir_mut(mount_path) {
                    // Create mouth_path directory in snapshot
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/mutable_dirs/snapshot-{}/{}", snapshot,mount_path))?;
                    // Create mouth_path directory in snapshot-chr
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/rootfs/snapshot-chr{}/{}", snapshot,mount_path))?;
                    // Use mount_path
                    #[cfg(feature = "btrfs")]
                    mount(Some(format!("/.snapshots/mutable_dirs/snapshot-{}/{}", snapshot,mount_path).as_str()),
                          format!("/.snapshots/rootfs/snapshot-chr{}/{}", snapshot,mount_path).as_str(),
                          Some("btrfs"), MsFlags::MS_BIND , None::<&str>)?;
                }
            }
        }
        if !mutable_dirs_shared.is_empty() {
            // Never wipe the shared store: it is persistent data bind-mounted
            // into the deployed system (e.g. /var) and shared by every
            // snapshot. Only ensure the configured subdirectories exist
            for mount_path in mutable_dirs_shared {
                if allow_dir_mut(mount_path) {
                    // Create mouth_path directory in snapshot
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/mutable_dirs/{}", mount_path))?;
                    // Create mouth_path directory in snapshot-chr
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/rootfs/snapshot-chr{}/{}", snapshot,mount_path))?;
                    // Use mount_path
                    #[cfg(feature = "btrfs")]
                    mount(Some(format!("/.snapshots/mutable_dirs/{}", mount_path).as_str()),
                          format!("/.snapshots/rootfs/snapshot-chr{}/{}", snapshot,mount_path).as_str(),
                          Some("btrfs"), MsFlags::MS_BIND , None::<&str>)?;
                }
            }
        }

        // File operations for snapshot-chr
        create_snapshot("/.snapshots/boot/boot-0",
                        &format!("/.snapshots/boot/boot-chr{}", snapshot),
                        false)?;
        create_snapshot("/.snapshots/etc/etc-0",
                        &format!("/.snapshots/etc/etc-chr{}", snapshot),
                        false)?;
        create_snapshot("/.snapshots/var/var-0",
                        &format!("/.snapshots/var/var-chr{}", snapshot),
                        false)?;
        cp_reflink(format!("/.snapshots/boot/boot-chr{}/.", snapshot),
                   format!("/.snapshots/rootfs/snapshot-chr{}/boot", snapshot))?;
        cp_reflink(format!("/.snapshots/etc/etc-chr{}/.", snapshot),
                   format!("/.snapshots/rootfs/snapshot-chr{}/etc", snapshot))?;
        let var_chr = format!("/.snapshots/var/var-chr{}", snapshot);
        if shared_var {
            let snapshot_chr = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);
            copy_var_without_pacman_db(&var_chr, &format!("{}/var", snapshot_chr))?;
            setup_private_pacman_db(&snapshot_chr, &var_chr)?;
        } else {
            cp_reflink(format!("{}/.", var_chr),
                       format!("/.snapshots/rootfs/snapshot-chr{}/var", snapshot))?;
        }

        // Copy dsnap related configurations
        if Path::new("/etc/systemd").try_exists()? {
            // Machine-id is a Systemd thing
            copy("/etc/machine-id", format!("/.snapshots/rootfs/snapshot-chr{}/etc/machine-id", snapshot))?;
        }
        DirBuilder::new().recursive(true)
                         .create(format!("/.snapshots/rootfs/snapshot-chr{}/.snapshots/dsnap", snapshot))?;
        copy("/.snapshots/dsnap/fstree", format!("/.snapshots/rootfs/snapshot-chr{}/.snapshots/dsnap/fstree", snapshot))?;

        // Check if dsnap exists
        if !Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}/usr/bin/dsnap", snapshot)).try_exists()? {
            return Err(Error::new(ErrorKind::NotFound,
                                  "/usr/bin/dsnap doesn't exist."));
        }

        dsnap_mount_resolv(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot))?;

        // Copy from chroot directory back to read only snapshot directory
        if post_transactions(&format!("{}", snapshot)).is_err() {
            chr_delete(&format!("{}", snapshot))?;
        }

        // Import tree file
        let tree = fstree()?;
        // Add to root tree
        append_base_tree(&tree, snapshot)?;
        // Save tree to fstree
        write_tree(&tree)?;
        // Write description for snapshot
        if desc.is_empty() {
            let description = format!("imported snapshot");
            write_desc(&snapshot.to_string(), &description, true)?;
        } else {
            write_desc(&snapshot.to_string(), &desc, true)?;
        }
    }
    Ok(())
}

// Import base snapshot
pub fn import_base(path: &str, tmp_dir: &TempDir, allow_unverified: bool) -> Result<String, Error> {
    validate_input_path(path)?;
    let msg = "This process will change your base snapshot. Are you certain that you wish to proceed?";

    // Make sure snapshot is not in use by another dsnap process
    if Path::new("/.snapshots/rootfs/snapshot-chr0").try_exists()? {
        return Err(Error::new
                   (ErrorKind::Unsupported,
                    "Snapshot 0 appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s 0'."));

    // Make sure snapshot does exist
    } else if !Path::new(&format!("{}", path)).is_file() {
        return Err(Error::new(ErrorKind::NotFound, format!("The snapshot {} doesn't exist.", path)));

    } else if yes_no(msg) {
        let staged_path = stage_import_stream(path, tmp_dir)?;
        verify_snapshot_checksum_for(path, &staged_path, allow_unverified)?;

        // AtomicBool flag to track if the process was interrupted
        let interrupted = Arc::new(AtomicBool::new(false));

        // Clone the Arc for use in the signal handler closure
        let interrupted_clone = Arc::clone(&interrupted);

        // Register the Ctrl+C signal handler
        ctrlc::set_handler(move || {
            // Set the interrupted flag to true if the signal is received
            interrupted_clone.store(true, Ordering::SeqCst);
        }).map_err(|e| Error::new(ErrorKind::Other,
                                format!("Error setting Ctrl+C handler: {}", e)))?;

        let tmp_path = tmp_dir.path().to_string_lossy().to_string();

        // Receive snapshot
        println!("Receiving a snapshot, please wait...");
        receive_snapshot(&staged_path, &tmp_path)?;

        // Get snapshot name
        let snapshot = get_import_snapshot_name(tmp_dir.path())?;
        let received_path = format!("{}/{}", tmp_path, snapshot);

        // Prepare snapshot
        create_snapshot(&received_path,
                        "/.snapshots/rootfs/snapshot-chr0",
                        false)?;

        // Delete the folder if the process was interrupted
        if interrupted.load(Ordering::SeqCst) {
            // Clean tmp
            if Path::new(&received_path).try_exists().unwrap_or(false) {
                let _ = delete_subvolume(&received_path);
            }
            std::process::exit(1);
        }

        // Clean tmp
        delete_subvolume(&received_path)?;
        clean_cache("0")?;

        // Copy fstab
                cp_reflink("/.snapshots/rootfs/snapshot-0/etc/fstab",
                   "/.snapshots/rootfs/snapshot-chr0/etc/fstab")?;

        // Mount chroot
        dsnap_mounts("0", "chr")?;

        // Special mutable directories
        let options = snapshot_config_get("0");
        let mutable_dirs: Vec<&str> = options.get("mutable_dirs")
                                             .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                 if let Some(index) = dir.find("::") {
                                                     vec![&dir[..index], &dir[index + 2..]]
                                                 } else {
                                                     vec![dir]
                                                 }
                                             }).filter(|dir| !dir.trim().is_empty()).collect()})
                                             .unwrap_or_else(|| Vec::new());
        let mutable_dirs_shared: Vec<&str> = options.get("mutable_dirs_shared")
                                                    .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                        if let Some(index) = dir.find("::") {
                                                            vec![&dir[..index], &dir[index + 2..]]
                                                        } else {
                                                            vec![dir]
                                                        }
                                                    }).filter(|dir| !dir.trim().is_empty()).collect()})
                                                    .unwrap_or_else(|| Vec::new());
        let shared_var = has_shared_var(&mutable_dirs_shared);
        if !mutable_dirs.is_empty() {
            // Clean old mutable_dirs
            if Path::new("/.snapshots/mutable_dirs/snapshot-0").try_exists()? {
                remove_dir_content("/.snapshots/mutable_dirs/snapshot-0")?;
            }
            for mount_path in mutable_dirs {
                if allow_dir_mut(mount_path) {
                    // Create mouth_path directory in snapshot
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/mutable_dirs/snapshot-0/{}", mount_path))?;
                    // Create mouth_path directory in snapshot-chr
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/rootfs/snapshot-chr0/{}", mount_path))?;
                    // Use mount_path
                    #[cfg(feature = "btrfs")]
                    mount(Some(format!("/.snapshots/mutable_dirs/snapshot-0/{}", mount_path).as_str()),
                          format!("/.snapshots/rootfs/snapshot-chr0/{}", mount_path).as_str(),
                          Some("btrfs"), MsFlags::MS_BIND , None::<&str>)?;
                }
            }
        }
        if !mutable_dirs_shared.is_empty() {
            // Never wipe the shared store: it is persistent data bind-mounted
            // into the deployed system (e.g. /var) and shared by every
            // snapshot. Only ensure the configured subdirectories exist
            for mount_path in mutable_dirs_shared {
                if allow_dir_mut(mount_path) {
                    // Create mouth_path directory in snapshot
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/mutable_dirs/{}", mount_path))?;
                    // Create mouth_path directory in snapshot-chr
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/rootfs/snapshot-chr0/{}", mount_path))?;
                    // Use mount_path
                    #[cfg(feature = "btrfs")]
                    mount(Some(format!("/.snapshots/mutable_dirs/{}", mount_path).as_str()),
                          format!("/.snapshots/rootfs/snapshot-chr0/{}", mount_path).as_str(),
                          Some("btrfs"), MsFlags::MS_BIND , None::<&str>)?;
                }
            }
        }

        // File operations for snapshot-chr
        create_snapshot("/.snapshots/boot/boot-0",
                        "/.snapshots/boot/boot-chr0",
                        false)?;
        create_snapshot("/.snapshots/etc/etc-0",
                        "/.snapshots/etc/etc-chr0",
                        false)?;
        create_snapshot("/.snapshots/var/var-0",
                        "/.snapshots/var/var-chr0",
                        false)?;
        cp_reflink("/.snapshots/boot/boot-chr0/.",
                   "/.snapshots/rootfs/snapshot-chr0/boot")?;
        cp_reflink("/.snapshots/etc/etc-chr0/.",
                   "/.snapshots/rootfs/snapshot-chr0/etc")?;
        let var_chr = "/.snapshots/var/var-chr0";
        if shared_var {
            let snapshot_chr = "/.snapshots/rootfs/snapshot-chr0";
            copy_var_without_pacman_db(var_chr, &format!("{}/var", snapshot_chr))?;
            setup_private_pacman_db(snapshot_chr, var_chr)?;
        } else {
            cp_reflink("/.snapshots/var/var-chr0/.",
                       "/.snapshots/rootfs/snapshot-chr0/var")?;
        }

        // Copy dsnap related configurations
        if Path::new("/etc/systemd").try_exists()? {
            // Machine-id is a Systemd thing
            copy("/etc/machine-id", "/.snapshots/rootfs/snapshot-chr0/etc/machine-id")?;
        }
        DirBuilder::new().recursive(true)
                         .create("/.snapshots/rootfs/snapshot-chr0/.snapshots/dsnap")?;
        copy("/.snapshots/dsnap/fstree", "/.snapshots/rootfs/snapshot-chr0/.snapshots/dsnap/fstree")?;

        // Check if dsnap exists
        if !Path::new("/.snapshots/rootfs/snapshot-chr0/usr/bin/dsnap").try_exists()? {
            return Err(Error::new(ErrorKind::NotFound,
                                  "/usr/bin/dsnap doesn't exist."));
        }

        dsnap_mount_resolv("/.snapshots/rootfs/snapshot-chr0")?;
        Ok(snapshot)
    } else {
        return Err(Error::new(ErrorKind::Interrupted,
                              "Aborted."));
    }
}

// Install packages
pub fn install(snapshot: &str, pkgs: &Vec<String>, noconfirm: bool) -> Result<(), Error> {
    validate_package_specs(pkgs)?;
    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot install as snapshot {} doesn't exist.", snapshot)));

        // Make sure snapshot is not in use by another dsnap process
        } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(
            Error::new(ErrorKind::Unsupported,
                       format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                               snapshot,snapshot)));

        // Make sure snapshot is not base snapshot
        } else if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Changing base snapshot is not allowed.")));

        // Install package
        } else {
        if let Err(e) = install_package_helper(snapshot, &pkgs, noconfirm) {
            let _ = chr_delete(snapshot);
            return Err(Error::new(ErrorKind::Interrupted,
                                  format!("Install failed and changes discarded: {}", e)));
        }
        if let Err(e) = post_transactions(snapshot) {
            let _ = chr_delete(snapshot);
            return Err(Error::new(ErrorKind::Other,
                                  format!("Install failed and changes discarded: {}", e)));
        }
    }
    Ok(())
}

// Install live
pub fn install_live(pkgs: &Vec<String>, noconfirm: bool) -> Result<(), Error> {
    let snapshot = get_current_snapshot()?;
    let tmp = get_tmp();
    dsnap_mounts(&tmp, "").map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    let run = install_package_helper_live(&snapshot, &tmp, &pkgs, noconfirm);
    // Umount even when the install failed, otherwise the mounts leak
    if let Err(e) = dsnap_umounts(&tmp, "") {
        if run.is_ok() {
            return Err(Error::new(ErrorKind::Other, e.to_string()));
        }
        eprintln!("Failed to unmount live snapshot {}: {}", tmp, e);
    }
    run
}

// Upgrade the currently deployed snapshot in place, without reboot.
pub fn upgrade_live(snapshot: &str, noconfirm: bool) -> Result<(), Error> {
    let current = get_current_snapshot()?;
    if snapshot != current {
        return Err(Error::new(ErrorKind::Unsupported,
                              "Can't use the live option with any other snapshot than the current one.".to_string()));
    }

    println!("Upgrading the live snapshot in place; changes cannot be discarded. A kernel update still requires a reboot.");
    let tmp = get_tmp();
    dsnap_mounts(&tmp, "").map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    let run = upgrade_helper_live(&tmp, noconfirm);
    // Umount even when the upgrade failed, otherwise the mounts leak
    if let Err(e) = dsnap_umounts(&tmp, "") {
        if run.is_ok() {
            return Err(Error::new(ErrorKind::Other, e.to_string()));
        }
        eprintln!("Failed to unmount live snapshot {}: {}", tmp, e);
    }
    run
}

// Install a profile from a text file
fn install_profile(snapshot: &str, profile: &str, force: bool, secondary: bool,
                   user_profile: &str, noconfirm: bool, allow_unverified: bool) -> Result<bool, Error> {
    validate_profile_name(profile)?;
    validate_user_profile(user_profile)?;
    // Get some values
    let distro = detect::distro_id();
    let dist_name = if distro.contains("_ashos") {
        distro.replace("_ashos", "")
    } else {
        distro
    };
    let cfile = format!("/usr/share/dsnap/profiles/{}/{}", profile,dist_name);

    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot install as snapshot {} doesn't exist.", snapshot)));

        // Make sure snapshot is not in use by another dsnap process
        } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(
            Error::new(ErrorKind::Unsupported,
                       format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                               snapshot,snapshot)));

        // Make sure snapshot is not base snapshot
        } else if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Changing base snapshot is not allowed.")));
    } else {
        // Install profile
        if user_profile.is_empty() {
            println!("Updating the system before installing {} profile...", profile);
        } else {
            println!("Updating the system before installing {} profile...", user_profile);
        }
        // Prepare
        auto_upgrade(snapshot)?;
        prepare(snapshot)?;
        let run = (|| -> Result<bool, Error> {
        // Profile configurations
        let mut profconf = Ini::new_cs();
        profconf.set_comment_symbols(&['#']);
        profconf.set_multiline(true);
        // Load profile if exist
        if Path::new(&cfile).is_file() && !force && user_profile.is_empty() {
            profconf.load(&cfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        } else if force {
            println!("Installing profiles...");
            install_package_helper(snapshot, &vec!["distro-snapper-profiles".to_string()], true)?;
            // The package places the profiles inside the snapshot chroot,
            // not on the host; load the profile from there
            let chr_cfile = format!("/.snapshots/rootfs/snapshot-chr{}/usr/share/dsnap/profiles/{}/{}", snapshot, profile, dist_name);
            profconf.load(&chr_cfile).map_err(|_| Error::new(ErrorKind::NotFound,
                                  format!("Profile {} was not found in the distro-snapper-profiles package.", profile)))?;
        } else if !user_profile.is_empty() {
            profconf = load_user_profile(user_profile, allow_unverified)?;
        } else if !Path::new(&cfile).is_file() && !force {
            return Err(Error::new(ErrorKind::NotFound,
                                  "Please install distro-snapper-profiles package.".to_string()));
        }

        // Read packages section in configuration file
        if profconf.sections().contains(&"profile-packages".to_string()) {
            let section = profconf.get_map_ref().get("profile-packages")
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing profile-packages section."))?;
            let mut pkgs: Vec<String> = section.keys().cloned().collect();
            pkgs.retain(|p| !p.trim().is_empty());
            // Install package(s)
            install_package_helper(snapshot, &pkgs, noconfirm)?;
        }

        // Read enable services section in configuration file
        if profconf.sections().contains(&"enable-services".to_string()) {
            let section = profconf.get_map_ref().get("enable-services")
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing enable-services section."))?;
            let mut services: Vec<String> = section.keys().cloned().collect();
            services.retain(|s| !s.trim().is_empty());
            // Enable service(s)
            service_enable(snapshot, &services, "chr")?;
            // Record the profile's services in the snapshot profile, so a
            // rebuild or profile edit keeps them enabled.
            let pfile = format!("/.snapshots/rootfs/snapshot-chr{}/etc/dsnap/profile", snapshot);
            let mut pconf = Ini::new_cs();
            pconf.set_comment_symbols(&['#']);
            pconf.set_multiline(true);
            pconf.load(&pfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
            let mut wopts = WriteOptions::default();
            wopts.blank_lines_between_sections = 1;
            for unit in &services {
                pconf.remove_key("enable-services", unit);
                pconf.set("enable-services", unit, None);
            }
            profile_write(&pfile, &pconf, &wopts)?;
        }

        // Read commands section in configuration file
        if profconf.sections().contains(&"install-commands".to_string()) {
            let section = profconf.get_map_ref().get("install-commands")
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing install-commands section."))?;
            for cmd in section.keys() {
                if !cmd.trim().is_empty() {
                    chroot_exec(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot), cmd)?;
                }
            }
        }

        // Ignore empty file
        if !profconf.sections().contains(&"profile-packages".to_string()) &&
            !profconf.sections().contains(&"enable-services".to_string()) &&
            !profconf.sections().contains(&"install-commands".to_string())
        {
            return Err(Error::new(ErrorKind::InvalidInput,
                                  "The profile is empty or invalid.".to_string()));
        }
        Ok(secondary)
        })();
        if run.is_err() {
            let _ = chr_delete(snapshot);
        }
        run
    }
}

// Install profile in live snapshot
fn install_profile_live(snapshot: &str,profile: &str, force: bool, user_profile: &str, noconfirm: bool,
                        allow_unverified: bool) -> Result<(), Error> {
    validate_profile_name(profile)?;
    validate_user_profile(user_profile)?;
    // Get some values
    let distro = detect::distro_id();
    let dist_name = if distro.contains("_ashos") {
        distro.replace("_ashos", "")
    } else {
        distro
    };
    let cfile = format!("/usr/share/dsnap/profiles/{}/{}", profile,dist_name);
    let tmp = get_tmp();

    // Prepare
    if user_profile.is_empty() {
        println!("Updating the system before installing {} profile...", profile);
    } else {
        println!("Updating the system before installing {} profile...", user_profile);
    }
    // Mount tmp
    dsnap_mounts(&tmp, "").map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    let run = (|| -> Result<(), Error> {
    // Upgrade
    if upgrade_helper_live(&tmp, noconfirm).is_ok() {

        // Profile configurations
        let mut profconf = Ini::new_cs();
        profconf.set_comment_symbols(&['#']);
        profconf.set_multiline(true);

        // Load profile if exist
        if Path::new(&cfile).is_file() && !force && user_profile.is_empty() {
            profconf.load(&cfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        } else if force {
            println!("Installing profiles...");
            install_package_helper_live(snapshot, &tmp, &vec!["distro-snapper-profiles".to_string()], true)?;
            // The package installs into the live snapshot, not on the
            // host; load the profile from there
            let live_cfile = format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/profiles/{}/{}", tmp, profile, dist_name);
            profconf.load(&live_cfile).map_err(|_| Error::new(ErrorKind::NotFound,
                                  format!("Profile {} was not found in the distro-snapper-profiles package.", profile)))?;
        } else if !user_profile.is_empty() {
            profconf = load_user_profile(user_profile, allow_unverified)?;
        } else if !Path::new(&cfile).is_file() && !force {
            return Err(Error::new(ErrorKind::NotFound,
                                  "Please install distro-snapper-profiles package.".to_string()));
        }

        // Read packages section in configuration file
        if profconf.sections().contains(&"profile-packages".to_string()) {
            let section = profconf.get_map_ref().get("profile-packages")
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing profile-packages section."))?;
            let mut pkgs: Vec<String> = section.keys().cloned().collect();
            pkgs.retain(|p| !p.trim().is_empty());
            // Install package(s)
            install_package_helper_live(snapshot, &tmp, &pkgs, noconfirm)?;
        }

        // Read enable services section in configuration file
        if profconf.sections().contains(&"enable-services".to_string()) {
            let section = profconf.get_map_ref().get("enable-services")
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing enable-services section."))?;
            let mut services: Vec<String> = section.keys().cloned().collect();
            services.retain(|s| !s.trim().is_empty());
            // Enable service(s) in the live snapshot
            service_enable(&tmp, &services, "")?;
        }

        // Read commands section in configuration file
        if profconf.sections().contains(&"install-commands".to_string()) {
            let section = profconf.get_map_ref().get("install-commands")
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing install-commands section."))?;
            for cmd in section.keys() {
                if !cmd.trim().is_empty() {
                    chroot_exec(&format!("/.snapshots/rootfs/snapshot-{}", tmp), cmd)?;
                }
            }
        }

        // Ignore empty file
        if !profconf.sections().contains(&"profile-packages".to_string()) &&
            !profconf.sections().contains(&"enable-services".to_string()) &&
            !profconf.sections().contains(&"install-commands".to_string())
        {
            return Err(Error::new(ErrorKind::InvalidInput,
                                  "The profile is empty or invalid.".to_string()));
        }

    } else {
        return Err(Error::new(ErrorKind::Interrupted,
                              "System update failed.".to_string()));
    }
    Ok(())
    })();

    // Umount tmp: the mounts must be released even when the profile
    // installation failed partway
    if let Err(e) = dsnap_umounts(&tmp, "") {
        if run.is_ok() {
            return Err(Error::new(ErrorKind::Other, e.to_string()));
        }
        eprintln!("Failed to unmount live snapshot {}: {}", tmp, e);
    }

    run
}

// Triage functions for argparse method
pub fn install_triage(snapshot: &str, live: bool, pkgs: Vec<String>, profile: &str, force: bool,
                      user_profile: &str, noconfirm: bool, secondary: bool,
                      allow_unverified: bool) -> Result<(), Error> {
    validate_package_specs(&pkgs)?;
    validate_profile_name(profile)?;
    validate_user_profile(user_profile)?;
    // Switch between profile and user_profile
    let p = if user_profile.is_empty() {
        profile
    } else {
        user_profile
    };

    if !live {
        // Install profile
        if !profile.is_empty() {
            let secondary = install_profile(snapshot, profile, force, secondary, user_profile, noconfirm, allow_unverified)?;
            if post_transactions(snapshot).is_ok() {
                println!("Profile {} installed in snapshot {} successfully.", p, snapshot);
                if yes_no(
                    &format!
                        ("Would you like to proceed with the deployment of snapshot {}?", snapshot)) {
                    if deploy(snapshot, secondary, false).is_ok() {
                        println!("Snapshot {} deployed to '/'.", snapshot);
                    }
                }
            } else {
                let _ = chr_delete(snapshot);
                return Err(Error::new(ErrorKind::Other,
                                      "Install failed and changes discarded.".to_string()));
            }

        } else if !pkgs.is_empty() {
            // Install package
            install(snapshot, &pkgs, noconfirm)?;
            println!("Package(s) {pkgs:?} installed in snapshot {} successfully.", snapshot);

        } else if !user_profile.is_empty() {
            // Install user_profile
            let secondary = install_profile(snapshot, profile, force, secondary, user_profile, noconfirm, allow_unverified)?;
            if post_transactions(snapshot).is_ok() {
                println!("Profile {} installed in snapshot {} successfully.", p, snapshot);
                if yes_no(&format!("Would you like to proceed with the deployment of snapshot {}?", snapshot)) {
                    if deploy(snapshot, secondary, false).is_ok() {
                        println!("Snapshot {} deployed to '/'.", snapshot);
                    }
                }
            } else {
                let _ = chr_delete(snapshot);
                return Err(Error::new(ErrorKind::Other,
                                      "Install failed and changes discarded.".to_string()));
            }
        }

    } else if live && snapshot != &get_current_snapshot()? {
        // Prevent live option if snapshot is not current snapshot
        return Err(Error::new(ErrorKind::Unsupported,
                              "Can't use the live option with any other snapshot than the current one.".to_string()));

    // Do live install only if: live flag is used OR target snapshot is current
    } else if live && snapshot == &get_current_snapshot()? {
        if !profile.is_empty() {
            // Live profile installation
            install_profile_live(snapshot, profile, force, user_profile, noconfirm, allow_unverified)?;
            println!("Profile {} installed in current/live snapshot.", p);

        } else if !pkgs.is_empty() {
            // Live package installation
            install_live(&pkgs, noconfirm)?;
            println!("Package(s) {pkgs:?} installed in snapshot {} successfully.", snapshot);

        } else if !user_profile.is_empty() {
            // Live user_profile installation
            install_profile_live(snapshot, profile, force, user_profile, noconfirm, allow_unverified)?;
            println!("Profile {} installed in current/live snapshot.", p);
        }
    }
    Ok(())
}

// Check EFI
pub fn is_efi() -> bool {
    Path::new("/sys/firmware/efi").try_exists().unwrap_or(false)
}

// Check if path is mounted
fn is_mounted(path: &Path) -> Result<bool, Error> {
    let mount_iter = MountIter::new().map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    for mount in mount_iter {
        let mount = mount.map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
        if mount.dest == path {
            return Ok(true);
        }
    }
    Ok(false)
}

// Check if path or anything under it is mounted
fn path_is_mounted_or_under(path: &Path) -> Result<bool, Error> {
    let mount_iter = MountIter::new().map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    let p = path.as_os_str().to_string_lossy();
    let p = p.trim_end_matches('/');
    for mount in mount_iter {
        let mount = mount.map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
        let d = mount.dest.as_os_str().to_string_lossy();
        let d = d.trim_end_matches('/');
        if d == p || d.starts_with(&format!("{}/", p)) {
            return Ok(true);
        }
    }
    Ok(false)
}

// Return if package installed in snapshot
pub fn is_pkg_installed(snapshot: &str, pkg: &str) -> Result<bool, Error> {
    Ok(pkg_list(snapshot, "chr")?.contains(&pkg.to_string()))
}

// Check if system packages is locked
fn is_system_locked() -> bool {
    if cfg!(feature = "lock") {
        return true;
    } else {
        return false;
    }
}

// Check if package in "system-packages" list
fn is_system_pkg(profconf: &Ini, pkg: String) -> bool {
    profconf.get_map()
            .and_then(|map| map.get("system-packages").cloned())
            .map(|section| section.contains_key(&pkg))
            .unwrap_or(false)
}

// Package list
pub fn list(snapshot: &str, chr: &str, exclude: bool) -> Result<Vec<String>, Error> {
    let list = if exclude {
        prepare(snapshot)?;
        let result = no_dep_pkg_list(snapshot, chr)?;
        post_transactions(snapshot)?;
        result
    } else {
        pkg_list(snapshot, chr)?
    };
    Ok(list)
}

// List sub-volumes for the booted distro only
pub fn list_subvolumes() -> Result<(), Error> {
    #[cfg(feature = "btrfs")]
    {
        let output = Command::new("btrfs")
            .args(["sub", "list", "/"])
            .output()?;
        if !output.status.success() {
            return Err(Error::new(ErrorKind::Other,
                                  format!("Failed to list subvolumes: {}",
                                          String::from_utf8_lossy(&output.stderr).trim())));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut lines: Vec<&str> = stdout.lines()
            .filter(|line| line.to_lowercase().contains("_linux"))
            .collect();
        let sort_key = |line: &str| -> String {
            line.split_whitespace().skip(8).collect::<Vec<_>>().join(" ").to_lowercase()
        };
        lines.sort_by_key(|line| sort_key(line));
        let mut out = String::new();
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
        std::io::stdout().write_all(out.as_bytes())?;
    }
    #[cfg(not(feature = "btrfs"))]
    {
        return Err(Error::new(ErrorKind::Unsupported, "Subvolume listing is not supported for this filesystem.".to_string()));
    }
    Ok(())
}

// Enable or disable systemd unit(s) in a snapshot and keep the profile in sync.
pub fn service_control(snapshot: &str, enable: &Vec<String>, disable: &Vec<String>) -> Result<(), Error> {
    validate_service_names(enable)?;
    validate_service_names(disable)?;
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot change services as snapshot {} doesn't exist.", snapshot)));
    }
    if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                                      snapshot, snapshot)));
    }
    if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported,
                              "Changing services in base snapshot is not allowed.".to_string()));
    }
    if enable.is_empty() && disable.is_empty() {
        return Ok(());
    }

    prepare(snapshot)?;
    let run = (|| -> Result<(), Error> {
        if !enable.is_empty() {
            service_enable(snapshot, enable, "chr")?;
        }
        if !disable.is_empty() {
            service_disable(snapshot, disable, "chr")?;
        }

        let cfile = format!("/.snapshots/rootfs/snapshot-chr{}/etc/dsnap/profile", snapshot);
        let mut profconf = Ini::new_cs();
        profconf.set_comment_symbols(&['#']);
        profconf.set_multiline(true);
        profconf.load(&cfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        let mut write_options = WriteOptions::default();
        write_options.blank_lines_between_sections = 1;

        for unit in enable {
            profconf.remove_key("enable-services", unit);
            profconf.set("enable-services", unit, None);
        }
        for unit in disable {
            profconf.remove_key("enable-services", unit);
        }
        profile_write(&cfile, &profconf, &write_options)
    })();
    if let Err(e) = run {
        let _ = chr_delete(snapshot);
        return Err(e);
    }
    if let Err(e) = post_transactions(snapshot) {
        let _ = chr_delete(snapshot);
        return Err(Error::new(ErrorKind::Other,
                              format!("Service change failed and changes discarded: {}", e)));
    }
    Ok(())
}

// Live unlocked shell
pub fn live_unlock() -> Result<(), Error> {
    let tmp = get_tmp();
    dsnap_mounts(&tmp, "")?;
    let run = chroot_in(&format!("/.snapshots/rootfs/snapshot-{}", tmp));
    // Umount even when the shell could not be started, otherwise the
    // mounts leak. Live-root binds do not have a separate resolv.conf mount,
    // so tolerant teardown must accept EINVAL/ENOENT here.
    dsnap_umounts_quiet(&tmp, "")?;
    run.map(|_| ())
}

// Auto update
pub fn noninteractive_update(snapshot: &str) -> Result<(), Error> {
    auto_upgrade(snapshot)
}

// Post transaction function, copy from chroot directories back to read only snapshot directories
pub fn post_transactions(snapshot: &str) -> Result<(), Error> {
    //File operations in snapshot-chr
    remove_dir_content(&format!("/.snapshots/boot/boot-chr{}", snapshot))?;
        cp_reflink(format!("/.snapshots/rootfs/snapshot-chr{}/boot/.", snapshot),
               format!("/.snapshots/boot/boot-chr{}", snapshot))?;
    remove_dir_content(&format!("/.snapshots/etc/etc-chr{}", snapshot))?;
        cp_reflink(format!("/.snapshots/rootfs/snapshot-chr{}/etc/.", snapshot),
               format!("/.snapshots/etc/etc-chr{}", snapshot))?;
    // Keep package manager's cache after installing packages
    // This prevents unnecessary downloads for each snapshot when upgrading multiple snapshots
    cache_copy(snapshot, false)?;
    // Clean cache for base snapshot
    if snapshot == "0" {
        clean_cache(snapshot)?;
    }
    remove_dir_content(&format!("/.snapshots/var/var-chr{}", snapshot))?;
        cp_reflink(format!("/.snapshots/rootfs/snapshot-chr{}/var/.", snapshot),
               format!("/.snapshots/var/var-chr{}", snapshot))?;

    // Delete old snapshot
    let path_vec = vec!["boot","etc", "var"];
    for path in path_vec {
        if Path::new(&format!("/.snapshots/{}/{}-{}", path,path,snapshot)).try_exists()? {
            delete_subvolume(&format!("/.snapshots/{}/{}-{}", path,path,snapshot))?;
        }
    }
    if Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        delete_subvolume(&format!("/.snapshots/rootfs/snapshot-{}", snapshot))?;
    }

    // Create mutable or immutable snapshot
    // Mutable
    if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}/usr/share/dsnap/mutable", snapshot)).try_exists()? {
        create_snapshot(&format!("/.snapshots/boot/boot-chr{}", snapshot),
                        &format!("/.snapshots/boot/boot-{}", snapshot),
                        false)?;
        create_snapshot(&format!("/.snapshots/etc/etc-chr{}", snapshot),
                        &format!("/.snapshots/etc/etc-{}", snapshot),
                        false)?;
        create_snapshot(&format!("/.snapshots/var/var-chr{}", snapshot),
                        &format!("/.snapshots/var/var-{}", snapshot),
                        false)?;
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot),
                        &format!("/.snapshots/rootfs/snapshot-{}", snapshot),
                        false)?;
    } else {
        // Immutable
        create_snapshot(&format!("/.snapshots/boot/boot-chr{}", snapshot),
                        &format!("/.snapshots/boot/boot-{}", snapshot),
                        true)?;
        create_snapshot(&format!("/.snapshots/etc/etc-chr{}", snapshot),
                        &format!("/.snapshots/etc/etc-{}", snapshot),
                        true)?;
        create_snapshot(&format!("/.snapshots/var/var-chr{}", snapshot),
                        &format!("/.snapshots/var/var-{}", snapshot),
                        true)?;
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot),
                        &format!("/.snapshots/rootfs/snapshot-{}", snapshot),
                        true)?;
    }

    // Umount the private package database before the shared /var bind.
    let snapshot_chr = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);
    unmount_private_pacman_db(&snapshot_chr)?;

    // Umount in reverse order
    dsnap_umounts(snapshot, "chr")?;

    // Special mutable directories
    let config = snapshot_config(snapshot)?;

    for mount_path in &config.mutable_dirs {
        if !allow_dir_mut(mount_path) {
            return Err(Error::new(ErrorKind::InvalidInput,
                                  format!("Please insert valid value for mutable_dirs in /.snapshots/etc/etc-{}/dsnap/dsnap.conf", snapshot)));
        }
        let mount = format!("/.snapshots/rootfs/snapshot-chr{}/{}", snapshot, mount_path);
        if is_mounted(Path::new(&mount))? {
            umount2(Path::new(&mount), MntFlags::MNT_DETACH)?;
        }
    }
    for mount_path in &config.mutable_dirs_shared {
        if !allow_dir_mut(mount_path) {
            return Err(Error::new(ErrorKind::InvalidInput,
                                  format!("Please insert valid value for mutable_dirs_shared in /.snapshots/etc/etc-{}/dsnap/dsnap.conf", snapshot)));
        }
        let mount = format!("/.snapshots/rootfs/snapshot-chr{}/{}", snapshot, mount_path);
        if is_mounted(Path::new(&mount))? {
            umount2(Path::new(&mount), MntFlags::MNT_DETACH)?;
        }
    }

    // Clean chroot
    chr_delete(snapshot)?;

    Ok(())
}

// Tear down mounts created by prepare() and hollow() without committing content
fn hollow_teardown(snapshot: &str) -> Result<(), Error> {
    let chr_path = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);
    // hollow() recursively bind-mounted / here. On some kernels the cloned
    // submounts (/proc, /sys, ...) stay in the live mounts' peer group, so an
    // unmount would propagate and unmount the running system's real /proc.
    // Make the whole tree private before unmounting anything.
    if is_mounted(Path::new(&chr_path))? {
        mount(None::<&str>, Path::new(&chr_path), None::<&str>,
              MsFlags::MS_PRIVATE | MsFlags::MS_REC, None::<&str>)?;
    }
    // Umount the nested chroot view inside the live-root bind. Detaching the
    // top bind below also detaches this subtree, so tolerate an already-gone
    // mount here.
    let nested = format!("/.snapshots/rootfs/snapshot-chr{}/.snapshots/rootfs/snapshot-chr{}", snapshot, snapshot);
    if is_mounted(Path::new(&nested))? {
        umount_chroot(&nested, MntFlags::MNT_DETACH, true)?;
    }
    // Umount the live root bind hollow() put on top of the chroot
    if is_mounted(Path::new(&chr_path))? {
        umount2(Path::new(&chr_path), MntFlags::MNT_DETACH)?;
    }
    // Unwind the chroot mounts prepare() created (resolv, sys, proc, ..., self-bind).
    // Some may have been detached with the live-root bind above.
    dsnap_umounts_quiet(snapshot, "chr")?;
    unmount_private_pacman_db(&chr_path)?;
    // Umount the mutable_dirs binds prepare() mounted into the chroot;
    // dsnap_umounts() does not know about them
    let options = snapshot_config_get(snapshot);
    let mut mount_paths: Vec<String> = Vec::new();
    for key in ["mutable_dirs", "mutable_dirs_shared"] {
        if let Some(dirs) = options.get(key) {
            for dir in dirs.split(',') {
                for part in dir.split("::") {
                    let part = part.trim();
                    if !part.is_empty() {
                        mount_paths.push(part.to_string());
                    }
                }
            }
        }
    }
    for mount_path in mount_paths {
        let mount = format!("/.snapshots/rootfs/snapshot-chr{}/{}", snapshot, mount_path);
        if is_mounted(Path::new(&mount))? {
            umount_chroot(&mount, MntFlags::MNT_DETACH, true)?;
        }
    }
    Ok(())
}

// Hollow  Post transaction function
pub fn posttrans(snapshot: &str) -> Result<(), Error> {
    delete_subvolume(&format!("/.snapshots/rootfs/snapshot-{}", snapshot))?;
    remove_dir_content(&format!("/.snapshots/etc/etc-chr{}", snapshot))?;
        cp_reflink(format!("/.snapshots/rootfs/snapshot-chr{}/etc/.", snapshot),
               format!("/.snapshots/etc/etc-chr{}", snapshot))?;
    remove_dir_content(&format!("/.snapshots/var/var-chr{}", snapshot))?;
        cp_reflink(format!("/.snapshots/rootfs/snapshot-chr{}/var/.", snapshot),
               format!("/.snapshots/var/var-chr{}", snapshot))?;
    remove_dir_content(&format!("/.snapshots/boot/boot-chr{}",  snapshot))?;
        cp_reflink(format!("/.snapshots/rootfs/snapshot-chr{}/boot/.", snapshot),
               format!("/.snapshots/boot/boot-chr{}", snapshot))?;
    delete_subvolume(&format!("/.snapshots/etc/etc-{}", snapshot))?;
    delete_subvolume(&format!("/.snapshots/var/var-{}", snapshot))?;
    delete_subvolume(&format!("/.snapshots/boot/boot-{}", snapshot))?;
    create_snapshot(&format!("/.snapshots/etc/etc-chr{}", snapshot),
                    &format!("/.snapshots/etc/etc-{}", snapshot),
                    true)?;
    create_snapshot(&format!("/.snapshots/var/var-chr{}", snapshot),
                    &format!("/.snapshots/var/var-{}", snapshot),
                    true)?;
    create_snapshot(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot),
                    &format!("/.snapshots/rootfs/snapshot-{}", snapshot),
                    true)?;
    create_snapshot(&format!("/.snapshots/boot/boot-chr{}", snapshot),
                    &format!("/.snapshots/boot/boot-{}", snapshot),
                    true)?;
    // Tear down every mount before deleting the chroot. delete_subvolume
    // fails with EBUSY while anything is still mounted, and chr_delete's
    // fallback would then walk the topmost mount, which is the recursive
    // bind of the live root filesystem hollow() placed here, deleting the
    // running system's files through it.
    hollow_teardown(snapshot)?;
    chr_delete(snapshot)?;
    Ok(())
}

// True when the shared mutable-directory list contains /var.
fn has_shared_var(mutable_dirs_shared: &[&str]) -> bool {
    mutable_dirs_shared.iter()
        .any(|path| path.trim().trim_matches('/') == "var")
}

// Copy a snapshot /var tree into the shared /var store without copying the
// private package database. /var/lib/pacman is bind-mounted per snapshot.
fn copy_var_without_pacman_db(src_var: &str, dst_var: &str) -> Result<(), Error> {
    DirBuilder::new().recursive(true).create(dst_var)?;
    for entry in read_dir(src_var)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let src_path = entry.path().to_string_lossy().into_owned();
        if name_str == "lib" && entry.path().is_dir() {
            let dst_lib = format!("{}/lib", dst_var);
            DirBuilder::new().recursive(true).create(&dst_lib)?;
            for sub in read_dir(entry.path())? {
                let sub = sub?;
                if sub.file_name().to_string_lossy() == "pacman" {
                    continue;
                }
                let sub_path = sub.path().to_string_lossy().into_owned();
                cp_reflink(sub_path.as_str(), &dst_lib)?;
            }
        } else {
            cp_reflink(src_path.as_str(), dst_var)?;
        }
    }
    Ok(())
}

// Keep /var/lib/pacman private for the active snapshot chroot even when /var
// itself is mounted from the shared mutable store.
fn setup_private_pacman_db(snapshot_chr: &str, source_var_subvol: &str) -> Result<(), Error> {
    let source_db = format!("{}/lib/pacman", source_var_subvol);
    let private_db = format!("{}/.dsnap-pacman", snapshot_chr);
    if Path::new(&private_db).try_exists()? {
        remove_dir_content(&private_db)?;
    } else {
        DirBuilder::new().recursive(true).create(&private_db)?;
    }
    if Path::new(&source_db).is_dir() {
        cp_reflink(format!("{}/.", source_db), private_db.as_str())?;
    }
    DirBuilder::new().recursive(true).create(format!("{}/local", private_db))?;
    DirBuilder::new().recursive(true).create(format!("{}/sync", private_db))?;
    let target = format!("{}/var/lib/pacman", snapshot_chr);
    DirBuilder::new().recursive(true).create(&target)?;
    #[cfg(feature = "btrfs")]
    mount(Some(private_db.as_str()), target.as_str(), Some("btrfs"),
          MsFlags::MS_BIND, None::<&str>)?;
    Ok(())
}

fn unmount_private_pacman_db(snapshot_chr: &str) -> Result<(), Error> {
    let target = format!("{}/var/lib/pacman", snapshot_chr);
    if Path::new(&target).try_exists()? && is_mounted(Path::new(&target))? {
        umount_chroot(&target, MntFlags::MNT_DETACH, true).map_err(nix_io_error)?;
    }
    Ok(())
}

// Prepare snapshot to chroot directory to install or chroot into
pub fn prepare(snapshot: &str) -> Result<(), Error> {
    chr_delete(snapshot)?;
    let snapshot_chr = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);

    // Create chroot directory
    create_snapshot(&format!("/.snapshots/rootfs/snapshot-{}", snapshot),
                    &snapshot_chr,
                    false)?;

    // Ensure the chroot directory is a mountpoint before package operations
    dsnap_mounts(snapshot, "chr")?;

    // Special mutable directories
    let options = snapshot_config_get(snapshot);
    let mutable_dirs: Vec<&str> = options.get("mutable_dirs")
                                                .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                    if let Some(index) = dir.find("::") {
                                                        vec![&dir[..index], &dir[index + 2..]]
                                                    } else {
                                                        vec![dir]
                                                    }
                                                }).filter(|dir| !dir.trim().is_empty()).collect()})
                                                .unwrap_or_else(|| Vec::new());
    let mutable_dirs_shared: Vec<&str> = options.get("mutable_dirs_shared")
                                                .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                    if let Some(index) = dir.find("::") {
                                                        vec![&dir[..index], &dir[index + 2..]]
                                                    } else {
                                                        vec![dir]
                                                    }
                                                }).filter(|dir| !dir.trim().is_empty()).collect()})
                                                .unwrap_or_else(|| Vec::new());
        let shared_var = has_shared_var(&mutable_dirs_shared);

    if !mutable_dirs.is_empty() {
        // Clean old mutable_dirs
        if Path::new(&format!("/.snapshots/mutable_dirs/snapshot-{}", snapshot)).try_exists()? {
            remove_dir_content(&format!("/.snapshots/mutable_dirs/snapshot-{}", snapshot))?;
        }
        for mount_path in mutable_dirs {
            if allow_dir_mut(mount_path) {
                // Create mouth_path directory in snapshot
                DirBuilder::new().recursive(true)
                                 .create(format!("/.snapshots/mutable_dirs/snapshot-{}/{}", snapshot,mount_path))?;
                // Create mouth_path directory in snapshot-chr
                DirBuilder::new().recursive(true)
                                 .create(format!("{}/{}", snapshot_chr,mount_path))?;
                // Use mount_path
                #[cfg(feature = "btrfs")]
                mount(Some(format!("/.snapshots/mutable_dirs/snapshot-{}/{}", snapshot,mount_path).as_str()),
                      format!("{}/{}", snapshot_chr,mount_path).as_str(),
                      Some("btrfs"), MsFlags::MS_BIND , None::<&str>)?;
            }
        }
    }
    if !mutable_dirs_shared.is_empty() {
        // Never wipe the shared store: it is persistent data bind-mounted
        // into the deployed system (e.g. /var) and shared by every
        // snapshot. Only ensure the configured subdirectories exist
        for mount_path in mutable_dirs_shared {
            if allow_dir_mut(mount_path) {
                // Create mouth_path directory in snapshot
                DirBuilder::new().recursive(true)
                                 .create(format!("/.snapshots/mutable_dirs/{}", mount_path))?;
                // Create mouth_path directory in snapshot-chr
                DirBuilder::new().recursive(true)
                                 .create(format!("{}/{}", snapshot_chr,mount_path))?;
                // Use mount_path
                #[cfg(feature = "btrfs")]
                mount(Some(format!("/.snapshots/mutable_dirs/{}", mount_path).as_str()),
                      format!("{}/{}", snapshot_chr,mount_path).as_str(),
                      Some("btrfs"), MsFlags::MS_BIND , None::<&str>)?;
            }
        }
    }

    // File operations for snapshot-chr
    create_snapshot(&format!("/.snapshots/boot/boot-{}", snapshot),
                    &format!("/.snapshots/boot/boot-chr{}", snapshot),
                    false)?;
    create_snapshot(&format!("/.snapshots/etc/etc-{}", snapshot),
                    &format!("/.snapshots/etc/etc-chr{}", snapshot),
                    false)?;
    create_snapshot(&format!("/.snapshots/var/var-{}", snapshot),
                    &format!("/.snapshots/var/var-chr{}", snapshot),
                    false)?;
        cp_reflink(format!("/.snapshots/boot/boot-chr{}/.", snapshot),
               format!("{}/boot", snapshot_chr))?;
        cp_reflink(format!("/.snapshots/etc/etc-chr{}/.", snapshot),
               format!("{}/etc", snapshot_chr))?;
        let var_chr = format!("/.snapshots/var/var-chr{}", snapshot);
        if shared_var {
            copy_var_without_pacman_db(&var_chr, &format!("{}/var", snapshot_chr))?;
            setup_private_pacman_db(&snapshot_chr, &var_chr)?;
        } else {
            cp_reflink(format!("{}/.", var_chr),
                       format!("{}/var", snapshot_chr))?;
        }

    // Copy dsnap related configurations
    if Path::new("/etc/systemd").try_exists()? {
        // Machine-id is a Systemd thing
        copy("/etc/machine-id", format!("{}/etc/machine-id", snapshot_chr))?;
    }
    DirBuilder::new().recursive(true)
                     .create(format!("{}/.snapshots/dsnap", snapshot_chr))?;
    copy("/.snapshots/dsnap/fstree", format!("{}/.snapshots/dsnap/fstree", snapshot_chr))?;

    // Keep package manager's cache after installing packages
    // This prevents unnecessary downloads for each snapshot when upgrading multiple snapshots
    if snapshot != "0" {
        cache_copy(snapshot, true)?;
    }

    dsnap_mount_resolv(&snapshot_chr)?;
    Ok(())
}

// Show tmp partition state
pub fn print_tmp() -> Result<String, Error> {
    // By default just return which deployment is running
    let mounts = read_to_string("/proc/mounts")?;
    let mount: Vec<&str> = mounts
        .lines()
        .filter(|line| {
            #[cfg(feature = "btrfs")]
            { line.contains(" / btrfs") }
            #[cfg(not(feature = "btrfs"))]
            { let _ = line; false }
        })
        .collect();
    if mount.iter().any(|element| element.contains("recovery-deploy-aux")) {
        Ok("recovery-deploy-aux".to_string())
    } else if mount.iter().any(|element| element.contains("recovery-deploy")) {
        Ok("recovery-deploy".to_string())
    } else if mount.iter().any(|element| element.contains("deploy-aux-secondary")) {
        Ok("deploy-aux-secondary".to_string())
    } else if mount.iter().any(|element| element.contains("deploy-secondary")) {
        Ok("deploy-secondary".to_string())
    } else if mount.iter().any(|element| element.contains("deploy-aux")) {
        Ok("deploy-aux".to_string())
    } else {
        Ok("deploy".to_string())
    }
}

// Rebuild snapshot
pub fn rebuild(snapshot: &str, snap_num: i32, desc: &str) -> Result<i32, Error> {
    // Make sure snapshot does exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot rebuild as snapshot {} doesn't exist.", snapshot)));

    // Make sure snapshot is not in use by another dsnap process
    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(
            Error::new(
                ErrorKind::Unsupported,
                format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                        snapshot,snapshot)));

    // Make sure snap_num is not in use by another dsnap process
    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snap_num)).try_exists()? {
        return Err(
            Error::new(
                ErrorKind::Unsupported,
                format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                        snap_num,snap_num)));

    // Make sure snapshot is not base snapshot
    } else if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported, "Changing base snapshot is not allowed."));

    } else {
        // Make snapshot mutable or immutable
        let immutability = if check_mutability(snapshot) {
            false
        } else {
            true
        };

        // prepare
        if let Err(e) = rebuild_prep(snapshot) {
            let _ = dsnap_umounts_quiet(snapshot, "chr");
            let _ = chr_delete(snapshot);
            return Err(e);
        }

        // Create snapshot
        create_snapshot(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot),
                        &format!("/.snapshots/rootfs/snapshot-chr{}", snap_num),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/boot/boot-chr{}", snapshot),
                        &format!("/.snapshots/boot/boot-chr{}", snap_num),
                        immutability)?;
        create_snapshot(&format!("/.snapshots/etc/etc-chr{}", snapshot),
                        &format!("/.snapshots/etc/etc-chr{}", snap_num),
                        immutability)?;
        // Keep package manager's cache after installing packages
        // This prevents unnecessary downloads for each snapshot when upgrading multiple snapshots
        cache_copy(snapshot, false)?;
        create_snapshot(&format!("/.snapshots/var/var-chr{}", snapshot),
                        &format!("/.snapshots/var/var-chr{}", snap_num),
                        immutability)?;

        // Umount in reverse order
        dsnap_umounts(snapshot, "chr")?;

        // Delete old snapshot chroot
        chr_delete(snapshot)?;

        // Create mutable or immutable snapshot
        // Mutable
        if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}/usr/share/dsnap/mutable", snap_num)).try_exists()? {
            create_snapshot(&format!("/.snapshots/boot/boot-chr{}", snap_num),
                            &format!("/.snapshots/boot/boot-{}", snap_num),
                            false)?;
            create_snapshot(&format!("/.snapshots/etc/etc-chr{}", snap_num),
                            &format!("/.snapshots/etc/etc-{}", snap_num),
                            false)?;
            create_snapshot(&format!("/.snapshots/var/var-chr{}", snap_num),
                            &format!("/.snapshots/var/var-{}", snap_num),
                            false)?;
            create_snapshot(&format!("/.snapshots/rootfs/snapshot-chr{}", snap_num),
                            &format!("/.snapshots/rootfs/snapshot-{}", snap_num),
                            false)?;
        } else {
            // Immutable
            create_snapshot(&format!("/.snapshots/boot/boot-chr{}", snap_num),
                            &format!("/.snapshots/boot/boot-{}", snap_num),
                            true)?;
            create_snapshot(&format!("/.snapshots/etc/etc-chr{}", snap_num),
                            &format!("/.snapshots/etc/etc-{}", snap_num),
                            true)?;
            create_snapshot(&format!("/.snapshots/var/var-chr{}", snap_num),
                            &format!("/.snapshots/var/var-{}", snap_num),
                            true)?;
            create_snapshot(&format!("/.snapshots/rootfs/snapshot-chr{}", snap_num),
                            &format!("/.snapshots/rootfs/snapshot-{}", snap_num),
                            true)?;
        }

        // Special mutable directories
        let options = snapshot_config_get(&format!("{}", snap_num));
        let mutable_dirs: Vec<&str> = options.get("mutable_dirs")
                                             .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                 if let Some(index) = dir.find("::") {
                                                     vec![&dir[..index], &dir[index + 2..]]
                                                 } else {
                                                     vec![dir]
                                                 }
                                             }).filter(|dir| !dir.trim().is_empty()).collect()})
                                             .unwrap_or_else(|| Vec::new());
        let mutable_dirs_shared: Vec<&str> = options.get("mutable_dirs_shared")
                                                    .map(|dirs| {dirs.split(',').flat_map(|dir| {
                                                        if let Some(index) = dir.find("::") {
                                                            vec![&dir[..index], &dir[index + 2..]]
                                                        } else {
                                                            vec![dir]
                                                        }
                                                    }).filter(|dir| !dir.trim().is_empty()).collect()})
                                                    .unwrap_or_else(|| Vec::new());

        if !mutable_dirs.is_empty() {
            for mount_path in mutable_dirs {
                if !allow_dir_mut(mount_path) {
                    return Err(Error::new(ErrorKind::InvalidInput,
                                          format!("Please insert valid value for mutable_dirs in /.snapshots/etc/etc-{}/dsnap/dsnap.conf", snapshot)));
                }
                let mount = format!("/.snapshots/rootfs/snapshot-chr{}/{}", snap_num, mount_path);
                if is_mounted(Path::new(&mount))? {
                    umount2(Path::new(&mount), MntFlags::MNT_DETACH)?;
                }
            }
        }
        if !mutable_dirs_shared.is_empty() {
            for mount_path in mutable_dirs_shared {
                if !allow_dir_mut(mount_path) {
                    return Err(Error::new(ErrorKind::InvalidInput,
                                          format!("Please insert valid value for mutable_dirs_shared in /.snapshots/etc/etc-{}/dsnap/dsnap.conf", snapshot)));
                }
                let mount = format!("/.snapshots/rootfs/snapshot-chr{}/{}", snap_num, mount_path);
                if is_mounted(Path::new(&mount))? {
                    umount2(Path::new(&mount), MntFlags::MNT_DETACH)?;
                }
            }
        }

        // Clean chroot
        chr_delete(&format!("{}", snap_num))?;

        // Mark newly created snapshot as mutable
        if !immutability {
            File::create(format!("/.snapshots/rootfs/snapshot-{}/usr/share/dsnap/mutable", snap_num))?;
        }

        // Import tree file
        let tree = fstree()?;
        // Add to root tree
        append_base_tree(&tree, snap_num)?;
        // Save tree to fstree
        write_tree(&tree)?;
        // Write description for snapshot
        if desc.is_empty() {
            let description = format!("rebuild of {}.", snapshot);
            write_desc(&snap_num.to_string(), &description, true)?;
        } else {
            write_desc(&snap_num.to_string(), &desc, true)?;
        }
    }
    Ok(snap_num)
}

// Rebuild base snapshot
pub fn rebuild_base() -> Result<(), Error> {
    // Make sure snapshot is not in use by another dsnap process
    if Path::new("/.snapshots/rootfs/snapshot-chr0").try_exists()? {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "Snapshot 0 appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s 0'."));
    } else {
        let snapshot = "0";
        match rebuild_prep(snapshot) {
            Ok(()) => {
                post_transactions(snapshot)?;
            }
            Err(e) => {
                let _ = dsnap_umounts_quiet(snapshot, "chr");
                chr_delete(snapshot)?;
                return Err(Error::new(
                    ErrorKind::Other,
                    format!("Rebuild failed and changes discarded: {}", e)));
            }
        }
    }
    Ok(())
}

// Prepare rebuild process
pub fn rebuild_prep(snapshot: &str) -> Result<(), Error> {
    //Profile configurations
    let cfile = format!("/.snapshots/etc/etc-{}/dsnap/profile", snapshot);
    let mut profconf = Ini::new_cs();
    profconf.set_comment_symbols(&['#']);
    profconf.set_multiline(true);
    // Load profile
    profconf.load(&cfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;

    // Create chroot directory
    let snapshot_chr = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);
    create_subvolume(&snapshot_chr)?;

    // Bootstrap snapshot
    bootstrap(snapshot)?;

    // Ensure the chroot directory is a mountpoint before package operations
    dsnap_mounts(snapshot, "chr")?;
    dsnap_mount_resolv(&snapshot_chr)?;

    // Copy old snapshot
    system_config(snapshot, &profconf)?;

    // File operations for snapshot-chr
    create_snapshot(&format!("/.snapshots/boot/boot-{}", snapshot),
                    &format!("/.snapshots/boot/boot-chr{}", snapshot),
                    false)?;
    create_snapshot(&format!("/.snapshots/etc/etc-{}", snapshot),
                    &format!("/.snapshots/etc/etc-chr{}", snapshot),
                    false)?;
    create_snapshot(&format!("/.snapshots/var/var-{}", snapshot),
                    &format!("/.snapshots/var/var-chr{}", snapshot),
                    false)?;
    remove_dir_content(&format!("/.snapshots/boot/boot-chr{}", snapshot))?;
        cp_reflink(format!("{}/boot/.", snapshot_chr),
               format!("/.snapshots/boot/boot-chr{}", snapshot))?;
    remove_dir_content(&format!("/.snapshots/etc/etc-chr{}", snapshot))?;
        cp_reflink(format!("{}/etc/.", snapshot_chr),
               format!("/.snapshots/etc/etc-chr{}", snapshot))?;
    remove_dir_content(&format!("/.snapshots/var/var-chr{}", snapshot))?;
        cp_reflink(format!("{}/var/.", snapshot_chr),
               format!("/.snapshots/var/var-chr{}", snapshot))?;

    Ok(())
}

// Refresh snapshot
pub fn refresh(snapshot: &str) -> Result<(), Error> {
    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot refresh as snapshot {} doesn't exist.", snapshot)));

        // Make sure snapshot is not in use by another dsnap process
    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                                      snapshot, snapshot)));

        // Make sure snapshot is not base snapshot
    } else if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported,
                              "Changing base snapshot is not allowed.".to_string()));
    }

    sync_time()?;
    prepare(snapshot)?;
    let excode = refresh_helper(snapshot);
    if excode.is_ok() {
        post_transactions(snapshot)?;
        println!("Snapshot {} refreshed successfully.", snapshot);
        Ok(())
    } else {
        chr_delete(snapshot)?;
        Err(Error::new(ErrorKind::Other,
                       "Refresh failed and changes discarded.".to_string()))
    }
}

// Remove directory contents
pub fn remove_dir_content(dir_path: &str) -> Result<(), Error> {
    // Specify the path to the directory to remove contents from
    let path = PathBuf::from(dir_path);

    // Iterate over the directory entries using the read_dir function
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();

        // Check if the entry is a file or a directory
        if path.is_file() {
            // If it's a file, remove it using the remove_file function
            std::fs::remove_file(path)?;
        } else if path.is_symlink() {
            // If it's a symlink, remove it using the remove_file function
            std::fs::remove_file(path)?;
        } else if path.is_dir() {
            // If it's a directory, recursively remove its contents using the remove_dir_all function
            std::fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

// Copy recursively with metadata preserved, using reflinks when supported,
// and make sure the copy actually succeeded: cp fails partially, so only its
// exit status tells whether every file made it to the destination.
pub fn cp_reflink(src: impl AsRef<str>, dst: impl AsRef<str>) -> Result<(), Error> {
    let src = src.as_ref();
    let dst = dst.as_ref();
    // Replace existing destination entries instead of following destination
    // symlinks. An absolute symlink in a snapshot tree (for example
    // /var/lib/dbus/machine-id -> /etc/machine-id) would otherwise make cp
    // write through to the live root filesystem.
    let output = Command::new("cp").args(["-a", "--reflink=auto", "--remove-destination"])
                                   .arg(src)
                                   .arg(dst)
                                   .output()?;
    if !output.status.success() {
        return Err(Error::new(ErrorKind::Other,
                              format!("Failed to copy {} to {}: {}",
                                      src, dst,
                                      String::from_utf8_lossy(&output.stderr).trim())));
    }
    Ok(())
}

// Copy recursively with metadata preserved and without clobbering existing
// files, using reflinks when supported, and make sure the copy succeeded.
pub fn cp_reflink_no_clobber(src: impl AsRef<str>, dst: impl AsRef<str>) -> Result<(), Error> {
    let src = src.as_ref();
    let dst = dst.as_ref();
    let output = Command::new("cp").args(["-a", "-n", "--reflink=auto"])
                                   .arg(src)
                                   .arg(dst)
                                   .output()?;
    if !output.status.success() {
        return Err(Error::new(ErrorKind::Other,
                              format!("Failed to copy {} to {}: {}",
                                      src, dst,
                                      String::from_utf8_lossy(&output.stderr).trim())));
    }
    Ok(())
}

// Write a one-shot unit into the new deployment so the old snapshot is
// removed after reboot instead of relying on rc.local.
const RESET_UNIT: &str = include_str!("../packaging/systemd/dsnap-reset.service");

fn schedule_reset_hook(deployment: &str, snapshot: &str) -> Result<(), Error> {
    // The deployed rootfs and its separate /etc subvolume both carry a copy of
    // /etc. systemd loads the unit graph from the rootfs copy before mounting
    // the /etc subvolume, so the hook must be installed in both places to run
    // on the next boot. ExecStopPost removes the marker and enablement from
    // both using DEPLOYMENT from the environment file.
    let etc_roots = [
        format!("/.snapshots/rootfs/snapshot-{}/etc", deployment),
        format!("/.snapshots/etc/etc-{}", deployment),
    ];
    for etc in &etc_roots {
        let dsnap = format!("{}/dsnap", etc);
        let systemd = format!("{}/systemd/system", etc);
        let wants = format!("{}/multi-user.target.wants", systemd);
        DirBuilder::new().recursive(true).create(&dsnap)?;
        DirBuilder::new().recursive(true).create(&wants)?;
        std::fs::write(format!("{}/reset", dsnap),
                        format!("SNAPSHOT={}\nDEPLOYMENT={}\n", snapshot, deployment))?;
        std::fs::write(format!("{}/dsnap-reset.service", systemd), RESET_UNIT)?;
        let link = format!("{}/dsnap-reset.service", wants);
        if let Err(err) = std::fs::remove_file(&link) {
            if err.kind() != ErrorKind::NotFound {
                return Err(err);
            }
        }
        symlink("/etc/systemd/system/dsnap-reset.service", &link)?;
    }
    Ok(())
}

// System reset
pub fn reset() -> Result<(), Error> {
    let current_snapshot = get_current_snapshot()?;
    let msg = "All snapshots will be permanently deleted and cannot be retrieved, are you absolutely certain you want to continue?";
    let reset_msg = "The system will restart automatically to complete the reset. Do you want to continue?";
    if yes_no(msg) && yes_no(reset_msg) {
        // Collect snapshots
        let tree = fstree()?;
        let snapshots = return_children(&tree, "root")?;

        // Prepare the base snapshot
        prepare("0")?;
        post_transactions("0")?;

        // Deploy the base snapshot and remove all the other snapshots
        if let Ok(deployed) = deploy("0", false, true) {
            // When already running from the base snapshot there is no deployed
            // snapshot left to remove after reboot, so do not leave a one-shot
            // service that would try (and fail) to delete snapshot 0.
            if current_snapshot != "0" {
                schedule_reset_hook(&deployed, &current_snapshot)?;
            }
            for snapshot in snapshots {
                // Delete snapshot if exist
                if Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()?
                && snapshot.to_string() != current_snapshot && snapshot.to_string() != "0" {
                    delete_node(&vec![snapshot.to_string()], true, true)?;
                }
            }
        } else {
            return Err(Error::new(ErrorKind::Other,
                                  "Failed to deploy base snapshot."));
        }
    } else {
        return Err(Error::new(ErrorKind::Interrupted,
                              "Aborted."));
    }
    Ok(())
}

// Rollback last booted deployment //REVIEW => display manager on debian is issue
pub fn rollback() -> Result<(), Error> {
    let tmp = "rollback";
    let i = clone_as_tree(&tmp, "Rollback")?;
    deploy(&i.to_string(), false, false)?;
    Ok(())
}

// Creates new tree from base file
pub fn snapshot_base_new(desc: &str) -> Result<i32, Error> {
    // Immutability toggle not used as base should always be immutable
    let i = find_new()?;
    create_snapshot("/.snapshots/boot/boot-0",
                    &format!("/.snapshots/boot/boot-{}", i),
                    true)?;
    create_snapshot("/.snapshots/etc/etc-0",
                    &format!("/.snapshots/etc/etc-{}", i),
                    true)?;
    create_snapshot("/.snapshots/var/var-0",
                    &format!("/.snapshots/var/var-{}", i),
                    true)?;
    create_snapshot("/.snapshots/rootfs/snapshot-0",
                    &format!("/.snapshots/rootfs/snapshot-{}", i),
                    true)?;

    // Import tree file
    let tree = fstree()?;

    // Add to root tree
    append_base_tree(&tree, i)?;
    // Save tree to fstree
    write_tree(&tree)?;
    // Write description
    if desc.is_empty() {
        write_desc(&i.to_string(), "clone of base.", true)?;
    } else {
        write_desc(&i.to_string(), desc, true)?;
    }
    Ok(i)
}

// configparser discards comments when it loads an INI file. Capture the
// comments from the file on disk and re-attach them to their section or key
// after the INI has been re-serialized, so profile edits never lose them.
fn restore_profile_comments(old: &str, new: &str) -> String {
    let mut before_section: HashMap<String, Vec<String>> = HashMap::new();
    let mut before_key: HashMap<(String, String), Vec<String>> = HashMap::new();
    let mut inline: HashMap<(String, String), String> = HashMap::new();
    let mut header: Vec<String> = Vec::new();
    let footer: Vec<String>;
    let mut pending: Vec<String> = Vec::new();
    let mut section = String::new();

    for raw in old.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('#') {
            pending.push(raw.to_string());
            continue;
        }
        if trimmed.is_empty() || raw.starts_with(char::is_whitespace) {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let header_text = trimmed.to_string();
            if section.is_empty() {
                header.append(&mut pending);
            } else {
                before_section.insert(header_text.clone(), std::mem::take(&mut pending));
            }
            section = header_text[1..header_text.len() - 1].to_string();
            continue;
        }
        let (code, comment) = match trimmed.find('#') {
            Some(i) => (trimmed[..i].trim_end(), Some(trimmed[i..].to_string())),
            None => (trimmed, None),
        };
        let key = code.split_once('=').map(|p| p.0).unwrap_or(code).trim().to_string();
        let anchor = (section.clone(), key);
        if let Some(c) = comment {
            inline.insert(anchor.clone(), c);
        }
        before_key.insert(anchor, std::mem::take(&mut pending));
    }
    footer = pending;

    // Comments attached to a key that was removed are kept under its section.
    let mut new_section = String::new();
    let mut new_keys: Vec<(String, String)> = Vec::new();
    for raw in new.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            new_section = trimmed[1..trimmed.len() - 1].to_string();
        } else if !trimmed.is_empty() && !raw.starts_with(char::is_whitespace) {
            let key = trimmed.split_once('=').map(|p| p.0).unwrap_or(trimmed).trim().to_string();
            new_keys.push((new_section.clone(), key));
        }
    }
    let mut orphans: HashMap<String, Vec<String>> = HashMap::new();
    for ((sec, key), comments) in &before_key {
        if !new_keys.contains(&(sec.clone(), key.clone())) && !comments.is_empty() {
            orphans.entry(sec.clone()).or_default().extend(comments.iter().cloned());
        }
    }

    let mut out: Vec<String> = Vec::new();
    out.extend(header);
    let mut sec = String::new();
    for raw in new.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Some(cs) = before_section.get(trimmed) {
                out.extend(cs.iter().cloned());
            }
            let name = trimmed[1..trimmed.len() - 1].to_string();
            if let Some(cs) = orphans.remove(&name) {
                out.extend(cs);
            }
            sec = name;
            out.push(raw.to_string());
            continue;
        }
        if trimmed.is_empty() || raw.starts_with(char::is_whitespace) {
            out.push(raw.to_string());
            continue;
        }
        let key = trimmed.split_once('=').map(|p| p.0).unwrap_or(trimmed).trim().to_string();
        let anchor = (sec.clone(), key);
        if let Some(cs) = before_key.get(&anchor) {
            out.extend(cs.iter().cloned());
        }
        if let Some(c) = inline.get(&anchor) {
            out.push(format!("{} {}", raw.trim_end(), c));
        } else {
            out.push(raw.to_string());
        }
    }
    out.extend(footer);
    let mut result = out.join("\n");
    result.push('\n');
    result
}

// Drop-in replacement for Ini::pretty_write() that keeps user comments.
pub fn profile_write(cfile: &str, profconf: &Ini, write_options: &WriteOptions) -> Result<(), Error> {
    let old = read_to_string(cfile).unwrap_or_default();
    let new = profconf.pretty_writes(write_options);
    std::fs::write(cfile, restore_profile_comments(&old, &new))
}

// Edit per-snapshot configuration
pub fn snapshot_config_edit(snapshot: &str) -> Result<(), Error> {
    // Make sure snapshot exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot edit configuration as snapshot {} doesn't exist.", snapshot)));
    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        // Make sure snapshot is not in use by another dsnap process
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.", snapshot, snapshot)));

    } else if snapshot == "0" {
        // Make sure is not base snapshot
        return Err(Error::new(ErrorKind::Unsupported,
                              "Changing base snapshot is not allowed.".to_string()));

    } else {
        // Edit dsnap config
        prepare(snapshot)?;
        let path = format!("/.snapshots/rootfs/snapshot-chr{}/etc/dsnap/dsnap.conf", snapshot);
        let run = (|| -> Result<(), Error> {
            // edit-config keeps the strict rule: only an absolute trusted editor path.
            run_editor(&path, false)?;

            // Reject aur::True before committing when paru cannot run in the
            // target snapshot.
            #[cfg(feature = "pacman")]
            {
                SnapshotConfig::load_path(&path)
                    .and_then(|config| {
                        if config.aur {
                            ensure_aur_usable(snapshot)
                        } else {
                            Ok(())
                        }
                    })?;
            }

            // Commit the edit to etc-N and clean up the chroot, otherwise the
            // edit is silently discarded by the next prepare()
            post_transactions(snapshot)?;
            Ok(())
        })();
        if let Err(err) = run {
            let teardown = hollow_teardown(snapshot);
            let cleanup = chr_delete(snapshot);
            teardown?;
            cleanup?;
            return Err(err);
        }
    }
    Ok(())
}

// Typed view of /etc/dsnap/dsnap.conf.
//
// On-disk format is unchanged: `key::value` lines, `,`/`::`-separated path
// lists, and `#` comments. This replaces the repeated split loops in callers.
#[derive(Debug, Clone)]
pub struct SnapshotConfig {
    pub aur: bool,
    pub mutable_dirs: Vec<String>,
    pub mutable_dirs_shared: Vec<String>,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            aur: false,
            mutable_dirs: Vec::new(),
            mutable_dirs_shared: vec!["var".to_string()],
        }
    }
}

impl SnapshotConfig {
    fn parse_dirs(value: &str) -> Vec<String> {
        value.split(',')
             .flat_map(|item| item.split("::"))
             .map(str::trim)
             .filter(|part| !part.is_empty())
             .map(String::from)
             .collect()
    }

    fn load_path(path: &str) -> Result<Self, Error> {
        let mut config = Self::default();
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(config),
            Err(e) => return Err(e),
        };

        for line in BufReader::new(file).lines() {
            let mut line = line?;
            let line = comment_after_hash(&mut line).trim();
            let Some((key, value)) = line.split_once("::") else { continue; };
            let key = key.trim();
            let mut value = value.trim_end().to_string();
            let value = comment_after_hash(&mut value).trim().to_string();

            match key {
                "aur" => {
                    config.aur = match value.to_ascii_lowercase().as_str() {
                        "false" => false,
                        "true" => true,
                        other => return Err(Error::new(ErrorKind::InvalidData,
                            format!("Invalid aur value '{}' in {}", other, path))),
                    };
                }
                "mutable_dirs" => config.mutable_dirs = Self::parse_dirs(&value),
                "mutable_dirs_shared" => config.mutable_dirs_shared = Self::parse_dirs(&value),
                unknown => eprintln!("Ignoring unknown dsnap config key '{}' in {}", unknown, path),
            }
        }
        Ok(config)
    }

    pub fn load(snapshot: &str) -> Result<Self, Error> {
        let path = format!("/.snapshots/etc/etc-{}/dsnap/dsnap.conf", snapshot);
        Self::load_path(&path)
    }
}

pub fn snapshot_config(snapshot: &str) -> Result<SnapshotConfig, Error> {
    SnapshotConfig::load(snapshot)
}

// Get per-snapshot configuration options
pub fn snapshot_config_get(snapshot: &str) -> HashMap<String, String> {
    // Compatibility wrapper for callers not yet migrated.
    let config = snapshot_config(snapshot).unwrap_or_else(|e| {
        eprintln!("Failed to read snapshot {} configuration: {}", snapshot, e);
        SnapshotConfig::default()
    });
    let mut options = HashMap::new();
    #[cfg(feature = "pacman")]
    options.insert(String::from("aur"),
                   String::from(if config.aur { "True" } else { "False" }));
    options.insert(String::from("mutable_dirs"), config.mutable_dirs.join(","));
    options.insert(String::from("mutable_dirs_shared"), config.mutable_dirs_shared.join(","));
    options
}

// Show diff of packages between 2 snapshots
pub fn snapshot_diff(snapshot1: &str, snapshot2: &str) -> Result<(), Error> {
    // Make sure snapshot one does exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot1)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Snapshot {} not found.", snapshot1)));

        // Make sure snapshot two does exist
        } else if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot2)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Snapshot {} not found.", snapshot2)));

    } else {
        let snap1_pkgs = pkg_list(snapshot1, "chr")?;
        let snap2_pkgs = pkg_list(snapshot2, "chr")?;

        // Collect the missing packages names
        let mut missing_pkgs: Vec<String> = Vec::new();
        for pkg in &snap1_pkgs {
            if !snap2_pkgs.contains(&pkg) {
                missing_pkgs.push(format!("{} only in snapshot {}", pkg.to_string(),snapshot1));
            }
        }
        for pkg in &snap2_pkgs {
            if !snap1_pkgs.contains(&pkg) {
                missing_pkgs.push(format!("{} only in snapshot {}", pkg.to_string(),snapshot2));
            }
        }

        // Print the missing packages names
        if !missing_pkgs.is_empty() {
            missing_pkgs.sort();
            for name in missing_pkgs {
                println!("{}", name);
            }
        }

    }
    Ok(())
}

// Edit per-snapshot profile
pub fn snapshot_profile_edit(snapshot: &str) -> Result<(), Error> {
    // Make sure snapshot exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot edit profile as snapshot {} doesn't exist.", snapshot)));
    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        // Make sure snapshot is not in use by another dsnap process
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.", snapshot, snapshot)));

    } else if snapshot == "0" {
        // Make sure is not base snapshot
        return Err(Error::new(ErrorKind::Unsupported,
                              "Changing base snapshot is not allowed.".to_string()));

    } else {
        // Edit profile
        prepare(snapshot)?;

        // Launch editor
        run_editor(&format!("/.snapshots/rootfs/snapshot-chr{}/etc/dsnap/profile",
                            snapshot), true)?;

        if check_profile(snapshot).is_err() {
            chr_delete(snapshot)?;
            return Err(Error::new(ErrorKind::Other,
                                  "Failed to apply changes."));
        }

        // Commit the edit and clean up the chroot, otherwise the edit is
        // silently discarded by the next prepare()
        post_transactions(snapshot)?;
    }
    Ok(())
}

// Remove temporary chroot for specified snapshot only
// This unlocks the snapshot for use by other functions
pub fn snapshot_unlock(snapshot: &str) -> Result<(), Error> {
    let print_path = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);
    let path = Path::new(&print_path);
    if path.try_exists()? {
        // Make sure snapshot is not mounted
        if !is_mounted(path)? {
            let path_vec = vec!["boot", "etc", "var"];
            for path in path_vec {
                if Path::new(&format!("/.snapshots/{}/{}-chr{}", path,path,snapshot)).try_exists()? {
                    delete_subvolume(&format!("/.snapshots/{}/{}-chr{}", path,path,snapshot))?;
                }
            }
            // Try to remove directory contents if delete subvolume failed
            if delete_subvolume(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).is_err() {
                remove_dir_content(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot))?;
                delete_subvolume(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot))?;
            }
        } else {
            umount2(Path::new(path),
                    MntFlags::MNT_DETACH)?;
            let path_vec = vec!["boot", "etc", "var"];
            for path in path_vec {
                if Path::new(&format!("/.snapshots/{}/{}-chr{}", path,path,snapshot)).try_exists()? {
                    delete_subvolume(&format!("/.snapshots/{}/{}-chr{}", path,path,snapshot))?;
                }
            }
            // Try to remove directory contents if delete subvolume failed
            if delete_subvolume(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).is_err() {
                remove_dir_content(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot))?;
                delete_subvolume(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot))?;
            }
        }
    }
    Ok(())
}

// Fetch the response headers of a HEAD request using normal TLS verification.
fn fetch_date_headers(url: &str) -> Result<String, Error> {
    let mut easy = Easy::new();
    easy.url(url)?;

    easy.http_version(HttpVersion::V2)?;
    // Let curl negotiate TLS 1.2/1.3 instead of forcing 1.3 only
    easy.nobody(true)?;
    easy.connect_timeout(Duration::from_secs(10))?;
    easy.timeout(Duration::from_secs(20))?;

    let mut headers = List::new();
    headers.append("Accept: */*")?;
    easy.http_headers(headers)?;

    let mut response_headers = Vec::new();
    {
        let mut transfer = easy.transfer();
        // Collect headers only, the body is not downloaded (nobody = true)
        transfer.header_function(|header| {
            response_headers.extend_from_slice(header);
            true
        })?;
        transfer.perform()?;
    }

    Ok(String::from_utf8_lossy(&response_headers).into_owned())
}

// Parse an HTTP Date header without changing the system clock.
fn parse_date_header(response_headers: &str) -> Result<NaiveDateTime, Error> {
    let date_header = response_headers
        .lines()
        .find(|line| line.to_lowercase().starts_with("date:"))
        .ok_or_else(|| Error::new(ErrorKind::Other, "Date header not found."))?;

    // HTTP date headers look like "date: Tue, 17 Nov 2026 13:07:43 GMT"
    // and are always in GMT (RFC 7231).
    let date_str: Vec<&str> = date_header.split_whitespace().collect();
    if date_str.len() < 6 {
        return Err(Error::new(ErrorKind::Other, "Malformed date header."));
    }
    let value = date_str[2..6].join(" ");
    NaiveDateTime::parse_from_str(&value, "%d %b %Y %H:%M:%S")
        .map_err(|e| Error::new(ErrorKind::InvalidData, format!("Invalid date header: {}", e)))
}

// Set the system clock from a time value that has already been authenticated.
fn set_system_time(date: NaiveDateTime) -> Result<(), Error> {
    let ts = libc::timespec {
        tv_sec: date.and_utc().timestamp() as libc::time_t,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
        return Err(Error::new(ErrorKind::Other,
                              format!("Failed to set time: {}", Error::last_os_error())));
    }
    Ok(())
}

// Try a small set of HTTPS endpoints. TLS verification stays enabled. A
// single endpoint cannot set the clock; at least two must agree so one bad
// or compromised response cannot establish trusted time.
const TIME_SYNC_URLS: [&str; 3] = [
    "https://www.google.com",
    "https://www.cloudflare.com",
    "https://www.microsoft.com",
];
const MAX_TIME_SOURCE_SKEW_SECS: i64 = 10;
const LOCAL_TIME_SYNC_ENV: &str = "DSNAP_ALLOW_UNAUTHENTICATED_TIME_SYNC";

fn fetch_verified_time(url: &str) -> Result<NaiveDateTime, Error> {
    let headers = fetch_date_headers(url)?;
    parse_date_header(&headers)
}

fn verified_https_time() -> Result<NaiveDateTime, Error> {
    let mut dates = Vec::new();
    let mut last_err = None;
    for url in TIME_SYNC_URLS {
        match fetch_verified_time(url) {
            Ok(date) => dates.push((url, date)),
            Err(e) => {
                eprintln!("Time sync from {} failed: {}", url, e);
                last_err = Some(e);
            }
        }
    }

    if dates.len() < 2 {
        let detail = last_err.map(|e| e.to_string())
                             .unwrap_or_else(|| "no HTTPS time source responded".to_string());
        return Err(Error::new(ErrorKind::Other,
                              format!("Trusted time requires at least two verified HTTPS sources; got {}. {}",
                                      dates.len(), detail)));
    }

    // Accept the smallest agreeing cluster. One outlier is tolerated as long
    // as two verified sources agree within the allowed skew.
    let mut ordered = dates.clone();
    ordered.sort_by_key(|(_, date)| *date);
    let mut start = 0;
    for end in 0..ordered.len() {
        while ordered[end].1.signed_duration_since(ordered[start].1).num_seconds()
              > MAX_TIME_SOURCE_SKEW_SECS {
            start += 1;
        }
        if end - start + 1 >= 2 {
            return Ok(ordered[start].1);
        }
    }

    let (first_url, first_date) = ordered.first().unwrap();
    let (last_url, last_date) = ordered.last().unwrap();
    let skew = last_date.signed_duration_since(*first_date).num_seconds();
    audit_log("time-sync", &[("result", "source-disagreement"),
                             ("source", first_url),
                             ("other", last_url)]);
    Err(Error::new(ErrorKind::InvalidData,
                   format!("No two verified time sources agree; range is {} seconds.", skew)))
}

fn sync_time_from_https() -> Result<(), Error> {
    let date = verified_https_time()?;
    set_system_time(date)?;
    audit_log("time-sync", &[("result", "verified-https")]);
    Ok(())
}

// Local helpers are not authoritative: chronyc, ntpdate and hwclock may be
// backed by unauthenticated NTP or stale hardware state. They only run when
// the administrator explicitly accepts that bootstrap risk.
fn local_time_sync_enabled() -> bool {
    match std::env::var(LOCAL_TIME_SYNC_ENV) {
        Ok(value) => matches!(value.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"),
        Err(_) => false,
    }
}

fn sync_time_locally() -> bool {
    let helpers: [(&str, &[&str]); 3] = [
        ("chronyc", &["makestep"]),
        ("ntpdate", &["-b", "pool.ntp.org"]),
        ("hwclock", &["-s"]),
    ];
    for (program, args) in helpers {
        audit_log("time-sync-local-helper", &[("program", program), ("result", "attempt")]);
        match Command::new(program).args(args).status() {
            Ok(status) if status.success() => {
                audit_log("time-sync-local-helper", &[("program", program), ("result", "success")]);
                return true;
            }
            Ok(_) => {
                audit_log("time-sync-local-helper", &[("program", program), ("result", "failed")]);
            }
            Err(e) => {
                audit_log("time-sync-local-helper", &[("program", program), ("result", "error")]);
                eprintln!("Local time helper {} failed: {}", program, e);
            }
        }
    }
    false
}

// Sync time without disabling TLS verification. Trusted time comes only from
// at least two agreeing verified HTTPS sources. Unauthenticated local helpers
// are disabled unless explicitly opted in, and even then must be confirmed by
// verified HTTPS before this function succeeds.
pub fn sync_time() -> Result<(), Error> {
    if sync_time_from_https().is_ok() {
        return Ok(());
    }

    if !local_time_sync_enabled() {
        audit_log("time-sync", &[("result", "failed-closed")]);
        return Err(Error::new(ErrorKind::PermissionDenied,
                              format!("Unable to establish trusted time from at least two verified HTTPS sources. Local clock helpers are unauthenticated and disabled. Set the clock manually, or set {}=1 to accept them as a bootstrap, then retry.",
                                      LOCAL_TIME_SYNC_ENV)));
    }

    eprintln!("warning: using unauthenticated local time helpers; trusted time still requires at least two verified HTTPS sources.");
    if sync_time_locally() && sync_time_from_https().is_ok() {
        return Ok(());
    }

    audit_log("time-sync", &[("result", "failed-after-local-helper")]);
    Err(Error::new(ErrorKind::Other,
                   "Unable to establish trusted time from at least two verified HTTPS sources, even after local helpers. Set the clock manually and retry."))
}

// Clear all temporary snapshots
pub fn temp_snapshots_clear() -> Result<(), Error> {
    // Collect snapshot paths
    let mut snapshots: Vec<PathBuf> = Vec::new();
    for dir in ["/.snapshots/boot", "/.snapshots/etc", "/.snapshots/var", "/.snapshots/rootfs"] {
        match read_dir(dir) {
            Ok(entries) => {
                for entry in entries {
                    snapshots.push(entry?.path());
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    // Clear temp if exist
    for snapshot in snapshots {
        let s = snapshot.to_string_lossy();
        let is_temp = s.contains("snapshot-chr")
            || s.contains("var-chr")
            || s.contains("etc-chr")
            || s.contains("boot-chr");
        if !is_temp {
            continue;
        }
        if !is_mounted(&snapshot)? {
            delete_subvolume(&s)?;
        } else {
            eprintln!("{} is busy.", s);
        }
    }
    Ok(())
}

// Clean tmp dirs
pub fn tmp_delete(secondary: bool) -> Result<(), Error> {
    // Get tmp
    let tmp = get_tmp();
    let tmp = get_aux_tmp(tmp, secondary);

    // Clean tmp
    if Path::new(&format!("/.snapshots/rootfs/snapshot-{}", tmp)).try_exists()? {
        delete_subvolume(&format!("/.snapshots/boot/boot-{}", tmp))?;
        delete_subvolume(&format!("/.snapshots/etc/etc-{}", tmp))?;
        delete_subvolume(&format!("/.snapshots/var/var-{}", tmp))?;
        delete_subvolume(&format!("/.snapshots/rootfs/snapshot-{}", tmp))?;
    }
    Ok(())
}

// Recursively install package in tree
pub fn tree_install(treename: &str, pkgs: &Vec<String>, profiles: &Vec<String>, force: bool
                    ,user_profiles: &Vec<String>, noconfirm: bool, secondary: bool,
                    allow_unverified: bool) -> Result<(), Error> {
    // Make sure treename exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", treename)).try_exists()? {
        eprintln!("Cannot remove as tree {} doesn't exist.", treename);

    } else {
        // Import tree value
        let tree = fstree()?;
        // Install packages
        if !pkgs.is_empty() {
            for pkg in pkgs {
                install(treename, &vec![pkg.to_string()], noconfirm)?;
                let order = recurse_tree(&tree, treename)?;
                for branch in order {
                    if branch != treename {
                        println!("{}, {}", treename,branch);
                        install(&branch, &vec![pkg.to_string()], noconfirm)?;
                    }
                }
            }
        } else if !profiles.is_empty() {
            // Install profiles
            for profile in profiles {
                let user_profile = "";
                if install_profile(treename, &profile, force, secondary, &user_profile, noconfirm, allow_unverified).is_ok() {
                    post_transactions(treename)?;
                } else {
                    chr_delete(treename)?;
                    return Err(Error::new(ErrorKind::Other,
                                          format!("Failed to install and changes discarded.")));
                }
                let order = recurse_tree(&tree, treename)?;
                for branch in order {
                    if branch != treename {
                        println!("{}, {}", treename,branch);
                        if install_profile(&branch, &profile, force, secondary, &user_profile, noconfirm, allow_unverified).is_ok() {
                            post_transactions(&branch)?;
                        } else {
                            chr_delete(&branch)?;
                            return Err(Error::new(ErrorKind::Other,
                                                  format!("Failed to install and changes discarded.")));
                        }
                    }
                }
            }
        } else if !user_profiles.is_empty() {
            // Install profiles
            for user_profile in user_profiles {
                let profile = "";
                if install_profile(treename, &profile, force, secondary, &user_profile, noconfirm, allow_unverified).is_ok() {
                    post_transactions(treename)?;
                } else {
                    chr_delete(treename)?;
                    return Err(Error::new(ErrorKind::Other,
                                          format!("Failed to install and changes discarded.")));
                }
                let order = recurse_tree(&tree, treename)?;
                for branch in order {
                    if branch != treename {
                        println!("{}, {}", treename,branch);
                        if install_profile(&branch, &profile, force, secondary, &user_profile, noconfirm, allow_unverified).is_ok() {
                            post_transactions(&branch)?;
                        } else {
                            chr_delete(&branch)?;
                            return Err(Error::new(ErrorKind::Other,
                                                  format!("Failed to install and changes discarded.")));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

// Recursively remove package in tree
pub fn tree_remove(treename: &str, pkgs: &Vec<String>, profiles: &Vec<String>, user_profiles: &Vec<String>,
                   noconfirm: bool, allow_unverified: bool) -> Result<(), Error> {
    // Make sure treename exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", treename)).try_exists()? {
        eprintln!("Cannot remove as tree {} doesn't exist.", treename);

    } else {
        // Import tree value
        let tree = fstree()?;
        // Remove packages
        if !pkgs.is_empty() {
            for pkg in pkgs {
                uninstall(treename, &vec![pkg.to_string()], noconfirm)?;
                let order = recurse_tree(&tree, treename)?;
                for branch in order {
                    if branch != treename {
                        println!("{}, {}", treename,branch);
                        uninstall(&branch, &vec![pkg.to_string()], noconfirm)?;
                    }
                }
            }
        } else if !profiles.is_empty() {
            // Remove profiles
            for profile in profiles {
                let user_profile = "";
                if uninstall_profile(treename, &profile, &user_profile, noconfirm, allow_unverified).is_ok() {
                    post_transactions(treename)?;
                } else {
                    chr_delete(treename)?;
                    return Err(Error::new(ErrorKind::Other,
                                          format!("Failed to remove and changes discarded.")));
                }
                let order = recurse_tree(&tree, treename)?;
                for branch in order {
                    if branch != treename {
                        println!("{}, {}", treename,branch);
                        if uninstall_profile(&branch, &profile, &user_profile, noconfirm, allow_unverified).is_ok() {
                            post_transactions(&branch)?;
                        } else {
                            chr_delete(&branch)?;
                            return Err(Error::new(ErrorKind::Other,
                                                  format!("Failed to remove and changes discarded.")));
                        }
                    }
                }
            }
        } else if !user_profiles.is_empty() {
            // Remove profiles
            for user_profile in user_profiles {
                let profile = "";
                if uninstall_profile(treename, &profile, &user_profile, noconfirm, allow_unverified).is_ok() {
                    post_transactions(treename)?;
                } else {
                    chr_delete(treename)?;
                    return Err(Error::new(ErrorKind::Other,
                                          format!("Failed to remove and changes discarded.")));
                }
                let order = recurse_tree(&tree, treename)?;
                for branch in order {
                    if branch != treename {
                        println!("{}, {}", treename,branch);
                        if uninstall_profile(&branch, &profile, &user_profile, noconfirm, allow_unverified).is_ok() {
                            post_transactions(&branch)?;
                        } else {
                            chr_delete(&branch)?;
                            return Err(Error::new(ErrorKind::Other,
                                                  format!("Failed to remove and changes discarded.")));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

// Recursively run a command in tree
pub fn tree_run(treename: &str, cmd: &str) -> Result<(), Error> {
    // Make sure treename exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", treename)).try_exists()? {
                return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot update as tree {} doesn't exist.", treename)));

    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", treename)).try_exists()? {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}.",
                                      treename,treename)));
    } else {
        // Run command
        prepare(treename)?;
        chroot_exec(&format!("/.snapshots/rootfs/snapshot-chr{}", treename), cmd)?;
        post_transactions(treename)?;

        // Import tree file
        let tree = fstree()?;

        let order = recurse_tree(&tree, treename)?;
        for branch in order {
            if branch != treename {
                println!("{}, {}", treename,branch);
                if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", branch)).try_exists()? {
                    return Err(Error::new(ErrorKind::Unsupported,
                                          format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}.",
                                                  branch,branch)));
                } else {
                    prepare(&branch)?;
                    chroot_exec(&format!("/.snapshots/rootfs/snapshot-chr{}", branch), cmd)?;
                    post_transactions(&branch)?;
                }
            }
        }
    }
    Ok(())
}

// Calls print function
pub fn tree_show() -> Result<(), Error> {
    // Import tree file
    let tree = fstree().map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    tree_print(&tree)
}

// Sync tree and all its snapshots
pub fn tree_sync(treename: &str, live: bool) -> Result<(), Error> {
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", treename)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot sync as tree {} doesn't exist.", treename)));

    // Make sure snapshot is not in use by another dsnap process
    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", treename)).try_exists()? {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}.",
                                      treename,treename)));
    } else {
        // Syncing tree automatically updates it
        if tree_upgrade(treename).is_err() {
            return Err(Error::new(ErrorKind::Other,
                                  format!("Failed to upgrade tree {}.", treename)));
        }

        // Import tree file
        let tree = fstree()?;

        let order = recurse_tree(&tree, treename)?;
        for branch in order {
            if branch != treename {
                println!("{}, {}", treename,branch);
                if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", branch)).try_exists()? {
                    return Err(Error::new(ErrorKind::Unsupported,
                                          format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}.",
                                                  branch,branch)));
                } else {
                    prepare(&branch)?;
                    // Pre-sync
                    if let Err(e) = tree_sync_helper(treename, &branch, "chr") {
                        let _ = dsnap_umounts_quiet(&branch, "chr");
                        let _ = chr_delete(&branch);
                        return Err(e);
                    }
                    // Live sync
                    if live && branch == get_current_snapshot()? {
                        // Post-sync
                        if let Err(e) = tree_sync_helper(&branch, &get_tmp(), "") {
                            let _ = dsnap_umounts_quiet(&branch, "chr");
                            let _ = chr_delete(&branch);
                            return Err(e);
                        }
                    }
                    // Moved here from the line immediately after first sync_tree_helper
                    post_transactions(&branch)?;
                }
            }
        }
    }
    Ok(())
}

// Recursively run an update in tree
pub fn tree_upgrade(treename: &str) -> Result<(), Error> {
    // Make sure treename exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", treename)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot update as tree {} doesn't exist.", treename)));

        // Make sure snapshot is not in use by another dsnap process
        } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", treename)).try_exists()? {
        return Err(
            Error::new(ErrorKind::Unsupported,
                       format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                               treename,treename)));

    } else {
        // Run update
        if auto_upgrade(treename).is_err() {
            return Err(Error::new(ErrorKind::Other,
                                  format!("Failed to auto upgrade tree {}.", treename)));
        };

        // Import tree file
        let tree = fstree()?;

        let order = recurse_tree(&tree, treename)?;

        // Auto upgrade braches in sync_tree
        for branch in order {
            if branch != treename {
                println!("{}, {}", treename,branch);
                // Make sure snapshot is not in use by another dsnap process
                if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", branch)).try_exists()? {
                    return Err(
                        Error::new(ErrorKind::Unsupported,
                                   format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                                           branch,branch)));
                }
                // Run update
                if auto_upgrade(&branch).is_err() {
                    return Err(Error::new(ErrorKind::Other,
                                          format!("Failed to auto upgrade tree {}.",  branch)));
                }
            }
        }
    }
    Ok(())
}

// Uninstall package(s)
pub fn uninstall(snapshot: &str, pkgs: &Vec<String>, noconfirm: bool) -> Result<(), Error> {
    validate_package_specs(pkgs)?;
    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot remove as snapshot {} doesn't exist.", snapshot)));

        // Make sure snapshot is not in use by another dsnap process
        } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(
            Error::new(ErrorKind::Unsupported,
                       format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                               snapshot,snapshot)));

        // Make sure snapshot is not base snapshot
        } else if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Changing base snapshot is not allowed.")));

    } else {
        // Uninstall package
        prepare(snapshot)?;
        if let Err(e) = uninstall_package_helper(snapshot, &pkgs, noconfirm) {
            let _ = chr_delete(snapshot);
            return Err(Error::new(ErrorKind::Interrupted,
                                  format!("Remove failed and changes discarded: {}", e)));
        }
        if let Err(e) = post_transactions(snapshot) {
            let _ = chr_delete(snapshot);
            return Err(Error::new(ErrorKind::Other,
                                  format!("Remove failed and changes discarded: {}", e)));
        }
        println!("Package(s) {pkgs:?} removed from snapshot {} successfully.", snapshot);
    }
    Ok(())
}

// Uninstall live
pub fn uninstall_live(pkgs: &Vec<String>, noconfirm: bool) -> Result<(), Error> {
    let tmp = get_tmp();
    dsnap_mounts(&tmp, "").map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    let run = uninstall_package_helper_live(&tmp, &pkgs, noconfirm);
    // Umount even when the uninstall failed, otherwise the mounts leak
    if let Err(e) = dsnap_umounts(&tmp, "") {
        if run.is_ok() {
            return Err(Error::new(ErrorKind::Other, e.to_string()));
        }
        eprintln!("Failed to unmount live snapshot {}: {}", tmp, e);
    }
    run
}

// Uninstall a profile from a text file
fn uninstall_profile(snapshot: &str, profile: &str, user_profile: &str, noconfirm: bool,
                     allow_unverified: bool) -> Result<(), Error> {
    validate_profile_name(profile)?;
    validate_user_profile(user_profile)?;
    // Get some values
    let distro = detect::distro_id();
    let dist_name = if distro.contains("_ashos") {
        distro.replace("_ashos", "")
    } else {
        distro
    };
    let cfile = format!("/usr/share/dsnap/profiles/{}/{}", profile,dist_name);

    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot uninstall as snapshot {} doesn't exist.", snapshot)));

        // Make sure snapshot is not in use by another dsnap process
        } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        return Err(
            Error::new(ErrorKind::Unsupported,
                       format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                               snapshot,snapshot)));

        // Make sure snapshot is not base snapshot
        } else if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Changing base snapshot is not allowed.")));
    } else {
        // Uninstall profile
        // Prepare
        prepare(snapshot)?;
        let run = (|| -> Result<(), Error> {
        // Profile configurations
        let mut profconf = Ini::new_cs();
        profconf.set_comment_symbols(&['#']);
        profconf.set_multiline(true);
        // Load profile if exist
        if Path::new(&cfile).is_file() && user_profile.is_empty() {
            profconf.load(&cfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        } else if !user_profile.is_empty() {
            profconf = load_user_profile(user_profile, allow_unverified)?;
        }

        // Read commands section in configuration file
        if profconf.sections().contains(&"uninstall-commands".to_string()) {
            let section = profconf.get_map_ref().get("uninstall-commands")
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing uninstall-commands section."))?;
            for cmd in section.keys() {
                if !cmd.trim().is_empty() {
                    chroot_exec(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot), cmd)?;
                }
            }
        }

        // Read packages section in configuration file
        if profconf.sections().contains(&"profile-packages".to_string()) {
            let section = profconf.get_map_ref().get("profile-packages")
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing profile-packages section."))?;
            let mut pkgs: Vec<String> = section.keys().cloned().collect();
            pkgs.retain(|p| !p.trim().is_empty());
            // Uninstall package(s)
            uninstall_package_helper(snapshot, &pkgs, noconfirm)?;
        }

        // Ignore empty file
        if !profconf.sections().contains(&"profile-packages".to_string()) &&
            !profconf.sections().contains(&"uninstall-commands".to_string())
        {
            return Err(Error::new(ErrorKind::InvalidInput,
                                  "The profile is empty or invalid.".to_string()));
        }
        Ok(())
        })();
        if run.is_err() {
            let _ = chr_delete(snapshot);
        }
        run
    }
}

// Uninstall profile in live snapshot
fn uninstall_profile_live(_snapshot: &str,profile: &str, user_profile: &str, noconfirm: bool,
                          allow_unverified: bool) -> Result<(), Error> {
    validate_profile_name(profile)?;
    validate_user_profile(user_profile)?;
    // Get some values
    let distro = detect::distro_id();
    let dist_name = if distro.contains("_ashos") {
        distro.replace("_ashos", "")
    } else {
        distro
    };
    let cfile = format!("/usr/share/dsnap/profiles/{}/{}", profile,dist_name);
    let tmp = get_tmp();

    // Prepare
    dsnap_mounts(&tmp, "").map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    let run = (|| -> Result<(), Error> {

    // Profile configurations
    let mut profconf = Ini::new_cs();
    profconf.set_comment_symbols(&['#']);
    profconf.set_multiline(true);

    // Load profile if exist
    if Path::new(&cfile).is_file() && user_profile.is_empty() {
        profconf.load(&cfile).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
    } else if !user_profile.is_empty() {
        profconf = load_user_profile(user_profile, allow_unverified)?;
    }

    // Read packages section in configuration file
    if profconf.sections().contains(&"profile-packages".to_string()) {
        let section = profconf.get_map_ref().get("profile-packages")
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing profile-packages section."))?;
        let mut pkgs: Vec<String> = section.keys().cloned().collect();
        pkgs.retain(|p| !p.trim().is_empty());
        // Uninstall package(s)
        uninstall_package_helper_live(&tmp, &pkgs, noconfirm)?;
    }

    // Read commands section in configuration file
    if profconf.sections().contains(&"uninstall-commands".to_string()) {
        let section = profconf.get_map_ref().get("uninstall-commands")
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid profile: missing uninstall-commands section."))?;
        for cmd in section.keys() {
            if !cmd.trim().is_empty() {
                chroot_exec(&format!("/.snapshots/rootfs/snapshot-{}", tmp), cmd)?;
            }
        }
    }

    // Ignore empty file
    if !profconf.sections().contains(&"profile-packages".to_string()) &&
        !profconf.sections().contains(&"uninstall-commands".to_string())
    {
        return Err(Error::new(ErrorKind::InvalidInput,
                              "The profile is empty or invalid.".to_string()));
    }
    Ok(())
    })();

    // Umount tmp: the mounts must be released even when the uninstall
    // failed partway
    if let Err(e) = dsnap_umounts(&tmp, "") {
        if run.is_ok() {
            return Err(Error::new(ErrorKind::Other, e.to_string()));
        }
        eprintln!("Failed to unmount live snapshot {}: {}", tmp, e);
    }

    run
}

// Triage functions for argparse method
pub fn uninstall_triage(snapshot: &str, live: bool, pkgs: Vec<String>, profile: &str,
                        user_profile: &str, noconfirm: bool, allow_unverified: bool) -> Result<(), Error> {
    validate_package_specs(&pkgs)?;
    validate_profile_name(profile)?;
    validate_user_profile(user_profile)?;
    // Switch between profile and user_profile
    let p = if user_profile.is_empty() {
        profile
    } else {
        user_profile
    };

    if !live {
        // Uninstall profile
        if !profile.is_empty() {
            uninstall_profile(snapshot, profile, user_profile, noconfirm, allow_unverified)?;
            if post_transactions(snapshot).is_ok() {
                println!("Profile {} removed from snapshot {} successfully.", p, snapshot);
            } else {
                let _ = chr_delete(snapshot);
                return Err(Error::new(ErrorKind::Other,
                                      "Uninstall failed and changes discarded.".to_string()));
            }

        } else if !pkgs.is_empty() {
            // Uninstall package
            uninstall(snapshot, &pkgs, noconfirm)?;

        } else if !user_profile.is_empty() {
            // Uninstall user_profile
            uninstall_profile(snapshot, profile, user_profile, noconfirm, allow_unverified)?;
            if post_transactions(snapshot).is_ok() {
                println!("Profile {} removed from snapshot {} successfully.", p, snapshot);
            } else {
                let _ = chr_delete(snapshot);
                return Err(Error::new(ErrorKind::Other,
                                      "Uninstall failed and changes discarded.".to_string()));
            }
        }

    } else if live && snapshot != &get_current_snapshot()? {
        // Prevent live Uninstall except for current snapshot
        return Err(Error::new(ErrorKind::Unsupported,
                              "Can't use the live option with any other snapshot than the current one.".to_string()));

    // Do live uninstall only if: live flag is used OR target snapshot is current
    } else if live && snapshot == &get_current_snapshot()? {
        if !profile.is_empty() {
            // Live profile uninstall
            uninstall_profile_live(snapshot, profile, user_profile, noconfirm, allow_unverified)?;
            println!("Profile {} removed from current/live snapshot.", p);

        } else if !pkgs.is_empty() {
            // Live package uninstall
            uninstall_live(&pkgs, noconfirm)?;
            println!("Package(s) {pkgs:?} removed from snapshot {} successfully.", snapshot);

        } else if !user_profile.is_empty() {
            // Live user_profile uninstall
            uninstall_profile_live(snapshot, profile, user_profile, noconfirm, allow_unverified)?;
            println!("Profile {} removed from current/live snapshot.", p);
        }
    }
    Ok(())
}

// Saves changes made to /etc to snapshot
pub fn update_etc() -> Result<(), Error> {
    let snapshot = get_current_snapshot()?;
    let tmp = get_tmp();

    // Make sure snapshot is not base snapshot
    if snapshot == "0" {
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Changing base snapshot is not allowed.")));
    } else {
        // Remove old /etc
        delete_subvolume(&format!("/.snapshots/etc/etc-{}", snapshot))?;

        // Check mutability
        let immutability = if check_mutability(&snapshot) {
            false
        } else {
            true
        };

        // Create new /etc
        create_snapshot(&format!("/.snapshots/etc/etc-{}", tmp),
                        &format!("/.snapshots/etc/etc-{}", snapshot),
                        immutability)?;

        // Keep the rootfs copy of /etc in sync with the separate /etc
        // subvolume. prepare() and deploy() use this copy, and early boot
        // reads it before /etc is mounted.
        #[cfg(feature = "btrfs")]
        {
            let rootfs_snap = format!("/.snapshots/rootfs/snapshot-{}", snapshot);
            if Path::new(&rootfs_snap).try_exists()? {
                btrfs::set_subvolume_read_only(&rootfs_snap, false)?;
                let rootfs_etc = format!("{}/etc", rootfs_snap);
                if Path::new(&rootfs_etc).try_exists()? {
                    remove_dir_content(&rootfs_etc)?;
                } else {
                    DirBuilder::new().recursive(true).create(&rootfs_etc)?;
                }
                cp_reflink(format!("/.snapshots/etc/etc-{}/.", snapshot), &rootfs_etc)?;
                btrfs::set_subvolume_read_only(&rootfs_snap, immutability)?;
            }
            let deploy_snap = format!("/.snapshots/rootfs/snapshot-{}", tmp);
            if tmp != snapshot && Path::new(&deploy_snap).try_exists()? {
                btrfs::set_subvolume_read_only(&deploy_snap, false)?;
                let deploy_etc = format!("{}/etc", deploy_snap);
                if Path::new(&deploy_etc).try_exists()? {
                    remove_dir_content(&deploy_etc)?;
                } else {
                    DirBuilder::new().recursive(true).create(&deploy_etc)?;
                }
                cp_reflink(format!("/.snapshots/etc/etc-{}/.", snapshot), &deploy_etc)?;
            }
        }
    }
    Ok(())
}

// Upgrade snapshot
pub fn upgrade(snapshot:  &str, baseup: bool, noconfirm: bool) -> Result<(), Error> {
    // Make sure snapshot exists
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound,
                              format!("Cannot upgrade as snapshot {} doesn't exist.", snapshot)));

    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        // Make sure snapshot is not in use by another dsnap process
        return Err(
            Error::new(ErrorKind::Unsupported,
                       format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                               snapshot,snapshot)));

    } else if snapshot == "0" && !baseup {
        // Make sure snapshot is not base snapshot
        return Err(Error::new(ErrorKind::Unsupported,
                              format!("Changing base snapshot is not allowed.")));

    } else {
        // Default upgrade behaviour is now "safe" update, meaning failed updates get fully discarded
        let excode = upgrade_helper(snapshot, noconfirm);
        if excode.is_ok() {
            if post_transactions(snapshot).is_err() {
                chr_delete(snapshot)?;
                return Err(Error::new(ErrorKind::Other,
                                      format!("Post-upgrade cleanup failed and changes discarded.")));
            }
            if baseup {
                if deploy_recovery(snapshot).is_err() {
                    return Err(Error::new(ErrorKind::Other,
                                          format!("Failed to deploy recovery snapshot.")));
                }
            }
            println!("Snapshot {} upgraded successfully.", snapshot);
        } else {
            chr_delete(snapshot)?;
            return Err(Error::new(ErrorKind::Other,
                                  format!("Upgrade failed and changes discarded.")));
        }
    }
    Ok(())
}

// Return snapshot that has a package
pub fn which_snapshot_has(pkgs: Vec<String>) -> Result<(), Error> {
    // Collect snapshots
    let tree = fstree()?;
    let snapshots = return_children(&tree, "root")?;

    // Search snapshots for package
    for pkg in pkgs {
        let mut snapshot: Vec<String> = Vec::new();
        for snap in &snapshots {
            if is_pkg_installed(&snap.to_string(), &pkg)? {
                snapshot.push(format!("{}", snap.to_string()));
            }
        }
        if !snapshot.is_empty() {
            println!("Package(s) {} installed in {snapshot:?}.", pkg);
        }
    }
    Ok(())
}

// Write new description (default) or append to an existing one (i.e. toggle immutability)
pub fn write_desc(snapshot: &str, desc: &str, overwrite: bool) -> Result<(), Error> {
    let mut descfile = if overwrite {
        OpenOptions::new().truncate(true)
                          .create(true)
                          .read(true)
                          .write(true)
                          .open(format!("/.snapshots/dsnap/snapshots/{}-desc", snapshot))?
    } else {
        OpenOptions::new().append(true)
                          .create(true)
                          .read(true)
                          .open(format!("/.snapshots/dsnap/snapshots/{}-desc", snapshot))?
    };
    descfile.write_all(desc.as_bytes())?;
    Ok(())
}

// Generic yes no prompt
pub fn yes_no(msg: &str) -> bool {
    loop {
        println!("{} (y/n)", msg);
        let mut reply = String::new();
        match stdin().read_line(&mut reply) {
            Ok(0) => {
                // EOF (for example a closed stdin or piped input) would
                // otherwise spin forever on "Invalid choice!".
                return false;
            }
            Ok(_) => (),
            Err(e) => {
                eprintln!("Failed to read input: {}", e);
                return false;
            }
        }
        match reply.trim().to_lowercase().as_str() {
            "n" | "no" => return false,
            "y" | "yes" => return true,
            _ => eprintln!("Invalid choice!"),
        }
    }
}
