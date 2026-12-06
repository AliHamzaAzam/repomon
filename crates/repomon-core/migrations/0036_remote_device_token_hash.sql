-- Keep only a SHA-256 of each paired device's bridge token, the way mcp_identities stores its
-- tokens. Existing rows are converted in place: the stored plaintext is hashed and then dropped
-- with the old table, so an already paired device keeps connecting with the token it holds.
-- `repomon_sha256_hex` is registered on the connection by the migration runner and returns the
-- lowercase hex SHA-256 of its UTF-8 argument.
CREATE TABLE remote_devices_hashed (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL UNIQUE,
  token_hash TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL DEFAULT 'full',
  created_at TEXT NOT NULL,
  last_seen_at TEXT
);

-- Explicit IDs advance sqlite_sequence for the new table.
INSERT INTO remote_devices_hashed (id, name, token_hash, role, created_at, last_seen_at)
SELECT id, name, repomon_sha256_hex(token), role, created_at, last_seen_at FROM remote_devices;

DROP TABLE remote_devices;
ALTER TABLE remote_devices_hashed RENAME TO remote_devices;
