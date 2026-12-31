# Partitioning for Distro Snapper (`dsnap`)

This guide describes the Btrfs layout expected by **Distro Snapper**.

<a id="easy-installation-path"></a>
## Easy installation path

The recommended way to get the correct Btrfs layout is to use the companion
tools instead of partitioning manually:

- use [`dinstaller`](https://github.com/ochibani/dinstaller) to install Distro Snapper with the expected subvolume layout;
- use the [`dlive`](https://github.com/ochibani/dlive) script to build a live
  ISO that contains [`dinstaller`](https://github.com/ochibani/dinstaller) and Distro Snapper.

Manual partitioning is still supported, but the easiest path is:

```text
build live ISO with dlive → boot the ISO → install with dinstaller
```

This avoids common layout mistakes such as putting `/.snapshots` inside the
live root subvolume or using an unsupported `/boot` layout.

<a id="install-with-dinstaller"></a>
### Install with dinstaller

[`dinstaller`](https://github.com/ochibani/dinstaller) is the recommended installer path for Distro Snapper. With a
dsnap-aware configuration, it should create or verify:

```text
@_linux
@boot_linux
@etc_linux
@var_linux
@.snapshots_linux
```

It should also configure:

```text
/.snapshots
/.snapshots/dsnap/part
/boot
/boot/efi
```

<a id="build-a-live-iso-with-dlive"></a>
### Build a live ISO with dlive

The [`dlive`](https://github.com/ochibani/dlive) archiso profile can build a live ISO
that includes [`dinstaller`](https://github.com/ochibani/dinstaller) and Distro Snapper.

```sh
pacman -S archiso
mkarchiso -v -r -w /path/to/work_dir -o /path/to/out_dir /path/to/dlive/
example: mkarchiso -v -r -w /tmp/dinstalleriso-tmp -o ~/out_dir ~/dlive
```

<a id="scope"></a>
## Scope

This guide covers the layout used by Distro Snapper for Btrfs-root systems with
GRUB. It does not replace distribution-specific installation documentation.

<a id="hard-requirements"></a>
## Hard requirements

- Btrfs root filesystem.
- GRUB with EFI or BIOS boot support.
- Root subvolume `@_linux`.
- Boot subvolume `@boot_linux` mounted at `/boot`.
- `@etc_linux` and `@var_linux` subvolumes.
- `@.snapshots_linux` mounted at `/.snapshots`, outside `@_linux`.
- `/.snapshots/dsnap/part` exists and is writable by root.
- `@srv_linux` as a separate shared subvolume at `/srv`, when used.

<a id="recommended-layout"></a>
## Recommended layout

```text
@_linux                 root
@boot_linux             /boot
@etc_linux              /etc
@var_linux              /var
@.snapshots_linux       /.snapshots
@srv_linux              /srv
```

Shared `/home`, `/srv` and default `/var` behavior is intentional.

<a id="example-initial-fstab"></a>
## Example initial fstab

```fstab
UUID=ROOT / btrfs subvol=@_linux,compress=zstd:1 0 0
UUID=ROOT /boot btrfs subvol=@boot_linux,compress=zstd:1 0 0
UUID=ROOT /etc btrfs subvol=@etc_linux,compress=zstd:1 0 0
UUID=ROOT /var btrfs subvol=@var_linux,compress=zstd:1 0 0
UUID=ROOT /.snapshots btrfs subvol=@.snapshots_linux,compress=zstd:1 0 0
UUID=ROOT /srv btrfs subvol=@srv_linux,compress=zstd:1 0 0
UUID=EFI /boot/efi vfat umask=0077 0 2
```

<a id="manual-setup-without-dinstaller"></a>
## Manual setup without dinstaller

The packages and a source build install the `dsnap` binary, systemd units,
manpages and shell completions. They do not create the snapshot state under
`/.snapshots/dsnap`, `/usr/share/dsnap/snap`, `/etc/dsnap/dsnap.conf` or
`/etc/dsnap/profile`. Packaged builds create the empty key and profile
directories under `/etc/dsnap`; the recommended `distro-snapper-profiles`
package installs the bundled desktop and no-desktop base profiles under
`/usr/share/dsnap/profiles`.

This section creates those files by hand. It assumes the Btrfs layout from
[Hard requirements](#hard-requirements) is already in place:
`@.snapshots_linux` is mounted at `/.snapshots`, and a base snapshot exists at
`/.snapshots/rootfs/snapshot-0`. dinstaller creates the subvolumes, the base
snapshot and the files below together; without it, set up the subvolumes and
base snapshot first. Run the commands as root.

```sh
# Directories. Packaged builds already create the /etc/dsnap subdirectories;
# create them too when installing from source.
install -d -m 755 /.snapshots/dsnap
install -d -m 700 /.snapshots/dsnap/root
install -d -m 1777 /.snapshots/dsnap/tmp
install -d -m 755 /.snapshots/dsnap/snapshots
install -d -m 755 /.snapshots/dsnap/export
install -d -m 755 /etc/dsnap
install -d -m 755 /etc/dsnap/profiles.d
install -d -m 755 /etc/dsnap/profile-keys
install -d -m 755 /etc/dsnap/export-keys
install -d -m 755 /usr/share/dsnap
install -d -m 755 /usr/share/dsnap/profiles

# Snapshot 0 is the base tree.
printf '0\n' > /usr/share/dsnap/snap

# UUID of the Btrfs partition that holds the snapshot subvolumes.
ROOT_PART=$(findmnt -n -v -o SOURCE /)
blkid -s UUID -o value "$ROOT_PART" > /.snapshots/dsnap/part

# Snapshot tree (anytree dictionary): a root node with snapshot 0.
printf "{'name': 'root', 'children': [{'name': '0'}]}\n" \
  > /.snapshots/dsnap/fstree

# Last update state and the next-boot deployment record.
printf '0\n%s\n' "$(date)" > /.snapshots/dsnap/upstate
: > /.snapshots/dsnap/deploy-tmp

# Compatibility symlink expected by dsnap and the packaging.
ln -sfn /.snapshots/dsnap /var/lib/dsnap
```

The root snapshot is immutable, so `/root` and `/tmp` need writable
locations. Add these lines to `/etc/fstab` and mount them:

```fstab
/.snapshots/dsnap/root /root none bind 0 0
/.snapshots/dsnap/tmp  /tmp  none bind 0 0
```

```sh
mount -a
```

### `/etc/dsnap/dsnap.conf`

Optional; when it is missing, dsnap uses `aur=False`, an empty
`mutable_dirs` and `mutable_dirs_shared=var`. The format is `key::value`,
with `#` starting a comment. The installer writes:

```ini
# dsnap configuration for this snapshot (key::value, '#' starts a comment)

# Path prefixes kept writable with a private store for each snapshot, under
# /.snapshots/mutable_dirs/snapshot-<N>/. Comma separated; empty by default.
mutable_dirs::

# Path prefixes kept writable and shared by all snapshots, under
# /.snapshots/mutable_dirs/. Comma separated; defaults to var.
mutable_dirs_shared::var

# Enable AUR package support for this snapshot (True/False).
# Only used on Arch-family systems that use paru.
aur::False
```

Set `aur::True` only when `paru` is installed in the snapshot and an `aur`
user exists there. Otherwise package upgrades are refused before any AUR
command runs.

### `/etc/dsnap/profile`

The package profile for the base snapshot. `[system-packages]` lists the
packages that belong to the base system; dsnap holds them against removal and
autoremoval. Keep all sections present even when they are empty. Lines
starting with `#` are preserved when dsnap updates the file.

```ini
# dsnap profile for this snapshot.

# Packages belonging to the base system.
[system-packages]
bash
btrfs-progs
coreutils

# Additional packages installed with this profile.
[profile-packages]

# Services that must stay enabled.
[enable-services]

# Setup commands run after packages and enable-services are applied.
[install-commands]

# Cleanup commands run when this profile is uninstalled.
[uninstall-commands]
```

Fill `[system-packages]` from the explicitly installed packages on the
current system:

```sh
# Arch
pacman -Qetq
# Debian / Ubuntu
apt-mark showmanual
# Fedora
dnf repoquery -C --userinstalled --qf='%{name}\n'
```

Then continue with [first boot setup](../README.md#first-boot-setup).

<a id="shared-mutable-directories"></a>
## Shared mutable directories

`/home`, `/srv` and the default `/var` data are shared between trees.

<a id="common-mistakes"></a>
## Common mistakes

- `/.snapshots` inside `@_linux`.
- Missing `@boot_linux` or unsupported `/boot` layout.
- Putting GRUB outputs inside a snapshot that will be rolled back.
- Treating shared `/home`, `/srv` or `/var` as immutable.
- Running destructive tests on production disks.
