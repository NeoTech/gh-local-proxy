//! A small GraphQL reader: enough to answer any selection gh asks for, without
//! a schema. Fields nobody knows come back as null or as an empty list.

use serde_json::{Map, Value, json};
use std::collections::HashMap;

pub type Args = Map<String, Value>;

#[derive(Debug)]
enum Arg {
    Var(String),
    Const(Value),
    List(Vec<Arg>),
    Object(Vec<(String, Arg)>),
}

#[derive(Debug)]
enum Sel {
    Field { key: String, name: String, args: Vec<(String, Arg)>, on: Vec<Cond>, sel: Vec<Sel> },
    Inline { kind: Option<String>, on: Vec<Cond>, sel: Vec<Sel> },
    Spread { name: String, on: Vec<Cond> },
}

/// `@include(if: …)` or `@skip(if: …)`.
#[derive(Debug)]
struct Cond {
    want: bool,
    arg: Arg,
}

#[derive(Debug)]
struct Op {
    kind: String,
    name: String,
    defaults: Vec<(String, Arg)>,
    sel: Vec<Sel>,
}

#[derive(Debug, Default)]
pub struct Doc {
    ops: Vec<Op>,
    fragments: HashMap<String, (String, Vec<Sel>)>,
}

pub fn tokens(text: &str) -> Result<Vec<String>, String> {
    let b = text.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        let start = i;
        match b[i] {
            c if c.is_ascii_whitespace() || c == b',' => {
                i += 1;
                continue;
            }
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'"' if b[i..].starts_with(b"\"\"\"") => {
                let end = text[i + 3..].find("\"\"\"").ok_or("open string")?;
                i += end + 6;
                out.push(serde_json::to_string(text[start + 3..i - 3].trim()).unwrap());
                continue;
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'.' if b[i..].starts_with(b"...") => i += 3,
            c if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b"_-+.".contains(&b[i])) && !b[i..].starts_with(b"...") {
                    i += 1;
                }
            }
            c if c.is_ascii() => i += 1,
            _ => return Err("unexpected character".into()),
        }
        out.push(text.get(start..i).ok_or("open string")?.to_owned());
    }
    Ok(out)
}

/// A question about local and GitHub repositories, taken apart.
#[derive(Debug, PartialEq)]
pub struct Halves {
    pub here: String,
    pub github: String,
    /// The names of what GitHub is asked for.
    pub keys: Vec<String>,
}

/// gh asks about every remote of a project in one query. None if this is not
/// such a mix.
pub fn halves(body: &[u8]) -> Option<Halves> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let text = body["query"].as_str().filter(|q| q.contains(glp_core::LOCAL_OWNER))?;
    let t = tokens(text).ok()?;
    let close = |open: usize| {
        let mut depth = 0;
        (open..t.len()).find(|i| {
            depth += matches!(t[*i].as_str(), "(" | "{" | "[") as i32 - matches!(t[*i].as_str(), ")" | "}" | "]") as i32;
            depth == 0
        })
    };
    // Finds the only operation. With variables it is not one of these.
    let (mut i, mut op) = (0, None);
    while i < t.len() {
        let kind = t[i].as_str();
        let open = i + t[i..].iter().position(|w| w == "{")?;
        match kind {
            "fragment" => {}
            "query" | "{" if op.is_none() && !t[i..open].contains(&"(".to_owned()) => op = Some(open),
            _ => return None,
        }
        i = close(open)? + 1;
    }
    let (open, end) = (op?, close(op?)?);
    let (mut local, mut far, mut keys) = (Vec::new(), Vec::new(), Vec::new());
    let mut mixed = false;
    let mut i = open + 1;
    while i < end {
        let (start, key) = (i, t[i].clone());
        if key == "..." {
            return None;
        }
        i += if t[i + 1] == ":" { 2 } else { 0 };
        let name = t[i].clone();
        i += 1;
        let args = i;
        while matches!(t[i].as_str(), "(" | "{" | "@") {
            i = if t[i] == "@" { i + 2 } else { close(i)? + 1 };
        }
        let owner = t[args..i].windows(3).find(|w| w[0] == "owner" && w[1] == ":").map(|w| w[2].trim_matches('"').to_ascii_lowercase());
        if name == "repository" && owner.as_deref() == Some(glp_core::LOCAL_OWNER) {
            local.extend(start..i);
        } else {
            mixed |= name == "repository";
            keys.push(key);
            far.extend(start..i);
        }
    }
    if !mixed || local.is_empty() {
        return None;
    }
    let with = |part: &[usize]| {
        let all = (0..=open).chain(part.iter().copied()).chain(end..t.len());
        json!({ "query": all.map(|i| t[i].as_str()).collect::<Vec<_>>().join(" ") }).to_string()
    };
    Some(Halves { here: with(&local), github: with(&far), keys })
}

struct Reader {
    t: Vec<String>,
    i: usize,
    depth: usize,
}

type R<T> = Result<T, String>;

impl Reader {
    fn peek(&self) -> &str {
        self.t.get(self.i).map_or("", String::as_str)
    }

    fn next(&mut self) -> R<String> {
        self.i += 1;
        self.t.get(self.i - 1).cloned().ok_or("the query ends too early".into())
    }

    fn eat(&mut self, what: &str) -> bool {
        let hit = self.peek() == what;
        self.i += hit as usize;
        hit
    }

    fn need(&mut self, what: &str) -> R<()> {
        if self.eat(what) { Ok(()) } else { Err(format!("expected {what}, found {}", self.peek())) }
    }

    fn deeper(&mut self) -> R<()> {
        self.depth += 1;
        if self.depth > 60 { Err("the query is nested too deeply".into()) } else { Ok(()) }
    }

    fn arg(&mut self) -> R<Arg> {
        self.deeper()?;
        let t = self.next()?;
        let out = match t.as_str() {
            "$" => Arg::Var(self.next()?),
            "[" => {
                let mut all = Vec::new();
                while !self.eat("]") {
                    all.push(self.arg()?);
                }
                Arg::List(all)
            }
            "{" => {
                let mut all = Vec::new();
                while !self.eat("}") {
                    let name = self.next()?;
                    self.need(":")?;
                    all.push((name, self.arg()?));
                }
                Arg::Object(all)
            }
            // Numbers, strings, true, false and null read as JSON; the rest is an enum.
            t => Arg::Const(serde_json::from_str(t).unwrap_or_else(|_| t.into())),
        };
        self.depth -= 1;
        Ok(out)
    }

    fn args(&mut self) -> R<Vec<(String, Arg)>> {
        let mut all = Vec::new();
        if self.eat("(") {
            while !self.eat(")") {
                let name = self.next()?;
                self.need(":")?;
                all.push((name, self.arg()?));
            }
        }
        Ok(all)
    }

    fn conditions(&mut self) -> R<Vec<Cond>> {
        let mut all = Vec::new();
        while self.eat("@") {
            let name = self.next()?;
            let mut args = self.args()?;
            if (name == "include" || name == "skip") && !args.is_empty() {
                all.push(Cond { want: name == "include", arg: args.remove(0).1 });
            }
        }
        Ok(all)
    }

    fn selection(&mut self) -> R<Vec<Sel>> {
        let mut all = Vec::new();
        if !self.eat("{") {
            return Ok(all);
        }
        self.deeper()?;
        while !self.eat("}") {
            if self.eat("...") {
                let kind = if self.eat("on") {
                    Some(self.next()?)
                } else if matches!(self.peek(), "{" | "@") {
                    None
                } else {
                    let name = self.next()?;
                    all.push(Sel::Spread { name, on: self.conditions()? });
                    continue;
                };
                all.push(Sel::Inline { kind, on: self.conditions()?, sel: self.selection()? });
                continue;
            }
            let key = self.next()?;
            let name = if self.eat(":") { self.next()? } else { key.clone() };
            all.push(Sel::Field { key, name, args: self.args()?, on: self.conditions()?, sel: self.selection()? });
        }
        self.depth -= 1;
        Ok(all)
    }
}

pub fn parse(text: &str) -> R<Doc> {
    let mut r = Reader { t: tokens(text)?, i: 0, depth: 0 };
    let mut doc = Doc::default();
    while r.i < r.t.len() {
        if r.peek() == "{" {
            doc.ops.push(Op { kind: "query".into(), name: String::new(), defaults: vec![], sel: r.selection()? });
            continue;
        }
        let kind = r.next()?;
        if kind == "fragment" {
            let name = r.next()?;
            r.need("on")?;
            let on = r.next()?;
            r.conditions()?;
            doc.fragments.insert(name, (on, r.selection()?));
            continue;
        }
        let name = if matches!(r.peek(), "(" | "{" | "@") { String::new() } else { r.next()? };
        let mut defaults = Vec::new();
        if r.eat("(") {
            while !r.eat(")") {
                r.need("$")?;
                let var = r.next()?;
                r.need(":")?;
                while !matches!(r.peek(), "=" | "$" | ")" | "") {
                    r.i += 1;
                }
                if r.eat("=") {
                    defaults.push((var, r.arg()?));
                }
            }
        }
        r.conditions()?;
        doc.ops.push(Op { kind, name, defaults, sel: r.selection()? });
    }
    Ok(doc)
}

impl Doc {
    /// The names asked for at the top, over all operations.
    pub fn roots(&self) -> Vec<&str> {
        self.ops
            .iter()
            .flat_map(|o| o.sel.iter().map(move |s| (o, s)))
            .map(|(o, s)| match s {
                Sel::Field { name, .. } if o.kind == "query" => name.as_str(),
                _ => "?",
            })
            .collect()
    }
}

pub enum Out<O> {
    Val(Value),
    Obj(O),
    List(Vec<O>),
}

/// An error in the shape gh looks for.
#[derive(Debug)]
pub struct Fail {
    pub kind: &'static str,
    pub text: String,
}

pub trait Source {
    type Obj;
    fn root(&self, mutation: bool) -> Self::Obj;
    fn kind(&self, o: &Self::Obj) -> &'static str;
    fn field(&mut self, o: &Self::Obj, name: &str, args: &Args) -> Result<Out<Self::Obj>, Fail>;
}

/// Whether a fragment on `on` applies to a `kind`.
fn applies(on: &str, kind: &str) -> bool {
    let faces: &[&str] = match kind {
        "User" | "Organization" => &["Actor", "RepositoryOwner", "Assignee", "Node", "ProfileOwner", "RequestedReviewer"],
        "Issue" | "PullRequest" => &["Node", "Assignable", "Labelable", "Closable", "Lockable", "Comment", "UniformResourceLocatable"],
        _ => &["Node", "RepositoryInfo"],
    };
    on == kind || kind.is_empty() || faces.contains(&on)
}

struct Run<'a, S: Source> {
    doc: &'a Doc,
    vars: Map<String, Value>,
    source: &'a mut S,
    errors: Vec<Value>,
    path: Vec<Value>,
}

/// What a missing field looks like: a list gets an empty one.
fn missing(sel: &[Sel]) -> Value {
    let mut out = Map::new();
    for s in sel {
        let Sel::Field { key, name, .. } = s else { continue };
        let value = match name.as_str() {
            "nodes" | "edges" => json!([]),
            "totalCount" => json!(0),
            "pageInfo" => json!({ "hasNextPage": false, "endCursor": null }),
            _ => continue,
        };
        out.insert(key.clone(), value);
    }
    if out.is_empty() { Value::Null } else { out.into() }
}

/// Cuts a list to what `first`, `last` and `after` ask for: start, end.
pub fn window(total: usize, args: &Args) -> (usize, usize) {
    let number = |n: &str| args.get(n).and_then(Value::as_u64).map(|n| n as usize);
    let start = args.get("after").and_then(Value::as_str).and_then(|c| c.strip_prefix("at:")?.parse().ok()).unwrap_or(0).min(total);
    match (number("first"), number("last")) {
        (Some(n), _) => (start, start.saturating_add(n).min(total)),
        (None, Some(n)) => (total.saturating_sub(n).max(start), total),
        _ => (start, total),
    }
}

pub fn page_info(start: usize, end: usize, total: usize) -> Value {
    json!({ "hasNextPage": end < total, "hasPreviousPage": start > 0, "startCursor": format!("at:{start}"), "endCursor": format!("at:{end}") })
}

pub fn page(all: Vec<Value>, args: &Args) -> Value {
    let total = all.len();
    let (start, end) = window(total, args);
    let nodes = &all[start..end];
    let edges: Vec<Value> = nodes.iter().map(|n| json!({ "node": n })).collect();
    json!({ "nodes": nodes, "edges": edges, "totalCount": total, "pageInfo": page_info(start, end, total) })
}

impl<'a, S: Source> Run<'a, S> {
    fn value(&self, a: &Arg) -> Value {
        match a {
            Arg::Var(n) => self.vars.get(n).cloned().unwrap_or(Value::Null),
            Arg::Const(v) => v.clone(),
            Arg::List(l) => l.iter().map(|a| self.value(a)).collect(),
            Arg::Object(o) => Value::Object(o.iter().map(|(k, a)| (k.clone(), self.value(a))).collect()),
        }
    }

    fn wanted(&self, on: &[Cond]) -> bool {
        on.iter().all(|c| self.value(&c.arg).as_bool().unwrap_or(false) == c.want)
    }

    fn object(&mut self, o: &S::Obj, sel: &[&'a Sel]) -> Value {
        let kind = self.source.kind(o);
        let mut out = Map::new();
        for s in self.expand(sel, kind) {
            let Sel::Field { key, name, args, sel, .. } = s else { continue };
            if name == "__typename" {
                out.insert(key.clone(), kind.into());
                continue;
            }
            let args: Args = args.iter().map(|(k, a)| (k.clone(), self.value(a))).filter(|(_, v)| !v.is_null()).collect();
            self.path.push(key.clone().into());
            let below: Vec<&'a Sel> = sel.iter().collect();
            let value = match self.source.field(o, name, &args) {
                Ok(Out::Val(Value::Null)) => missing(sel),
                Ok(Out::Val(v)) => self.project(v, &below),
                Ok(Out::Obj(o)) => self.object(&o, &below),
                Ok(Out::List(l)) => {
                    let mut all = Vec::new();
                    for (i, o) in l.iter().enumerate() {
                        self.path.push(i.into());
                        all.push(self.object(o, &below));
                        self.path.pop();
                    }
                    all.into()
                }
                Err(e) => {
                    self.errors.push(json!({ "type": e.kind, "path": self.path, "message": e.text }));
                    Value::Null
                }
            };
            self.path.pop();
            merge(&mut out, key, value);
        }
        Value::Object(out)
    }

    /// The fields that apply to this kind, with fragments filled in.
    fn expand(&self, sel: &[&'a Sel], kind: &str) -> Vec<&'a Sel> {
        let mut out = Vec::new();
        let mut todo: Vec<(&'a Sel, usize)> = sel.iter().rev().map(|s| (*s, 0)).collect();
        while let Some((s, depth)) = todo.pop() {
            let (on, inner): (_, &'a [Sel]) = match s {
                Sel::Field { on, .. } => {
                    if self.wanted(on) {
                        out.push(s);
                    }
                    continue;
                }
                Sel::Inline { kind: k, on, sel } if k.as_ref().is_none_or(|k| applies(k, kind)) => (on, sel),
                Sel::Spread { name, on } => match self.doc.fragments.get(name) {
                    Some((k, sel)) if applies(k, kind) => (on, sel),
                    _ => continue,
                },
                _ => continue,
            };
            // A fragment that contains itself would never end.
            if self.wanted(on) && depth < 40 {
                todo.extend(inner.iter().rev().map(|s| (s, depth + 1)));
            }
        }
        out
    }

    /// Picks the asked fields out of ready-made data.
    fn project(&self, v: Value, sel: &[&'a Sel]) -> Value {
        match v {
            _ if sel.is_empty() => v,
            Value::Array(l) => l.into_iter().map(|v| self.project(v, sel)).collect(),
            Value::Object(mut o) => {
                let kind = o.get("__typename").and_then(Value::as_str).unwrap_or("").to_owned();
                let mut out = Map::new();
                for s in self.expand(sel, &kind) {
                    let Sel::Field { key, name, sel, .. } = s else { continue };
                    let below: Vec<&'a Sel> = sel.iter().collect();
                    let value = match o.get_mut(name) {
                        None | Some(Value::Null) => missing(sel),
                        Some(v) => self.project(v.clone(), &below),
                    };
                    merge(&mut out, key, value);
                }
                Value::Object(out)
            }
            v => v,
        }
    }
}

/// The same field may be asked for twice with different parts below it.
fn merge(out: &mut Map<String, Value>, key: &str, value: Value) {
    match (out.get_mut(key), value) {
        (Some(Value::Object(old)), Value::Object(new)) => new.into_iter().for_each(|(k, v)| merge(old, &k, v)),
        (Some(Value::Array(old)), Value::Array(new)) if old.len() == new.len() => {
            for (o, n) in old.iter_mut().zip(new) {
                match (o, n) {
                    (Value::Object(o), Value::Object(n)) => n.into_iter().for_each(|(k, v)| merge(o, &k, v)),
                    (o, n) => *o = n,
                }
            }
        }
        (_, value) => drop(out.insert(key.to_owned(), value)),
    }
}

/// Answers a request body as GitHub would.
pub fn answer<S: Source>(body: &Value, source: &mut S) -> Value {
    let fail = |text: String| json!({ "errors": [{ "message": text }] });
    let doc = match parse(body["query"].as_str().unwrap_or("")) {
        Ok(d) => d,
        Err(e) => return fail(format!("GH Local Proxy could not read the query: {e}")),
    };
    let wanted = body["operationName"].as_str().filter(|n| !n.is_empty());
    let Some(op) = doc.ops.iter().find(|o| wanted.is_none_or(|w| o.name == w)) else {
        return fail("GH Local Proxy found no such operation.".into());
    };
    let mut run = Run { doc: &doc, vars: Map::new(), source, errors: vec![], path: vec![] };
    for (name, arg) in &op.defaults {
        let v = run.value(arg);
        run.vars.insert(name.clone(), v);
    }
    if let Some(given) = body["variables"].as_object() {
        run.vars.extend(given.clone());
    }
    let root = run.source.root(op.kind == "mutation");
    let sel: Vec<&Sel> = op.sel.iter().collect();
    let data = run.object(&root, &sel);
    match run.errors.is_empty() {
        true => json!({ "data": data }),
        false => json!({ "data": data, "errors": run.errors }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Toy;

    impl Source for Toy {
        type Obj = u32;
        fn root(&self, _: bool) -> u32 {
            0
        }
        fn kind(&self, o: &u32) -> &'static str {
            if *o == 0 { "Query" } else { "Issue" }
        }
        fn field(&mut self, o: &u32, name: &str, args: &Args) -> Result<Out<u32>, Fail> {
            Ok(match name {
                "issue" => Out::Obj(args["number"].as_u64().unwrap() as u32),
                "issues" => Out::List(vec![1, 2]),
                "number" => Out::Val((*o).into()),
                "author" => Out::Val(json!({ "__typename": "User", "login": "me", "id": "u" })),
                "labels" => Out::Val(page(vec![json!({"name":"a"}), json!({"name":"b"})], args)),
                "gone" => return Err(Fail { kind: "NOT_FOUND", text: "no".into() }),
                _ => Out::Val(Value::Null),
            })
        }
    }

    fn ask(q: &str, vars: Value) -> Value {
        answer(&json!({ "query": q, "variables": vars }), &mut Toy)
    }

    #[test]
    fn selections_fragments_and_variables() {
        let q = r#"fragment f on Issue{number,labels(first:1){nodes{name},totalCount,pageInfo{hasNextPage}}}
            query Q($n:Int! = 3, $x: [S!] = [OPEN], $no: Boolean!) { # note
              a: issue(number:$n){ __typename ...f ...on Issue{author{login,...on User{id},...on Bot{x}}} ...on PullRequest{author{login}} }
              issues{number} issue(number: 4) @include(if: $no) {number}
            }"#;
        let a = ask(q, json!({ "no": false }));
        assert_eq!(
            a,
            json!({"data":{"a":{"__typename":"Issue","number":3,"labels":{"nodes":[{"name":"a"}],"totalCount":2,"pageInfo":{"hasNextPage":true}},"author":{"login":"me","id":"u"}},"issues":[{"number":1},{"number":2}]}})
        );
    }

    #[test]
    fn unknown_and_failed_fields() {
        let a = ask("{issue(number:1){what,things(first:3){nodes{x}totalCount} g:gone{x}}}", json!({}));
        assert_eq!(a["data"]["issue"]["what"], Value::Null);
        assert_eq!(a["data"]["issue"]["things"], json!({"nodes":[],"totalCount":0}));
        assert_eq!(a["errors"][0]["path"], json!(["issue", "g"]));
    }

    #[test]
    fn broken_queries_do_not_crash() {
        for q in ["", "{", "query(", "{a(b:", "\"", "{...f} fragment f on Query{...f}", "{a(b:\"\\", "é"] {
            ask(q, json!({}));
        }
        ask(&"{a".repeat(5000), json!({}));
        ask(&format!("{{a(b:{})}}", "[".repeat(5000)), json!({}));
    }

    #[test]
    fn roots() {
        let get = |q: &str| parse(q).unwrap().roots().iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(get("query{viewer{login} A: __type(name:\"X\"){name}}"), ["viewer", "__type"]);
        assert_eq!(get("mutation{viewer{x}}"), ["?"]);
    }

    #[test]
    fn questions_about_both_sides_are_taken_apart() {
        let ask = |q: &str| super::halves(json!({ "query": q }).to_string().as_bytes());
        let mix = ask(r#"fragment r on Repository{name} query N{viewer{login} a:repository(owner:"local.pc",name:"w"){...r} b: repository(owner:"o",name:"x"){...r}}"#).unwrap();
        assert_eq!(mix.keys, ["viewer", "b"]);
        assert!(!mix.github.contains("local.pc") && mix.github.contains("viewer") && !mix.here.contains("\\\"o\\\""), "{mix:?}");
        assert!(super::parse(serde_json::from_str::<Value>(&mix.github).unwrap()["query"].as_str().unwrap()).is_ok());
        for whole in [
            r#"{repository(owner:"local.pc",name:"w"){name}}"#,
            r#"{viewer{login} repository(owner:"local.pc",name:"w"){name}}"#,
            r#"{repository(owner:"o",name:"w"){name description(x:"local.pc")}}"#,
            r#"mutation{a(owner:"local.pc"){b}}"#,
            r#"query($n:String!){a:repository(owner:"local.pc",name:$n){name} b:repository(owner:"o",name:$n){name}}"#,
            r#"{repository(owner:"local.pc""#,
        ] {
            assert_eq!(ask(whole), None, "{whole}");
        }
    }
}
