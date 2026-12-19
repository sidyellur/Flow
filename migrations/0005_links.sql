-- Derived from each revision's first-parent patch. A missing row represents
-- the empty graph, including every pre-0.5 tree. No full checkout scans.
CREATE TABLE flow_link_roots (
    repo text REFERENCES repositories,
    root text NOT NULL,
    targets jsonb NOT NULL,
    PRIMARY KEY (repo, root)
);
