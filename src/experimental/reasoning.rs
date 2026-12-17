//! Reasoning: prediction, synthesis, counterfactual simulation.
//!
//! The "semantic planning" cohort. Generates new knowledge by predicting links,
//! extrapolating trajectories, simulating counterfactuals, and synthesising
//! novel concepts from existing graph state.
//!
//! Experimental — gated by `features = ["semantic-reasoning"]` (or the `nova` umbrella).

pub mod alchemy;
pub mod chimera;
/// Confidence tripwire: changefeed + lineage + trust propagation.
pub mod confidence_tripwire;
/// Corroboration audit: lineage + trust propagation, echoes counted once.
pub mod corroboration;
pub mod dreamer;
pub mod hindsight;
pub mod luna;
pub mod metaphor;
pub mod muse;
pub mod omen;
pub mod oracle;
/// Premise attestation: lineage + provenance hash chain.
pub mod premise_attestation;
pub mod prophet;
/// Retraction preview: lineage + trust propagation, before the write.
pub mod retraction_preview;
pub mod synergy;
/// Trust propagation: computed confidence over derivation lineage (Issue #3382).
pub mod trust_propagation;
/// Trust reach: the facts whose computed confidence reads a fact.
pub mod trust_reach;
