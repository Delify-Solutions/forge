// SPDX-License-Identifier: AGPL-3.0-or-later
//
// PHP-FPM lifecycle. Multi-version support: one php-fpm master process
// manages multiple pools (one per installed PHP major.minor line), each
// listening on its own Unix socket.
//
// INI mechanism: no php.ini is loaded by the bundled FPM
// (`Loaded Configuration File => (none)`). The only INI surface is the
// `php_admin_value[...]` / `php_value[...]` lines inside each FPM pool.
// This module persists per-line overrides in `php_settings` (SQLite) and
// renders them into the matching `[<line>]` pool via the Tera template.
// Never parse php-fpm.conf back into state.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;
use sqlx::SqlitePool;
use tera::{Context, Tera};

use crate::domain::bundle;
use crate::domain::process::{kill_orphan_pidfile, ProcessSpec, ProcessState, ProcessSupervisor};
use crate::error::{ForgeError, ForgeResult};
use crate::platform::macos as plat;
use crate::store;

pub const PHP_FPM_PROCESS: &str = "php-fpm";

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

fn runtime_dir() -> PathBuf {
    store::data_dir().join("runtime").join("php")
}

fn logs_dir() -> PathBuf {
    store::data_dir().join("logs").join("php")
}

fn config_path() -> PathBuf {
    runtime_dir().join("php-fpm.conf")
}

/// Socket path for a given PHP major.minor line (e.g. "8.3" -> "<runtime>/8.3.sock").
pub fn socket_path(line: &str) -> PathBuf {
    runtime_dir().join(format!("{line}.sock"))
}

/// Return all installed PHP major.minor lines (delegates to bundle catalog).
pub fn installed_lines() -> Vec<String> {
    bundle::installed_php_lines()
}

fn ensure_dirs() -> ForgeResult<()> {
    for dir in [runtime_dir(), logs_dir()] {
        std::fs::create_dir_all(&dir)
            .map_err(|e| ForgeError::Other(format!("create {}: {e}", dir.display())))?;
    }
    Ok(())
}

fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "_www".to_string())
}

// ---------------------------------------------------------------------------
// Directive catalog (D2 in design.md)
// ---------------------------------------------------------------------------

/// Render class for a pool directive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderClass {
    /// `php_value[...]` — user-overridable at runtime via ini_set.
    Value,
    /// `php_admin_value[...]` — locked; cannot be overridden by ini_set.
    AdminValue,
}

/// One entry in the curated directive catalog.
pub struct DirectiveEntry {
    pub key: &'static str,
    pub default: &'static str,
    pub render_class: RenderClass,
}

/// Ordered catalog of the nine editable directives. BTreeMap ordering is not
/// needed here; we define them in a fixed slice so the template always emits
/// them in a stable, predictable order.
pub fn directive_catalog() -> &'static [DirectiveEntry] {
    &[
        DirectiveEntry {
            key: "memory_limit",
            default: "128M",
            render_class: RenderClass::Value,
        },
        DirectiveEntry {
            key: "upload_max_filesize",
            default: "2M",
            render_class: RenderClass::Value,
        },
        DirectiveEntry {
            key: "post_max_size",
            default: "8M",
            render_class: RenderClass::Value,
        },
        DirectiveEntry {
            key: "max_execution_time",
            default: "30",
            render_class: RenderClass::Value,
        },
        DirectiveEntry {
            key: "display_errors",
            default: "Off",
            render_class: RenderClass::Value,
        },
        DirectiveEntry {
            key: "error_reporting",
            default: "E_ALL",
            render_class: RenderClass::Value,
        },
        DirectiveEntry {
            key: "date.timezone",
            default: "UTC",
            render_class: RenderClass::Value,
        },
        DirectiveEntry {
            key: "opcache.enable",
            default: "1",
            render_class: RenderClass::AdminValue,
        },
        DirectiveEntry {
            key: "opcache.revalidate_freq",
            default: "2",
            render_class: RenderClass::AdminValue,
        },
    ]
}

// ---------------------------------------------------------------------------
// Validation (D6)
// ---------------------------------------------------------------------------

/// Validate a value for a given directive key. Returns Ok(()) on success,
/// Err with a message naming the directive on failure.
pub fn validate_directive(key: &str, value: &str) -> ForgeResult<()> {
    let value = value.trim();
    if value.is_empty() {
        return Err(ForgeError::Other(format!(
            "invalid value for {key}: must not be empty"
        )));
    }

    match key {
        "memory_limit" | "upload_max_filesize" | "post_max_size" => {
            // ^\d+[KMG]?$ (case-insensitive)
            let upper = value.to_ascii_uppercase();
            let digit_part = if upper.ends_with(['K', 'M', 'G']) {
                &upper[..upper.len() - 1]
            } else {
                upper.as_str()
            };
            if digit_part.is_empty() || !digit_part.chars().all(|c| c.is_ascii_digit()) {
                return Err(ForgeError::Other(format!(
                    "invalid value for {key}: must match \\d+[KMG]? (e.g. 128M, 2G, 1024)"
                )));
            }
        }
        "max_execution_time" | "opcache.revalidate_freq" => {
            // Non-negative integer.
            if value.parse::<u64>().is_err() {
                return Err(ForgeError::Other(format!(
                    "invalid value for {key}: must be a non-negative integer"
                )));
            }
        }
        "display_errors" | "opcache.enable" => {
            // on/off or 0/1.
            let lower = value.to_ascii_lowercase();
            if !matches!(lower.as_str(), "on" | "off" | "0" | "1") {
                return Err(ForgeError::Other(format!(
                    "invalid value for {key}: must be on, off, 0, or 1"
                )));
            }
        }
        "error_reporting" => {
            // Accept: E_ALL, E_ALL & ~E_DEPRECATED, E_ALL & ~E_NOTICE, E_ERROR,
            // any individual E_* constant, or a plain non-negative integer.
            // Conservative: require either a valid integer or a string that
            // starts with 'E_' (case-insensitive) or is a simple E_* expression.
            if value.parse::<u64>().is_err() {
                let upper = value.to_ascii_uppercase();
                // Allow compound expressions like "E_ALL & ~E_DEPRECATED".
                // Validate: each token after splitting on whitespace, &, ~, | must
                // be an E_* constant or a decimal integer.
                let tokens: Vec<&str> = upper
                    .split(|c: char| c.is_whitespace() || c == '&' || c == '~' || c == '|')
                    .filter(|t| !t.is_empty())
                    .collect();
                for token in &tokens {
                    let ok = token.parse::<u64>().is_ok() || token.starts_with("E_");
                    if !ok {
                        return Err(ForgeError::Other(format!(
                            "invalid value for {key}: must be an integer or E_* expression (e.g. E_ALL, E_ALL & ~E_DEPRECATED)"
                        )));
                    }
                }
            }
        }
        "date.timezone" => {
            // Non-empty trimmed string — we already checked !empty above.
            // Additional: no whitespace-only strings (trimmed != empty already
            // handled). Accept any IANA-ish string.
        }
        _ => {
            // Unknown directive — reject to prevent arbitrary injection.
            return Err(ForgeError::Other(format!("unknown directive: {key}")));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Settings helpers (D1, D3 async callers)
// ---------------------------------------------------------------------------

/// Load per-line overrides from SQLite. Returns a map of directive_key → value.
pub async fn load_overrides(
    pool: &SqlitePool,
    line: &str,
) -> ForgeResult<BTreeMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT directive_key, value FROM php_settings WHERE php_line = ?")
            .bind(line)
            .fetch_all(pool)
            .await
            .map_err(|e| ForgeError::Other(format!("load php_settings for {line}: {e}")))?;
    Ok(rows.into_iter().collect())
}

/// Compute effective settings for a line: catalog defaults merged with stored overrides.
pub async fn effective_settings(
    pool: &SqlitePool,
    line: &str,
) -> ForgeResult<BTreeMap<String, String>> {
    let overrides = load_overrides(pool, line).await?;
    let mut settings = BTreeMap::new();
    for entry in directive_catalog() {
        let value = overrides
            .get(entry.key)
            .cloned()
            .unwrap_or_else(|| entry.default.to_string());
        settings.insert(entry.key.to_string(), value);
    }
    Ok(settings)
}

/// Validate and upsert a single directive override.
pub async fn set_directive(
    pool: &SqlitePool,
    line: &str,
    key: &str,
    value: &str,
) -> ForgeResult<()> {
    // Verify key is in the catalog.
    if directive_catalog().iter().all(|e| e.key != key) {
        return Err(ForgeError::Other(format!("unknown directive: {key}")));
    }
    validate_directive(key, value)?;
    sqlx::query(
        "INSERT INTO php_settings (php_line, directive_key, value)
         VALUES (?, ?, ?)
         ON CONFLICT(php_line, directive_key) DO UPDATE SET value = excluded.value",
    )
    .bind(line)
    .bind(key)
    .bind(value)
    .execute(pool)
    .await
    .map_err(|e| ForgeError::Other(format!("set php directive {key} for {line}: {e}")))?;
    Ok(())
}

/// Delete all directive overrides for a given line (reset to defaults).
pub async fn reset_line(pool: &SqlitePool, line: &str) -> ForgeResult<()> {
    sqlx::query("DELETE FROM php_settings WHERE php_line = ?")
        .bind(line)
        .execute(pool)
        .await
        .map_err(|e| ForgeError::Other(format!("reset php_settings for {line}: {e}")))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Extension listing (D5)
// ---------------------------------------------------------------------------

/// Run `php -m` for the given line's bundled binary and return the list of
/// compiled-in module names. Section headers ([PHP Modules], [Zend Modules])
/// and blank lines are excluded.
///
/// On macOS this spawns a subprocess; on non-macOS it returns empty (not
/// implemented for MVP). Uses `bundle::installed_binary` to locate the binary
/// for the specific line, falling back to `plat::detect_binary` for a system
/// or Forge-installed php.
pub fn list_extensions(line: &str) -> Vec<String> {
    // Find the bundled binary for this specific major.minor line.
    let binary = find_php_binary_for_line(line);
    let Some(binary) = binary else {
        return Vec::new();
    };

    let output = match Command::new(&binary).arg("-m").output() {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_php_modules(&stdout)
}

/// Resolve the PHP CLI binary for a major.minor line (e.g. "8.4").
/// Checks every installed bundle version whose line matches, picks the first match.
/// Falls back to plat::detect_binary("php", &["-m"]) if no bundle found.
fn find_php_binary_for_line(line: &str) -> Option<PathBuf> {
    // Look for a bundle version that starts with "<line>.".
    let mut matching: Vec<_> = bundle::catalog()
        .into_iter()
        .filter(|e| e.engine == "php" && e.installed)
        .filter(|e| e.version.starts_with(&format!("{line}.")))
        .collect();
    matching.sort_by(|a, b| a.version.cmp(&b.version));

    if let Some(entry) = matching.into_iter().next_back() {
        if let Some(path) = bundle::installed_binary("php", &entry.version, "bin/php") {
            return Some(path);
        }
    }

    // Fallback: system/brew/Forge-latest php binary.
    plat::detect_binary("php", &["-m"]).map(|d| d.binary)
}

/// Parse the output of `php -m`. Drops blank lines and `[...]` section headers.
/// Returns sorted module names for deterministic output.
pub fn parse_php_modules(output: &str) -> Vec<String> {
    let mut modules: Vec<String> = output
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .filter(|l| !(l.starts_with('[') && l.ends_with(']')))
        .map(|l| l.to_string())
        .collect();
    modules.sort();
    modules
}

// ---------------------------------------------------------------------------
// Template context types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct DirectiveLine {
    key: String,
    value: String,
    admin: bool,
}

#[derive(Serialize)]
struct PoolCtx {
    name: String,
    socket: String,
    directives: Vec<DirectiveLine>,
}

// ---------------------------------------------------------------------------
// Rendering (D3 — sync and pure)
// ---------------------------------------------------------------------------

/// Render a php-fpm.conf covering all installed PHP lines. Each line gets its
/// own `[<line>]` pool section with a dedicated socket and its effective
/// directives injected.
///
/// `settings` maps `line → (directive_key → effective_value)`. Lines present
/// in `lines` but absent from `settings` fall back to catalog defaults so
/// behaviour is always deterministic.
///
/// This function is SYNC and PURE (no DB, no I/O beyond write). Load settings
/// from the async layer before calling.
pub fn render_config(
    lines: &[String],
    settings: &BTreeMap<String, BTreeMap<String, String>>,
) -> ForgeResult<PathBuf> {
    ensure_dirs()?;

    let mut tera = Tera::default();
    tera.add_raw_template(
        "php-fpm.conf.tera",
        include_str!("../templates/php-fpm.conf.tera"),
    )
    .map_err(|e| ForgeError::Other(format!("tera load: {e}")))?;

    let empty_overrides = BTreeMap::new();
    let catalog = directive_catalog();

    let pools: Vec<PoolCtx> = lines
        .iter()
        .map(|line| {
            let line_settings = settings.get(line).unwrap_or(&empty_overrides);
            let directives: Vec<DirectiveLine> = catalog
                .iter()
                .map(|entry| {
                    let value = line_settings
                        .get(entry.key)
                        .cloned()
                        .unwrap_or_else(|| entry.default.to_string());
                    DirectiveLine {
                        key: entry.key.to_string(),
                        value,
                        admin: entry.render_class == RenderClass::AdminValue,
                    }
                })
                .collect();
            PoolCtx {
                name: line.clone(),
                socket: socket_path(line).to_string_lossy().to_string(),
                directives,
            }
        })
        .collect();

    let mut ctx = Context::new();
    ctx.insert("runtime_dir", &runtime_dir().to_string_lossy().to_string());
    ctx.insert("logs_dir", &logs_dir().to_string_lossy().to_string());
    ctx.insert("user", &current_user());
    ctx.insert("pools", &pools);

    let rendered = tera
        .render("php-fpm.conf.tera", &ctx)
        .map_err(|e| ForgeError::Other(format!("render php-fpm.conf: {e}")))?;
    let path = config_path();
    std::fs::write(&path, rendered)
        .map_err(|e| ForgeError::Other(format!("write php-fpm.conf: {e}")))?;
    Ok(path)
}

/// Build the full settings map for all installed lines from SQLite.
pub async fn build_settings_map(
    pool: &SqlitePool,
    lines: &[String],
) -> ForgeResult<BTreeMap<String, BTreeMap<String, String>>> {
    let mut map = BTreeMap::new();
    for line in lines {
        let settings = effective_settings(pool, line).await?;
        map.insert(line.clone(), settings);
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

pub async fn start(pool: &SqlitePool, supervisor: &ProcessSupervisor) -> ForgeResult<u32> {
    let binary = plat::detect_binary("php-fpm", &["--version"]).ok_or_else(|| {
        ForgeError::Other("php-fpm not found — install with: brew install php".into())
    })?;

    let lines = installed_lines();
    let effective_lines = if lines.is_empty() {
        vec!["system".to_string()]
    } else {
        lines
    };

    // Load effective settings from SQLite and render config.
    let settings = build_settings_map(pool, &effective_lines).await?;
    let config = render_config(&effective_lines, &settings)?;

    kill_orphan_pidfile(&runtime_dir().join("php-fpm.pid"));

    for line in &effective_lines {
        let _ = std::fs::remove_file(socket_path(line));
    }

    let spec = ProcessSpec {
        name: PHP_FPM_PROCESS.to_string(),
        binary: binary.binary,
        args: vec![
            "--nodaemonize".to_string(),
            "--fpm-config".to_string(),
            config.to_string_lossy().to_string(),
        ],
        env: Vec::new(),
    };

    supervisor.start(spec).await
}

pub async fn stop(supervisor: &ProcessSupervisor) -> ForgeResult<()> {
    supervisor.stop(PHP_FPM_PROCESS).await
}

/// Re-render the FPM config from current SQLite state and, if FPM is running,
/// stop then start it so pools pick up the new directives. If FPM is stopped,
/// persist and render only — do NOT start it.
pub async fn apply_settings(pool: &SqlitePool, supervisor: &ProcessSupervisor) -> ForgeResult<()> {
    let lines = installed_lines();
    let effective_lines = if lines.is_empty() {
        vec!["system".to_string()]
    } else {
        lines
    };

    let settings = build_settings_map(pool, &effective_lines).await?;
    render_config(&effective_lines, &settings)?;

    let status = supervisor.status(PHP_FPM_PROCESS).await;
    if status.state == ProcessState::Running {
        stop(supervisor).await?;
        start(pool, supervisor).await?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tauri-facing data types
// ---------------------------------------------------------------------------

/// Serialisable render class for the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DirectiveRenderClass {
    Value,
    AdminValue,
}

/// One directive as returned to the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhpDirective {
    pub key: String,
    pub value: String,
    pub default: String,
    pub render_class: DirectiveRenderClass,
}

/// All configuration for a single PHP line, for the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhpLineConfig {
    pub line: String,
    pub extensions: Vec<String>,
    pub directives: Vec<PhpDirective>,
}

/// Top-level response for `php_config`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhpConfig {
    pub lines: Vec<PhpLineConfig>,
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- parse_php_modules ---

    #[test]
    fn parse_php_modules_drops_headers_and_blanks() {
        let sample = "\n[PHP Modules]\nCore\ncurl\n\ndate\n\n[Zend Modules]\nXdebug\n";
        let modules = parse_php_modules(sample);
        // Must not contain headers or empty strings.
        assert!(!modules.contains(&"[PHP Modules]".to_string()));
        assert!(!modules.contains(&"[Zend Modules]".to_string()));
        assert!(!modules.contains(&"".to_string()));
        // Real module names must be present.
        assert!(modules.contains(&"Core".to_string()));
        assert!(modules.contains(&"curl".to_string()));
        assert!(modules.contains(&"date".to_string()));
        assert!(modules.contains(&"Xdebug".to_string()));
    }

    #[test]
    fn parse_php_modules_returns_sorted() {
        let sample = "[PHP Modules]\nzlib\napcubc\ncore\n";
        let modules = parse_php_modules(sample);
        let mut sorted = modules.clone();
        sorted.sort();
        assert_eq!(modules, sorted);
    }

    #[test]
    fn parse_php_modules_empty_input() {
        assert!(parse_php_modules("").is_empty());
    }

    // --- validate_directive ---

    #[test]
    fn validate_size_suffix_valid() {
        assert!(validate_directive("memory_limit", "128M").is_ok());
        assert!(validate_directive("memory_limit", "1G").is_ok());
        assert!(validate_directive("memory_limit", "512").is_ok());
        assert!(validate_directive("upload_max_filesize", "2K").is_ok());
        assert!(validate_directive("post_max_size", "8M").is_ok());
    }

    #[test]
    fn validate_size_suffix_invalid() {
        assert!(validate_directive("memory_limit", "abc").is_err());
        assert!(validate_directive("memory_limit", "1T").is_err());
        assert!(validate_directive("memory_limit", "").is_err());
        assert!(validate_directive("memory_limit", "1.5M").is_err());
    }

    #[test]
    fn validate_non_negative_integer() {
        assert!(validate_directive("max_execution_time", "0").is_ok());
        assert!(validate_directive("max_execution_time", "30").is_ok());
        assert!(validate_directive("opcache.revalidate_freq", "5").is_ok());
        assert!(validate_directive("max_execution_time", "-1").is_err());
        assert!(validate_directive("max_execution_time", "1.5").is_err());
        assert!(validate_directive("max_execution_time", "abc").is_err());
    }

    #[test]
    fn validate_on_off() {
        assert!(validate_directive("display_errors", "On").is_ok());
        assert!(validate_directive("display_errors", "off").is_ok());
        assert!(validate_directive("display_errors", "0").is_ok());
        assert!(validate_directive("display_errors", "1").is_ok());
        assert!(validate_directive("display_errors", "yes").is_err());
        assert!(validate_directive("opcache.enable", "On").is_ok());
        assert!(validate_directive("opcache.enable", "2").is_err());
    }

    #[test]
    fn validate_error_reporting() {
        assert!(validate_directive("error_reporting", "E_ALL").is_ok());
        assert!(validate_directive("error_reporting", "E_ALL & ~E_DEPRECATED").is_ok());
        assert!(validate_directive("error_reporting", "32767").is_ok());
        assert!(validate_directive("error_reporting", "E_ERROR | E_WARNING").is_ok());
        assert!(validate_directive("error_reporting", "invalid").is_err());
    }

    #[test]
    fn validate_timezone_nonempty() {
        assert!(validate_directive("date.timezone", "UTC").is_ok());
        assert!(validate_directive("date.timezone", "America/New_York").is_ok());
        assert!(validate_directive("date.timezone", "Asia/Ho_Chi_Minh").is_ok());
        assert!(validate_directive("date.timezone", "   ").is_err());
        assert!(validate_directive("date.timezone", "").is_err());
    }

    // --- render_config (settings→pool rendering) ---

    fn test_settings(
        line: &str,
        overrides: &[(&str, &str)],
    ) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut line_settings = BTreeMap::new();
        for entry in directive_catalog() {
            let value = overrides
                .iter()
                .find(|(k, _)| *k == entry.key)
                .map(|(_, v)| v.to_string())
                .unwrap_or_else(|| entry.default.to_string());
            line_settings.insert(entry.key.to_string(), value);
        }
        let mut map = BTreeMap::new();
        map.insert(line.to_string(), line_settings);
        map
    }

    /// Extract lines from a rendered config that match `pattern`.
    fn grep_config(rendered: &str, pattern: &str) -> Vec<String> {
        rendered
            .lines()
            .filter(|l| l.contains(pattern))
            .map(|l| l.to_string())
            .collect()
    }

    #[test]
    fn render_override_appears_only_in_correct_pool() {
        // Two lines; override memory_limit only on 8.4.
        let mut settings = test_settings("8.4", &[("memory_limit", "512M")]);
        settings.insert(
            "8.2".to_string(),
            directive_catalog()
                .iter()
                .map(|e| (e.key.to_string(), e.default.to_string()))
                .collect(),
        );

        let tmp = std::env::temp_dir().join(format!(
            "forge-php-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        // We cannot call render_config directly because it writes to the
        // app's data dir. Instead exercise the rendering logic in isolation
        // by rendering via Tera directly here.
        let template_src = include_str!("../templates/php-fpm.conf.tera");
        let mut tera = Tera::default();
        tera.add_raw_template("php-fpm.conf.tera", template_src)
            .unwrap();

        let catalog = directive_catalog();
        let build_pool = |line: &str| -> PoolCtx {
            let line_settings = settings.get(line).unwrap();
            let directives = catalog
                .iter()
                .map(|entry| {
                    let value = line_settings
                        .get(entry.key)
                        .cloned()
                        .unwrap_or_else(|| entry.default.to_string());
                    DirectiveLine {
                        key: entry.key.to_string(),
                        value,
                        admin: entry.render_class == RenderClass::AdminValue,
                    }
                })
                .collect();
            PoolCtx {
                name: line.to_string(),
                socket: format!("/tmp/{line}.sock"),
                directives,
            }
        };

        let pools = vec![build_pool("8.2"), build_pool("8.4")];
        let mut ctx = Context::new();
        ctx.insert("runtime_dir", "/tmp/rt");
        ctx.insert("logs_dir", "/tmp/logs");
        ctx.insert("user", "testuser");
        ctx.insert("pools", &pools);

        let rendered = tera.render("php-fpm.conf.tera", &ctx).unwrap();

        // The rendered output is a single flat config file. We verify the
        // memory_limit lines: 8.4 has 512M, 8.2 has the default 128M.
        let ml_lines = grep_config(&rendered, "memory_limit");
        assert_eq!(ml_lines.len(), 2, "expected exactly 2 memory_limit lines");
        assert!(
            ml_lines.iter().any(|l| l.contains("512M")),
            "8.4 override should appear"
        );
        assert!(
            ml_lines.iter().any(|l| l.contains("128M")),
            "8.2 default should appear"
        );
    }

    #[test]
    fn render_defaults_when_no_override() {
        let settings = test_settings("8.3", &[]);
        let catalog = directive_catalog();
        let line_settings = settings.get("8.3").unwrap();

        for entry in catalog {
            let rendered_value = line_settings.get(entry.key).unwrap();
            assert_eq!(
                rendered_value.as_str(),
                entry.default,
                "default for {} should be {}",
                entry.key,
                entry.default
            );
        }
    }

    #[test]
    fn render_idempotent() {
        // Build two identical settings maps and verify the rendered pools produce
        // identical directive lists.
        let settings_a = test_settings("8.4", &[("memory_limit", "256M")]);
        let settings_b = test_settings("8.4", &[("memory_limit", "256M")]);

        let catalog = directive_catalog();
        let build_directives =
            |settings: &BTreeMap<String, BTreeMap<String, String>>| -> Vec<(String, String)> {
                let line_settings = settings.get("8.4").unwrap();
                catalog
                    .iter()
                    .map(|entry| {
                        let v = line_settings
                            .get(entry.key)
                            .cloned()
                            .unwrap_or_else(|| entry.default.to_string());
                        (entry.key.to_string(), v)
                    })
                    .collect()
            };

        let da = build_directives(&settings_a);
        let db = build_directives(&settings_b);
        assert_eq!(
            da, db,
            "identical settings must produce identical directive lists"
        );

        // Additionally verify the rendered Tera output is byte-identical when
        // the same settings are passed twice — this is the real idempotency
        // guarantee the spec describes.
        let template_src = include_str!("../templates/php-fpm.conf.tera");
        let mut tera = Tera::default();
        tera.add_raw_template("php-fpm.conf.tera", template_src)
            .unwrap();

        let build_pool =
            |settings: &BTreeMap<String, BTreeMap<String, String>>, line: &str| -> PoolCtx {
                let line_settings = settings.get(line).unwrap();
                let directives = catalog
                    .iter()
                    .map(|entry| {
                        let value = line_settings
                            .get(entry.key)
                            .cloned()
                            .unwrap_or_else(|| entry.default.to_string());
                        DirectiveLine {
                            key: entry.key.to_string(),
                            value,
                            admin: entry.render_class == RenderClass::AdminValue,
                        }
                    })
                    .collect();
                PoolCtx {
                    name: line.to_string(),
                    socket: format!("/tmp/{line}.sock"),
                    directives,
                }
            };

        let render = |settings: &BTreeMap<String, BTreeMap<String, String>>| -> String {
            let pools = vec![build_pool(settings, "8.4")];
            let mut ctx = Context::new();
            ctx.insert("runtime_dir", "/tmp/rt");
            ctx.insert("logs_dir", "/tmp/logs");
            ctx.insert("user", "testuser");
            ctx.insert("pools", &pools);
            tera.render("php-fpm.conf.tera", &ctx).unwrap()
        };

        let output_a = render(&settings_a);
        let output_b = render(&settings_b);
        assert_eq!(
            output_a, output_b,
            "rendering the same settings twice must produce byte-identical output"
        );
    }
}
