# V1 design decisions

| Choice | Why | Cost and reconsideration point |
| --- | --- | --- |
| Server-authoritative revisions and workspace heads | Online workers can save without cloning or pushing. | No offline saves. Production operation depends on backups and server availability. |
| One Rust service, PostgreSQL transactions, filesystem blobs | Independent local deployment with atomic metadata and durable immutable bytes. | Two stores to recover together. Consider object storage when serving from several hosts. |
| First-parent patches plus derived, shared directory nodes | Avoid a full repository copy on save. Rebuild directory data from the history. | Fanout matters. Measure flat directories before choosing a sharded tree. |
| Queue updates by destination and validate before publication | Avoid a storm of stale retries when many agents submit together. | Compare queueing cost with optimistic integration if large changes hold the row too long. |
| Conservative line-based merge and explicit policy | Repeatable outcomes and no execution of repository code in the service. | Logical conflicts still require review or an external test runner. |
| HTTP and JSON, separate binary endpoints | CLI and agents can share semantics without mandatory bindings. | Per-request overhead matters on cold import. Consider bounded batch upload and download. |
