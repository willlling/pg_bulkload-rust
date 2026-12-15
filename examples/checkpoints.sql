-- Install once as a trusted owner in the target database.
CREATE SCHEMA bulkload;
REVOKE ALL ON SCHEMA bulkload FROM PUBLIC;
CREATE TABLE bulkload.jobs (
    job uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    target oid NOT NULL UNIQUE,
    binding bytea NOT NULL CHECK (octet_length(binding) = 32),
    committed bigint NOT NULL DEFAULT 0 CHECK (committed >= 0),
    complete boolean NOT NULL DEFAULT false
);
