//! Canonical DataType system and Doris / Gravitino Iceberg type & drift guards.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampTz {
    Ntz,
    Utc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataType {
    Boolean,
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    LargeInt,
    Float,
    Double,
    Decimal { precision: u8, scale: u8 },
    String,
    VarChar(u32),
    Char(u32),
    Binary,
    Date,
    Timestamp { precision: u8, tz: TimestampTz },
    Uuid,
    Array(Box<DataType>),
    Map(Box<DataType>, Box<DataType>),
    Struct(Vec<(String, DataType)>),
    Json,
    Variant,
    Bitmap,
    Hll,
    QuantileState,
}

impl DataType {
    #[must_use]
    pub fn display_sql(&self) -> String {
        match self {
            Self::Boolean => "BOOLEAN".to_string(),
            Self::TinyInt => "TINYINT".to_string(),
            Self::SmallInt => "SMALLINT".to_string(),
            Self::Int => "INT".to_string(),
            Self::BigInt => "BIGINT".to_string(),
            Self::LargeInt => "LARGEINT".to_string(),
            Self::Float => "FLOAT".to_string(),
            Self::Double => "DOUBLE".to_string(),
            Self::Decimal { precision, scale } => format!("DECIMAL({precision}, {scale})"),
            Self::String => "STRING".to_string(),
            Self::VarChar(n) => format!("VARCHAR({n})"),
            Self::Char(n) => format!("CHAR({n})"),
            Self::Binary => "BINARY".to_string(),
            Self::Date => "DATE".to_string(),
            Self::Timestamp { precision, tz } => match (precision, tz) {
                (9, TimestampTz::Ntz) => "TIMESTAMP_NS".to_string(),
                (9, TimestampTz::Utc) => "TIMESTAMPTZ_NS".to_string(),
                (_, TimestampTz::Ntz) => format!("DATETIME({precision})"),
                (_, TimestampTz::Utc) => format!("TIMESTAMPTZ({precision})"),
            },
            Self::Uuid => "UUID".to_string(),
            Self::Array(inner) => format!("ARRAY<{}>", inner.display_sql()),
            Self::Map(k, v) => format!("MAP<{}, {}>", k.display_sql(), v.display_sql()),
            Self::Struct(fields) => {
                let inner: Vec<String> = fields
                    .iter()
                    .map(|(n, t)| format!("{n}:{}", t.display_sql()))
                    .collect();
                format!("STRUCT<{}>", inner.join(", "))
            }
            Self::Json => "JSON".to_string(),
            Self::Variant => "VARIANT".to_string(),
            Self::Bitmap => "BITMAP".to_string(),
            Self::Hll => "HLL".to_string(),
            Self::QuantileState => "QUANTILE_STATE".to_string(),
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_sql())
    }
}

/// Parse a SQL / Doris / Iceberg type string into a canonical `DataType`.
#[must_use]
pub fn parse_data_type(raw: &str) -> Option<DataType> {
    let trimmed = raw.trim();
    let upper = trimmed.to_ascii_uppercase();

    if let Some(inner) = upper.strip_suffix("[]") {
        return parse_data_type(inner).map(|t| DataType::Array(Box::new(t)));
    }
    if let Some(inner) = strip_delimited(&upper, "ARRAY<", ">") {
        return parse_data_type(inner).map(|t| DataType::Array(Box::new(t)));
    }
    if let Some(inner) = strip_delimited(&upper, "LIST<", ">") {
        return parse_data_type(inner).map(|t| DataType::Array(Box::new(t)));
    }
    if let Some(inner) = strip_delimited(&upper, "MAP<", ">") {
        let (k_raw, v_raw) = split_top_level_comma(inner)?;
        let k = parse_data_type(k_raw)?;
        let v = parse_data_type(v_raw)?;
        return Some(DataType::Map(Box::new(k), Box::new(v)));
    }
    if let Some(inner) = strip_delimited(&upper, "STRUCT<", ">") {
        let mut fields = Vec::new();
        for entry in split_all_top_level_commas(inner) {
            let (raw_name, raw_ty) = entry.split_once(':')?;
            let name = raw_name.trim().trim_matches('`').to_ascii_lowercase();
            if name.is_empty() {
                return None;
            }
            let ty = parse_data_type(raw_ty)?;
            fields.push((name, ty));
        }
        if fields.is_empty() {
            return None;
        }
        return Some(DataType::Struct(fields));
    }

    let (base, params) = match upper.find('(') {
        Some(idx) if upper.ends_with(')') => {
            (upper[..idx].trim(), Some(&upper[idx + 1..upper.len() - 1]))
        }
        _ => (upper.as_str(), None),
    };

    match base {
        "BOOLEAN" | "BOOL" => Some(DataType::Boolean),
        "TINYINT" | "BYTE" => Some(DataType::TinyInt),
        "SMALLINT" | "SHORT" | "SMALLSERIAL" => Some(DataType::SmallInt),
        "INT" | "INTEGER" | "SERIAL" => Some(DataType::Int),
        "BIGINT" | "LONG" | "BIGSERIAL" => Some(DataType::BigInt),
        "LARGEINT" => Some(DataType::LargeInt),
        "FLOAT" | "REAL" => Some(DataType::Float),
        "DOUBLE" | "DOUBLE PRECISION" => Some(DataType::Double),
        "DECIMAL" | "DECIMALV3" | "NUMERIC" => {
            let mut nums = params
                .unwrap_or("10, 0")
                .split(',')
                .map(|s| s.trim().parse::<u8>().ok());
            let precision = nums.next().flatten().unwrap_or(10);
            let scale = nums.next().flatten().unwrap_or(0);
            Some(DataType::Decimal { precision, scale })
        }
        "STRING" | "TEXT" => Some(DataType::String),
        "UUID" => Some(DataType::Uuid),
        "VARCHAR" | "CHARACTER VARYING" => {
            let n = params
                .and_then(|p| p.trim().parse::<u32>().ok())
                .unwrap_or(65533);
            Some(DataType::VarChar(n))
        }
        "CHAR" => {
            let n = params
                .and_then(|p| p.trim().parse::<u32>().ok())
                .unwrap_or(1);
            Some(DataType::Char(n))
        }
        "BINARY" | "VARBINARY" | "BYTEA" => Some(DataType::Binary),
        "DATE" | "DATEV2" => Some(DataType::Date),
        "DATETIME" | "DATETIMEV2" | "TIMESTAMP" | "TIMESTAMP WITHOUT TIME ZONE" => {
            let precision = params
                .and_then(|p| p.trim().parse::<u8>().ok())
                .unwrap_or(0);
            Some(DataType::Timestamp {
                precision,
                tz: TimestampTz::Ntz,
            })
        }
        "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => {
            let precision = params
                .and_then(|p| p.trim().parse::<u8>().ok())
                .unwrap_or(6);
            Some(DataType::Timestamp {
                precision,
                tz: TimestampTz::Utc,
            })
        }
        "TIMESTAMP_NS" => Some(DataType::Timestamp {
            precision: 9,
            tz: TimestampTz::Ntz,
        }),
        "TIMESTAMPTZ_NS" => Some(DataType::Timestamp {
            precision: 9,
            tz: TimestampTz::Utc,
        }),
        "JSON" | "JSONB" => Some(DataType::Json),
        "VARIANT" => Some(DataType::Variant),
        "BITMAP" => Some(DataType::Bitmap),
        "HLL" => Some(DataType::Hll),
        "QUANTILE_STATE" => Some(DataType::QuantileState),
        _ => None,
    }
}

fn strip_delimited<'a>(s: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(prefix)?.trim_start();
    rest.strip_suffix(suffix).map(str::trim)
}

fn split_top_level_comma(s: &str) -> Option<(&str, &str)> {
    let mut angle = 0usize;
    let mut paren = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '<' => angle += 1,
            '>' => angle = angle.saturating_sub(1),
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            ',' if angle == 0 && paren == 0 => {
                return Some((s[..idx].trim(), s[idx + 1..].trim()));
            }
            _ => {}
        }
    }
    None
}

fn split_all_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '<' => angle += 1,
            '>' => angle = angle.saturating_sub(1),
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            ',' if angle == 0 && paren == 0 => {
                let piece = s[start..idx].trim();
                if !piece.is_empty() {
                    parts.push(piece);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageTarget {
    DorisInternal,
    Iceberg { format_version: u8 },
    HybridTiered { iceberg_format_version: u8 },
}

/// Validate whether `ty` is legal for `target`, returning human-readable violation messages.
#[must_use]
pub fn validate_type_for_storage(ty: &DataType, target: StorageTarget) -> Vec<String> {
    let mut errors = Vec::new();
    validate_recursive(ty, target, &mut errors);
    errors
}

fn validate_recursive(ty: &DataType, target: StorageTarget, errors: &mut Vec<String>) {
    let iceberg_version = match target {
        StorageTarget::DorisInternal => None,
        StorageTarget::Iceberg { format_version } => Some(format_version),
        StorageTarget::HybridTiered {
            iceberg_format_version,
        } => Some(iceberg_format_version),
    };

    if let Some(v) = iceberg_version {
        match ty {
            DataType::LargeInt => {
                errors.push(
                    "LARGEINT is unsupported on Iceberg targets; use DECIMAL(38, 0) or STRING"
                        .to_string(),
                );
            }
            DataType::Decimal { precision, .. } if *precision > 38 => {
                errors.push(format!(
                    "DECIMAL({precision}, ...) exceeds Iceberg maximum precision of 38"
                ));
            }
            DataType::Timestamp { precision, .. } if v <= 2 && *precision != 6 => {
                errors.push(format!(
                    "Iceberg v{v} requires microsecond Timestamp(precision = 6), got precision = {precision}"
                ));
            }
            DataType::Variant if v < 3 => {
                errors.push(format!(
                    "VARIANT requires Iceberg format-version >= 3 (target is v{v})"
                ));
            }
            DataType::Bitmap | DataType::Hll | DataType::QuantileState => {
                errors.push(
                    "Doris aggregate types (BITMAP/HLL/QUANTILE_STATE) are only supported on DORIS or MATERIALIZED_VIEW targets"
                        .to_string(),
                );
            }
            _ => {}
        }
    }

    match ty {
        DataType::Array(inner) => validate_recursive(inner, target, errors),
        DataType::Map(k, v) => {
            validate_recursive(k, target, errors);
            validate_recursive(v, target, errors);
        }
        DataType::Struct(fields) => {
            for (_, f_ty) in fields {
                validate_recursive(f_ty, target, errors);
            }
        }
        _ => {}
    }
}

/// Compare desired and live types while suppressing known lossless storage widenings
/// on Iceberg targets (e.g., `TinyInt`/`SmallInt` <-> `Int`, `VarChar(n)` <-> `String`).
#[must_use]
pub fn types_equivalent_for_target(
    desired: &DataType,
    live: &DataType,
    target: StorageTarget,
) -> bool {
    if desired == live {
        return true;
    }

    let is_iceberg = matches!(
        target,
        StorageTarget::Iceberg { .. } | StorageTarget::HybridTiered { .. }
    );
    if is_iceberg {
        if is_iceberg_int_equiv(desired) && is_iceberg_int_equiv(live) {
            return true;
        }
        if is_iceberg_string_equiv(desired) && is_iceberg_string_equiv(live) {
            return true;
        }
        if let (
            DataType::Timestamp { precision: p1, .. },
            DataType::Timestamp { precision: p2, .. },
        ) = (desired, live)
        {
            if *p1 == *p2 || *p1 == 0 || *p2 == 0 {
                return true;
            }
        }
    }

    match (desired, live) {
        (DataType::Array(a), DataType::Array(b)) => types_equivalent_for_target(a, b, target),
        (DataType::Map(ak, av), DataType::Map(bk, bv)) => {
            types_equivalent_for_target(ak, bk, target)
                && types_equivalent_for_target(av, bv, target)
        }
        (DataType::Struct(af), DataType::Struct(bf)) => {
            af.len() == bf.len()
                && af.iter().zip(bf.iter()).all(|((an, at), (bn, bt))| {
                    an.eq_ignore_ascii_case(bn) && types_equivalent_for_target(at, bt, target)
                })
        }
        _ => false,
    }
}

const fn is_iceberg_int_equiv(ty: &DataType) -> bool {
    matches!(ty, DataType::TinyInt | DataType::SmallInt | DataType::Int)
}

const fn is_iceberg_string_equiv(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::String | DataType::VarChar(_) | DataType::Char(_)
    )
}

/// Return `true` when changing a column from `old` to `new` is a lossless widening
/// (equal types, wider integer/float/string/decimal/timestamp precision, or recursive complex widening).
#[must_use]
pub fn is_safe_type_widening(old: &DataType, new: &DataType) -> bool {
    if old == new {
        return true;
    }

    match (old, new) {
        (
            DataType::TinyInt,
            DataType::SmallInt | DataType::Int | DataType::BigInt | DataType::LargeInt,
        )
        | (DataType::SmallInt, DataType::Int | DataType::BigInt | DataType::LargeInt)
        | (DataType::Int, DataType::BigInt | DataType::LargeInt)
        | (DataType::BigInt, DataType::LargeInt)
        | (DataType::Float, DataType::Double) => true,
        (DataType::Char(a), DataType::Char(b) | DataType::VarChar(b)) => b >= a,
        (DataType::Char(_) | DataType::VarChar(_), DataType::String) => true,
        (DataType::VarChar(a), DataType::VarChar(b)) => b >= a,
        (DataType::Uuid, DataType::String) => true,
        (DataType::Uuid, DataType::VarChar(n)) => *n >= 36,
        (
            DataType::Decimal {
                precision: p1,
                scale: s1,
            },
            DataType::Decimal {
                precision: p2,
                scale: s2,
            },
        ) => *s2 >= *s1 && p2.saturating_sub(*s2) >= p1.saturating_sub(*s1),
        (
            DataType::Timestamp {
                precision: p1,
                tz: tz1,
            },
            DataType::Timestamp {
                precision: p2,
                tz: tz2,
            },
        ) => tz1 == tz2 && p2 >= p1,
        (DataType::Array(a), DataType::Array(b)) => is_safe_type_widening(a, b),
        (DataType::Map(ak, av), DataType::Map(bk, bv)) => {
            is_safe_type_widening(ak, bk) && is_safe_type_widening(av, bv)
        }
        (DataType::Struct(af), DataType::Struct(bf)) => {
            af.len() == bf.len()
                && af
                    .iter()
                    .zip(bf.iter())
                    .all(|((an, at), (bn, bt))| an == bn && is_safe_type_widening(at, bt))
        }
        _ => false,
    }
}
