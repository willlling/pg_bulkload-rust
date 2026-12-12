#!/usr/bin/env bash
# Run only from postgres.sh against its disposable socket.
set -euo pipefail
export PGHOST="${1:?missing test socket directory}" PGPORT=55432 PGDATABASE=postgres PGUSER=loader
unset PGSERVICE PGHOSTADDR PGOPTIONS PGDATESTYLE PGTZ
cargo build --locked
bin="${CARGO_TARGET_DIR:-target}/debug/pg-bulkload-rust"
load() {
    "$bin" --schema public --table dates --column d --column note "$@"
}
sql() {
    psql -XqAt -v ON_ERROR_STOP=1 "$@"
}
expect() {
    local actual
    actual=$(sql -c "$1")
    if [[ $actual != "$2" ]]; then
        echo "Expected $2, got $actual for $1" >&2
        exit 1
    fi
}

for bad in "ymdx" "MDY" "ymd --date-order ymd"; do
    read -ra invalid <<<"$bad"
    if PGHOST=invalid load --date-order "${invalid[@]}" </dev/null 2>"$PGHOST/error"; then exit 1; fi
    grep -Fq -- '--date-order' "$PGHOST/error"
done
PGHOST=invalid load --dry-run <<<"not-a-date,hello"

sql <<'SQL'
CREATE ROLE us_dates LOGIN;
CREATE ROLE eu_dates LOGIN;
ALTER ROLE us_dates SET DateStyle = 'SQL, MDY';
ALTER ROLE eu_dates SET DateStyle = 'SQL, DMY';
CREATE TABLE public.dates(d date, note text,
    style text DEFAULT current_setting('DateStyle'),
    zone text DEFAULT current_setting('TimeZone'));
GRANT INSERT, SELECT, DELETE ON public.dates TO us_dates, eu_dates;
SQL
for PGUSER in us_dates eu_dates; do
    if [[ $PGUSER == us_dates ]]; then inherited=MDY; else inherited=DMY; fi
    for mode in default ymd mdy dmy server; do
        set -- --date-order "$mode"
        case $mode in
            default) set --; order=YMD ;;
            ymd) order=YMD ;;
            mdy) order=MDY ;;
            dmy) order=DMY ;;
            server) order=$inherited ;;
        esac
        echo "$PGUSER date order $mode"
        case $order in
            YMD) short=2001-02-03; long='' ;;
            MDY) short=2003-01-02; long=2025-01-02 ;;
            DMY) short=2003-02-01; long=2025-02-01 ;;
        esac
        sql -c 'DELETE FROM public.dates'
        load "$@" <<'CSV'
2024-02-29,01/02/2025 12:34:56
01/02/03,not a date
CSV
        expect "SELECT to_char(d,'YYYY-MM-DD'), note, style, zone=current_setting('TimeZone') FROM public.dates ORDER BY d" \
            "$short|not a date|SQL, $order|t"$'\n'"2024-02-29|01/02/2025 12:34:56|SQL, $order|t"
        if [[ -n $long ]]; then
            load "$@" <<<"01/02/2025,long"
            expect "SELECT to_char(d,'YYYY-MM-DD') FROM public.dates WHERE note='long'" "$long"
            bad_date=2025-02-30
        else
            bad_date=01/02/2025
        fi
        sql -c 'DELETE FROM public.dates'
        input="$PGHOST/rows"
        awk 'BEGIN {for(i=1;i<=4096;i++) print "01/02/03,first"}' >"$input"
        printf '%s,bad\n01/02/03,last\n' "$bad_date" >>"$input"
        if load "$@" <"$input" 2>"$PGHOST/error"; then exit 1; fi
        grep -q 22008 "$PGHOST/error"
        expect 'SELECT count(*) FROM public.dates' 0
        log="$PGHOST/$PGUSER-$mode.jsonl"
        load "$@" --max-errors 1 --rejects "$log" <"$input"
        grep -q 22008 "$log"
        expect "SELECT count(*),bool_and(d=DATE '$short'),count(*) FILTER (WHERE note='last') FROM public.dates" '4097|t|1'
        expect 'SHOW DateStyle' "SQL, $inherited"
    done
done
