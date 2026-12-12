//! Render TDS values without coercing exact numerics or NULLs to floating point or text.
use chrono::{FixedOffset, NaiveDate, NaiveDateTime, NaiveTime};
use tiberius::{numeric::Numeric, ColumnData, ColumnType, FromSqlOwned};

pub(super) fn type_name(ty: ColumnType) -> &'static str {
    use ColumnType::*;
    match ty {
        Null => "null",
        Bit | Bitn => "bit",
        Int1 => "tinyint",
        Int2 => "smallint",
        Int4 | Intn => "int",
        Int8 => "bigint",
        Datetime4 => "smalldatetime",
        Float4 => "real",
        Float8 | Floatn => "float",
        Money => "money",
        Datetime | Datetimen => "datetime",
        Money4 => "smallmoney",
        Guid => "uniqueidentifier",
        Decimaln => "decimal",
        Numericn => "numeric",
        Daten => "date",
        Timen => "time",
        Datetime2 => "datetime2",
        DatetimeOffsetn => "datetimeoffset",
        BigVarBin => "varbinary",
        BigVarChar => "varchar",
        BigBinary => "binary",
        BigChar => "char",
        NVarchar => "nvarchar",
        NChar => "nchar",
        Xml => "xml",
        Udt => "udt",
        Text => "text",
        Image => "image",
        NText => "ntext",
        SSVariant => "sql_variant",
    }
}

/// The driver's Display implementation loses the sign for some negative fractions
/// and emits a decimal point even for scale zero. Keep the declared scale.
fn decimal(value: Numeric) -> String {
    let scale = usize::from(value.scale());
    if scale == 0 {
        return value.value().to_string();
    }
    let sign = if value.value() < 0 { "-" } else { "" };
    let digits = value.value().unsigned_abs();
    let divisor = 10u128.pow(scale as u32);
    format!("{sign}{}.{:0scale$}", digits / divisor, digits % divisor)
}

fn temporal<T: FromSqlOwned + std::fmt::Display>(
    value: ColumnData<'static>,
) -> Result<Option<String>, String> {
    T::from_sql_owned(value)
        .map(|value| value.map(|v| v.to_string()))
        .map_err(|_| "Invalid SQL Server date or time".to_owned())
}

pub(super) fn render(value: ColumnData<'static>) -> Result<Option<String>, String> {
    use ColumnData::*;
    Ok(match value {
        U8(v) => v.map(|v| v.to_string()),
        I16(v) => v.map(|v| v.to_string()),
        I32(v) => v.map(|v| v.to_string()),
        I64(v) => v.map(|v| v.to_string()),
        F32(v) => v.map(|v| v.to_string()),
        F64(v) => v.map(|v| v.to_string()),
        Bit(v) => v.map(|v| u8::from(v).to_string()),
        Guid(v) => v.map(|v| v.to_string()),
        String(v) => v.map(|v| v.into_owned()),
        Binary(v) => v.map(|v| crate::bytes_to_hex(&v)),
        Numeric(v) => v.map(decimal),
        Xml(v) => v.map(|v| v.into_owned().into_string()),
        DateTime(_) | SmallDateTime(_) | DateTime2(_) => return temporal::<NaiveDateTime>(value),
        Date(_) => return temporal::<NaiveDate>(value),
        Time(_) => return temporal::<NaiveTime>(value),
        DateTimeOffset(_) => return temporal::<chrono::DateTime<FixedOffset>>(value),
    })
}
