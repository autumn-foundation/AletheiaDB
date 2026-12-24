use super::*;

#[test]
fn combinator_as_str_is_stable() {
    assert_eq!(TrustCombinator::WeakestLink.as_str(), "weakest_link");
    assert_eq!(TrustCombinator::NoisyOr.as_str(), "noisy_or");
}

#[test]
fn confidence_source_as_str_is_stable() {
    assert_eq!(ConfidenceSource::Declared.as_str(), "declared");
    assert_eq!(ConfidenceSource::Computed.as_str(), "computed");
    assert_eq!(ConfidenceSource::Missing.as_str(), "missing");
    assert_eq!(ConfidenceSource::Retracted.as_str(), "retracted");
    assert_eq!(ConfidenceSource::Absent.as_str(), "absent");
}

#[test]
fn retracted_and_absent_are_distinct() {
    // Review-fix #2: they are separate variants even though both mean 0.0.
    assert_ne!(ConfidenceSource::Retracted, ConfidenceSource::Absent);
}

#[test]
fn default_policy_is_weakest_link_zero() {
    let p = TrustPolicy::default();
    assert_eq!(p.combinator, TrustCombinator::WeakestLink);
    assert_eq!(p.missing, MissingConfidencePolicy::Zero);
}

#[test]
fn policy_constructors() {
    assert_eq!(
        TrustPolicy::weakest_link(MissingConfidencePolicy::Ignore),
        TrustPolicy::new(
            TrustCombinator::WeakestLink,
            MissingConfidencePolicy::Ignore
        )
    );
    assert_eq!(
        TrustPolicy::noisy_or(MissingConfidencePolicy::Neutral),
        TrustPolicy::new(TrustCombinator::NoisyOr, MissingConfidencePolicy::Neutral)
    );
}

#[test]
fn trust_options_defaults_and_builders() {
    let o = TrustOptions::default();
    assert_eq!(o.max_depth, DEFAULT_MAX_DEPTH);
    assert_eq!(o.max_nodes, DEFAULT_MAX_NODES);
    assert!(o.as_of.is_none());

    let o = TrustOptions::new()
        .with_max_depth(3)
        .with_max_nodes(5)
        .with_as_of(Timestamp::new_unchecked(1234, 0));
    assert_eq!(o.max_depth, 3);
    assert_eq!(o.max_nodes, 5);
    assert_eq!(o.as_of, Some(Timestamp::new_unchecked(1234, 0)));
}

#[test]
fn clamp01_handles_nan_and_range() {
    assert_eq!(clamp01(f64::NAN), 0.0);
    assert_eq!(clamp01(-0.5), 0.0);
    assert_eq!(clamp01(1.5), 1.0);
    assert_eq!(clamp01(0.3), 0.3);
    assert_eq!(clamp01(0.0), 0.0);
    assert_eq!(clamp01(1.0), 1.0);
    assert_eq!(clamp01(f64::INFINITY), 1.0);
    assert_eq!(clamp01(f64::NEG_INFINITY), 0.0);
}

// ---- combinator math, hand-verified (C-1, C-2, C-3) ----

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-12, "expected {b}, got {a}");
}

#[test]
fn weakest_link_basic_is_min() {
    // C-1: node over {0.9, 0.9, 0.3} -> 0.3 exactly.
    let (v, excluded) = combine_values(
        &[Some(0.9), Some(0.9), Some(0.3)],
        TrustCombinator::WeakestLink,
    );
    approx(v, 0.3);
    assert!(!excluded);
}

#[test]
fn noisy_or_basic_hand_computed() {
    // C-2: node over {0.9, 0.9, 0.3} -> 1 - (0.1)(0.1)(0.7) = 0.993.
    let (v, excluded) =
        combine_values(&[Some(0.9), Some(0.9), Some(0.3)], TrustCombinator::NoisyOr);
    approx(v, 0.993);
    assert!(!excluded);
}

#[test]
fn single_upstream_passes_through() {
    // C-3: both combinators pass through the single value.
    for comb in [TrustCombinator::WeakestLink, TrustCombinator::NoisyOr] {
        let (v, excluded) = combine_values(&[Some(0.42)], comb);
        approx(v, 0.42);
        assert!(!excluded);
    }
}

#[test]
fn noisy_or_two_values() {
    // 1 - (1-0.5)(1-0.5) = 1 - 0.25 = 0.75.
    let (v, _) = combine_values(&[Some(0.5), Some(0.5)], TrustCombinator::NoisyOr);
    approx(v, 0.75);
}

#[test]
fn empty_included_set_is_neutral_flagged() {
    // No children at all.
    let (v, excluded) = combine_values(&[], TrustCombinator::WeakestLink);
    approx(v, NEUTRAL);
    assert!(excluded);
    // All children excluded (Ignore).
    let (v, excluded) = combine_values(&[None, None], TrustCombinator::NoisyOr);
    approx(v, NEUTRAL);
    assert!(excluded);
}

#[test]
fn excluded_children_are_dropped_from_combination() {
    // Ignore-excluded (None) children do not affect the combinator.
    let (v, excluded) = combine_values(&[Some(0.9), None, Some(0.3)], TrustCombinator::WeakestLink);
    approx(v, 0.3);
    assert!(!excluded);
}

#[test]
fn combine_clamps_out_of_range_inputs() {
    // Out-of-range / NaN inputs are clamped before combining.
    let (v, _) = combine_values(&[Some(1.5), Some(f64::NAN)], TrustCombinator::WeakestLink);
    // 1.5 -> 1.0, NaN -> 0.0, min = 0.0.
    approx(v, 0.0);
}

#[test]
fn zero_dominates_weakest_link() {
    let (v, _) = combine_values(&[Some(0.0), Some(0.9)], TrustCombinator::WeakestLink);
    approx(v, 0.0);
}

// ---- registry (M2) ----

#[test]
fn registry_default_and_label_override() {
    let reg = TrustRegistry::in_memory();
    // Fresh registry: conservative default, no overrides.
    assert_eq!(reg.default_policy(), TrustPolicy::default());
    assert_eq!(reg.policy_for_label("Person"), TrustPolicy::default());

    // Set a new default.
    let noisy = TrustPolicy::noisy_or(MissingConfidencePolicy::Neutral);
    reg.set_default(noisy).unwrap();
    assert_eq!(reg.default_policy(), noisy);
    // A label with no override inherits the (new) default.
    assert_eq!(reg.policy_for_label("Person"), noisy);

    // Per-label override wins over the default.
    let wl_ignore = TrustPolicy::weakest_link(MissingConfidencePolicy::Ignore);
    reg.set_label("Claim", wl_ignore).unwrap();
    assert_eq!(reg.policy_for_label("Claim"), wl_ignore);
    assert_eq!(reg.policy_for_label("Person"), noisy);

    // Dropping the override reverts to the default.
    reg.drop_label("Claim").unwrap();
    assert_eq!(reg.policy_for_label("Claim"), noisy);
}

#[test]
fn registry_view_sorts_labels() {
    let reg = TrustRegistry::in_memory();
    reg.set_label("Zeta", TrustPolicy::default()).unwrap();
    reg.set_label(
        "Alpha",
        TrustPolicy::noisy_or(MissingConfidencePolicy::Zero),
    )
    .unwrap();
    reg.set_label("Mu", TrustPolicy::default()).unwrap();
    let view = reg.view();
    let labels: Vec<&str> = view.labels.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(labels, vec!["Alpha", "Mu", "Zeta"]);
}

#[test]
fn registry_path_is_none_when_persistence_disabled() {
    let cfg = crate::storage::index_persistence::PersistenceConfig::default();
    assert!(!cfg.enabled);
    assert_eq!(registry_path_for(&cfg), None);
}

#[test]
fn registry_path_is_inside_data_dir() {
    let cfg = crate::storage::index_persistence::PersistenceConfig {
        enabled: true,
        data_dir: PathBuf::from("/var/lib/aletheia/indexes"),
        ..Default::default()
    };
    assert_eq!(
        registry_path_for(&cfg),
        Some(PathBuf::from("/var/lib/aletheia/indexes/trust_policy.json"))
    );
}

#[cfg(feature = "serde")]
#[test]
fn registry_persistence_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trust_policy.json");

    {
        let reg = TrustRegistry::open(Some(path.clone())).unwrap();
        reg.set_default(TrustPolicy::noisy_or(MissingConfidencePolicy::Neutral))
            .unwrap();
        reg.set_label(
            "Claim",
            TrustPolicy::weakest_link(MissingConfidencePolicy::Ignore),
        )
        .unwrap();
    }

    // Reopen: default + override survive the round-trip.
    let reopened = TrustRegistry::open(Some(path)).unwrap();
    assert_eq!(
        reopened.default_policy(),
        TrustPolicy::noisy_or(MissingConfidencePolicy::Neutral)
    );
    assert_eq!(
        reopened.policy_for_label("Claim"),
        TrustPolicy::weakest_link(MissingConfidencePolicy::Ignore)
    );
}

#[cfg(feature = "serde")]
#[test]
fn registry_open_quarantines_corrupt_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trust_policy.json");
    std::fs::write(&path, b"not valid json {{{").unwrap();

    // A corrupt sidecar must NOT brick startup: quarantine + empty (default).
    let reg = TrustRegistry::open(Some(path.clone())).unwrap();
    assert_eq!(reg.default_policy(), TrustPolicy::default());
    assert!(reg.view().labels.is_empty());
    assert!(!path.exists(), "corrupt file was moved aside");
    assert!(
        dir.path().join("trust_policy.json.corrupt").exists(),
        "quarantined file exists"
    );
}

#[cfg(feature = "serde")]
#[test]
fn registry_open_quarantines_future_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trust_policy.json");
    let future = format!(
        r#"{{ "version": {}, "default": {{"combinator":"weakest_link","missing":"zero"}}, "labels": [] }}"#,
        PERSIST_FORMAT_VERSION + 1
    );
    std::fs::write(&path, future.as_bytes()).unwrap();

    let reg = TrustRegistry::open(Some(path.clone())).unwrap();
    assert_eq!(reg.default_policy(), TrustPolicy::default());
    assert!(!path.exists(), "future-version file was moved aside");
    assert!(dir.path().join("trust_policy.json.corrupt").exists());
}

#[cfg(feature = "serde")]
#[test]
fn registry_set_default_rolls_back_on_save_failure() {
    // Point the sidecar at a path whose parent is a *file*, so the atomic
    // write cannot succeed and save() returns Err.
    let dir = tempfile::tempdir().unwrap();
    let blocking_file = dir.path().join("not_a_dir");
    std::fs::write(&blocking_file, b"x").unwrap();
    let bad_path = blocking_file.join("nested").join("trust_policy.json");

    let reg = TrustRegistry::open(Some(bad_path)).unwrap();
    let err = reg.set_default(TrustPolicy::noisy_or(MissingConfidencePolicy::Ignore));
    assert!(err.is_err(), "save failure surfaces as Err");
    // RAM did not diverge: the failed set rolled back to the prior default.
    assert_eq!(reg.default_policy(), TrustPolicy::default());
}

// ---- computed-confidence filter (M5) ----

#[test]
fn filter_inactive_matches_everything() {
    let f = ComputedConfidenceFilter::default();
    assert!(!f.is_active());
    assert!(f.matches(0.0));
    assert!(f.matches(1.0));
    assert_eq!(
        ComputedConfidenceFilter::validated(None, None).unwrap(),
        None
    );
}

#[test]
fn filter_bounds_are_inclusive() {
    let f = ComputedConfidenceFilter::at_least(0.5);
    assert!(f.matches(0.5));
    assert!(f.matches(0.9));
    assert!(!f.matches(0.49));

    let f = ComputedConfidenceFilter::at_most(0.5);
    assert!(f.matches(0.5));
    assert!(!f.matches(0.51));

    let f = ComputedConfidenceFilter::range(0.3, 0.7);
    assert!(f.matches(0.3));
    assert!(f.matches(0.7));
    assert!(!f.matches(0.2));
    assert!(!f.matches(0.8));
}

#[test]
fn filter_validation_rejects_bad_bounds() {
    for bad in [1.5_f64, -0.1, f64::NAN] {
        assert!(matches!(
            ComputedConfidenceFilter::validated(Some(bad), None),
            Err(ComputedConfidenceFilterError::InvalidBound { field: "min", .. })
        ));
    }
    assert!(matches!(
        ComputedConfidenceFilter::validated(Some(0.8), Some(0.2)),
        Err(ComputedConfidenceFilterError::InvertedRange { .. })
    ));
    // A valid range round-trips.
    assert_eq!(
        ComputedConfidenceFilter::validated(Some(0.2), Some(0.8)).unwrap(),
        Some(ComputedConfidenceFilter::range(0.2, 0.8))
    );
}

#[test]
fn registry_ephemeral_in_memory_no_path() {
    let reg = TrustRegistry::in_memory();
    // in_memory registry saves are no-ops and never fail.
    reg.set_default(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    assert_eq!(
        reg.default_policy(),
        TrustPolicy::noisy_or(MissingConfidencePolicy::Zero)
    );
}

/// Characterization of the sidecar load (clone class "registry sidecar
/// load", shared with the snapshot, namespace, tenant and drift-monitor
/// registries): a missing file starts empty with nothing moved, and an
/// unreadable path is quarantined to `*.corrupt`.
#[cfg(feature = "serde")]
#[test]
fn registry_open_missing_is_empty_and_unreadable_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trust_policy.json");
    let corrupt = dir.path().join("trust_policy.json.corrupt");

    let reg = TrustRegistry::open(Some(path.clone())).unwrap();
    assert_eq!(reg.default_policy(), TrustPolicy::default());
    assert!(reg.view().labels.is_empty());
    assert!(!corrupt.exists());

    std::fs::create_dir(&path).unwrap();
    let reg = TrustRegistry::open(Some(path.clone())).unwrap();
    assert_eq!(reg.default_policy(), TrustPolicy::default());
    assert!(reg.view().labels.is_empty());
    assert!(!path.exists(), "unreadable sidecar was moved aside");
    assert!(corrupt.is_dir());
}

/// Characterization of the sidecar write (clone class "registry sidecar
/// write", shared with snapshot, namespace, drift-monitor and tenant
/// registries): a missing parent directory is created, a stale `*.tmp`
/// sibling from a crashed save is replaced and gone afterwards, and a second
/// save overwrites the first.
#[cfg(feature = "serde")]
#[test]
fn sidecar_save_creates_parent_and_replaces_stale_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("missing").join("nested");
    let path = parent.join("trust_policy.json");
    let reg = TrustRegistry::open(Some(path.clone())).unwrap();

    reg.set_default(TrustPolicy::noisy_or(MissingConfidencePolicy::Neutral))
        .unwrap();
    assert!(path.is_file(), "save creates the missing parent directory");

    let stale_tmp = parent.join("trust_policy.tmp");
    std::fs::write(&stale_tmp, b"left by a crashed save").unwrap();
    reg.set_label(
        "Claim",
        TrustPolicy::weakest_link(MissingConfidencePolicy::Ignore),
    )
    .unwrap();
    assert!(!stale_tmp.exists(), "no temp file is left after a save");

    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(on_disk["version"], PERSIST_FORMAT_VERSION);
    assert!(on_disk["labels"].to_string().contains("Claim"));
}
