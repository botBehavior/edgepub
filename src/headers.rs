//! `_headers`: what Cloudflare will send for each path, so verify can check it.
//!
//! Rules apply in file order. A rule's path is literal, or ends in `*` to match a prefix
//! (`/*` matches everything). Inside a rule, `Name: value` sets a header and `! Name` removes
//! one set by an earlier rule. This is the subset the static-assets runtime documents; other
//! syntax (placeholders, splats mid-path) is reported, not guessed at.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub pattern: String,
    pub set: Vec<(String, String)>,
    pub remove: Vec<String>,
}

pub fn parse(text: &str) -> Result<Vec<Rule>> {
    let mut rules: Vec<Rule> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            let p = t.to_owned();
            if p.contains(':') || p.trim_end_matches('*').contains('*') {
                bail!("_headers line {}: only literal paths and a trailing * are supported: {p}", n + 1);
            }
            rules.push(Rule { pattern: p, set: vec![], remove: vec![] });
            continue;
        }
        let Some(rule) = rules.last_mut() else { bail!("_headers line {}: a header before any path", n + 1) };
        if let Some(name) = t.strip_prefix('!') {
            rule.remove.push(name.trim().to_ascii_lowercase());
        } else if let Some((k, v)) = t.split_once(':') {
            rule.set.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        } else {
            bail!("_headers line {}: expected `Name: value` or `! Name`", n + 1);
        }
    }
    Ok(rules)
}

fn matches(pattern: &str, path: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => path.starts_with(prefix),
        None => pattern == path,
    }
}

/// The headers expected on `path`, lowercase names.
pub fn expected(rules: &[Rule], path: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for r in rules.iter().filter(|r| matches(&r.pattern, path)) {
        for name in &r.remove {
            out.remove(name);
        }
        for (k, v) in &r.set {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// Headers that must NOT be on `path`: removed by a `!` and not set again.
pub fn absent(rules: &[Rule], path: &str) -> Vec<String> {
    let exp = expected(rules, path);
    let mut v: Vec<String> = rules.iter().filter(|r| matches(&r.pattern, path)).flat_map(|r| r.remove.clone()).filter(|n| !exp.contains_key(n)).collect();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "# site\n/*\n  Content-Security-Policy: script-src 'none'\n  X-A: 1\n\n/posts/islands/*\n  ! Content-Security-Policy\n  Content-Security-Policy: script-src 'self' 'wasm-unsafe-eval'\n/plain/*\n  ! X-A\n";

    #[test]
    fn overrides_per_path() {
        let r = parse(H).unwrap();
        assert_eq!(expected(&r, "/")["content-security-policy"], "script-src 'none'");
        let i = expected(&r, "/posts/islands/");
        assert_eq!(i["content-security-policy"], "script-src 'self' 'wasm-unsafe-eval'");
        assert_eq!(i["x-a"], "1", "other headers still inherit");
        assert!(!expected(&r, "/plain/x").contains_key("x-a"));
        assert_eq!(absent(&r, "/plain/x"), ["x-a"]);
        assert!(absent(&r, "/posts/islands/").is_empty(), "removed then set again is not absent");
    }

    #[test]
    fn refuses_what_it_cannot_model() {
        assert!(parse("/posts/:slug\n  X: 1\n").is_err());
        assert!(parse("  X: 1\n").is_err());
        assert!(parse("/a/*/b\n  X: 1\n").is_err());
    }
}
