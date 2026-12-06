use super::*;

const ALL: [Tri; 3] = [Tri::True, Tri::False, Tri::Null];

fn prop(var: &str) -> CypherExpr {
    CypherExpr::Property {
        variable: var.to_string(),
        property: "v".to_string(),
    }
}

fn eq(var: &str, n: i64) -> CypherExpr {
    CypherExpr::Comparison {
        left: Box::new(prop(var)),
        op: CypherCompOp::Eq,
        right: Box::new(CypherExpr::Value(CypherValue::Int(n))),
    }
}

fn and(a: CypherExpr, b: CypherExpr) -> CypherExpr {
    CypherExpr::And(Box::new(a), Box::new(b))
}

/// Pushdown needs this rule: Kleene `AND` is `True` only if each operand is
/// `True`. This test checks all 3^4 inputs of a 4-way `AND`, in both fold
/// orders.
#[test]
fn kleene_and_is_true_iff_all_true() {
    for a in ALL {
        for b in ALL {
            for c in ALL {
                for d in ALL {
                    let all_true = [a, b, c, d].iter().all(|t| *t == Tri::True);
                    let left = a.and(b).and(c).and(d);
                    let right = a.and(b.and(c.and(d)));
                    assert_eq!(left == Tri::True, all_true);
                    assert_eq!(right == Tri::True, all_true);
                }
            }
        }
    }
}

/// Parse a `MATCH` statement into its patterns and `WHERE` clause.
fn parse_match(query: &str) -> (Vec<CypherPattern>, Option<CypherExpr>) {
    match super::super::parser::CypherParser::parse(query) {
        Ok(CypherStatement::Match {
            pattern,
            where_clause,
            ..
        }) => (pattern, where_clause),
        other => panic!("not a MATCH statement: {other:?}"),
    }
}

#[test]
fn split_conjuncts_flattens_and_through_parentheses() {
    let (a1, b2, c3) = (eq("a", 1), eq("b", 2), eq("c", 3));
    let expr = and(
        CypherExpr::Grouped(Box::new(and(a1.clone(), b2.clone()))),
        c3.clone(),
    );
    let mut out = Vec::new();
    split_conjuncts(&expr, &mut out);
    assert_eq!(out, vec![&a1, &b2, &c3]);
}

#[test]
fn split_conjuncts_keeps_or_and_not_whole() {
    let or = CypherExpr::Or(Box::new(eq("a", 1)), Box::new(eq("b", 2)));
    let not = CypherExpr::Not(Box::new(and(eq("a", 1), eq("b", 2))));
    for expr in [or, not] {
        let mut out = Vec::new();
        split_conjuncts(&expr, &mut out);
        assert_eq!(out, vec![&expr]);
    }
}

/// The differential proptest uses `AND a.t` to get the post-filter. This
/// test makes sure that a bare property still disables pushdown.
#[test]
fn bare_property_conjunct_disables_pushdown() {
    let (pattern, predicate) = parse_match("MATCH (a)-[r]->(b) WHERE a.v = 1 AND a.t RETURN a");
    let params = HashMap::new();
    let plan = plan_where(predicate.as_ref(), &pattern, &params);
    assert!(matches!(plan, WhereFilter::Post(_)));

    let (pattern, predicate) = parse_match("MATCH (a)-[r]->(b) WHERE a.v = 1 AND r.w > 2 RETURN a");
    match plan_where(predicate.as_ref(), &pattern, &params) {
        WhereFilter::Push(push) => {
            assert!(push.constant.is_empty());
            assert_eq!(push.bound.len(), 2);
        }
        _ => panic!("expected pushdown"),
    }
}

#[test]
fn check_params_finds_unbound_pattern_and_where_params() {
    let mut params = HashMap::new();
    params.insert("p".to_string(), CypherParameterValue::Int(1));
    for query in [
        "MATCH (a {k: $q}), (b) RETURN a",
        "MATCH (a)-[r {w: $q}]->(b) RETURN a",
        "MATCH (a), (b) WHERE a.v IN [1, $q] RETURN a",
    ] {
        let (pattern, predicate) = parse_match(query);
        let result = check_params(&pattern, predicate.as_ref(), &params);
        assert!(
            matches!(result, Err(CypherError::ParameterError(ref m)) if m.contains("$q")),
            "{query}: {result:?}"
        );
    }
    let (pattern, predicate) = parse_match("MATCH (a {k: $p}) WHERE a.v = $p RETURN a");
    assert!(check_params(&pattern, predicate.as_ref(), &params).is_ok());
}

#[test]
fn infallible_check_accepts_safe_shapes_only() {
    let declared: HashSet<&str> = ["a", "b"].into_iter().collect();
    let mut params = HashMap::new();
    params.insert("p".to_string(), CypherParameterValue::Int(1));
    let ok = |e: &CypherExpr| predicate_is_infallible(e, &declared, &params);

    assert!(ok(&eq("a", 1)));
    assert!(ok(&CypherExpr::IsNull(Box::new(prop("b")))));
    assert!(ok(&CypherExpr::Value(CypherValue::Bool(true))));
    assert!(ok(&CypherExpr::Comparison {
        left: Box::new(prop("a")),
        op: CypherCompOp::Lt,
        right: Box::new(CypherExpr::Value(CypherValue::Parameter("p".into()))),
    }));

    // Undeclared variable, unbound parameter, bare property, bare variable.
    assert!(!ok(&eq("z", 1)));
    assert!(!ok(&CypherExpr::Comparison {
        left: Box::new(prop("a")),
        op: CypherCompOp::Eq,
        right: Box::new(CypherExpr::Value(CypherValue::Parameter("q".into()))),
    }));
    assert!(!ok(&prop("a")));
    assert!(!ok(&CypherExpr::Variable("a".into())));
    // An unsafe leaf inside OR, and an unbound parameter inside IN.
    assert!(!ok(&CypherExpr::Or(
        Box::new(eq("a", 1)),
        Box::new(CypherExpr::Variable("b".into())),
    )));
    assert!(!ok(&CypherExpr::In {
        expr: Box::new(prop("a")),
        values: vec![CypherExpr::Value(CypherValue::Parameter("q".into()))],
    }));
}

#[test]
fn collect_read_vars_lists_each_variable() {
    let expr = and(eq("a", 1), CypherExpr::Not(Box::new(eq("b", 2))));
    let mut out = Vec::new();
    collect_read_vars(&expr, &mut out);
    assert_eq!(out, vec!["a", "b"]);
}
