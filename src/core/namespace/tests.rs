use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn valid_names_accepted() {
    for name in [
        "default",
        "agent:planner",
        "session:2026-07-08-run3",
        "shared",
        "a",
        "A.b_c-d/e:f",
    ] {
        assert!(Namespace::new(name).is_ok(), "{name} should be valid");
    }
}

#[test]
fn empty_name_rejected_with_value() {
    let err = Namespace::new("").unwrap_err();
    match err {
        NamespaceError::InvalidName { name, .. } => assert_eq!(name, ""),
        other => panic!("expected InvalidName, got {other:?}"),
    }
}

#[test]
fn bad_charset_rejected_with_value() {
    let err = Namespace::new("has space").unwrap_err();
    match err {
        NamespaceError::InvalidName { name, .. } => assert_eq!(name, "has space"),
        other => panic!("expected InvalidName, got {other:?}"),
    }
    assert!(Namespace::new("emoji😀").is_err());
    assert!(Namespace::new("comma,sep").is_err());
}

#[test]
fn too_long_rejected() {
    let long = "a".repeat(MAX_NAMESPACE_LEN + 1);
    assert!(Namespace::new(&long).is_err());
    let ok = "a".repeat(MAX_NAMESPACE_LEN);
    assert!(Namespace::new(&ok).is_ok());
}

#[test]
fn reserved_prefix_names_rejected() {
    // A namespace name may not use an engine-reserved prefix (symmetry with
    // the property-key reservation, Issue #3349 hardening).
    for name in ["__aletheia_ns", "__aletheia_foo", "__shred_x", "__shred_"] {
        let err = Namespace::new(name).unwrap_err();
        match err {
            NamespaceError::InvalidName { name: n, .. } => assert_eq!(n, name),
            other => panic!("expected InvalidName for {name}, got {other:?}"),
        }
    }
    // A name that merely *contains* (not starts with) the marker is fine,
    // as is a single-underscore near-miss.
    assert!(Namespace::new("agent:__aletheia").is_ok());
    assert!(Namespace::new("_aletheia_ns").is_ok());
}

#[test]
fn all_selector_rejected() {
    assert!(matches!(
        Namespace::new("all"),
        Err(NamespaceError::InvalidName { .. })
    ));
    // Case-sensitive: "All" is a distinct, valid name.
    assert!(Namespace::new("All").is_ok());
}

#[test]
fn default_is_default() {
    assert!(Namespace::default().is_default());
    assert_eq!(Namespace::default().as_str(), "default");
    assert!(Namespace::new("default").unwrap().is_default());
    assert!(!Namespace::new("agent:x").unwrap().is_default());
}

#[test]
fn reserved_prefix_policy() {
    assert!(is_reserved_property_key("__aletheia_ns"));
    assert!(is_reserved_property_key("__aletheia_foo"));
    assert!(is_reserved_property_key("__shred_x"));
    assert!(!is_reserved_property_key("name"));
    assert!(!is_reserved_property_key("_aletheia_ns"));
    assert!(!is_reserved_property_key("aletheia_ns"));
}

#[test]
fn namespace_key_is_reserved() {
    assert!(is_reserved_property_key(NAMESPACE_KEY));
}

#[test]
fn stamp_and_read_round_trip() {
    let ns = Namespace::new("agent:planner").unwrap();
    let props = PropertyMapBuilder::new().insert("name", "Alice").build();
    let stamped = stamp_namespace(props, &ns);
    assert_eq!(namespace_of(&stamped), ns);
    // The reserved key is present in raw storage form...
    assert!(stamped.contains_key(NAMESPACE_KEY));
    // ...but elided from the user-facing view.
    let view = user_facing_properties(&stamped);
    assert!(!view.contains_key(NAMESPACE_KEY));
    assert_eq!(
        view.get("name").and_then(PropertyValue::as_str),
        Some("Alice")
    );
}

#[test]
fn default_namespace_not_stamped() {
    let props = PropertyMapBuilder::new().insert("name", "Bob").build();
    let stamped = stamp_namespace(props.clone(), &Namespace::default());
    // No ride-along key: byte-identical to legacy data.
    assert!(!stamped.contains_key(NAMESPACE_KEY));
    assert_eq!(namespace_of(&stamped), Namespace::default());
}

#[test]
fn missing_key_resolves_to_default() {
    let props = PropertyMapBuilder::new().insert("name", "Legacy").build();
    assert_eq!(namespace_of(&props), Namespace::default());
}

#[test]
fn restamp_preserves_immutable_namespace() {
    let ns = Namespace::new("agent:planner").unwrap();
    let existing = stamp_namespace(
        PropertyMapBuilder::new().insert("name", "Alice").build(),
        &ns,
    );
    // A full-overwrite map (no ns key) re-stamps back to the original ns.
    let overwrite = PropertyMapBuilder::new().insert("name", "Alice2").build();
    let restamped = restamp_namespace(overwrite, &existing);
    assert_eq!(namespace_of(&restamped), ns);
}

#[test]
fn reject_reserved_keys_catches_forgery() {
    let props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert(NAMESPACE_KEY, "forged")
        .build();
    assert!(matches!(
        reject_reserved_keys(&props),
        Err(NamespaceError::ReservedPropertyKey { .. })
    ));

    let shred = PropertyMapBuilder::new().insert("__shred_x", 1).build();
    assert!(reject_reserved_keys(&shred).is_err());

    let clean = PropertyMapBuilder::new().insert("name", "Alice").build();
    assert!(reject_reserved_keys(&clean).is_ok());
}

#[test]
fn unresolved_sentinel_is_fail_closed() {
    // The sentinel is a reserved value users can never construct via `new`...
    assert!(Namespace::new(UNRESOLVED_NAMESPACE).is_err());
    // ...but the engine can mint it internally.
    let sentinel = Namespace::unresolved();
    assert_eq!(sentinel.as_str(), UNRESOLVED_NAMESPACE);
    assert!(!sentinel.is_default());

    // No user scope may match the sentinel (no leak to any user-scoped read /
    // subscriber): Single(default), Single(agent:x), and a List all exclude it.
    assert!(!NamespaceScope::Single(Namespace::default()).contains(&sentinel));
    assert!(!NamespaceScope::Single(Namespace::new("agent:x").unwrap()).contains(&sentinel));
    assert!(
        !NamespaceScope::list(vec![
            Namespace::new("agent:a").unwrap(),
            Namespace::new("agent:b").unwrap(),
        ])
        .unwrap()
        .contains(&sentinel)
    );
    // But `All` (and, at the filter layer, an unset scope) still sees it, so an
    // unscoped `list_changes` never silently loses a genuinely-unresolvable change.
    assert!(NamespaceScope::All.contains(&sentinel));

    // The sentinel round-trips through the interner (resolve must NOT drop a
    // reserved value to None / default).
    let id = unresolved_namespace_id();
    assert_eq!(resolve_namespace_id(id), Some(sentinel));
}

#[test]
fn user_facing_properties_no_reserved_keys() {
    let props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert(NAMESPACE_KEY, "agent:x")
        .build();
    let view = user_facing_properties(&props);
    for (key, _) in view.iter() {
        let name = GLOBAL_INTERNER
            .resolve_with(*key, |s| s.to_string())
            .unwrap();
        assert!(
            !is_reserved_property_key(&name),
            "reserved key {name} leaked into user-facing view"
        );
    }
}

// ------------------------------------------------------------------------
// Scope reconciliation (Issue #3349): `same_scope` + `reconcile_namespace_scope`.
// ------------------------------------------------------------------------

fn ns(name: &str) -> Namespace {
    Namespace::new(name).unwrap()
}

fn single(name: &str) -> NamespaceScope {
    NamespaceScope::single(ns(name))
}

fn list(names: &[&str]) -> NamespaceScope {
    NamespaceScope::list(names.iter().map(|n| ns(n)).collect()).unwrap()
}

#[test]
fn same_scope_all_equals_only_all() {
    assert!(NamespaceScope::All.same_scope(&NamespaceScope::All));
    assert!(!NamespaceScope::All.same_scope(&single("agent:a")));
    assert!(!single("agent:a").same_scope(&NamespaceScope::All));
    assert!(!NamespaceScope::All.same_scope(&list(&["agent:a", "agent:b"])));
}

#[test]
fn same_scope_single_equals_singleton_list() {
    // `Single(x)` and `List([x])` both select exactly `{x}`.
    assert!(single("agent:a").same_scope(&list(&["agent:a"])));
    assert!(list(&["agent:a"]).same_scope(&single("agent:a")));
}

#[test]
fn same_scope_list_is_order_and_duplicate_insensitive() {
    assert!(list(&["agent:a", "agent:b"]).same_scope(&list(&["agent:b", "agent:a"])));
    assert!(list(&["agent:a", "agent:a", "agent:b"]).same_scope(&list(&["agent:b", "agent:a"])));
    // A strict subset is NOT the same set.
    assert!(!list(&["agent:a"]).same_scope(&list(&["agent:a", "agent:b"])));
}

#[test]
fn same_scope_is_case_sensitive() {
    // Namespace equality is the codebase's exact, case-sensitive equality;
    // no normalization silently equates differing cases.
    assert!(!single("agent:a").same_scope(&single("Agent:A")));
}

#[test]
fn reconcile_both_none_is_default() {
    assert_eq!(
        reconcile_namespace_scope(None, None).unwrap(),
        NamespaceScope::default()
    );
}

#[test]
fn reconcile_none_plus_clause_honors_clause() {
    assert_eq!(
        reconcile_namespace_scope(None, Some(single("agent:a"))).unwrap(),
        single("agent:a")
    );
    assert_eq!(
        reconcile_namespace_scope(None, Some(NamespaceScope::All)).unwrap(),
        NamespaceScope::All
    );
}

#[test]
fn reconcile_param_plus_none_is_param() {
    assert_eq!(
        reconcile_namespace_scope(Some(single("agent:a")), None).unwrap(),
        single("agent:a")
    );
}

#[test]
fn reconcile_identical_param_and_clause_allowed() {
    assert_eq!(
        reconcile_namespace_scope(Some(single("agent:a")), Some(list(&["agent:a"]))).unwrap(),
        single("agent:a")
    );
    assert_eq!(
        reconcile_namespace_scope(
            Some(list(&["agent:a", "agent:b"])),
            Some(list(&["agent:b", "agent:a"])),
        )
        .unwrap(),
        list(&["agent:a", "agent:b"])
    );
}

#[test]
fn reconcile_conflicting_param_and_clause_is_scope_conflict() {
    // Disjoint.
    assert_eq!(
        reconcile_namespace_scope(Some(single("agent:a")), Some(single("agent:b"))),
        Err(NamespaceError::ScopeConflict)
    );
    // Wider clause than the param ceiling.
    assert_eq!(
        reconcile_namespace_scope(Some(single("agent:a")), Some(NamespaceScope::All)),
        Err(NamespaceError::ScopeConflict)
    );
    // Narrower clause than an `All` param (still refused — we never compute
    // subset relations, to avoid any widen-by-accident leak).
    assert_eq!(
        reconcile_namespace_scope(Some(NamespaceScope::All), Some(single("agent:a"))),
        Err(NamespaceError::ScopeConflict)
    );
    // Strict-subset list.
    assert_eq!(
        reconcile_namespace_scope(
            Some(list(&["agent:a"])),
            Some(list(&["agent:a", "agent:b"]))
        ),
        Err(NamespaceError::ScopeConflict)
    );
}
