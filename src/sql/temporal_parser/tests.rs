use super::*;
use crate::core::temporal::Timestamp;

#[test]
fn test_tokenize_keywords() {
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP '1000'";
    let tokens = tokenize_temporal_keywords(sql);

    assert!(tokens.iter().any(|(_, t)| t == &Token::For));
    assert!(tokens.iter().any(|(_, t)| t == &Token::SystemTime));
    assert!(tokens.iter().any(|(_, t)| t == &Token::AsOf));
    assert!(tokens.iter().any(|(_, t)| t == &Token::Timestamp));
    assert!(
        tokens
            .iter()
            .any(|(_, t)| matches!(t, Token::QuotedValue(v) if v == "1000"))
    );
}

#[test]
fn test_extract_system_time_as_of() {
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP '1000000' WHERE age > 21";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes WHERE age > 21");
    assert!(result.system_time.is_some());
    assert!(matches!(
        result.system_time,
        Some(TemporalClause::SystemTimeAsOf(_))
    ));
}

#[test]
fn test_extract_system_time_between() {
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME BETWEEN TIMESTAMP '1000' AND TIMESTAMP '2000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.system_time.is_some());
    assert!(matches!(
        result.system_time,
        Some(TemporalClause::SystemTimeBetween(_))
    ));
}

#[test]
fn test_extract_valid_time_as_of() {
    let sql = "SELECT * FROM nodes FOR VALID_TIME AS OF TIMESTAMP '1000000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.valid_time.is_some());
    assert!(matches!(
        result.valid_time,
        Some(TemporalClause::ValidTimeAsOf(_))
    ));
}

#[test]
fn test_extract_bitemporal() {
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP '2000' FOR VALID_TIME AS OF TIMESTAMP '1500'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.system_time.is_some());
    assert!(result.valid_time.is_some());
}

#[test]
fn test_extract_with_extra_whitespace() {
    let sql = "SELECT * FROM nodes   FOR   SYSTEM_TIME   AS OF   TIMESTAMP  '1000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.system_time.is_some());
}

#[test]
fn test_to_temporal_context_system_time_only() {
    let extracted = ExtractedTemporal {
        cleaned_sql: "SELECT * FROM nodes".to_string(),
        system_time: Some(TemporalClause::SystemTimeAsOf(Timestamp::from(1000))),
        valid_time: None,
    };

    let ctx = extracted.to_temporal_context().unwrap();
    assert!(ctx.is_some());
    let ctx = ctx.unwrap();
    assert!(ctx.as_of_tuple().is_some());
}

#[test]
fn test_to_temporal_context_bitemporal() {
    let extracted = ExtractedTemporal {
        cleaned_sql: "SELECT * FROM nodes".to_string(),
        system_time: Some(TemporalClause::SystemTimeAsOf(Timestamp::from(2000))),
        valid_time: Some(TemporalClause::ValidTimeAsOf(Timestamp::from(1500))),
    };

    let ctx = extracted.to_temporal_context().unwrap();
    assert!(ctx.is_some());
    let ctx = ctx.unwrap();
    assert!(ctx.as_of_tuple().is_some());

    let (vt, tt) = ctx.as_of_tuple().unwrap();
    assert_eq!(vt.wallclock(), 1500);
    assert_eq!(tt.wallclock(), 2000);
}

#[test]
fn test_unsupported_mixed_between_and_as_of() {
    let extracted = ExtractedTemporal {
        cleaned_sql: "SELECT * FROM nodes".to_string(),
        system_time: Some(TemporalClause::SystemTimeBetween(
            crate::core::temporal::TimeRange::new(Timestamp::from(1000), Timestamp::from(2000))
                .unwrap(),
        )),
        valid_time: Some(TemporalClause::ValidTimeAsOf(Timestamp::from(1500))),
    };

    let result = extracted.to_temporal_context();
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::UnsupportedFeature(_))));
}

// ========================================================================
// Edge Case Tests
// ========================================================================

#[test]
fn test_string_literal_with_temporal_keywords() {
    // Temporal keywords inside string literals should NOT be extracted
    let sql = "SELECT * FROM nodes WHERE description = 'FOR SYSTEM_TIME AS OF TIMESTAMP'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(
        result.cleaned_sql,
        "SELECT * FROM nodes WHERE description = 'FOR SYSTEM_TIME AS OF TIMESTAMP'"
    );
    assert!(result.system_time.is_none());
    assert!(result.valid_time.is_none());
}

#[test]
fn test_escaped_quotes_in_string_literals() {
    // SQL with escaped quotes should be handled correctly
    let sql = "SELECT * FROM nodes WHERE name = 'O''Brien' FOR SYSTEM_TIME AS OF TIMESTAMP '1000'";
    let result = extract_temporal_clauses(sql).unwrap();

    // Should extract temporal clause but preserve escaped quotes
    assert!(result.cleaned_sql.contains("O''Brien"));
    assert!(result.system_time.is_some());
}

#[test]
fn test_multiple_spaces_and_newlines() {
    // Parser should handle various whitespace patterns
    let sql = "SELECT   *   FROM   nodes\n  FOR\n  SYSTEM_TIME\n  AS OF\n  TIMESTAMP\n  '1000'\n  WHERE age > 21";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes WHERE age > 21");
    assert!(result.system_time.is_some());
}

#[test]
fn test_tabs_in_temporal_clause() {
    // Should handle tabs as whitespace
    let sql = "SELECT * FROM nodes FOR\tSYSTEM_TIME\tAS OF\tTIMESTAMP\t'1000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.system_time.is_some());
}

#[test]
fn test_temporal_clause_at_end_of_query() {
    // Temporal clause at the very end (no trailing WHERE/ORDER BY)
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP '1000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.system_time.is_some());
}

#[test]
fn test_both_between_clauses_unsupported() {
    // Both SYSTEM_TIME BETWEEN and VALID_TIME BETWEEN should error
    let extracted = ExtractedTemporal {
        cleaned_sql: "SELECT * FROM nodes".to_string(),
        system_time: Some(TemporalClause::SystemTimeBetween(
            crate::core::temporal::TimeRange::new(Timestamp::from(1000), Timestamp::from(2000))
                .unwrap(),
        )),
        valid_time: Some(TemporalClause::ValidTimeBetween(
            crate::core::temporal::TimeRange::new(Timestamp::from(1500), Timestamp::from(2500))
                .unwrap(),
        )),
    };

    let result = extracted.to_temporal_context();
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::UnsupportedFeature(_))));
}

#[test]
fn test_timestamp_with_leading_zeros() {
    // Timestamps with leading zeros should parse correctly
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP '0000001000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.system_time.is_some());
    if let Some(TemporalClause::SystemTimeAsOf(ts)) = result.system_time {
        assert_eq!(ts.wallclock(), 1000);
    } else {
        panic!("Expected SystemTimeAsOf");
    }
}

#[test]
fn test_empty_query_string() {
    // Empty string should return empty result
    let result = extract_temporal_clauses("").unwrap();

    assert_eq!(result.cleaned_sql, "");
    assert!(result.system_time.is_none());
    assert!(result.valid_time.is_none());
}

#[test]
fn test_only_temporal_clause() {
    // Query with only temporal clause (no SELECT)
    let sql = "FOR SYSTEM_TIME AS OF TIMESTAMP '1000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "");
    assert!(result.system_time.is_some());
}

#[test]
fn test_case_insensitive_keywords() {
    // Keywords in different cases should work
    let sql = "SELECT * FROM nodes for system_time as of timestamp '1000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.system_time.is_some());
}

#[test]
fn test_mixed_case_keywords() {
    // Mixed case keywords
    let sql = "SELECT * FROM nodes FoR SyStEm_TiMe As Of TiMeStAmP '1000'";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes");
    assert!(result.system_time.is_some());
}

#[test]
fn test_temporal_context_with_now() {
    // Test that time::now() is used correctly
    let extracted = ExtractedTemporal {
        cleaned_sql: "SELECT * FROM nodes".to_string(),
        system_time: Some(TemporalClause::SystemTimeAsOf(Timestamp::from(1000))),
        valid_time: None,
    };

    let ctx = extracted.to_temporal_context().unwrap();
    assert!(ctx.is_some());

    // Valid time should be set to "now" (non-zero)
    let ctx = ctx.unwrap();
    let (vt, tt) = ctx.as_of_tuple().unwrap();
    assert_eq!(tt.wallclock(), 1000); // System time from clause
    assert!(vt.wallclock() > 0); // Valid time is "now"
}

// ========================================================================
// Malformed Input Tests (Error Handling)
// ========================================================================

#[test]
fn test_error_missing_timestamp_keyword() {
    // FOR SYSTEM_TIME AS OF without TIMESTAMP keyword
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF '1000'";
    let result = extract_temporal_clauses(sql);
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::InvalidTemporalClause(_))));
}

#[test]
fn test_error_missing_timestamp_value() {
    // FOR SYSTEM_TIME AS OF TIMESTAMP without quoted value
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP";
    let result = extract_temporal_clauses(sql);
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::InvalidTemporalClause(_))));
    if let Err(SqlError::InvalidTemporalClause(msg)) = result {
        assert!(msg.contains("requires a quoted timestamp value"));
    }
}

#[test]
fn test_error_between_missing_and() {
    // FOR SYSTEM_TIME BETWEEN without AND keyword
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME BETWEEN TIMESTAMP '1000'";
    let result = extract_temporal_clauses(sql);
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::InvalidTemporalClause(_))));
    if let Err(SqlError::InvalidTemporalClause(msg)) = result {
        assert!(msg.contains("requires AND keyword"));
    }
}

#[test]
fn test_error_between_missing_second_timestamp() {
    // FOR SYSTEM_TIME BETWEEN ... AND without second TIMESTAMP keyword
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME BETWEEN TIMESTAMP '1000' AND";
    let result = extract_temporal_clauses(sql);
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::InvalidTemporalClause(_))));
    if let Err(SqlError::InvalidTemporalClause(msg)) = result {
        assert!(msg.contains("requires TIMESTAMP keyword"));
    }
}

#[test]
fn test_error_between_missing_second_value() {
    // FOR SYSTEM_TIME BETWEEN ... AND TIMESTAMP without second quoted value
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME BETWEEN TIMESTAMP '1000' AND TIMESTAMP";
    let result = extract_temporal_clauses(sql);
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::InvalidTemporalClause(_))));
    if let Err(SqlError::InvalidTemporalClause(msg)) = result {
        assert!(msg.contains("requires a quoted timestamp value"));
    }
}

#[test]
fn test_error_for_system_time_without_as_of_or_between() {
    // FOR SYSTEM_TIME followed by unexpected token
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME WHERE age > 21";
    let result = extract_temporal_clauses(sql);
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::InvalidTemporalClause(_))));
    if let Err(SqlError::InvalidTemporalClause(msg)) = result {
        assert!(msg.contains("must be followed by AS OF or BETWEEN"));
    }
}

#[test]
fn test_error_for_valid_time_incomplete() {
    // FOR VALID_TIME at end of SQL without AS OF or BETWEEN
    let sql = "SELECT * FROM nodes FOR VALID_TIME";
    let result = extract_temporal_clauses(sql);
    assert!(result.is_err());
    assert!(matches!(result, Err(SqlError::InvalidTemporalClause(_))));
    if let Err(SqlError::InvalidTemporalClause(msg)) = result {
        assert!(msg.contains("must be followed by AS OF or BETWEEN"));
    }
}

#[test]
fn test_whitespace_preserved_after_temporal_removal() {
    // Test that whitespace is correctly handled when removing temporal clauses
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP '1000' WHERE age > 21";
    let result = extract_temporal_clauses(sql).unwrap();

    // Should have proper spacing (not "nodesWHERE")
    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes WHERE age > 21");
    assert!(!result.cleaned_sql.contains("nodesWHERE"));
}

#[test]
fn test_multiple_temporal_clauses_whitespace() {
    // Test whitespace handling with both SYSTEM_TIME and VALID_TIME
    let sql = "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP '2000' FOR VALID_TIME AS OF TIMESTAMP '1500' WHERE age > 21";
    let result = extract_temporal_clauses(sql).unwrap();

    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes WHERE age > 21");
    assert!(!result.cleaned_sql.contains("nodesWHERE"));
    assert!(result.system_time.is_some());
    assert!(result.valid_time.is_some());
}
