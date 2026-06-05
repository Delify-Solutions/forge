CREATE TABLE IF NOT EXISTS php_settings (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    php_line      TEXT    NOT NULL,
    directive_key TEXT    NOT NULL,
    value         TEXT    NOT NULL,
    created_at    TEXT    NOT NULL DEFAULT (datetime('now'))
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_php_settings_line_key ON php_settings(php_line, directive_key);
