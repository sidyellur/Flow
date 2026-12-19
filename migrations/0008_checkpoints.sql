-- A checkpoint describes the client snapshot saved as one server revision.
-- Keep its origin even when that workspace or credential is removed. The
-- authenticated author is immutable on revisions. A client-provided local
-- ID is descriptive only and can recur in different workspaces.
CREATE TABLE checkpoints (
    repo text NOT NULL,
    revision text NOT NULL,
    local_id text NOT NULL CHECK (local_id ~ '^[0-9a-f]{64}$'),
    workspace text NOT NULL,
    owner_name text,
    task text NOT NULL CHECK (octet_length(task) BETWEEN 1 AND 256),
    base text NOT NULL,
    PRIMARY KEY (repo, revision),
    FOREIGN KEY (repo, revision) REFERENCES revisions(repo, id),
    FOREIGN KEY (repo, base) REFERENCES revisions(repo, id)
);
CREATE INDEX checkpoints_local_id ON checkpoints(repo, local_id);
