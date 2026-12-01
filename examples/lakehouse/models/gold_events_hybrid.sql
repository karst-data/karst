-- Hot Doris OLAP + Cold Gravitino Iceberg tiered hybrid model
MODEL (
  name analytics.events,
  kind INCREMENTAL_BY_TIME_RANGE (
    time_column event_ts,
    batch_size 1 HOUR
  ),
  storage HYBRID_TIERED (
    watermark_column event_ts,
    write_mode HOT_FIRST,
    offload_after 1 DAY,
    retain_hot 30 DAYS,
    hot DORIS (
      key UNIQUE (event_ts, event_id),
      partition_by RANGE(event_ts) (),
      distributed_by HASH(event_id) BUCKETS AUTO,
      properties ('enable_unique_key_merge_on_write' = 'true')
    ),
    cold ICEBERG (
      catalog lakehouse,
      partition_by (days(event_ts), bucket(16, event_id)),
      sort_order (event_id),
      properties ('write-format' = 'parquet', 'format-version' = '2')
    )
  )
);

SELECT
  event_ts,
  event_id,
  user_id,
  event_name
FROM lakehouse.bronze.events_raw
WHERE event_ts >= @start_ts
  AND event_ts < @end_ts;
