-- Before ANALYZE sees a newly provisioned repository, the planner can
-- estimate a single member and choose nested scans of the whole team per
-- workspace. Each relationship below has a unique (repo, name) key.
-- LATERAL with LIMIT 1 keeps those lookups scoped to the exact identity.
CREATE OR REPLACE VIEW member_access AS
SELECT m.repo, m.name, m.actor_type, m.token_hash, m.owner_name,
       CASE WHEN h.role = 'reader' THEN 'reader' ELSE m.role END AS role,
       m.token_hash IS NOT NULL AND (m.expires_at IS NULL OR m.expires_at > statement_timestamp())
           AND (m.owner_name IS NULL OR m.owner_name = 'admin'
                OR h.token_hash IS NOT NULL) AS active,
       m.expires_at
FROM members m
LEFT JOIN LATERAL (
    SELECT role, token_hash FROM members
    WHERE repo = m.repo AND name = m.owner_name AND actor_type = 'human'
    LIMIT 1
) h ON true;

CREATE OR REPLACE VIEW live_activity AS
SELECT a.repo, a.workspace, a.task, a.paths, a.expires_at, a.exact_paths, a.parent_paths,
       w.owner_name AS actor, w.branch, w.base, w.head,
       CASE WHEN m.actor_type = 'agent' THEN m.owner_name ELSE w.owner_name END AS owner
FROM workspace_activity a
JOIN LATERAL (
    SELECT owner_name, branch, base, head FROM workspaces
    WHERE repo = a.repo AND name = a.workspace
    LIMIT 1
) w ON true
LEFT JOIN LATERAL (
    SELECT actor_type, owner_name, active, role FROM member_access
    WHERE repo = a.repo AND name = w.owner_name
    LIMIT 1
) m ON true
WHERE a.expires_at > statement_timestamp()
  AND (w.owner_name = 'admin' OR (m.active AND m.role <> 'reader'));
