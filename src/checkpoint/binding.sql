-- Both relations must already be locked. Avoid volatile planner statistics.
SELECT c.oid,
       jsonb_build_array(
           (SELECT system_identifier FROM pg_control_system()),
           current_database(), (SELECT oid FROM pg_database WHERE datname = current_database()),
           current_user, current_setting('DateStyle'), current_setting('TimeZone'),
           current_setting('IntervalStyle'), current_setting('server_version_num'),
           c.oid, c.relfilenode, c.relnamespace, c.relname,
           (SELECT jsonb_agg(to_jsonb(a) ORDER BY attnum)
              FROM pg_attribute a WHERE attrelid=c.oid AND attnum>0),
           (SELECT jsonb_agg(to_jsonb(i) ORDER BY indexrelid)
              FROM pg_index i WHERE indrelid=c.oid),
           (SELECT jsonb_agg(to_jsonb(k) ORDER BY oid)
              FROM pg_constraint k WHERE conrelid=c.oid),
           (SELECT jsonb_agg(to_jsonb(d) ORDER BY adnum)
              FROM pg_attrdef d WHERE adrelid=c.oid)
       )::text
FROM pg_class c
WHERE c.oid=$1::text::regclass AND relkind='r' AND relpersistence='p'
  AND NOT (relispartition OR relrowsecurity OR relhasrules)
  AND NOT EXISTS (SELECT FROM pg_inherits WHERE c.oid IN (inhrelid, inhparent))
  AND NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid=c.oid AND NOT tgisinternal)
  AND current_setting('fsync')='on'
