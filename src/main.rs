//! edgepub: deploy a built static site to Cloudflare Workers static assets.
//!
//!   edgepub plan   <dir> [--config edgepub.toml]   what would go up (local, read-only)
//!   edgepub deploy <dir> [--config edgepub.toml]   upload, deploy, verify, roll back on failure
//!
//! Deploy notes the live version, uploads only what Cloudflare doesn't have, deploys a new
//! version with `_headers` / `_redirects` in its asset config, then verifies the live site:
//! sampled pages must match the local files byte for byte and carry every header `_headers`
//! promises for their path. If verification fails, the previous version is redeployed.
//! The last line of output is always `edgepub: …`, for tools that drive it.

mod headers;
mod site;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const API: &str = "https://api.cloudflare.com/client/v4";

#[derive(Debug, Deserialize)]
struct Config {
    account_id: String,
    worker: String,
    token_file: String,
    #[serde(default = "default_date")]
    compatibility_date: String,
    #[serde(default = "default_html")]
    html_handling: String,
    #[serde(default = "default_404")]
    not_found_handling: String,
    /// Serve the Worker on <worker>.<subdomain>.workers.dev too. Off unless you want it.
    #[serde(default)]
    workers_dev: bool,
    /// Where to verify. Defaults to the workers.dev address when that's on.
    verify_url: Option<String>,
    #[serde(default = "default_sample")]
    verify_sample: usize,
}

fn default_date() -> String {
    "2026-11-01".into()
}
fn default_html() -> String {
    "auto-trailing-slash".into()
}
fn default_404() -> String {
    "404-page".into()
}
fn default_sample() -> usize {
    12
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(p),
    }
}

fn read_token(path: &Path) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).with_context(|| format!("no token file at {}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        bail!("{} is readable by others; chmod 600 it", path.display());
    }
    let t = std::fs::read_to_string(path)?.trim().to_owned();
    if t.is_empty() || t.contains(char::is_whitespace) {
        bail!("{} doesn't hold a single token", path.display());
    }
    Ok(t)
}

struct Cf {
    http: reqwest::Client,
    token: String,
    account: String,
}

impl Cf {
    async fn send(&self, rb: reqwest::RequestBuilder, what: &str) -> Result<(u16, Value)> {
        let r = rb.send().await.with_context(|| what.to_owned())?;
        let status = r.status().as_u16();
        let text = r.text().await?;
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text.chars().take(300).collect::<String>() }));
        Ok((status, v))
    }

    fn ok(what: &str, (status, v): (u16, Value)) -> Result<Value> {
        if v.get("success").and_then(Value::as_bool) == Some(true) {
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
        bail!("{what}: HTTP {status}: {}", v.get("errors").map(Value::to_string).unwrap_or_else(|| v.to_string()))
    }

    fn script(&self, name: &str) -> String {
        format!("{API}/accounts/{}/workers/scripts/{name}", self.account)
    }

    /// The version that's 100% live now, if the Worker exists.
    async fn live_version(&self, name: &str) -> Result<Option<String>> {
        let (s, v) = self.send(self.http.get(format!("{}/deployments", self.script(name))).bearer_auth(&self.token), "deployments").await?;
        if s == 404 {
            return Ok(None);
        }
        let r = Self::ok("deployments", (s, v))?;
        let latest = r.get("deployments").and_then(Value::as_array).and_then(|d| d.first()).cloned();
        Ok(latest.and_then(|d| {
            d.get("versions")?.as_array()?.iter().find(|v| v.get("percentage").and_then(Value::as_f64) == Some(100.0))?.get("version_id")?.as_str().map(str::to_owned)
        }))
    }

    async fn deploy_version(&self, name: &str, version: &str) -> Result<()> {
        let body = json!({ "strategy": "percentage", "versions": [{ "version_id": version, "percentage": 100 }] });
        let res = self.send(self.http.post(format!("{}/deployments", self.script(name))).bearer_auth(&self.token).json(&body), "rollback").await?;
        Self::ok("rollback", res).map(|_| ())
    }

    async fn set_subdomain(&self, name: &str, enabled: bool) -> Result<()> {
        let body = json!({ "enabled": enabled, "previews_enabled": false });
        let res = self.send(self.http.post(format!("{}/subdomain", self.script(name))).bearer_auth(&self.token).json(&body), "workers.dev").await?;
        Self::ok("workers.dev", res).map(|_| ())
    }

    async fn account_subdomain(&self) -> Result<String> {
        let res = self.send(self.http.get(format!("{API}/accounts/{}/workers/subdomain", self.account)).bearer_auth(&self.token), "account subdomain").await?;
        let r = Self::ok("account subdomain", res)?;
        r.get("subdomain").and_then(Value::as_str).map(str::to_owned).context("no workers.dev subdomain on this account")
    }
}

async fn upload(cf: &Cf, cfg: &Config, s: &site::Site) -> Result<String> {
    let session = Cf::ok(
        "upload session",
        cf.send(cf.http.post(format!("{}/assets-upload-session", cf.script(&cfg.worker))).bearer_auth(&cf.token).json(&json!({ "manifest": s.manifest() })), "upload session").await?,
    )?;
    let mut jwt = session.get("jwt").and_then(Value::as_str).context("no upload jwt")?.to_owned();
    let buckets: Vec<Vec<String>> = serde_json::from_value(session.get("buckets").cloned().unwrap_or(json!([])))?;
    let new: usize = buckets.iter().map(Vec::len).sum();
    println!("{} files, {} KiB; {} new to Cloudflare in {} bucket(s)", s.assets.len(), s.bytes / 1024, new, buckets.len());
    for (i, bucket) in buckets.iter().enumerate() {
        let mut form = reqwest::multipart::Form::new();
        for h in bucket {
            let a = s.assets.iter().find(|a| &a.hash == h).with_context(|| format!("Cloudflare asked for {h}, which isn't in this build"))?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(std::fs::read(&a.file)?);
            form = form.part(h.clone(), reqwest::multipart::Part::text(b64).file_name(h.clone()).mime_str(a.content_type)?);
        }
        let url = format!("{API}/accounts/{}/workers/assets/upload?base64=true", cf.account);
        let r = Cf::ok("upload", cf.send(cf.http.post(url).bearer_auth(&jwt).multipart(form), "upload").await?)?;
        if let Some(done) = r.get("jwt").and_then(Value::as_str) {
            jwt = done.to_owned();
        }
        println!("  bucket {}/{}: {} file(s)", i + 1, buckets.len(), bucket.len());
    }
    Ok(jwt)
}

async fn put_worker(cf: &Cf, cfg: &Config, s: &site::Site, jwt: &str) -> Result<()> {
    let mut config = json!({ "html_handling": cfg.html_handling, "not_found_handling": cfg.not_found_handling });
    if let Some(h) = &s.headers {
        config["_headers"] = json!(h);
    }
    if let Some(r) = &s.redirects {
        config["_redirects"] = json!(r);
    }
    let meta = json!({ "compatibility_date": cfg.compatibility_date, "assets": { "jwt": jwt, "config": config } });
    let form = reqwest::multipart::Form::new().part("metadata", reqwest::multipart::Part::text(meta.to_string()).mime_str("application/json")?);
    Cf::ok("deploy", cf.send(cf.http.put(cf.script(&cfg.worker)).bearer_auth(&cf.token).multipart(form), "deploy").await?).map(|_| ())
}

fn sha(b: &[u8]) -> Vec<u8> {
    Sha256::digest(b).to_vec()
}

/// Pages to check: the home page, a spread of other HTML pages, and a few other assets.
fn sample(s: &site::Site, n: usize) -> Vec<&site::Asset> {
    let html: Vec<&site::Asset> = s.assets.iter().filter(|a| a.path.ends_with(".html") && a.path != "/404.html").collect();
    let other: Vec<&site::Asset> = s.assets.iter().filter(|a| !a.path.ends_with(".html")).collect();
    let mut out: Vec<&site::Asset> = Vec::new();
    if let Some(root) = html.iter().find(|a| a.path == "/index.html") {
        out.push(root);
    }
    let step = (html.len() / n.max(1)).max(1);
    out.extend(html.iter().step_by(step).filter(|a| a.path != "/index.html").take(n));
    out.extend(other.iter().step_by((other.len() / 3).max(1)).take(3));
    out
}

/// Stylesheets, scripts, images and media a page loads (not plain links), resolved
/// against `base`. Only same-site ones: another host isn't ours to verify, except that a page
/// pointing at a different origin for its own stylesheet is reported by the caller's check.
fn same_site_links(html: &str, base: &str, page: &str) -> Vec<String> {
    let mut out = Vec::new();
    let host = base.trim_end_matches('/');
    for tag in html.split('<').skip(1) {
        let name: String = tag.chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
        let attr = match name.as_str() {
            "link" if tag.contains("stylesheet") || tag.contains("icon") => "href=\"",
            "script" | "img" | "source" | "video" => "src=\"",
            _ => continue,
        };
        let Some(i) = tag.find(attr) else { continue };
        let rest = &tag[i + attr.len()..];
        let Some(end) = rest.find('"') else { continue };
        let v = &rest[..end];
        let url = if v.starts_with("http://") || v.starts_with("https://") {
            v.to_owned()
        } else if v.starts_with("//") {
            format!("https:{v}")
        } else if let Some(abs) = v.strip_prefix('/') {
            format!("{host}/{abs}")
        } else {
            format!("{host}{}{v}", page.rsplit_once('/').map(|(d, _)| format!("{d}/")).unwrap_or_default())
        };
        out.push(url);
    }
    out.sort();
    out.dedup();
    out
}

/// Every sampled page serves the local bytes and the promised headers. Retries while the new
/// version propagates. Returns the problems left at the deadline (empty = verified).
async fn verify(base: &str, s: &site::Site, n: usize) -> Result<Vec<String>> {
    let rules = match &s.headers {
        Some(h) => headers::parse(h)?,
        None => vec![],
    };
    let http = reqwest::Client::builder().user_agent("edgepub-verify").timeout(Duration::from_secs(20)).build()?;
    let picks = sample(s, n);
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut problems: Vec<String>;
    loop {
        problems = Vec::new();
        for a in &picks {
            let path = site::Site::url_of(&a.path);
            let url = format!("{}{}", base.trim_end_matches('/'), path);
            match http.get(&url).header("cache-control", "no-cache").send().await {
                Err(e) => problems.push(format!("{path}: {e}")),
                Ok(r) => {
                    let status = r.status();
                    let hdrs = r.headers().clone();
                    let body = r.bytes().await.unwrap_or_default();
                    if !status.is_success() {
                        problems.push(format!("{path}: HTTP {status}"));
                        continue;
                    }
                    if sha(&body) != sha(&std::fs::read(&a.file)?) {
                        problems.push(format!("{path}: served bytes differ from the build"));
                    }
                    // What the page links to must load too: an unreachable stylesheet is a broken page.
                    if a.path.ends_with(".html") {
                        for link in same_site_links(&String::from_utf8_lossy(&body), base, &path) {
                            match http.get(&link).send().await {
                                Ok(r) if r.status().is_success() => {}
                                Ok(r) => problems.push(format!("{path}: links to {link}, which is HTTP {}", r.status())),
                                Err(e) => problems.push(format!("{path}: links to {link}, which doesn't load: {e}")),
                            }
                        }
                    }
                    for (k, v) in headers::expected(&rules, &path) {
                        match hdrs.get(k.as_str()).and_then(|h| h.to_str().ok()) {
                            Some(got) if got == v => {}
                            Some(got) => problems.push(format!("{path}: {k} is `{got}`, expected `{v}`")),
                            None => problems.push(format!("{path}: {k} missing")),
                        }
                    }
                    for k in headers::absent(&rules, &path) {
                        if hdrs.contains_key(k.as_str()) {
                            problems.push(format!("{path}: {k} should have been removed"));
                        }
                    }
                }
            }
        }
        if problems.is_empty() || Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    Ok(problems)
}

async fn run() -> Result<String> {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("");
    let dir = PathBuf::from(args.get(2).context("usage: edgepub plan|deploy <dir> [--config edgepub.toml]")?);
    let cfg_path = args.iter().position(|a| a == "--config").and_then(|i| args.get(i + 1)).map(PathBuf::from).unwrap_or_else(|| "edgepub.toml".into());
    let cfg: Config = toml::from_str(&std::fs::read_to_string(&cfg_path).with_context(|| format!("reading {}", cfg_path.display()))?)?;
    let s = site::scan(&dir)?;
    if let Some(h) = &s.headers {
        headers::parse(h).context("_headers")?;
    }

    if cmd == "plan" {
        for a in &s.assets {
            println!("{}  {:>9}  {}", a.hash, a.size, a.path);
        }
        if let Some(h) = &s.headers {
            for r in headers::parse(h)? {
                println!("_headers {}: set {:?} remove {:?}", r.pattern, r.set.iter().map(|x| &x.0).collect::<Vec<_>>(), r.remove);
            }
        }
        return Ok(format!("plan: {} files, {} KiB, worker {}", s.assets.len(), s.bytes / 1024, cfg.worker));
    }
    if cmd != "deploy" {
        bail!("usage: edgepub plan|deploy <dir> [--config edgepub.toml]");
    }

    let cf = Cf {
        http: reqwest::Client::builder().user_agent("edgepub").timeout(Duration::from_secs(120)).build()?,
        token: read_token(&expand(&cfg.token_file))?,
        account: cfg.account_id.clone(),
    };
    let before = cf.live_version(&cfg.worker).await?;
    println!("live before: {}", before.as_deref().unwrap_or("none (first deploy)"));
    let jwt = upload(&cf, &cfg, &s).await?;
    put_worker(&cf, &cfg, &s, &jwt).await?;
    cf.set_subdomain(&cfg.worker, cfg.workers_dev).await?;
    let after = cf.live_version(&cfg.worker).await?.context("deployed, but no live version reported")?;
    println!("live now: {after} (workers.dev {})", if cfg.workers_dev { "on" } else { "off" });

    let base = match (&cfg.verify_url, cfg.workers_dev) {
        (Some(u), _) => u.clone(),
        (None, true) => format!("https://{}.{}.workers.dev", cfg.worker, cf.account_subdomain().await?),
        (None, false) => return Ok(format!("deployed {after}, NOT verified: no verify_url and workers.dev is off")),
    };
    println!("verifying {base} …");
    let problems = verify(&base, &s, cfg.verify_sample).await?;
    if problems.is_empty() {
        return Ok(format!("deployed {after}, verified at {base}"));
    }
    for p in &problems {
        println!("  {p}");
    }
    match before {
        Some(prev) if prev != after => {
            cf.deploy_version(&cfg.worker, &prev).await?;
            bail!("ROLLED BACK to {prev}: {} problem(s) on {after}", problems.len())
        }
        _ => bail!("verification failed on {after} and there is no earlier version to roll back to"),
    }
}

#[tokio::main]
async fn main() {
    match run().await {
        Ok(line) => println!("edgepub: {line}"),
        Err(e) => {
            println!("edgepub: {e:#}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::same_site_links;

    #[test]
    fn finds_what_a_page_loads() {
        let html = r#"<link rel="stylesheet" href="https://site.dev/style.css?h=1"><link rel="alternate" href="/atom.xml"><img src="still.png"><script type="module" src="/x.boot.js"></script><a href="/posts/">p</a>"#;
        let l = same_site_links(html, "https://site.dev", "/posts/y/");
        assert_eq!(l, ["https://site.dev/posts/y/still.png", "https://site.dev/style.css?h=1", "https://site.dev/x.boot.js"]);
    }
}
