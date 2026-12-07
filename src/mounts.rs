use crate::util::{self, check, cpath, cstr};
use anyhow::{anyhow, Context, Result};
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub fn mount(src: Option<&str>, target: &Path, fstype: Option<&str>, flags: libc::c_ulong, data: Option<&str>) -> Result<()> {
    let src_c = src.map(cstr);
    let fs_c = fstype.map(cstr);
    let data_c = data.map(cstr);
    let t = cpath(target);
    let r = unsafe {
        libc::mount(
            src_c.as_ref().map(|s| s.as_ptr()).unwrap_or(std::ptr::null()),
            t.as_ptr(),
            fs_c.as_ref().map(|s| s.as_ptr()).unwrap_or(std::ptr::null()),
            flags,
            data_c.as_ref().map(|s| s.as_ptr() as *const libc::c_void).unwrap_or(std::ptr::null()),
        )
    };
    if r != 0 {
        return Err(anyhow!(
            "mount {} on {} ({}): {}",
            src.unwrap_or("none"),
            target.display(),
            fstype.unwrap_or("bind"),
            util::errno()
        ));
    }
    Ok(())
}

pub fn bind(src: &Path, target: &Path, recursive: bool, readonly: bool) -> Result<()> {
    let s = src.to_string_lossy().to_string();
    let mut flags = libc::MS_BIND;
    if recursive {
        flags |= libc::MS_REC;
    }
    mount(Some(&s), target, None, flags, None)?;
    if readonly {
        mount(None, target, None, flags | libc::MS_REMOUNT | libc::MS_RDONLY, None)?;
    }
    Ok(())
}

pub fn secure_join(root: &Path, unsafe_path: &str) -> PathBuf {
    let mut parts: Vec<String> = Vec::new();
    let mut pending: Vec<String> = unsafe_path
        .split('/')
        .filter(|s| !s.is_empty())
        .rev()
        .map(String::from)
        .collect();
    let mut hops = 0;
    while let Some(comp) = pending.pop() {
        match comp.as_str() {
            "." => continue,
            ".." => {
                parts.pop();
                continue;
            }
            _ => {}
        }
        let mut candidate = root.to_path_buf();
        for p in &parts {
            candidate.push(p);
        }
        candidate.push(&comp);
        match fs::read_link(&candidate) {
            Ok(target) if hops < 255 => {
                hops += 1;
                let t = target.to_string_lossy().to_string();
                if t.starts_with('/') {
                    parts.clear();
                }
                for c in t.split('/').filter(|s| !s.is_empty()).rev() {
                    pending.push(c.to_string());
                }
            }
            _ => parts.push(comp),
        }
    }
    let mut out = root.to_path_buf();
    for p in parts {
        out.push(p);
    }
    out
}

pub fn ensure_target(target: &Path, is_dir: bool) -> Result<()> {
    if target.exists() {
        return Ok(());
    }
    if is_dir {
        fs::create_dir_all(target).with_context(|| format!("mkdir {}", target.display()))?;
    } else {
        if let Some(p) = target.parent() {
            fs::create_dir_all(p)?;
        }
        fs::File::create(target).with_context(|| format!("create {}", target.display()))?;
    }
    Ok(())
}

pub fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let md = fs::symlink_metadata(src)?;
    if md.file_type().is_symlink() {
        let t = fs::read_link(src)?;
        let _ = fs::remove_file(dst);
        std::os::unix::fs::symlink(t, dst)?;
    } else if md.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        fs::set_permissions(dst, fs::Permissions::from_mode(md.mode() & 0o7777))?;
    } else if md.is_file() {
        fs::copy(src, dst)?;
        fs::set_permissions(dst, fs::Permissions::from_mode(md.mode() & 0o7777))?;
    } else {
        return Ok(());
    }
    let c = cpath(dst);
    unsafe {
        libc::lchown(c.as_ptr(), md.uid(), md.gid());
    }
    Ok(())
}

pub fn pivot_root(new_root: &Path) -> Result<()> {
    let slash = cstr("/");
    let oldroot = check(unsafe { libc::open(slash.as_ptr(), libc::O_DIRECTORY | libc::O_RDONLY | libc::O_CLOEXEC) }, "open old root")?;
    let c = cpath(new_root);
    check(unsafe { libc::chdir(c.as_ptr()) }, "chdir rootfs")?;
    let dot = cstr(".");
    check(
        unsafe { libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()) as i32 },
        "pivot_root",
    )?;
    check(unsafe { libc::fchdir(oldroot) }, "fchdir old root")?;
    unsafe {
        libc::close(oldroot);
        libc::mount(std::ptr::null(), dot.as_ptr(), std::ptr::null(), libc::MS_SLAVE | libc::MS_REC, std::ptr::null());
    }
    check(unsafe { libc::umount2(dot.as_ptr(), libc::MNT_DETACH) }, "umount old root")?;
    check(unsafe { libc::chdir(slash.as_ptr()) }, "chdir /")?;
    Ok(())
}

pub fn symlink(target: &str, link: &Path) {
    let _ = std::os::unix::fs::symlink(target, link);
}

pub fn mknod_bind_dev(root: &Path, dev: &str) -> Result<()> {
    let target = root.join("dev").join(dev);
    fs::File::create(&target)?;
    bind(&Path::new("/dev").join(dev), &target, false, false)
}

pub fn cstring_vec(v: &[String]) -> Vec<CString> {
    v.iter().map(|s| cstr(s)).collect()
}
