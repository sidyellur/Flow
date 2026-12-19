-- The bootstrap human "admin" has no member row. Existing credentials and
-- administrator-provisioned service accounts have no delegated owner.
ALTER TABLE members ADD COLUMN owner_name text,
    ADD CONSTRAINT delegated_agent CHECK (owner_name IS NULL OR
        (actor_type = 'agent' AND role <> 'admin' AND owner_name <> name));
CREATE INDEX member_delegations ON members(repo, owner_name) WHERE owner_name IS NOT NULL;

-- Use the same effective permissions for authentication, listing and activity.
-- A missing owner fails closed. Only the bootstrap account is implicit.
CREATE VIEW member_access AS
SELECT m.repo, m.name, m.actor_type, m.token_hash, m.owner_name,
       CASE WHEN h.role = 'reader' THEN 'reader' ELSE m.role END AS role,
       m.token_hash IS NOT NULL AND (m.owner_name IS NULL OR m.owner_name = 'admin'
           OR h.token_hash IS NOT NULL) AS active
FROM members m LEFT JOIN members h
    ON h.repo = m.repo AND h.name = m.owner_name AND h.actor_type = 'human';

-- One replaceable heartbeat per workspace. The two lookup arrays are only
-- candidate filters. Exact paths and line ranges are checked on the server.
CREATE TABLE workspace_activity (
    repo text NOT NULL,
    workspace text NOT NULL,
    task text NOT NULL,
    paths jsonb NOT NULL,
    exact_paths bigint[] NOT NULL,
    parent_paths bigint[] NOT NULL,
    expires_at timestamptz NOT NULL,
    PRIMARY KEY (repo, workspace),
    FOREIGN KEY (repo, workspace) REFERENCES workspaces ON DELETE CASCADE
);
CREATE INDEX workspace_activity_lookup ON workspace_activity
    USING gin (exact_paths, parent_paths);

CREATE VIEW live_activity AS
SELECT a.repo, a.workspace, a.task, a.paths, a.expires_at, a.exact_paths, a.parent_paths,
       w.owner_name AS actor, w.branch, w.base, w.head,
       CASE WHEN m.actor_type = 'agent' THEN m.owner_name ELSE w.owner_name END AS owner
FROM workspace_activity a
JOIN workspaces w ON (w.repo, w.name) = (a.repo, a.workspace)
LEFT JOIN member_access m ON (m.repo, m.name) = (a.repo, w.owner_name)
WHERE a.expires_at > statement_timestamp()
  AND (w.owner_name = 'admin' OR (m.active AND m.role <> 'reader'));
