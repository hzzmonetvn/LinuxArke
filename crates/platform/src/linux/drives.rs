//! Linux drive enumeration, space queries, SSD/network/optical detection, eject, and
//! mount-table watching.

use std::collections::{HashMap, HashSet};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use parking_lot::Mutex;

use crate::DriveEvent;
use crate::error::EjectError;
use crate::types::VolumeInfo;

/// Removable devices explicitly ejected or already auto-mount-attempted in this plug session.
/// Cleared automatically when the device disappears from `lsblk` (unplugged).
static EJECTED_DEVICES: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static ATTEMPTED_MOUNTS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// A mounted drive or network share suitable for display and drive queries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountedDrive {
    /// Mount point path (e.g. `/` or `/run/media/user/USB`).
    pub mount_point: PathBuf,
    /// Human-readable label (volume label, model, or mount folder name).
    pub label: String,
    /// Block device path (e.g. `/dev/sda3`) or network source.
    pub source: String,
    /// Parent disk device path for power-off (`udisksctl power-off`), if known.
    pub parent_disk: Option<String>,
    /// Filesystem type (`btrfs`, `ext4`, `ntfs3`, `cifs`, ...).
    pub fs_type: String,
    /// Whether this is a removable / hotplug drive (USB, SD, optical).
    pub removable: bool,
    /// Whether this is a network mount (`nfs`, `cifs`, `sshfs`, ...).
    pub remote: bool,
    /// Whether this is an optical drive (`/dev/sr*`).
    pub optical: bool,
}

#[derive(Clone, Debug)]
struct LsblkEntry {
    parent_disk: String,
    label: Option<String>,
    model: Option<String>,
    removable: bool,
    tran: Option<String>,
    dev_type: String,
    fs_type: Option<String>,
    mounted: bool,
}

const PSEUDO_FS: &[&str] = &[
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fuse.gvfsd-fuse",
    "fuse.lxcfs",
    "fuse.portal",
    "fuse.squashfuse",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nsfs",
    "overlay",
    "proc",
    "pstore",
    "ramfs",
    "rpc_pipefs",
    "securityfs",
    "squashfs",
    "sysfs",
    "tmpfs",
    "tracefs",
];

const NET_FS: &[&str] = &[
    "9p",
    "cifs",
    "davfs",
    "fuse.davfs",
    "fuse.rclone",
    "fuse.sshfs",
    "nfs",
    "nfs4",
    "smb3",
    "smbfs",
    "sshfs",
];

/// Decodes `\040`-style octal escapes used in `/proc/self/mountinfo`.
fn unescape_mount_field(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && let Ok(oct) = std::str::from_utf8(&bytes[i + 1..i + 4])
            && let Ok(val) = u8::from_str_radix(oct, 8)
        {
            out.push(val);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Clone, Debug)]
struct RawMount {
    mount_point: PathBuf,
    fs_type: String,
    source: String,
}

fn parse_mountinfo_text(text: &str) -> Vec<RawMount> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let left_fields: Vec<&str> = left.split(' ').collect();
        let Some(mp_raw) = left_fields.get(4) else {
            continue;
        };
        let mut right_fields = right.split(' ');
        let Some(fs_type) = right_fields.next() else {
            continue;
        };
        let Some(source) = right_fields.next() else {
            continue;
        };
        out.push(RawMount {
            mount_point: PathBuf::from(unescape_mount_field(mp_raw)),
            fs_type: fs_type.to_owned(),
            source: unescape_mount_field(source),
        });
    }
    out
}

fn read_lsblk() -> HashMap<String, LsblkEntry> {
    let mut map = HashMap::new();
    let Ok(out) = Command::new("lsblk")
        .args([
            "-J",
            "-b",
            "-o",
            "NAME,PATH,TYPE,FSTYPE,LABEL,RM,TRAN,HOTPLUG,MODEL,MOUNTPOINT",
        ])
        .output()
    else {
        return map;
    };
    if !out.status.success() {
        return map;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return map;
    };
    let Some(devs) = val.get("blockdevices").and_then(|v| v.as_array()) else {
        return map;
    };
    for dev in devs {
        collect_lsblk_node(dev, None, None, false, None, &mut map);
    }
    map
}

fn collect_lsblk_node(
    node: &serde_json::Value,
    parent_disk: Option<&str>,
    parent_tran: Option<&str>,
    parent_rm: bool,
    parent_model: Option<&str>,
    out: &mut HashMap<String, LsblkEntry>,
) {
    let path = node
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let label = node
        .get("label")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let tran = node
        .get("tran")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| parent_tran.map(str::to_owned));
    let model = node
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| parent_model.map(str::to_owned));
    let rm = node
        .get("rm")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || node
            .get("hotplug")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        || tran.as_deref() == Some("usb")
        || parent_rm;
    let disk = parent_disk
        .map(str::to_owned)
        .unwrap_or_else(|| path.clone());
    let dev_type = node
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let fs_type = node
        .get("fstype")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mounted = node
        .get("mountpoint")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if !path.is_empty() {
        out.insert(
            path,
            LsblkEntry {
                parent_disk: disk.clone(),
                label,
                model: model.clone(),
                removable: rm,
                tran: tran.clone(),
                dev_type,
                fs_type,
                mounted,
            },
        );
    }
    if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
        for child in children {
            collect_lsblk_node(
                child,
                Some(&disk),
                tran.as_deref(),
                rm,
                model.as_deref(),
                out,
            );
        }
    }
}

fn is_system_submount(mp: &Path) -> bool {
    let s = mp.to_string_lossy();
    s.starts_with("/boot")
        || s.starts_with("/sys")
        || s.starts_with("/proc")
        || s.starts_with("/dev")
        || s.starts_with("/run/credentials")
        || s.starts_with("/snap/")
}

fn is_appimage_mount(fs_type: &str, mp: &Path) -> bool {
    if !fs_type.starts_with("fuse.") {
        return false;
    }
    mp.starts_with("/tmp/.mount_")
        || mp
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(".mount_"))
}

/// Mounts unmounted removable/USB partitions via `udisksctl` once per plug-in, unless ejected.
fn mount_unmounted_removable(lsblk: &HashMap<String, LsblkEntry>) -> bool {
    {
        let mut ejected = EJECTED_DEVICES.lock();
        ejected.retain(|dev| lsblk.contains_key(dev));
        let mut attempted = ATTEMPTED_MOUNTS.lock();
        attempted.retain(|dev| lsblk.contains_key(dev));
    }
    let mut mounted_any = false;
    for (dev, entry) in lsblk {
        let is_usb_or_rm = entry.removable || entry.tran.as_deref() == Some("usb");
        let is_mountable_fs = entry
            .fs_type
            .as_deref()
            .is_some_and(|fs| fs != "swap" && fs != "crypto_LUKS");
        if !is_usb_or_rm
            || entry.mounted
            || !is_mountable_fs
            || !matches!(entry.dev_type.as_str(), "part" | "disk")
        {
            continue;
        }
        if EJECTED_DEVICES.lock().contains(dev) || !ATTEMPTED_MOUNTS.lock().insert(dev.clone()) {
            continue;
        }
        let mut ok = Command::new("udisksctl")
            .args(["mount", "-b", dev, "--no-user-interaction"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok && entry.fs_type.as_deref() == Some("ntfs") {
            // Dirty/hibernated NTFS volumes fail under default rw `ntfs3`; try `-o ro` once so
            // the user can still read files without spamming udev/udisks2.
            ok = Command::new("udisksctl")
                .args(["mount", "-b", dev, "-o", "ro", "--no-user-interaction"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
        }
        if ok {
            mounted_any = true;
        }
    }
    mounted_any
}

/// Lists mounted drives and network shares visible to the user.
pub fn mounted_drives() -> Vec<MountedDrive> {
    let mut lsblk = read_lsblk();
    if mount_unmounted_removable(&lsblk) {
        lsblk = read_lsblk();
    }
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    let mounts = parse_mountinfo_text(&text);
    let mut by_source: HashMap<String, RawMount> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for m in mounts {
        if PSEUDO_FS.contains(&m.fs_type.as_str()) || is_appimage_mount(&m.fs_type, &m.mount_point) {
            continue;
        }
        if m.mount_point != Path::new("/") && is_system_submount(&m.mount_point) {
            continue;
        }
        let dedup_key = if m.source.starts_with("/dev/") {
            m.source.clone()
        } else {
            format!("{}:{}", m.source, m.mount_point.display())
        };
        if let Some(existing) = by_source.get_mut(&dedup_key) {
            // Prefer `/` or the shortest mount path when a single device has subvolume mounts.
            if m.mount_point == Path::new("/")
                || (existing.mount_point != Path::new("/")
                    && m.mount_point.as_os_str().len() < existing.mount_point.as_os_str().len())
            {
                *existing = m;
            }
        } else {
            order.push(dedup_key.clone());
            by_source.insert(dedup_key, m);
        }
    }

    let mut out = Vec::new();
    let mut seen_paths = HashSet::new();
    for key in order {
        let Some(m) = by_source.remove(&key) else {
            continue;
        };
        if !seen_paths.insert(m.mount_point.clone()) {
            continue;
        }
        let remote = NET_FS.contains(&m.fs_type.as_str());
        let optical = m.source.starts_with("/dev/sr")
            || m.fs_type == "iso9660"
            || m.fs_type == "udf";
        let info = lsblk.get(&m.source);
        let removable = !remote
            && (optical
                || info.is_some_and(|i| i.removable || i.tran.as_deref() == Some("usb"))
                || m.mount_point.starts_with("/run/media")
                || m.mount_point.starts_with("/media"));
        let label = if let Some(lbl) = info.and_then(|i| i.label.clone()) {
            lbl
        } else if m.mount_point == Path::new("/") {
            info.and_then(|i| i.model.clone())
                .unwrap_or_else(|| "System".to_owned())
        } else {
            m.mount_point
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| info.and_then(|i| i.model.clone()))
                .unwrap_or_else(|| m.mount_point.display().to_string())
        };
        out.push(MountedDrive {
            mount_point: m.mount_point,
            label,
            source: m.source,
            parent_disk: info.map(|i| i.parent_disk.clone()),
            fs_type: m.fs_type,
            removable,
            remote,
            optical,
        });
    }
    out
}

/// Finds the mount entry containing `path` (longest matching mount point).
pub fn mount_for(path: &Path) -> Option<MountedDrive> {
    let mounts = mounted_drives();
    mounts
        .into_iter()
        .filter(|m| arke_core::path::is_same_or_inside(path, &m.mount_point))
        .max_by_key(|m| m.mount_point.as_os_str().len())
}

/// `(free_bytes, total_bytes)` for `path` via `libc::statvfs`.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c_path` is NUL-terminated and `stat` is a valid out buffer.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `statvfs` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    #[expect(
        clippy::useless_conversion,
        reason = "32-bit targets widen statvfs integer fields to u64"
    )]
    let total = u64::from(stat.f_blocks).saturating_mul(u64::from(frsize));
    #[expect(
        clippy::useless_conversion,
        reason = "32-bit targets widen statvfs integer fields to u64"
    )]
    let free = u64::from(stat.f_bavail).saturating_mul(u64::from(frsize));
    (total > 0).then_some((free, total))
}

/// Volume label, filesystem name and block size for `root`.
pub fn volume_info(root: &Path) -> Option<VolumeInfo> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let m = mount_for(root)?;
    let cluster = CString::new(root.as_os_str().as_bytes())
        .ok()
        .and_then(|c| {
            let mut stat = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
            // SAFETY: `c` is NUL-terminated and `stat` is valid.
            if unsafe { libc::statvfs(c.as_ptr(), stat.as_mut_ptr()) } == 0 {
                // SAFETY: `statvfs` succeeded.
                let stat = unsafe { stat.assume_init() };
                #[expect(
                    clippy::useless_conversion,
                    reason = "32-bit targets widen statvfs integer fields to u64"
                )]
                Some(u64::from(stat.f_bsize))
            } else {
                None
            }
        })
        .unwrap_or(0);
    Some(VolumeInfo {
        label: m.label,
        file_system: m.fs_type.to_uppercase(),
        cluster,
    })
}

/// Whether `path` sits on a network mount.
pub fn is_network_path(path: &Path) -> bool {
    mount_for(path).is_some_and(|m| m.remote)
}

/// Whether `path` sits on a local disk (not network or optical).
pub fn is_local_disk(path: &Path) -> bool {
    mount_for(path).is_some_and(|m| !m.remote && !m.optical)
}

/// Whether `path` sits on a non-removable local disk.
pub fn is_fixed_disk(path: &Path) -> bool {
    mount_for(path).is_some_and(|m| !m.remote && !m.removable && !m.optical)
}

/// Whether `root` is a removable or optical drive that can be ejected.
pub fn is_ejectable(root: &Path) -> bool {
    mount_for(root).is_some_and(|m| m.mount_point == root && (m.removable || m.optical))
}

/// Whether `root` is an optical drive.
pub fn is_optical(root: &Path) -> bool {
    mount_for(root).is_some_and(|m| m.mount_point == root && m.optical)
}

/// Physical backing device key for serializing queue operations.
pub fn drive_key(path: &Path) -> String {
    mount_for(path).map_or_else(String::new, |m| m.parent_disk.unwrap_or(m.source))
}

/// Whether `path` sits on an SSD (`queue/rotational == 0`).
pub fn solid_state(path: &Path) -> bool {
    let Some(m) = mount_for(path) else {
        return false;
    };
    let disk = m.parent_disk.unwrap_or(m.source);
    let Some(name) = disk.strip_prefix("/dev/") else {
        return false;
    };
    let base = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let candidates = [name, base];
    for dev in candidates {
        if let Ok(val) = std::fs::read_to_string(format!("/sys/block/{dev}/queue/rotational")) {
            return val.trim() == "0";
        }
    }
    false
}

/// Roots of fixed local drives.
pub fn fixed_drive_roots() -> Vec<PathBuf> {
    mounted_drives()
        .into_iter()
        .filter(|m| !m.remote && !m.removable && !m.optical)
        .map(|m| m.mount_point)
        .collect()
}

/// Roots of mounted network drives.
pub fn network_drive_roots() -> Vec<PathBuf> {
    mounted_drives()
        .into_iter()
        .filter(|m| m.remote)
        .map(|m| m.mount_point)
        .collect()
}

/// Unmounts and powers off a removable/optical drive via `udisksctl` (falling back to `umount`).
pub fn eject_drive(root: &Path) -> Result<(), EjectError> {
    let Some(m) = mount_for(root).filter(|m| m.mount_point == root) else {
        return Err(EjectError::NotFound);
    };
    if !m.removable && !m.optical {
        return Err(EjectError::NotDrive);
    }
    if m.source.starts_with("/dev/") {
        let unmount = Command::new("udisksctl")
            .args(["unmount", "-b", &m.source])
            .output();
        match unmount {
            Ok(out) if out.status.success() => {
                EJECTED_DEVICES.lock().insert(m.source);
                if let Some(disk) = m.parent_disk.as_deref() {
                    let _ = Command::new("udisksctl")
                        .args(["power-off", "-b", disk])
                        .output();
                }
                return Ok(());
            }
            Ok(out) => {
                let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                if msg.to_ascii_lowercase().contains("busy") {
                    return Err(EjectError::Busy);
                }
                if !msg.is_empty() {
                    return Err(EjectError::Shell(msg));
                }
            }
            Err(_) => {}
        }
    }
    let umount = Command::new("umount")
        .arg(root)
        .output()
        .map_err(|e| EjectError::Shell(e.to_string()))?;
    if umount.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&umount.stderr).trim().to_owned();
        if msg.to_ascii_lowercase().contains("busy") {
            Err(EjectError::Busy)
        } else {
            Err(EjectError::Shell(msg))
        }
    }
}

/// Watches `/proc/self/mountinfo` for mount/unmount events using `poll(POLLPRI | POLLERR)`,
/// and `udevadm monitor` for newly plugged USB block devices.
pub fn start_watch(tx: flume::Sender<DriveEvent>) {
    let udev_tx = tx.clone();
    crate::spawn_thread("drive-udev", move || {
        let Ok(mut child) = Command::new("udevadm")
            .args(["monitor", "--udev", "--subsystem-match=block"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        let Some(stdout) = child.stdout.take() else {
            return;
        };
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("UDEV")
                && (line.contains(" add ") || line.contains(" remove "))
                && udev_tx.send(DriveEvent::Changed).is_err()
            {
                let _ = child.kill();
                return;
            }
        }
    });
    crate::spawn_thread("drive-watch", move || {
        use std::os::fd::AsRawFd as _;
        let Ok(file) = std::fs::File::open("/proc/self/mountinfo") else {
            return;
        };
        let mut prev_mounts = mounted_drives();
        loop {
            let mut pfd = libc::pollfd {
                fd: file.as_raw_fd(),
                events: libc::POLLPRI | libc::POLLERR,
                revents: 0,
            };
            // SAFETY: `pfd` points to a valid local `pollfd` for 1 descriptor.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, -1) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let next_mounts = mounted_drives();
            for old in &prev_mounts {
                if !next_mounts
                    .iter()
                    .any(|n| n.mount_point == old.mount_point)
                {
                    if tx.send(DriveEvent::Leaving(old.mount_point.clone())).is_err() {
                        return;
                    }
                }
            }
            if tx.send(DriveEvent::Changed).is_err() {
                return;
            }
            prev_mounts = next_mounts;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mountinfo_escaped_spaces() {
        let sample = "42 1 0:35 /@ / rw,noatime - btrfs /dev/sda3 rw\n\
                      99 42 8:17 / /run/media/me/New\\040Volume rw - ntfs3 /dev/sdb1 rw\n";
        let parsed = parse_mountinfo_text(sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].mount_point, PathBuf::from("/run/media/me/New Volume"));
        assert_eq!(parsed[1].fs_type, "ntfs3");
        assert_eq!(parsed[1].source, "/dev/sdb1");
    }

    #[test]
    fn filters_appimage_fuse_mounts() {
        assert!(is_appimage_mount(
            "fuse.Ghost-Downloader-v4.6.1-Linux-x86_64.AppImage",
            Path::new("/tmp/.mount_Ghost-FoHCeJ")
        ));
        assert!(is_appimage_mount(
            "fuse.squashfuse",
            Path::new("/tmp/.mount_QDiskremp103")
        ));
        assert!(!is_appimage_mount(
            "fuseblk",
            Path::new("/run/media/me/New Volume")
        ));
    }
}
