use super::*;
use crate::index::adjacency_maintenance::MaintenanceHold;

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

/// Plan `query`, which must route to this evaluator, and run it under
/// `limits`.
fn run_limited(
    db: &AletheiaDB,
    query: &str,
    limits: &QueryResourceLimits,
) -> Result<QueryResults, CypherError> {
    match crate::cypher::plan_cypher(query).expect("plans") {
        crate::cypher::CypherExecution::MultiPattern { statement, params } => {
            evaluate_limited(db, &statement, &params, limits)
        }
        _ => panic!("{query} did not route to the multi-variable evaluator"),
    }
}

/// A triangle: three nodes, three edges.
fn triangle(db: &AletheiaDB) {
    use crate::core::property::PropertyMap;
    let ids: Vec<NodeId> = (0..3)
        .map(|_| db.create_node("T", PropertyMap::new()).expect("node"))
        .collect();
    for (a, b) in [(0, 1), (1, 2), (2, 0)] {
        db.create_edge(ids[a], ids[b], "R", PropertyMap::new())
            .expect("edge");
    }
}

#[test]
fn a_passed_deadline_stops_the_match() {
    let db = AletheiaDB::new().expect("db");
    triangle(&db);
    let limits = QueryResourceLimits {
        deadline: Some(Instant::now() - std::time::Duration::from_millis(1)),
        max_rows: None,
        max_memory_bytes: None,
    };
    match run_limited(&db, "MATCH (a)-[]-(b) RETURN a, b", &limits) {
        Err(CypherError::ResourceExhausted {
            dimension,
            retriable,
            ..
        }) => {
            assert_eq!(dimension, "wall_clock_timeout");
            assert!(retriable);
        }
        Err(other) => panic!("expected a wall-clock breach, got {other:?}"),
        Ok(_) => panic!("expected a wall-clock breach, got rows"),
    }
    assert_eq!(db.query_limit_counters().wall_clock_timeout, 1);
}

#[test]
fn no_deadline_runs_the_match() {
    let db = AletheiaDB::new().expect("db");
    triangle(&db);
    let rows = run_limited(
        &db,
        "MATCH (a)-[]-(b) RETURN a, b",
        &QueryResourceLimits::unlimited(),
    )
    .expect("runs")
    .collect_all()
    .expect("rows");
    // Each edge, in both directions.
    assert_eq!(rows.len(), 6);
}

/// The cap applies inside the first pattern: the triangle has 6 one-hop
/// trails, so a cap of 5 refuses the match.
#[test]
fn the_binding_cap_applies_inside_the_first_pattern() {
    use crate::config::{AletheiaDBConfig, HistoricalConfigBuilder};
    let dir = tempfile::tempdir().unwrap();
    let mut config = AletheiaDBConfig::builder()
        .historical(
            HistoricalConfigBuilder::new()
                .max_schema_as_of_entities(5)
                .build(),
        )
        .build();
    config.wal.wal_dir = dir.path().join("wal");
    let db = AletheiaDB::with_unified_config(config).expect("db");
    triangle(&db);
    match run_limited(
        &db,
        "MATCH (a)-[]-(b) RETURN a, b",
        &QueryResourceLimits::unlimited(),
    ) {
        Err(CypherError::UnsupportedFeature(message)) => {
            assert!(
                message.contains("exceeds 5 intermediate bindings"),
                "{message}"
            );
        }
        Err(other) => panic!("expected the cap error, got {other:?}"),
        Ok(_) => panic!("expected the cap error, got rows"),
    }
}

/// Parse a `MATCH` statement into its patterns, `WHERE` and `RETURN` clauses.
fn parse_match_return(query: &str) -> (Vec<CypherPattern>, Option<CypherExpr>, CypherReturn) {
    match super::super::parser::CypherParser::parse(query) {
        Ok(CypherStatement::Match {
            pattern,
            where_clause,
            return_clause,
            ..
        }) => (pattern, where_clause, return_clause),
        other => panic!("not a MATCH statement: {other:?}"),
    }
}

/// The evaluator resolves the keys that `WHERE`, `RETURN` and `ORDER BY`
/// read once per statement, so each property read skips the interner.
#[test]
fn statement_keys_resolve_where_return_and_order_by() {
    use crate::core::property::PropertyMapBuilder;
    let db = AletheiaDB::new().expect("db");
    let props = PropertyMapBuilder::new()
        .insert("mp_rk_where", 1_i64)
        .insert("mp_rk_in", 2_i64)
        .insert("mp_rk_ret", 3_i64)
        .insert("mp_rk_ord", 4_i64)
        .build();
    let a = db.create_node("K", props.clone()).expect("node");
    let b = db.create_node("K", props).expect("node");
    db.create_edge(
        a,
        b,
        "R",
        PropertyMapBuilder::new()
            .insert("mp_rk_edge", 5_i64)
            .build(),
    )
    .expect("edge");

    let (pattern, where_clause, ret) = parse_match_return(
        "MATCH (a:K)-[r:R]->(b:K) WHERE a.mp_rk_where = 1 AND NOT (b.mp_rk_in IN [7]) \
         RETURN b.mp_rk_ret, r.mp_rk_edge ORDER BY a.mp_rk_ord",
    );
    let params = HashMap::new();
    let mut eval = MultiEval::new(
        &db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    assert!(eval.keys.is_resolved("mp_rk_where"));
    assert!(eval.keys.is_resolved("mp_rk_in"));
    assert!(!eval.keys.is_resolved("mp_rk_ret"));

    eval.resolve_return_keys(&ret);
    for key in ["mp_rk_ret", "mp_rk_edge", "mp_rk_ord"] {
        assert!(eval.keys.is_resolved(key), "{key} not resolved");
    }

    let rows = run_limited(
        &db,
        "MATCH (a:K)-[r:R]->(b:K) WHERE a.mp_rk_where = 1 AND NOT (b.mp_rk_in IN [7]) \
         RETURN b.mp_rk_ret, r.mp_rk_edge ORDER BY a.mp_rk_ord",
        &QueryResourceLimits::unlimited(),
    )
    .expect("runs")
    .collect_all()
    .expect("rows");
    assert_eq!(rows.len(), 1);
    let columns = rows[0].columns.clone().expect("scalar columns");
    assert_eq!(
        columns,
        vec![
            ("b.mp_rk_ret".to_string(), PropertyValue::Int(3)),
            ("r.mp_rk_edge".to_string(), PropertyValue::Int(5)),
        ]
    );
}

/// A key that no entity carried when the statement was planned is not
/// resolved. Once a write interns it, the matcher still reads it through the
/// interner fallback.
#[test]
fn a_key_interned_after_planning_still_matches() {
    use crate::core::property::PropertyMapBuilder;
    let db = AletheiaDB::new().expect("db");
    let (pattern, where_clause) = parse_match("MATCH (n:Late) WHERE n.mp_rk_late_key = 9 RETURN n");
    let params = HashMap::new();
    let eval = MultiEval::new(
        &db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    assert!(!eval.keys.is_resolved("mp_rk_late_key"));

    db.create_node(
        "Late",
        PropertyMapBuilder::new()
            .insert("mp_rk_late_key", 9_i64)
            .build(),
    )
    .expect("node");
    let env = eval.match_env(&pattern).expect("matches");
    assert_eq!(env.len(), 1);
}

/// Parse a `MATCH ... WHERE <predicate>` statement and return its predicate.
fn parse_where(query: &str) -> CypherExpr {
    parse_match(query).1.expect("has a WHERE clause")
}

/// A binding of `a`, `b` (nodes) and `r` (the edge `a -> b`) for evaluating
/// predicates directly.
fn operand_binding(db: &AletheiaDB) -> Binding {
    use crate::core::property::PropertyMapBuilder;
    let a = db
        .create_node(
            "Op",
            PropertyMapBuilder::new()
                .insert("name", "Ada")
                .insert("age", 36_i64)
                .insert("score", 2.5_f64)
                .insert("active", true)
                .insert("gone", PropertyValue::Null)
                .build(),
        )
        .expect("a");
    let b = db
        .create_node(
            "Op",
            PropertyMapBuilder::new()
                .insert("name", "Ada")
                .insert("age", 40_i64)
                .build(),
        )
        .expect("b");
    let r = db
        .create_edge(
            a,
            b,
            "KNOWS",
            PropertyMapBuilder::new().insert("since", 2020_i64).build(),
        )
        .expect("r");
    vec![
        (
            "a".to_string(),
            EntityResult::Node(db.get_node(a).expect("get a")),
        ),
        (
            "b".to_string(),
            EntityResult::Node(db.get_node(b).expect("get b")),
        ),
        (
            "r".to_string(),
            EntityResult::Edge(db.get_edge(r).expect("get r")),
        ),
    ]
}

/// A stored node or edge property is borrowed from the binding; only a
/// literal or a synthesized edge field is owned. The predicate path runs
/// `eval_operand` for every candidate, so a clone here costs one
/// `PropertyValue` clone and drop per node (Bolt, `bolt_cypher_workload`).
#[test]
fn eval_operand_borrows_stored_properties() {
    let db = AletheiaDB::new().expect("db");
    let binding = operand_binding(&db);
    let (pattern, where_clause) =
        parse_match("MATCH (a)-[r]->(b) WHERE a.age = 36 AND r.since = 2020 RETURN a");
    let params = HashMap::new();
    let eval = MultiEval::new(
        &db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");

    let node_prop = CypherExpr::Property {
        variable: "a".to_string(),
        property: "age".to_string(),
    };
    let edge_prop = CypherExpr::Property {
        variable: "r".to_string(),
        property: "since".to_string(),
    };
    let edge_type = CypherExpr::Property {
        variable: "r".to_string(),
        property: "type".to_string(),
    };
    let stored_null = CypherExpr::Property {
        variable: "a".to_string(),
        property: "gone".to_string(),
    };
    let literal = CypherExpr::Value(CypherValue::Int(36));

    let got = eval.eval_operand(&node_prop, &binding).expect("node prop");
    assert!(matches!(got, Some(Cow::Borrowed(PropertyValue::Int(36)))));
    let got = eval.eval_operand(&edge_prop, &binding).expect("edge prop");
    assert!(matches!(got, Some(Cow::Borrowed(PropertyValue::Int(2020)))));
    let got = eval.eval_operand(&edge_type, &binding).expect("edge type");
    assert!(matches!(&got, Some(Cow::Owned(PropertyValue::String(s))) if &**s == "KNOWS"));
    assert!(
        eval.eval_operand(&stored_null, &binding)
            .expect("null")
            .is_none()
    );
    let got = eval.eval_operand(&literal, &binding).expect("literal");
    assert!(matches!(got, Some(Cow::Owned(PropertyValue::Int(36)))));
    // The owned form used by projection and ORDER BY matches.
    assert_eq!(
        eval.eval_value(&node_prop, &binding).expect("owned"),
        Some(PropertyValue::Int(36))
    );
}

/// The statement's own literals and parameters are converted once and then
/// borrowed; each is found as itself, not as another literal.
#[test]
fn statement_literals_are_borrowed() {
    let db = AletheiaDB::new().expect("db");
    let binding = operand_binding(&db);
    let (pattern, where_clause) = parse_match(
        "MATCH (a {name: 'Ada'})-[r]->(b) WHERE a.age = 36 AND b.name = $p AND a.gone = null \
         RETURN a",
    );
    let params = HashMap::from([(
        "p".to_string(),
        CypherParameterValue::String("Bob".to_string()),
    )]);
    let eval = MultiEval::new(
        &db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    let mut values = Vec::new();
    collect_literals(where_clause.as_ref().expect("where"), &mut values);
    values.extend(pattern_properties(&pattern).map(|(_, value)| value));
    let want = [
        PropertyValue::Int(36),
        PropertyValue::String("Bob".into()),
        PropertyValue::Null,
        PropertyValue::String("Ada".into()),
    ];
    assert_eq!(values.len(), want.len());
    for (value, want) in values.into_iter().zip(&want) {
        let got = eval.literal(value).expect("bound");
        assert!(matches!(&got, Cow::Borrowed(v) if *v == want), "{want:?}");
        // A null literal reads as null, borrowed or not.
        let operand = CypherExpr::Value(value.clone());
        let got = eval.eval_operand(&operand, &binding).expect("operand");
        assert_eq!(got.is_none(), matches!(want, PropertyValue::Null));
    }
}

/// An `IN` list longer than the literal table still tests every element.
#[test]
fn literals_past_the_table_bound_still_match() {
    use crate::core::property::PropertyMapBuilder;
    let db = AletheiaDB::new().expect("db");
    for i in 0..20_i64 {
        let props = PropertyMapBuilder::new().insert("mp_lit", i).build();
        db.create_node("Lit", props).expect("node");
    }
    let last = i64::try_from(ResolvedLiterals::MAX_LITERALS).expect("small") + 3;
    let list = (0..=last).map(|i| i.to_string()).collect::<Vec<_>>();
    let (pattern, where_clause) = parse_match(&format!(
        "MATCH (n:Lit) WHERE n.mp_lit IN [{}] AND n.mp_lit >= {last} RETURN n",
        list.join(", ")
    ));
    let params = HashMap::new();
    let eval = MultiEval::new(
        &db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    assert_eq!(eval.literals.0.len(), ResolvedLiterals::MAX_LITERALS);
    assert_eq!(eval.match_env(&pattern).expect("matches").len(), 1);
}

/// The scan and the index probe return only the nodes that pass the pushed
/// conjuncts on the first node, so a node that fails them is never cloned
/// into the candidate list (Bolt, `bolt_cypher_workload`).
#[test]
fn first_node_candidates_pass_the_pushed_conjuncts() {
    use crate::core::property::PropertyMapBuilder;
    let db = AletheiaDB::new().expect("db");
    for i in 0..30_i64 {
        let props = PropertyMapBuilder::new()
            .insert("k", i)
            .insert("tag", if i % 2 == 0 { "even" } else { "odd" })
            .build();
        db.create_node("Cand", props).expect("node");
    }
    let (pattern, where_clause) = parse_match(
        "MATCH (n:Cand)-[:R]->(m) WHERE n.tag = 'odd' AND n.k < 6 AND m.k = 1 RETURN n",
    );
    let Some(CypherPatternElement::Node(first)) = pattern[0].elements.first() else {
        panic!("starts with a node");
    };
    let params = HashMap::new();
    let eval = MultiEval::new(
        &db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    let keys = |nodes: Vec<Node>| {
        let mut keys: Vec<i64> = nodes
            .iter()
            .filter_map(|n| n.get_property("k").and_then(PropertyValue::as_int))
            .collect();
        keys.sort_unstable();
        keys
    };
    assert!(eval.index_anchors(first).is_empty());
    assert_eq!(
        keys(
            eval.first_node_candidates(&pattern[0], first)
                .expect("scan")
        ),
        [1, 3, 5]
    );

    db.current
        .enable_property_index("Cand", "tag")
        .expect("index");
    assert_eq!(eval.index_anchors(first).len(), 1);
    assert_eq!(
        keys(
            eval.first_node_candidates(&pattern[0], first)
                .expect("probe")
        ),
        [1, 3, 5]
    );
}

/// Every predicate shape that reads its operands through `eval_operand`
/// keeps its three-valued result.
#[test]
fn borrowed_operands_keep_predicate_results() {
    let db = AletheiaDB::new().expect("db");
    let binding = operand_binding(&db);
    let params = HashMap::new();
    let (pattern, _) = parse_match("MATCH (a)-[r]->(b) RETURN a");
    let eval = MultiEval::new(&db, &params, &pattern, None, MatchKind::Read, None).expect("plans");
    let cases: [(&str, Tri); 16] = [
        ("a.age = 36", Tri::True),
        ("a.age < b.age", Tri::True),
        ("a.name = b.name", Tri::True),
        ("a.name <> 'Ada'", Tri::False),
        ("a.score = 2.5", Tri::True),
        ("a.age = 36.0", Tri::True),
        ("a.age > 'x'", Tri::Null),
        ("a.gone = 1", Tri::Null),
        ("a.missing = 1", Tri::Null),
        ("a.gone IS NULL", Tri::True),
        ("a.age IS NOT NULL", Tri::True),
        ("a.age IN [1, b.age, 36]", Tri::True),
        ("a.age IN [1, a.gone]", Tri::Null),
        ("a.active", Tri::True),
        ("r.since >= 2020 AND r.type = 'KNOWS'", Tri::True),
        ("a.name STARTS WITH 'Ad'", Tri::True),
    ];
    for (predicate, want) in cases {
        let expr = parse_where(&format!("MATCH (a)-[r]->(b) WHERE {predicate} RETURN a"));
        let got = eval.eval_predicate(&expr, &binding).expect(predicate);
        assert_eq!(got, want, "{predicate}");
    }
}

#[test]
fn return_infallible_check_accepts_safe_shapes_only() {
    let mut params = HashMap::new();
    params.insert("p".to_string(), CypherParameterValue::Int(1));
    let ok = |query: &str| {
        let (pattern, _, ret) = parse_match_return(query);
        return_is_infallible(&ret, &pattern, &params)
    };

    assert!(ok("MATCH (a)-[r]->(b) RETURN *"));
    assert!(ok(
        "MATCH (a)-[r]->(b) RETURN a, r AS rel, b.name, a.k AS k, $p, 1"
    ));

    // Undeclared variable or property, unbound parameter, function call.
    assert!(!ok("MATCH (a)-[r]->(b) RETURN z"));
    assert!(!ok("MATCH (a)-[r]->(b) RETURN a, z AS zz"));
    assert!(!ok("MATCH (a)-[r]->(b) RETURN z.name"));
    assert!(!ok("MATCH (a)-[r]->(b) RETURN a, $q"));
    assert!(!ok("MATCH (a)-[r]->(b) RETURN toUpper(a.name)"));
}

/// Projection after `LIMIT` must not hide a projection error: a `RETURN` that
/// fails still fails when `LIMIT 0` or a large `SKIP` returns no row.
#[test]
fn a_failing_return_still_fails_under_limit_and_skip() {
    let db = AletheiaDB::new().expect("db");
    triangle(&db);
    let limits = db.default_query_limits();
    for query in [
        "MATCH (a:T)-[:R]->(b:T) RETURN a, z.name LIMIT 0",
        "MATCH (a:T)-[:R]->(b:T) RETURN a, z ORDER BY a.k SKIP 100",
    ] {
        match run_limited(&db, query, &limits) {
            Err(CypherError::SemanticError(_)) => {}
            Err(other) => panic!("{query}: unexpected error {other:?}"),
            Ok(_) => panic!("{query}: expected an error, got rows"),
        }
    }
}

/// A graph of `P` nodes with `name` and a tie-heavy `k`, joined by the
/// distinct `R` edges in `edges`.
///
/// The background worker sorts the edges of a node when it compacts them. Tied
/// rows then change places, so a compaction between two queries makes their
/// row orders differ. Keep the returned hold until the last query has run.
fn order_graph(ks: &[Option<i64>], edges: &[(usize, usize)]) -> (AletheiaDB, [MaintenanceHold; 2]) {
    use crate::core::property::PropertyMapBuilder;
    let db = AletheiaDB::new().expect("db");
    let hold = db.current.hold_adjacency_maintenance();
    let ids: Vec<NodeId> = ks
        .iter()
        .enumerate()
        .map(|(i, k)| {
            let mut props = PropertyMapBuilder::new().insert("name", format!("P{i}"));
            if let Some(k) = k {
                props = props.insert("k", *k);
            }
            db.create_node("P", props.build()).expect("node")
        })
        .collect();
    let mut seen = HashSet::new();
    for &(a, b) in edges {
        let (a, b) = (a % ids.len(), b % ids.len());
        if seen.insert((a, b)) {
            db.create_edge(ids[a], ids[b], "R", PropertyMapBuilder::new().build())
                .expect("edge");
        }
    }
    (db, hold)
}

/// Run `query` on the multi-variable evaluator and render each row.
fn rendered_rows(db: &AletheiaDB, query: &str) -> Vec<String> {
    let limits = db.default_query_limits();
    run_limited(db, query, &limits)
        .and_then(|r| {
            r.collect_all()
                .map_err(|e| CypherError::SemanticError(e.to_string()))
        })
        .unwrap_or_else(|e| panic!("{query}: {e:?}"))
        .iter()
        .map(|row| format!("{row:?}"))
        .collect()
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

    /// Late projection (sort, skip and limit the bindings, then project)
    /// returns the same rows, in the same order, as projecting first.
    /// `DISTINCT` forces the project-first path; every row is unique (it
    /// returns both endpoints of a distinct edge), so it removes nothing.
    #[test]
    fn late_projection_matches_project_first(
        ks in proptest::collection::vec(proptest::option::of(0i64..4), 1..10),
        edges in proptest::collection::vec((0usize..10, 0usize..10), 0..30),
        order in proptest::sample::select(vec![
            "",
            "ORDER BY b.k",
            "ORDER BY b.k DESC",
            "ORDER BY b.k DESC, a.k",
            "ORDER BY a.k, b.name DESC",
        ]),
        skip in proptest::option::of(0usize..6),
        limit in proptest::option::of(0usize..8),
    ) {
        let (db, _hold) = order_graph(&ks, &edges);
        let mut tail = order.to_string();
        if let Some(s) = skip {
            tail.push_str(&format!(" SKIP {s}"));
        }
        if let Some(l) = limit {
            tail.push_str(&format!(" LIMIT {l}"));
        }
        let ret = "a, b.name, b.k AS bk";
        let late = rendered_rows(&db, &format!("MATCH (a:P)-[:R]->(b:P) RETURN {ret} {tail}"));
        let first =
            rendered_rows(&db, &format!("MATCH (a:P)-[:R]->(b:P) RETURN DISTINCT {ret} {tail}"));
        proptest::prop_assert_eq!(late, first);
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

    /// `ORDER BY ... SKIP s LIMIT n` returns rows `s..s + n` of the same
    /// statement without `SKIP` and `LIMIT` (Ledger, top-N `ORDER BY`).
    ///
    /// The keys have few values and nulls, so most rows tie on the keys:
    /// tied rows must come back in the order the full stable sort gives
    /// them. Up to 60 rows, so a small `LIMIT` keeps far fewer rows than the
    /// match produces.
    #[test]
    fn order_by_limit_returns_a_slice_of_the_full_sort(
        ks in proptest::collection::vec(proptest::option::of(0i64..4), 1..14),
        edges in proptest::collection::vec((0usize..14, 0usize..14), 0..60),
        order in proptest::sample::select(vec![
            "ORDER BY b.k",
            "ORDER BY b.k DESC",
            "ORDER BY a.k DESC, b.k",
            "ORDER BY a.k, b.name DESC",
            "ORDER BY b.name",
        ]),
        skip in proptest::option::of(0usize..10),
        limit in proptest::option::of(0usize..12),
        distinct in proptest::bool::ANY,
    ) {
        let (db, _hold) = order_graph(&ks, &edges);
        let ret = if distinct { "DISTINCT a, b, b.k AS bk" } else { "a, b, b.k AS bk" };
        let base = format!("MATCH (a:P)-[:R]->(b:P) RETURN {ret} {order}");
        let full = rendered_rows(&db, &base);
        let mut tail = String::new();
        if let Some(s) = skip {
            tail.push_str(&format!(" SKIP {s}"));
        }
        if let Some(l) = limit {
            tail.push_str(&format!(" LIMIT {l}"));
        }
        let limited = rendered_rows(&db, &format!("{base}{tail}"));
        let expected: Vec<String> = full
            .into_iter()
            .skip(skip.unwrap_or(0))
            .take(limit.unwrap_or(usize::MAX))
            .collect();
        proptest::prop_assert_eq!(limited, expected);
    }
}

// -- Top-N ORDER BY (Ledger, ledger_cypher_multivar_workload) ---------------

/// Run [`TopRows`] over `keys` (each row is its input position) and count the
/// comparisons it makes.
fn top_rows(keys: &[u8], keep: usize) -> (Vec<usize>, usize) {
    let count = std::cell::Cell::new(0_usize);
    let mut top = TopRows::new(keep, keys.len(), |a: &u8, b: &u8| {
        count.set(count.get() + 1);
        a.cmp(b)
    });
    for (pos, key) in keys.iter().enumerate() {
        top.offer(*key, pos);
    }
    let rows = top.into_sorted().collect();
    (rows, count.get())
}

/// The first `keep` positions of a stable sort of `keys`.
fn stable_prefix(keys: &[u8], keep: usize) -> Vec<usize> {
    let mut rows: Vec<usize> = (0..keys.len()).collect();
    rows.sort_by_key(|&pos| keys[pos]);
    rows.truncate(keep);
    rows
}

/// `keep` of 0, a `keep` larger than the input, and an empty input.
#[test]
fn top_rows_edges() {
    let keys = [3, 1, 2, 1, 3];
    assert_eq!(top_rows(&keys, 0).0, Vec::<usize>::new());
    assert_eq!(top_rows(&keys, 5).0, vec![1, 3, 2, 0, 4]);
    assert_eq!(top_rows(&keys, usize::MAX).0, vec![1, 3, 2, 0, 4]);
    assert_eq!(top_rows(&[], 3).0, Vec::<usize>::new());
    assert_eq!(top_rows(&keys, 1).0, vec![1]);
    assert_eq!(top_rows(&keys, 3).0, vec![1, 3, 2]);
}

/// Keeping 20 of 2,000 rows (q5's shape at 5,000 nodes) takes about one
/// comparison per row (2,622 on this input); the full stable sort that it
/// replaces takes 22,464. The input is a fixed pseudo-random sequence.
#[test]
fn top_rows_compares_each_row_about_once() {
    let mut state = 0x2545_f491_u32;
    let keys: Vec<u8> = (0..2000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect();
    let (rows, comparisons) = top_rows(&keys, 20);
    assert_eq!(rows, stable_prefix(&keys, 20));
    let full = std::cell::Cell::new(0_usize);
    let mut sorted = keys.clone();
    sorted.sort_by(|a, b| {
        full.set(full.get() + 1);
        a.cmp(b)
    });
    assert!(
        comparisons * 4 < full.get(),
        "{comparisons} comparisons, the full sort takes {}",
        full.get()
    );
    assert!(comparisons < 3 * keys.len(), "{comparisons} comparisons");
}

proptest::proptest! {
    /// [`TopRows`] keeps the same rows, in the same order, as a stable sort
    /// truncated to `keep`, with heavy ties (keys have 6 values).
    #[test]
    fn top_rows_is_a_stable_sort_prefix(
        keys in proptest::collection::vec(0u8..6, 0..80),
        keep in 0usize..90,
    ) {
        proptest::prop_assert_eq!(top_rows(&keys, keep).0, stable_prefix(&keys, keep));
    }
}

// -- First-node index anchors (Ledger, ledger_cypher_multivar_workload) -----

/// A database with an equality index on `(P, email)` and `(P, flag)`, and
/// none on `(P, name)` or `(P, n)`.
fn anchor_db() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    db.property_index("P", "email").enable().expect("email");
    db.property_index("P", "flag").enable().expect("flag");
    db
}

/// The `(label, key, value)` anchors that `query`'s first node gets.
fn anchors_of(db: &AletheiaDB, query: &str) -> Vec<AnchorTriple> {
    let (pattern, where_clause) = parse_match(query);
    let mut params = HashMap::new();
    params.insert(
        "e".to_string(),
        CypherParameterValue::String("x@ex.org".to_string()),
    );
    params.insert("i".to_string(), CypherParameterValue::Int(3));
    let eval = MultiEval::new(
        db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    let Some(CypherPatternElement::Node(first)) = pattern[0].elements.first() else {
        panic!("{query} has no first node");
    };
    eval.index_anchors(first)
        .into_iter()
        .map(|a| (a.label.to_string(), a.key.to_string(), a.value))
        .collect()
}

/// How many nodes the ordered index gives for `query`'s first node, or `None`
/// if it gives no fewer than `below`.
fn range_rows(db: &AletheiaDB, query: &str, below: Option<usize>) -> Option<usize> {
    let (pattern, where_clause) = parse_match(query);
    let params = HashMap::new();
    let eval = MultiEval::new(
        db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    let Some(CypherPatternElement::Node(first)) = pattern[0].elements.first() else {
        panic!("{query} has no first node");
    };
    eval.range_anchor(first, below)
        .map(|(index, range)| index.ids_in(&range).len())
}

/// How many nodes each value list of `query` gives for its first node.
fn value_list_rows(db: &AletheiaDB, query: &str) -> Vec<usize> {
    let (pattern, where_clause) = parse_match(query);
    let params = HashMap::new();
    let eval = MultiEval::new(
        db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    let Some(CypherPatternElement::Node(first)) = pattern[0].elements.first() else {
        panic!("{query} has no first node");
    };
    eval.value_list_candidates(first)
        .iter()
        .map(Vec::len)
        .collect()
}

#[test]
fn an_index_gives_the_first_node_of_a_value_list() {
    use crate::core::property::PropertyMapBuilder;
    let db = AletheiaDB::new().expect("db");
    for i in 0..10_i64 {
        let props = PropertyMapBuilder::new()
            .insert("n", i)
            .insert("k", format!("k{i}"))
            .build();
        db.create_node("P", props).expect("node");
    }
    let rows = |filter: &str| {
        value_list_rows(
            &db,
            &format!("MATCH (p:P)-[:R]->(q:P) WHERE {filter} RETURN p.n, q.n"),
        )
    };
    assert!(rows("p.k IN ['k1']").is_empty(), "no index");
    for key in ["k", "n"] {
        db.property_index("P", key).enable().expect("index");
    }
    for (filter, expected) in [
        ("p.k IN ['k1', 'k2', 'k1', 'none', null]", vec![2]),
        ("p.n IN [1, 2.0, 3.5]", vec![2]),
        ("p.k IN []", vec![0]),
        ("p.k = 'k1' OR ('k2' = p.k OR p.k IN ['k3'])", vec![3]),
        ("p.k IN ['k1'] AND p.n IN [1, 2]", vec![1, 2]),
        // An equality has its own anchor.
        ("p.k = 'k1'", vec![]),
        ("NOT p.k IN ['k1']", vec![]),
        ("p.k = 'k1' OR p.n = 1", vec![]),
        ("p.k = 'k1' OR p.n > 1", vec![]),
        ("p.k = 'k1' OR p.k = null", vec![]),
        ("q.k IN ['k1']", vec![]),
        ("p.k IN [q.k, 'k1']", vec![]),
    ] {
        assert_eq!(rows(filter), expected, "{filter}");
    }
}

#[test]
fn an_ordered_index_gives_the_first_node_of_a_range() {
    use crate::core::property::PropertyMapBuilder;
    let db = AletheiaDB::new().expect("db");
    for i in 0..20i64 {
        let props = PropertyMapBuilder::new()
            .insert("n", i)
            .insert("name", format!("u{i}").as_str())
            .build();
        db.create_node("P", props).expect("node");
    }
    let rows = |filter: &str, below| {
        let query = format!("MATCH (p:P), (q:P) WHERE {filter} RETURN p, q");
        range_rows(&db, &query, below)
    };
    assert_eq!(rows("p.n > 15", None), None, "no index");
    for key in ["n", "name"] {
        db.property_index("P", key)
            .ordered()
            .enable()
            .expect("index");
    }

    for (filter, expected) in [
        ("p.n > 15", 4),
        ("p.n >= 15", 5),
        ("p.n < 3", 3),
        ("p.n <= 3", 4),
        ("p.n = 3", 1),
        ("15 < p.n", 4),
        ("15 <= p.n", 5),
        ("3 > p.n", 3),
        ("3 >= p.n", 4),
        // Two bounds on one property are one range.
        ("p.n > 5 AND p.n < 8", 2),
        // Two properties are two ranges, and the smaller one wins.
        ("p.n > 5 AND p.name STARTS WITH 'u1'", 11),
        ("p.n > 17 AND p.name STARTS WITH 'u1'", 2),
        ("p.name STARTS WITH 'u1' AND p.n > 17", 2),
    ] {
        assert_eq!(rows(filter, None), Some(expected), "{filter}");
    }
    for filter in ["p.n <> 3", "q.n > 15", "p.n > q.n"] {
        assert_eq!(rows(filter, None), None, "{filter}");
    }
    // Another index already gives this many.
    assert_eq!(rows("p.n > 15", Some(5)), Some(4));
    assert_eq!(rows("p.n > 15", Some(4)), None);
}

/// An anchor as `(label, key, value)`.
type AnchorTriple = (String, String, PropertyValue);

fn email(value: &str) -> AnchorTriple {
    (
        "P".to_string(),
        "email".to_string(),
        PropertyValue::String(value.into()),
    )
}

/// String and bool equalities on an indexed `(label, key)` are anchors, from
/// an inline property, a pushed `WHERE` conjunct (either side, parenthesized)
/// or a bound parameter.
#[test]
fn string_and_bool_equalities_on_an_indexed_key_are_anchors() {
    let db = anchor_db();
    let cases: [(&str, Vec<AnchorTriple>); 7] = [
        (
            "MATCH (a:P {email: 'x'})-[:R]->(b) RETURN a, b",
            vec![email("x")],
        ),
        (
            "MATCH (a:P)-[:R]->(b) WHERE a.email = 'x' RETURN a, b",
            vec![email("x")],
        ),
        (
            "MATCH (a:P)-[:R]->(b) WHERE 'x' = a.email RETURN a, b",
            vec![email("x")],
        ),
        (
            "MATCH (a:P)-[:R]->(b) WHERE (a.email = 'x') AND b.n > 1 RETURN a, b",
            vec![email("x")],
        ),
        (
            "MATCH (a:P {email: $e})-[:R]->(b) RETURN a, b",
            vec![email("x@ex.org")],
        ),
        (
            "MATCH (a:P)-[:R]->(b) WHERE a.flag = true RETURN a, b",
            vec![(
                "P".to_string(),
                "flag".to_string(),
                PropertyValue::Bool(true),
            )],
        ),
        (
            "MATCH (a:P {email: 'x'})-[:R]->(b) WHERE a.email = 'y' RETURN a, b",
            vec![email("x"), email("y")],
        ),
    ];
    for (query, want) in cases {
        assert_eq!(anchors_of(&db, query), want, "{query}");
    }
}

/// No anchor where the index cannot give every node that `=` matches, or
/// where using it could change an error or a row.
#[test]
fn other_equalities_are_not_anchors() {
    let db = anchor_db();
    for query in [
        // `=` on a number also matches the other numeric type, which the
        // type-strict probe does not return, and `= null` matches nothing.
        "MATCH (a:P {email: 5})-[:R]->(b) RETURN a, b",
        "MATCH (a:P)-[:R]->(b) WHERE a.email = 5.0 RETURN a, b",
        "MATCH (a:P)-[:R]->(b) WHERE a.email = $i RETURN a, b",
        "MATCH (a:P)-[:R]->(b) WHERE a.email = null RETURN a, b",
        // No index on the key, no label, another label.
        "MATCH (a:P {name: 'x'})-[:R]->(b) RETURN a, b",
        "MATCH (a {email: 'x'})-[:R]->(b) RETURN a, b",
        "MATCH (a:Q {email: 'x'})-[:R]->(b) RETURN a, b",
        // Not an equality on `a` alone.
        "MATCH (a:P)-[:R]->(b) WHERE a.email <> 'x' RETURN a, b",
        "MATCH (a:P)-[:R]->(b) WHERE a.email = b.email RETURN a, b",
        "MATCH (a:P)-[:R]->(b) WHERE b.email = 'x' RETURN a, b",
        "MATCH (a:P)-[:R]->(b) WHERE a.email = 'x' OR a.flag = true RETURN a, b",
        "MATCH (a:P)-[:R]->(b) WHERE NOT a.email = 'x' RETURN a, b",
        // A conjunct that can fail turns pushdown off: the full predicate
        // runs after the match, on every candidate.
        "MATCH (a:P)-[:R]->(b) WHERE a.email = 'x' AND a.name RETURN a, b",
    ] {
        assert_eq!(anchors_of(&db, query), Vec::new(), "{query}");
    }
}

/// Run `query` and render its rows without version ids or timestamps, which
/// differ between two databases. Rows of a statement without `ORDER BY` are
/// sorted: adjacency order is not part of the contract and can differ
/// between two databases with the same history.
///
/// For the same reason, the columns of a `DISTINCT` statement are rendered by
/// their [`ValueKey`]: the first of several equivalent rows is returned, so
/// `1` and `1.0` can each name the row.
fn row_lines(db: &AletheiaDB, query: &str) -> Vec<String> {
    let entity = |e: &EntityResult| match e {
        EntityResult::Node(n) => {
            let mut kv: Vec<String> = n
                .properties
                .iter()
                .map(|(k, v)| format!("{k}={v:?}"))
                .collect();
            kv.sort_unstable();
            format!("n{}[{}]", n.id.as_u64(), kv.join(","))
        }
        EntityResult::Edge(e) => format!("e{}", e.id.as_u64()),
        other => format!("{other:?}"),
    };
    let mut lines = match db.execute_cypher(query).and_then(|r| r.collect_all()) {
        Ok(rows) => rows
            .iter()
            .map(|r| {
                let bindings: Vec<String> = r
                    .bindings
                    .iter()
                    .flatten()
                    .map(|(k, e)| format!("{k}={}", entity(e)))
                    .collect();
                let columns = if query.contains("DISTINCT") {
                    let columns = r.columns.iter().flatten();
                    let keys: Vec<_> = columns.map(|(k, v)| (k, ValueKey::new(v))).collect();
                    format!("{keys:?}")
                } else {
                    format!("{:?}", r.columns)
                };
                format!("{} {bindings:?} {columns}", entity(&r.entity))
            })
            .collect(),
        Err(e) => vec![format!("error: {e}")],
    };
    if !query.contains("ORDER BY") {
        lines.sort_unstable();
    }
    lines
}

/// One step of a generated history: create a node, update one, delete one,
/// or add an edge.
#[derive(Debug, Clone)]
enum AnchorOp {
    Create(u8, Option<u8>),
    Update(usize, Option<u8>),
    Delete(usize),
    Edge(usize, usize),
}

/// A generated `k` value. Strings, ints, floats, bools and nulls collide on
/// purpose (`"1"`, `1`, `1.0`, `true`) so a probe can only be exact.
fn anchor_value(v: u8) -> PropertyValue {
    match v % 9 {
        0 => PropertyValue::String("s0".into()),
        1 => PropertyValue::String("s1".into()),
        2 => PropertyValue::String("1".into()),
        3 => PropertyValue::Int(1),
        4 => PropertyValue::Float(1.0),
        5 => PropertyValue::Bool(true),
        6 => PropertyValue::Bool(false),
        7 => PropertyValue::Null,
        _ => PropertyValue::Int(0),
    }
}

fn apply_anchor_ops(db: &AletheiaDB, ops: &[AnchorOp]) {
    use crate::core::property::PropertyMapBuilder;
    let mut ids: Vec<NodeId> = Vec::new();
    for op in ops {
        match op {
            AnchorOp::Create(label, v) => {
                let mut props = PropertyMapBuilder::new().insert("name", ids.len() as i64);
                if let Some(v) = v {
                    props = props.insert("k", anchor_value(*v));
                }
                let label = ["P", "P", "Q"][usize::from(*label) % 3];
                ids.push(db.create_node(label, props.build()).expect("create"));
            }
            AnchorOp::Update(i, v) if !ids.is_empty() => {
                let id = ids[i % ids.len()];
                let value = v.map_or(PropertyValue::Null, anchor_value);
                let props = PropertyMapBuilder::new().insert("k", value).build();
                let _ = db.update_node_with_valid_time(id, props, None);
            }
            AnchorOp::Delete(i) if !ids.is_empty() => {
                let _ = db.delete_node_with_valid_time(ids[i % ids.len()], None);
            }
            AnchorOp::Edge(a, b) if !ids.is_empty() => {
                let (a, b) = (ids[a % ids.len()], ids[b % ids.len()]);
                let _ = db.create_edge(a, b, "R", crate::core::property::PropertyMap::new());
            }
            _ => {}
        }
    }
}

fn anchor_op() -> impl proptest::strategy::Strategy<Value = AnchorOp> {
    use proptest::prelude::*;
    prop_oneof![
        3 => (0..3_u8, proptest::option::of(0..9_u8)).prop_map(|(l, v)| AnchorOp::Create(l, v)),
        2 => (0..64_usize, proptest::option::of(0..9_u8)).prop_map(|(i, v)| AnchorOp::Update(i, v)),
        1 => (0..64_usize).prop_map(AnchorOp::Delete),
        3 => (0..64_usize, 0..64_usize).prop_map(|(a, b)| AnchorOp::Edge(a, b)),
    ]
}

/// The statements the differential test runs, for literal `lit`. Each
/// returns two variables, so it runs in this evaluator.
fn anchor_queries(lit: &str) -> Vec<String> {
    vec![
        format!("MATCH (a:P {{k: {lit}}})-[:R]->(b) RETURN a, b"),
        format!("MATCH (a:P)-[:R]->(b) WHERE a.k = {lit} RETURN a.name, b.name"),
        format!("MATCH (a:P)-[:R]-(b:P) WHERE {lit} = a.k AND b.k IS NOT NULL RETURN a, b"),
        format!("MATCH (a:P {{k: {lit}}}), (b:Q) RETURN a.name, b.name ORDER BY b.name LIMIT 3"),
        format!("MATCH (a:P:Q {{k: {lit}}})-[r]->(b) RETURN a, r"),
        format!("MATCH (a:P {{k: {lit}}})-[r:R]->(a) RETURN a.name, r"),
        format!("MATCH (a:P)-[:R]->(b) WHERE a.k = {lit} AND a.k = {lit} RETURN DISTINCT b.k, a.k"),
        format!("MATCH (a:P)-[:R]->(b) WHERE a.k IN [{lit}, 's1', null] RETURN a.name, b.name"),
        format!("MATCH (a:P)-[:R]->(b) WHERE NOT a.k IN [{lit}] RETURN a.name, b.name"),
        format!(
            "MATCH (a:P)-[:R]->(b) WHERE a.k = {lit} OR (a.k = 0 OR 's0' = a.k) RETURN a.name, b"
        ),
        format!("MATCH (a:P)-[:R]->(b) WHERE a.k = {lit} OR a.name = 1 RETURN a.name, b.name"),
        format!("MATCH (a:P)-[:R]->(b) WHERE a.k = {lit} OR b.k = {lit} RETURN a.name, b.name"),
        format!("MATCH (a:P)-[:R]->(b) WHERE a.k IN [b.k, {lit}] RETURN a.name, b.name"),
    ]
}

/// The same graph with its edges added in opposite order: `DISTINCT` merges
/// `1` and `1.0` in both, and [`row_lines`] accepts either as the row's value.
#[test]
fn distinct_rows_compare_equal_in_either_row_order() {
    use crate::core::property::{PropertyMap, PropertyMapBuilder};
    let lines = |order: [usize; 2]| {
        let db = AletheiaDB::new().unwrap();
        let node = |k: PropertyValue| {
            let props = PropertyMapBuilder::new().insert("k", k).build();
            db.create_node("P", props).unwrap()
        };
        let a = node(PropertyValue::Int(7));
        let ends = [node(PropertyValue::Int(1)), node(PropertyValue::Float(1.0))];
        for i in order {
            db.create_edge(a, ends[i], "R", PropertyMap::new()).unwrap();
        }
        row_lines(&db, "MATCH (a:P)-[:R]->(b) RETURN DISTINCT b.k, a.k")
    };
    let forward = lines([0, 1]);
    assert_eq!(forward.len(), 1);
    assert_eq!(forward, lines([1, 0]));
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

    /// Answering the first node from the property index returns the same
    /// rows, in the same order, as scanning every node: the same history
    /// with and without the `(P, k)` index, for every literal type.
    #[test]
    fn indexed_first_node_matches_the_scan(
        ops in proptest::collection::vec(anchor_op(), 1..80),
    ) {
        let scanned = AletheiaDB::new().expect("db");
        let indexed = AletheiaDB::new().expect("db");
        indexed.property_index("P", "k").enable().expect("index");
        apply_anchor_ops(&scanned, &ops);
        apply_anchor_ops(&indexed, &ops);
        for lit in ["'s0'", "'s1'", "'1'", "1", "1.0", "true", "false", "null", "0"] {
            for query in anchor_queries(lit) {
                proptest::prop_assert!(
                    matches!(
                        crate::cypher::plan_cypher(&query),
                        Ok(crate::cypher::CypherExecution::MultiPattern { .. })
                    ),
                    "{} does not run in this evaluator",
                    query
                );
                proptest::prop_assert_eq!(
                    row_lines(&indexed, &query),
                    row_lines(&scanned, &query),
                    "{}",
                    query
                );
            }
        }
    }
}

// -- Shared-binding edge walk (Ledger, ledger_cypher_multivar_workload) -----

/// A graph of `P` nodes (`name` = index, optional `k`) and the `R` edges in
/// `edges`, parallel edges and self-loops kept. Returns the edges as
/// `(edge id, source index, target index)`.
fn walk_graph(
    ks: &[Option<i64>],
    edges: &[(usize, usize)],
) -> (AletheiaDB, Vec<(u64, usize, usize)>) {
    use crate::core::property::PropertyMapBuilder;
    let db = AletheiaDB::new().expect("db");
    let ids: Vec<NodeId> = ks
        .iter()
        .enumerate()
        .map(|(i, k)| {
            let mut props = PropertyMapBuilder::new().insert("name", i as i64);
            if let Some(k) = k {
                props = props.insert("k", *k);
            }
            db.create_node("P", props.build()).expect("node")
        })
        .collect();
    let made = edges
        .iter()
        .map(|&(a, b)| {
            let (a, b) = (a % ids.len(), b % ids.len());
            let id = db
                .create_edge(ids[a], ids[b], "R", PropertyMapBuilder::new().build())
                .expect("edge");
            (id.as_u64(), a, b)
        })
        .collect();
    (db, made)
}

/// The `name` columns of each row of `query`, sorted (no `ORDER BY`).
fn name_rows(db: &AletheiaDB, query: &str) -> Vec<Vec<i64>> {
    let rows = db
        .execute_cypher(query)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let mut out: Vec<Vec<i64>> = rows
        .iter()
        .map(|row| {
            row.columns
                .iter()
                .flatten()
                .map(|(_, v)| match v {
                    PropertyValue::Int(i) => *i,
                    other => panic!("{query}: unexpected column {other:?}"),
                })
                .collect()
        })
        .collect();
    out.sort_unstable();
    out
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    /// The edge walk shares one binding across its branches (push, recurse,
    /// pop). A branch that fails after it pushed a variable (far node fails
    /// the pushed `WHERE`, a repeated far variable or relationship variable
    /// does not unify) must leave nothing behind for the next edge. Each
    /// statement is checked against an oracle that enumerates the trails
    /// directly from the edge list: relationship uniqueness, parallel edges,
    /// self-loops, and openCypher null (an absent `k` fails `>` and `<`).
    #[test]
    fn shared_binding_walk_matches_a_trail_oracle(
        ks in proptest::collection::vec(proptest::option::of(0i64..4), 1..7),
        edges in proptest::collection::vec((0usize..7, 0usize..7), 0..16),
    ) {
        let (db, es) = walk_graph(&ks, &edges);
        let k = |i: usize| ks[i];
        let gt1 = |i: usize| k(i).is_some_and(|v| v > 1);
        let lt2 = |i: usize| k(i).is_some_and(|v| v < 2);
        let sorted = |mut v: Vec<Vec<i64>>| { v.sort_unstable(); v };
        let n = |i: usize| i as i64;

        // Two hops, pushed conjunct on the last node.
        let two_hop = sorted(es.iter().flat_map(|&(r, a, b)| {
            es.iter()
                .filter(move |&&(s, b2, c)| s != r && b2 == b && gt1(c))
                .map(move |&(_, _, c)| vec![n(a), n(b), n(c)])
        }).collect());
        proptest::prop_assert_eq!(
            name_rows(&db, "MATCH (a:P)-[:R]->(b:P)-[:R]->(c:P) WHERE c.k > 1 \
                            RETURN a.name, b.name, c.name"),
            two_hop
        );

        // A trail back to its start: the far node is a bound variable.
        let cycle = sorted(es.iter().flat_map(|&(r, a, b)| {
            es.iter()
                .filter(move |&&(s, b2, c)| s != r && b2 == b && c == a)
                .map(move |_| vec![n(a), n(b)])
        }).collect());
        proptest::prop_assert_eq!(
            name_rows(&db, "MATCH (a:P)-[:R]->(b:P)-[:R]->(a) RETURN a.name, b.name"),
            cycle
        );

        // Named relationships with a conjunct that reads both ends of the
        // second hop, and a comma pattern that rebinds `b`.
        let named = sorted(es.iter().flat_map(|&(r, a, b)| {
            es.iter()
                .filter(move |&&(s, b2, c)| {
                    s != r && b2 == b && lt2(b) && k(c).is_some() && k(c) >= k(b)
                })
                .map(move |&(_, _, c)| vec![n(a), n(c)])
        }).collect());
        proptest::prop_assert_eq!(
            name_rows(&db, "MATCH (a:P)-[r:R]->(b:P), (b)-[s:R]->(c:P) \
                            WHERE b.k < 2 AND c.k >= b.k RETURN a.name, c.name"),
            named
        );

        // A relationship variable repeated across patterns never unifies
        // under relationship uniqueness: no rows, whatever the graph.
        proptest::prop_assert_eq!(
            name_rows(&db, "MATCH (a:P)-[r:R]->(b:P), (c:P)-[r:R]->(d:P) \
                            RETURN a.name, d.name"),
            Vec::<Vec<i64>>::new()
        );
    }
}

/// One `P` node per value of `ks`, plus one `Q` node to pair them with.
fn numeric_db(ks: &[PropertyValue]) -> AletheiaDB {
    let db = AletheiaDB::new().unwrap();
    for k in ks {
        let props = crate::core::property::PropertyMapBuilder::new()
            .insert("k", k.clone())
            .build();
        db.create_node("P", props).unwrap();
    }
    db.create_node(
        "Q",
        crate::core::property::PropertyMapBuilder::new().build(),
    )
    .unwrap();
    db
}

#[test]
fn distinct_merges_equal_numbers_of_either_type() {
    use PropertyValue::{Float, Int};
    for (a, b) in [
        (Int(2), Float(2.0)),
        (Float(2.0), Int(2)),
        (Int(0), Float(-0.0)),
        (Float(0.0), Float(-0.0)),
    ] {
        let db = numeric_db(&[a.clone(), b.clone()]);
        let rows = db
            .execute_cypher("MATCH (n:P), (m:Q) RETURN DISTINCT n.k")
            .unwrap()
            .collect_all()
            .unwrap();
        assert_eq!(rows.len(), 1, "{a:?} and {b:?} are one value");
    }
}

#[test]
fn distinct_keeps_different_values_and_entities_apart() {
    let db = numeric_db(&[
        PropertyValue::Int(2),
        PropertyValue::Float(2.5),
        PropertyValue::from("2"),
        PropertyValue::Bool(true),
        PropertyValue::Null,
    ]);
    let count = |query: &str| {
        let rows = db.execute_cypher(query).unwrap().collect_all().unwrap();
        rows.len()
    };
    assert_eq!(count("MATCH (n:P), (m:Q) RETURN DISTINCT n.k"), 5);
    // The node is part of the row, so equal `m.k` values do not merge rows.
    assert_eq!(count("MATCH (n:P), (m:Q) RETURN DISTINCT n, m.k"), 5);
    assert_eq!(count("MATCH (n:P), (m:Q) RETURN DISTINCT m.k"), 1);
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(128))]

    /// `SKIP s LIMIT n` without an `ORDER BY` returns rows `s..s + n` of the
    /// same statement without `SKIP` and `LIMIT`, in the same order (Ledger,
    /// stop the match at the `LIMIT`).
    ///
    /// The statements cover each place where the match can stop: between first
    /// nodes, between the edges of one node, on a second hop, and in a later
    /// comma pattern. Some nodes have another label, and some are deleted.
    #[test]
    fn limit_returns_a_slice_of_the_full_match(
        ks in proptest::collection::vec(proptest::option::of(0i64..4), 1..10),
        edges in proptest::collection::vec((0usize..10, 0usize..10), 0..30),
        others in 0usize..4,
        deleted in proptest::option::of(0usize..10),
        statement in proptest::sample::select(vec![
            "MATCH (a:P)-[:R]->(b) RETURN a, b.name",
            "MATCH (a)-[r]-(b) RETURN a, r, b",
            "MATCH (a:P)<-[:R]-(b) WHERE b.k > 1 RETURN a.name, b",
            "MATCH (a:P)-[:R]->(b)-[:R]->(c) WHERE a.k < 3 RETURN a, b, c",
            "MATCH (a:P)-[:R]->(b), (b)-[:R]->(c) RETURN a, c",
            "MATCH (a:P), (b:Q) RETURN a, b",
            "MATCH (a {k: 1}), (b:P) WHERE b.k = a.k RETURN a, b",
            "MATCH (a:P), (b:P)-[:R]->(a) RETURN a.name, b.name",
            "MATCH (a:P)-[:R]->(a), (b) RETURN a, b",
            "MATCH (a:P)-[:R]->(b) RETURN DISTINCT b.k, a.k",
            "MATCH (a:Nope), (b) RETURN a, b",
            "MATCH (a:P), (b) WHERE 1 = 2 RETURN a, b",
            // `a.t` turns the pushdown off, and is null, so no row passes.
            "MATCH (a:P)-[:R]->(b) WHERE b.k >= 0 AND a.t RETURN a, b",
        ]),
        skip in proptest::option::of(0usize..8),
        limit in 0usize..10,
    ) {
        use crate::core::property::PropertyMap;
        let (db, _hold) = order_graph(&ks, &edges);
        for _ in 0..others {
            db.create_node("Q", PropertyMap::new()).expect("node");
        }
        if let Some(id) = deleted.and_then(|i| db.current.get_node_ids_by_label("P").get(i).copied()) {
            db.delete_node_with_valid_time(id, None).expect("delete");
        }
        let expected: Vec<String> = rendered_rows(&db, statement)
            .into_iter()
            .skip(skip.unwrap_or(0))
            .take(limit)
            .collect();
        let skip = skip.map(|s| format!(" SKIP {s}")).unwrap_or_default();
        let limited = rendered_rows(&db, &format!("{statement}{skip} LIMIT {limit}"));
        proptest::prop_assert_eq!(limited, expected);
    }
}

/// A database whose binding cap is `cap`, with a star of `leaves` edges out
/// of each of `hubs` nodes.
fn capped_stars(cap: usize, hubs: usize, leaves: usize) -> (AletheiaDB, tempfile::TempDir) {
    use crate::config::{AletheiaDBConfig, HistoricalConfigBuilder};
    use crate::core::property::PropertyMap;
    let dir = tempfile::tempdir().unwrap();
    let mut config = AletheiaDBConfig::builder()
        .historical(
            HistoricalConfigBuilder::new()
                .max_schema_as_of_entities(cap)
                .build(),
        )
        .build();
    config.wal.wal_dir = dir.path().join("wal");
    let db = AletheiaDB::with_unified_config(config).expect("db");
    for _ in 0..hubs {
        let hub = db.create_node("Hub", PropertyMap::new()).expect("node");
        for _ in 0..leaves {
            let leaf = db.create_node("Leaf", PropertyMap::new()).expect("node");
            db.create_edge(hub, leaf, "R", PropertyMap::new())
                .expect("edge");
        }
    }
    (db, dir)
}

/// The cap counts the bindings that the match holds. A `LIMIT` stops the match
/// before the cap, so the query has an answer on a graph of any size.
#[test]
fn a_limit_stops_the_match_before_the_binding_cap() {
    let (db, _dir) = capped_stars(5, 3, 4);
    for (query, rows) in [
        ("MATCH (h:Hub)-[:R]->(l) RETURN h, l LIMIT 2", 2),
        ("MATCH (h:Hub)-[:R]->(l) RETURN h, l SKIP 2 LIMIT 3", 3),
        ("MATCH (h:Hub)-[:R]->(l) RETURN h, l LIMIT 0", 0),
        ("MATCH (h:Hub), (l:Leaf) RETURN h, l LIMIT 5", 5),
        ("MATCH (h:Hub), (h)-[:R]->(l) RETURN h, l LIMIT 5", 5),
    ] {
        assert_eq!(rendered_rows(&db, query).len(), rows, "{query}");
    }
}

/// These statements need every row of the match, or a page larger than the
/// cap, so the cap still refuses them.
#[test]
fn the_binding_cap_still_applies_when_the_limit_cannot_stop_the_match() {
    let (db, _dir) = capped_stars(5, 3, 4);
    for query in [
        "MATCH (h:Hub)-[:R]->(l) RETURN h, l",
        "MATCH (h:Hub)-[:R]->(l) RETURN h, l LIMIT 6",
        "MATCH (h:Hub)-[:R]->(l) RETURN h, l SKIP 5 LIMIT 1",
        "MATCH (h:Hub)-[:R]->(l) RETURN h, l ORDER BY l.x LIMIT 1",
        "MATCH (h:Hub)-[:R]->(l) RETURN DISTINCT h, l LIMIT 1",
    ] {
        match run_limited(&db, query, &QueryResourceLimits::unlimited()) {
            Err(CypherError::UnsupportedFeature(message)) => {
                assert!(
                    message.contains("exceeds 5 intermediate bindings"),
                    "{message}"
                );
            }
            Err(other) => panic!("{query}: expected the cap error, got {other:?}"),
            Ok(_) => panic!("{query}: expected the cap error, got rows"),
        }
    }
}

/// A scan reads its ids in two pages. The rows continue across the border, in
/// order of id, and the scan ends at the last node.
#[test]
fn a_limited_scan_continues_past_its_first_page_of_ids() {
    let (db, _dir) = capped_stars(100_000, 600, 1);
    for (label, skip) in [
        (":Hub", 0),
        (":Hub", 250),
        (":Hub", 590),
        ("", 250),
        ("", 595),
    ] {
        let statement = format!("MATCH (h{label})-[:R]->(l:Leaf) RETURN h, l");
        let full = rendered_rows(&db, &statement);
        assert_eq!(full.len(), 600);
        let page = rendered_rows(&db, &format!("{statement} SKIP {skip} LIMIT 20"));
        let end = (skip + 20).min(600);
        assert_eq!(page, full[skip..end], "{label} {skip}");
    }
}

/// The deadline also stops a limited scan that finds no first node.
#[test]
fn a_passed_deadline_stops_a_limited_scan() {
    let (db, _dir) = capped_stars(100, 2, 2);
    let limits = QueryResourceLimits {
        deadline: Some(Instant::now() - std::time::Duration::from_millis(1)),
        max_rows: None,
        max_memory_bytes: None,
    };
    let query = "MATCH (h:Hub)-[:R]->(l) WHERE h.x = 1 RETURN h, l LIMIT 1";
    assert!(matches!(
        run_limited(&db, query, &limits),
        Err(CypherError::ResourceExhausted { .. })
    ));
}
