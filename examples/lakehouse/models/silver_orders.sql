-- Gravitino-managed Iceberg silver model written by Apache Doris 4.x
MODEL (
  name lakehouse.silver.orders,
  kind INCREMENTAL_BY_TIME_RANGE (
    time_column order_ts,
    batch_size 1 DAY,
    lookback 2
  ),
  storage ICEBERG (
    partition_by (days(order_ts), bucket(16, customer_id)),
    properties (
      'write-format' = 'parquet',
      'format-version' = '2'
    )
  ),
  grain (order_id),
  audits (not_null(order_id), unique_values(order_id)),
  session (exec_mem_limit = '8G', compute_group = 'etl_cg')
);

WITH deduped AS (
  SELECT /*+ SET_VAR(parallel_pipeline_task_num = 8) */
    order_id,
    customer_id,
    order_ts,
    net_revenue,
    item_count
  FROM lakehouse.bronze.orders_raw
  WHERE order_ts >= @start_ts
    AND order_ts < @end_ts
)
SELECT
  order_id,
  customer_id,
  order_ts,
  @safe_div(net_revenue, item_count) AS avg_item_price
FROM deduped;
