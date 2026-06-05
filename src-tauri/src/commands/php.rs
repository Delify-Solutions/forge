// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Tauri commands for PHP configuration management.
// Exposes php_config, set_php_directive, and reset_php_directives to the
// frontend. All persist to SQLite and re-render the FPM config via
// php::apply_settings.

use tauri::State;

use crate::domain::php::{
    self, directive_catalog, DirectiveRenderClass, PhpConfig, PhpDirective, PhpLineConfig,
    RenderClass,
};
use crate::error::ForgeResult;
use crate::AppState;

/// Return configuration for all installed PHP lines: extensions + effective
/// directive values with their Forge defaults and render classes.
#[tauri::command]
pub async fn php_config(state: State<'_, AppState>) -> ForgeResult<PhpConfig> {
    let lines = php::installed_lines();
    let mut line_configs = Vec::new();
    for line in &lines {
        let effective = php::effective_settings(&state.pool, line).await?;
        let extensions = php::list_extensions(line);
        let catalog = directive_catalog();
        let directives: Vec<PhpDirective> = catalog
            .iter()
            .map(|entry| PhpDirective {
                key: entry.key.to_string(),
                value: effective
                    .get(entry.key)
                    .cloned()
                    .unwrap_or_else(|| entry.default.to_string()),
                default: entry.default.to_string(),
                render_class: match entry.render_class {
                    RenderClass::Value => DirectiveRenderClass::Value,
                    RenderClass::AdminValue => DirectiveRenderClass::AdminValue,
                },
            })
            .collect();
        line_configs.push(PhpLineConfig {
            line: line.clone(),
            extensions,
            directives,
        });
    }
    Ok(PhpConfig {
        lines: line_configs,
    })
}

/// Validate, persist, and apply a single directive override for one PHP line.
/// If PHP-FPM is running, it is restarted so the change takes effect.
#[tauri::command]
pub async fn set_php_directive(
    state: State<'_, AppState>,
    line: String,
    key: String,
    value: String,
) -> ForgeResult<()> {
    php::set_directive(&state.pool, &line, &key, &value).await?;
    php::apply_settings(&state.pool, &state.supervisor).await
}

/// Remove all stored overrides for one PHP line and re-apply defaults.
/// If PHP-FPM is running, it is restarted so the change takes effect.
#[tauri::command]
pub async fn reset_php_directives(state: State<'_, AppState>, line: String) -> ForgeResult<()> {
    php::reset_line(&state.pool, &line).await?;
    php::apply_settings(&state.pool, &state.supervisor).await
}
