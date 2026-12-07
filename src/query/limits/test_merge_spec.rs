//! The shared case table for the three `merge_dimension` copies (test-only).
//!
//! Clone class `limits::merge_dimension`: one rule, three copies, in
//! `src/http/config.rs`, `src/mcp/limits.rs`, and `src/query/limits.rs`. The
//! rule is the default / override / ceiling fold documented in
//! `docs/guides/query-resource-limits.md` (Issue #3368). The copies stay
//! separate because each module has its own `LimitDimension` and
//! `LimitOverrideError`, and those types differ on purpose. Each copy's
//! `tests.rs` runs this table, so a copy that drifts fails its own test.
//!
//! The `test_` prefix keeps this test-only file out of the coverage report
//! (`codecov.yml` ignores `**/test_*.rs`).

/// One input to `merge_dimension` and the result every copy must give.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MergeCase {
    /// The server default (`0` = unlimited).
    pub(crate) default_v: u64,
    /// The operator ceiling (`0` = no ceiling).
    pub(crate) ceiling: u64,
    /// The per-call override, if the caller sent one (`0` = unlimited).
    pub(crate) override_v: Option<u64>,
    /// `Ok(effective)`, or `Err((requested, ceiling))` for a rejected override.
    pub(crate) expected: Result<u64, (u64, u64)>,
}

const fn case(
    default_v: u64,
    ceiling: u64,
    override_v: Option<u64>,
    expected: Result<u64, (u64, u64)>,
) -> MergeCase {
    MergeCase {
        default_v,
        ceiling,
        override_v,
        expected,
    }
}

/// Every branch of the rule, with its boundaries.
pub(crate) const MERGE_DIMENSION_SPEC: &[MergeCase] = &[
    // Override present, no ceiling: any override wins, unlimited included.
    case(10, 0, Some(0), Ok(0)),
    case(10, 0, Some(7), Ok(7)),
    case(10, 0, Some(u64::MAX), Ok(u64::MAX)),
    // Override present under a finite ceiling.
    case(80, 100, Some(10), Ok(10)), // below the default: a tighter self-limit
    case(80, 100, Some(90), Ok(90)), // above the default, under the ceiling
    case(80, 100, Some(100), Ok(100)), // exactly the ceiling
    case(80, 100, Some(101), Err((101, 100))),
    case(80, 100, Some(u64::MAX), Err((u64::MAX, 100))),
    case(80, 100, Some(0), Err((0, 100))), // unlimited under a finite ceiling
    case(0, 1, Some(1), Ok(1)),
    // Override absent, no ceiling: the default as it is.
    case(0, 0, None, Ok(0)),
    case(50, 0, None, Ok(50)),
    // Override absent under a finite ceiling: the default, clamped down.
    case(50, 100, None, Ok(50)),
    case(100, 100, None, Ok(100)),
    case(150, 100, None, Ok(100)),
    case(0, 100, None, Ok(100)), // an unlimited default is clamped too
    case(u64::MAX, 1, None, Ok(1)),
];
