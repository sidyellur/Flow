-- Derived tree index. Changesets are authoritative and can rebuild this table.
-- The empty directory has root "" and requires no row.
CREATE TABLE flow_trees (
    repo TEXT NOT NULL,
    hash TEXT NOT NULL,
    entries JSONB NOT NULL,
    PRIMARY KEY (repo, hash)
);
