CREATE TABLE IF NOT EXISTS azra_lake.tenant_${TENANT_SLUG}.patients (
  patient_id VARCHAR(64) NOT NULL,
  first_name VARCHAR(128) NULL,
  last_name VARCHAR(128) NULL,
  updated_at DATETIMEV2(3) NOT NULL
)
PROPERTIES (
  "compression_codec" = "zstd",
  "write.parquet.bloom-filter-enabled.column.patient_id" = "true"
);
