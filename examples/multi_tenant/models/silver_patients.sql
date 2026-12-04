MODEL (
  name internal.tenant_${TENANT_SLUG}.silver_patients,
  kind FULL,
  storage DORIS (key UNIQUE (patient_id), distributed_by HASH(patient_id) BUCKETS ${TENANT_BUCKETS}),
  grain (patient_id),
  audits (not_null(patient_id))
);

SELECT
  p.patient_id,
  p.mrn,
  p.patient_status,
  p.updated_at
FROM internal.tenant_${TENANT_SLUG}.patients AS p;
