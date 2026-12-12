use crate::container::{Container, Mount, Spec};
use crate::image;
use crate::transfer::tempfile_path::TempPath;
use crate::util;
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::ffi::CString;
use std::fs;
use std::io::Write;

pub const DEFAULT_SCANNER: &str = "docker/buildkit-syft-scanner:stable-1";
pub const INTERNAL_PREFIX: &str = "fast-docker-internal/";
const SCAN_SOURCE: &str = "/run/src/core";
const SCAN_DESTINATION: &str = "/run/out";

fn internal_name(scanner: &str) -> String {
    format!("{}{}", INTERNAL_PREFIX, scanner.rsplit('/').next().unwrap_or(scanner))
}

fn scanner_image(scanner: &str, out: &mut dyn Write) -> Result<String> {
    if let Some(id) = image::resolve(scanner)? {
        return Ok(id);
    }
    let hidden = internal_name(scanner);
    if let Some(id) = image::resolve(&hidden)? {
        return Ok(id);
    }
    let id = crate::ops::ensure_image(scanner, "missing", None, out)?;
    image::tag(&id, &hidden)?;
    if let Some(key) = crate::reference::Reference::parse(scanner)?.tagged_key() {
        image::untag(&key)?;
    }
    Ok(id)
}

struct OverlayMount(std::path::PathBuf);

impl Drop for OverlayMount {
    fn drop(&mut self) {
        if let Ok(p) = CString::new(self.0.to_string_lossy().as_bytes()) {
            unsafe { libc::umount2(p.as_ptr(), libc::MNT_DETACH) };
        }
    }
}

fn mount_image(image_id: &str, work: &std::path::Path) -> Result<OverlayMount> {
    let img = image::load(image_id)?;
    let lower: Vec<String> = img.overlay_lowers().iter().map(|d| image::layer_dir(&format!("sha256:{}", d)).to_string_lossy().to_string()).collect();
    let (root, upper, scratch) = (work.join("root"), work.join("upper"), work.join("work"));
    for d in [&root, &upper, &scratch] {
        fs::create_dir_all(d)?;
    }
    let lowerdirs = if lower.is_empty() {
        let empty = work.join("empty");
        fs::create_dir_all(&empty)?;
        empty.to_string_lossy().to_string()
    } else {
        lower.join(":")
    };
    let opts = CString::new(format!("lowerdir={},upperdir={},workdir={}", lowerdirs, upper.display(), scratch.display()))?;
    let target = CString::new(root.to_string_lossy().as_bytes())?;
    let fstype = CString::new("overlay")?;
    if unsafe { libc::mount(fstype.as_ptr(), target.as_ptr(), fstype.as_ptr(), 0, opts.as_ptr() as *const libc::c_void) } != 0 {
        bail!("mount image for SBOM scan: {}", util::errno());
    }
    Ok(OverlayMount(root))
}

pub fn scan(image_id: &str, scanner: &str, out: &mut dyn Write) -> Result<Vec<Value>> {
    let scanner_id = scanner_image(scanner, out)?;
    let scanner_cfg = image::load(&scanner_id)?.config.config;
    let work = TempPath::new()?;
    fs::create_dir_all(work.path())?;
    let rootfs = mount_image(image_id, work.path())?;
    let dest = work.path().join("out");
    fs::create_dir_all(&dest)?;
    let mut env = scanner_cfg.env.clone().unwrap_or_default();
    env.push(format!("BUILDKIT_SCAN_SOURCE={}", SCAN_SOURCE));
    env.push(format!("BUILDKIT_SCAN_DESTINATION={}", SCAN_DESTINATION));
    let id = util::random_id();
    let spec = Spec {
        image: scanner.to_string(),
        image_id: scanner_id,
        entrypoint: scanner_cfg.entrypoint.clone().unwrap_or_default(),
        cmd: scanner_cfg.cmd.clone().unwrap_or_default(),
        env,
        working_dir: scanner_cfg.working_dir.clone(),
        hostname: id[..12].to_string(),
        network: "none".into(),
        log_driver: "none".into(),
        restart_policy: "no".into(),
        mounts: vec![
            Mount { kind: "bind".into(), source: rootfs.0.to_string_lossy().to_string(), destination: SCAN_SOURCE.into(), readonly: true, ..Default::default() },
            Mount { kind: "bind".into(), source: dest.to_string_lossy().to_string(), destination: SCAN_DESTINATION.into(), readonly: false, ..Default::default() },
        ],
        ..Default::default()
    };
    let mut c = Container { id: id.clone(), name: format!("fast-docker-sbom-{}", &id[..12]), created: util::now_nanos(), spec, ..Default::default() };
    c.create()?;
    let result = (|| -> Result<i32> {
        let l = crate::runtime::launch(&mut c)?;
        let mut fds: Vec<i32> = [l.stdout_r, l.stderr_r].into_iter().flatten().collect();
        let mut buf = vec![0u8; 32 * 1024];
        while !fds.is_empty() {
            let mut pfds: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
            if unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) } < 0 {
                continue;
            }
            for p in pfds.iter().filter(|p| p.revents != 0) {
                match util::read_fd(p.fd, &mut buf) {
                    Ok(n) if n > 0 => {
                        let _ = out.write_all(&buf[..n]);
                    }
                    _ => {
                        util::close(p.fd);
                        fds.retain(|fd| *fd != p.fd);
                    }
                }
            }
        }
        Ok(crate::exec::reap(l.pid))
    })();
    crate::cgroup::remove(&c.id);
    let _ = crate::container::remove_dir(&c);
    let code = result?;
    if code != 0 {
        bail!("SBOM scanner {} exited with code {}", scanner, code);
    }
    let mut files: Vec<_> = fs::read_dir(&dest)?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    files.sort();
    files.iter().map(|p| util::read_json::<Value>(p).map_err(|e| anyhow!("read SBOM {}: {}", p.display(), e))).collect()
}
