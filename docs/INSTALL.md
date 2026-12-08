# Installing AbyssBSD

This puts AbyssBSD on a disk of its own: the FreeBSD 15.1 base system as FreeBSD's installer leaves
it, with AbyssBSD's loader and kernel in place of FreeBSD's. There is no graphical installer yet
([INSTALLER.md](INSTALLER.md) is its design).

`cargo xtask --remote install-test` runs the commands in the blocks marked `sh install` below, in
order, against an empty disk, and then boots it. A change to a step here is a change to what is
tested.

## 1. What you need

- **A machine to install on:** 64-bit x86 or Arm with UEFI and ACPI, and no BIOS compatibility
  mode. Turn Secure Boot off. See [SUPPORTED-HARDWARE.md](SUPPORTED-HARDWARE.md).
- **A disk you can erase.** Everything on it is lost.
- **A running FreeBSD 15.1 system** to build and install from, as root, with the target disk
  attached. It can be on the target machine (installing to a second disk) or on another (installing
  to a disk in a USB enclosure).

## 2. Build the image

As root, once:

```sh
pkg install rustup-init git
```

Then as your own user (`sh` or `bash`; the tree pins its own toolchain):

```sh
rustup-init -y --default-toolchain none
. "$HOME/.cargo/env"
git clone https://github.com/JamesKane/AbyssBSD-Rust.git abyss
cd abyss
cargo xtask image --arch x86_64 --release --root release
```

For an Arm machine, use `--arch aarch64`. The build downloads FreeBSD's `base.txz`, checks it, and
writes `build/<arch>/disk-release.img`. It prints the path.

## 3. Choose the disk

Everything from here is run as root, from the tree's directory (`su` keeps you there).

```sh
geom disk list          # names, sizes, and serial numbers
gpart show -l           # what is on each
```

Set these for the steps below. `DISK` is the whole disk (`nda1`, `ada1`, `da0`), never a partition.
**Check it against its serial number.** `SWAPSIZE` is the swap partition's size.

```sh
DISK=nda1
IMAGE=$PWD/build/x86_64/disk-release.img
SWAPSIZE=8g
```

If the disk already holds a partition table, destroy it. This is the step that loses its data:

```sh
gpart destroy -F $DISK
```

## 4. Partition it

A 512 MiB EFI system partition, swap, and the root in the rest of the disk:

```sh install
gpart create -s gpt $DISK
gpart add -a 1m -t efi -s 512m -l abyssefi $DISK
gpart add -a 1m -t freebsd-swap -s $SWAPSIZE -l abyssswap $DISK
gpart add -a 1m -t freebsd-ufs -l abyssroot $DISK
```

The labels `abyssefi` and `abyssroot` are what the installed `/etc/fstab` names. They differ from
FreeBSD's own (`efiboot0`, `rootfs0`), so the two can share a machine.

## 5. Copy the system onto it

The image's two partitions go into the first and third. The root then grows to fill its partition
is brought up to date by a full check (the image's maker records no directory depths), and gets
soft-updates journaling, which FreeBSD's installer turns on too:

```sh install
md=$(mdconfig -a -t vnode -o readonly -f $IMAGE)
dd if=/dev/${md}p1 of=/dev/${DISK}p1 bs=1m
dd if=/dev/${md}p2 of=/dev/${DISK}p3 bs=1m
mdconfig -d -u $md
growfs -y /dev/${DISK}p3
fsck_ffs -f -p /dev/${DISK}p3
tunefs -j enable /dev/${DISK}p3
```

## 6. Configure it

Mount the new root:

```sh install
mkdir -p /mnt/abyss
mount /dev/${DISK}p3 /mnt/abyss
```

Give root a password. The base system's root has none. `pw` asks for it:

```sh install
pw -R /mnt/abyss usermod root -h 0
```

The host's name, DHCP on every network interface, and `sshd`. Change what you want otherwise. These
are FreeBSD's `rc.conf` variables:

```sh install
sysrc -f /mnt/abyss/etc/rc.conf hostname=abyss ifconfig_DEFAULT=DHCP sshd_enable=YES
echo "/dev/gpt/abyssswap	none	swap	sw	0	0" >> /mnt/abyss/etc/fstab
```

Optional:

- **Time zone** (UTC otherwise): `cp /mnt/abyss/usr/share/zoneinfo/Europe/London /mnt/abyss/etc/localtime`
- **An ssh key for root** (`sshd` refuses root's password):

  ```sh
  mkdir -m 700 /mnt/abyss/root/.ssh
  cp /home/you/.ssh/id_ed25519.pub /mnt/abyss/root/.ssh/authorized_keys
  chmod 600 /mnt/abyss/root/.ssh/authorized_keys
  echo 'sshd_flags="-o PermitRootLogin=prohibit-password"' >> /mnt/abyss/etc/rc.conf
  ```

- **A user of your own:** `pw -R /mnt/abyss useradd -n you -m -G wheel -h 0`

Then:

```sh install
umount /mnt/abyss
```

## 7. Boot it

**If it is the machine's only system,** move the disk in (or leave it) and power on. The firmware
starts `EFI/BOOT/BOOTX64.EFI` (`BOOTAA64.EFI` on Arm) from the new partition.

**If another system stays on the machine,** add a boot entry and try it once with `BootNext`, so
that a failure falls back to what booted before. From FreeBSD on that machine:

```sh
efibootmgr                                   # note BootOrder
mount -t msdosfs /dev/${DISK}p1 /mnt/abyss
efibootmgr -c -a -L AbyssBSD -l /mnt/abyss/EFI/BOOT/BOOTX64.EFI
umount /mnt/abyss
efibootmgr -o <the BootOrder you noted>      # -c may have put the new entry first
efibootmgr -n -b <the new entry's number>
shutdown -r now
```

Log in as root. `uname -s` says `FreeBSD`, so that FreeBSD's software runs; `uname -v` says
`AbyssBSD`.

## 8. After installing

- **Packages:** `pkg` works as on FreeBSD 15.1, against FreeBSD's repositories.
- **Boot options** are one line in `/boot/efi/EFI/ABYSS/CMDLINE`. The image's is
  `boot_multicons=YES boot_serial=YES` (the screen and the first serial port).
- **A new kernel** goes to `/boot/kernel/kernel`. Keep the old one beside it. There is no boot
  menu yet: to go back, mount the root from another system and copy it into place.
- **Where AbyssBSD differs from FreeBSD:** [compat-deviations.md](compat-deviations.md).

## 9. When it does not boot

- **A machine with no serial port:** the loader saves the previous boot's kernel messages to
  `EFI/ABYSS/PREVLOG.TXT` on the EFI partition. Read it from the other system.
- **A black screen or a reset on a machine with a recent Radeon card:** add
  `hw.drmn.kms=0 hw.drmn.debug=0` to the command line. The display driver was written for one
  integrated Radeon only.
- **The root is not found:** the kernel mounts what `/etc/fstab` on the root names for `/`. Check
  that the label there matches the partition's (`gpart show -l`).
