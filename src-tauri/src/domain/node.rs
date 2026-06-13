// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Node.js runtime. Unlike PHP-FPM/Apache (one shared supervised process),
// each Node site runs its own long-running dev server as a separate
// supervised process bound to a localhost TCP port. Nginx proxies HTTP to
// that port. See V0.4 design (decisions 1-7).
//
// Per-site process name: `node-<sitename>`.
// Port allocation base: 9100, persisted in `sites.node_port`.
// Command: stored raw in `sites.node_command`, validated for shell-injection
// safety, executed via `/bin/sh -c "<command>"` with PATH prefixed with the
// node bundle's bin/ directory.

use std::path::PathBuf;

use sqlx::SqlitePool;

use crate::domain::bundle;
use crate::domain::process::{ProcessSpec, ProcessState, ProcessStatus, ProcessSupervisor};
use crate::domain::sites::Site;
use crate::error::{ForgeError, ForgeResult};

/// Lowest port handed out to a Node site.
pub const NODE_PORT_BASE: u16 = 9100;
/// Highest port handed out to a Node site (inclusive).
pub const NODE_PORT_MAX: u16 = 9999;

/// Default `node_command` for new Node sites.
pub const DEFAULT_NODE_COMMAND: &str = "npm run dev";

/// Character prefixes that are accepted as the head of a `node_command`.
const ALLOWED_PREFIXES: &[&str] = &["npm ", "npx ", "yarn ", "pnpm "];

/// Characters that are forbidden anywhere in a `node_command`.
const FORBIDDEN_CHARS: &[char] = &[';', '|', '&', '$', '`', '<', '>', '\n', '\r'];

/// Supervisor name for a Node site's dev-server process.
pub fn process_name(site_name: &str) -> String {
    format!("node-{site_name}")
}

/// Resolve the bundled Node install directory. Returns the directory that
/// contains `bin/node` for the highest installed node catalog version.
pub fn install_dir() -> Option<PathBuf> {
    let entry = bundle::find_entry("node", None).filter(|e| e.installed)?;
    Some(bundle::bundle_dir("node", &entry.version))
}

/// Resolve the absolute Node binary path for the installed bundle.
#[allow(dead_code)]
pub fn binary_path() -> Option<PathBuf> {
    install_dir().map(|d| d.join("bin").join("node"))
}

/// Reject any `node_command` that is empty, contains newlines, or contains
/// any of the characters `;`, `|`, `&`, `$`, backtick, `<`, `>`. The command
/// must begin with one of the prefixes `npm `, `npx `, `yarn `, or `pnpm `.
pub fn validate_command(cmd: &str) -> ForgeResult<()> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err(ForgeError::Other("node_command must not be empty".into()));
    }
    if trimmed != cmd {
        return Err(ForgeError::Other(
            "node_command must not have leading or trailing whitespace".into(),
        ));
    }
    if cmd.chars().any(|c| FORBIDDEN_CHARS.contains(&c)) {
        return Err(ForgeError::Other(
            "node_command contains forbidden shell metacharacters (; | & $ ` < > newlines)".into(),
        ));
    }
    if !ALLOWED_PREFIXES.iter().any(|p| cmd.starts_with(p)) {
        return Err(ForgeError::Other(
            "node_command must start with one of: npm, npx, yarn, pnpm".into(),
        ));
    }
    Ok(())
}

/// Allocate the lowest unassigned port >= [`NODE_PORT_BASE`] from the
/// `sites.node_port` column. Skips rows where `node_port IS NULL`.
pub async fn allocate_node_port(pool: &SqlitePool) -> ForgeResult<u16> {
    let rows = sqlx::query_as::<_, (Option<i64>,)>(
        "SELECT node_port FROM sites WHERE node_port IS NOT NULL ORDER BY node_port ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| ForgeError::Other(format!("read node_port set: {e}")))?;

    let taken: std::collections::HashSet<u16> = rows
        .into_iter()
        .filter_map(|(v,)| v.and_then(|n| u16::try_from(n).ok()))
        .collect();

    for port in NODE_PORT_BASE..=NODE_PORT_MAX {
        if !taken.contains(&port) {
            return Ok(port);
        }
    }
    Err(ForgeError::Other(format!(
        "no free Node port in range {NODE_PORT_BASE}-{NODE_PORT_MAX}"
    )))
}

/// Clear a site's `node_port` so the port returns to the free pool. Called
/// when a site is deleted or switched away from Node.
#[allow(dead_code)]
pub async fn free_node_port(pool: &SqlitePool, site_id: i64) -> ForgeResult<()> {
    sqlx::query("UPDATE sites SET node_port = NULL WHERE id = ?")
        .bind(site_id)
        .execute(pool)
        .await
        .map_err(|e| ForgeError::Other(format!("clear node_port for site {site_id}: {e}")))?;
    Ok(())
}

/// Set a site's `node_port` to the given value.
#[allow(dead_code)]
pub async fn set_node_port(pool: &SqlitePool, site_id: i64, port: u16) -> ForgeResult<()> {
    sqlx::query("UPDATE sites SET node_port = ? WHERE id = ?")
        .bind(i64::from(port))
        .bind(site_id)
        .execute(pool)
        .await
        .map_err(|e| ForgeError::Other(format!("set node_port for site {site_id}: {e}")))?;
    Ok(())
}

/// Set a site's `node_command` to the given value.
#[allow(dead_code)]
pub async fn set_node_command(pool: &SqlitePool, site_id: i64, command: &str) -> ForgeResult<()> {
    validate_command(command)?;
    sqlx::query("UPDATE sites SET node_command = ? WHERE id = ?")
        .bind(command)
        .bind(site_id)
        .execute(pool)
        .await
        .map_err(|e| ForgeError::Other(format!("set node_command for site {site_id}: {e}")))?;
    Ok(())
}

/// Fetch the persisted `node_port` and `node_command` for a site.
pub async fn fetch_node_fields(
    pool: &SqlitePool,
    site_id: i64,
) -> ForgeResult<(Option<u16>, Option<String>)> {
    let row = sqlx::query_as::<_, (Option<i64>, Option<String>)>(
        "SELECT node_port, node_command FROM sites WHERE id = ?",
    )
    .bind(site_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| ForgeError::Other(format!("fetch node fields for site {site_id}: {e}")))?;

    match row {
        None => Err(ForgeError::Other(format!("site {site_id} not found"))),
        Some((port, cmd)) => Ok((port.and_then(|n| u16::try_from(n).ok()), cmd)),
    }
}

/// Start a Node site's dev-server process under the supervisor. If a process
/// for this site is already running, returns its PID without spawning a new
/// one.
pub async fn start_site(
    pool: &SqlitePool,
    supervisor: &ProcessSupervisor,
    site: &Site,
) -> ForgeResult<u32> {
    let name = process_name(&site.name);
    let existing = supervisor.status(&name).await;
    if matches!(existing.state, ProcessState::Running) {
        return existing.pid.ok_or_else(|| {
            ForgeError::Other(format!(
                "node process {name} reported running but has no pid"
            ))
        });
    }

    let (port_opt, command_opt) = fetch_node_fields(pool, site.id).await?;
    let port = port_opt.ok_or_else(|| {
        ForgeError::Other(format!(
            "node site {} has no allocated port — re-save it as a Node site",
            site.name
        ))
    })?;
    let command = command_opt.unwrap_or_else(|| DEFAULT_NODE_COMMAND.to_string());
    validate_command(&command)?;

    let install_dir =
        install_dir().ok_or_else(|| ForgeError::Other("node bundle not installed".into()))?;
    let shell = PathBuf::from("/bin/sh");
    let site_path = PathBuf::from(&site.path);
    if !site_path.is_dir() {
        return Err(ForgeError::Other(format!(
            "site path does not exist: {}",
            site_path.display()
        )));
    }

    // Build a PATH that prefers the bundled node bin/ over system dirs.
    let mut path_parts: Vec<String> = vec![install_dir.join("bin").to_string_lossy().to_string()];
    let system_path = std::env::var("PATH").unwrap_or_default();
    for part in system_path.split(':').filter(|p| !p.is_empty()) {
        path_parts.push(part.to_string());
    }
    let augmented_path = path_parts.join(":");

    tracing::info!(
        site = %site.name,
        port,
        command = %command,
        "starting node dev server"
    );
    let _ = port; // port is informational; the user's command binds it.

    let spec = ProcessSpec {
        name: name.clone(),
        binary: shell,
        args: vec!["-c".to_string(), command],
        env: vec![
            ("PATH".to_string(), augmented_path),
            ("NODE_ENV".to_string(), "development".to_string()),
        ],
    };

    supervisor.start(spec).await
}

/// Stop a Node site's dev-server process.
pub async fn stop_site(supervisor: &ProcessSupervisor, site: &Site) -> ForgeResult<()> {
    let name = process_name(&site.name);
    supervisor.stop(&name).await
}

/// Status of a Node site's dev-server process.
pub async fn status_site(supervisor: &ProcessSupervisor, site: &Site) -> ProcessStatus {
    let name = process_name(&site.name);
    supervisor.status(&name).await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_name_is_prefixed() {
        assert_eq!(process_name("myapp"), "node-myapp");
        assert_eq!(process_name("blog-2"), "node-blog-2");
    }

    #[test]
    fn command_accepts_npm() {
        assert!(validate_command("npm run dev").is_ok());
        assert!(validate_command("npm run build").is_ok());
    }

    #[test]
    fn command_accepts_npx() {
        assert!(validate_command("npx next dev").is_ok());
        assert!(validate_command("npx vite").is_ok());
    }

    #[test]
    fn command_accepts_yarn_and_pnpm() {
        assert!(validate_command("yarn dev").is_ok());
        assert!(validate_command("pnpm start").is_ok());
    }

    #[test]
    fn command_rejects_empty() {
        assert!(validate_command("").is_err());
        assert!(validate_command("   ").is_err());
    }

    #[test]
    fn command_rejects_whitespace_padding() {
        assert!(validate_command(" npm run dev").is_err());
        assert!(validate_command("npm run dev ").is_err());
    }

    #[test]
    fn command_rejects_shell_metacharacters() {
        assert!(validate_command("npm run dev; rm -rf /").is_err());
        assert!(validate_command("npm run dev && touch pwned").is_err());
        assert!(validate_command("npm run dev || true").is_err());
        assert!(validate_command("npm run dev | tee log").is_err());
        assert!(validate_command("npm run dev$HOME").is_err());
        assert!(validate_command("npm run `whoami`").is_err());
        assert!(validate_command("npm run dev > out.log").is_err());
        assert!(validate_command("npm run dev < in.txt").is_err());
        assert!(validate_command("npm run dev\nrm -rf /").is_err());
    }

    #[test]
    fn command_rejects_unknown_prefix() {
        assert!(validate_command("node server.js").is_err());
        assert!(validate_command("./start.sh").is_err());
        assert!(validate_command("echo hi").is_err());
        assert!(validate_command("npm  run dev").is_ok(), "double space ok");
    }

    #[tokio::test]
    async fn allocate_node_port_first_is_base() {
        let pool = make_test_pool().await;
        let port = allocate_node_port(&pool).await.expect("first port");
        assert_eq!(port, NODE_PORT_BASE);
    }

    #[tokio::test]
    async fn allocate_node_port_skips_taken() {
        let pool = make_test_pool().await;
        // Pretend two ports are already taken.
        sqlx::query("INSERT INTO sites (name, path, php_version, web_server, node_port) VALUES ('a','/tmp','8.3','node', ?)")
            .bind(i64::from(NODE_PORT_BASE))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sites (name, path, php_version, web_server, node_port) VALUES ('b','/tmp','8.3','node', ?)")
            .bind(i64::from(NODE_PORT_BASE + 1))
            .execute(&pool)
            .await
            .unwrap();

        let port = allocate_node_port(&pool).await.expect("third port");
        assert_eq!(port, NODE_PORT_BASE + 2);
    }

    #[tokio::test]
    async fn free_node_port_clears_value() {
        let pool = make_test_pool().await;
        sqlx::query("INSERT INTO sites (name, path, php_version, web_server, node_port) VALUES ('a','/tmp','8.3','node', ?)")
            .bind(i64::from(NODE_PORT_BASE))
            .execute(&pool)
            .await
            .unwrap();
        let id: i64 = sqlx::query_as::<_, (i64,)>("SELECT id FROM sites WHERE name = 'a'")
            .fetch_one(&pool)
            .await
            .unwrap()
            .0;
        free_node_port(&pool, id).await.expect("free ok");
        let port: Option<i64> =
            sqlx::query_as::<_, (Option<i64>,)>("SELECT node_port FROM sites WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
                .0;
        assert!(port.is_none());

        // Now the next allocation can re-use the base.
        let next = allocate_node_port(&pool).await.expect("reuse base");
        assert_eq!(next, NODE_PORT_BASE);
    }

    async fn make_test_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("in-memory pool");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("migrate");
        pool
    }
}
