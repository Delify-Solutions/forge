// SPDX-License-Identifier: AGPL-3.0-or-later

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{ForgeError, ForgeResult};

const PLAIN_PHP_TEMPLATE: &str = include_str!("../templates/plain_php.php");
const STATIC_TEMPLATE: &str = include_str!("../templates/static_index.html");

/// Which project skeleton to scaffold before registering the site.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ProjectTemplate {
    None,
    PlainPhp,
    Static,
    Laravel,
    Next,
    Vite,
}

/// Bookkeeping returned by `scaffold` so the caller can roll back safely.
#[derive(Debug, Clone)]
pub struct ScaffoldOutcome {
    /// `true` when Forge created the root folder; `false` when it already existed.
    pub created_root: bool,
}

/// Scaffold a project skeleton into `path` according to `template`.
///
/// - `None`: no-op — returns immediately with `created_root: false`.
/// - `PlainPhp` / `Static`: writes a bundled boilerplate file.
/// - `Laravel`: runs `composer create-project laravel/laravel <path> --prefer-dist`
///   with a 120 s hard timeout.
///
/// Returns `Err` if the folder is non-empty, composer is missing, or composer fails.
pub fn scaffold(template: &ProjectTemplate, path: &Path) -> ForgeResult<ScaffoldOutcome> {
    if *template == ProjectTemplate::None {
        return Ok(ScaffoldOutcome {
            created_root: false,
        });
    }

    // Gate node-based templates before touching the filesystem so a missing
    // bundle doesn't leave behind an empty folder.
    match template {
        ProjectTemplate::Next | ProjectTemplate::Vite => {
            require_node_bin("node")?;
        }
        _ => {}
    }

    let outcome = prepare_folder(path)?;

    match template {
        ProjectTemplate::None => unreachable!(),
        ProjectTemplate::PlainPhp => {
            std::fs::write(path.join("index.php"), PLAIN_PHP_TEMPLATE)
                .map_err(|e| ForgeError::Other(format!("failed to write index.php: {e}")))?;
        }
        ProjectTemplate::Static => {
            std::fs::write(path.join("index.html"), STATIC_TEMPLATE)
                .map_err(|e| ForgeError::Other(format!("failed to write index.html: {e}")))?;
        }
        ProjectTemplate::Laravel => {
            run_composer_create_project(path, &outcome)?;
        }
        ProjectTemplate::Next => {
            run_npx_create_next_app(path, &outcome)?;
        }
        ProjectTemplate::Vite => {
            run_npm_create_vite(path, &outcome)?;
        }
    }

    Ok(outcome)
}

/// Remove the folder Forge created during a failed scaffold.
///
/// Only acts when `outcome.created_root` is `true`. Ignores `NotFound` errors
/// so double-rollback is safe.
pub fn rollback(path: &Path, outcome: &ScaffoldOutcome) {
    if !outcome.created_root {
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                path = %path.display(),
                "scaffold rollback: failed to remove folder: {e}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Returns `true` when the directory has no entries (does not recurse).
fn folder_is_empty(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut iter) => iter.next().is_none(),
        Err(_) => false,
    }
}

/// Ensure the target folder is ready for scaffolding.
///
/// - Missing → create it, `created_root = true`.
/// - Exists and empty → use it, `created_root = false`.
/// - Exists and non-empty → error.
fn prepare_folder(path: &Path) -> ForgeResult<ScaffoldOutcome> {
    if !path.exists() {
        std::fs::create_dir_all(path)
            .map_err(|e| ForgeError::Other(format!("failed to create folder: {e}")))?;
        return Ok(ScaffoldOutcome { created_root: true });
    }

    if !path.is_dir() {
        return Err(ForgeError::Other(format!(
            "path is not a directory: {}",
            path.display()
        )));
    }

    if !folder_is_empty(path) {
        return Err(ForgeError::Other(format!(
            "folder must be empty (including hidden files like .DS_Store): {}",
            path.display()
        )));
    }

    Ok(ScaffoldOutcome {
        created_root: false,
    })
}

/// Run `composer create-project laravel/laravel <path> --prefer-dist` with a
/// 120 s hard timeout. Captures stderr and surfaces it on failure.
fn run_composer_create_project(path: &Path, outcome: &ScaffoldOutcome) -> ForgeResult<()> {
    let composer_path = find_composer().ok_or_else(|| {
        ForgeError::Other(
            "composer is not installed. Install it from the Add Site dialog or run: brew install composer".into(),
        )
    })?;

    let path_str = path.to_string_lossy().to_string();

    let (program, prefix_args): (PathBuf, Vec<String>) = if is_phar(&composer_path) {
        // The bundled composer is a PHAR with a `#!/usr/bin/env php` shebang
        // that fails when no system php is on PATH. Drive it via the bundled
        // PHP CLI so the scaffolder works on a stock macOS install.
        let php = find_bundled_php().ok_or_else(|| {
            ForgeError::Other(
                "PHP is required to run composer. Install a PHP version from the wizard.".into(),
            )
        })?;
        (php, vec![composer_path.to_string_lossy().to_string()])
    } else {
        (composer_path, Vec::new())
    };

    let mut cmd = Command::new(&program);
    for arg in &prefix_args {
        cmd.arg(arg);
    }
    let mut child = cmd
        .args([
            "create-project",
            "laravel/laravel",
            &path_str,
            "--prefer-dist",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ForgeError::Other(format!("failed to spawn composer: {e}")))?;

    let deadline = Instant::now() + Duration::from_secs(120);

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                // Collect stderr for the error message.
                let stderr = child
                    .stderr
                    .take()
                    .and_then(|mut r| {
                        use std::io::Read;
                        let mut buf = String::new();
                        r.read_to_string(&mut buf).ok()?;
                        Some(buf)
                    })
                    .unwrap_or_default();
                let trimmed = stderr.trim().to_string();
                rollback(path, outcome);
                return Err(ForgeError::Other(format!("composer failed: {trimmed}")));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    rollback(path, outcome);
                    return Err(ForgeError::Other("composer timed out after 120 s".into()));
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => {
                let _ = child.kill();
                rollback(path, outcome);
                return Err(ForgeError::Other(format!("composer wait error: {e}")));
            }
        }
    }
}

/// Run `npx create-next-app@latest <path> --typescript --tailwind --eslint --app --src-dir=false --import-alias="@/*" --use-npm`
/// with a 180 s hard timeout. Requires the node bundle. Surfaces trimmed
/// stderr on failure and rolls back any folder Forge created.
fn run_npx_create_next_app(path: &Path, outcome: &ScaffoldOutcome) -> ForgeResult<()> {
    let npx = require_node_bin("npx")?;
    let path_str = path.to_string_lossy().to_string();

    let mut cmd = Command::new(npx);
    cmd.env("PATH", node_path_env());
    cmd.args([
        "create-next-app@latest",
        &path_str,
        "--typescript",
        "--tailwind",
        "--eslint",
        "--app",
        "--src-dir=false",
        "--import-alias=@/*",
        "--use-npm",
    ]);
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ForgeError::Other(format!("failed to spawn npx create-next-app: {e}")))?;

    run_with_timeout_and_rollback("create-next-app", child, path, outcome, 180)
}

/// Run `npm create vite@latest <path> -- --template react-ts` with a 180 s
/// hard timeout. Requires the node bundle.
fn run_npm_create_vite(path: &Path, outcome: &ScaffoldOutcome) -> ForgeResult<()> {
    let npm = require_node_bin("npm")?;
    let path_str = path.to_string_lossy().to_string();

    let mut cmd = Command::new(npm);
    cmd.env("PATH", node_path_env());
    cmd.args([
        "create",
        "vite@latest",
        &path_str,
        "--",
        "--template",
        "react-ts",
    ]);
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ForgeError::Other(format!("failed to spawn npm create vite: {e}")))?;

    run_with_timeout_and_rollback("create-vite", child, path, outcome, 180)
}

/// Wait for `child` to exit, with a hard timeout. Surfaces trimmed stderr on
/// failure, kills on timeout, and rolls back any folder Forge created.
fn run_with_timeout_and_rollback(
    label: &str,
    mut child: std::process::Child,
    path: &Path,
    outcome: &ScaffoldOutcome,
    timeout_seconds: u64,
) -> ForgeResult<()> {
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let stderr = child
                    .stderr
                    .take()
                    .and_then(|mut r| {
                        use std::io::Read;
                        let mut buf = String::new();
                        r.read_to_string(&mut buf).ok()?;
                        Some(buf)
                    })
                    .unwrap_or_default();
                let trimmed = stderr.trim().to_string();
                rollback(path, outcome);
                return Err(ForgeError::Other(format!("{label} failed: {trimmed}")));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    rollback(path, outcome);
                    return Err(ForgeError::Other(format!(
                        "{label} timed out after {timeout_seconds} s"
                    )));
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => {
                let _ = child.kill();
                rollback(path, outcome);
                return Err(ForgeError::Other(format!("{label} wait error: {e}")));
            }
        }
    }
}

/// Require the node bundle to be installed and return the absolute path to
/// the requested binary (`npm` or `npx`) from the bundle.
fn require_node_bin(bin: &str) -> ForgeResult<PathBuf> {
    let install_dir = crate::domain::node::install_dir().ok_or_else(|| {
        ForgeError::Other(
            "node bundle not installed — install it first via the Add Site dialog".into(),
        )
    })?;
    let path = install_dir.join("bin").join(bin);
    if !path.is_file() {
        return Err(ForgeError::Other(format!("node bundle missing bin/{bin}")));
    }
    Ok(path)
}

/// Build a PATH environment value that prepends the bundled node bin/ so
/// `npx`/`npm` resolve to the bundled versions.
fn node_path_env() -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(install) = crate::domain::node::install_dir() {
        parts.push(install.join("bin").to_string_lossy().to_string());
    }
    let system_path = std::env::var("PATH").unwrap_or_default();
    for part in system_path.split(':').filter(|p| !p.is_empty()) {
        parts.push(part.to_string());
    }
    parts.join(":")
}

/// Locate the `composer` binary using the platform detection helper.
fn find_composer() -> Option<PathBuf> {
    crate::platform::macos::detect_composer().map(|b| b.binary)
}

/// Locate a PHP CLI to drive the composer PHAR. Falls back through the
/// same bundle-first resolution `detect_binary` uses.
fn find_bundled_php() -> Option<PathBuf> {
    crate::platform::macos::detect_binary("php", &["--version"]).map(|b| b.binary)
}

/// Heuristic: a PHAR begins with `#!/usr/bin/env php` (or another php
/// shebang) and isn't a Mach-O. We look at the first line — if it
/// references php, treat it as a script that needs a php interpreter.
fn is_phar(path: &Path) -> bool {
    use std::io::{BufRead, BufReader};
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return false;
    }
    first.starts_with("#!") && first.contains("php")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "forge-scaffold-{}-{}",
            label,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn plain_php_writes_index_php() {
        let dir = tmp_dir("plain-php");
        std::fs::create_dir_all(&dir).unwrap();

        let outcome = scaffold(&ProjectTemplate::PlainPhp, &dir).unwrap();
        assert!(!outcome.created_root);

        let content = std::fs::read_to_string(dir.join("index.php")).unwrap();
        assert_eq!(content, PLAIN_PHP_TEMPLATE);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn static_writes_index_html() {
        let dir = tmp_dir("static");
        std::fs::create_dir_all(&dir).unwrap();

        let outcome = scaffold(&ProjectTemplate::Static, &dir).unwrap();
        assert!(!outcome.created_root);

        let content = std::fs::read_to_string(dir.join("index.html")).unwrap();
        assert_eq!(content, STATIC_TEMPLATE);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn none_makes_no_filesystem_changes() {
        let dir = tmp_dir("none");
        // Do NOT create the directory — None should not touch the filesystem.
        let outcome = scaffold(&ProjectTemplate::None, &dir).unwrap();
        assert!(!outcome.created_root);
        assert!(!dir.exists(), "None template must not create any folder");
    }

    #[test]
    fn rejects_non_empty_folder() {
        let dir = tmp_dir("nonempty");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("existing.txt"), "data").unwrap();

        let result = scaffold(&ProjectTemplate::PlainPhp, &dir);
        assert!(result.is_err(), "should reject non-empty folder");
        // The existing file must still be there.
        assert!(dir.join("existing.txt").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn creates_folder_when_missing_and_records_created_root() {
        let dir = tmp_dir("missing");
        assert!(!dir.exists());

        let outcome = scaffold(&ProjectTemplate::PlainPhp, &dir).unwrap();
        assert!(outcome.created_root, "should record created_root = true");
        assert!(dir.join("index.php").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn existing_empty_folder_records_created_root_false() {
        let dir = tmp_dir("empty");
        std::fs::create_dir_all(&dir).unwrap();

        let outcome = scaffold(&ProjectTemplate::PlainPhp, &dir).unwrap();
        assert!(!outcome.created_root, "should record created_root = false");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rollback_removes_created_folder_and_is_noop_when_not_created() {
        // Case 1: created_root = true → folder should be removed.
        let dir = tmp_dir("rollback-created");
        std::fs::create_dir_all(&dir).unwrap();
        let outcome_created = ScaffoldOutcome { created_root: true };
        rollback(&dir, &outcome_created);
        assert!(!dir.exists(), "rollback should remove the folder");

        // Case 2: created_root = false → folder should remain.
        let dir2 = tmp_dir("rollback-existing");
        std::fs::create_dir_all(&dir2).unwrap();
        let outcome_existing = ScaffoldOutcome {
            created_root: false,
        };
        rollback(&dir2, &outcome_existing);
        assert!(
            dir2.exists(),
            "rollback should not remove pre-existing folder"
        );

        std::fs::remove_dir_all(&dir2).ok();
    }

    #[test]
    fn project_template_serde_camel_case() {
        let next = serde_json::from_str::<ProjectTemplate>("\"next\"").unwrap();
        assert_eq!(next, ProjectTemplate::Next);
        let vite = serde_json::from_str::<ProjectTemplate>("\"vite\"").unwrap();
        assert_eq!(vite, ProjectTemplate::Vite);
        let serialized = serde_json::to_string(&ProjectTemplate::Next).unwrap();
        assert_eq!(serialized, "\"next\"");
    }

    #[test]
    fn next_scaffold_requires_node_bundle() {
        if crate::domain::node::install_dir().is_some() {
            eprintln!("skipping: node bundle is installed locally");
            return;
        }
        let dir = tmp_dir("next-missing-node");
        let result = scaffold(&ProjectTemplate::Next, &dir);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("node bundle not installed"),
            "expected 'node bundle not installed' in error, got: {msg}"
        );
        assert!(
            !dir.exists(),
            "no folder should be created on gating failure"
        );
    }

    #[test]
    fn vite_scaffold_requires_node_bundle() {
        if crate::domain::node::install_dir().is_some() {
            eprintln!("skipping: node bundle is installed locally");
            return;
        }
        let dir = tmp_dir("vite-missing-node");
        let result = scaffold(&ProjectTemplate::Vite, &dir);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("node bundle not installed"),
            "expected 'node bundle not installed' in error, got: {msg}"
        );
        assert!(
            !dir.exists(),
            "no folder should be created on gating failure"
        );
    }
}
