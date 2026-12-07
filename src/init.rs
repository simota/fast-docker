use crate::util;
use anyhow::Result;
use std::fs;
use std::path::PathBuf;

const DOCKER_INIT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/docker-init"));

pub fn binary() -> Result<PathBuf> {
    let p = util::root().join("bin").join("docker-init");
    if fs::metadata(&p).map(|m| m.len() != DOCKER_INIT.len() as u64).unwrap_or(true) || fs::read(&p)? != DOCKER_INIT {
        fs::create_dir_all(p.parent().expect("bin dir"))?;
        util::write_atomic(&p, DOCKER_INIT)?;
        fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    }
    Ok(p)
}
