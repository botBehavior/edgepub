//! The built site on disk: every file Cloudflare should serve, hashed the way its asset
//! manifest expects, plus `_headers` / `_redirects`, which travel in the deploy metadata
//! rather than as files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;
use sha2::{Digest, Sha256};

/// Cloudflare refuses single assets over 25 MiB.
pub const MAX_FILE: u64 = 25 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Asset {
    pub path: String,
    pub file: PathBuf,
    pub hash: String,
    pub size: u64,
    pub content_type: &'static str,
}

#[derive(Debug, Default)]
pub struct Site {
    pub assets: Vec<Asset>,
    pub headers: Option<String>,
    pub redirects: Option<String>,
    pub bytes: u64,
}

/// sha256(base64(contents) + extension without the dot), first 32 hex chars.
pub fn hash(bytes: &[u8], path: &Path) -> String {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut h = Sha256::new();
    h.update(base64::engine::general_purpose::STANDARD.encode(bytes).as_bytes());
    h.update(ext.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()[..32].to_owned()
}

pub fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "xml" => "application/xml; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "webm" => "video/webm",
        "mp4" => "video/mp4",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "csv" => "text/csv; charset=utf-8",
        _ => "application/octet-stream",
    }
}

pub fn scan(dir: &Path) -> Result<Site> {
    let mut s = Site::default();
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    for e in walkdir::WalkDir::new(dir).follow_links(false).sort_by_file_name() {
        let e = e?;
        if !e.file_type().is_file() {
            continue;
        }
        let rel = e.path().strip_prefix(dir)?;
        let rel_s = rel.to_str().context("non-UTF-8 path")?.replace('\\', "/");
        if rel_s.split('/').any(|seg| seg.starts_with('.')) {
            continue;
        }
        match rel_s.as_str() {
            "_headers" => {
                s.headers = Some(std::fs::read_to_string(e.path())?);
                continue;
            }
            "_redirects" => {
                s.redirects = Some(std::fs::read_to_string(e.path())?);
                continue;
            }
            "_worker.js" | "_routes.json" => bail!("{rel_s} is a Pages file; Workers static assets doesn't use it"),
            _ => {}
        }
        let size = e.metadata()?.len();
        if size > MAX_FILE {
            bail!("{rel_s} is {size} bytes; the limit is 25 MiB per file");
        }
        let bytes = std::fs::read(e.path())?;
        s.bytes += size;
        s.assets.push(Asset { path: format!("/{rel_s}"), file: e.path().to_owned(), hash: hash(&bytes, rel), size, content_type: content_type(rel) });
    }
    if s.assets.is_empty() {
        bail!("{} has nothing to deploy", dir.display());
    }
    Ok(s)
}

impl Site {
    pub fn manifest(&self) -> BTreeMap<&str, serde_json::Value> {
        self.assets.iter().map(|a| (a.path.as_str(), serde_json::json!({ "hash": a.hash, "size": a.size }))).collect()
    }

    /// The URL path a file is served at: "/posts/x/index.html" -> "/posts/x/".
    pub fn url_of(path: &str) -> String {
        match path.strip_suffix("index.html") {
            Some(dir) => dir.to_owned(),
            None => path.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_matches_the_documented_recipe() {
        // sha256("aGk=" + "html"), first 32 hex
        let want: String = Sha256::digest(b"aGk=html").iter().map(|b| format!("{b:02x}")).collect::<String>()[..32].to_owned();
        assert_eq!(hash(b"hi", Path::new("x/index.html")), want);
        assert_ne!(hash(b"hi", Path::new("a.html")), hash(b"hi", Path::new("a.css")));
    }

    #[test]
    fn scan_separates_config_and_skips_dotfiles() {
        let d = std::env::temp_dir().join(format!("edgepub-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("posts/x")).unwrap();
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::write(d.join("index.html"), "a").unwrap();
        std::fs::write(d.join("posts/x/index.html"), "b").unwrap();
        std::fs::write(d.join("_headers"), "/*\n  X: 1\n").unwrap();
        std::fs::write(d.join(".git/config"), "secret").unwrap();
        let s = scan(&d).unwrap();
        assert_eq!(s.assets.iter().map(|a| a.path.as_str()).collect::<Vec<_>>(), ["/index.html", "/posts/x/index.html"]);
        assert!(s.headers.is_some());
        assert_eq!(Site::url_of("/posts/x/index.html"), "/posts/x/");
        std::fs::write(d.join("_worker.js"), "x").unwrap();
        assert!(scan(&d).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
