use super::*;

#[test]
fn test_topology_convergence() {
    let config = LayoutConfig {
        iterations: 50,
        ..LayoutConfig::default()
    };
    let mut engine = LayoutEngine::new(config);

    let n1 = NodeId::new(1).unwrap();
    let n2 = NodeId::new(2).unwrap();
    let n3 = NodeId::new(3).unwrap();

    // 1 and 2 are connected
    engine.add_edge(n1, n2);
    // 3 is far away (implicitly initialized randomly)
    engine.add_node(n3);

    // Run
    engine.run();

    let pos = engine.get_positions();
    let p1 = pos[&n1];
    let p2 = pos[&n2];
    let p3 = pos[&n3];

    let d12 = p1.distance(&p2);
    let d13 = p1.distance(&p3);

    // Connected nodes should be closer than unconnected nodes
    // (Probabilistic, but with 50 iterations and high spring strength, highly likely)
    assert!(
        d12 < d13,
        "Connected nodes (dist={}) should be closer than unconnected (dist={})",
        d12,
        d13
    );
}

/// Two nodes at known spots. Huge canvas, so the temperature cap is off.
fn pair(config: LayoutConfig) -> (LayoutEngine, NodeId, NodeId) {
    let mut engine = LayoutEngine::new(LayoutConfig {
        width: 1_000_000.0,
        ..config
    });
    let (a, b) = (NodeId::new(1).unwrap(), NodeId::new(2).unwrap());
    engine.add_node(a);
    engine.add_node(b);
    engine.positions.insert(a, Point::new(0.0, 0.0));
    engine.positions.insert(b, Point::new(10.0, 0.0));
    (engine, a, b)
}

fn quiet() -> LayoutConfig {
    LayoutConfig {
        repulsion_strength: 0.0,
        spring_strength: 0.0,
        semantic_strength: 0.0,
        ..LayoutConfig::default()
    }
}

#[test]
fn test_step_repulsion_pushes_apart() {
    let (mut e, a, b) = pair(LayoutConfig {
        repulsion_strength: 1.0,
        ..quiet()
    });
    e.step();
    // F = k^2 / d = 2500 / 10 = 250, along the x axis.
    assert!((e.positions[&a].x + 250.0).abs() < 1e-3);
    assert!((e.positions[&b].x - 260.0).abs() < 1e-3);
}

#[test]
fn test_step_spring_pulls_together() {
    let (mut e, a, b) = pair(LayoutConfig {
        spring_strength: 1.0,
        ..quiet()
    });
    e.add_edge(a, b);
    e.step();
    // F = d^2 / k = 100 / 50 = 2.
    assert!((e.positions[&a].x - 2.0).abs() < 1e-3);
    assert!((e.positions[&b].x - 8.0).abs() < 1e-3);
}

#[test]
fn test_step_semantic_pulls_together() {
    let (mut e, a, b) = pair(LayoutConfig {
        semantic_strength: 4.0,
        ..quiet()
    });
    e.add_semantic_link(a, b, 0.5);
    e.step();
    // F = similarity * strength = 2.
    assert!((e.positions[&a].x - 2.0).abs() < 1e-3);
    assert!((e.positions[&b].x - 8.0).abs() < 1e-3);
}

#[test]
fn test_step_movement_is_capped_by_temperature() {
    let (mut e, a, b) = pair(LayoutConfig {
        repulsion_strength: 1.0,
        ..quiet()
    });
    e.temperature = 5.0;
    e.step();
    // Force is 250, but movement is limited to 5.
    assert!((e.positions[&a].x + 5.0).abs() < 1e-3);
    assert!((e.positions[&b].x - 15.0).abs() < 1e-3);
}

#[test]
fn test_step_small_force_is_not_scaled_up() {
    let (mut e, a, _) = pair(LayoutConfig {
        semantic_strength: 4.0,
        ..quiet()
    });
    e.add_semantic_link(a, NodeId::new(2).unwrap(), 0.5);
    e.temperature = 100.0;
    e.step();
    assert!((e.positions[&a].x - 2.0).abs() < 1e-3);
}

#[test]
fn test_empty_engine_runs() {
    let mut engine = LayoutEngine::new(LayoutConfig::default());
    engine.run();
    assert!(engine.get_positions().is_empty());
}

#[test]
fn test_degenerate_inputs_stay_finite() {
    let mut engine = LayoutEngine::new(LayoutConfig::default());
    let n1 = NodeId::new(1).unwrap();
    let n2 = NodeId::new(2).unwrap();
    engine.add_edge(n1, n1); // self-loop
    engine.add_edge(n1, n2);
    engine.add_edge(n1, n2); // duplicate edge
    engine.add_semantic_link(n2, n1, 0.5);
    engine.run();
    assert_eq!(engine.get_positions().len(), 2);
    for p in engine.get_positions().values() {
        assert!(p.x.is_finite() && p.y.is_finite());
    }
}

#[test]
fn test_layout_is_deterministic() {
    let build = || {
        let mut e = LayoutEngine::new(LayoutConfig::default());
        let (a, b, c) = (
            NodeId::new(1).unwrap(),
            NodeId::new(2).unwrap(),
            NodeId::new(3).unwrap(),
        );
        e.add_edge(a, b);
        e.add_edge(b, c);
        e.add_semantic_link(a, c, 0.8);
        e.run();
        e
    };
    let (e1, e2) = (build(), build());
    for (id, p) in e1.get_positions() {
        assert_eq!(*p, e2.get_positions()[id]);
    }
}

#[test]
fn test_semantic_gravity() {
    let config = LayoutConfig {
        iterations: 50,
        semantic_strength: 200.0, // Crank it up
        ..LayoutConfig::default()
    };
    let mut engine = LayoutEngine::new(config);

    let n1 = NodeId::new(1).unwrap();
    let n2 = NodeId::new(2).unwrap(); // Semantic Twin of 1
    let n3 = NodeId::new(3).unwrap(); // Random stranger

    // No topological edges!
    engine.add_node(n1);
    engine.add_node(n2);
    engine.add_node(n3);

    // Add strong semantic link between 1 and 2
    engine.add_semantic_link(n1, n2, 1.0);
    // Weak/No link to 3

    engine.run();

    let pos = engine.get_positions();
    let p1 = pos[&n1];
    let p2 = pos[&n2];
    let p3 = pos[&n3];

    let d12 = p1.distance(&p2);
    let d13 = p1.distance(&p3);

    assert!(
        d12 < d13,
        "Semantically similar nodes (dist={}) should be closer than others (dist={})",
        d12,
        d13
    );
}

#[test]
fn test_visual_output() {
    // This test prints an ASCII map. It always passes, but allows manual verification.
    let config = LayoutConfig {
        width: 100.0,
        height: 40.0,
        iterations: 100,
        ..LayoutConfig::default()
    };
    let mut engine = LayoutEngine::new(config);

    // Create a "Star" graph: 1 is center, 2,3,4,5 surround it.
    let center = NodeId::new(1).unwrap();
    for i in 2..=6 {
        let sat = NodeId::new(i).unwrap();
        engine.add_edge(center, sat);
    }

    // Create a separate cluster: 10-11-12
    let c2_1 = NodeId::new(10).unwrap();
    let c2_2 = NodeId::new(11).unwrap();
    let c2_3 = NodeId::new(12).unwrap();
    engine.add_edge(c2_1, c2_2);
    engine.add_edge(c2_2, c2_3);
    engine.add_edge(c2_3, c2_1);

    engine.run();

    let pos = engine.get_positions();

    // Render
    let w = 80;
    let h = 20;
    let mut grid = vec![vec![' '; w]; h];

    // Find bounds to normalize
    let mut min_x = f32::MAX;
    let mut max_x = f32::MIN;
    let mut min_y = f32::MAX;
    let mut max_y = f32::MIN;

    for p in pos.values() {
        if p.x < min_x {
            min_x = p.x;
        }
        if p.x > max_x {
            max_x = p.x;
        }
        if p.y < min_y {
            min_y = p.y;
        }
        if p.y > max_y {
            max_y = p.y;
        }
    }

    let range_x = max_x - min_x;
    let range_y = max_y - min_y;

    println!("\nKaleidoscope Layout:");
    println!(
        "Bounds: X[{:.1}, {:.1}] Y[{:.1}, {:.1}]",
        min_x, max_x, min_y, max_y
    );

    for (id, p) in pos {
        // Map to grid
        let gx = ((p.x - min_x) / range_x * (w as f32 - 1.0)) as usize;
        let gy = ((p.y - min_y) / range_y * (h as f32 - 1.0)) as usize;

        if gx < w && gy < h {
            let c = if id.as_u64() == 1 {
                '*'
            } else if id.as_u64() >= 10 {
                '#'
            } else {
                'o'
            };
            grid[gy][gx] = c;
        }
    }

    println!("+{}+", "-".repeat(w));
    for row in grid {
        let s: String = row.into_iter().collect();
        println!("|{}|", s);
    }
    println!("+{}+", "-".repeat(w));
    println!("Legend: * = Center, o = Satellite, # = Cluster 2");
}
