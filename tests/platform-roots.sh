#!/usr/bin/env bash
set -euo pipefail

# Cargo can populate SSL_CERT_FILE and SSL_CERT_DIR after it starts. Clear
# them at exec of the test binary, leaving Cargo's own TLS settings intact.
cargo test --locked --release --bin pg-bulkload-rust \
    --config "target.'cfg(unix)'.runner = ['env', '-u', 'SSL_CERT_FILE', '-u', 'SSL_CERT_DIR']" \
    -- --ignored --exact connection::platform_roots
