-- A controller credential is an MCP identity with a different role. Worker rows keep the
-- default, so every token minted before this migration still resolves only as a worker.
ALTER TABLE mcp_identities ADD COLUMN role TEXT NOT NULL DEFAULT 'agent';
-- The controller's action cap, held by the daemon so a bridge restart does not reset it.
ALTER TABLE mcp_identities ADD COLUMN max_actions INTEGER;
-- 1 for a headless standing run: no human is watching, so destructive actions are refused
-- rather than held for an approval nobody will see.
ALTER TABLE mcp_identities ADD COLUMN unattended INTEGER NOT NULL DEFAULT 0;
