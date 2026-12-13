use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone)]
struct Span {
    offset: usize,
    text: String,
}

enum Node {
    Text(String),
    Action(Vec<String>, Span),
    Range { vars: Vec<String>, expr: Vec<String>, body: Vec<Node>, else_body: Vec<Node>, span: Span },
    If { expr: Vec<String>, body: Vec<Node>, else_body: Vec<Node>, span: Span },
    With { expr: Vec<String>, body: Vec<Node>, else_body: Vec<Node>, span: Span },
}

#[derive(Debug)]
struct MissingKey {
    token: String,
    key_offset: usize,
    key: String,
}

impl std::fmt::Display for MissingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "map has no entry for key \"{}\"", self.key)
    }
}

impl std::error::Error for MissingKey {}

#[derive(Debug)]
struct MissingKeyAt {
    offset: usize,
    token: String,
    key: String,
}

impl std::fmt::Display for MissingKeyAt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "map has no entry for key \"{}\"", self.key)
    }
}

impl std::error::Error for MissingKeyAt {}

fn tokenize_action(s: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut chars = s.trim().chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '"' || c == '`' {
            let q = c;
            chars.next();
            let mut tok = String::from("\"");
            while let Some(ch) = chars.next() {
                if ch == '\\' && q == '"' {
                    match chars.next() {
                        Some('n') => tok.push('\n'),
                        Some('t') => tok.push('\t'),
                        Some(o) => tok.push(o),
                        None => {}
                    }
                    continue;
                }
                if ch == q {
                    break;
                }
                tok.push(ch);
            }
            out.push(tok);
            continue;
        }
        if c == '(' || c == ')' || c == '|' {
            out.push(c.to_string());
            chars.next();
            continue;
        }
        let mut tok = String::new();
        while let Some(&ch) = chars.peek() {
            if ch.is_whitespace() || ch == '(' || ch == ')' || ch == '|' {
                break;
            }
            tok.push(ch);
            chars.next();
        }
        if tok.ends_with(',') && tok.len() > 1 {
            tok.pop();
        }
        out.push(tok);
    }
    Ok(out)
}

fn parse(src: &str) -> Result<Vec<Node>> {
    let mut items: Vec<(bool, String, usize)> = Vec::new();
    let mut rest = src;
    while let Some(start) = rest.find("{{") {
        let mut text = rest[..start].to_string();
        let after = &rest[start + 2..];
        let mut action_offset = src.len() - after.len();
        let end = after.find("}}").ok_or_else(|| anyhow!("template: unclosed action"))?;
        let mut action = after[..end].to_string();
        if let Some(a) = action.strip_prefix('-') {
            action = a.to_string();
            action_offset += 1;
            text = text.trim_end().to_string();
        }
        let mut next = &after[end + 2..];
        if let Some(a) = action.strip_suffix('-') {
            action = a.to_string();
            next = next.trim_start();
        }
        if !text.is_empty() {
            items.push((false, text, 0));
        }
        let leading = action.len() - action.trim_start().len();
        items.push((true, action.trim().to_string(), action_offset + leading));
        rest = next;
    }
    if !rest.is_empty() {
        items.push((false, rest.to_string(), 0));
    }
    let mut pos = 0;
    let (nodes, term) = parse_list(&items, &mut pos)?;
    if term.is_some() {
        bail!("template: unexpected {{{{end}}}}");
    }
    Ok(nodes)
}

fn parse_list(items: &[(bool, String, usize)], pos: &mut usize) -> Result<(Vec<Node>, Option<String>)> {
    let mut out = Vec::new();
    while *pos < items.len() {
        let (is_action, s, offset) = &items[*pos];
        let span = || Span { offset: *offset, text: s.clone() };
        *pos += 1;
        if !is_action {
            out.push(Node::Text(s.clone()));
            continue;
        }
        if s.starts_with("/*") {
            continue;
        }
        let toks = tokenize_action(s)?;
        match toks.first().map(|s| s.as_str()) {
            Some("end") | Some("else") => return Ok((out, Some(toks[0].clone()))),
            Some(kw @ ("range" | "if" | "with")) => {
                let kw = kw.to_string();
                let mut expr = toks[1..].to_vec();
                let mut vars = Vec::new();
                if let Some(i) = expr.iter().position(|t| t == ":=") {
                    vars = expr[..i].iter().map(|v| v.trim_end_matches(',').to_string()).collect();
                    expr = expr[i + 1..].to_vec();
                }
                let (body, t) = parse_list(items, pos)?;
                let mut else_body = Vec::new();
                if t.as_deref() == Some("else") {
                    let (eb, t2) = parse_list(items, pos)?;
                    else_body = eb;
                    if t2.as_deref() != Some("end") {
                        bail!("template: missing {{{{end}}}}");
                    }
                } else if t.as_deref() != Some("end") {
                    bail!("template: missing {{{{end}}}}");
                }
                out.push(match kw.as_str() {
                    "range" => Node::Range { vars, expr, body, else_body, span: span() },
                    "if" => Node::If { expr, body, else_body, span: span() },
                    _ => Node::With { expr, body, else_body, span: span() },
                });
            }
            _ => out.push(Node::Action(toks, span())),
        }
    }
    Ok((out, None))
}

fn lookup(v: &Value, path: &str) -> Value {
    const NULL: Value = Value::Null;
    let mut cur = v;
    for part in path.split('.').filter(|p| !p.is_empty()) {
        cur = match cur {
            Value::Object(m) => m.get(part).unwrap_or(&NULL),
            _ => &NULL,
        };
    }
    cur.clone()
}

pub fn to_text(v: &Value) -> String {
    match v {
        Value::Null => "<no value>".into(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if n.is_f64() && f.abs() >= 1e21 {
                    return format!("{:e}", f);
                }
            }
            n.to_string()
        }
        Value::Array(a) => format!("[{}]", a.iter().map(to_text_inner).collect::<Vec<_>>().join(" ")),
        Value::Object(m) => format!(
            "map[{}]",
            m.iter().map(|(k, v)| format!("{}:{}", k, to_text_inner(v))).collect::<Vec<_>>().join(" ")
        ),
    }
}

fn to_text_inner(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".into(),
        _ => to_text(v),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

struct Ctx<'a> {
    vars: HashMap<String, Value>,
    root: &'a Value,
    strict: bool,
}

fn lookup_checked(v: &Value, path: &str, tok: &str, ctx: &Ctx) -> Result<Value> {
    if !ctx.strict {
        return Ok(lookup(v, path));
    }
    const NULL: Value = Value::Null;
    let mut cur = v;
    let mut consumed = tok.len() - path.len();
    for part in path.split('.') {
        if part.is_empty() {
            consumed += 1;
            continue;
        }
        cur = match cur {
            Value::Object(m) => match m.get(part) {
                Some(x) => x,
                None => {
                    return Err(anyhow::Error::new(MissingKey { token: tok.to_string(), key_offset: consumed.saturating_sub(1), key: part.to_string() }));
                }
            },
            _ => &NULL,
        };
        consumed += part.len() + 1;
    }
    Ok(cur.clone())
}

fn eval_arg(tok: &str, dot: &Value, ctx: &Ctx) -> Result<Value> {
    if let Some(s) = tok.strip_prefix('"') {
        return Ok(Value::String(s.to_string()));
    }
    if tok == "." {
        return Ok(dot.clone());
    }
    if let Some(p) = tok.strip_prefix('.') {
        return lookup_checked(dot, p, tok, ctx);
    }
    if let Some(v) = tok.strip_prefix('$') {
        let (name, path) = v.split_once('.').unwrap_or((v, ""));
        let base = if name.is_empty() {
            ctx.root.clone()
        } else {
            ctx.vars.get(&format!("${}", name)).cloned().unwrap_or(Value::Null)
        };
        return lookup_checked(&base, path, tok, ctx);
    }
    if let Ok(n) = tok.parse::<i64>() {
        return Ok(Value::from(n));
    }
    Ok(match tok {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "nil" => Value::Null,
        _ => Value::String(tok.to_string()),
    })
}

fn at_span<T>(r: Result<T>, span: &Span) -> Result<T> {
    r.map_err(|e| match e.downcast::<MissingKey>() {
        Ok(m) => {
            let within = span.text.find(&m.token).unwrap_or(0);
            anyhow::Error::new(MissingKeyAt { offset: span.offset + within + m.key_offset, token: m.token, key: m.key })
        }
        Err(e) => e,
    })
}

fn eval_cmd(toks: &[String], dot: &Value, ctx: &Ctx, piped: Option<Value>) -> Result<Value> {
    if toks.is_empty() {
        return Ok(piped.unwrap_or(Value::Null));
    }
    let mut args: Vec<Value> = Vec::new();
    let mut i = 1;
    while i < toks.len() {
        if toks[i] == "(" {
            let mut depth = 1;
            let mut j = i + 1;
            while j < toks.len() && depth > 0 {
                if toks[j] == "(" {
                    depth += 1;
                }
                if toks[j] == ")" {
                    depth -= 1;
                }
                j += 1;
            }
            args.push(eval_pipeline(&toks[i + 1..j - 1], dot, ctx)?);
            i = j;
        } else {
            args.push(eval_arg(&toks[i], dot, ctx)?);
            i += 1;
        }
    }
    if let Some(p) = piped {
        args.push(p);
    }
    let f = toks[0].as_str();
    let s = |i: usize| args.get(i).map(to_text).unwrap_or_default();
    Ok(match f {
        "json" => Value::String(serde_json::to_string(args.first().unwrap_or(&Value::Null))?),
        "upper" => Value::String(s(0).to_uppercase()),
        "lower" => Value::String(s(0).to_lowercase()),
        "title" => {
            let t = s(0);
            let mut c = t.chars();
            Value::String(c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default())
        }
        "len" => Value::from(match args.first() {
            Some(Value::Array(a)) => a.len(),
            Some(Value::Object(m)) => m.len(),
            Some(Value::String(st)) => st.len(),
            _ => 0,
        }),
        "join" => {
            let sep = s(1);
            match args.first() {
                Some(Value::Array(a)) => Value::String(a.iter().map(to_text).collect::<Vec<_>>().join(&sep)),
                Some(v) => Value::String(to_text(v)),
                None => Value::Null,
            }
        }
        "split" => Value::Array(s(0).split(&s(1)).map(|x| Value::String(x.into())).collect()),
        "index" => {
            let mut cur = args.first().cloned().unwrap_or(Value::Null);
            for k in args.iter().skip(1) {
                cur = match (&cur, k) {
                    (Value::Object(m), _) => m.get(&to_text(k)).cloned().unwrap_or(Value::Null),
                    (Value::Array(a), Value::Number(n)) => {
                        a.get(n.as_u64().unwrap_or(0) as usize).cloned().unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                };
            }
            cur
        }
        "printf" => {
            let fmtstr = s(0);
            let mut out = String::new();
            let mut ai = 1;
            let mut chars = fmtstr.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '%' {
                    match chars.next() {
                        Some('%') => out.push('%'),
                        Some(_) => {
                            out.push_str(&s(ai));
                            ai += 1;
                        }
                        None => out.push('%'),
                    }
                } else {
                    out.push(c);
                }
            }
            Value::String(out)
        }
        "print" => Value::String(args.iter().map(to_text).collect::<Vec<_>>().join("")),
        "println" => Value::String(args.iter().map(to_text).collect::<Vec<_>>().join(" ") + "\n"),
        "eq" => Value::Bool(args.len() >= 2 && args[1..].iter().any(|a| a == &args[0])),
        "ne" => Value::Bool(args.len() >= 2 && args[0] != args[1]),
        "not" => Value::Bool(!args.first().map(truthy).unwrap_or(false)),
        "and" => Value::Bool(args.iter().all(truthy)),
        "or" => Value::Bool(args.iter().any(truthy)),
        "pad" => Value::String(format!("{:width$}", s(0), width = args.get(1).and_then(|v| v.as_u64()).unwrap_or(0) as usize)),
        "truncate" => Value::String(s(0).chars().take(args.get(1).and_then(|v| v.as_u64()).unwrap_or(0) as usize).collect()),
        _ if toks.len() == 1 => eval_arg(f, dot, ctx)?,
        _ => bail!("template: function \"{}\" not defined", f),
    })
}

fn eval_pipeline(toks: &[String], dot: &Value, ctx: &Ctx) -> Result<Value> {
    let mut val: Option<Value> = None;
    for cmd in toks.split(|t| t == "|") {
        val = Some(eval_cmd(cmd, dot, ctx, val)?);
    }
    Ok(val.unwrap_or(Value::Null))
}

fn exec_nodes(nodes: &[Node], dot: &Value, ctx: &mut Ctx, out: &mut String) -> Result<()> {
    for n in nodes {
        match n {
            Node::Text(t) => out.push_str(t),
            Node::Action(toks, span) => {
                if toks.len() >= 3 && toks[0].starts_with('$') && toks[1] == ":=" {
                    let v = at_span(eval_pipeline(&toks[2..], dot, ctx), span)?;
                    ctx.vars.insert(toks[0].clone(), v);
                    continue;
                }
                let v = at_span(eval_pipeline(toks, dot, ctx), span)?;
                out.push_str(&to_text(&v));
            }
            Node::If { expr, body, else_body, span } => {
                let v = at_span(eval_pipeline(expr, dot, ctx), span)?;
                if truthy(&v) {
                    exec_nodes(body, dot, ctx, out)?;
                } else {
                    exec_nodes(else_body, dot, ctx, out)?;
                }
            }
            Node::With { expr, body, else_body, span } => {
                let v = at_span(eval_pipeline(expr, dot, ctx), span)?;
                if truthy(&v) {
                    exec_nodes(body, &v, ctx, out)?;
                } else {
                    exec_nodes(else_body, dot, ctx, out)?;
                }
            }
            Node::Range { vars, expr, body, else_body, span } => {
                let v = at_span(eval_pipeline(expr, dot, ctx), span)?;
                let items: Vec<(Value, Value)> = match &v {
                    Value::Array(a) => a.iter().enumerate().map(|(i, x)| (Value::from(i), x.clone())).collect(),
                    Value::Object(m) => m.iter().map(|(k, x)| (Value::String(k.clone()), x.clone())).collect(),
                    _ => vec![],
                };
                if items.is_empty() {
                    exec_nodes(else_body, dot, ctx, out)?;
                }
                for (k, item) in items {
                    match vars.len() {
                        1 => {
                            ctx.vars.insert(vars[0].clone(), item.clone());
                        }
                        2 => {
                            ctx.vars.insert(vars[0].clone(), k);
                            ctx.vars.insert(vars[1].clone(), item.clone());
                        }
                        _ => {}
                    }
                    exec_nodes(body, &item, ctx, out)?;
                }
            }
        }
    }
    Ok(())
}

pub struct Template {
    nodes: Vec<Node>,
    src: String,
    strict: bool,
}

impl Template {
    pub fn new(src: &str) -> Result<Template> {
        let src = src.replace("\\t", "\t").replace("\\n", "\n");
        Ok(Template { nodes: parse(&src)?, src, strict: false })
    }

    pub fn missing_key_error(mut self) -> Template {
        self.strict = true;
        self
    }

    pub fn render(&self, v: &Value) -> Result<String> {
        let mut out = String::new();
        let mut ctx = Ctx { vars: HashMap::new(), root: v, strict: self.strict };
        exec_nodes(&self.nodes, v, &mut ctx, &mut out).map_err(|e| match e.downcast::<MissingKeyAt>() {
            Ok(m) => {
                let before = &self.src[..m.offset.min(self.src.len())];
                let line = before.matches('\n').count() + 1;
                let col = before.rfind('\n').map(|i| m.offset - i - 1).unwrap_or(m.offset);
                anyhow!("template: :{}:{}: executing \"\" at <{}>: map has no entry for key \"{}\"", line, col, m.token, m.key)
            }
            Err(e) => e,
        })?;
        Ok(out)
    }
}

pub fn tabwrite(rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            if i + 1 < r.len() {
                widths[i] = widths[i].max(c.chars().count());
            }
        }
    }
    let mut out = String::new();
    for r in rows {
        let mut line = String::new();
        for (i, c) in r.iter().enumerate() {
            if i + 1 < r.len() {
                line.push_str(c);
                line.push_str(&" ".repeat(widths[i] - c.chars().count() + 3));
            } else {
                line.push_str(c);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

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

    // Keep the original clone-based lookup as a compatibility oracle.
    fn legacy_lookup(v: &Value, path: &str) -> Value {
        let mut cur = v.clone();
        for part in path.split('.').filter(|p| !p.is_empty()) {
            cur = match &cur {
                Value::Object(m) => m.get(part).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
        }
        cur
    }

    fn legacy_lookup_checked(v: &Value, path: &str, tok: &str, ctx: &Ctx) -> Result<Value> {
        if !ctx.strict {
            return Ok(legacy_lookup(v, path));
        }
        let mut cur = v.clone();
        let mut consumed = tok.len() - path.len();
        for part in path.split('.') {
            if part.is_empty() {
                consumed += 1;
                continue;
            }
            cur = match &cur {
                Value::Object(m) => match m.get(part) {
                    Some(x) => x.clone(),
                    None => {
                        return Err(anyhow::Error::new(MissingKey { token: tok.to_string(), key_offset: consumed.saturating_sub(1), key: part.to_string() }));
                    }
                },
                _ => Value::Null,
            };
            consumed += part.len() + 1;
        }
        Ok(cur)
    }

    fn lookup_outcome(result: Result<Value>) -> std::result::Result<Value, (String, usize, String)> {
        result.map_err(|error| {
            let missing = error.downcast::<MissingKey>().expect("lookup error kind");
            (missing.token, missing.key_offset, missing.key)
        })
    }

    #[test]
    fn lookup_matches_clone_based_oracle_for_json_types_and_paths() {
        let leaves = vec![
            Value::Null, json!(false), json!(true), json!(-7), json!(u64::MAX), json!(1.25),
            json!(""), json!("日本語"), json!([]), json!([0, null, {"leaf": "value"}]),
            json!({}), json!({"leaf": {"value": "nested"}, "0": "numeric key"}),
        ];
        let mut values = leaves.clone();
        for leaf in leaves {
            values.push(json!({"State": {"leaf": leaf}, "名前": {"値": leaf}, "0": leaf, "": leaf}));
        }
        let mut paths: Vec<String> = ["", ".", "..", ".State..leaf.", "State.leaf.value", "名前..値", "State.leaf.missing"]
            .into_iter().map(String::from).collect();
        for first in ["State", "leaf", "名前", "値", "0", "missing"] {
            paths.push(first.to_string());
            for second in ["State", "leaf", "名前", "値", "0", "missing"] {
                paths.push(format!("{}.{}", first, second));
            }
        }
        for value in &values {
            for strict in [false, true] {
                let ctx = Ctx { vars: HashMap::new(), root: value, strict };
                for path in &paths {
                    for prefix in [".", "$.", "$record."] {
                        let token = format!("{}{}", prefix, path);
                        assert_eq!(
                            lookup_outcome(lookup_checked(value, path, &token, &ctx)),
                            lookup_outcome(legacy_lookup_checked(value, path, &token, &ctx)),
                            "strict={strict} token={token:?} value={value:?}",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn variable_lookup_matches_clone_based_oracle() {
        let root = json!({"State": {"Pid": 42}, "名前": {"値": "root"}});
        let record = json!({"State": {"Pid": 7}, "名前": {"値": "record"}, "Null": null, "Array": [1, 2]});
        for strict in [false, true] {
            let ctx = Ctx { vars: HashMap::from([("$record".into(), record.clone())]), root: &root, strict };
            for token in ["$", "$.", "$..", "$.State.Pid", "$.名前.値", "$record", "$record.State.Pid", "$record.State..Pid", "$record.名前.値", "$record.Null.any", "$record.Array.0", "$record.Missing", "$missing", "$missing.any"] {
                let variable = token.strip_prefix('$').unwrap();
                let (name, path) = variable.split_once('.').unwrap_or((variable, ""));
                let old_base = if name.is_empty() { ctx.root.clone() } else { ctx.vars.get(&format!("${}", name)).cloned().unwrap_or(Value::Null) };
                assert_eq!(
                    lookup_outcome(eval_arg(token, &record, &ctx)),
                    lookup_outcome(legacy_lookup_checked(&old_base, path, token, &ctx)),
                    "strict={strict} token={token:?}",
                );
            }
        }
    }

    #[test]
    fn borrowed_lookup_preserves_template_output_and_owned_results() {
        let value = json!({"State": {"Pid": 42, "Status": "running"}, "Name": "/web", "Env": ["A=1", "B=2"], "Labels": {"z": "last", "a": "first"}, "Null": null, "名前": {"値": "日本語"}});
        let cases = [
            ("{{.State.Pid}}|{{.Null.missing}}|{{.Env.0}}", "42|<no value>|<no value>"),
            ("{{.名前.値}}|{{.State..Pid}}", "日本語|42"),
            ("{{$state := .State}}{{$state.Pid}}|{{$.Name}}|{{$missing.any}}", "42|/web|<no value>"),
            ("{{range .Env}}{{$.Name}}={{.}};{{end}}", "/web=A=1;/web=B=2;"),
            ("{{with .State}}{{$.Name}}:{{.Pid}}{{end}}", "/web:42"),
            ("{{range $k, $v := .Labels}}{{$k}}={{$v}};{{end}}", "a=first;z=last;"),
            ("{{json .State}}", r#"{"Pid":42,"Status":"running"}"#),
            ("{{index .Env 1}}|{{index .Env -1}}|{{index .Env 9}}", "B=2|A=1|<no value>"),
        ];
        for (source, expected) in cases {
            assert_eq!(Template::new(source).unwrap().render(&value).unwrap(), expected, "{source}");
            assert_eq!(Template::new(source).unwrap().missing_key_error().render(&value).unwrap(), expected, "strict {source}");
        }
        for source in ["{{json .}}", "{{json $}}", "{{json $.}}"] {
            assert_eq!(Template::new(source).unwrap().render(&value).unwrap(), serde_json::to_string(&value).unwrap());
        }
        let mut selected = lookup(&value, "State");
        selected["Pid"] = json!(99);
        assert_eq!(value["State"]["Pid"], 42);
        assert_eq!(lookup(&value, "State.Pid"), 42);
    }

    #[test]
    fn strict_lookup_preserves_error_text_and_byte_offsets() {
        let value = json!({"State": {"Pid": 42}, "名前": {"値": "日本語"}});
        let cases = [
            ("{{.State.Nope}}", "template: :1:8: executing \"\" at <.State.Nope>: map has no entry for key \"Nope\""),
            ("{{$.State.Nope}}", "template: :1:9: executing \"\" at <$.State.Nope>: map has no entry for key \"Nope\""),
            ("{{$state := .State}}\n{{$state.Nope}}", "template: :2:8: executing \"\" at <$state.Nope>: map has no entry for key \"Nope\""),
            ("日本語\nx {{.名前.不在}}", "template: :2:11: executing \"\" at <.名前.不在>: map has no entry for key \"不在\""),
        ];
        for (source, expected) in cases {
            assert_eq!(Template::new(source).unwrap().missing_key_error().render(&value).unwrap_err().to_string(), expected, "{source}");
        }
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
