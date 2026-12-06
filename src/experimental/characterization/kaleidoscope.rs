//! Kaleidoscope: A Semantic Force-Directed Layout Engine.
//!
//! "What does the graph *look* like?"
//!
//! Kaleidoscope projects high-dimensional semantic data combined with graph topology
//! into a 2D plane. It uses a physics simulation where:
//! - Nodes are charged particles (Repulsion).
//! - Edges are springs (Attraction).
//! - Vector Similarity is "Gravity" (Semantic Attraction).
//!
//! This allows you to *see* clusters that form not just from edges, but from shared meaning.

// Panics are bugs in library code. Tests may unwrap.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use crate::core::id::NodeId;
use std::collections::HashMap;

/// A point in 2D space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// X coordinate
    pub x: f32,
    /// Y coordinate
    pub y: f32,
}

impl Point {
    /// Create a new point.
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    /// Calculate Euclidean distance to another point.
    pub fn distance(&self, other: &Point) -> f32 {
        ((self.x - other.x).powi(2) + (self.y - other.y).powi(2)).sqrt()
    }

    fn add(&self, other: &Point) -> Point {
        Point::new(self.x + other.x, self.y + other.y)
    }

    fn sub(&self, other: &Point) -> Point {
        Point::new(self.x - other.x, self.y - other.y)
    }

    fn scale(&self, factor: f32) -> Point {
        Point::new(self.x * factor, self.y * factor)
    }

    fn magnitude(&self) -> f32 {
        (self.x.powi(2) + self.y.powi(2)).sqrt()
    }

    fn normalize(&self) -> Point {
        let mag = self.magnitude();
        if mag == 0.0 {
            Point::new(0.0, 0.0)
        } else {
            self.scale(1.0 / mag)
        }
    }
}

/// Configuration for the simulation.
///
/// # Examples
///
/// ```rust
/// use aletheiadb::experimental::kaleidoscope::LayoutConfig;
///
/// let config = LayoutConfig {
///     iterations: 200,
///     semantic_strength: 50.0,
///     ..LayoutConfig::default()
/// };
/// assert_eq!(config.iterations, 200);
/// assert_eq!(config.semantic_strength, 50.0);
/// ```
#[derive(Debug, Clone)]
pub struct LayoutConfig {
    /// Ideal distance between nodes (k).
    pub optimal_distance: f32,
    /// Strength of repulsion force.
    pub repulsion_strength: f32,
    /// Strength of spring attraction (topology).
    pub spring_strength: f32,
    /// Strength of semantic gravity (vectors).
    pub semantic_strength: f32,
    /// Cooling factor (0.0 to 1.0).
    pub cooling_factor: f32,
    /// Max iterations.
    pub iterations: usize,
    /// Width of the canvas (for centering).
    pub width: f32,
    /// Height of the canvas (for centering).
    pub height: f32,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            optimal_distance: 50.0,
            repulsion_strength: 1.0,
            spring_strength: 0.1,
            semantic_strength: 100.0, // Semantic pull needs to be strong to compete with topology
            cooling_factor: 0.95,
            iterations: 100,
            width: 1000.0,
            height: 1000.0,
        }
    }
}

/// The Layout Engine.
///
/// # Examples
///
/// ```rust
/// use aletheiadb::experimental::kaleidoscope::{LayoutEngine, LayoutConfig};
/// use aletheiadb::core::id::NodeId;
///
/// let mut engine = LayoutEngine::new(LayoutConfig::default());
///
/// let n1 = NodeId::new(1).unwrap();
/// let n2 = NodeId::new(2).unwrap();
/// let n3 = NodeId::new(3).unwrap();
///
/// engine.add_node(n1);
/// engine.add_node(n2);
/// engine.add_node(n3);
///
/// engine.add_edge(n1, n2); // Topological pull
/// engine.add_semantic_link(n1, n3, 0.9); // Semantic pull
///
/// engine.run();
///
/// let positions = engine.get_positions();
/// assert_eq!(positions.len(), 3);
/// ```
pub struct LayoutEngine {
    config: LayoutConfig,
    nodes: Vec<NodeId>,
    positions: HashMap<NodeId, Point>,
    velocities: HashMap<NodeId, Point>,
    edges: Vec<(NodeId, NodeId)>,
    /// Map of (NodeA, NodeB) -> Similarity Score (0.0 to 1.0)
    semantic_links: HashMap<(NodeId, NodeId), f32>,
    /// Current temperature.
    temperature: f32,
}

impl LayoutEngine {
    /// Create a new LayoutEngine with the given configuration.
    pub fn new(config: LayoutConfig) -> Self {
        let width = config.width;
        Self {
            temperature: width / 10.0, // Start hot
            config,
            nodes: Vec::new(),
            positions: HashMap::new(),
            velocities: HashMap::new(),
            edges: Vec::new(),
            semantic_links: HashMap::new(),
        }
    }

    /// Add a node to the simulation.
    pub fn add_node(&mut self, id: NodeId) {
        if !self.positions.contains_key(&id) {
            self.nodes.push(id);
            // Deterministic random start position based on ID
            // Simple Linear Congruential Generator
            let seed = id.as_u64();
            let x = ((seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407))
                % 1000) as f32;
            let y = ((seed
                .wrapping_mul(1442695040888963407)
                .wrapping_add(6364136223846793005))
                % 1000) as f32;

            self.positions.insert(id, Point::new(x, y));
            self.velocities.insert(id, Point::new(0.0, 0.0));
        }
    }

    /// Add an edge (Topology constraint).
    pub fn add_edge(&mut self, a: NodeId, b: NodeId) {
        self.add_node(a);
        self.add_node(b);
        self.edges.push((a, b));
    }

    /// Add a semantic link (Vector constraint).
    pub fn add_semantic_link(&mut self, a: NodeId, b: NodeId, similarity: f32) {
        if similarity > 0.0 {
            self.add_node(a);
            self.add_node(b);
            // Store ordered pair to avoid duplicates if caller isn't careful,
            // though Hash keys handle it if we are consistent.
            let key = if a < b { (a, b) } else { (b, a) };
            self.semantic_links.insert(key, similarity);
        }
    }

    /// Run the simulation.
    pub fn run(&mut self) {
        for _ in 0..self.config.iterations {
            self.step();
            if self.temperature < 0.1 {
                break;
            }
        }
    }

    /// Add `force` to the entry for `id`. Unknown ids are ignored.
    fn apply_force(forces: &mut HashMap<NodeId, Point>, id: NodeId, force: Point) {
        if let Some(f) = forces.get_mut(&id) {
            *f = f.add(&force);
        }
    }

    /// Execute one step of physics.
    pub fn step(&mut self) {
        let k = self.config.optimal_distance;
        let mut forces: HashMap<NodeId, Point> = self
            .nodes
            .iter()
            .map(|&id| (id, Point::new(0.0, 0.0)))
            .collect();

        // 1. Repulsion (Coulomb) - All pairs
        // O(N^2) is fine for small N (< 500).
        let mut rest = self.nodes.as_slice();
        while let Some((&u, tail)) = rest.split_first() {
            rest = tail;
            let Some(&pos_u) = self.positions.get(&u) else {
                continue;
            };

            for &v in tail {
                let Some(&pos_v) = self.positions.get(&v) else {
                    continue;
                };

                let delta = pos_u.sub(&pos_v);
                // Avoid division by zero
                let dist = delta.magnitude().max(0.1);

                // F = k^2 / d
                let repulsion = (k * k) / dist * self.config.repulsion_strength;
                let force_vec = delta.normalize().scale(repulsion);

                // Push u away, v the opposite way.
                Self::apply_force(&mut forces, u, force_vec);
                Self::apply_force(&mut forces, v, force_vec.scale(-1.0));
            }
        }

        // 2. Attraction (Springs) - Edges
        for &(u, v) in &self.edges {
            let (Some(&pos_u), Some(&pos_v)) = (self.positions.get(&u), self.positions.get(&v))
            else {
                continue;
            };

            let delta = pos_u.sub(&pos_v);
            let dist = delta.magnitude();

            // F = d^2 / k
            let attraction = (dist * dist) / k * self.config.spring_strength;
            let force_vec = delta.normalize().scale(attraction);

            // delta = pos_u - pos_v (points from v to u). Pull u back along it.
            Self::apply_force(&mut forces, u, force_vec.scale(-1.0));
            Self::apply_force(&mut forces, v, force_vec);
        }

        // 3. Semantic Gravity - Vector Similarity
        for (&(u, v), &similarity) in &self.semantic_links {
            let (Some(&pos_u), Some(&pos_v)) = (self.positions.get(&u), self.positions.get(&v))
            else {
                continue;
            };

            let delta = pos_u.sub(&pos_v);
            // Stronger similarity = stronger pull
            let gravity = similarity * self.config.semantic_strength;
            let force_vec = delta.normalize().scale(gravity);

            Self::apply_force(&mut forces, u, force_vec.scale(-1.0));
            Self::apply_force(&mut forces, v, force_vec);
        }

        // 4. Update Positions
        for &id in &self.nodes {
            let (Some(&force), Some(pos)) = (forces.get(&id), self.positions.get_mut(&id)) else {
                continue;
            };

            // Cap movement by temperature
            let limit = self.temperature;
            let movement = if force.magnitude() > limit {
                force.normalize().scale(limit)
            } else {
                force
            };

            *pos = pos.add(&movement);
        }

        // Cool down
        self.temperature *= self.config.cooling_factor;
    }

    /// Get the final positions.
    pub fn get_positions(&self) -> &HashMap<NodeId, Point> {
        &self.positions
    }
}

#[cfg(test)]
mod tests;
