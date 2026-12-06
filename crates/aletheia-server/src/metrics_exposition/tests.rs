use super::*;

/// A snapshot with a distinct value in every field, so the renderer's
/// field→family wiring is pinned (a swapped field would flip a value).
fn distinct_snapshot() -> MetricsSnapshot {
    MetricsSnapshot {
        lock_poison_count: 1,
        timestamp_violations: 2,
        wal_checksum_failures: 3,
        write_conflicts: 4,
        error_storage_total: 5,
        error_temporal_total: 6,
        error_query_total: 7,
        error_transaction_total: 8,
        error_vector_total: 9,
        error_io_total: 10,
        error_other_total: 11,
        transaction_commits_total: 12,
        changefeed_subscriptions_active: 13,
        changefeed_quota_rejections_total: 14,
    }
}

#[test]
fn content_type_is_prometheus_004() {
    assert_eq!(PROMETHEUS_CONTENT_TYPE, "text/plain; version=0.0.4");
}

#[test]
fn render_has_help_type_and_samples_for_every_family() {
    let body = render_prometheus(&distinct_snapshot());

    // Each family carries HELP + TYPE + at least one sample.
    for name in [
        PROM_ERRORS,
        PROM_WRITE_CONFLICTS,
        PROM_CRITICAL_EVENTS,
        PROM_TRANSACTION_COMMITS,
        PROM_CHANGEFEED_ACTIVE,
        PROM_CHANGEFEED_QUOTA_REJECTIONS,
    ] {
        assert!(
            body.contains(&format!("# HELP {name} ")),
            "missing HELP for {name}"
        );
    }
    // Counters carry `# TYPE … counter`; the changefeed gauge carries gauge.
    for name in [
        PROM_ERRORS,
        PROM_WRITE_CONFLICTS,
        PROM_CRITICAL_EVENTS,
        PROM_TRANSACTION_COMMITS,
        PROM_CHANGEFEED_QUOTA_REJECTIONS,
    ] {
        assert!(
            body.contains(&format!("# TYPE {name} counter")),
            "missing TYPE for {name}"
        );
    }
    assert!(
        body.contains(&format!("# TYPE {PROM_CHANGEFEED_ACTIVE} gauge")),
        "changefeed active must be a gauge"
    );
}

#[test]
fn render_wires_each_field_to_the_right_labelled_sample() {
    let body = render_prometheus(&distinct_snapshot());

    // errors{category=…}
    assert!(body.contains(&format!("{PROM_ERRORS}{{category=\"storage\"}} 5")));
    assert!(body.contains(&format!("{PROM_ERRORS}{{category=\"temporal\"}} 6")));
    assert!(body.contains(&format!("{PROM_ERRORS}{{category=\"query\"}} 7")));
    assert!(body.contains(&format!("{PROM_ERRORS}{{category=\"transaction\"}} 8")));
    assert!(body.contains(&format!("{PROM_ERRORS}{{category=\"vector\"}} 9")));
    assert!(body.contains(&format!("{PROM_ERRORS}{{category=\"io\"}} 10")));
    assert!(body.contains(&format!("{PROM_ERRORS}{{category=\"other\"}} 11")));

    // critical_events{event=…}
    assert!(body.contains(&format!(
        "{PROM_CRITICAL_EVENTS}{{event=\"lock_poison\"}} 1"
    )));
    assert!(body.contains(&format!(
        "{PROM_CRITICAL_EVENTS}{{event=\"timestamp_violation\"}} 2"
    )));
    assert!(body.contains(&format!(
        "{PROM_CRITICAL_EVENTS}{{event=\"wal_checksum_failure\"}} 3"
    )));

    // unlabelled scalars
    assert!(body.contains(&format!("{PROM_WRITE_CONFLICTS} 4")));
    assert!(body.contains(&format!("{PROM_TRANSACTION_COMMITS} 12")));
    assert!(body.contains(&format!("{PROM_CHANGEFEED_ACTIVE} 13")));
    assert!(body.contains(&format!("{PROM_CHANGEFEED_QUOTA_REJECTIONS} 14")));
}

#[test]
fn no_metric_name_contains_a_dot() {
    let body = render_prometheus(&distinct_snapshot());
    for line in body.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let name = line
            .split_once('{')
            .map_or(line.split(' ').next().unwrap_or(""), |(n, _)| n);
        assert!(
            !name.contains('.'),
            "sanitized name must have no dot: {name}"
        );
    }
}

#[test]
fn labels_are_bounded_enums_only_no_secrets() {
    use std::collections::BTreeSet;

    let body = render_prometheus(&distinct_snapshot());

    // Denylist (kept): no secret-y substring may appear.
    for forbidden in ["principal", "api_key", "token", "key_prefix", "role="] {
        assert!(
            !body.contains(forbidden),
            "exposition must not emit a {forbidden:?} label"
        );
    }

    // Allowlist (stronger): parse the label KEYS off every sample line and
    // assert the set is a subset of the two bounded process-wide enums, and
    // that the total series count is exactly 14 (7 error categories + 3
    // critical events + 4 unlabeled scalars — write_conflicts,
    // transaction_commits, and the two Issue #3678 changefeed aggregates). The
    // changefeed aggregates are deliberately UNLABELED (no `principal` label),
    // so the bounded-key allowlist is unchanged. A future edit that wires in an
    // extra label (e.g. the unused `METRIC_LABEL_DURABILITY_MODE` /
    // `METRIC_LABEL_STATUS`) fails here.
    let allowed: BTreeSet<&str> = ["category", "event"].into_iter().collect();
    let mut keys: BTreeSet<String> = BTreeSet::new();
    let mut series = 0usize;
    for line in body.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        series += 1;
        if let Some(open) = line.find('{') {
            let close = line.find('}').expect("labelled sample closes its brace");
            for pair in line[open + 1..close].split(',') {
                if pair.trim().is_empty() {
                    continue;
                }
                let key = pair.split('=').next().expect("label pair has a key").trim();
                keys.insert(key.to_string());
            }
        }
    }
    assert!(
        keys.iter().all(|k| allowed.contains(k.as_str())),
        "emitted label keys {keys:?} must be a subset of {allowed:?}"
    );
    assert_eq!(
        series, 14,
        "render must emit exactly 14 time series (7 error categories + 3 critical events + 4 scalars)"
    );
}
