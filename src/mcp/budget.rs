//! Token-budget-aware response shaping with disclosed truncation contracts
//! (Issue #3353).
//!
//! An LLM's context window is its scarcest resource, yet MCP read tools size
//! their responses by *row count* (`limit`), not by *cost*. This module lets a
//! caller pass a maximum response budget (`max_response_tokens` or the
//! byte-exact `max_response_bytes`) on any read tool and receive a response
//! *guaranteed* to fit it, with an explicit, machine-readable account of what
//! was reduced and a concrete follow-up call (a "fetch handle") that retrieves
//! exactly the omitted content.
//!
//! # Token estimation basis
//!
//! Tokens are estimated as `ceil(utf8_byte_len / 4)`. Four bytes per token is
//! the widely-used approximation of GPT/Claude-family BPE tokenizers for
//! English-plus-JSON text and holds within ~10% at the 1K-token scale. A caller
//! that needs an exact wire bound uses `max_response_bytes` instead, which is
//! enforced byte-for-byte. When both are supplied the *tighter* bound wins.
//!
//! # Degradation ladder (deterministic, disclosed per section)
//!
//! The response degrades along a fixed, ordered ladder; the same request at the
//! same budget on the same data always degrades identically:
//!
//! 1. **Full** — nothing reduced.
//! 2. **Elide bulky property values** — inside each entity's `properties`, any
//!    value whose serialized size exceeds a threshold (and is not a protected
//!    `priority_properties` key) is replaced with an `{elided: true, ...}`
//!    descriptor, mirroring the vector-elision convention of Issue #3220. A
//!    value is only elided when the descriptor is *smaller* than the value it
//!    replaces, so this rung can never enlarge the response (monotonic ladder).
//! 3. **Per-entity summaries** — each entity's `properties` is reduced to the
//!    protected keys only (ids, labels, temporal coordinates, provenance and
//!    scores — the result *structure* — always survive because they are
//!    siblings of `properties`, never inside it).
//! 4. **Counts plus handles** — entity arrays are truncated to the prefix that
//!    fits; the omitted tail is disclosed as a count plus a fetch handle, and
//!    the object's own pagination/count siblings (`count`/`row_count`/
//!    `has_more`/`next_offset`/`truncated`) are rewritten to describe the
//!    retained prefix so a paginating caller sees no gap and no duplicate.
//!
//! Result *structure* (ids, labels, relationships, temporal coordinates,
//! provenance summaries, similarity scores) survives longest; bulky property
//! values are sacrificed first. `find_similar`/`hybrid_query` never reach rung 4
//! — their ranked results are never dropped or reordered to meet a budget; only
//! per-result payloads degrade (Issue #3353 AC7).

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::error::{McpError, McpErrorCode};
use super::read_point::{ReadPoint, ReadPoints};
use super::resume::{PageRows, PageSource, ResumeAt};

/// Bytes-per-token divisor. See the module docs for the estimation basis.
pub(crate) const BYTES_PER_TOKEN: u64 = 4;

/// Default upper bound on the number of entries accepted in a
/// `priority_properties` array (Issue #3583, surfaced via #3353).
///
/// `priority_properties` is matched against every property of every returned
/// entity at the elide and summarize rungs. Left unbounded, an attacker could
/// pass a `priority_properties` array with up to hundreds of thousands of
/// entries (bounded only by the transport body cap), turning response shaping
/// into multi-second blocking CPU. The scan itself is now an O(1) `HashSet`
/// lookup, but the array is *still* rejected above this cap so the one-time cost
/// of building that set (and of validating/allocating the array) stays bounded.
///
/// Configurable per server via
/// [`AletheiaMcpServer::with_max_priority_properties`](crate::mcp::AletheiaMcpServer::with_max_priority_properties).
pub(crate) const DEFAULT_MAX_PRIORITY_PROPERTIES: usize = 1024;

/// Property values whose pretty-serialized form exceeds this many bytes are
/// "bulky" and are the first content sacrificed (rung 2). Set above the fixed
/// cost of an elision descriptor so eliding a value can only ever shrink the
/// response; an additional per-value `descriptor < value` guard makes the
/// monotonicity guarantee exact regardless of this constant (Issue #3353 F3).
const BULKY_PROP_THRESHOLD_BYTES: usize = 160;

/// Parsed, validated budget parameters for one read request.
#[derive(Debug, Clone)]
pub(crate) struct BudgetRequest {
    /// Effective hard cap in bytes (the tighter of token*4 and byte bounds).
    effective_bytes: u64,
    /// Original requested token budget, echoed back for the caller.
    max_tokens: Option<u64>,
    /// Original requested byte budget, echoed back for the caller.
    max_bytes: Option<u64>,
    /// Property keys protected from elision at every rung.
    priority_properties: Vec<String>,
}

impl BudgetRequest {
    pub(crate) fn effective_bytes(&self) -> u64 {
        self.effective_bytes
    }
}

/// Which rung of the degradation ladder was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rung {
    Full,
    ElideProperties,
    Summaries,
    CountsAndHandles,
}

impl Rung {
    fn as_str(self) -> &'static str {
        match self {
            Rung::Full => "full",
            Rung::ElideProperties => "elided_properties",
            Rung::Summaries => "entity_summaries",
            Rung::CountsAndHandles => "counts_and_handles",
        }
    }
}

/// Parse the optional budget parameters from a tool's raw arguments.
///
/// Returns `Ok(None)` when neither `max_response_tokens` nor
/// `max_response_bytes` is present (behavior is then unchanged — the caller
/// skips shaping entirely). Returns a structured `INVALID_ARGUMENT` error when a
/// budget field is present but malformed (wrong type, zero, or negative).
///
/// An unknown/misspelled budget key (e.g. `max_tokens` instead of
/// `max_response_tokens`) is simply ignored — consistent with the surface's
/// unknown-field tolerance — so the request is served in full rather than
/// silently budgeted under a key the caller did not intend.
///
/// `max_priority_properties` bounds the length of the `priority_properties`
/// array (defense-in-depth against the Issue #3583 DoS): an array longer than
/// the cap is rejected with a structured `INVALID_ARGUMENT` error naming both
/// the cap and the given length, so re-issuing under the cap succeeds. The cap
/// is configurable per server via
/// [`AletheiaMcpServer::with_max_priority_properties`](crate::mcp::AletheiaMcpServer::with_max_priority_properties)
/// (default [`DEFAULT_MAX_PRIORITY_PROPERTIES`]).
pub(crate) fn parse_budget(
    args: &Value,
    max_priority_properties: usize,
) -> Result<Option<BudgetRequest>, McpError> {
    let obj = match args.as_object() {
        Some(o) => o,
        None => return Ok(None),
    };

    let max_tokens = parse_positive_u64(obj.get("max_response_tokens"), "max_response_tokens")?;
    let max_bytes = parse_positive_u64(obj.get("max_response_bytes"), "max_response_bytes")?;

    if max_tokens.is_none() && max_bytes.is_none() {
        return Ok(None);
    }

    let priority_properties = match obj.get("priority_properties") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            // Defense-in-depth (Issue #3583): reject an over-long array up front,
            // before allocating/validating each element, so an oversized array
            // cannot turn response shaping into unbounded work.
            if items.len() > max_priority_properties {
                return Err(McpError::new(
                    McpErrorCode::InvalidArgument,
                    format!(
                        "priority_properties may contain at most {max_priority_properties} \
                         entries, but {} were given",
                        items.len()
                    ),
                )
                .details(json!({
                    "max_priority_properties": max_priority_properties,
                    "given": items.len(),
                })));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        return Err(McpError::new(
                            McpErrorCode::InvalidArgument,
                            "priority_properties must be an array of strings",
                        ));
                    }
                }
            }
            out
        }
        Some(_) => {
            return Err(McpError::new(
                McpErrorCode::InvalidArgument,
                "priority_properties must be an array of strings",
            ));
        }
    };

    let from_tokens = max_tokens.map(|t| t.saturating_mul(BYTES_PER_TOKEN));
    let effective_bytes = match (from_tokens, max_bytes) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => unreachable!("guarded above"),
    };

    Ok(Some(BudgetRequest {
        effective_bytes,
        max_tokens,
        max_bytes,
        priority_properties,
    }))
}

fn parse_positive_u64(value: Option<&Value>, field: &str) -> Result<Option<u64>, McpError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64() {
            Some(0) => Err(McpError::new(
                McpErrorCode::InvalidArgument,
                format!("{field} must be a positive integer"),
            )),
            Some(n) => Ok(Some(n)),
            None => Err(McpError::new(
                McpErrorCode::InvalidArgument,
                format!("{field} must be a positive integer"),
            )),
        },
    }
}

/// A [`std::io::Write`] sink that only counts bytes written, never allocating
/// or retaining them -- lets `measured_bytes`/`measured_bytes_map` learn a
/// serialized length without materializing the formatted string, which
/// matters because they run inside the rung-4 binary search (Issue #3353 F4)
/// where the shaped candidate can be large and the search calls them
/// `O(log n)` times.
struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serialize exactly as [`AletheiaMcpServer::success_json`] does, so the byte
/// measurement here is the byte length actually emitted on the wire.
fn measured_bytes(value: &Value) -> usize {
    let mut counter = ByteCounter(0);
    match serde_json::to_writer_pretty(&mut counter, value) {
        Ok(()) => counter.0,
        Err(_) => value.to_string().len(),
    }
}

/// Same measurement as [`measured_bytes`], but serializes a `Map` directly.
/// `serde_json::Map`'s `Serialize` impl produces the identical bytes
/// `Value::Object(map)` would, so this avoids the `Value::Object(map.clone())`
/// wrapper (and the clone it would require) purely to reuse `measured_bytes`.
fn measured_bytes_map(map: &Map<String, Value>) -> usize {
    let mut counter = ByteCounter(0);
    match serde_json::to_writer_pretty(&mut counter, map) {
        Ok(()) => counter.0,
        Err(_) => Value::Object(map.clone()).to_string().len(),
    }
}

/// Byte cap enforcement for a payload that is not a shapeable read-tool object
/// (non-JSON text, or a JSON scalar/array). Such payloads cannot degrade along
/// the entity ladder, but the budget contract is unconditional: never emit text
/// exceeding the cap under an active budget (Issue #3353 F6).
///
/// Returns the (possibly truncated) string to emit, or `Err` when even a
/// minimal disclosed-truncation marker cannot fit — surfaced as the AC6
/// too-small error by the caller.
pub(crate) fn enforce_raw_cap(text: String, budget: &BudgetRequest) -> Result<String, McpError> {
    let cap = budget.effective_bytes() as usize;
    if text.len() <= cap {
        return Ok(text);
    }
    // Reserve room for a disclosed truncation marker so the caller is never
    // handed a silently clipped payload.
    const MARKER: &str = "\n…[truncated: response exceeded token budget]";
    if MARKER.len() >= cap {
        return Err(too_small_error(text.len(), budget));
    }
    let keep = cap - MARKER.len();
    // Truncate on a UTF-8 char boundary at or below `keep`.
    let mut boundary = keep;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let mut out = text[..boundary].to_string();
    out.push_str(MARKER);
    Ok(out)
}

fn too_small_error(min_bytes: usize, budget: &BudgetRequest) -> McpError {
    let min_tokens = min_bytes.div_ceil(BYTES_PER_TOKEN as usize);
    McpError::new(
        McpErrorCode::InvalidArgument,
        format!(
            "requested budget is too small to return even the minimal response for this request; \
             minimum viable budget is approximately {min_tokens} tokens ({min_bytes} bytes)"
        ),
    )
    .details(json!({
        "min_viable_tokens": min_tokens,
        "min_viable_bytes": min_bytes,
        "requested_tokens": budget.max_tokens,
        "requested_bytes": budget.max_bytes,
    }))
}

/// Context threaded through the recursion so a fetch handle can be built for an
/// entity that lives inside a history wrapper (whose parent id is not on the
/// version object itself), or that was read at a past time. Owns the parent id
/// (cheaply cloned — an integer `Value`) so it never borrows the map being
/// mutated during shaping.
#[derive(Clone, Default)]
struct ShapeCtx<'a> {
    /// Parent entity id for a history-version object (`get_node_history` /
    /// `get_edge_history`); `None` for ordinary entity responses.
    history_parent_id: Option<Value>,
    /// Whether the history wrapper is an edge history (selects the
    /// `get_edge_at_time` fetch tool) rather than a node history.
    history_is_edge: bool,
    /// Whether the history wrapper shows a namespace other than `default`.
    history_shows_namespace: bool,
    /// The time the entities were read at; `None` for a current read.
    read_at: Option<&'a ReadPoint>,
}

/// Shape a successful response value to fit `budget`, attaching a disclosed
/// `budget` metadata block describing the rung applied.
///
/// `source.tool` is the tool name; it selects the entity fetch-handle tool and
/// whether the tool is *ranked* (ranked tools never reach the
/// counts-and-handles rung). `source.args` (the original request arguments) and
/// `source.rows` let the rung-4 truncation handle emit a concrete resume call
/// for paginated tools.
///
/// Returns the shaped value on success, or a structured `INVALID_ARGUMENT`
/// error naming the minimum viable budget when even the minimal rung cannot fit
/// (Issue #3353 AC6) — never a silently emptied success.
pub(super) fn shape_response(
    mut value: Value,
    budget: &BudgetRequest,
    source: &PageSource<'_>,
) -> Result<Value, McpError> {
    let tool = source.tool;
    let ranked = is_ranked_tool(tool);
    let cap = budget.effective_bytes();
    let ctx = derive_ctx(&value, source);
    // Build the protected-key lookup once (Issue #3583): the elide and
    // summarize rungs consult it per-property-per-entity, so an O(1) `HashSet`
    // lookup replaces an O(len(priority_properties)) linear scan.
    let priority: HashSet<&str> = budget
        .priority_properties
        .iter()
        .map(String::as_str)
        .collect();

    // The ladder walks one copy of the response, degrading it in place, rather
    // than rebuilding each rung from a fresh clone. Each step is exactly the
    // rung the original ladder built from scratch:
    //
    // * Rung 2 (elide) only rewrites values stored under *unprotected* keys of
    //   an entity's `properties`.
    // * Rung 3 (summarize) drops every value stored under an unprotected key of
    //   an entity's `properties`, and reads nothing else that rung 2 changed
    //   (keys, ids and protected values are untouched by rung 2). So
    //   summarizing the elided response gives the same value as summarizing
    //   the original.
    // * Rung 4 is rung 3's summaries with arrays truncated.
    //
    // `shape_response_matches_the_rebuild_every_rung_reference` in
    // `budget/unit_tests.rs` checks the result against the rebuild-every-rung
    // ladder.

    // Rung 1: full.
    if attach_if_fits(&mut value, Rung::Full, budget, cap, Vec::new()) {
        return Ok(value);
    }

    // Rung 2: elide bulky property values.
    let elided = sum_over_reads(&mut value, &source.read, &ctx, |value, ctx| {
        elide_bulky_properties(value, &priority, ctx)
    });
    let sections = if elided > 0 {
        vec![json!({
            "section": "properties",
            "rung": "elided_properties",
            "elided_values": elided,
        })]
    } else {
        Vec::new()
    };
    if attach_if_fits(&mut value, Rung::ElideProperties, budget, cap, sections) {
        return Ok(value);
    }

    // Rung 3: per-entity summaries.
    let summarized = sum_over_reads(&mut value, &source.read, &ctx, |value, ctx| {
        summarize_entities(value, &priority, ctx)
    }) > 0;
    if attach_if_fits(
        &mut value,
        Rung::Summaries,
        budget,
        cap,
        summaries_sections(Rung::Summaries, summarized),
    ) {
        return Ok(value);
    }

    // Rung 4 (unranked tools only): truncate arrays of the summaries. The
    // summaries are kept so the too-small path below can re-truncate them at
    // other caps.
    let minimal_rung = if ranked {
        Rung::Summaries
    } else {
        Rung::CountsAndHandles
    };
    if !ranked {
        let candidate = minimal_candidate(&value, minimal_rung, summarized, budget, source, cap);
        if measured_bytes(&candidate) as u64 <= cap {
            return Ok(candidate);
        }
    }

    // Even the minimal rung overflows. Report a minimum viable budget the caller
    // can actually re-issue at. The reported number must self-consistently fit:
    // a larger budget makes the disclosed `budget` block's own numbers
    // (`effective_max_bytes`, `requested_max_tokens`) wider, so a naive "size at
    // the current tiny cap" underestimates. Iterate to a fixpoint, simulating
    // the caller re-issuing at the minimum in each form it can take, until the
    // minimal-rung candidate fits in all of them (Issue #3353 AC6/T6, #4093).
    let minimal_bytes = |request: &BudgetRequest| {
        measured_bytes(&minimal_candidate(
            &value,
            minimal_rung,
            summarized,
            request,
            source,
            request.effective_bytes,
        )) as u64
    };
    let mut min_tokens = minimal_bytes(budget).div_ceil(BYTES_PER_TOKEN);
    for _ in 0..8 {
        let overflow = reissue_requests(min_tokens, &budget.priority_properties)
            .iter()
            .map(&minimal_bytes)
            .find(|&bytes| bytes > min_tokens.saturating_mul(BYTES_PER_TOKEN));
        match overflow {
            Some(bytes) => min_tokens = bytes.div_ceil(BYTES_PER_TOKEN),
            None => break,
        }
    }
    let report_bytes = min_tokens.saturating_mul(BYTES_PER_TOKEN) as usize;
    Err(too_small_error(report_bytes, budget))
}

/// The requests a caller can make from a too-small error that reports
/// `min_tokens`: by tokens, by bytes, or by both. The byte cap is the same in
/// all three, but the `budget` block echoes the requested numbers (`null` when
/// absent), so the size of the response differs between them (Issue #4093).
fn reissue_requests(min_tokens: u64, priority_properties: &[String]) -> [BudgetRequest; 3] {
    let min_bytes = min_tokens.saturating_mul(BYTES_PER_TOKEN);
    [
        (Some(min_tokens), None),
        (None, Some(min_bytes)),
        (Some(min_tokens), Some(min_bytes)),
    ]
    .map(|(max_tokens, max_bytes)| BudgetRequest {
        effective_bytes: min_bytes,
        max_tokens,
        max_bytes,
        priority_properties: priority_properties.to_vec(),
    })
}

/// Attach the `budget` block for `rung` and keep it if the response then fits
/// `cap`. Otherwise put back the `budget` key the response had before (if any)
/// and return `false`, leaving `value` as it was.
fn attach_if_fits(
    value: &mut Value,
    rung: Rung,
    budget: &BudgetRequest,
    cap: u64,
    sections: Vec<Value>,
) -> bool {
    let Value::Object(map) = value else {
        // `attach_budget_block` leaves a non-object unchanged.
        return measured_bytes(value) as u64 <= cap;
    };
    let previous = map.insert(
        "budget".to_string(),
        budget_block(rung, budget, cap, sections),
    );
    if measured_bytes_map(map) as u64 <= cap {
        return true;
    }
    match previous {
        Some(prev) => {
            map.insert("budget".to_string(), prev);
        }
        None => {
            map.remove("budget");
        }
    }
    false
}

/// The disclosure sections of a candidate built from per-entity summaries:
/// rung 3 names the summaries only when some entity dropped a property, rung 4
/// always does (its array truncations are appended after).
fn summaries_sections(rung: Rung, summarized: bool) -> Vec<Value> {
    if rung == Rung::CountsAndHandles || summarized {
        vec![json!({
            "section": "properties",
            "rung": "entity_summaries",
        })]
    } else {
        Vec::new()
    }
}

/// Build the minimal-rung candidate (`Summaries` for ranked tools,
/// `CountsAndHandles` otherwise) at `cap` from the already-summarized
/// response, with the disclosed `budget` block attached.
fn minimal_candidate(
    summaries: &Value,
    rung: Rung,
    summarized: bool,
    budget: &BudgetRequest,
    source: &PageSource<'_>,
    cap: u64,
) -> Value {
    let mut value = summaries.clone();
    let mut sections = summaries_sections(rung, summarized);
    if rung == Rung::CountsAndHandles {
        // Truncation measures the fully-assembled candidate (object plus the
        // budget/disclosure block) against `cap`, so the finalized response
        // is guaranteed to fit even though the budget block is appended
        // afterward (Issue #3353 F4).
        let truncations = truncate_arrays_to_fit(&mut value, source, cap, budget, &sections);
        sections.extend(truncations);
    }
    attach_budget_block(&mut value, rung, budget, cap, sections);
    value
}

fn is_ranked_tool(tool: &str) -> bool {
    matches!(
        tool,
        "find_similar"
            | "hybrid_query"
            // `semantic_search` reuses the exact `find_similar` k-NN path, so
            // its ranked `results` must enjoy the same protection: never
            // dropped or reordered to meet a token budget (Issue #2906).
            | "semantic_search"
            // Issue #2907 semantic-search tools whose results are score-ordered
            // (or a single atomic path); their order/completeness must not be
            // silently truncated to meet a token budget.
            | "semantic_path"
            | "find_duplicate_candidates"
            | "concept_analogy"
            | "concept_mean"
    )
}

/// Attach the disclosed `budget` metadata block to a response object.
fn attach_budget_block(
    value: &mut Value,
    rung: Rung,
    budget: &BudgetRequest,
    cap: u64,
    sections: Vec<Value>,
) {
    if let Value::Object(map) = value {
        map.insert(
            "budget".to_string(),
            budget_block(rung, budget, cap, sections),
        );
    }
}

fn budget_block(rung: Rung, budget: &BudgetRequest, cap: u64, sections: Vec<Value>) -> Value {
    json!({
        "applied": true,
        "rung": rung.as_str(),
        "token_estimation_basis": "ceil(utf8_bytes / 4)",
        "requested_max_tokens": budget.max_tokens,
        "requested_max_bytes": budget.max_bytes,
        "effective_max_bytes": cap,
        "priority_properties": budget.priority_properties,
        "sections": sections,
    })
}

/// Establish the shaping context for the top-level response of the call: for a
/// history response, capture the parent entity id so version fetch handles can
/// address the exact superseded version via `get_node_at_time` /
/// `get_edge_at_time`. For a read at one past time, capture that time.
fn derive_ctx<'a>(value: &Value, source: &'a PageSource<'_>) -> ShapeCtx<'a> {
    match source.tool {
        "get_node_history" => ShapeCtx {
            history_parent_id: value.get("node_id").cloned(),
            history_shows_namespace: value.get("namespace").is_some(),
            ..ShapeCtx::default()
        },
        "get_edge_history" => ShapeCtx {
            history_parent_id: value.get("edge_id").cloned(),
            history_is_edge: true,
            history_shows_namespace: value.get("namespace").is_some(),
            ..ShapeCtx::default()
        },
        _ => ShapeCtx {
            read_at: match &source.read {
                ReadPoints::At(point) => Some(point),
                ReadPoints::Current | ReadPoints::Rows(_) => None,
            },
            ..ShapeCtx::default()
        },
    }
}

/// Apply `rung` to the response and add up what it returns. When each row was
/// read at its own time, `rung` runs once per row, with that time.
fn sum_over_reads(
    value: &mut Value,
    read: &ReadPoints,
    ctx: &ShapeCtx<'_>,
    rung: impl Fn(&mut Value, &ShapeCtx<'_>) -> usize,
) -> usize {
    let ReadPoints::Rows(points) = read else {
        return rung(value, ctx);
    };
    let Some(Value::Array(rows)) = value.get_mut("rows") else {
        return 0;
    };
    rows.iter_mut()
        .zip(points)
        .map(|(row, point)| {
            let ctx = ShapeCtx {
                read_at: point.as_ref(),
                ..ctx.clone()
            };
            rung(row, &ctx)
        })
        .sum()
}

/// Does this object look like an entity carrying a `properties` object?
fn is_entity_object(map: &Map<String, Value>) -> bool {
    map.get("properties").map(Value::is_object).unwrap_or(false)
}

/// Does this object look like a bi-temporal history *version* (as emitted by
/// `VersionRow`) rather than a live entity? A version carries
/// `version_id` and its own valid/transaction coordinates, but no `id`.
fn is_history_version(map: &Map<String, Value>) -> bool {
    map.contains_key("version_id")
        && map.contains_key("valid_from")
        && map.contains_key("transaction_from")
        && !map.contains_key("id")
}

/// Build the concrete fetch handle that retrieves this entity's full content.
///
/// * An entity of a current read → `get_node`/`get_edge` by id.
/// * An entity of a read at a past time → `get_node_at_time`/`get_edge_at_time`
///   at that time (Issue #4224). A cursor page counts as one: it reads the
///   snapshot of its scan.
/// * A history version → the same tools, addressing the exact superseded
///   version by the parent id (threaded via `ctx`) plus the version's own
///   valid/transaction coordinates (Issue #3353 F2).
///
/// In the last two cases a plain `get_node` would return the *current* state,
/// not the version that the row showed.
///
/// These tools read only the `default` namespace unless told otherwise, so the
/// handle of an entity that shows another one asks for every namespace
/// (Issue #4234). It does not name the namespace: a read that names one with no
/// registry entry is refused, and the id is enough to find the entity.
fn entity_fetch_handle(map: &Map<String, Value>, ctx: &ShapeCtx<'_>) -> Value {
    let mut handle = default_namespace_handle(map, ctx);
    let outside_default = if is_history_version(map) {
        ctx.history_shows_namespace
    } else {
        map.contains_key("namespace")
    };
    if outside_default {
        handle["arguments"]["namespace"] = json!("all");
    }
    handle
}

/// [`entity_fetch_handle`] for an entity in the `default` namespace.
fn default_namespace_handle(map: &Map<String, Value>, ctx: &ShapeCtx<'_>) -> Value {
    let field = |key: &str| map.get(key).cloned().unwrap_or(Value::Null);
    if is_history_version(map) {
        return at_time_handle(
            ctx.history_is_edge,
            ctx.history_parent_id.clone().unwrap_or(Value::Null),
            field("valid_from"),
            field("transaction_from"),
        );
    }

    let is_edge = map.contains_key("source_id") || map.contains_key("target_id");
    let id = field("id");
    if let Some(point) = ctx.read_at {
        return at_time_handle(
            is_edge,
            id,
            json!(point.valid_time),
            json!(point.transaction_time),
        );
    }
    if is_edge {
        json!({
            "tool": "get_edge",
            "arguments": { "edge_id": id, "include_vectors": true },
        })
    } else {
        json!({
            "tool": "get_node",
            "arguments": { "node_id": id, "include_vectors": true },
        })
    }
}

/// The call that reads one entity at a bi-temporal point. It returns full
/// vectors without an argument for it.
fn at_time_handle(is_edge: bool, id: Value, valid_time: Value, transaction_time: Value) -> Value {
    let (tool, id_key) = if is_edge {
        ("get_edge_at_time", "edge_id")
    } else {
        ("get_node_at_time", "node_id")
    };
    json!({
        "tool": tool,
        "arguments": {
            id_key: id,
            "valid_time": valid_time,
            "transaction_time": transaction_time,
        },
    })
}

/// Rung 2: elide bulky, unprotected property *values* in place. Returns the
/// number of values elided. A value is elided only when its `{elided,...}`
/// descriptor serializes *smaller* than the value it replaces, so this rung can
/// never enlarge the response (Issue #3353 F3).
fn elide_bulky_properties(
    value: &mut Value,
    priority: &HashSet<&str>,
    ctx: &ShapeCtx<'_>,
) -> usize {
    let mut count = 0;
    match value {
        Value::Object(map) => {
            if is_entity_object(map) {
                let handle = entity_fetch_handle(map, ctx);
                if let Some(Value::Object(props)) = map.get_mut("properties") {
                    for (key, val) in props.iter_mut() {
                        if priority.contains(key.as_str()) {
                            continue;
                        }
                        if already_elided(val) {
                            continue;
                        }
                        let size = measured_bytes(val);
                        if size <= BULKY_PROP_THRESHOLD_BYTES {
                            continue;
                        }
                        let descriptor = json!({
                            "elided": true,
                            "reason": "budget",
                            "type": json_type_name(val),
                            "size_bytes": size,
                            "fetch": handle.clone(),
                        });
                        // Monotonicity guard: never replace a value with a
                        // descriptor that is not strictly smaller than it.
                        if measured_bytes(&descriptor) < size {
                            *val = descriptor;
                            count += 1;
                        }
                    }
                }
            }
            // Recurse into all children to reach nested entity objects
            // (traverse results, query rows, history versions, ...). Thread the
            // history context so version handles keep addressing their parent.
            let child = child_ctx(map, ctx);
            for (_k, c) in map.iter_mut() {
                count += elide_bulky_properties(c, priority, &child);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                count += elide_bulky_properties(item, priority, ctx);
            }
        }
        _ => {}
    }
    count
}

/// Rung 3: reduce each entity's `properties` to protected keys only. Returns the
/// number of entities summarized (i.e. that dropped at least one property).
fn summarize_entities(value: &mut Value, priority: &HashSet<&str>, ctx: &ShapeCtx<'_>) -> usize {
    let mut count = 0;
    match value {
        Value::Object(map) => {
            if is_entity_object(map) {
                let handle = entity_fetch_handle(map, ctx);
                if let Some(Value::Object(props)) = map.get_mut("properties") {
                    let original_len = props.len();
                    let mut kept = Map::new();
                    for (key, val) in props.iter() {
                        if priority.contains(key.as_str()) {
                            kept.insert(key.clone(), val.clone());
                        }
                    }
                    let dropped = original_len - kept.len();
                    if dropped > 0 {
                        kept.insert(
                            "_budget_omitted".to_string(),
                            json!({
                                "omitted_properties": dropped,
                                "reason": "budget",
                                "fetch": handle,
                            }),
                        );
                        count += 1;
                    }
                    *props = kept;
                }
            }
            let child = child_ctx(map, ctx);
            for (_k, c) in map.iter_mut() {
                count += summarize_entities(c, priority, &child);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                count += summarize_entities(item, priority, ctx);
            }
        }
        _ => {}
    }
    count
}

/// Refine the shaping context when recursing into `map`'s children: a history
/// wrapper (`node_id`/`edge_id` + a `versions` array) establishes the parent id
/// used by its version fetch handles.
fn child_ctx<'a>(map: &Map<String, Value>, inherited: &ShapeCtx<'a>) -> ShapeCtx<'a> {
    if map.get("versions").map(Value::is_array).unwrap_or(false) {
        if let Some(id) = map.get("node_id") {
            return ShapeCtx {
                history_parent_id: Some(id.clone()),
                history_is_edge: false,
                history_shows_namespace: map.contains_key("namespace"),
                read_at: inherited.read_at,
            };
        }
        if let Some(id) = map.get("edge_id") {
            return ShapeCtx {
                history_parent_id: Some(id.clone()),
                history_is_edge: true,
                history_shows_namespace: map.contains_key("namespace"),
                read_at: inherited.read_at,
            };
        }
    }
    inherited.clone()
}

/// The page a rung-4 cut is made in: what the resume call must repeat, and
/// where it must stop.
struct RequestedPage<'a> {
    source: &'a PageSource<'a>,
    /// Offset of the page's first row.
    offset: u64,
    /// Offset just past the page's window, when more rows follow the page.
    /// `None` when nothing follows it, or when the page is not offset-paged
    /// (cursor paging reports no `next_offset`).
    end: Option<u64>,
}

impl<'a> RequestedPage<'a> {
    fn new(map: &Map<String, Value>, source: &'a PageSource<'a>) -> Self {
        // Prefer the echoed response `offset` (the server clamps it), falling
        // back to the request argument, defaulting to 0.
        let offset = map
            .get("offset")
            .and_then(Value::as_u64)
            .or_else(|| source.args.get("offset").and_then(Value::as_u64))
            .unwrap_or(0);
        Self {
            source,
            offset,
            end: map.get("next_offset").and_then(Value::as_u64),
        }
    }

    /// Where the scan goes on when `retained` rows are kept: the first dropped
    /// row.
    fn cut_point(&self, retained: usize) -> ResumeAt {
        let offset = match &self.source.rows {
            PageRows::Cursor(cursor) => {
                return ResumeAt::Cursor {
                    token: cursor.token_after(retained),
                    ttl_seconds: cursor.ttl_seconds(),
                };
            }
            PageRows::Offsets(offsets) => offsets.get(retained).copied(),
            PageRows::Contiguous => None,
        };
        if is_offset_paginated_tool(self.source.tool) {
            ResumeAt::Offset(offset.unwrap_or_else(|| self.offset.saturating_add(retained as u64)))
        } else {
            ResumeAt::Unsupported
        }
    }
}

/// Rung 4: truncate top-level entity arrays so the whole *assembled* response
/// (object plus its budget/disclosure block) fits `cap`. Returns one disclosure
/// section per truncated array and rewrites the object's pagination/count
/// siblings so a paginating caller sees no gap and no duplicate (Issue #3353
/// F1). Deterministic: elements are kept as a prefix (stable order) and only the
/// tail is dropped.
///
/// A cursor page keeps at least one element, even when that does not fit: the
/// cursor of an empty page is the one the caller sent, so a caller that follows
/// it would never reach the end. [`shape_response`] then answers with the
/// too-small error.
fn truncate_arrays_to_fit(
    value: &mut Value,
    source: &PageSource<'_>,
    cap: u64,
    budget: &BudgetRequest,
    base_sections: &[Value],
) -> Vec<Value> {
    let map = match value {
        Value::Object(m) => m,
        _ => return Vec::new(),
    };
    // Read before any cut, because a cut rewrites `next_offset`.
    let page = RequestedPage::new(map, source);
    let mut sections = base_sections.to_vec();
    let min_len = usize::from(matches!(source.rows, PageRows::Cursor(_)));

    // Identify top-level fields that are arrays of entity objects, largest first
    // for deterministic, greatest-impact-first truncation.
    let mut array_fields: Vec<(String, usize)> = map
        .iter()
        .filter_map(|(k, v)| match v {
            Value::Array(items) if items.iter().any(is_entity_array_element) => {
                Some((k.clone(), measured_bytes(v)))
            }
            _ => None,
        })
        .collect();
    array_fields.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    for (field, _) in array_fields {
        let original_len = match map.get(&field) {
            Some(Value::Array(items)) => items.len(),
            _ => continue,
        };

        // Fast-exit when the fully-assembled candidate already fits with this
        // field untouched.
        if assembled_len(map, budget, cap, &sections, &page, &field, original_len) <= cap as usize {
            continue;
        }

        // Binary search the largest prefix length whose *assembled* candidate
        // (including the finalized budget block) stays within budget (F4).
        let mut lo = min_len.min(original_len);
        let mut hi = original_len;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if assembled_len(map, budget, cap, &sections, &page, &field, mid) <= cap as usize {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        set_array_prefix(map, &field, lo);
        let omitted = original_len - lo;
        if omitted > 0 {
            let resume = page.cut_point(lo);
            sections.push(truncation_section(&page, &field, lo, omitted, &resume));
            rewrite_pagination_siblings(map, &field, lo, &resume);
        }
    }
    sections.split_off(base_sections.len())
}

/// The disclosure section for `field` cut to its first `retained` elements.
fn truncation_section(
    page: &RequestedPage<'_>,
    field: &str,
    retained: usize,
    omitted: usize,
    resume: &ResumeAt,
) -> Value {
    json!({
        "section": field,
        "rung": "counts_and_handles",
        "returned": retained,
        "omitted_count": omitted,
        "fetch": truncation_fetch_handle(page, resume, omitted),
    })
}

/// Measure the assembled candidate (object + budget block) with `field`
/// tentatively truncated to `prefix_len`, without permanently mutating `map`.
/// Used inside the rung-4 search so the *finalized* response size — including
/// the budget and disclosure metadata appended afterward — is what is bounded
/// by `cap` (Issue #3353 F4).
///
/// Called `O(log n)` times per truncated field by the binary search in
/// [`truncate_arrays_to_fit`]. Rather than `map.clone()`-ing the whole
/// (possibly large) response object per probe, this mutates `map` in place —
/// moving `field`'s dropped suffix aside instead of cloning it, and
/// snapshotting only the handful of small scalar siblings
/// (`rewrite_pagination_siblings` touches) — then reverts every change before
/// returning, so `map` is bit-for-bit unchanged from the caller's perspective.
fn assembled_len(
    map: &mut Map<String, Value>,
    budget: &BudgetRequest,
    cap: u64,
    prior_sections: &[Value],
    page: &RequestedPage<'_>,
    field: &str,
    prefix_len: usize,
) -> usize {
    // Move (never clone) the elements beyond `prefix_len` out of `field`'s
    // array; `None` means "nothing to truncate" (field absent/non-array, or
    // `prefix_len` already covers it), matching the prior `unwrap_or(prefix_len)`
    // (omitted == 0) fallback.
    let suffix = match map.get_mut(field) {
        Some(Value::Array(items)) if prefix_len < items.len() => Some(items.split_off(prefix_len)),
        _ => None,
    };
    let omitted = suffix.as_ref().map_or(0, Vec::len);

    // Snapshot the small scalar siblings `rewrite_pagination_siblings` may
    // write, so they can be restored byte-for-byte after measuring.
    let saved_siblings = PAGINATION_SIBLINGS.map(|key| (key, map.get(key).cloned()));

    let mut sections: Vec<Value> = prior_sections.to_vec();
    if omitted > 0 {
        let resume = page.cut_point(prefix_len);
        rewrite_pagination_siblings(map, field, prefix_len, &resume);
        // The disclosure that will be emitted, not an estimate: the resume
        // call repeats the caller's arguments, which can be any length.
        sections.push(truncation_section(
            page, field, prefix_len, omitted, &resume,
        ));
    }
    map.insert(
        "budget".to_string(),
        budget_block(Rung::CountsAndHandles, budget, cap, sections),
    );

    let bytes = measured_bytes_map(map);

    // Revert every mutation above, in reverse: `map` must be exactly as the
    // caller left it once this probe returns.
    map.remove("budget");
    if omitted > 0 {
        for (key, saved) in saved_siblings {
            match saved {
                Some(v) => {
                    map.insert(key.to_string(), v);
                }
                None => {
                    map.remove(key);
                }
            }
        }
    }
    if let Some(suffix) = suffix
        && let Some(Value::Array(items)) = map.get_mut(field)
    {
        items.extend(suffix);
    }

    bytes
}

/// Build the rung-4 truncation fetch handle. Paginated tools (those that accept
/// an `offset`) get a concrete resume call for the rest of the requested page:
/// `offset` moves to the first dropped row and, when more rows follow the page,
/// `limit` shrinks so the call stops where the page did (Issue #4094). A cursor
/// page gets the call that continues its scan there (Issue #4164).
/// Non-paginated tools get an honest disclosure that does not reference an
/// offset they do not have (Issue #3353 F5).
fn truncation_fetch_handle(page: &RequestedPage<'_>, resume: &ResumeAt, omitted: usize) -> Value {
    let tool = page.source.tool;
    match resume {
        ResumeAt::Offset(cut) => {
            let mut resume_args = page.source.args.as_object().cloned().unwrap_or_default();
            // Strip the budget knobs so the resume call returns the full remainder.
            resume_args.remove("max_response_tokens");
            resume_args.remove("max_response_bytes");
            resume_args.remove("priority_properties");
            resume_args.insert("offset".to_string(), json!(cut));
            if let Some(end) = page.end {
                // The rest of the page's window, not `omitted`: a provenance filter
                // or a deleted node leaves a page with fewer rows than its window,
                // and a limit of `omitted` would then stop before the last of them.
                let limit = end.saturating_sub(*cut).max(omitted as u64);
                resume_args.insert("limit".to_string(), json!(limit));
            }
            json!({
                "tool": tool,
                "arguments": Value::Object(resume_args),
                "reason": "budget_truncated",
                "hint": "call this to retrieve the omitted results, then continue paging with \
                         `next_offset`",
            })
        }
        ResumeAt::Cursor { token, .. } => json!({
            "tool": tool,
            "arguments": { "cursor": token },
            "reason": "budget_truncated",
            "hint": "call this to continue the scan at the first omitted result; it is the same \
                     call as following this response's `cursor`",
        }),
        ResumeAt::Unsupported => json!({
            "tool": tool,
            "reason": "budget_truncated",
            "hint": "re-request with a larger max_response_tokens/max_response_bytes to retrieve \
                     the omitted results (this tool does not page by offset)",
        }),
    }
}

/// Does this tool accept an `offset` argument for prefix pagination, so a
/// concrete offset-advancing resume handle is meaningful?
fn is_offset_paginated_tool(tool: &str) -> bool {
    matches!(tool, "list_nodes" | "traverse" | "find_nodes_at_time")
}

/// The keys [`rewrite_pagination_siblings`] may write.
const PAGINATION_SIBLINGS: [&str; 7] = [
    "count",
    "row_count",
    "truncated",
    "has_more",
    "next_offset",
    "cursor",
    "cursor_ttl_seconds",
];

/// After truncating `field` to `retained` elements, rewrite the object's own
/// pagination/count siblings so they describe the retained prefix rather than
/// the original (untruncated) page (Issue #3353 F1). This prevents the
/// disclosed `next_offset` or `cursor` from skipping the dropped rows.
fn rewrite_pagination_siblings(
    map: &mut Map<String, Value>,
    field: &str,
    retained: usize,
    resume: &ResumeAt,
) {
    // The count sibling co-located with each known array shape.
    let count_key = match field {
        "nodes" | "edges" | "results" => Some("count"),
        "rows" => Some("row_count"),
        _ => None,
    };
    if let Some(key) = count_key
        && map.contains_key(key)
    {
        map.insert(key.to_string(), json!(retained));
    }

    // A `query`-style `truncated` flag becomes true.
    if map.contains_key("truncated") {
        map.insert("truncated".to_string(), json!(true));
    }

    // Mark `has_more` and set the position of the next page, so a paginating
    // caller resumes exactly where the page was cut.
    if map.contains_key("has_more") {
        map.insert("has_more".to_string(), json!(true));
    }
    match resume {
        ResumeAt::Offset(cut) => {
            map.insert("next_offset".to_string(), json!(cut));
        }
        ResumeAt::Cursor { token, ttl_seconds } => {
            map.insert("cursor".to_string(), json!(token));
            map.insert("cursor_ttl_seconds".to_string(), json!(ttl_seconds));
        }
        ResumeAt::Unsupported => {}
    }
    // `total_matching`, when present, already counts the full matching set and
    // remains correct; it is deliberately left unchanged.
}

/// Truncate `map[field]` (an array) to its first `len` elements in place.
fn set_array_prefix(map: &mut Map<String, Value>, field: &str, len: usize) {
    if let Some(Value::Array(items)) = map.get_mut(field) {
        items.truncate(len);
    }
}

/// Is this array element an entity object (directly or via a nested wrapper)?
fn is_entity_array_element(item: &Value) -> bool {
    match item {
        Value::Object(map) => {
            is_entity_object(map)
                || is_history_version(map)
                || map.values().any(is_entity_array_element)
        }
        _ => false,
    }
}

fn already_elided(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|m| m.get("elided"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod unit_tests;
