// SPDX-License-Identifier: GPL-3.0-or-later

//! `fixtures/legacy/effect_codec.json` against the Rust effect codec.

mod common;

use common::*;
use logicontrol_protocol::effect_codec::{
    EffectDecodeError, decode_effect, decode_validated_effect, encode_effect, encoded_len,
};
use logicontrol_protocol::validate::validate_effect;

#[test]
fn encoded_vectors_round_trip_byte_exactly() {
    let fixture = load("effect_codec.json");
    let entries = fixture["encoded"].as_array().unwrap();
    for entry in entries {
        let name = entry["name"].as_str().unwrap();
        let definition =
            effect_definition(&entry["definition"]).unwrap_or_else(|e| panic!("{name}: {e}"));
        let expected = hex(entry["bytes"].as_str().unwrap());
        assert_eq!(
            encoded_len(&definition) as i64,
            int(&entry["encoded_length"]),
            "{name}"
        );
        let bytes = encode_effect(&definition).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(to_hex(&bytes), to_hex(&expected), "{name}");
        assert!(entry["round_trips"].as_bool().unwrap());
        assert_eq!(
            decode_validated_effect(&expected).as_ref(),
            Ok(&definition),
            "{name}"
        );
        assert_eq!(decode_effect(&expected).as_ref(), Ok(&definition), "{name}");
    }
    println!(
        "effect_codec.json encoded: {} of {} checked",
        entries.len(),
        entries.len()
    );
    assert_eq!(entries.len(), 20);
}

#[test]
fn encoder_rejections_are_rejected() {
    let fixture = load("effect_codec.json");
    let entries = fixture["encode_rejected"].as_array().unwrap();
    let mut checked = 0;
    let mut unrepresentable = Vec::new();
    for entry in entries {
        let name = entry["name"].as_str().unwrap();
        assert!(!entry["try_write"].as_bool().unwrap());
        match effect_definition(&entry["definition"]) {
            Ok(definition) => {
                assert!(encode_effect(&definition).is_err(), "{name} was encoded");
                assert!(validate_effect(&definition).is_err(), "{name} validated");
                checked += 1;
            }
            // The legacy class hierarchy allowed a periodic effect tagged
            // `Constant` and a condition tagged `Sine`; the Rust model's
            // `Waveform` / `ConditionKind` types make both unrepresentable.
            Err(_) => unrepresentable.push(name.to_owned()),
        }
    }
    println!(
        "effect_codec.json encode_rejected: {checked} of {} checked; unrepresentable in the Rust model: {unrepresentable:?}",
        entries.len()
    );
    assert_eq!(
        unrepresentable,
        ["periodic_wrong_waveform", "condition_wrong_kind"]
    );
    assert_eq!(checked + unrepresentable.len(), entries.len());
}

#[test]
fn malformed_payloads_are_rejected() {
    let fixture = load("effect_codec.json");
    let entries = fixture["decode_rejected"].as_array().unwrap();
    let mut shape_errors = 0;
    let mut validation_errors = 0;
    for entry in entries {
        let name = entry["name"].as_str().unwrap();
        let bytes = hex(entry["bytes"].as_str().unwrap());
        assert!(!entry["try_read_validate_true"].as_bool().unwrap());
        assert!(
            decode_validated_effect(&bytes).is_err(),
            "{name} decoded with validation"
        );
        let shape_ok = entry["try_read_validate_false"].as_bool().unwrap();
        match decode_effect(&bytes) {
            Ok(decoded) => {
                assert!(shape_ok, "{name} decoded without validation");
                let expected = effect_definition(&entry["decoded_without_validation"]).unwrap();
                assert_eq!(decoded, expected, "{name}");
                assert!(matches!(
                    decode_validated_effect(&bytes),
                    Err(EffectDecodeError::Invalid(_))
                ));
                validation_errors += 1;
            }
            Err(_) => {
                assert!(!shape_ok, "{name} should decode without validation");
                assert!(entry["decoded_without_validation"].is_null());
                shape_errors += 1;
            }
        }
    }
    println!(
        "effect_codec.json decode_rejected: {} of {} checked ({shape_errors} shape, {validation_errors} validation)",
        entries.len(),
        entries.len()
    );
    assert_eq!(entries.len(), 30);
    assert_eq!(validation_errors, 6);
}

#[test]
fn decode_errors_are_specific() {
    let fixture = load("effect_codec.json");
    let by_name = |name: &str| {
        let entry = fixture["decode_rejected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .unwrap_or_else(|| panic!("{name}"));
        decode_effect(&hex(entry["bytes"].as_str().unwrap())).unwrap_err()
    };
    assert_eq!(by_name("empty"), EffectDecodeError::TooShort { actual: 0 });
    assert_eq!(
        by_name("common_27"),
        EffectDecodeError::TooShort { actual: 27 }
    );
    assert_eq!(by_name("flags_bit1"), EffectDecodeError::UnknownFlags(2));
    assert_eq!(
        by_name("reserved_byte2"),
        EffectDecodeError::ReservedNotZero
    );
    assert_eq!(by_name("kind_0"), EffectDecodeError::UnknownKind(0));
    assert_eq!(by_name("kind_13"), EffectDecodeError::UnknownKind(13));
    assert_eq!(
        by_name("condition_reserved_nonzero"),
        EffectDecodeError::ReservedNotZero
    );
    assert_eq!(
        by_name("custom_count_zero"),
        EffectDecodeError::CustomCountOutOfRange(0)
    );
    assert_eq!(
        by_name("custom_count_4097"),
        EffectDecodeError::CustomCountOutOfRange(4097)
    );
    assert_eq!(
        by_name("custom_count_uint_max"),
        EffectDecodeError::CustomCountOutOfRange(u32::MAX)
    );
    assert!(matches!(
        by_name("constant_trailing_byte"),
        EffectDecodeError::WrongLength { .. }
    ));
}
