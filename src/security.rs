use crate::util;
use anyhow::{anyhow, bail, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub const CAP_NAMES: [&str; 41] = [
    "CHOWN", "DAC_OVERRIDE", "DAC_READ_SEARCH", "FOWNER", "FSETID", "KILL", "SETGID", "SETUID",
    "SETPCAP", "LINUX_IMMUTABLE", "NET_BIND_SERVICE", "NET_BROADCAST", "NET_ADMIN", "NET_RAW",
    "IPC_LOCK", "IPC_OWNER", "SYS_MODULE", "SYS_RAWIO", "SYS_CHROOT", "SYS_PTRACE", "SYS_PACCT",
    "SYS_ADMIN", "SYS_BOOT", "SYS_NICE", "SYS_RESOURCE", "SYS_TIME", "SYS_TTY_CONFIG", "MKNOD",
    "LEASE", "AUDIT_WRITE", "AUDIT_CONTROL", "SETFCAP", "MAC_OVERRIDE", "MAC_ADMIN", "SYSLOG",
    "WAKE_ALARM", "BLOCK_SUSPEND", "AUDIT_READ", "PERFMON", "BPF", "CHECKPOINT_RESTORE",
];

pub const DEFAULT_CAPS: [&str; 14] = [
    "CHOWN", "DAC_OVERRIDE", "FSETID", "FOWNER", "MKNOD", "NET_RAW", "SETGID", "SETUID", "SETFCAP",
    "SETPCAP", "NET_BIND_SERVICE", "SYS_CHROOT", "KILL", "AUDIT_WRITE",
];

fn last_cap() -> u32 {
    fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(40)
}

fn cap_index(name: &str) -> Result<u32> {
    let n = name.trim().to_ascii_uppercase();
    let n = n.strip_prefix("CAP_").unwrap_or(&n);
    CAP_NAMES
        .iter()
        .position(|c| *c == n)
        .map(|i| i as u32)
        .ok_or_else(|| anyhow!("unknown capability: {:?}", name))
}

pub fn capability_set(privileged: bool, add: &[String], drop: &[String]) -> Result<u64> {
    let last = last_cap();
    let all: u64 = if last >= 63 { u64::MAX } else { (1u64 << (last + 1)) - 1 };
    if privileged {
        return Ok(all);
    }
    let mut set = 0u64;
    for c in DEFAULT_CAPS {
        set |= 1 << cap_index(c)?;
    }
    for c in add {
        if c.eq_ignore_ascii_case("ALL") {
            set = all;
        } else {
            set |= 1 << cap_index(c)?;
        }
    }
    for c in drop {
        if c.eq_ignore_ascii_case("ALL") {
            set = 0;
        } else {
            set &= !(1 << cap_index(c)?);
        }
    }
    Ok(set & all)
}

pub fn drop_bounding(set: u64) -> Result<()> {
    for cap in 0..=last_cap() {
        if set & (1 << cap) == 0 {
            util::check(
                unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) },
                "drop bounding capability",
            )?;
        }
    }
    Ok(())
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

pub fn set_caps(set: u64) -> Result<()> {
    let hdr = CapHeader { version: 0x20080522, pid: 0 };
    let lo = set as u32;
    let hi = (set >> 32) as u32;
    let data = [
        CapData { effective: lo, permitted: lo, inheritable: 0 },
        CapData { effective: hi, permitted: hi, inheritable: 0 },
    ];
    util::check(
        unsafe { libc::syscall(libc::SYS_capset, &hdr as *const CapHeader, data.as_ptr()) as i32 },
        "capset",
    )?;
    Ok(())
}

#[repr(C)]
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

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JEQ_K: u16 = 0x15;
const BPF_JSET_K: u16 = 0x45;
const BPF_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;
const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ERRNO: u32 = 0x0005_0000;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;

#[cfg(target_arch = "x86_64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 320;
#[cfg(target_arch = "aarch64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;

fn denied_syscalls() -> Vec<libc::c_long> {
    #[allow(unused_mut)]
    let mut v = vec![
        libc::SYS_kexec_load,
        SYS_KEXEC_FILE_LOAD,
        libc::SYS_add_key,
        libc::SYS_keyctl,
        libc::SYS_request_key,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_acct,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_clock_adjtime,
        libc::SYS_userfaultfd,
        libc::SYS_lookup_dcookie,
        libc::SYS_quotactl,
        libc::SYS_syslog,
        libc::SYS_vhangup,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_reboot,
        libc::SYS_fsopen,
        libc::SYS_fsmount,
        libc::SYS_fsconfig,
        libc::SYS_fspick,
        libc::SYS_move_mount,
        libc::SYS_open_tree,
        libc::SYS_mount_setattr,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_ptrace,
        libc::SYS_kcmp,
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([
        libc::SYS_iopl,
        libc::SYS_ioperm,
        libc::SYS_uselib,
        libc::SYS_ustat,
        libc::SYS_sysfs,
        libc::SYS__sysctl,
        libc::SYS_umount2,
    ]);
    v
}

pub fn install_seccomp(caps: u64) -> Result<()> {
    let has = |name: &str| cap_index(name).map(|i| caps & (1 << i) != 0).unwrap_or(false);
    let sys_admin = has("SYS_ADMIN");
    let ptrace = has("SYS_PTRACE");
    let mut denied: Vec<libc::c_long> = denied_syscalls();
    if sys_admin {
        denied.retain(|n| {
            ![
                libc::SYS_mount,
                libc::SYS_umount2,
                libc::SYS_unshare,
                libc::SYS_setns,
                libc::SYS_pivot_root,
                libc::SYS_fsopen,
                libc::SYS_fsmount,
                libc::SYS_fsconfig,
                libc::SYS_fspick,
                libc::SYS_move_mount,
                libc::SYS_open_tree,
                libc::SYS_mount_setattr,
                libc::SYS_quotactl,
                libc::SYS_lookup_dcookie,
                libc::SYS_bpf,
                libc::SYS_perf_event_open,
                libc::SYS_name_to_handle_at,
            ]
            .contains(n)
        });
    }
    if ptrace || util::kernel_at_least(4, 8) {
        denied.retain(|n| *n != libc::SYS_ptrace);
    }
    if ptrace {
        denied.retain(|n| {
            ![libc::SYS_process_vm_readv, libc::SYS_process_vm_writev, libc::SYS_kcmp].contains(n)
        });
    }
    if has("SYS_TIME") {
        denied.retain(|n| {
            ![libc::SYS_settimeofday, libc::SYS_clock_settime, libc::SYS_clock_adjtime].contains(n)
        });
    }
    if has("SYS_MODULE") {
        denied.retain(|n| {
            ![libc::SYS_init_module, libc::SYS_finit_module, libc::SYS_delete_module].contains(n)
        });
    }
    denied.sort();
    denied.dedup();

    let eperm = RET_ERRNO | libc::EPERM as u32;
    let mut p: Vec<SockFilter> = Vec::new();
    let ins = |code, jt, jf, k| SockFilter { code, jt, jf, k };
    p.push(ins(BPF_LD_W_ABS, 0, 0, 4));
    p.push(ins(BPF_JEQ_K, 1, 0, AUDIT_ARCH));
    p.push(ins(BPF_RET_K, 0, 0, eperm));
    p.push(ins(BPF_LD_W_ABS, 0, 0, 0));
    #[cfg(target_arch = "x86_64")]
    {
        p.push(ins(BPF_JGE_K, 0, 1, 0x4000_0000));
        p.push(ins(BPF_RET_K, 0, 0, eperm));
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = BPF_JGE_K;
    for nr in &denied {
        p.push(ins(BPF_JEQ_K, 0, 1, *nr as u32));
        p.push(ins(BPF_RET_K, 0, 0, eperm));
    }
    p.push(ins(BPF_JEQ_K, 0, 1, libc::SYS_clone3 as u32));
    p.push(ins(BPF_RET_K, 0, 0, RET_ERRNO | libc::ENOSYS as u32));
    if !sys_admin {
        p.push(ins(BPF_JEQ_K, 0, 4, libc::SYS_clone as u32));
        p.push(ins(BPF_LD_W_ABS, 0, 0, 16));
        p.push(ins(BPF_JSET_K, 0, 1, 0x7E02_0000));
        p.push(ins(BPF_RET_K, 0, 0, eperm));
        p.push(ins(BPF_RET_K, 0, 0, RET_ALLOW));
    }
    p.push(ins(BPF_RET_K, 0, 0, RET_ALLOW));
    let prog = SockFprog { len: p.len() as u16, filter: p.as_ptr() };
    util::check(
        unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                &prog as *const SockFprog as libc::c_ulong,
                0,
                0,
            )
        },
        "install seccomp filter",
    )?;
    Ok(())
}

pub struct User {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: String,
}

fn parse_db(path: &str) -> Vec<Vec<String>> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| l.split(':').map(String::from).collect())
        .collect()
}

fn passwd_ids(passwd: &str, matches: impl Fn(&str, u32) -> bool) -> Option<(u32, u32)> {
    passwd.lines().map(str::trim).filter(|l| !l.is_empty()).find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        let id = |i: usize| fields.get(i).and_then(|f| f.parse().ok()).unwrap_or(0);
        matches(fields[0], id(2)).then(|| (id(2), id(3)))
    })
}

fn require_getent(root: &Path) -> Result<()> {
    for dir in ["usr/local/sbin", "usr/local/bin", "usr/sbin", "usr/bin", "sbin", "bin"] {
        let binary = crate::mounts::secure_join(root, &format!("{}/getent", dir));
        if !fs::metadata(&binary).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
            continue;
        }
        if binary.file_name().is_some_and(|n| n == "getent") {
            return Ok(());
        }
        let resolved = Path::new("/").join(binary.strip_prefix(root)?);
        bail!("unable to find getent command: Binary \"getent\" does not resolve to a binary of that name in $PATH ({:?})", resolved.display().to_string());
    }
    bail!("unable to find getent command: exec: \"getent\": executable file not found in $PATH")
}

pub fn archive_owner(root: &Path, user: &str) -> Result<(u32, u32)> {
    let passwd = fs::read_to_string(crate::mounts::secure_join(root, "etc/passwd")).unwrap_or_default();
    if let Some(ids) = passwd_ids(&passwd, |name, _| name == user) {
        return Ok(ids);
    }
    require_getent(root)?;
    user.parse()
        .ok()
        .and_then(|wanted: u32| passwd_ids(&passwd, |_, uid| uid == wanted))
        .ok_or_else(|| anyhow!("getent unable to find entry {:?} in passwd database", user))
}

pub fn resolve_user(spec: &str, group_add: &[String]) -> Result<User> {
    let passwd = parse_db("/etc/passwd");
    let groups = parse_db("/etc/group");
    let (u, g) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let u = if u.is_empty() { "0" } else { u };
    let entry = passwd.iter().find(|e| {
        e.len() >= 7 && (e[0] == u || (u.parse::<u32>().is_ok() && e[2] == u))
    });
    let (uid, mut gid, home, uname) = match (entry, u.parse::<u32>()) {
        (Some(e), _) => (
            e[2].parse().unwrap_or(0),
            e[3].parse().unwrap_or(0),
            e[5].clone(),
            e[0].clone(),
        ),
        (None, Ok(n)) => (n, 0, "/".to_string(), String::new()),
        (None, Err(_)) => bail!("unable to find user {}: no matching entries in passwd file", u),
    };
    if let Some(g) = g {
        gid = match g.parse::<u32>() {
            Ok(n) => n,
            Err(_) => groups
                .iter()
                .find(|e| e.len() >= 3 && e[0] == g)
                .and_then(|e| e[2].parse().ok())
                .ok_or_else(|| anyhow!("unable to find group {}: no matching entries in group file", g))?,
        };
    }
    let mut sup: Vec<u32> = vec![gid];
    if g.is_none() && !uname.is_empty() {
        for e in &groups {
            if e.len() >= 4 && e[3].split(',').any(|m| m == uname) {
                if let Ok(n) = e[2].parse() {
                    sup.push(n);
                }
            }
        }
    }
    for ga in group_add {
        let n = match ga.parse::<u32>() {
            Ok(n) => n,
            Err(_) => groups
                .iter()
                .find(|e| e.len() >= 3 && &e[0] == ga)
                .and_then(|e| e[2].parse().ok())
                .ok_or_else(|| anyhow!("unable to find group {}", ga))?,
        };
        sup.push(n);
    }
    sup.dedup();
    Ok(User { uid, gid, groups: sup, home: if home.is_empty() { "/".into() } else { home } })
}

pub fn switch_user(u: &User) -> Result<()> {
    util::check(
        unsafe { libc::setgroups(u.groups.len(), u.groups.as_ptr() as *const libc::gid_t) },
        "setgroups",
    )?;
    util::check(unsafe { libc::setresgid(u.gid, u.gid, u.gid) }, "setgid")?;
    util::check(unsafe { libc::setresuid(u.uid, u.uid, u.uid) }, "setuid")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    enum Getent {
        Absent,
        Binary,
        LinkToMultiCall,
    }

    fn moby_owner(user: &str, passwd: &[(&str, u32, u32)], getent: Getent) -> std::result::Result<(u32, u32), String> {
        if let Some(e) = passwd.iter().find(|e| e.0 == user) {
            return Ok((e.1, e.2));
        }
        match getent {
            Getent::Absent => Err("unable to find getent command: exec: \"getent\": executable file not found in $PATH".into()),
            Getent::LinkToMultiCall => Err("unable to find getent command: Binary \"getent\" does not resolve to a binary of that name in $PATH (\"/bin/multicall\")".into()),
            Getent::Binary => {
                let numeric = !user.is_empty() && user.bytes().all(|b| b.is_ascii_digit());
                passwd
                    .iter()
                    .find(|e| numeric && user.parse() == Ok(e.1))
                    .map(|e| (e.1, e.2))
                    .ok_or_else(|| format!("getent unable to find entry \"{}\" in passwd database", user))
            }
        }
    }

    fn container_root(passwd: &[(&str, u32, u32)], getent: Getent) -> std::path::PathBuf {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = std::env::temp_dir().join(format!("fast-docker-owner-{}", util::random_id()));
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        let lines: String = passwd.iter().map(|(n, u, g)| format!("{}:x:{}:{}::/:/bin/sh\n", n, u, g)).collect();
        std::fs::write(root.join("etc/passwd"), lines).unwrap();
        std::fs::write(root.join("etc/group"), "app:x:77:\nstaff:x:50:app,guest\n").unwrap();
        let executable = |path: &str| {
            std::fs::write(root.join(path), "").unwrap();
            std::fs::set_permissions(root.join(path), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        match getent {
            Getent::Absent => {}
            Getent::Binary => executable("usr/bin/getent"),
            Getent::LinkToMultiCall => {
                executable("bin/multicall");
                symlink("/bin/multicall", root.join("usr/bin/getent")).unwrap();
            }
        }
        root
    }

    proptest::proptest! {
        #[test]
        fn archive_owner_follows_moby(
            passwd in proptest::collection::vec((proptest::sample::select(vec!["root", "app", "guest", "1000"]), proptest::sample::select(vec![0u32, 405, 1000, 1001]), proptest::sample::select(vec![0u32, 50, 100])), 0..4),
            name in proptest::sample::select(vec!["root", "app", "guest", "nosuch", "0", "405", "1000", "1001", "4242"]),
            group in proptest::sample::select(vec!["", ":0", ":1000", ":app", ":staff", ":nosuch"]),
            getent in proptest::sample::select(vec![Getent::Absent, Getent::Binary, Getent::LinkToMultiCall]),
        ) {
            let user = format!("{}{}", name, group);
            let root = container_root(&passwd, getent);
            let actual = archive_owner(&root, &user).map_err(|e| e.to_string());
            std::fs::remove_dir_all(&root).unwrap();
            proptest::prop_assert_eq!(actual, moby_owner(&user, &passwd, getent));
        }
    }

    #[test]
    fn caps() {
        let s = capability_set(false, &[], &[]).unwrap();
        assert_eq!(s, 0xa80425fb);
        let s = capability_set(false, &["NET_ADMIN".into()], &["MKNOD".into()]).unwrap();
        assert!(s & (1 << 12) != 0);
        assert!(s & (1 << 27) == 0);
        let s = capability_set(false, &[], &["ALL".into()]).unwrap();
        assert_eq!(s, 0);
        assert!(capability_set(false, &["BOGUS".into()], &[]).is_err());
    }
}
