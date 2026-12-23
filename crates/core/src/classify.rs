//! Works out what a request is: read or write, which quota, which repository.

use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub struct Class {
    pub write: bool,
    pub resource: &'static str,
    pub operation: Option<String>,
    pub repo: Option<String>,
}

pub fn classify(method: &str, host: &str, path: &str, body: &[u8]) -> Class {
    let path_only = path.split('?').next().unwrap_or(path);
    let api = host.eq_ignore_ascii_case("api.github.com");
    let mut class = Class {
        write: false,
        resource: "none",
        operation: None,
        repo: repo_from_path(path_only),
    };
    if !api && !host.eq_ignore_ascii_case("uploads.github.com") {
        // Sign-in, downloads and logs. No API quota, nothing to approve.
        return class;
    }
    if path_only == "/graphql" {
        class.resource = "graphql";
        let json: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let query = json["query"].as_str().unwrap_or("");
        let ops = operations(query);
        let wanted = json["operationName"].as_str().filter(|s| !s.is_empty());
        let chosen = wanted.and_then(|w| ops.iter().find(|(_, n)| n == w));
        // Unreadable bodies count as writes, so a gate never lets one slip by.
        class.write = match chosen {
            Some((kind, _)) => kind == "mutation",
            None => query.is_empty() || ops.iter().any(|(kind, _)| kind == "mutation"),
        };
        class.operation = chosen
            .or(ops.first())
            .map(|(kind, name)| if name.is_empty() { kind.clone() } else { name.clone() });
        class.repo = repo_from_variables(&json["variables"]);
        return class;
    }
    class.write = !matches!(method, "GET" | "HEAD" | "OPTIONS");
    class.resource = if path_only == "/rate_limit" {
        "none"
    } else if path_only.starts_with("/search/code") {
        "code_search"
    } else if path_only.starts_with("/search/") {
        "search"
    } else {
        "core"
    };
    class
}

/// Whether a request is about a repository kept on this computer. Those must
/// never be sent to GitHub.
pub fn is_local(path: &str, body: &[u8]) -> bool {
    let owner = crate::LOCAL_OWNER;
    let ours = |s: &str| s.get(..owner.len()).is_some_and(|o| o.eq_ignore_ascii_case(owner)) && matches!(s.as_bytes().get(owner.len()), None | Some(b'/'));
    fn any(v: &Value, ours: &dyn Fn(&str) -> bool) -> bool {
        match v {
            Value::String(s) => ours(s),
            Value::Array(a) => a.iter().any(|v| any(v, ours)),
            Value::Object(o) => o.iter().any(|(k, v)| any(v, ours) || (k.to_ascii_lowercase().ends_with("query") && searches(v))),
            _ => false,
        }
    }
    fn searches(v: &Value) -> bool {
        v.as_str().is_some_and(|s| s.split_whitespace().any(|w| w.trim_start_matches(['(', '-']).to_ascii_lowercase().starts_with(&format!("repo:{}/", crate::LOCAL_OWNER))))
    }
    let plain = path.split('?').next().unwrap_or(path);
    if plain.split('/').any(ours) || path.contains(&format!("repo:{owner}/")) || path.contains(&format!("repo%3A{owner}%2F")) {
        return true;
    }
    let json: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    // Some of gh's queries carry the owner in the text instead.
    let query = json["query"].as_str().unwrap_or("");
    any(&json["variables"], &ours) || query.contains(&format!("\"{owner}\"")) || query.contains(&format!("repo:{owner}/"))
}

fn repo_from_path(path: &str) -> Option<String> {
    let mut parts = path.trim_start_matches('/').split('/');
    if parts.next()? != "repos" {
        return None;
    }
    let (owner, name) = (parts.next()?, parts.next()?);
    (!owner.is_empty() && !name.is_empty()).then(|| format!("{owner}/{name}"))
}

fn repo_from_variables(vars: &Value) -> Option<String> {
    let owner = vars["owner"].as_str()?;
    let name = ["name", "repo", "repository"].iter().find_map(|k| vars[*k].as_str())?;
    Some(format!("{owner}/{name}"))
}

/// Top-level GraphQL operations as (kind, name). Skips strings, comments and
/// everything inside braces, so a field called `mutation` does not count.
fn operations(query: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut depth = 0i32;
    let mut kind: Option<String> = None;
    let mut fragment = false;
    let mut chars = query.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '#' => while chars.next_if(|(_, c)| *c != '\n').is_some() {},
            '"' => {
                let block = query[i..].starts_with("\"\"\"");
                let start = if block { i + 3 } else { i + 1 };
                let end = string_end(query, start, block);
                while chars.next_if(|(j, _)| *j < end).is_some() {}
            }
            '{' | '(' | '[' => {
                if depth == 0 && c == '{' && kind.is_none() && found.is_empty() && !fragment {
                    found.push(("query".to_owned(), String::new()));
                }
                if depth == 0
                    && let Some(k) = kind.take()
                    && k != "fragment"
                {
                    found.push((k, String::new()));
                }
                depth += 1;
            }
            '}' | ')' | ']' => depth -= 1,
            c if depth == 0 && (c.is_alphabetic() || c == '_') => {
                let mut end = i + c.len_utf8();
                while let Some((j, c)) = chars.next_if(|(_, c)| c.is_alphanumeric() || *c == '_') {
                    end = j + c.len_utf8();
                }
                let word = &query[i..end];
                match kind.take() {
                    Some(k) if k != "fragment" => found.push((k, word.to_owned())),
                    Some(_) => {}
                    None if matches!(word, "query" | "mutation" | "subscription" | "fragment") => {
                        fragment = word == "fragment";
                        kind = Some(word.to_owned())
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }
    found
}

fn string_end(s: &str, start: usize, block: bool) -> usize {
    let quote = if block { "\"\"\"" } else { "\"" };
    let mut at = start;
    while let Some(offset) = s[at..].find(quote) {
        let pos = at + offset;
        let slashes = s[start..pos].bytes().rev().take_while(|b| *b == b'\\').count();
        if slashes % 2 == 0 {
            return pos + quote.len();
        }
        at = pos + 1;
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_repositories_are_recognised() {
        let q = |s: &str| is_local("/graphql", s.as_bytes());
        assert!(is_local("/repos/local.pc/foo/issues", b""));
        assert!(q(r#"{"query":"query($owner:String!){x}","variables":{"owner":"local.pc","repo":"foo"}}"#));
        assert!(q(r#"{"query":"query{repository(owner:\"local.pc\",name:\"foo\"){id}}"}"#));
        assert!(q(r#"{"query":"query{search{x}}","variables":{"viewerQuery":"state:open repo:local.pc/foo is:pr"}}"#));
        assert!(q(r#"{"query":"mutation{x}","variables":{"input":{"subjectId":"local.pc/foo/items/3","body":"b"}}}"#));
        assert!(!is_local("/repos/o/r/contents/local.pc.txt", b""));
        assert!(!q(r#"{"query":"mutation{x}","variables":{"body":"see local.pc for this"}}"#));
    }

    fn gql(query: &str) -> Class {
        let body = serde_json::json!({ "query": query, "variables": {"owner":"o","name":"r"} });
        classify("POST", "api.github.com", "/graphql", body.to_string().as_bytes())
    }

    #[test]
    fn graphql_reads_and_writes() {
        let read = gql("query PullRequestList($o:String!){repository(owner:$o){id}}");
        assert!(!read.write);
        assert_eq!(read.operation.as_deref(), Some("PullRequestList"));
        assert_eq!(read.repo.as_deref(), Some("o/r"));
        assert!(gql("mutation PullRequestCreate($i:X!){createPullRequest(input:$i){id}}").write);
        assert!(gql("mutation{addStar{id}}").write);
        assert!(!gql("{viewer{login}}").write);
        let list = gql("fragment pr on PullRequest{id} query PullRequestList{x}");
        assert_eq!(list.operation.as_deref(), Some("PullRequestList"));
    }

    #[test]
    fn mutation_after_fragment_or_comment_is_found() {
        assert!(gql("fragment a on B{id} # query\nmutation Go{x}").write);
        assert!(!gql("# mutation Go\nquery A{mutation}").write);
        assert!(!gql(r#"query A($s:String="mutation {"){x}"#).write);
        assert!(!gql("fragment mutation on B{id} query A{x}").write);
    }

    #[test]
    fn operation_name_picks_the_operation() {
        let body = br#"{"query":"query A{x} mutation B{y}","operationName":"A"}"#;
        assert!(!classify("POST", "api.github.com", "/graphql", body).write);
        let body = br#"{"query":"query A{x} mutation B{y}"}"#;
        assert!(classify("POST", "api.github.com", "/graphql", body).write);
    }

    #[test]
    fn unreadable_graphql_is_a_write() {
        assert!(classify("POST", "api.github.com", "/graphql", b"\xff").write);
    }

    #[test]
    fn rest() {
        let c = classify("GET", "api.github.com", "/repos/a/b/pulls?state=open", b"");
        assert_eq!((c.write, c.resource, c.repo.as_deref()), (false, "core", Some("a/b")));
        assert!(classify("PATCH", "api.github.com", "/repos/a/b", b"").write);
        assert_eq!(classify("GET", "api.github.com", "/search/issues", b"").resource, "search");
        assert_eq!(classify("GET", "api.github.com", "/search/code?q=x", b"").resource, "code_search");
        assert!(!classify("POST", "github.com", "/login/device/code", b"").write);
    }
}
