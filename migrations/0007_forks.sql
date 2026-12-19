-- Only a workspace created at its own branch tip can prove that the
-- branch still descends from its base. Old workspaces use the full walk.
ALTER TABLE workspaces ADD COLUMN base_was_tip boolean NOT NULL DEFAULT false;

-- Check whether a submitted revision has any children without walking the
-- branch history. Both parent positions matter, including past merges.
CREATE INDEX revision_first_parent ON revisions(repo, first_parent)
    WHERE first_parent IS NOT NULL;
CREATE INDEX revision_second_parent ON revisions(repo, second_parent)
    WHERE second_parent IS NOT NULL;
