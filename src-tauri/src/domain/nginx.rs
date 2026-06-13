// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Nginx lifecycle. Generates configs into the runtime directory from
// the canonical SQLite state, then supervises the nginx process. We
// never parse user-edited nginx.conf back — SQLite is the source of
// truth (CLAUDE.md decision 1).

use std::path::PathBuf;

use serde::Serialize;
use sqlx::SqlitePool;
use tera::{Context, Tera};
use tokio::process::Command;

use crate::domain::certs;
use crate::domain::process::{kill_orphan_pidfile, ProcessSpec, ProcessSupervisor};
use crate::domain::sites::{self, Site};
use crate::error::{ForgeError, ForgeResult};
use crate::platform::macos as plat;
use crate::store;

pub const NGINX_PROCESS: &str = "nginx";
pub const APACHE_GATEWAY_ADDR: &str = "127.0.0.1:8288";
pub const OLS_GATEWAY_ADDR: &str = "127.0.0.1:8188";

#[derive(Serialize)]
struct SiteCtx {
    name: String,
    path: String,
    document_root: String,
    domain: String,
    aliases: Vec<String>,
    https_enabled: bool,
    /// `Some(port)` when the site is a Node site, `None` otherwise. The
    /// template only reads this when `engine == "node"`.
    node_port: Option<u16>,
}

impl From<Site> for SiteCtx {
    fn from(s: Site) -> Self {
        let document_root = sites::document_root(std::path::Path::new(&s.path));
        Self {
            name: s.name,
            path: s.path,
            document_root: document_root.to_string_lossy().to_string(),
            domain: s.domain,
            aliases: s.aliases,
            https_enabled: s.https_enabled,
            node_port: s.node_port,
        }
    }
}

fn runtime_dir() -> PathBuf {
    store::data_dir().join("runtime").join("nginx")
}

pub fn pid_path() -> PathBuf {
    runtime_dir().join("nginx.pid")
}

fn sites_dir() -> PathBuf {
    runtime_dir().join("sites")
}

fn logs_dir() -> PathBuf {
    store::data_dir().join("logs").join("nginx")
}

fn master_config_path() -> PathBuf {
    runtime_dir().join("nginx.conf")
}

fn site_config_path(name: &str) -> PathBuf {
    sites_dir().join(format!("{name}.conf"))
}

pub(crate) fn php_socket_for(php_version: &str) -> PathBuf {
    let lines = crate::domain::php::installed_lines();

    // Determine which line to use.
    let chosen = if php_version.is_empty() || php_version == "system" {
        // Fall back to highest installed line.
        lines.last().cloned()
    } else {
        // Extract major.minor from the requested version (handles both "8.3" and "8.3.14").
        let parts: Vec<&str> = php_version.split('.').collect();
        let requested_line = if parts.len() >= 2 {
            format!("{}.{}", parts[0], parts[1])
        } else {
            php_version.to_string()
        };

        if lines.contains(&requested_line) {
            Some(requested_line)
        } else {
            // Requested line not installed — fall back to highest.
            lines.last().cloned()
        }
    };

    match chosen {
        Some(line) => crate::domain::php::socket_path(&line),
        // No installed lines at all — use a "system" socket as last resort.
        None => crate::domain::php::socket_path("system"),
    }
}

fn nginx_prefix(binary: &std::path::Path) -> PathBuf {
    binary
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/opt/homebrew"))
}

fn build_tera() -> ForgeResult<Tera> {
    let mut tera = Tera::default();
    tera.add_raw_templates(vec![
        (
            "nginx.conf.tera",
            include_str!("../templates/nginx.conf.tera"),
        ),
        (
            "site.conf.tera",
            include_str!("../templates/site.conf.tera"),
        ),
    ])
    .map_err(|e| ForgeError::Other(format!("tera load: {e}")))?;
    Ok(tera)
}

fn ensure_dirs() -> ForgeResult<()> {
    for dir in [runtime_dir(), sites_dir(), logs_dir()] {
        std::fs::create_dir_all(&dir)
            .map_err(|e| ForgeError::Other(format!("create {}: {e}", dir.display())))?;
    }
    Ok(())
}

pub async fn regenerate(pool: &SqlitePool) -> ForgeResult<()> {
    ensure_dirs()?;
    let binary = plat::detect_binary("nginx", &["-v"]).ok_or_else(|| {
        ForgeError::Other("nginx not found — install with: brew install nginx".into())
    })?;
    let prefix = nginx_prefix(&binary.binary);

    let tera = build_tera()?;
    let sites = sites::list(pool).await?;

    // Per-site configs.
    for site in &sites {
        let php_socket = php_socket_for(&site.php_version);

        // Cert lifecycle: ensure cert exists when HTTPS is on, delete when off.
        let (cert_crt, cert_key) = if site.https_enabled {
            let mut hosts: Vec<String> = vec![site.domain.clone()];
            hosts.extend(site.aliases.iter().cloned());
            hosts.sort();
            certs::ensure_cert(&site.name, &hosts)?;
            let paths = certs::cert_paths(&site.name);
            (
                paths.crt.to_string_lossy().to_string(),
                paths.key.to_string_lossy().to_string(),
            )
        } else {
            certs::delete_cert(&site.name);
            (String::new(), String::new())
        };

        let mut ctx = Context::new();
        ctx.insert("site", &SiteCtx::from(site.clone()));
        ctx.insert("logs_dir", &logs_dir().to_string_lossy().to_string());
        ctx.insert("nginx_prefix", &prefix.to_string_lossy().to_string());
        ctx.insert("php_socket", &php_socket.to_string_lossy().to_string());
        ctx.insert("engine", &site.web_server);
        ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        ctx.insert("node_port", &site.node_port);
        ctx.insert("cert_crt", &cert_crt);
        ctx.insert("cert_key", &cert_key);

        let rendered = tera
            .render("site.conf.tera", &ctx)
            .map_err(|e| ForgeError::Other(format!("render site config: {e}")))?;
        std::fs::write(site_config_path(&site.name), rendered)
            .map_err(|e| ForgeError::Other(format!("write site config: {e}")))?;
    }

    // Remove stale per-site configs that no longer correspond to a row.
    if let Ok(entries) = std::fs::read_dir(sites_dir()) {
        let live: std::collections::HashSet<String> =
            sites.iter().map(|s| format!("{}.conf", s.name)).collect();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if !live.contains(name) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    // Master config.
    let mut master_ctx = Context::new();
    let site_ctxs: Vec<SiteCtx> = sites.into_iter().map(SiteCtx::from).collect();
    master_ctx.insert("sites", &site_ctxs);
    master_ctx.insert("runtime_dir", &runtime_dir().to_string_lossy().to_string());
    master_ctx.insert("logs_dir", &logs_dir().to_string_lossy().to_string());
    master_ctx.insert("nginx_prefix", &prefix.to_string_lossy().to_string());

    let rendered = tera
        .render("nginx.conf.tera", &master_ctx)
        .map_err(|e| ForgeError::Other(format!("render nginx.conf: {e}")))?;
    std::fs::write(master_config_path(), rendered)
        .map_err(|e| ForgeError::Other(format!("write nginx.conf: {e}")))?;

    Ok(())
}

pub async fn start(pool: &SqlitePool, supervisor: &ProcessSupervisor) -> ForgeResult<u32> {
    regenerate(pool).await?;

    kill_orphan_pidfile(&pid_path());
    plat::kill_listeners_on_port(80, &["nginx"]);

    let binary = plat::detect_binary("nginx", &["-v"]).ok_or_else(|| {
        ForgeError::Other("nginx not found — install with: brew install nginx".into())
    })?;
    let prefix = nginx_prefix(&binary.binary);

    let spec = ProcessSpec {
        name: NGINX_PROCESS.to_string(),
        binary: binary.binary,
        args: vec![
            "-p".to_string(),
            prefix.to_string_lossy().to_string(),
            "-c".to_string(),
            master_config_path().to_string_lossy().to_string(),
            "-e".to_string(),
            logs_dir()
                .join("nginx.error.log")
                .to_string_lossy()
                .to_string(),
        ],
        env: Vec::new(),
    };

    supervisor.start(spec).await
}

pub async fn stop(supervisor: &ProcessSupervisor) -> ForgeResult<()> {
    supervisor.stop(NGINX_PROCESS).await
}

pub async fn reload(pool: &SqlitePool) -> ForgeResult<()> {
    regenerate(pool).await?;

    let binary = plat::detect_binary("nginx", &["-v"])
        .ok_or_else(|| ForgeError::Other("nginx not found".into()))?;
    let prefix = nginx_prefix(&binary.binary);

    let output = Command::new(&binary.binary)
        .arg("-p")
        .arg(prefix)
        .arg("-c")
        .arg(master_config_path())
        .arg("-s")
        .arg("reload")
        .output()
        .await
        .map_err(|e| ForgeError::Other(format!("nginx reload spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ForgeError::Other(format!("nginx reload failed: {stderr}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_compile_and_render() {
        let tera = build_tera().expect("tera should load embedded templates");

        // Master config with no sites — must still produce a valid-looking
        // file with the catch-all 404 server block.
        let mut master_ctx = Context::new();
        let empty_sites: Vec<SiteCtx> = Vec::new();
        master_ctx.insert("sites", &empty_sites);
        master_ctx.insert("runtime_dir", "/tmp/forge/runtime/nginx");
        master_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        master_ctx.insert("nginx_prefix", "/opt/homebrew");

        let rendered = tera
            .render("nginx.conf.tera", &master_ctx)
            .expect("master config renders");
        assert!(rendered.contains("worker_processes 2;"));
        assert!(rendered.contains("listen 80 default_server;"));
        assert!(rendered.contains("daemon off;"));

        // Per-site config (nginx engine, with aliases).
        let mut site_ctx = Context::new();
        site_ctx.insert(
            "site",
            &SiteCtx {
                name: "myapp".to_string(),
                path: "/Users/me/Code/myapp".to_string(),
                document_root: "/Users/me/Code/myapp/public".to_string(),
                domain: "myapp.test".to_string(),
                aliases: vec![
                    "staging.myapp.test".to_string(),
                    "old-myapp.test".to_string(),
                ],
                https_enabled: false,
                node_port: None,
            },
        );
        site_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        site_ctx.insert("nginx_prefix", "/opt/homebrew");
        site_ctx.insert("php_socket", "/tmp/forge/php.sock");
        site_ctx.insert("engine", "nginx");
        site_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        site_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        let rendered = tera
            .render("site.conf.tera", &site_ctx)
            .expect("site config renders");
        assert!(rendered.contains("server_name myapp.test staging.myapp.test old-myapp.test;"));
        assert!(rendered.contains("root \"/Users/me/Code/myapp/public\";"));
        assert!(rendered.contains("fastcgi_pass \"unix:/tmp/forge/php.sock\";"));
        assert!(!rendered.contains("proxy_pass"));

        // Per-site config (apache engine).
        let mut apache_ctx = Context::new();
        apache_ctx.insert(
            "site",
            &SiteCtx {
                name: "blog".to_string(),
                path: "/Users/me/Code/blog".to_string(),
                document_root: "/Users/me/Code/blog/public".to_string(),
                domain: "blog.test".to_string(),
                aliases: Vec::new(),
                https_enabled: false,
                node_port: None,
            },
        );
        apache_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        apache_ctx.insert("nginx_prefix", "/opt/homebrew");
        apache_ctx.insert("php_socket", "/tmp/forge/php.sock");
        apache_ctx.insert("engine", "apache");
        apache_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        apache_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        let rendered = tera
            .render("site.conf.tera", &apache_ctx)
            .expect("apache site config renders");
        assert!(rendered.contains("server_name blog.test;"));
        assert!(rendered.contains(&format!("proxy_pass http://{};", APACHE_GATEWAY_ADDR)));
        assert!(!rendered.contains("fastcgi_pass"));
        assert!(!rendered.contains("root /Users/me/Code/blog;"));

        // Per-site config (openlitespeed engine).
        let mut ols_ctx = Context::new();
        ols_ctx.insert(
            "site",
            &SiteCtx {
                name: "shop".to_string(),
                path: "/Users/me/Code/shop".to_string(),
                document_root: "/Users/me/Code/shop/public".to_string(),
                domain: "shop.test".to_string(),
                aliases: Vec::new(),
                https_enabled: false,
                node_port: None,
            },
        );
        ols_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        ols_ctx.insert("nginx_prefix", "/opt/homebrew");
        ols_ctx.insert("php_socket", "/tmp/forge/php.sock");
        ols_ctx.insert("engine", "openlitespeed");
        ols_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        ols_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        let rendered = tera
            .render("site.conf.tera", &ols_ctx)
            .expect("ols site config renders");
        assert!(rendered.contains("server_name shop.test;"));
        assert!(rendered.contains(&format!("proxy_pass http://{};", OLS_GATEWAY_ADDR)));
        assert!(!rendered.contains("fastcgi_pass"));

        // HTTPS-enabled nginx site: must have redirect block + 443 ssl block.
        let mut https_nginx_ctx = Context::new();
        https_nginx_ctx.insert(
            "site",
            &SiteCtx {
                name: "secure".to_string(),
                path: "/Users/me/Code/secure".to_string(),
                document_root: "/Users/me/Code/secure/public".to_string(),
                domain: "secure.test".to_string(),
                aliases: Vec::new(),
                https_enabled: true,
                node_port: None,
            },
        );
        https_nginx_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        https_nginx_ctx.insert("nginx_prefix", "/opt/homebrew");
        https_nginx_ctx.insert("php_socket", "/tmp/forge/php.sock");
        https_nginx_ctx.insert("engine", "nginx");
        https_nginx_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        https_nginx_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        https_nginx_ctx.insert("cert_crt", "/tmp/forge/runtime/certs/secure.crt");
        https_nginx_ctx.insert("cert_key", "/tmp/forge/runtime/certs/secure.key");
        let rendered = tera
            .render("site.conf.tera", &https_nginx_ctx)
            .expect("https nginx site config renders");
        assert!(rendered.contains("return 301 https://$host$request_uri;"));
        assert!(rendered.contains("listen 443 ssl http2;"));
        assert!(rendered.contains("ssl_certificate \"/tmp/forge/runtime/certs/secure.crt\";"));
        assert!(rendered.contains("ssl_certificate_key \"/tmp/forge/runtime/certs/secure.key\";"));
        assert!(!rendered.contains("proxy_pass"));

        // HTTPS-enabled apache site: must have X-Forwarded-Proto https.
        let mut https_apache_ctx = Context::new();
        https_apache_ctx.insert(
            "site",
            &SiteCtx {
                name: "secblog".to_string(),
                path: "/Users/me/Code/secblog".to_string(),
                document_root: "/Users/me/Code/secblog/public".to_string(),
                domain: "secblog.test".to_string(),
                aliases: Vec::new(),
                https_enabled: true,
                node_port: None,
            },
        );
        https_apache_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        https_apache_ctx.insert("nginx_prefix", "/opt/homebrew");
        https_apache_ctx.insert("php_socket", "/tmp/forge/php.sock");
        https_apache_ctx.insert("engine", "apache");
        https_apache_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        https_apache_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        https_apache_ctx.insert("cert_crt", "/tmp/forge/runtime/certs/secblog.crt");
        https_apache_ctx.insert("cert_key", "/tmp/forge/runtime/certs/secblog.key");
        let rendered = tera
            .render("site.conf.tera", &https_apache_ctx)
            .expect("https apache site config renders");
        assert!(rendered.contains("return 301 https://$host$request_uri;"));
        assert!(rendered.contains("listen 443 ssl http2;"));
        assert!(rendered.contains("proxy_set_header X-Forwarded-Proto https;"));

        // HTTPS-enabled OpenLiteSpeed site: must have X-Forwarded-Proto https.
        let mut https_ols_ctx = Context::new();
        https_ols_ctx.insert(
            "site",
            &SiteCtx {
                name: "secshop".to_string(),
                path: "/Users/me/Code/secshop".to_string(),
                document_root: "/Users/me/Code/secshop/public".to_string(),
                domain: "secshop.test".to_string(),
                aliases: Vec::new(),
                https_enabled: true,
                node_port: None,
            },
        );
        https_ols_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        https_ols_ctx.insert("nginx_prefix", "/opt/homebrew");
        https_ols_ctx.insert("php_socket", "/tmp/forge/php.sock");
        https_ols_ctx.insert("engine", "openlitespeed");
        https_ols_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        https_ols_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        https_ols_ctx.insert("cert_crt", "/tmp/forge/runtime/certs/secshop.crt");
        https_ols_ctx.insert("cert_key", "/tmp/forge/runtime/certs/secshop.key");
        let rendered = tera
            .render("site.conf.tera", &https_ols_ctx)
            .expect("https ols site config renders");
        assert!(rendered.contains("return 301 https://$host$request_uri;"));
        assert!(rendered.contains("listen 443 ssl http2;"));
        assert!(rendered.contains("proxy_set_header X-Forwarded-Proto https;"));

        // HTTPS-disabled site: only listen 80, no ssl directives.
        let mut plain_ctx = Context::new();
        plain_ctx.insert(
            "site",
            &SiteCtx {
                name: "plain".to_string(),
                path: "/Users/me/Code/plain".to_string(),
                document_root: "/Users/me/Code/plain".to_string(),
                domain: "plain.test".to_string(),
                aliases: Vec::new(),
                https_enabled: false,
                node_port: None,
            },
        );
        plain_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        plain_ctx.insert("nginx_prefix", "/opt/homebrew");
        plain_ctx.insert("php_socket", "/tmp/forge/php.sock");
        plain_ctx.insert("engine", "nginx");
        plain_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        plain_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        plain_ctx.insert("cert_crt", "");
        plain_ctx.insert("cert_key", "");
        let rendered = tera
            .render("site.conf.tera", &plain_ctx)
            .expect("plain site config renders");
        assert!(rendered.contains("listen 80;"));
        assert!(!rendered.contains("listen 443"));
        assert!(!rendered.contains("ssl_certificate"));

        // Plain HTTP node site: must proxy to port.
        let mut node_ctx = Context::new();
        node_ctx.insert(
            "site",
            &SiteCtx {
                name: "nodeapp".to_string(),
                path: "/Users/me/Code/nodeapp".to_string(),
                document_root: "/Users/me/Code/nodeapp".to_string(),
                domain: "nodeapp.test".to_string(),
                aliases: Vec::new(),
                https_enabled: false,
                node_port: Some(9100),
            },
        );
        node_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        node_ctx.insert("nginx_prefix", "/opt/homebrew");
        node_ctx.insert("php_socket", "/tmp/forge/php.sock");
        node_ctx.insert("engine", "node");
        node_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        node_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        node_ctx.insert("cert_crt", "");
        node_ctx.insert("cert_key", "");
        node_ctx.insert("node_port", &Some(9100));
        let rendered = tera
            .render("site.conf.tera", &node_ctx)
            .expect("node site config renders");
        assert!(rendered.contains("proxy_pass http://127.0.0.1:9100;"));
        assert!(rendered.contains("proxy_set_header Host $host;"));
        assert!(rendered.contains("proxy_set_header X-Forwarded-Proto $scheme;"));
        assert!(!rendered.contains("fastcgi_pass"));
        assert!(!rendered.contains("root"));

        // HTTPS node site: must proxy with X-Forwarded-Proto https.
        let mut https_node_ctx = Context::new();
        https_node_ctx.insert(
            "site",
            &SiteCtx {
                name: "secnode".to_string(),
                path: "/Users/me/Code/secnode".to_string(),
                document_root: "/Users/me/Code/secnode".to_string(),
                domain: "secnode.test".to_string(),
                aliases: Vec::new(),
                https_enabled: true,
                node_port: Some(9101),
            },
        );
        https_node_ctx.insert("logs_dir", "/tmp/forge/logs/nginx");
        https_node_ctx.insert("nginx_prefix", "/opt/homebrew");
        https_node_ctx.insert("php_socket", "/tmp/forge/php.sock");
        https_node_ctx.insert("engine", "node");
        https_node_ctx.insert("apache_addr", APACHE_GATEWAY_ADDR);
        https_node_ctx.insert("ols_addr", OLS_GATEWAY_ADDR);
        https_node_ctx.insert("cert_crt", "/tmp/forge/runtime/certs/secnode.crt");
        https_node_ctx.insert("cert_key", "/tmp/forge/runtime/certs/secnode.key");
        https_node_ctx.insert("node_port", &Some(9101));
        let rendered = tera
            .render("site.conf.tera", &https_node_ctx)
            .expect("https node site config renders");
        assert!(rendered.contains("return 301 https://$host$request_uri;"));
        assert!(rendered.contains("listen 443 ssl http2;"));
        assert!(rendered.contains("proxy_pass http://127.0.0.1:9101;"));
        assert!(rendered.contains("proxy_set_header X-Forwarded-Proto https;"));
    }
}
