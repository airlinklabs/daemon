//! Edits configuration files in place. Comments, order and unknown keys are kept.

use regex::Regex;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Edit {
    pub key: String,
    pub value: Value,
    pub only_if: Option<String>,
    pub regex: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    File,
    Properties,
    Json,
    Ini,
    Yaml,
    Xml,
    Toml,
}
impl Format {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "file" => Self::File,
            "properties" => Self::Properties,
            "json" => Self::Json,
            "ini" => Self::Ini,
            "yaml" | "yml" => Self::Yaml,
            "xml" => Self::Xml,
            "toml" => Self::Toml,
            _ => return None,
        })
    }
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}
/// Line breaks would start a new entry in formats without quotes.
fn one_line(v: &Value) -> String {
    text(v).replace(['\r', '\n'], " ").trim().to_owned()
}
/// Values arrive as text from templates; formats with types get back numbers and booleans.
fn typed(v: &Value) -> Value {
    let Value::String(s) = v else { return v.clone() };
    match s.as_str() {
        "true" => return true.into(),
        "false" => return false.into(),
        _ => {}
    }
    let plain = s == "0" || (!s.starts_with('0') && !s.starts_with("-0") && !s.starts_with('+'));
    if plain && let Ok(n) = s.parse::<i64>() {
        return n.into();
    }
    v.clone()
}
fn applies(only_if: &Option<String>, current: Option<&str>) -> bool {
    match only_if {
        None => true,
        Some(p) => {
            let c = current.unwrap_or("");
            p.strip_prefix("regex:").map_or(c == p, |r| Regex::new(r).is_ok_and(|r| r.is_match(c)))
        }
    }
}

pub fn apply(format: Format, input: &str, edits: &[Edit]) -> Result<String, String> {
    // The files belong to users. A mistake in a parser must not end more than this edit.
    std::panic::catch_unwind(|| run(format, input, edits))
        .unwrap_or_else(|_| Err("the file cannot be read".into()))
}
fn run(format: Format, input: &str, edits: &[Edit]) -> Result<String, String> {
    match format {
        Format::File => Ok(file(input, edits)),
        Format::Properties => Ok(properties(input, edits)),
        Format::Ini => Ok(ini(input, edits)),
        Format::Json => json(input, edits),
        Format::Yaml => yaml(input, edits),
        Format::Toml => toml(input, edits),
        Format::Xml => xml(input, edits),
    }
}

fn eol(input: &str) -> &'static str {
    if input.contains("\r\n") { "\r\n" } else { "\n" }
}
fn join(lines: Vec<String>, input: &str) -> String {
    let e = eol(input);
    let mut s = lines.join(e);
    if !s.is_empty() && (input.is_empty() || input.ends_with('\n') || !s.ends_with(e)) {
        s.push_str(e);
    }
    s
}

/// Replaces each whole line that starts with the key.
fn file(input: &str, edits: &[Edit]) -> String {
    let lines = input
        .lines()
        .map(|l| {
            for e in edits {
                let hit = if e.regex {
                    Regex::new(&e.key).is_ok_and(|r| r.is_match(l))
                } else {
                    l.starts_with(&e.key)
                };
                if hit && applies(&e.only_if, Some(l)) {
                    return text(&e.value);
                }
            }
            l.to_owned()
        })
        .collect();
    join(lines, input)
}

fn prop_unescape(s: &str) -> String {
    let mut out: Vec<u16> = Vec::new();
    let mut it = s.chars();
    let mut buf = [0; 2];
    while let Some(c) = it.next() {
        let c = if c != '\\' {
            c
        } else {
            match it.next() {
                // Characters beyond 16 bits are stored as two escapes, so decoding happens on UTF-16 units.
                Some('u') => {
                    let h: String = it.by_ref().take(4).collect();
                    out.push(u16::from_str_radix(&h, 16).unwrap_or(0xfffd));
                    continue;
                }
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some(c) => c,
                None => break,
            }
        };
        out.extend_from_slice(c.encode_utf16(&mut buf));
    }
    String::from_utf16_lossy(&out)
}
pub fn prop_escape(s: &str, key: bool) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ' ' if key || i == 0 => out.push_str("\\ "),
            ':' | '=' | '#' | '!' if key => {
                out.push('\\');
                out.push(c);
            }
            c if (' '..='~').contains(&c) => out.push(c),
            c => {
                let mut b = [0; 2];
                for u in c.encode_utf16(&mut b) {
                    out.push_str(&format!("\\u{u:04X}"));
                }
            }
        }
    }
    out
}
/// Splits `key=value`, honouring escapes and the three separators the format allows.
pub fn prop_split(line: &str) -> Option<(String, String)> {
    let l = line.trim_start();
    if l.is_empty() || l.starts_with(['#', '!']) {
        return None;
    }
    let mut esc = false;
    let end = l
        .char_indices()
        .find(|&(_, c)| {
            if esc {
                esc = false;
                return false;
            }
            if c == '\\' {
                esc = true;
                return false;
            }
            matches!(c, '=' | ':' | ' ' | '\t')
        })
        .map_or(l.len(), |(i, _)| i);
    let rest = l[end..].trim_start();
    let rest = rest.strip_prefix(['=', ':']).unwrap_or(rest).trim_start();
    Some((prop_unescape(&l[..end]), prop_unescape(rest)))
}
fn properties(input: &str, edits: &[Edit]) -> String {
    let mut lines: Vec<String> = input.lines().map(Into::into).collect();
    for e in edits {
        let mut found = false;
        for l in &mut lines {
            if let Some((k, v)) = prop_split(l)
                && k == e.key
            {
                found = true;
                if applies(&e.only_if, Some(&v)) {
                    *l = format!("{}={}", prop_escape(&k, true), prop_escape(&text(&e.value), false));
                }
            }
        }
        if !found && e.only_if.is_none() {
            lines.push(format!("{}={}", prop_escape(&e.key, true), prop_escape(&text(&e.value), false)));
        }
    }
    join(lines, input)
}

/// Keys are `section.key` or `[Section.With.Dots].key`; keys without a section belong to the file's head.
fn ini(input: &str, edits: &[Edit]) -> String {
    let mut lines: Vec<String> = input.lines().map(Into::into).collect();
    let section_of = |l: &str| {
        let t = l.trim();
        (t.starts_with('[') && t.ends_with(']') && t.len() > 1).then(|| t[1..t.len() - 1].to_owned())
    };
    for e in edits {
        let (sec, key) = if e.key.starts_with('[')
            && let Some(i) = e.key.rfind("].")
        {
            (e.key[1..i].to_owned(), e.key[i + 2..].to_owned())
        } else {
            match e.key.split_once('.') {
                Some((s, k)) => (s.to_owned(), k.to_owned()),
                None => (String::new(), e.key.clone()),
            }
        };
        // Names that this format cannot hold would be added again at every start.
        let key = key.trim().to_owned();
        let bad = |s: &str| s.contains(['\r', '\n']) || s.trim() != s;
        if key.is_empty() || key.contains('=') || key.starts_with([';', '#', '[']) || bad(&key) || bad(&sec) {
            continue;
        }
        let start = if sec.is_empty() {
            Some(0)
        } else {
            lines.iter().position(|l| section_of(l).as_deref() == Some(&*sec)).map(|i| i + 1)
        };
        let Some(start) = start else {
            if e.only_if.is_none() {
                if lines.last().is_some_and(|l| !l.is_empty()) {
                    lines.push(String::new());
                }
                lines.push(format!("[{sec}]"));
                lines.push(format!("{key}={}", one_line(&e.value)));
            }
            continue;
        };
        let end =
            lines[start..].iter().position(|l| section_of(l).is_some()).map_or(lines.len(), |i| start + i);
        let mut found = false;
        for l in &mut lines[start..end] {
            let t = l.trim_start();
            if t.starts_with([';', '#']) {
                continue;
            }
            if let Some(i) = l.find('=')
                && l[..i].trim() == key
            {
                found = true;
                let after = &l[i + 1..];
                if applies(&e.only_if, Some(after.trim())) {
                    let pad = &after[..after.len() - after.trim_start().len()];
                    *l = format!("{}={pad}{}", &l[..i], one_line(&e.value));
                }
            }
        }
        if !found && e.only_if.is_none() {
            let at =
                start + lines[start..end].iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
            lines.insert(at, format!("{key}={}", one_line(&e.value)));
        }
    }
    join(lines, input)
}

#[derive(Debug, Clone, PartialEq)]
enum Seg {
    Key(String),
    Index(usize),
    Any,
}
fn segments(path: &str) -> Vec<Seg> {
    let mut out = Vec::new();
    for part in path.split('.') {
        let (name, mut rest) = match part.find('[') {
            Some(i) => part.split_at(i),
            None => (part, ""),
        };
        if name == "*" {
            out.push(Seg::Any);
        } else if !name.is_empty() {
            out.push(Seg::Key(name.into()));
        }
        while let Some(r) = rest.strip_prefix('[') {
            let Some(i) = r.find(']') else { break };
            out.push(r[..i].parse().map_or(Seg::Any, Seg::Index));
            rest = &r[i + 1..];
        }
    }
    out
}
/// Existing concrete paths for a pattern. A pattern without wildcards also yields its path when it is missing.
fn expand(v: &Value, segs: &[Seg], at: Vec<Seg>, out: &mut Vec<Vec<Seg>>) {
    let Some((s, rest)) = segs.split_first() else {
        out.push(at);
        return;
    };
    let step = |v: &Value, s: Seg, out: &mut Vec<_>| {
        let mut a = at.clone();
        a.push(s);
        expand(v, rest, a, out);
    };
    match s {
        Seg::Any => match v {
            Value::Object(m) => {
                for (k, x) in m {
                    step(x, Seg::Key(k.clone()), out);
                }
            }
            Value::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    step(x, Seg::Index(i), out);
                }
            }
            _ => {}
        },
        Seg::Key(k) => {
            let next = match v {
                Value::Array(a) => k.parse::<usize>().ok().and_then(|i| a.get(i)),
                v => v.get(k),
            };
            if next.is_some() || !rest.contains(&Seg::Any) {
                step(next.unwrap_or(&Value::Null), s.clone(), out);
            }
        }
        Seg::Index(i) => {
            let next = v.get(*i);
            if next.is_some() {
                step(next.unwrap_or(&Value::Null), s.clone(), out);
            }
        }
    }
}
fn get<'a>(mut v: &'a Value, path: &[Seg]) -> Option<&'a Value> {
    for s in path {
        v = match s {
            Seg::Key(k) => match v {
                Value::Array(a) => a.get(k.parse::<usize>().ok()?)?,
                v => v.get(k)?,
            },
            Seg::Index(i) => v.get(*i)?,
            Seg::Any => return None,
        };
    }
    Some(v)
}
fn set(mut v: &mut Value, path: &[Seg], new: Value) {
    for s in path {
        v = match s {
            Seg::Index(i) => match v.get_mut(*i) {
                Some(x) => x,
                None => return,
            },
            Seg::Key(k) => {
                if let Value::Array(a) = v {
                    match k.parse::<usize>().ok().and_then(|i| a.get_mut(i)) {
                        Some(x) => x,
                        None => return,
                    }
                } else {
                    if !v.is_object() {
                        *v = Value::Object(Default::default());
                    }
                    v.as_object_mut().expect("just made an object").entry(k.clone()).or_insert(Value::Null)
                }
            }
            Seg::Any => return,
        };
    }
    *v = new;
}
/// Resolves patterns and conditions into concrete assignments.
fn plan(root: &Value, edits: &[Edit]) -> Vec<(Vec<Seg>, Value)> {
    let mut out = Vec::new();
    for e in edits {
        let mut paths = Vec::new();
        // Keys that contain dots win over nested lookup.
        if root.get(&e.key).is_some() {
            paths.push(vec![Seg::Key(e.key.clone())]);
        } else {
            expand(root, &segments(&e.key), vec![], &mut paths);
        }
        for p in paths {
            let cur = get(root, &p);
            if e.only_if.is_some() && cur.is_none() {
                continue;
            }
            if !applies(&e.only_if, cur.map(text).as_deref()) {
                continue;
            }
            // Keep text as text when the file already stores text, so "007" stays quoted.
            let new = match (cur, &e.value) {
                (Some(Value::String(_)), Value::String(_)) => e.value.clone(),
                _ => typed(&e.value),
            };
            // A value that is already right leaves the file as it is.
            if cur != Some(&new) {
                out.push((p, new));
            }
        }
    }
    out
}

fn json(input: &str, edits: &[Edit]) -> Result<String, String> {
    let mut root: Value = if input.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(input.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?
    };
    for (p, v) in plan(&root, edits) {
        set(&mut root, &p, v);
    }
    let indent = input
        .lines()
        .find_map(|l| {
            let n = l.len() - l.trim_start_matches([' ', '\t']).len();
            (n > 0).then(|| l[..n].to_owned())
        })
        .unwrap_or_else(|| "  ".into());
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(
        &mut out,
        serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes()),
    );
    serde::Serialize::serialize(&root, &mut ser).map_err(|e| e.to_string())?;
    String::from_utf8(out).map(|s| s + "\n").map_err(|e| e.to_string())
}
/// Changes scalars on their own line, then checks the result by parsing it. When a value cannot be
/// changed that way, the document is written anew, which keeps the data but not the comments.
fn yaml(input: &str, edits: &[Edit]) -> Result<String, String> {
    let parse = |s: &str| -> Result<Value, String> {
        if s.trim().is_empty() {
            return Ok(Value::Object(Default::default()));
        }
        let y: serde_yaml_ng::Value = serde_yaml_ng::from_str(s).map_err(|e| e.to_string())?;
        serde_json::to_value(y)
            .map(|v| if v.is_null() { Value::Object(Default::default()) } else { v })
            .map_err(|e| e.to_string())
    };
    let mut want = parse(input)?;
    let steps = plan(&want, edits);
    if steps.is_empty() {
        return Ok(input.into());
    }
    let mut lines: Vec<String> = input.lines().map(Into::into).collect();
    let mut clean = true;
    for (p, v) in &steps {
        set(&mut want, p, v.clone());
        clean &= yaml_line(&mut lines, p, v);
    }
    let out = join(lines, input);
    if clean && parse(&out).is_ok_and(|v| v == want) {
        return Ok(out);
    }
    serde_yaml_ng::to_string(&want).map_err(|e| e.to_string())
}
fn yaml_scalar(v: &Value) -> String {
    match v {
        Value::String(s) => {
            let safe = !s.is_empty()
                && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-./".contains(c))
                && !s.starts_with(['-', '.'])
                && serde_yaml_ng::from_str::<serde_yaml_ng::Value>(s).is_ok_and(|v| v.is_string());
            if safe { s.clone() } else { Value::String(s.clone()).to_string() }
        }
        v => v.to_string(),
    }
}
fn yaml_line(lines: &mut Vec<String>, path: &[Seg], v: &Value) -> bool {
    let (mut from, mut to, mut min) = (0, lines.len(), 0usize);
    let indent = |l: &str| l.len() - l.trim_start().len();
    let blank = |l: &str| {
        let t = l.trim();
        t.is_empty() || t.starts_with('#') || t == "---"
    };
    for (depth, seg) in path.iter().enumerate() {
        let last = depth + 1 == path.len();
        let Some(first) = (from..to).find(|&i| !blank(&lines[i]) && indent(&lines[i]) >= min) else {
            return last && yaml_append(lines, to, min, seg, v);
        };
        let level = indent(&lines[first]);
        let mut hit = None;
        let mut index = 0;
        for i in first..to {
            if blank(&lines[i]) || indent(&lines[i]) != level {
                continue;
            }
            let t = lines[i].trim_start();
            match seg {
                Seg::Key(k) => {
                    if yaml_key(t).is_some_and(|(name, _)| name == *k) {
                        hit = Some(i);
                        break;
                    }
                }
                Seg::Index(n) => {
                    if t == "-" || t.starts_with("- ") {
                        if index == *n {
                            hit = Some(i);
                            break;
                        }
                        index += 1;
                    }
                }
                Seg::Any => return false,
            }
        }
        let Some(i) = hit else { return last && yaml_append(lines, to, level, seg, v) };
        let end = (i + 1..to)
            .find(|&j| {
                !blank(&lines[j])
                    && (indent(&lines[j]) < level
                        || (indent(&lines[j]) == level
                            && !(matches!(seg, Seg::Key(_)) && lines[j].trim_start().starts_with("- "))))
            })
            .unwrap_or(to);
        match seg {
            Seg::Key(_) if last => {
                // Only a plain scalar on one line can be replaced here.
                if (i + 1..end).any(|j| !blank(&lines[j])) {
                    return false;
                }
                let l = &lines[i];
                let t = l.trim_start();
                let Some((_, at)) = yaml_key(t) else { return false };
                let rest = &t[at..];
                if rest.trim_start().starts_with(['&', '*', '|', '>', '!', '{', '['])
                    && !rest.trim().ends_with([']', '}'])
                {
                    return false;
                }
                let comment = yaml_comment(rest).map(|c| format!(" {c}")).unwrap_or_default();
                lines[i] = format!("{}{} {}{comment}", &l[..level], &t[..at], yaml_scalar(v));
                return true;
            }
            Seg::Key(_) => {
                from = i + 1;
                to = end;
                min = if (from..to)
                    .any(|j| indent(&lines[j]) == level && lines[j].trim_start().starts_with("- "))
                {
                    level
                } else {
                    level + 1
                };
            }
            Seg::Index(_) => {
                // `- key: value` is the same as the key indented by two; treat it so while searching.
                let l = lines[i].clone();
                let inner = l.trim_start()[1..].trim_start();
                let shift = l.len() - inner.len();
                lines[i] = format!("{}{inner}", " ".repeat(shift));
                let ok = !last && {
                    let mut sub: Vec<String> = lines[i..end].to_vec();
                    let ok = yaml_line(&mut sub, &path[depth + 1..], v);
                    lines.splice(i..end, sub);
                    ok
                };
                let restored =
                    format!("{}-{}{}", &l[..level], " ".repeat(shift - level - 1), lines[i].trim_start());
                lines[i] = restored;
                return ok;
            }
            Seg::Any => return false,
        }
    }
    false
}
fn yaml_append(lines: &mut Vec<String>, at: usize, indent: usize, seg: &Seg, v: &Value) -> bool {
    let Seg::Key(k) = seg else { return false };
    let mut at = at.min(lines.len());
    while at > 0 && lines[at - 1].trim().is_empty() {
        at -= 1;
    }
    lines.insert(
        at,
        format!("{}{}: {}", " ".repeat(indent), yaml_scalar(&Value::String(k.clone())), yaml_scalar(v)),
    );
    true
}
/// The key of a mapping line and the offset just after its colon.
fn yaml_key(t: &str) -> Option<(String, usize)> {
    if let Some(q) = t.chars().next().filter(|c| "\"'".contains(*c)) {
        let end = t[1..].find(q)? + 1;
        let after = &t[end + 1..];
        return after
            .trim_start()
            .starts_with(':')
            .then(|| (t[1..end].to_owned(), end + 2 + after.len() - after.trim_start().len()));
    }
    let i = t.find(": ").or_else(|| t.ends_with(':').then(|| t.len() - 1))?;
    Some((t[..i].trim_end().to_owned(), i + 1))
}
fn yaml_comment(rest: &str) -> Option<&str> {
    let mut q = None;
    let b = rest.as_bytes();
    for (i, c) in rest.char_indices() {
        match (q, c) {
            (None, '"' | '\'') => q = Some(c),
            (Some(x), c) if x == c => q = None,
            (None, '#') if i > 0 && b[i - 1] == b' ' => return Some(&rest[i..]),
            _ => {}
        }
    }
    None
}

fn toml(input: &str, edits: &[Edit]) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = input.parse().map_err(|e: toml_edit::TomlError| e.to_string())?;
    for e in edits {
        let segs: Vec<_> = e.key.split('.').collect();
        let mut item = doc.as_item_mut();
        for s in &segs[..segs.len() - 1] {
            if !item.is_table_like() {
                return Err(format!("{} is not a section", e.key));
            }
            item = &mut item[*s];
            if item.is_none() {
                *item = toml_edit::table();
            }
        }
        if !item.is_table_like() {
            return Err(format!("{} is not a section", e.key));
        }
        let last = segs[segs.len() - 1];
        let cur = item
            .get(last)
            .and_then(|i| i.as_value())
            .map(|v| v.as_str().map_or_else(|| v.to_string().trim().to_owned(), str::to_owned));
        if e.only_if.is_some() && cur.is_none() || !applies(&e.only_if, cur.as_deref()) {
            continue;
        }
        let was_text = item.get(last).is_some_and(|i| i.is_str());
        let mut v: toml_edit::Value =
            match if was_text { Value::String(text(&e.value)) } else { typed(&e.value) } {
                Value::Bool(b) => b.into(),
                Value::Number(n) if n.is_i64() => n.as_i64().unwrap_or_default().into(),
                Value::Number(n) => n.as_f64().unwrap_or_default().into(),
                v => text(&v).into(),
            };
        if let Some(old) = item.get(last).and_then(|i| i.as_value()) {
            *v.decor_mut() = old.decor().clone();
        }
        item[last] = toml_edit::Item::Value(v);
    }
    Ok(doc.to_string())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}
/// Sets element text by path (`root.child.leaf`). Missing leaves are added to an existing parent.
fn xml(input: &str, edits: &[Edit]) -> Result<String, String> {
    let mut s = if input.trim().is_empty() {
        let root = edits.first().and_then(|e| e.key.split('.').next()).unwrap_or("config");
        format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<{root}>\n</{root}>\n")
    } else {
        input.to_owned()
    };
    for e in edits {
        let want: Vec<&str> = e.key.trim_start_matches('/').split(['.', '/']).collect();
        // Only names that XML allows, or the file could not be read afterwards.
        let name = |n: &&str| {
            n.starts_with(|c: char| c.is_alphabetic() || c == '_')
                && n.chars().all(|c| c.is_alphanumeric() || "_-:".contains(c))
        };
        if !want.iter().all(name) {
            return Err(format!("{} is not an XML path", e.key));
        }
        let value = xml_escape(&text(&e.value));
        match xml_find(&s, &want)? {
            Some((a, b, false)) => {
                if applies(&e.only_if, Some(&xml_unescape(s[a..b].trim()))) {
                    s.replace_range(a..b, &value);
                }
            }
            // `<tag/>` becomes `<tag>value</tag>`.
            Some((a, b, true)) => {
                if applies(&e.only_if, Some("")) {
                    let tag = want[want.len() - 1];
                    let open = s[a..b].trim_end_matches("/>").trim_end().to_owned();
                    s.replace_range(a..b, &format!("{open}>{value}</{tag}>"));
                }
            }
            None if e.only_if.is_none() && want.len() > 1 => {
                for n in (1..want.len()).rev() {
                    if let Some((_, b, false)) = xml_find(&s, &want[..n])? {
                        let new =
                            want[n..].iter().rev().fold(value.clone(), |acc, t| format!("<{t}>{acc}</{t}>"));
                        let line = s[..b].rfind('\n').map_or(0, |i| i + 1);
                        let pad = &s[line..b];
                        let (at, new) =
                            if pad.trim().is_empty() { (line, format!("{pad}  {new}\n")) } else { (b, new) };
                        s.insert_str(at, &new);
                        break;
                    }
                }
            }
            None => {}
        }
    }
    Ok(s)
}
/// Byte range of an element's content, or of the whole tag when it is self-closing.
fn xml_find(s: &str, want: &[&str]) -> Result<Option<(usize, usize, bool)>, String> {
    let mut stack: Vec<(&str, usize)> = Vec::new();
    let mut i = 0;
    let matches = |st: &[(&str, usize)], extra: Option<&str>| {
        st.len() + extra.iter().count() == want.len()
            && st.iter().map(|x| x.0).chain(extra).eq(want.iter().copied())
    };
    while let Some(o) = s[i..].find('<') {
        let at = i + o;
        let r = &s[at..];
        let skip = |end: &str| {
            r.find(end).map(|e| at + e + end.len()).ok_or_else(|| "unterminated markup".to_owned())
        };
        if r.starts_with("<!--") {
            i = skip("-->")?;
            continue;
        }
        if r.starts_with("<![CDATA[") {
            i = skip("]]>")?;
            continue;
        }
        if r.starts_with("<?") {
            i = skip("?>")?;
            continue;
        }
        if r.starts_with("<!") {
            i = skip(">")?;
            continue;
        }
        let mut q = None;
        let close = r
            .char_indices()
            .find(|&(_, c)| match (q, c) {
                (None, '"' | '\'') => {
                    q = Some(c);
                    false
                }
                (Some(x), c) if c == x => {
                    q = None;
                    false
                }
                (None, '>') => true,
                _ => false,
            })
            .map(|(n, _)| at + n)
            .ok_or("unterminated tag")?;
        let name = r[1..]
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .next()
            .unwrap_or("");
        if r.starts_with("</") {
            let (open, start) = stack.last().copied().ok_or("unexpected closing tag")?;
            if open != name {
                return Err(format!("expected </{open}>, found </{name}>"));
            }
            if matches(&stack, None) {
                return Ok(Some((start, at, false)));
            }
            stack.pop();
        } else if s[..close].ends_with('/') {
            if matches(&stack, Some(name)) {
                return Ok(Some((at, close + 1, true)));
            }
        } else {
            if stack.len() > 512 {
                return Err("nested too deeply".into());
            }
            stack.push((name, close + 1));
        }
        i = close + 1;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    fn e(k: &str, v: &str) -> Edit {
        Edit { key: k.into(), value: v.into(), only_if: None, regex: false }
    }
    fn when(k: &str, c: &str, v: &str) -> Edit {
        Edit { only_if: Some(c.into()), ..e(k, v) }
    }
    fn go(f: Format, i: &str, ed: &[Edit]) -> String {
        apply(f, i, ed).unwrap()
    }

    #[test]
    fn properties_keep_comments_and_escape() {
        let out = go(
            Format::Properties,
            "#Minecraft\nserver-port=1\nmotd=A \\u00A7aB\nlevel\\:x = 1\n",
            &[e("server-port", "25565"), e("query.port", "25565"), e("motd", "§aHi: ü")],
        );
        assert_eq!(
            out,
            "#Minecraft\nserver-port=25565\nmotd=\\u00A7aHi: \\u00FC\nlevel\\:x = 1\nquery.port=25565\n"
        );
    }
    #[test]
    fn whole_lines() {
        assert_eq!(go(Format::File, "a\n#port = 5432\n", &[e("#port =", "port = 9")]), "a\nport = 9\n");
    }
    #[test]
    fn ini_sections_with_dots() {
        let out = go(
            Format::Ini,
            "; top\n[/Script/X.Y]\nMax = 1\n\n[B]\nMax=2\n",
            &[e("[/Script/X.Y].Max", "9"), e("[/Script/X.Y].New", "n"), e("B.Max", "3"), e("[C D].k", "v")],
        );
        assert_eq!(out, "; top\n[/Script/X.Y]\nMax = 9\nNew=n\n\n[B]\nMax=3\n\n[C D]\nk=v\n");
    }
    #[test]
    fn json_types_and_paths() {
        let out = go(
            Format::Json,
            "{\n    \"port\": 1,\n    \"name\": \"007\",\n    \"a\": {\"b\": [1]}\n}",
            &[e("port", "25"), e("name", "008"), e("a.b[0]", "2"), e("x.y", "true")],
        );
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            serde_json::json!({"port": 25, "name": "008", "a": {"b": [2]}, "x": {"y": true}})
        );
        assert!(out.contains("\n    \"port\""));
    }
    #[test]
    fn yaml_keeps_comments() {
        let src = "# proxy\nlisteners:\n- query_port: 1 # q\n  host: 0.0.0.0:1\nservers:\n  lobby:\n    address: localhost:2\n  other:\n    address: 10.0.0.1 # keep\nname: 'x'\n";
        let out = go(
            Format::Yaml,
            src,
            &[
                e("listeners[0].query_port", "25"),
                e("listeners[0].host", "0.0.0.0:25"),
                when("servers.*.address", "regex:^(127.0.0.1|localhost)", "172.17.0.1"),
                e("added", "a: b"),
            ],
        );
        assert_eq!(
            out,
            "# proxy\nlisteners:\n- query_port: 25 # q\n  host: \"0.0.0.0:25\"\nservers:\n  lobby:\n    address: 172.17.0.1\n  other:\n    address: 10.0.0.1 # keep\nname: 'x'\nadded: \"a: b\"\n"
        );
    }
    #[test]
    fn yaml_falls_back_when_a_line_edit_is_not_possible() {
        let out = go(Format::Yaml, "a: {b: 1, c: 2}\n", &[e("a.b", "5")]);
        assert_eq!(
            serde_yaml_ng::from_str::<Value>(&out).unwrap(),
            serde_json::json!({"a": {"b": 5, "c": 2}})
        );
    }
    #[test]
    fn toml_keeps_comments() {
        assert_eq!(
            go(Format::Toml, "# v\nbind = \"0:1\" # b\n[a]\nx = 1\n", &[e("bind", "0:2"), e("a.x", "2")]),
            "# v\nbind = \"0:2\" # b\n[a]\nx = 2\n"
        );
    }
    #[test]
    fn xml_elements() {
        let src = "<?xml version=\"1.0\"?>\n<!-- c --><cfg a=\"1>2\">\n  <opts>\n    <name>old</name>\n    <pw/>\n  </opts>\n</cfg>\n";
        let out = go(
            Format::Xml,
            src,
            &[e("cfg.opts.name", "A & B"), e("cfg.opts.pw", "x"), e("cfg.opts.max", "5")],
        );
        assert_eq!(
            out,
            "<?xml version=\"1.0\"?>\n<!-- c --><cfg a=\"1>2\">\n  <opts>\n    <name>A &amp; B</name>\n    <pw>x</pw>\n    <max>5</max>\n  </opts>\n</cfg>\n"
        );
    }
    proptest! {
        #[test]
        fn never_panics(s in "[a-c:=\\[\\]{}<>/#\\-\\n \"'.\\\\!&*|]{0,80}", k in "[a-c.\\[\\]*0-9]{0,12}") {
            for f in [Format::File, Format::Properties, Format::Json, Format::Ini, Format::Yaml, Format::Xml, Format::Toml] { let _ = run(f, &s, &[e(&k, "v"), when(&k, "x", "y")]); }
        }
        #[test]
        fn property_values_round_trip(v in "\\PC{0,30}") {
            let out = go(Format::Properties, "k=1\n", &[e("k", &v)]);
            prop_assert_eq!(prop_split(out.trim_end_matches('\n')).unwrap().1, v);
        }
    }
}
