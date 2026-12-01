//! Mapper from Apache Gravitino `JsonUtils` type representations to canonical `karst_semantics::DataType`.

use karst_semantics::{parse_data_type, DataType, TimestampTz};

use crate::json::JsonValue;

/// Map a Gravitino column `type` JSON node (primitive string or complex object)
/// into a canonical `DataType`.
pub fn parse_gravitino_type(val: &JsonValue) -> Result<DataType, String> {
    match val {
        JsonValue::String(raw) => parse_primitive_string(raw),
        JsonValue::Object(map) => {
            let kind = map
                .get("type")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "Gravitino complex type missing `type` field".to_string())?;
            match kind.to_ascii_lowercase().as_str() {
                "list" => {
                    let elem = map
                        .get("elementType")
                        .ok_or_else(|| "Gravitino list type missing `elementType`".to_string())?;
                    Ok(DataType::Array(Box::new(parse_gravitino_type(elem)?)))
                }
                "map" => {
                    let k = map
                        .get("keyType")
                        .ok_or_else(|| "Gravitino map type missing `keyType`".to_string())?;
                    let v = map
                        .get("valueType")
                        .ok_or_else(|| "Gravitino map type missing `valueType`".to_string())?;
                    Ok(DataType::Map(
                        Box::new(parse_gravitino_type(k)?),
                        Box::new(parse_gravitino_type(v)?),
                    ))
                }
                "struct" => {
                    let fields_arr =
                        map.get("fields")
                            .and_then(JsonValue::as_array)
                            .ok_or_else(|| {
                                "Gravitino struct type missing `fields` array".to_string()
                            })?;
                    let mut fields = Vec::with_capacity(fields_arr.len());
                    for field in fields_arr {
                        let name = field
                            .get("name")
                            .and_then(JsonValue::as_str)
                            .ok_or_else(|| "Gravitino struct field missing `name`".to_string())?;
                        let f_ty = field
                            .get("type")
                            .ok_or_else(|| "Gravitino struct field missing `type`".to_string())?;
                        fields.push((name.to_string(), parse_gravitino_type(f_ty)?));
                    }
                    Ok(DataType::Struct(fields))
                }
                other => Err(format!("unsupported Gravitino complex type `{other}`")),
            }
        }
        _ => Err("Gravitino column `type` must be a JSON string or object".to_string()),
    }
}

fn parse_primitive_string(raw: &str) -> Result<DataType, String> {
    let lower = raw.trim().to_ascii_lowercase();
    let lower_no_unsigned = lower.strip_suffix(" unsigned").unwrap_or(&lower).trim();

    if lower_no_unsigned == "timestamp" {
        return Ok(DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Ntz,
        });
    }
    if lower_no_unsigned == "timestamp_tz" || lower_no_unsigned == "timestamptz" {
        return Ok(DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Utc,
        });
    }
    if let Some(inner) = lower_no_unsigned
        .strip_prefix("timestamp_tz(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let prec = inner
            .trim()
            .parse::<u8>()
            .map_err(|_| format!("invalid timestamp_tz precision `{raw}`"))?;
        return Ok(DataType::Timestamp {
            precision: prec,
            tz: TimestampTz::Utc,
        });
    }
    if let Some(inner) = lower_no_unsigned
        .strip_prefix("timestamp(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let prec = inner
            .trim()
            .parse::<u8>()
            .map_err(|_| format!("invalid timestamp precision `{raw}`"))?;
        return Ok(DataType::Timestamp {
            precision: prec,
            tz: TimestampTz::Ntz,
        });
    }
    if lower_no_unsigned == "uuid" {
        return Ok(DataType::String);
    }
    if lower_no_unsigned.starts_with("fixed(") && lower_no_unsigned.ends_with(')') {
        return Ok(DataType::Binary);
    }

    parse_data_type(lower_no_unsigned)
        .ok_or_else(|| format!("unrecognized Gravitino primitive type `{raw}`"))
}
