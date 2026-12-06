use super::*;

#[test]
fn round_trips() {
    let data = b"hello:world:0:42";
    assert_eq!(decode(&encode(data)).as_deref(), Some(&data[..]));
}

#[test]
fn rejects_odd_length() {
    assert!(decode("abc").is_none());
}

#[test]
fn rejects_non_hex() {
    assert!(decode("zz").is_none());
}

#[test]
fn accepts_uppercase() {
    assert_eq!(decode("FF").as_deref(), Some(&[0xffu8][..]));
}
