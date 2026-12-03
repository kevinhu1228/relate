//! The one UUID spelling policy (ADR-0747): the canonical lowercase
//! hyphenated rendering and the strict RFC-4122 parse, in the lowest
//! shared crate so the model value, the persistence codec and every
//! surface call the same helpers. The engine crate re-exports them for
//! its public path's stability.

/// Render a 128-bit UUID value as the canonical lowercase hyphenated
/// string (8-4-4-4-12, RFC 4122).
pub fn uuid_hyphenated(u: u128) -> String {
    let hex = format!("{u:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Parse an RFC-4122-shaped UUID string (case-insensitive, hyphens
/// required, 8-4-4-4-12 groups) into its 128-bit value. `None` on any
/// non-conforming input, mirroring Java's `UUID.fromString` strictness.
pub fn uuid_parse(s: &str) -> Option<u128> {
    // Allocation-free single pass over the original string: `to_digit(16)`
    // accepts both hex cases, so no lowercasing or concatenation is needed.
    // Strictness is unchanged -- exactly five groups of 8-4-4-4-12 hex digits
    // separated by four hyphens, with nothing before or after.
    const GROUP_LEN: [usize; 5] = [8, 4, 4, 4, 12];
    let mut chars = s.chars();
    let mut u: u128 = 0;
    for (i, &len) in GROUP_LEN.iter().enumerate() {
        if i > 0 && chars.next()? != '-' {
            return None;
        }
        for _ in 0..len {
            u = (u << 4) | chars.next()?.to_digit(16)? as u128;
        }
    }
    if chars.next().is_some() {
        return None;
    }
    Some(u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hyphenated_round_trips_through_the_strict_parse() {
        let u: u128 = 0x550e8400_e29b_41d4_a716_446655440000;
        assert_eq!(uuid_hyphenated(u), "550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(uuid_parse("550e8400-e29b-41d4-a716-446655440000"), Some(u));
        // Both hex cases parse; only lowercase renders.
        assert_eq!(uuid_parse("550E8400-E29B-41D4-A716-446655440000"), Some(u));
    }

    #[test]
    fn malformed_uuid_strings_parse_to_none() {
        for bad in [
            "",
            "550e8400e29b41d4a716446655440000",      // no hyphens
            "550e8400-e29b-41d4-a716-44665544000",   // short last group
            "550e8400-e29b-41d4-a716-4466554400000", // long last group
            "550e8400-e29b-41d4-a716-446655440000 ", // trailing space
            "g50e8400-e29b-41d4-a716-446655440000",  // non-hex digit
            "550e8400_e29b_41d4_a716_446655440000",  // wrong separators
        ] {
            assert_eq!(uuid_parse(bad), None, "{bad:?}");
        }
    }
}
