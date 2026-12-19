-- Authoritative history. Directory indexes can be regenerated from these patches.
CREATE TABLE repositories (
    repo text PRIMARY KEY,
    created_at timestamptz NOT NULL DEFAULT now(),
    default_branch text NOT NULL DEFAULT 'main',
    review boolean NOT NULL DEFAULT false,
    blocked_paths text[] NOT NULL DEFAULT '{}'
);

CREATE TABLE members (
    repo text REFERENCES repositories,
    name text NOT NULL,
    role text NOT NULL CHECK (role IN ('reader','writer','admin')),
    token_hash bytea,
    PRIMARY KEY (repo, name),
    UNIQUE (repo, token_hash)
);

CREATE TABLE blobs (
    repo text REFERENCES repositories,
    hash text NOT NULL,
    size bigint NOT NULL,
    compressed_size bigint NOT NULL,
    PRIMARY KEY (repo, hash)
);

CREATE TABLE revisions (
    repo text REFERENCES repositories,
    id text NOT NULL,
    seq bigint GENERATED ALWAYS AS IDENTITY,
    first_parent text,
    second_parent text,
    author text NOT NULL,
    author_type text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    message text NOT NULL,
    patch jsonb NOT NULL,
    root text NOT NULL,
    PRIMARY KEY (repo, id),
    FOREIGN KEY (repo, first_parent) REFERENCES revisions,
    FOREIGN KEY (repo, second_parent) REFERENCES revisions,
    CHECK (first_parent IS NOT NULL OR second_parent IS NULL)
);
CREATE INDEX revision_order ON revisions(repo, seq);

CREATE TABLE branches (
    repo text NOT NULL,
    name text NOT NULL,
    head text NOT NULL,
    PRIMARY KEY (repo, name),
    FOREIGN KEY (repo, head) REFERENCES revisions
);
CREATE TABLE workspaces (
    repo text NOT NULL,
    name text NOT NULL,
    owner_name text NOT NULL,
    branch text NOT NULL,
    base text NOT NULL,
    head text NOT NULL,
    paths text[] NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (repo, name),
    FOREIGN KEY (repo, branch) REFERENCES branches,
    FOREIGN KEY (repo, base) REFERENCES revisions,
    FOREIGN KEY (repo, head) REFERENCES revisions
);
CREATE TABLE receipts (
    repo text REFERENCES repositories,
    actor text NOT NULL,
    request_key text NOT NULL,
    fingerprint bytea NOT NULL,
    response jsonb,
    PRIMARY KEY (repo, actor, request_key)
);
CREATE TABLE reviews (
    repo text NOT NULL,
    candidate text NOT NULL,
    target text NOT NULL,
    expected text NOT NULL,
    requester text NOT NULL,
    approved_by text,
    PRIMARY KEY (repo, candidate),
    FOREIGN KEY (repo, target) REFERENCES branches,
    FOREIGN KEY (repo, candidate) REFERENCES revisions,
    FOREIGN KEY (repo, expected) REFERENCES revisions
);
