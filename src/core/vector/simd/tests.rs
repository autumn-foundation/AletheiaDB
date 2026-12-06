use super::*;

#[test]
fn test_scale_in_place_matches_scalar_reference() {
    let mut v = vec![1.0f32; 17];
    scale_in_place(&mut v, 2.0);
    assert_eq!(v, vec![2.0f32; 17]);
}

#[test]
fn test_squared_magnitude_dispatch() {
    let v = vec![1.0f32, 2.0, 3.0, 4.0, 5.0]; // 1+4+9+16+25 = 55
    assert_eq!(squared_magnitude(&v), 55.0);
    assert_eq!(squared_magnitude_scalar(&v), 55.0);
}
