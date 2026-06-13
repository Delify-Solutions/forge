-- V0.4 Node.js runtime: per-site dev-server supervision.
-- node_port is allocated only when web_server = 'node' (NULL otherwise).
-- node_command defaults to 'npm run dev' for node sites and is ignored
-- for any other web_server.
ALTER TABLE sites ADD COLUMN node_port INTEGER;
ALTER TABLE sites ADD COLUMN node_command TEXT;
