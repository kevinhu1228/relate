//! The family of a packed vector buffer (ADR-0706, ADR-0735): the crate's
//! one family type. The value representation pairs a buffer's family with
//! its kind's through it, and the durable codec ([`super::durable`]) writes
//! its tag and width.

/// The family of a vector buffer. `F16` and `Bf16` are the half-width
/// stored families of a declared FLOAT16 / BFLOAT16 vector (ADR-0736): two
/// bytes per coordinate in memory and in the durable form. One-byte FP8 tags
/// are reserved in the codec and refused by its decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VectorFamily {
    /// IEEE binary32, little-endian.
    F32,
    /// IEEE binary64, little-endian.
    F64,
    /// Two's-complement `i64`, little-endian.
    I64,
    /// IEEE binary16 bit pattern, little-endian.
    F16,
    /// bfloat16 bit pattern, little-endian.
    Bf16,
}

impl VectorFamily {
    /// Every family — the vocabulary the codec's tag parser searches, so the
    /// five wire spellings live only in [`Self::tag`].
    pub(crate) const ALL: [VectorFamily; 5] = [
        VectorFamily::F32,
        VectorFamily::F64,
        VectorFamily::I64,
        VectorFamily::F16,
        VectorFamily::Bf16,
    ];

    /// The wire tag — the one spelling, read by encoder and decoder alike.
    pub(crate) const fn tag(self) -> &'static str {
        match self {
            VectorFamily::F32 => "f32",
            VectorFamily::F64 => "f64",
            VectorFamily::I64 => "i64",
            VectorFamily::F16 => "f16",
            VectorFamily::Bf16 => "bf16",
        }
    }

    /// Bytes per coordinate, from the element types themselves — the one
    /// width table the codec and the memory charges both read.
    pub(crate) const fn width(self) -> usize {
        match self {
            VectorFamily::F16 | VectorFamily::Bf16 => std::mem::size_of::<u16>(),
            VectorFamily::F32 => std::mem::size_of::<f32>(),
            VectorFamily::F64 => std::mem::size_of::<f64>(),
            VectorFamily::I64 => std::mem::size_of::<i64>(),
        }
    }
}
