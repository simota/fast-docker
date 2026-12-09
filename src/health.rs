use crate::container::Container;
use crate::exec::{self, ExecIo, ExecOpts};
use crate::util;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DEFAULT_INTERVAL: i64 = 30_000_000_000;
pub const DEFAULT_TIMEOUT: i64 = 30_000_000_000;
pub const DEFAULT_RETRIES: i64 = 3;
const MAX_LOG: usize = 5;
const MAX_OUTPUT: usize = 4096;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct HealthConfig {
    pub test: Vec<String>,
    pub interval: i64,
    pub timeout: i64,
    pub retries: i64,
    pub start_period: i64,
    pub start_interval: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct HealthLog {
    pub start: i128,
    pub end: i128,
    pub exit_code: i32,
    pub output: String,
}

impl HealthConfig {
    pub fn from_json(v: &Value) -> Option<HealthConfig> {
        if v.is_null() {
            return None;
        }
        Some(HealthConfig {
            test: v["Test"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
            interval: v["Interval"].as_i64().unwrap_or(0),
            timeout: v["Timeout"].as_i64().unwrap_or(0),
            retries: v["Retries"].as_i64().unwrap_or(0),
            start_period: v["StartPeriod"].as_i64().unwrap_or(0),
            start_interval: v["StartInterval"].as_i64().unwrap_or(0),
        })
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({"Test": self.test});
        for (k, n) in [("Interval", self.interval), ("Timeout", self.timeout), ("StartPeriod", self.start_period), ("StartInterval", self.start_interval), ("Retries", self.retries)] {
            if n != 0 {
                v[k] = json!(n);
            }
        }
        v
    }

    pub fn merged_over(&self, base: Option<&HealthConfig>) -> HealthConfig {
        let b = base.cloned().unwrap_or_default();
        HealthConfig {
            test: if self.test.is_empty() { b.test } else { self.test.clone() },
            interval: if self.interval > 0 { self.interval } else { b.interval },
            timeout: if self.timeout > 0 { self.timeout } else { b.timeout },
            retries: if self.retries > 0 { self.retries } else { b.retries },
            start_period: if self.start_period > 0 { self.start_period } else { b.start_period },
            start_interval: if self.start_interval > 0 { self.start_interval } else { b.start_interval },
        }
    }

    pub fn enabled(&self) -> bool {
        !self.test.is_empty() && self.test[0] != "NONE"
    }

    pub fn interval_ns(&self) -> i64 {
        if self.interval > 0 { self.interval } else { DEFAULT_INTERVAL }
    }

    pub fn timeout_ns(&self) -> i64 {
        if self.timeout > 0 { self.timeout } else { DEFAULT_TIMEOUT }
    }

    pub fn retries(&self) -> i64 {
        if self.retries > 0 { self.retries } else { DEFAULT_RETRIES }
    }

    pub fn command(&self) -> Vec<String> {
        match self.test.first().map(|s| s.as_str()) {
            Some("CMD") => self.test[1..].to_vec(),
            Some("CMD-SHELL") => vec!["/bin/sh".into(), "-c".into(), self.test[1..].join(" ")],
            _ => self.test.clone(),
        }
    }
}

pub fn parse_duration(s: &str) -> Result<i64> {
    let mut total: f64 = 0.0;
    let mut num = String::new();
    let mut chars = s.trim().chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let mut unit = c.to_string();
        if (c == 'm' || c == 'u' || c == 'n') && chars.peek() == Some(&'s') {
            unit.push(chars.next().unwrap());
        }
        let v: f64 = num.parse().map_err(|_| anyhow!("invalid duration {:?}", s))?;
        num.clear();
        total += v * match unit.as_str() {
            "h" => 3.6e12,
            "m" => 6e10,
            "s" => 1e9,
            "ms" => 1e6,
            "us" => 1e3,
            "ns" => 1.0,
            _ => return Err(anyhow!("invalid duration unit in {:?}", s)),
        };
    }
    if !num.is_empty() {
        return Err(anyhow!("missing unit in duration {:?}", s));
    }
    Ok(total as i64)
}

pub fn probe(id: &str, h: &HealthConfig) -> HealthLog {
    let start = util::now_nanos();
    let fail = |msg: String| HealthLog { start, end: util::now_nanos(), exit_code: -1, output: msg };
    let c = match Container::load(id) {
        Ok(c) => c,
        Err(e) => return fail(format!("{:#}", e)),
    };
    let opts = ExecOpts { cmd: h.command(), ..Default::default() };
    let p = match exec::spawn(&c, &opts, ExecIo::Pipes) {
        Ok(p) => p,
        Err(e) => return fail(crate::runtime::error_message(&e)),
    };
    let deadline = start + h.timeout_ns() as i128;
    let mut fds: Vec<i32> = [p.stdout_r, p.stderr_r].into_iter().flatten().collect();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut timed_out = false;
    while !fds.is_empty() {
        let remaining = ((deadline - util::now_nanos()) / 1_000_000).max(0) as i32;
        if remaining == 0 {
            timed_out = true;
            break;
        }
        let mut pfds: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
        if unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, remaining) } <= 0 {
            continue;
        }
        let mut done = Vec::new();
        for pf in &pfds {
            if pf.revents == 0 {
                continue;
            }
            match util::read_fd(pf.fd, &mut buf) {
                Ok(n) if n > 0 => {
                    if out.len() < MAX_OUTPUT {
                        out.extend_from_slice(&buf[..n.min(MAX_OUTPUT - out.len())]);
                    }
                }
                _ => done.push(pf.fd),
            }
        }
        fds.retain(|fd| !done.contains(fd));
    }
    if timed_out {
        unsafe { libc::kill(p.pid, libc::SIGKILL) };
        exec::reap(p.pid);
        return HealthLog {
            start,
            end: util::now_nanos(),
            exit_code: -1,
            output: format!("Health check exceeded timeout ({}s)", h.timeout_ns() / 1_000_000_000),
        };
    }
    let code = exec::reap(p.pid);
    HealthLog { start, end: util::now_nanos(), exit_code: code, output: String::from_utf8_lossy(&out).to_string() }
}

pub fn record(c: &Container, h: &HealthConfig, result: HealthLog, started: i128) -> Option<String> {
    let mut before = String::new();
    let st = c.update_state(|s| {
        before = s.health.clone();
        s.health_log.push(result.clone());
        if s.health_log.len() > MAX_LOG {
            let drop = s.health_log.len() - MAX_LOG;
            s.health_log.drain(..drop);
        }
        let in_grace = result.start - started < h.start_period as i128 && s.health == "starting";
        if result.exit_code == 0 {
            s.health = "healthy".into();
            s.health_failing = 0;
        } else if !in_grace {
            s.health_failing += 1;
            if s.health_failing >= h.retries() {
                s.health = "unhealthy".into();
            }
        }
    }).ok()?;
    if st.health != before {
        Some(st.health)
    } else {
        None
    }
}

pub fn state_json(c: &Container) -> Option<Value> {
    if c.state.health.is_empty() {
        return None;
    }
    Some(json!({
        "Status": c.state.health,
        "FailingStreak": c.state.health_failing,
        "Log": c.state.health_log.iter().map(|l| json!({
            "Start": util::rfc3339(l.start),
            "End": util::rfc3339(l.end),
            "ExitCode": l.exit_code,
            "Output": l.output,
        })).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30s").unwrap(), 30_000_000_000);
        assert_eq!(parse_duration("1m30s").unwrap(), 90_000_000_000);
        assert_eq!(parse_duration("500ms").unwrap(), 500_000_000);
        assert!(parse_duration("10").is_err());
    }

    #[test]
    fn command_forms() {
        let h = HealthConfig { test: vec!["CMD-SHELL".into(), "curl -f localhost".into()], ..Default::default() };
        assert_eq!(h.command(), vec!["/bin/sh", "-c", "curl -f localhost"]);
        let h = HealthConfig { test: vec!["CMD".into(), "true".into()], ..Default::default() };
        assert_eq!(h.command(), vec!["true"]);
        let none = HealthConfig { test: vec!["NONE".into()], ..Default::default() };
        assert!(!none.enabled());
        let over = HealthConfig { interval: 5, ..Default::default() }.merged_over(Some(&h));
        assert_eq!(over.test, h.test);
        assert_eq!(over.interval, 5);
    }
}

#[cfg(test)]
#[path = "bug_pbt/health_g3.rs"]
mod bug_pbt_g3;
