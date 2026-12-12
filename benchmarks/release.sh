#!/usr/bin/env bash
set -euo pipefail
uname -sm
rustc -vV
cargo build --release --locked
result=$(target/release/pg-bulkload-rust --dry-run --schema public --table notes \
    --column id --column note --header examples/data.csv)
echo "$result"
[[ "$result" == 'read=4 accepted=4 rejected=0 committed=0' ]]
