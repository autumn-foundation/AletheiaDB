use super::*;
use std::str::FromStr;

#[test]
fn test_node_id_conversions() {
    let n = NodeId::try_from(42).unwrap();
    assert_eq!(n, NodeId::new(42).unwrap());

    let err = NodeId::try_from(u64::MAX).unwrap_err();
    assert!(matches!(err, StorageError::InvalidId { .. }));

    let n2 = NodeId::from_str("42").unwrap();
    assert_eq!(n2, n);

    let err = NodeId::from_str("invalid").unwrap_err();
    assert!(matches!(err, StorageError::InvalidId { .. }));

    let err2 = NodeId::from_str("-1").unwrap_err();
    assert!(matches!(err2, StorageError::InvalidId { .. }));

    let err3 = NodeId::from_str(&u64::MAX.to_string()).unwrap_err();
    assert!(matches!(err3, StorageError::InvalidId { .. }));
}

#[test]
fn test_edge_id_conversions() {
    let e = EdgeId::try_from(42).unwrap();
    assert_eq!(e, EdgeId::new(42).unwrap());

    let err = EdgeId::try_from(u64::MAX).unwrap_err();
    assert!(matches!(err, StorageError::InvalidId { .. }));

    let e2 = EdgeId::from_str("42").unwrap();
    assert_eq!(e2, e);

    let err = EdgeId::from_str("invalid").unwrap_err();
    assert!(matches!(err, StorageError::InvalidId { .. }));

    let err2 = EdgeId::from_str(&u64::MAX.to_string()).unwrap_err();
    assert!(matches!(err2, StorageError::InvalidId { .. }));
}

#[test]
fn test_version_id_conversions() {
    let v = VersionId::try_from(42).unwrap();
    assert_eq!(v, VersionId::new(42).unwrap());

    let err = VersionId::try_from(u64::MAX).unwrap_err();
    assert!(matches!(err, StorageError::InvalidId { .. }));

    let v2 = VersionId::from_str("42").unwrap();
    assert_eq!(v2, v);

    let err = VersionId::from_str("invalid").unwrap_err();
    assert!(matches!(err, StorageError::InvalidId { .. }));

    let err2 = VersionId::from_str(&u64::MAX.to_string()).unwrap_err();
    assert!(matches!(err2, StorageError::InvalidId { .. }));
}

#[test]
fn test_tx_id_conversions() {
    let t = TxId::try_from(42).unwrap();
    assert_eq!(t, TxId::new(42));

    let t2 = TxId::from_str("42").unwrap();
    assert_eq!(t2, t);

    let err = TxId::from_str("invalid").unwrap_err();
    assert!(matches!(err, StorageError::InvalidId { .. }));

    let err2 = TxId::from_str("-1").unwrap_err();
    assert!(matches!(err2, StorageError::InvalidId { .. }));
}

#[test]
fn test_id_conversions_exhaustive() {
    let n_try = NodeId::try_from(42).unwrap();
    assert_eq!(n_try.as_u64(), 42);

    let n_str = NodeId::from_str("42").unwrap();
    assert_eq!(n_str.as_u64(), 42);

    let e_try = EdgeId::try_from(42).unwrap();
    assert_eq!(e_try.as_u64(), 42);

    let e_str = EdgeId::from_str("42").unwrap();
    assert_eq!(e_str.as_u64(), 42);

    let v_try = VersionId::try_from(42).unwrap();
    assert_eq!(v_try.as_u64(), 42);

    let v_str = VersionId::from_str("42").unwrap();
    assert_eq!(v_str.as_u64(), 42);

    let t_try = TxId::try_from(42).unwrap();
    assert_eq!(t_try.as_u64(), 42);

    let t_str = TxId::from_str("42").unwrap();
    assert_eq!(t_str.as_u64(), 42);
}
