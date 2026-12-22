use crate::{chr_delete, deploy_recovery, detect_distro, dsnap_umounts_quiet, get_aux_tmp, get_part,
            get_recovery_aux_tmp, get_recovery_tmp, get_tmp, post_transactions, prepare};

use chrono::{Local, NaiveDateTime};
use nix::mount::{MntFlags, mount, MsFlags, umount2};
use std::fs::{copy, read_to_string, DirBuilder, File};
use std::io::{Error, ErrorKind, Read, Write};
use std::path::Path;
use std::process::Command;
use tempfile::{NamedTempFile, TempDir};
use walkdir::WalkDir;

fn chroot_command(root: &str, program: &str, args: &[&str]) -> Result<(), Error> {
    let status = Command::new("chroot").arg(root).arg(program).args(args).status()?;
    if !status.success() {
        return Err(Error::new(ErrorKind::Other,
                              format!("Failed to run {} in {}.", program, root)));
    }
    Ok(())
}

const RECOVERY_TITLE: &str = "Recovery Mode";

// Replace a file atomically so interrupted writes cannot leave it truncated.
fn atomic_write(path: &Path, content: &str) -> Result<(), Error> {
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().sync_all()?;
    if let Ok(meta) = std::fs::metadata(path) {
        std::fs::set_permissions(tmp.path(), meta.permissions())?;
    }
    tmp.persist(path).map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
    Ok(())
}

fn is_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'
}

fn replace_snapshot_prefix(content: &str, from: &str, to: &str) -> String {
    let mut out = String::new();
    let mut rest = content;
    while let Some(idx) = rest.find(from) {
        let skip = idx + from.len();
        let after = &rest[skip..];
        if after.chars().next().map(is_token_char).unwrap_or(false) {
            out.push_str(&rest[..skip]);
            rest = &rest[skip..];
            continue;
        }
        out.push_str(&rest[..idx]);
        out.push_str(to);
        rest = &rest[skip..];
    }
    out.push_str(rest);
    out
}

fn replace_snapshot_paths(content: &str, from: &str, to: &str) -> String {
    let mut result = content.to_string();
    for (kind, prefix) in [("boot", "boot"),
                           ("etc", "etc"),
                           ("var", "var"),
                           ("rootfs", "snapshot")] {
        let from_path = format!("@.snapshots_linux/{}/{}-{}", kind, prefix, from);
        let to_path = format!("@.snapshots_linux/{}/{}-{}", kind, prefix, to);
        result = replace_snapshot_prefix(&result, &from_path, &to_path);
    }
    // Snapshot 0 keeps the pre-fstab-setup top-level subvolume names. When it
    // is cloned and deployed, point those entries at the new deployment slot
    // just like the already-rewritten deploy paths above.
    for (placeholder, prefix) in [
        ("@_linux", "@.snapshots_linux/rootfs/snapshot-"),
        ("@boot_linux", "@.snapshots_linux/boot/boot-"),
        ("@etc_linux", "@.snapshots_linux/etc/etc-"),
        ("@var_linux", "@.snapshots_linux/var/var-"),
    ] {
        result = result.replace(placeholder, &format!("{}{}", prefix, to));
    }
    result
}

pub fn fix_fstab_snapshot_paths(path: &str, from: &str, to: &str) -> Result<(), Error> {
    let mut contents = String::new();
    File::open(path)?.read_to_string(&mut contents)?;
    let updated = replace_snapshot_paths(&contents, from, to);
    atomic_write(Path::new(path), &updated)
}

// Point every snapshot slot path in a GRUB menuentry at target_slot.
fn replace_snapshot_slot_paths(content: &str, target_slot: &str) -> String {
    let mut result = content.to_string();
    for prefix in ["@.snapshots_linux/rootfs/snapshot-",
                   "@.snapshots_linux/boot/boot-",
                   "@.snapshots_linux/etc/etc-",
                   "@.snapshots_linux/var/var-"] {
        let mut out = String::new();
        let mut rest = result.as_str();
        while let Some(idx) = rest.find(prefix) {
            out.push_str(&rest[..idx]);
            let after = &rest[idx + prefix.len()..];
            let end = after.char_indices()
                           .find(|(_, ch)| !is_token_char(*ch))
                           .map(|(i, _)| i)
                           .unwrap_or(after.len());
            out.push_str(prefix);
            out.push_str(target_slot);
            rest = &after[end..];
        }
        out.push_str(rest);
        result = out;
    }
    result
}

// Replace the first quoted menuentry title while preserving quote style.
fn replace_menuentry_title(entry: &str, title: &str) -> String {
    for (idx, ch) in entry.char_indices() {
        if ch == '\'' || ch == '"' {
            let quote_len = ch.len_utf8();
            let rest = &entry[idx + quote_len..];
            if let Some(end_rel) = rest.find(ch) {
                let end = idx + quote_len + end_rel;
                return format!("{}{}{}{}",
                               &entry[..idx + quote_len],
                               title,
                               ch,
                               &entry[end + quote_len..]);
            }
            return entry.to_string();
        }
    }
    entry.to_string()
}

// Count unbalanced braces outside quotes and comments. GRUB menuentry bodies
// can contain nested braces, so the first "}" is not necessarily the end.
fn brace_delta(line: &str) -> i32 {
    let mut delta = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_single || in_double) {
            escaped = true;
            continue;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => break,
            '{' if !in_single && !in_double => delta += 1,
            '}' if !in_single && !in_double => delta -= 1,
            _ => {}
        }
    }
    delta
}

fn is_menuentry_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    !trimmed.starts_with('#') && trimmed.starts_with("menuentry")
}

// Fedora/RHEL GRUB configurations delegate menu generation to the blscfg
// command and contain no embedded 10_linux menuentry to reuse for recovery.
fn is_bls_config(config: &str) -> bool {
    config.contains("insmod blscfg")
        || config.lines().any(|line| line.trim() == "blscfg")
}

// Rewrite deployment slot paths in boot configuration files inside the chroot.
fn rewrite_chroot_boot_paths(root: &str, chr_dep: &str, source_dep: &str,
                             target_dep: &str) -> Result<(), Error> {
    let rewrite = |content: &str| -> String {
        let mut out = replace_snapshot_paths(content, chr_dep, target_dep);
        out = replace_snapshot_paths(&out, source_dep, target_dep);
        out.replace(&format!("snapshot-{}", chr_dep),
                    &format!("snapshot-{}", target_dep))
    };
    for rel in ["/etc/kernel/cmdline", "/etc/default/grub"] {
        let path = format!("{}{}", root, rel);
        if Path::new(&path).is_file() {
            let content = read_to_string(&path)?;
            let updated = rewrite(&content);
            if updated != content {
                atomic_write(Path::new(&path), &updated)?;
            }
        }
    }
    let entries = format!("{}/boot/loader/entries", root);
    if Path::new(&entries).is_dir() {
        for entry in std::fs::read_dir(&entries)? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("conf") {
                let content = read_to_string(&path)?;
                let updated = rewrite(&content);
                if updated != content {
                    atomic_write(&path, &updated)?;
                }
            }
        }
    }
    Ok(())
}

fn set_grubenv_blsdir(root: &str, grub: &str, blsdir: &str) -> Result<(), Error> {
    let env_rel = format!("/boot/{}/grubenv", grub);
    if !Path::new(&format!("{}{}", root, env_rel)).is_file() {
        return Ok(());
    }
    for program in ["/usr/bin/grub2-editenv", "/usr/sbin/grub2-editenv",
                    "/usr/bin/grub-editenv", "/usr/sbin/grub-editenv"] {
        if Path::new(&format!("{}{}", root, program)).exists() {
            let assignment = format!("blsdir={}", blsdir);
            chroot_command(root, program, &[&env_rel, "set", &assignment])?;
            return Ok(());
        }
    }
    Ok(())
}

fn extract_first_menuentry(config: &str) -> Result<String, Error> {
    let mut in_section = false;
    let mut started = false;
    let mut depth = 0;
    let mut block: Vec<&str> = Vec::new();

    for line in config.lines() {
        if !in_section {
            if line.contains("BEGIN /etc/grub.d/10_linux") {
                in_section = true;
            }
            continue;
        }
        if line.contains("END /etc/grub.d/10_linux") {
            break;
        }
        if !started {
            if is_menuentry_start(line) {
                started = true;
                depth = brace_delta(line);
                block.push(line);
                if depth <= 0 {
                    return Ok(block.join("\n"));
                }
            }
            continue;
        }
        block.push(line);
        depth += brace_delta(line);
        if depth <= 0 {
            return Ok(block.join("\n"));
        }
    }
    Err(Error::new(ErrorKind::NotFound,
                   "Could not find a menuentry in the 10_linux GRUB section."))
}

fn is_recovery_menuentry(line: &str) -> bool {
    if !is_menuentry_start(line) {
        return false;
    }
    let single = format!("'{}'", RECOVERY_TITLE);
    let double = format!("\"{}\"", RECOVERY_TITLE);
    line.contains(single.as_str()) || line.contains(double.as_str())
}

fn remove_menuentries(config: &str, predicate: impl Fn(&str) -> bool) -> String {
    let lines: Vec<&str> = config.lines().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if is_menuentry_start(line) && predicate(line) {
            let mut depth = brace_delta(line);
            i += 1;
            while i < lines.len() && depth > 0 {
                depth += brace_delta(lines[i]);
                i += 1;
            }
            continue;
        }
        out.push(line);
        i += 1;
    }
    let mut result = out.join("\n");
    if config.ends_with('\n') {
        result.push('\n');
    }
    result
}

fn remove_recovery_entries(config: &str) -> String {
    let cleaned = config.replace("### END /etc/grub.d/41_custom ###", "");
    remove_menuentries(&cleaned, is_recovery_menuentry)
}

// Mount the boot subvolume for the duration of a GRUB write operation.
// Drop always unmounts, including on early returns, so no mount is leaked.
struct BootMount {
    _dir: TempDir,
    mounted: bool,
}

impl BootMount {
    fn new(part: &str) -> Result<Self, Error> {
        let dir = TempDir::new_in("/.snapshots/tmp")?;
        #[cfg(feature = "btrfs")]
        {
            mount(Some(part), dir.path().as_os_str(),
                  Some("btrfs"), MsFlags::empty(), Some("subvol=@boot_linux".as_bytes()))?;
            Ok(Self { _dir: dir, mounted: true })
        }
        #[cfg(not(feature = "btrfs"))]
        {
            let _ = dir;
            Err(Error::new(ErrorKind::Unsupported,
                           "GRUB boot operations require the btrfs feature."))
        }
    }

    fn path(&self) -> &Path {
        self._dir.path()
    }
}

impl Drop for BootMount {
    fn drop(&mut self) {
        if self.mounted {
            if let Err(e) = umount2(self._dir.path(), MntFlags::MNT_DETACH) {
                eprintln!("Failed to unmount boot partition at {}: {}",
                          self._dir.path().display(), e);
            }
        }
    }
}

// Delete old grub.cfg
pub fn delete_old_grub_files(grub: &str) -> Result<(), Error> {
    let bak_path = Path::new(grub).join("BAK");
    for entry in WalkDir::new(bak_path) {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.to_str().unwrap_or("").contains("grub.cfg") {
            // BAK files are named grub.cfg.YYYYmmdd-HHMMSS; skip anything
            // that does not carry a parseable timestamp extension
            let file_ext = match path.extension().and_then(|e| e.to_str()) {
                Some(ext) => ext,
                None => continue,
            };
            let file_create_time = match NaiveDateTime::parse_from_str(file_ext, "%Y%m%d-%H%M%S") {
                Ok(t) => t,
                Err(_) => continue,
            };
            let cutoff_time = Local::now().naive_local().signed_duration_since(file_create_time);
            if cutoff_time.num_days() >= 30 {
                std::fs::remove_file(path)?;
            }
        }
    }
    Ok(())
}

// Get Grub path
pub fn get_grub(snapshot: &str) -> Result<String, Error> {
    let boot_base = format!("/.snapshots/boot/boot-{}", snapshot);
    let mut grub_dirs: Vec<String> = Vec::new();
    for entry in WalkDir::new(&boot_base) {
        let entry = entry.map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
        if entry.file_type().is_dir() {
            if let Some(dir_path) = entry.path().file_name() {
                if dir_path == "grub" || dir_path == "grub2" {
                    let rel = entry.path()
                        .strip_prefix(&boot_base)
                        .map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?
                        .to_string_lossy()
                        .into_owned();
                    grub_dirs.push(rel);
                }
            }
        }
    }
    // Prefer the directory that actually holds grub.cfg (Fedora uses grub2;
    // an empty grub directory left by packaging/scripts must not shadow it).
    grub_dirs.sort_by(|a, b| {
        let a_has_cfg = Path::new(&boot_base).join(a).join("grub.cfg").is_file();
        let b_has_cfg = Path::new(&boot_base).join(b).join("grub.cfg").is_file();
        b_has_cfg.cmp(&a_has_cfg)
            .then_with(|| b.ends_with("grub2").cmp(&a.ends_with("grub2")))
            .then_with(|| a.cmp(b))
    });
    grub_dirs.into_iter().next().ok_or_else(|| {
        Error::new(ErrorKind::NotFound,
                    format!("Could not find grub directory for snapshot {}.", snapshot))
    })
}

// Switch between /recovery-tmp deployments
pub fn switch_recovery_tmp(snapshot: &str, target_snapshot: &str) -> Result<(), Error> {
    let grub = get_grub(snapshot)?;
    let part = get_part()?;
    let boot = BootMount::new(&part)?;

    // Point the recovery GRUB entry at the auxiliary recovery deployment
    let source_dep = get_recovery_tmp();
    let target_dep = get_recovery_aux_tmp(&source_dep);
    let boot_location = boot.path().to_string_lossy();

    // Read the contents of the file into a string
    let target_grub = get_grub(target_snapshot)?;
    let grub_cfg = format!("{}/{}/grub.cfg", boot_location, target_grub);
    let src_file_path = format!("/.snapshots/rootfs/snapshot-{}/boot/{}/grub.cfg", source_dep,grub);
    let mut sfile = if Path::new(&src_file_path).is_file() {
        File::open(&src_file_path)?
    } else {
        File::open(format!("/.snapshots/rootfs/snapshot-{}/boot/{}/grub.cfg", target_dep,grub))?
    };
    let mut source_cfg = String::new();
    sfile.read_to_string(&mut source_cfg)?;
    if is_bls_config(&source_cfg) {
        // BLS configs have no embedded 10_linux menuentry to append.
        return Ok(());
    }
    let gconf = extract_first_menuentry(&source_cfg)?;

    // Remove old recovery entries before appending the current one.
    let mut contents = String::new();
    File::open(&grub_cfg)?.read_to_string(&mut contents)?;
    atomic_write(Path::new(&grub_cfg), &remove_recovery_entries(&contents))?;

    // Change recovery tmp
    let updated_line = replace_menuentry_title(&gconf, RECOVERY_TITLE);
    let modified_cfg_contents = replace_snapshot_slot_paths(&updated_line, &target_dep);

    // Write the modified contents back to the file
    let mut cfg = String::new();
    File::open(&grub_cfg)?.read_to_string(&mut cfg)?;
    if !cfg.ends_with('\n') {
        cfg.push('\n');
    }
    cfg.push_str(&format!("\n{}\n", modified_cfg_contents));
    atomic_write(Path::new(&grub_cfg), &cfg)?;

    Ok(())
}

// Switch between /tmp deployments
pub fn switch_tmp(snapshot: &str, secondary: bool, reset: bool) -> Result<String, Error> {
    let grub = get_grub(snapshot)?;
    let part = get_part()?;
    let rec_tmp = get_recovery_tmp();
    let boot = BootMount::new(&part)?;

    // Update boot configuration for the target deployment slot
    let source_dep = get_tmp();
    let source_grub = get_grub(&source_dep)?;
    let target_dep = get_aux_tmp(source_dep.to_string(), secondary);
    let excode = Command::new("cp").args(["-a", "--reflink=auto"])
                      .arg(format!("/.snapshots/rootfs/snapshot-{}/boot/{}", target_dep,grub))
                      .arg(format!("{}", boot.path().to_string_lossy()))
                      .status()?;
    if !excode.success() {
        return Err(Error::new(ErrorKind::Other,
                              "Failed to copy the GRUB image to the boot partition."));
    }

    // Fedora boots from BLS snippets under @boot_linux/loader/entries, which
    // live outside the grub directory. Keep them in sync with the deployed
    // rootfs snapshot.
    let loader_src = format!("/.snapshots/rootfs/snapshot-{}/boot/loader", target_dep);
    if Path::new(&loader_src).is_dir() {
        let loader_dst = boot.path().join("loader");
        if loader_dst.exists() {
            std::fs::remove_dir_all(&loader_dst)?;
        }
        let loader_status = Command::new("cp").args(["-a", "--reflink=auto"])
                                           .arg(&loader_src)
                                           .arg(&loader_dst)
                                           .status()?;
        if !loader_status.success() {
            return Err(Error::new(ErrorKind::Other,
                                  "Failed to copy the loader entries to the boot partition."));
        }
    }

    // Update fstab for new deployment
    let fstab_file = format!("/.snapshots/rootfs/snapshot-{}/etc/fstab", target_dep);
    // Read the contents of the file into a string
    let mut contents = String::new();
    let mut file = File::open(&fstab_file)?;
    file.read_to_string(&mut contents)?;
    let modified_rootfs_contents = replace_snapshot_paths(&contents, &source_dep, &target_dep);
    // Write the modified contents back to the file
    atomic_write(Path::new(&fstab_file), &modified_rootfs_contents)?;

    // Recovery GRUB configurations. BLS configurations have no embedded
    // 10_linux menuentry to copy, and the BLS snippets already include the
    // distribution rescue entry, so skip the Debian-style recovery entry.
    let src_file_path = format!("/.snapshots/rootfs/snapshot-{}/boot/{}/grub.cfg", source_dep, source_grub);
    let mut source_cfg = String::new();
    File::open(&src_file_path)?.read_to_string(&mut source_cfg)?;
    let bls = is_bls_config(&source_cfg);
    let recovery_entry = if bls { None } else { Some(extract_first_menuentry(&source_cfg)?) };
    if !reset {
        if let Some(gconf) = recovery_entry {
            for boot_location in [&boot.path().to_string_lossy()] {
                // Get old grub configurations
                let grub_path = format!("{}/{}/grub.cfg", boot_location, grub);

                let mut contents = String::new();
                File::open(&grub_path)?.read_to_string(&mut contents)?;
                let mut cfg = remove_recovery_entries(&contents);
                cfg.push_str(&format!("\n\n{}", &gconf));
                atomic_write(Path::new(&grub_path), &cfg)?;

                // Add recovery mode
                if Path::new(&format!("/.snapshots/rootfs/snapshot-{}", rec_tmp)).try_exists()? {
                    let updated_line = replace_menuentry_title(&gconf, RECOVERY_TITLE);

                    // Change recovery tmp
                    let gconf = replace_snapshot_paths(&updated_line, &source_dep, &rec_tmp);

                    let mut contents = String::new();
                    File::open(&grub_path)?.read_to_string(&mut contents)?;
                    let mut cfg = remove_recovery_entries(&contents);
                    cfg.push_str(&format!("\n\n{}", &gconf));
                    atomic_write(Path::new(&grub_path), &cfg)?;
                } else {
                    deploy_recovery(snapshot)?;
                }
            }
        }
    } else if !bls {
        deploy_recovery(snapshot)?;
    }

    // Switch grub.cfg
    if grub == "grub" && Path::new(&format!("{}/grub2/grub.cfg", &boot.path().to_string_lossy())).try_exists()? {
        copy(format!("{}/{}/grub.cfg", &boot.path().to_string_lossy(), grub),
             format!("{}/grub2/grub.cfg", &boot.path().to_string_lossy()))?;
    } else if grub != "grub" && Path::new(&format!("{}/grub/grub.cfg", &boot.path().to_string_lossy())).try_exists()? {
        copy(format!("{}/{}/grub.cfg", &boot.path().to_string_lossy(), grub),
             format!("{}/grub/grub.cfg", &boot.path().to_string_lossy()))?;
    }

    Ok(target_dep)
}

// Update boot
pub fn update_boot(snapshot: &str, secondary: bool) -> Result<(), Error> {
    // Path to grub directory
    let grub = get_grub(snapshot)?;

    // Make sure snapshot does exist
    if !Path::new(&format!("/.snapshots/rootfs/snapshot-{}", snapshot)).try_exists()? {
        return Err(Error::new(ErrorKind::NotFound, format!("Cannot update boot as snapshot {} doesn't exist.", snapshot)));

    } else if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}", snapshot)).try_exists()? {
        // Make sure snapshot is not in use by another dsnap process
        return Err(
            Error::new(
                ErrorKind::Unsupported,
                format!("Snapshot {} appears to be in use. If you're certain it's not in use, clear lock with 'dsnap unlock -s {}'.",
                        snapshot,snapshot)));

    } else {
        // Get tmp
        let source_dep = get_tmp();
        let tmp = get_aux_tmp(source_dep.clone(), secondary);

        // Partition path
        let part = get_part()?;

        let result = (|| -> Result<(), Error> {
            // Prepare for update inside the guarded block so a failed mount
            // setup does not leave the chroot behind.
            prepare(snapshot)?;

            // Remove grub configurations older than 30 days
            if Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}/boot/{}/BAK/", snapshot,grub)).try_exists()? && snapshot != "0" {
                delete_old_grub_files(&format!("/.snapshots/rootfs/snapshot-chr{}/boot/{}", snapshot,grub).as_str())?;
            }

            // Get current time
            let time = Local::now().naive_local();
            let formatted = time.format("%Y%m%d-%H%M%S").to_string();

            // Copy backup
            if snapshot != "0" {
                if !Path::new(&format!("/.snapshots/rootfs/snapshot-chr{}/boot/{}/BAK/", snapshot,grub)).try_exists()? {
                    DirBuilder::new().recursive(true)
                                     .create(format!("/.snapshots/rootfs/snapshot-chr{}/boot/{}/BAK", snapshot,grub))?;

                }
                copy(format!("/.snapshots/rootfs/snapshot-chr{}/boot/{}/grub.cfg", snapshot,grub),
                     format!("/.snapshots/rootfs/snapshot-chr{}/boot/{}/BAK/grub.cfg.{}", snapshot,grub,formatted))?;
            }

            // Regenerate the GRUB configuration in the chroot.
            let root = format!("/.snapshots/rootfs/snapshot-chr{}", snapshot);
            let boot_cfg = format!("/boot/{}/grub.cfg", grub);
            let mkconfig = if Path::new(&format!("{}/usr/sbin/grub2-mkconfig", root)).try_exists()? {
                "/usr/sbin/grub2-mkconfig"
            } else {
                "/usr/sbin/grub-mkconfig"
            };
            chroot_command(&root, mkconfig, &[&part, "-o", &boot_cfg])?;

            // Rewrite snapshot paths in the generated GRUB configuration.
            let chr_dep = format!("chr{}", snapshot);
            let cfg_path = format!("{}{}", root, boot_cfg);
            let mut cfg = read_to_string(&cfg_path)?;
            cfg = replace_snapshot_paths(&cfg, &chr_dep, &tmp);
            cfg = replace_snapshot_paths(&cfg, &source_dep, &tmp);
            cfg = cfg.replace(&format!("snapshot-{}", chr_dep),
                              &format!("snapshot-{}", tmp));
            let distro_name = detect_distro::distro_name(snapshot);
            if !distro_name.is_empty() {
                let labelled = format!("{} snapshot {}", distro_name, snapshot);
                cfg = cfg.replacen(&distro_name, &labelled, 1);
            }
            atomic_write(Path::new(&cfg_path), &cfg)?;

            // Fedora-style BLS entries, /etc/kernel/cmdline and the grubenv
            // blsdir are not part of grub.cfg, so update them as well.
            rewrite_chroot_boot_paths(&root, &chr_dep, &source_dep, &tmp)?;
            set_grubenv_blsdir(&root, &grub, "/@boot_linux/loader/entries")?;

            // Finish the update
            post_transactions(snapshot)?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = dsnap_umounts_quiet(snapshot, "chr");
            let _ = chr_delete(snapshot);
            return Err(e);
        }
    }
    Ok(())
}
