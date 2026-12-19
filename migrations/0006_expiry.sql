-- Only delegated credentials have a deadline. A service account provisioned
-- directly by an administrator keeps its previous rotation policy.
ALTER TABLE members ADD COLUMN expires_at timestamptz;
UPDATE members SET expires_at = statement_timestamp() + interval '24 hours'
    WHERE owner_name IS NOT NULL;
ALTER TABLE members ADD CONSTRAINT delegation_expiry
    CHECK ((owner_name IS NULL) = (expires_at IS NULL));

CREATE OR REPLACE VIEW member_access AS
SELECT m.repo, m.name, m.actor_type, m.token_hash, m.owner_name,
       CASE WHEN h.role = 'reader' THEN 'reader' ELSE m.role END AS role,
       m.token_hash IS NOT NULL AND (m.expires_at IS NULL OR m.expires_at > statement_timestamp())
           AND (m.owner_name IS NULL OR m.owner_name = 'admin'
                OR h.token_hash IS NOT NULL) AS active,
       m.expires_at
FROM members m LEFT JOIN members h
    ON h.repo = m.repo AND h.name = m.owner_name AND h.actor_type = 'human';
