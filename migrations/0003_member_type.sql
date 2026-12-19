-- Existing scoped credentials were recorded as agents. Never silently
-- promote an automation token to a human reviewer on upgrade.
ALTER TABLE members ADD COLUMN actor_type text NOT NULL DEFAULT 'agent'
    CHECK (actor_type IN ('human', 'agent'));
