use anyhow::Result;
use serde_json::Value;

pub use crate::template::{tabwrite, to_text, Template};

/// The top-level fields a `render_list` format reads, when it reads nothing
/// else: text plus `{{.Field}}` actions only. `None` when the format may read
/// any field (`json`, whole-dot references, functions, control actions), so
/// callers must then provide every field.
pub fn plain_fields(format: &str) -> Option<Vec<String>> {
    let body = format.strip_prefix("table").map(str::trim_start).unwrap_or(format);
    if body == "json" || format == "json" {
        return None;
    }
    let mut fields = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let end = after.find("}}")?;
        let action = after[..end].strip_prefix('-').unwrap_or(&after[..end]);
        let action = action.strip_suffix('-').unwrap_or(action).trim();
        let name = action.strip_prefix('.')?;
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        fields.push(name.to_string());
        rest = &after[end + 2..];
    }
    Some(fields)
}

/// Columns `volume ls` and `compose volumes` accept in table templates.
pub const VOLUME_HEADERS: [(&str, &str); 10] = [
    ("Driver", "DRIVER"),
    ("Name", "VOLUME NAME"),
    ("Mountpoint", "MOUNTPOINT"),
    ("Scope", "SCOPE"),
    ("Labels", "LABELS"),
    ("Links", "LINKS"),
    ("Size", "SIZE"),
    ("Group", "GROUP"),
    ("Availability", "AVAILABILITY"),
    ("Status", "STATUS"),
];

/// One volume as the docker CLI's volume formatter shows it (`volume ls`,
/// `compose volumes`): labels joined as `k=v,...` in key order, and the
/// usage and cluster fields a listing does not carry as `N/A`.
pub fn volume_row<'a>(name: &str, driver: &str, mountpoint: &str, scope: &str, labels: impl IntoIterator<Item = (&'a str, &'a str)>) -> Value {
    let mut labels: Vec<String> = labels.into_iter().map(|(k, v)| format!("{}={}", k, v)).collect();
    labels.sort();
    serde_json::json!({
        "Availability": "N/A",
        "Driver": driver,
        "Group": "N/A",
        "Labels": labels.join(","),
        "Links": "N/A",
        "Mountpoint": mountpoint,
        "Name": name,
        "Scope": scope,
        "Size": "N/A",
        "Status": "N/A",
    })
}

pub fn render_list(format: &str, rows: &[Value], headers: &[(&str, &str)]) -> Result<String> {
    list_output(format, rows, headers, None)
}

pub fn list_output(format: &str, rows: &[Value], headers: &[(&str, &str)], empty: Option<&str>) -> Result<String> {
    let (is_table, body) = match format.strip_prefix("table") {
        Some(rest) => (true, rest.trim_start().to_string()),
        None => (false, format.to_string()),
    };
    if body == "json" || format == "json" {
        let mut out = String::new();
        for r in rows {
            out.push_str(&serde_json::to_string(r)?);
            out.push('\n');
        }
        return Ok(out);
    }
    let tpl = Template::new(&body)?;
    if !is_table {
        let mut out = String::new();
        for r in rows {
            out.push_str(&tpl.render(r)?);
            out.push('\n');
        }
        return Ok(out);
    }
    let mut header_obj = serde_json::Map::new();
    for (k, h) in headers {
        header_obj.insert(k.to_string(), Value::String(h.to_string()));
    }
    if let Some((message, width)) = empty.and_then(|msg| terminal_width(1).map(|w| (msg, w))) {
        let columns = body.split('\t').map(Template::new).collect::<Result<Vec<_>>>()?;
        let header = Value::Object(header_obj);
        let lines = std::iter::once(&header).chain(rows)
            .map(|row| columns.iter().map(|col| col.render(row)).collect::<Result<Vec<_>>>())
            .collect::<Result<Vec<_>>>()?;
        return Ok(fit_table(&lines, message, tabwrite, width, emphasis()));
    }
    let mut lines: Vec<Vec<String>> = Vec::new();
    let header = tpl.render(&Value::Object(header_obj))?;
    lines.push(header.split('\t').map(String::from).collect());
    for r in rows {
        lines.push(tpl.render(r)?.split('\t').map(String::from).collect());
    }
    Ok(tabwrite(&lines))
}

pub fn terminal_table(rows: &[Vec<String>], empty: &str, plain: fn(&[Vec<String>]) -> String) -> String {
    match terminal_width(1) {
        Some(width) => fit_table(rows, empty, plain, width, emphasis()),
        None => plain(rows),
    }
}

pub fn terminal_width(fd: libc::c_int) -> Option<usize> {
    terminal_size(fd).map(|(cols, _)| cols)
}

pub fn terminal_size(fd: libc::c_int) -> Option<(usize, usize)> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0;
    (ok && size.ws_col != 0).then_some((usize::from(size.ws_col), usize::from(size.ws_row)))
}

pub fn console_size() -> [u32; 2] {
    terminal_size(0).or_else(|| terminal_size(1)).map_or([0, 0], |(width, height)| [height as u32, width as u32])
}

fn emphasis() -> bool {
    std::env::var("TERM").is_ok_and(|t| t != "dumb" && !t.is_empty()) && std::env::var_os("NO_COLOR").is_none()
}

pub fn help_text(text: &str, width: usize) -> String {
    let mut out = String::new();
    let bold = emphasis();
    for (index, section) in text.trim_end().split("\n\n").enumerate() {
        if index > 0 { out.push('\n'); }
        let stacked = section.lines().any(|line| line.trim_end().len() > width);
        for line in section.lines() {
            let body = line.trim();
            let indent = &line[..line.len() - line.trim_start().len()];
            let (label, description) = body.split_once("  ").unwrap_or((body, ""));
            let highlight = bold && (label.ends_with(':') || !description.is_empty());
            if highlight { out.push_str("\x1b[1m"); }
            out.push_str(indent);
            out.push_str(&wrap_words(label, width.saturating_sub(indent.len()), indent));
            if highlight { out.push_str("\x1b[0m"); }
            if !description.is_empty() {
                if stacked {
                    out.push_str("\n      ");
                    out.push_str(&wrap_words(description, width.saturating_sub(6), "      "));
                } else {
                    out.push_str(&body[label.len()..]);
                }
            }
            out.push('\n');
        }
    }
    out
}

pub fn wrap_words(text: &str, width: usize, indent: &str) -> String {
    let mut out = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        if used > 0 && used + 1 + word.len() > width {
            out.push('\n');
            out.push_str(indent);
            used = 0;
        } else if used > 0 {
            out.push(' ');
            used += 1;
        }
        out.push_str(word);
        used += word.len();
    }
    out
}

fn cells(c: char) -> usize {
    if c.is_ascii() || c == '…' { 1 } else { 2 }
}

fn fit_table(rows: &[Vec<String>], empty: &str, plain: fn(&[Vec<String>]) -> String, width: usize, bold: bool) -> String {
    let Some((headers, data)) = rows.split_first() else { return String::new() };
    let (on, off) = if bold { ("\x1b[1m", "\x1b[0m") } else { ("", "") };
    let mut out = String::new();
    if data.is_empty() {
        return format!("{}\n", wrap_words(empty, width, ""));
    }
    let simple = data.iter().flatten().all(|s| {
        s.chars().enumerate().all(|(i, c)| i < width && !c.is_control() && cells(c) == 1)
    });
    if simple {
        let table = plain(rows);
        if table.lines().all(|s| s.chars().count() <= width) {
            if bold {
                if let Some((head, body)) = table.split_once('\n') {
                    return format!("{on}{head}{off}\n{body}");
                }
            }
            return table;
        }
    }
    let mut order: Vec<_> = (0..headers.len()).collect();
    order.sort_by_key(|&i| match headers[i].as_str() {
        "NAME" | "NAMES" | "VOLUME NAME" | "HOSTNAME" => 0,
        "STATUS" => 1,
        _ => 2,
    });
    for row in data {
        if !out.is_empty() { out.push('\n'); }
        let mut used = 0;
        for (pos, &i) in order.iter().enumerate() {
            let value = row.get(i).map(String::as_str).filter(|v| !v.is_empty()).unwrap_or("-");
            let field = format!("{}: {}", headers[i], value.replace(char::is_control, " "));
            let len = field.chars().map(cells).sum::<usize>();
            if used != 0 && (pos == 2 || used + 3 + len > width) {
                out.push('\n');
                used = 0;
            }
            if used != 0 {
                out.push_str("   ");
                used += 3;
            }
            if pos == 0 { out.push_str(on); }
            if len > width {
                wrap_field(&mut out, &field, width);
                used = width;
            } else {
                out.push_str(&field);
                used += len;
            }
            if pos == 0 { out.push_str(off); }
        }
        out.push('\n');
    }
    out
}

fn wrap_field(out: &mut String, field: &str, width: usize) {
    let mut used = 0;
    for c in field.chars() {
        if used > 0 && used + cells(c) > width {
            out.push('\n');
            used = 0;
        }
        out.push(c);
        used += cells(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn help_wraps_descriptions_without_losing_arguments() {
        let help = "Options:\n  -a, --all     Include stopped containers\n  -q, --quiet   IDs only\n\nExamples:\n  fast-docker ps --format '{{.Names}}'";
        let narrow = help_text(help, 40).replace("\x1b[1m", "").replace("\x1b[0m", "");
        assert!(narrow.lines().all(|s| s.len() <= 40));
        assert!(narrow.contains("--quiet\n      IDs only"));
        assert_eq!(narrow.split_whitespace().collect::<Vec<_>>(), help.split_whitespace().collect::<Vec<_>>());
    }

    #[test]
    fn terminal_records_preserve_fields_and_group_by_name() {
        let rows = vec![
            vec!["ID".into(), "STATUS".into(), "NAMES".into(), "PORTS".into()],
            vec!["123456".into(), "Exited (7)".into(), "batch-worker".into(), String::new()],
            vec!["789012".into(), "Up".into(), "api".into(), "8080".into()],
        ];
        assert_eq!(fit_table(&rows, "Empty", tabwrite, 120, false), tabwrite(&rows));
        let narrow = fit_table(&rows, "Empty", tabwrite, 24, false);
        assert!(narrow.lines().all(|s| s.len() <= 24));
        let (job, api) = narrow.split_once("\n\n").unwrap();
        assert!(job.starts_with("NAMES: batch-worker"));
        assert!(job.contains("STATUS: Exited (7)") && job.contains("ID: 123456") && job.contains("PORTS: -"));
        assert!(api.starts_with("NAMES: api") && api.contains("PORTS: 8080"));
        assert_eq!(fit_table(&rows[..1], "No results", tabwrite, 24, false), "No results\n");
    }

    #[test]
    fn terminal_long_values_cannot_move_the_cursor() {
        let rows = vec![vec!["COMMAND".into()], vec!["echo\t日本語\x1b[2J\nend".into()]];
        let text = fit_table(&rows, "", tabwrite, 12, false);
        assert!(text.lines().all(|s| s.chars().map(cells).sum::<usize>() <= 12));
        assert_eq!(text.replace('\n', ""), "COMMAND: echo 日本語 [2J end");
    }

    #[test]
    fn volume_rows_match_the_docker_volume_formatter() {
        let r = volume_row("p_data", "local", "/v/p_data/_data", "local", [("z", "1"), ("a", "2")]);
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"Availability":"N/A","Driver":"local","Group":"N/A","Labels":"a=2,z=1","Links":"N/A","Mountpoint":"/v/p_data/_data","Name":"p_data","Scope":"local","Size":"N/A","Status":"N/A"}"#
        );
        let table = render_list("table {{.Driver}}\t{{.Name}}", std::slice::from_ref(&r), &VOLUME_HEADERS).unwrap();
        assert_eq!(table.lines().map(str::split_whitespace).map(|w| w.collect::<Vec<_>>().join(" ")).collect::<Vec<_>>(), vec!["DRIVER VOLUME NAME", "local p_data"]);
        assert_eq!(render_list("json", &[r], &VOLUME_HEADERS).unwrap().lines().count(), 1);
    }

    #[test]
    fn plain_fields_only_for_field_references() {
        let f = |s: &str| plain_fields(s);
        assert_eq!(f("table {{.ID}}\t{{ .Size }}"), Some(vec!["ID".to_string(), "Size".to_string()]));
        assert_eq!(f("{{- .Names -}} x"), Some(vec!["Names".to_string()]));
        assert_eq!(f("plain"), Some(vec![]));
        for s in ["json", "table json", "{{json .}}", "{{.}}", "{{ . }}", "{{.Labels.x}}", "{{range .}}{{end}}", "{{$x := .}}", "{{.ID", "{{/* c */}}", "{{upper .ID}}", "{{.ID | json}}"] {
            assert_eq!(f(s), None, "{}", s);
        }
    }

    #[test]
    fn basic() {
        let v = json!({"State": {"Pid": 42, "Status": "running"}, "Name": "/x", "Env": ["A=1", "B=2"], "Labels": {"k": "v"}});
        assert_eq!(Template::new("{{.State.Pid}}").unwrap().render(&v).unwrap(), "42");
        assert_eq!(Template::new("{{json .Labels}}").unwrap().render(&v).unwrap(), r#"{"k":"v"}"#);
        assert_eq!(Template::new("{{index .Labels \"k\"}}").unwrap().render(&v).unwrap(), "v");
        assert_eq!(Template::new("{{range .Env}}{{.}};{{end}}").unwrap().render(&v).unwrap(), "A=1;B=2;");
        assert_eq!(Template::new("{{join .Env \",\"}}").unwrap().render(&v).unwrap(), "A=1,B=2");
        assert_eq!(
            Template::new("{{range $k, $v := .Labels}}{{$k}}={{$v}}{{end}}").unwrap().render(&v).unwrap(),
            "k=v"
        );
        assert_eq!(
            Template::new("{{if eq .State.Status \"running\"}}up{{else}}down{{end}}").unwrap().render(&v).unwrap(),
            "up"
        );
        assert_eq!(Template::new("{{.Missing}}").unwrap().render(&v).unwrap(), "<no value>");
        assert_eq!(
            Template::new("{{.Missing}}").unwrap().missing_key_error().render(&v).unwrap_err().to_string(),
            "template: :1:2: executing \"\" at <.Missing>: map has no entry for key \"Missing\""
        );
        assert_eq!(
            Template::new("x {{.State.Nope}}").unwrap().missing_key_error().render(&v).unwrap_err().to_string(),
            "template: :1:10: executing \"\" at <.State.Nope>: map has no entry for key \"Nope\""
        );
        assert_eq!(Template::new("{{.Name | upper}}").unwrap().render(&v).unwrap(), "/X");
    }

    #[test]
    fn table() {
        let rows = vec![json!({"ID": "abc", "Names": "n1"}), json!({"ID": "defghi", "Names": "n2"})];
        let s = render_list("table {{.ID}}\t{{.Names}}", &rows, &[("ID", "CONTAINER ID"), ("Names", "NAMES")]).unwrap();
        assert_eq!(s, "CONTAINER ID   NAMES\nabc            n1\ndefghi         n2\n");
    }
}

#[cfg(test)]
#[path = "bug_pbt/format_g3.rs"]
mod bug_pbt_g3;

#[cfg(test)]
#[path = "bug_pbt/format_g9.rs"]
mod bug_pbt_g9;
