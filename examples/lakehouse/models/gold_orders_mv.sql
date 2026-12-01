-- Doris 4.x Async Materialized View sitting over Gravitino Iceberg
MODEL (
  name internal.gold.orders_daily_mv,
  kind MATERIALIZED_VIEW (
    refresh MANUAL,
    partition_by (order_date)
  ),
  storage DORIS (
    distributed_by HASH(customer_id) BUCKETS AUTO,
    indexes (INDEX idx_status (status) USING INVERTED)
  )
);

SELECT /*+ SET_VAR(exec_mem_limit = '4G') */
  DATE_TRUNC(order_ts, 'day') AS order_date,
  customer_id,
  'confirmed' AS status,
  COUNT(*) AS order_count,
  SUM(avg_item_price) AS total_avg_price
FROM lakehouse.silver.orders
GROUP BY DATE_TRUNC(order_ts, 'day'), customer_id;
