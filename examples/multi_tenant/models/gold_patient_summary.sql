MODEL (
  name internal.tenant_${TENANT_SLUG}.gold_patient_summary,
  kind VIEW,
  grain (patient_status)
);

SELECT
  s.patient_status,
  COUNT(s.patient_id) AS patient_count,
  MAX(l.updated_at) AS latest_updated_at
FROM internal.tenant_${TENANT_SLUG}.silver_patients AS s
INNER JOIN azra_lake.tenant_${TENANT_SLUG}.patients AS l ON s.patient_id = l.patient_id
GROUP BY s.patient_status;
