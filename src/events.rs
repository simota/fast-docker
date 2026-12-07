use crate::util;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::PathBuf;

const ROTATE_BYTES: u64 = 8 << 20;

fn path() -> PathBuf {
    util::root().join("events.log")
}

pub fn emit(kind: &str, action: &str, id: &str, attrs: &[(&str, &str)]) {
    let now = util::now_nanos();
    let mut a = Map::new();
    for (k, v) in attrs {
        a.insert(k.to_string(), Value::String(v.to_string()));
    }
    let from = attrs.iter().find(|(k, _)| *k == "image").map(|(_, v)| v.to_string());
    let mut ev = json!({
        "Type": kind,
        "Action": action,
        "Actor": {"ID": id, "Attributes": a},
        "scope": "local",
        "time": (now / 1_000_000_000) as i64,
        "timeNano": now,
    });
    if kind == "container" {
        ev["status"] = json!(action);
        ev["id"] = json!(id);
        if let Some(f) = from {
            ev["from"] = json!(f);
        }
    }
    let p = path();
    if fs::metadata(&p).map(|m| m.len() > ROTATE_BYTES).unwrap_or(false) {
        let _ = fs::rename(&p, p.with_extension("log.1"));
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        let mut line = serde_json::to_vec(&ev).unwrap_or_default();
        line.push(b'\n');
        let _ = f.write_all(&line);
    }
}

pub fn container(action: &str, c: &crate::container::Container, extra: &[(&str, &str)]) {
    let mut attrs: Vec<(&str, &str)> = vec![("image", c.spec.image.as_str()), ("name", c.name.as_str())];
    for (k, v) in &c.spec.labels {
        attrs.push((k.as_str(), v.as_str()));
    }
    attrs.extend_from_slice(extra);
    emit("container", action, &c.id, &attrs);
}

pub struct Filter {
    pub map: HashMap<String, Vec<String>>,
}

impl Filter {
    pub fn parse(list: &[String]) -> Filter {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for f in list {
            let (k, v) = f.split_once('=').unwrap_or((f, ""));
            map.entry(k.to_string()).or_default().push(v.to_string());
        }
        Filter { map }
    }

    pub fn matches(&self, ev: &Value) -> bool {
        self.map.iter().all(|(k, vals)| {
            vals.iter().any(|v| match k.as_str() {
                "type" => ev["Type"] == *v,
                "event" => ev["Action"].as_str().map(|a| a == v || a.starts_with(&format!("{}:", v))).unwrap_or(false),
                "container" => ev["Type"] == "container" && (ev["Actor"]["ID"].as_str().map(|i| i.starts_with(v.as_str())).unwrap_or(false) || ev["Actor"]["Attributes"]["name"] == *v),
                "image" => ev["Actor"]["Attributes"]["image"] == *v || (ev["Type"] == "image" && ev["Actor"]["ID"] == *v),
                "network" => ev["Type"] == "network" && (ev["Actor"]["ID"] == *v || ev["Actor"]["Attributes"]["name"] == *v),
                "volume" => ev["Type"] == "volume" && ev["Actor"]["ID"] == *v,
                "label" => match v.split_once('=') {
                    Some((lk, lv)) => ev["Actor"]["Attributes"][lk] == *lv,
                    None => !ev["Actor"]["Attributes"][v.as_str()].is_null(),
                },
                _ => true,
            })
        })
    }
}

pub fn read(since: Option<i128>, until: Option<i128>, follow: bool, filter: &Filter, mut sink: impl FnMut(&Value) -> bool) {
    let p = path();
    let mut existed = true;
    let file = loop {
        match fs::File::open(&p) {
            Ok(f) => break f,
            Err(_) if follow => {
                existed = false;
                std::thread::sleep(std::time::Duration::from_millis(200));
                if until.map(|u| util::now_nanos() > u).unwrap_or(false) {
                    return;
                }
            }
            Err(_) => return,
        }
    };
    let mut r = BufReader::new(file);
    if since.is_none() && follow && existed {
        let _ = r.seek(SeekFrom::End(0));
    }
    let mut line = String::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).unwrap_or(0);
        if n > 0 && line.ends_with('\n') {
            if let Ok(ev) = serde_json::from_str::<Value>(&line) {
                let t = ev["timeNano"].as_i64().unwrap_or(0) as i128;
                if since.map(|s| t < s).unwrap_or(false) {
                    continue;
                }
                if until.map(|u| t > u).unwrap_or(false) {
                    continue;
                }
                if filter.matches(&ev) && !sink(&ev) {
                    return;
                }
            }
            continue;
        }
        if n > 0 {
            let pos = r.stream_position().unwrap_or(0) - n as u64;
            let _ = r.seek(SeekFrom::Start(pos));
        }
        if !follow || until.map(|u| util::now_nanos() > u).unwrap_or(false) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

pub fn parse_time(s: &str) -> Option<i128> {
    if let Some(t) = util::parse_rfc3339(s) {
        return Some(t);
    }
    if let Ok(v) = s.parse::<f64>() {
        return Some((v * 1e9) as i128);
    }
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i128 = num.parse().ok()?;
    let mult: i128 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return None,
    };
    Some(util::now_nanos() - n * mult * 1_000_000_000)
}

pub fn human(ev: &Value) -> String {
    let t = ev["timeNano"].as_i64().unwrap_or(0) as i128;
    let ts = util::rfc3339(t);
    let mut attrs: Vec<String> = ev["Actor"]["Attributes"]
        .as_object()
        .map(|o| o.iter().map(|(k, v)| format!("{}={}", k, v.as_str().unwrap_or_default())).collect())
        .unwrap_or_default();
    attrs.sort();
    format!(
        "{} {} {} {} ({})",
        ts,
        ev["Type"].as_str().unwrap_or_default(),
        ev["Action"].as_str().unwrap_or_default(),
        ev["Actor"]["ID"].as_str().unwrap_or_default(),
        attrs.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        let ev = json!({"Type": "container", "Action": "health_status: healthy", "Actor": {"ID": "abcdef", "Attributes": {"name": "web", "image": "alpine", "app": "x"}}});
        assert!(Filter::parse(&["event=health_status".into()]).matches(&ev));
        assert!(Filter::parse(&["container=web".into(), "type=container".into()]).matches(&ev));
        assert!(Filter::parse(&["label=app=x".into()]).matches(&ev));
        assert!(!Filter::parse(&["image=busybox".into()]).matches(&ev));
        assert!(Filter::parse(&["event=start".into(), "event=health_status".into()]).matches(&ev));
    }
}
