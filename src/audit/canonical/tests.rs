use super::*;

fn canon_value(v: &ExportedValue) -> Vec<u8> {
    let mut c = Canon::default();
    c.value(v);
    c.buf
}

#[test]
fn bytes_decoded_and_raw_string_fallback_do_not_collide() {
    // "68656c6c6f" is valid hex that decodes to the bytes of "hello", so it
    // takes the decoded-bytes path. "hello" is NOT valid hex, so it takes the
    // raw-string fallback. Before the Issue #3351 discriminator fix both
    // produced identical canonical bytes (`tag(5) || len-prefixed "hello"`);
    // they must now differ.
    let decoded = ExportedValue::Bytes {
        hex: "68656c6c6f".to_string(),
    };
    let raw_fallback = ExportedValue::Bytes {
        hex: "hello".to_string(),
    };
    assert_ne!(
        canon_value(&decoded),
        canon_value(&raw_fallback),
        "decoded-bytes and raw-string-fallback Bytes must not share a canonical encoding"
    );
}
