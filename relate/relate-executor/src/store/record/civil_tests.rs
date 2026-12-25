//! The civil tags in the record: a string the civil pack accepts is stored
//! as its fixed-width pack, every other string stays a plain string, and
//! either reads back as the exact original bytes.

use proptest::prelude::*;
use relate_core::Value;

use super::*;

fn encode_one(s: &str) -> Box<[u8]> {
    encode([(1, &Value::String(s.into()))]).unwrap()
}

fn tag_of(bytes: &[u8]) -> u8 {
    // header, count, one key, then the tag byte
    bytes[3]
}

#[test]
fn civil_strings_take_the_civil_tags_and_the_rest_stay_strings() {
    for (s, tag, width) in [
        ("2010-03-13", TAG_DATE, 3),
        ("2010-03-13T10:11:12.123", TAG_DATETIME, 8),
        ("2010-03-13 10:11:12", TAG_DATETIME, 8),
        ("2010-03-13T10:11:12.5+05:30", TAG_DATETIME_OFFSET, 10),
        ("2010-03-13T10:11:12Z", TAG_DATETIME_OFFSET, 10),
        ("2010-02-30", TAG_STR, 0),
        ("hello", TAG_STR, 0),
    ] {
        let bytes = encode_one(s);
        assert_eq!(tag_of(&bytes), tag, "{s}");
        if width > 0 {
            // header + count + key + tag + offset + payload
            assert_eq!(bytes.len(), 5 + width, "{s}");
        }
        let view = RecordView::new(&bytes);
        assert!(matches!(view.get(1), Some(ValueRef::Str(r)) if &*r == s));
    }
}

fn civil_like() -> impl Strategy<Value = String> {
    prop_oneof![
        "[0-9]{4}-[0-9]{2}-[0-9]{2}",
        "[0-9]{4}-[01][0-9]-[0-3][0-9][ T][0-2][0-9]:[0-5][0-9]:[0-5][0-9](\\.[0-9]{1,3})?",
        "[0-9]{4}-[01][0-9]-[0-3][0-9]T[0-2][0-9]:[0-5][0-9]:[0-5][0-9](\\.[0-9]{1,3})?(Z|[+-][01][0-9]:?[0-5][0-9])",
        ".{0,40}",
    ]
}

proptest! {
    #[test]
    fn date_shaped_and_other_strings_round_trip_byte_identically(
        strings in proptest::collection::vec(civil_like(), 0..10)
    ) {
        let map: Vec<(u32, Value)> = strings
            .iter()
            .enumerate()
            .map(|(i, s)| (i as u32, Value::String(s.as_str().into())))
            .collect();
        let bytes = encode(map.iter().map(|(k, v)| (*k, v))).unwrap();
        let view = RecordView::new(&bytes);
        for (k, s) in strings.iter().enumerate() {
            match view.get(k as u32).unwrap() {
                ValueRef::Str(r) => prop_assert_eq!(r.as_bytes(), s.as_bytes()),
                _ => prop_assert!(false, "a string must read as a string"),
            }
        }
        let back: Vec<(u32, Value)> = view.iter().map(|(k, v)| (k, v.to_owned())).collect();
        prop_assert_eq!(back, map);
    }

    /// A constant encoded once equals a stored slot exactly when the two
    /// strings are equal, across plain, civil-pack and non-ASCII forms, and
    /// agrees with `Value::eq_non_null` for every pair.
    #[test]
    fn an_encoded_string_constant_equals_a_slot_exactly_when_the_strings_are(
        stored in civil_like(),
        probe in civil_like(),
    ) {
        let bytes = encode_one(&stored);
        let view = RecordView::new(&bytes);
        let mut hint = 0;
        let slot = view.slot_hinted(1, &mut hint).unwrap();
        prop_assert!(slot.is_string());
        for text in [stored.as_str(), probe.as_str()] {
            let want = Value::String(text.into());
            let expect = text == stored;
            prop_assert_eq!(slot.eq_str_const(&StrConst::new(text)), expect);
            prop_assert_eq!(slot.value().eq_non_null(&want), expect);
        }
    }
}

#[test]
fn a_constant_of_another_type_never_equals_a_string_slot() {
    let bytes = encode_one("2010-03-13");
    let view = RecordView::new(&bytes);
    let slot = view.slot_hinted(1, &mut 0).unwrap();
    for other in [Value::Int(2010), Value::Bool(true), Value::Float(1.5)] {
        assert!(!slot.value().eq_non_null(&other));
    }
    let int = encode([(1, &Value::Int(7))]).unwrap();
    let slot = RecordView::new(&int).slot_hinted(1, &mut 0).unwrap();
    assert!(!slot.is_string());
    assert!(slot.value().eq_non_null(&Value::Int(7)));
    assert!(slot.value().eq_non_null(&Value::Float(7.0)));
    assert!(!slot.value().eq_non_null(&Value::String("7".into())));
}

/// A plain string record whose stored bytes are not UTF-8 (corrupt data,
/// which the encoder never writes): the key-1 string `ab`, patched to
/// `0xFF 0xFE` in place.
fn corrupt_string_record() -> Box<[u8]> {
    let mut bytes = encode_one("ab").into_vec();
    let n = bytes.len();
    bytes[n - 2..].copy_from_slice(&[0xFF, 0xFE]);
    bytes.into_boxed_slice()
}

/// Validation moved from the read to the materialisation: equality compares
/// bytes, so a stored non-UTF-8 value is simply unequal to any `Value`
/// string, and only a deref (the first `&str`) panics.
#[test]
fn a_non_utf8_record_string_compares_unequal_and_panics_only_on_deref() {
    let bytes = corrupt_string_record();
    let view = RecordView::new(&bytes);
    let value = view.get(1).expect("the key is present");
    assert!(!value.eq_non_null(&Value::String("ab".into())));
    assert!(!value.eq_non_null(&Value::String("".into())));
    let ValueRef::Str(s) = value else {
        panic!("a string reads as a string")
    };
    assert_eq!(s.as_bytes(), &[0xFF, 0xFE]);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.len()));
    let message = *panicked
        .expect_err("a deref validates")
        .downcast::<String>()
        .expect("an expect message");
    assert!(message.contains("record strings are UTF-8"), "{message}");
}

/// A plain record string and a civil-packed one over the same bytes are
/// equal through `as_bytes`, and each equals the `Value` of that text.
#[test]
fn record_and_inline_strings_with_the_same_bytes_are_byte_equal() {
    for text in [
        "2010-03-13",
        "2010-03-13T10:11:12.123",
        "2010-03-13T10:11:12Z",
    ] {
        let packed = encode_one(text);
        let packed_view = RecordView::new(&packed);
        let Some(ValueRef::Str(inline)) = packed_view.get(1) else {
            panic!("a civil string reads as a string")
        };
        assert!(matches!(inline, StrRef::Inline { .. }), "{text}");
        let owned = Value::String(text.into());
        let plain = ValueRef::from(&owned);
        let ValueRef::Str(record) = &plain else {
            panic!("a string value reads as a string")
        };
        assert!(matches!(record, StrRef::Record(_)));
        assert_eq!(inline.as_bytes(), record.as_bytes(), "{text}");
        assert!(ValueRef::Str(inline).eq_non_null(&owned));
        assert!(plain.eq_non_null(&owned));
    }
}
