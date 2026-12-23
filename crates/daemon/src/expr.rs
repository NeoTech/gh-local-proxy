//! The `${{ … }}` language of workflow files.

use serde_json::Value;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Success,
    Failure,
    Cancelled,
    /// Something this waits for was skipped.
    Skipped,
}

pub struct Scope<'a> {
    /// `github`, `env`, `steps` and so on, by name.
    pub root: &'a Value,
    pub status: Status,
    /// Where `hashFiles` looks.
    pub folder: Option<&'a Path>,
}

type R<T> = Result<T, String>;

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

pub fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => (f as i64).to_string(),
            _ => n.to_string(),
        },
        Value::Array(_) => "Array".into(),
        Value::Object(_) => "Object".into(),
        v => v.to_string(),
    }
}

fn number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => *b as u8 as f64,
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) if s.trim().is_empty() => 0.0,
        Value::String(s) => match s.trim().strip_prefix("0x") {
            Some(h) => i64::from_str_radix(h, 16).map_or(f64::NAN, |n| n as f64),
            None => s.trim().parse().unwrap_or(f64::NAN),
        },
        _ => f64::NAN,
    }
}

fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.to_lowercase() == b.to_lowercase(),
        (Value::Array(_) | Value::Object(_), _) | (_, Value::Array(_) | Value::Object(_)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => number(a) == number(b),
    }
}

fn order(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::String(a), Value::String(b)) => Some(a.to_lowercase().cmp(&b.to_lowercase())),
        _ => number(a).partial_cmp(&number(b)),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Text(String),
    Number(f64),
    Name(String),
    Sign(&'static str),
}

const SIGNS: [&str; 17] = ["&&", "||", "==", "!=", "<=", ">=", "<", ">", "!", "(", ")", "[", "]", ".", ",", "*", "-"];

fn tokens(s: &str) -> R<Vec<Token>> {
    let (mut out, mut rest) = (Vec::new(), s.trim_start());
    while let Some(c) = rest.chars().next() {
        let used;
        if c == '\'' {
            let (mut word, mut at) = (String::new(), 1);
            loop {
                let end = rest[at..].find('\'').ok_or("a text is not closed")?;
                word += &rest[at..at + end];
                at += end + 1;
                if !rest[at..].starts_with('\'') {
                    break;
                }
                word.push('\'');
                at += 1;
            }
            out.push(Token::Text(word));
            used = at;
        } else if c.is_ascii_digit() || (c == '-' && rest[1..].starts_with(|c: char| c.is_ascii_digit())) {
            used = rest[1..].find(|c: char| !c.is_ascii_alphanumeric() && c != '.').map_or(rest.len(), |i| i + 1);
            let n = number(&rest[..used].into());
            if n.is_nan() {
                return Err(format!("{} is not a number", &rest[..used]));
            }
            out.push(Token::Number(n));
        } else if c.is_ascii_alphabetic() || c == '_' {
            used = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-').unwrap_or(rest.len());
            out.push(Token::Name(rest[..used].into()));
        } else {
            let sign = SIGNS.iter().find(|s| rest.starts_with(**s)).ok_or_else(|| format!("unexpected '{c}'"))?;
            out.push(Token::Sign(sign));
            used = sign.len();
        }
        rest = rest[used..].trim_start();
    }
    Ok(out)
}

struct Reader<'a> {
    t: Vec<Token>,
    i: usize,
    depth: usize,
    s: &'a Scope<'a>,
}

impl Reader<'_> {
    fn eat(&mut self, sign: &str) -> bool {
        let hit = matches!(self.t.get(self.i), Some(Token::Sign(s)) if *s == sign);
        self.i += hit as usize;
        hit
    }

    fn need(&mut self, sign: &str) -> R<()> {
        if self.eat(sign) { Ok(()) } else { Err(format!("'{sign}' is missing")) }
    }

    /// `live` is false for the side of `&&` or `||` that does not count, so
    /// that nothing there can fail.
    fn or(&mut self, live: bool) -> R<Value> {
        self.depth += 1;
        if self.depth > 50 {
            return Err("it is nested too deeply".into());
        }
        let mut a = self.and(live)?;
        while self.eat("||") {
            let done = truthy(&a);
            let b = self.and(live && !done)?;
            if !done {
                a = b;
            }
        }
        self.depth -= 1;
        Ok(a)
    }

    fn and(&mut self, live: bool) -> R<Value> {
        let mut a = self.compare(live)?;
        while self.eat("&&") {
            let on = truthy(&a);
            let b = self.compare(live && on)?;
            if on {
                a = b;
            }
        }
        Ok(a)
    }

    fn compare(&mut self, live: bool) -> R<Value> {
        let mut a = self.not(live)?;
        loop {
            let Some(sign) = ["==", "!=", "<=", ">=", "<", ">"].into_iter().find(|s| self.eat(s)) else { return Ok(a) };
            let b = self.not(live)?;
            let o = order(&a, &b);
            a = match sign {
                "==" => same(&a, &b),
                "!=" => !same(&a, &b),
                "<=" => o.is_some_and(|o| o.is_le()),
                ">=" => o.is_some_and(|o| o.is_ge()),
                "<" => o.is_some_and(|o| o.is_lt()),
                _ => o.is_some_and(|o| o.is_gt()),
            }
            .into();
        }
    }

    fn not(&mut self, live: bool) -> R<Value> {
        let mut flip = None;
        while self.eat("!") {
            flip = Some(!flip.unwrap_or(false));
        }
        let v = self.path(live)?;
        Ok(match flip {
            Some(f) => (truthy(&v) != f).into(),
            None => v,
        })
    }

    fn path(&mut self, live: bool) -> R<Value> {
        let mut v = self.one(live)?;
        // After `.*` every further step goes for each of the values.
        let mut each = false;
        loop {
            let key = if self.eat(".") {
                match self.t.get(self.i).cloned() {
                    Some(Token::Name(n)) => {
                        self.i += 1;
                        Some(Value::String(n))
                    }
                    _ => {
                        self.need("*")?;
                        None
                    }
                }
            } else if self.eat("[") {
                let key = if self.eat("*") { None } else { Some(self.or(live)?) };
                self.need("]")?;
                key
            } else {
                return Ok(v);
            };
            v = match key {
                None => {
                    each = true;
                    match v {
                        Value::Object(o) => o.into_iter().map(|(_, v)| v).collect(),
                        Value::Array(a) => Value::Array(a),
                        _ => Value::Array(vec![]),
                    }
                }
                Some(k) if each => match v {
                    Value::Array(a) => a.iter().map(|v| get(v, &k)).filter(|v| !v.is_null()).collect(),
                    _ => Value::Null,
                },
                Some(k) => get(&v, &k),
            };
        }
    }

    fn one(&mut self, live: bool) -> R<Value> {
        self.i += 1;
        match self.t.get(self.i - 1).cloned() {
            Some(Token::Text(s)) => Ok(s.into()),
            Some(Token::Number(n)) => Ok(n.into()),
            Some(Token::Sign("(")) => {
                let v = self.or(live)?;
                self.need(")")?;
                Ok(v)
            }
            Some(Token::Name(n)) if self.eat("(") => {
                let mut args = Vec::new();
                while !self.eat(")") {
                    if !args.is_empty() {
                        self.need(",")?;
                    }
                    args.push(self.or(live)?);
                }
                if live { self.call(&n, &args) } else { Ok(Value::Null) }
            }
            Some(Token::Name(n)) => match n.as_str() {
                "true" => Ok(true.into()),
                "false" => Ok(false.into()),
                "null" => Ok(Value::Null),
                "NaN" | "Infinity" => Ok(Value::Null),
                _ => match self.s.root.as_object().and_then(|o| o.iter().find(|(k, _)| k.eq_ignore_ascii_case(&n))) {
                    Some((_, v)) => Ok(v.clone()),
                    None => Err(format!("'{n}' is not known here")),
                },
            },
            _ => Err("it ends too early or has a stray sign".into()),
        }
    }

    fn call(&self, name: &str, args: &[Value]) -> R<Value> {
        let arg = |i: usize| args.get(i).ok_or_else(|| format!("{name} needs more values"));
        let lower = |i: usize| arg(i).map(|v| text(v).to_lowercase());
        Ok(match name.to_ascii_lowercase().as_str() {
            "success" => (self.s.status == Status::Success).into(),
            "failure" => (self.s.status == Status::Failure).into(),
            "cancelled" => (self.s.status == Status::Cancelled).into(),
            "always" => true.into(),
            "contains" => match arg(0)? {
                Value::Array(a) => a.iter().any(|v| args.get(1).is_some_and(|w| same(v, w))).into(),
                _ => lower(0)?.contains(&lower(1)?).into(),
            },
            "startswith" => lower(0)?.starts_with(&lower(1)?).into(),
            "endswith" => lower(0)?.ends_with(&lower(1)?).into(),
            "format" => format(&text(arg(0)?), &args[1..])?.into(),
            "join" => {
                let sep = args.get(1).map_or(",".into(), text);
                match arg(0)? {
                    Value::Array(a) => a.iter().map(text).collect::<Vec<_>>().join(&sep).into(),
                    v => text(v).into(),
                }
            }
            "tojson" => serde_json::to_string_pretty(arg(0)?).unwrap().into(),
            "fromjson" => serde_json::from_str(&text(arg(0)?)).map_err(|e| format!("fromJSON got something that is not JSON: {e}"))?,
            "hashfiles" => match self.s.folder {
                Some(f) => crate::flow::hash_files(f, &args.iter().map(text).collect::<Vec<_>>()).into(),
                None => return Err("hashFiles only works in steps".into()),
            },
            _ => return Err(format!("there is no function {name}")),
        })
    }
}

fn get(v: &Value, key: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let k = text(key);
            o.get(&k).or_else(|| o.iter().find(|(n, _)| n.eq_ignore_ascii_case(&k)).map(|(_, v)| v)).cloned().unwrap_or_default()
        }
        Value::Array(a) => {
            let n = number(key);
            if n >= 0.0 { a.get(n as usize).cloned().unwrap_or_default() } else { Value::Null }
        }
        _ => Value::Null,
    }
}

fn format(pattern: &str, args: &[Value]) -> R<String> {
    let (mut out, mut rest) = (String::new(), pattern);
    while let Some(i) = rest.find(['{', '}']) {
        out += &rest[..i];
        let sign = &rest[i..i + 1];
        rest = &rest[i + 1..];
        if let Some(r) = rest.strip_prefix(sign) {
            out += sign;
            rest = r;
        } else if let Some((n, r)) = rest.split_once('}').filter(|_| sign == "{") {
            let n: usize = n.trim().parse().map_err(|_| "format has a broken {…}")?;
            out += &text(args.get(n).ok_or("format needs more values")?);
            rest = r;
        } else {
            return Err("format has a stray brace".into());
        }
    }
    Ok(out + rest)
}

pub fn eval(expression: &str, s: &Scope) -> R<Value> {
    let bad = |e: String| format!("Cannot work out '{}': {e}", expression.trim());
    let mut r = Reader { t: tokens(expression).map_err(bad)?, i: 0, depth: 0, s };
    let v = r.or(true).map_err(bad)?;
    if r.i < r.t.len() { Err(bad("there is something left over at the end".into())) } else { Ok(v) }
}

/// Splits off the first `${{ … }}`: before, inside, after.
fn split(s: &str) -> Option<(&str, &str, &str)> {
    let start = s.find("${{")?;
    let mut quoted = false;
    for (i, c) in s[start + 3..].char_indices() {
        match c {
            '\'' => quoted = !quoted,
            '}' if !quoted && s[start + 3 + i..].starts_with("}}") => {
                let at = start + 3 + i;
                return Some((&s[..start], &s[start + 3..at], &s[at + 2..]));
            }
            _ => {}
        }
    }
    None
}

/// Fills in every `${{ … }}` of a text.
pub fn fill(template: &str, s: &Scope) -> R<String> {
    let (mut out, mut rest) = (String::new(), template);
    while let Some((before, inside, after)) = split(rest) {
        out += before;
        out += &text(&eval(inside, s)?);
        rest = after;
    }
    Ok(out + rest)
}

/// Like `fill` for any value. A lone `${{ … }}` keeps its type.
pub fn value(v: &Value, s: &Scope) -> R<Value> {
    Ok(match v {
        Value::String(t) => match split(t.trim()) {
            Some(("", inside, "")) => eval(inside, s)?,
            _ => fill(t, s)?.into(),
        },
        Value::Array(a) => Value::Array(a.iter().map(|v| value(v, s)).collect::<R<_>>()?),
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| Ok((k.clone(), value(v, s)?))).collect::<R<_>>()?),
        v => v.clone(),
    })
}

/// An `if:`. Without a word about the status it also needs success so far.
pub fn condition(v: Option<&Value>, s: &Scope) -> R<bool> {
    let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(s.status == Status::Success) };
    let raw = text(v);
    let inner = match split(raw.trim()) {
        Some(("", inside, "")) => inside.to_owned(),
        // Mixed with plain text it is never empty, so always true. As on GitHub.
        Some(_) => return Ok(!fill(&raw, s)?.is_empty() && s.status == Status::Success),
        None => raw,
    };
    let asks = tokens(&inner)?.windows(2).any(|w| {
        matches!(&w[0], Token::Name(n) if ["success", "failure", "cancelled", "always"].contains(&n.to_ascii_lowercase().as_str()))
            && w[1] == Token::Sign("(")
    });
    Ok((asks || s.status == Status::Success) && truthy(&eval(&inner, s)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn expressions() {
        let root = json!({
            "github": { "ref": "refs/heads/main", "event": { "commits": [{ "id": "a" }, { "id": "b" }] } },
            "matrix": { "node": 20, "os": "Linux", "v": 1.5 }, "steps": { "my-step": { "outputs": { "x": "" } } }, "env": { "A": "it's" },
        });
        let s = Scope { root: &root, status: Status::Success, folder: None };
        let e = |t: &str| eval(t, &s).unwrap();
        assert_eq!(e("github.ref == 'REFS/heads/main' && matrix.node >= 18"), true);
        assert_eq!(e("matrix['OS']"), "Linux");
        assert_eq!(e("join(github.event.commits.*.id, '-')"), "a-b");
        assert_eq!(e("github.event.commits[1].id"), "b");
        assert_eq!(e("steps.my-step.outputs.x || 'none'"), "none");
        assert_eq!(e("steps.my-step.outputs.x != '' && fromJSON(steps.my-step.outputs.x)"), false);
        assert_eq!(e("format('{0} {{x}} {1}', 'a', matrix.node)"), "a {x} 20");
        assert_eq!(e("contains(fromJSON('[\"x\",\"y\"]'), 'Y')"), true);
        assert_eq!(e("!(1 == 2) && !null"), true);
        assert_eq!(e("'20' == 20"), true);
        assert_eq!(e("'it''s' == env.a"), true);
        assert_eq!(fill("n=${{ matrix.node }} ${{ '}}' }} ${{matrix.v}} $HOME", &s).unwrap(), "n=20 }} 1.5 $HOME");
        assert_eq!(value(&json!("${{ matrix.node }}"), &s).unwrap(), 20);
        for bad in ["nope.x", "1 +", "foo()", "(1", "'a", "1 2", ""] {
            assert!(eval(bad, &s).is_err(), "{bad}");
        }
    }

    #[test]
    fn conditions() {
        let root = json!({ "github": { "ref": "x" } });
        let c = |t: &str, status| condition(Some(&json!(t)), &Scope { root: &root, status, folder: None }).unwrap();
        assert!(c("github.ref == 'x'", Status::Success));
        assert!(!c("github.ref == 'x'", Status::Failure));
        assert!(c("${{ failure() && github.ref == 'x' }}", Status::Failure));
        assert!(c("always()", Status::Cancelled));
        assert!(!c("failure()", Status::Success));
        assert!(condition(None, &Scope { root: &root, status: Status::Success, folder: None }).unwrap());
    }
}
