use super::ExtensionValue;
#[cfg(feature = "decimal")]
use crate::types::Decimal;
#[cfg(feature = "i256")]
use crate::types::Int256;
use crate::types::PathElement;
#[cfg(feature = "u256")]
use crate::types::Uint256;

// ──── Value enum ────

/// GQL runtime value, covering all standard types from GQL plus extensions.
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
#[cfg_attr(
    feature = "rkyv",
    rkyv(
        serialize_bounds(
            __S: rkyv::ser::Writer + rkyv::ser::Allocator,
            __S::Error: rkyv::rancor::Source,
        ),
        deserialize_bounds(__D::Error: rkyv::rancor::Source),
        bytecheck(bounds(
            __C: rkyv::validation::ArchiveContext,
            __C::Error: rkyv::rancor::Source,
        )),
    )
)]
pub enum Value {
    /// The null value.
    Null,
    /// A boolean.
    Bool(bool),

    // signedBinaryExactNumericType
    /// Signed 8-bit integer.
    Int8(i8),
    /// Signed 16-bit integer.
    Int16(i16),
    /// Signed 32-bit integer.
    Int32(i32),
    /// Signed 64-bit integer.
    Int64(i64),
    /// Signed 128-bit integer.
    Int128(i128),
    /// Signed 256-bit integer.
    #[cfg(feature = "i256")]
    Int256(#[cfg_attr(feature = "rkyv", rkyv(with = crate::types::Int256Def))] Int256),

    // unsignedBinaryExactNumericType
    /// Unsigned 8-bit integer.
    Uint8(u8),
    /// Unsigned 16-bit integer.
    Uint16(u16),
    /// Unsigned 32-bit integer.
    Uint32(u32),
    /// Unsigned 64-bit integer.
    Uint64(u64),
    /// Unsigned 128-bit integer.
    Uint128(u128),
    /// Unsigned 256-bit integer.
    #[cfg(feature = "u256")]
    Uint256(#[cfg_attr(feature = "rkyv", rkyv(with = crate::types::Uint256Def))] Uint256),

    // approximateNumericType
    /// IEEE 754 binary16 float.
    #[cfg(feature = "f16")]
    Float16(#[cfg_attr(feature = "rkyv", rkyv(with = crate::rkyv_support::F16Def))] half::f16),
    /// IEEE 754 binary32 float.
    Float32(f32),
    /// IEEE 754 binary64 float.
    Float64(f64),
    /// IEEE 754 binary128 float.
    #[cfg(feature = "f128")]
    Float128(#[cfg_attr(feature = "rkyv", rkyv(with = crate::rkyv_support::F128Def))] f128),
    /// IEEE 754 binary256 float.
    #[cfg(feature = "f256")]
    Float256(#[cfg_attr(feature = "rkyv", rkyv(with = crate::rkyv_support::F256Def))] f256::f256),

    // decimalExactNumericType
    /// Exact decimal number.
    #[cfg(feature = "decimal")]
    Decimal(#[cfg_attr(feature = "rkyv", rkyv(with = crate::types::DecimalDef))] Decimal),

    // characterStringType / byteStringType
    /// Character string.
    Text(String),
    /// Byte string.
    Bytes(Vec<u8>),

    // temporalInstantType
    /// Days since 1970-01-01.
    Date(i32),
    /// Nanoseconds since midnight (UTC time, no timezone).
    Time(u64),
    /// Nanoseconds since midnight (local time, no timezone).
    LocalTime(u64),
    /// (`unix_seconds`, `subsec_nanos`) — UTC datetime.
    DateTime(i64, u32),
    /// (`unix_seconds`, `subsec_nanos`) — local datetime (no timezone).
    LocalDateTime(i64, u32),
    /// (`unix_seconds`, `subsec_nanos`, `tz_offset_seconds`) — datetime with timezone.
    ZonedDateTime(i64, u32, i32),
    /// (`nanos_since_midnight`, `tz_offset_seconds`) — time with timezone.
    ZonedTime(u64, i32),

    // temporalDurationType
    /// (months, nanos) — ISO-8601 duration.
    Duration(i32, i64),

    // constructed types
    /// Ordered list of values.
    List(#[cfg_attr(feature = "rkyv", rkyv(omit_bounds))] Vec<Value>),
    /// Graph path as a sequence of vertex and edge ids.
    Path(Vec<PathElement>),
    /// Record of named fields, in field order.
    Record(#[cfg_attr(feature = "rkyv", rkyv(omit_bounds))] Vec<(String, Value)>),

    // extension slot
    /// User-defined value type; see [`ExtensionValue`].
    Extension(
        #[cfg_attr(feature = "rkyv", rkyv(with = crate::rkyv_support::ExtensionBinaryWire))]
        Box<dyn ExtensionValue>,
    ),
}
