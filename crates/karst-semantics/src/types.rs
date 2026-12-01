//! Canonical DataType system and Doris / Gravitino Iceberg type & drift guards.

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
    Array(Box<DataType>),
    Map(Box<DataType>, Box<DataType>),
    Struct(Vec<(String, DataType)>),
    Json,
    Variant,
    Bitmap,
    Hll,
    QuantileState,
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
                    an == bn && types_equivalent_for_target(at, bt, target)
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
