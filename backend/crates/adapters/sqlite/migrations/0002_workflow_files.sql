CREATE TABLE workflow_files (
    workflow_id TEXT NOT NULL REFERENCES workflows(id) ON DELETE CASCADE,
    digest TEXT NOT NULL,
    size INTEGER NOT NULL CHECK (size >= 0),
    base64 TEXT NOT NULL,
    PRIMARY KEY (workflow_id, digest)
) STRICT;
