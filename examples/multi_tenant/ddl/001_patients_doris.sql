CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.patients (
  patient_id VARCHAR(64) NOT NULL,
  mrn VARCHAR(64) NOT NULL,
  patient_status VARCHAR(32) NOT NULL,
  updated_at DATETIMEV2(3) NOT NULL
) ENGINE=OLAP
UNIQUE KEY(patient_id)
DISTRIBUTED BY HASH(patient_id) BUCKETS ${TENANT_BUCKETS}
PROPERTIES (
  "function_column.sequence_col" = "updated_at",
  "replication_num" = "3"
);
