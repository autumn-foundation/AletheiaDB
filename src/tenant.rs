//! Multi-tenant isolation runtime (Issue #3365).
//!
//! A [`TenantManager`] serves many isolated logical databases from **one
//! process**. Each tenant is a *fully separate* [`AletheiaDB`] instance: its own
//! nodes, edges, bi-temporal history, vector indexes, constraints, schema, WAL,
//! and (for a durable deployment) its own on-disk directory. Because the
//! instances share no storage, no locks, and no ID space, the core isolation
//! guarantees fall out **by construction** rather than from per-query filtering:
//!
//! - **Hard data isolation** — no query surface can return another tenant's data
//!   under any parameterization, because a tenant handle only ever touches its
//!   own [`AletheiaDB`]. Traversal, k-NN, `AS OF` reads, changefeed, and every
//!   error message are scoped to a single instance.
//! - **Temporal invariants compose** — each tenant's valid/tx-time semantics,
//!   WAL durability, and crash recovery are exactly a single-tenant database's,
//!   because that is literally what each tenant is. One tenant can be backed
//!   up / restored (`.albk`, Issue #3217) independently of the others.
//! - **Blast-radius containment** — one tenant hitting a quota, erroring, or
//!   being deleted touches only its own map entry and directory; every other
//!   tenant is a separate `Arc<AletheiaDB>` with a separate lock graph, so a
//!   saturating writer in one tenant does not stall another's reads.
//! - **ID / business-key collision is harmless** — two tenants may both have a
//!   node id `1` named "Alice" with no interference.
//!
//! ## v1 caveat: the string interner is process-global
//!
//! One thing is *not* per-tenant: the string interner
//! ([`GLOBAL_INTERNER`](crate::core::GLOBAL_INTERNER)) that maps labels,
//! edge-types, and property **keys** to ids is shared across every `AletheiaDB`
//! in the process. Saving a tenant's indexes (and taking its backup) also
//! interns its string property *values*. No read surface enumerates the
//! interner, and a tenant's storage only ever references ids it interned
//! itself. A tenant's `.albk` backup ([`TenantHandle::backup`]) carries only
//! the strings that tenant's data references; every other position of its
//! string table is empty. A durable tenant's own index and checkpoint files
//! under `{root}/tenants/{id}` still hold the whole table, so they are
//! operator-only files: do not hand them to a tenant.
//! But the interner's capacity is a *shared* resource: a tenant writing an
//! unbounded number of *distinct* labels/keys could exhaust the process-wide cap
//! and make other tenants' schema-introducing writes fail, and interner ids are
//! not reclaimed when a tenant is deleted. Per-tenant interners (which would also
//! remove the shared cap) are a deliberate follow-up; size the cap for the
//! expected tenant count in the meantime. The count/byte quotas here bound
//! per-tenant node/edge/storage growth, not distinct-vocabulary cardinality.
//!
//! # Quotas
//!
//! Each tenant carries a [`TenantQuota`] (adjustable after creation). Writes that
//! would exceed a quota are rejected with a structured
//! [`TenantError::QuotaExceeded`] (→ `RESOURCE_EXHAUSTED`) **before** the write
//! is applied — never a partial write. Node- and edge-count limits are enforced
//! **precisely** via an atomic reservation of each commit's net growth, taken
//! before the write is logged and released on failure, so concurrent writers
//! can never race past the cap. The two byte
//! dimensions (vector-index memory, total storage) are enforced **best-effort**
//! against O(1) estimators (see [`TenantHandle::usage`]); exact byte accounting
//! is a documented v1 follow-up.
//!
//! # Every write path is enforced
//!
//! The quota is enforced at commit: each tenant database carries its tenant's
//! ledger as its [`WriteAdmission`](crate::core::write_admission::WriteAdmission),
//! and every transaction it commits reserves its net node/edge growth there
//! before anything is logged. So the quota binds the same way through
//! [`TenantHandle`]'s `create_*` / `delete_*` methods, through
//! [`TenantHandle::db`], and through the tenant-scoped MCP server
//! ([`TenantHandle::mcp_server`]) and any other surface built on the tenant's
//! database. Before this, only the handle's methods checked the quota, and an
//! agent on the tenant's MCP server could write past it without limit.
//!
//! # Single-tenant default
//!
//! `AletheiaDB::new()` / `open()` are untouched and carry zero tenant overhead. A
//! deployment that never constructs a [`TenantManager`] preserves 100% of current
//! behavior with zero configuration.

use crate::core::error::{Error, Result};
use crate::core::id::{EdgeId, NodeId};
use crate::core::property::PropertyMap;
use crate::core::temporal::time;
use crate::core::tenant::{
    QuotaDimension, TenantError, TenantId, TenantInfo, TenantQuota, TenantUsage,
};
use crate::core::write_admission::{AdmissionTicket, WriteAdmission, WriteDelta};
use crate::db::AletheiaDB;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "serde")]
mod persist;

/// Rough per-entity byte cost used by the best-effort `storage_bytes` estimator.
/// Deliberately coarse — the byte quotas are capacity guard-rails, not exact
/// accounting (see the module docs).
const EST_ENTITY_BYTES: u64 = 256;
/// Rough per-historical-version byte cost for the `storage_bytes` estimator.
const EST_VERSION_BYTES: u64 = 128;
/// Bytes per f32 vector component, for the `vector_index_bytes` estimator.
const BYTES_PER_VECTOR_COMPONENT: u64 = 4;

/// One tenant: an isolated [`AletheiaDB`] plus its quota ledger. Held behind an
/// `Arc` so a [`TenantHandle`] can outlive a concurrent `delete_tenant` of the
/// *registry entry* without tearing the database out from under an in-flight
/// read.
pub(crate) struct Tenant {
    id: TenantId,
    db: Arc<AletheiaDB>,
    created_at_micros: i64,
    /// The on-disk data directory for a durable tenant, or `None` when ephemeral.
    data_dir: Option<PathBuf>,
    /// The quota and exact counters. The same ledger is installed in `db` as its
    /// commit-time [`WriteAdmission`], so every commit is counted and checked.
    ledger: Arc<TenantLedger>,
}

impl Tenant {
    /// Wrap a freshly built tenant database: seed the counters from its storage
    /// and install the quota ledger as the database's write admission.
    fn new(
        id: TenantId,
        db: Arc<AletheiaDB>,
        created_at_micros: i64,
        data_dir: Option<PathBuf>,
        quota: TenantQuota,
    ) -> Arc<Self> {
        let ledger = Arc::new(TenantLedger {
            id: id.clone(),
            db: Arc::downgrade(&db),
            quota: RwLock::new(quota),
            counts: Arc::new(EntityCounts::default()),
        });
        ledger.seed_counters(&db);
        let admission: Arc<dyn WriteAdmission> = Arc::clone(&ledger) as Arc<dyn WriteAdmission>;
        // `db` was built for this tenant and is not shared yet, so the cell is
        // empty and `set` cannot fail.
        let _ = db.write_admission.set(admission);
        Arc::new(Self {
            id,
            db,
            created_at_micros,
            data_dir,
            ledger,
        })
    }

    fn quota(&self) -> TenantQuota {
        *self.ledger.quota.read()
    }

    fn usage(&self) -> TenantUsage {
        TenantUsage {
            node_count: self.ledger.counts.nodes.load(Ordering::Acquire),
            edge_count: self.ledger.counts.edges.load(Ordering::Acquire),
            vector_index_bytes: estimate_vector_index_bytes(&self.db),
            storage_bytes: estimate_storage_bytes(&self.db),
        }
    }

    fn info(&self) -> TenantInfo {
        TenantInfo {
            id: self.id.clone(),
            created_at_micros: self.created_at_micros,
            quota: self.quota(),
        }
    }
}

/// A tenant's quota and its exact current-state node/edge counters.
///
/// Installed in the tenant's database as its [`WriteAdmission`]: every commit,
/// whatever surface issued it (the handle, `db()`, the tenant-scoped MCP
/// server), reserves its net growth here before it is logged and records its
/// deletes after it applies.
pub(crate) struct TenantLedger {
    id: TenantId,
    /// The tenant's database, for the byte estimators. Weak: the database owns
    /// this ledger through its admission cell.
    db: std::sync::Weak<AletheiaDB>,
    quota: RwLock<TenantQuota>,
    /// The exact counters, shared with each in-flight [`QuotaTicket`].
    counts: Arc<EntityCounts>,
}

/// Exact current-state entity counts, seeded from storage at open and kept in
/// lockstep by every commit. They double as the count-quota reservation
/// counters: a commit's growth is added before it is logged.
#[derive(Default)]
struct EntityCounts {
    nodes: AtomicU64,
    edges: AtomicU64,
}

impl TenantLedger {
    fn seed_counters(&self, db: &AletheiaDB) {
        let stats = db.stats();
        self.counts
            .nodes
            .store(stats.current.node_count as u64, Ordering::Release);
        self.counts
            .edges
            .store(stats.current.edge_count as u64, Ordering::Release);
    }

    fn check_byte_quotas(&self, quota: &TenantQuota) -> Result<()> {
        if quota.max_vector_index_bytes.is_none() && quota.max_storage_bytes.is_none() {
            return Ok(());
        }
        let Some(db) = self.db.upgrade() else {
            return Ok(());
        };
        if let Some(limit) = quota.max_vector_index_bytes {
            let current = estimate_vector_index_bytes(&db);
            if current >= limit {
                return Err(self.quota_error(QuotaDimension::VectorIndexBytes, current, limit));
            }
        }
        if let Some(limit) = quota.max_storage_bytes {
            let current = estimate_storage_bytes(&db);
            if current >= limit {
                return Err(self.quota_error(QuotaDimension::StorageBytes, current, limit));
            }
        }
        Ok(())
    }

    fn quota_error(&self, dimension: QuotaDimension, current: u64, limit: u64) -> Error {
        quota_exceeded(&self.id, dimension, current, limit)
    }
}

impl WriteAdmission for TenantLedger {
    fn admit(&self, delta: &WriteDelta) -> Result<Box<dyn AdmissionTicket>> {
        let quota = *self.quota.read();
        if delta.grows_storage() {
            self.check_byte_quotas(&quota)?;
        }
        let nodes = delta.net_nodes_added();
        reserve_count(
            &self.counts.nodes,
            nodes,
            quota.max_nodes,
            QuotaDimension::Nodes,
            &self.id,
        )?;
        let edges = delta.net_edges_added();
        if let Err(e) = reserve_count(
            &self.counts.edges,
            edges,
            quota.max_edges,
            QuotaDimension::Edges,
            &self.id,
        ) {
            self.counts.nodes.fetch_sub(nodes, Ordering::AcqRel);
            return Err(e);
        }
        Ok(Box::new(QuotaTicket {
            counts: Arc::clone(&self.counts),
            nodes_reserved: nodes,
            edges_reserved: edges,
            nodes_freed: delta.net_nodes_removed(),
            edges_freed: delta.net_edges_removed(),
            committed: false,
        }))
    }
}

/// Add `n` to `counter` unless that would pass `limit`.
fn reserve_count(
    counter: &AtomicU64,
    n: u64,
    limit: Option<u64>,
    dimension: QuotaDimension,
    tenant: &TenantId,
) -> Result<()> {
    if n == 0 {
        return Ok(());
    }
    match limit {
        None => {
            counter.fetch_add(n, Ordering::AcqRel);
            Ok(())
        }
        Some(max) => loop {
            let cur = counter.load(Ordering::Acquire);
            if cur.saturating_add(n) > max {
                return Err(quota_exceeded(tenant, dimension, cur, max));
            }
            if counter
                .compare_exchange_weak(cur, cur + n, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(());
            }
        },
    }
}

fn quota_exceeded(tenant: &TenantId, dimension: QuotaDimension, current: u64, limit: u64) -> Error {
    Error::Tenant(TenantError::QuotaExceeded {
        tenant: tenant.as_str().to_string(),
        dimension,
        current,
        limit,
    })
}

fn saturating_dec(counter: &AtomicU64, n: u64) {
    if n == 0 {
        return;
    }
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let next = cur.saturating_sub(n);
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(observed) => cur = observed,
        }
    }
}

/// One commit's reservation against a [`TenantLedger`]. Dropped without
/// [`commit`](AdmissionTicket::commit) (the commit failed), it gives the
/// reserved growth back. Committed, it keeps the growth and records the
/// commit's net deletes.
struct QuotaTicket {
    counts: Arc<EntityCounts>,
    nodes_reserved: u64,
    edges_reserved: u64,
    nodes_freed: u64,
    edges_freed: u64,
    committed: bool,
}

impl AdmissionTicket for QuotaTicket {
    fn commit(mut self: Box<Self>) {
        self.committed = true;
        saturating_dec(&self.counts.nodes, self.nodes_freed);
        saturating_dec(&self.counts.edges, self.edges_freed);
    }
}

impl Drop for QuotaTicket {
    fn drop(&mut self) {
        if !self.committed {
            saturating_dec(&self.counts.nodes, self.nodes_reserved);
            saturating_dec(&self.counts.edges, self.edges_reserved);
        }
    }
}

/// Best-effort vector-index memory estimate (see the module docs).
fn estimate_vector_index_bytes(db: &AletheiaDB) -> u64 {
    let dims_sum: u64 = db
        .current
        .list_vector_indexes()
        .iter()
        .map(|i| i.dimensions as u64)
        .sum();
    let vectors = db.current.vector_count() as u64;
    dims_sum
        .saturating_mul(vectors)
        .saturating_mul(BYTES_PER_VECTOR_COMPONENT)
}

/// Best-effort total-storage estimate (see the module docs).
fn estimate_storage_bytes(db: &AletheiaDB) -> u64 {
    let stats = db.stats();
    let entities = (stats.current.node_count as u64) + (stats.current.edge_count as u64);
    let versions = (stats.historical.total_node_versions as u64)
        + (stats.historical.total_edge_versions as u64);
    entities
        .saturating_mul(EST_ENTITY_BYTES)
        .saturating_add(versions.saturating_mul(EST_VERSION_BYTES))
}

/// A cheap, cloneable handle bound to exactly one tenant (Issue #3365).
///
/// All reads/queries go through [`db`](Self::db) (fully isolated). Writes may go
/// through this handle's `create_*` / `delete_*` methods or through `db()`: the
/// quota is enforced at commit either way. A connection or session binds to one tenant by holding one handle;
/// the tenant claim a #3350 identity carries maps 1:1 onto which handle it is
/// issued.
#[derive(Clone)]
pub struct TenantHandle {
    tenant: Arc<Tenant>,
}

impl TenantHandle {
    /// The tenant's identifier.
    #[must_use]
    pub fn id(&self) -> &TenantId {
        &self.tenant.id
    }

    /// The underlying isolated [`AletheiaDB`], for **reads, queries, and index
    /// management** — every read surface is fully tenant-scoped by construction.
    ///
    /// Writes issued directly through it (`db().create_node(...)`, a Cypher
    /// write, `apply_batch`, …) are quota-enforced and counted in
    /// [`usage`](Self::usage) exactly like the handle's own `create_*` /
    /// `delete_*` methods: the tenant's quota is checked when the transaction
    /// commits.
    #[must_use]
    pub fn db(&self) -> &Arc<AletheiaDB> {
        &self.tenant.db
    }

    /// Public metadata for this tenant (id, creation time, current quota).
    #[must_use]
    pub fn info(&self) -> TenantInfo {
        self.tenant.info()
    }

    /// This tenant's current resource quota.
    #[must_use]
    pub fn quota(&self) -> TenantQuota {
        self.tenant.quota()
    }

    /// Replace this tenant's quota (takes effect on the next write). Lowering a
    /// limit below current usage never retroactively deletes data; it simply
    /// rejects further growth on that dimension until usage drops back under the
    /// new limit.
    pub fn set_quota(&self, quota: TenantQuota) {
        *self.tenant.ledger.quota.write() = quota;
    }

    /// A point-in-time usage snapshot (O(1) counters), suitable for metering.
    ///
    /// Node/edge counts are exact for every committed write, whichever surface
    /// made it; the two byte fields are best-effort estimates.
    #[must_use]
    pub fn usage(&self) -> TenantUsage {
        self.tenant.usage()
    }

    /// Create a node, enforcing the tenant's node-count and byte quotas.
    ///
    /// # Errors
    ///
    /// [`TenantError::QuotaExceeded`] (→ `RESOURCE_EXHAUSTED`) if the write would
    /// exceed a quota — rejected atomically, with no partial write. Otherwise any
    /// error the underlying [`AletheiaDB::create_node`] returns.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_node(&self, label: &str, properties: PropertyMap) -> Result<NodeId> {
        self.tenant.db.create_node(label, properties)
    }

    /// Create a node in an intra-tenant namespace (Issue #3349), enforcing the
    /// tenant's quotas. Namespaces scope data *within* one tenant; they are not a
    /// tenant boundary.
    ///
    /// # Errors
    ///
    /// See [`create_node`](Self::create_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_node_in_namespace(
        &self,
        label: &str,
        properties: PropertyMap,
        namespace: impl AsRef<str>,
    ) -> Result<NodeId> {
        let id = self
            .tenant
            .db
            .create_node_in_namespace(label, properties, namespace)?;
        Ok(id)
    }

    /// Create an edge, enforcing the tenant's edge-count and byte quotas.
    ///
    /// # Errors
    ///
    /// See [`create_node`](Self::create_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_edge(
        &self,
        source: NodeId,
        target: NodeId,
        label: &str,
        properties: PropertyMap,
    ) -> Result<EdgeId> {
        let id = self
            .tenant
            .db
            .create_edge(source, target, label, properties)?;
        Ok(id)
    }

    /// Create an edge in an intra-tenant namespace (Issue #3349). See
    /// [`create_edge`](Self::create_edge) and
    /// [`create_node_in_namespace`](Self::create_node_in_namespace).
    ///
    /// # Errors
    ///
    /// See [`create_node`](Self::create_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_edge_in_namespace(
        &self,
        source: NodeId,
        target: NodeId,
        label: &str,
        properties: PropertyMap,
        namespace: impl AsRef<str>,
    ) -> Result<EdgeId> {
        let id = self
            .tenant
            .db
            .create_edge_in_namespace(source, target, label, properties, namespace)?;
        Ok(id)
    }

    /// Delete a node (without deleting connected edges), keeping the usage
    /// counter in sync. See [`AletheiaDB::delete_node_with_valid_time`].
    ///
    /// # Errors
    ///
    /// Any error the underlying delete returns; on error the usage counter is
    /// left unchanged.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_node(&self, node_id: NodeId) -> Result<()> {
        self.tenant.db.delete_node_with_valid_time(node_id, None)
    }

    /// Delete a node and all connected edges (cascade), keeping both usage
    /// counters in sync. See [`AletheiaDB::delete_node_cascade_with_options`].
    ///
    /// # Errors
    ///
    /// Any error the underlying cascade delete returns; on error the usage
    /// counters are left unchanged.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_node_cascade(&self, node_id: NodeId) -> Result<()> {
        // The commit's write admission (the tenant ledger) records the node
        // and every cascaded edge delete.
        self.tenant
            .db
            .delete_node_cascade_with_options(node_id, Default::default())
    }

    /// Delete an edge, keeping the usage counter in sync. See
    /// [`AletheiaDB::delete_edge_with_valid_time`].
    ///
    /// # Errors
    ///
    /// Any error the underlying delete returns; on error the usage counter is
    /// left unchanged.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_edge(&self, edge_id: EdgeId) -> Result<()> {
        self.tenant.db.delete_edge_with_valid_time(edge_id, None)
    }

    /// Back up this tenant's complete bi-temporal state to a portable `.albk`
    /// artifact (Issue #3217), independently of every other tenant.
    ///
    /// # Errors
    ///
    /// Any error [`AletheiaDB::backup`] returns.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn backup(&self, path: &std::path::Path) -> Result<crate::db::BackupSummary> {
        self.tenant.db.backup(path)
    }

    /// Build an MCP server bound to **this tenant only** (Issue #3365).
    ///
    /// Because a tenant is a fully separate [`AletheiaDB`], the returned server
    /// exposes exactly the same tool surface as a single-tenant deployment, but
    /// every tool operates only on this tenant's data, and every write tool is
    /// held to this tenant's quota (`RESOURCE_EXHAUSTED` when it would pass it) — existing agent tooling
    /// works unchanged against a tenant-scoped endpoint. The MCP server is
    /// anonymous by default; layer [`crate::mcp::AletheiaMcpServer::with_auth`]
    /// on the same `db()` handle to bind a #3350 identity (whose tenant claim
    /// selects which handle it is issued).
    #[cfg(feature = "mcp-server")]
    #[must_use]
    pub fn mcp_server(&self) -> crate::mcp::AletheiaMcpServer {
        crate::mcp::AletheiaMcpServer::new(Arc::clone(self.db()))
    }
}

/// The multi-tenant runtime: create, list, look up, and drop isolated tenants,
/// each a fully separate [`AletheiaDB`] (Issue #3365).
pub struct TenantManager {
    /// The live tenant registry. `Arc<Tenant>` so a handle can outlive a
    /// concurrent registry drop.
    tenants: RwLock<HashMap<TenantId, Arc<Tenant>>>,
    /// The durable root, or `None` for an all-ephemeral manager. When `Some`,
    /// tenant `t` lives at `{root}/tenants/{t}` and the registry sidecar is
    /// `{root}/tenants.json`.
    root: Option<PathBuf>,
    /// Serializes registry mutations + sidecar saves.
    save_lock: parking_lot::Mutex<()>,
    /// Deleted tenants whose database may still be open (a caller kept a
    /// handle). Their id stays taken until the database closes, because the
    /// database writes to `{root}/tenants/{id}` until then and removes it as it
    /// closes. Guarded by `save_lock` for check-then-create.
    closing: parking_lot::Mutex<HashMap<TenantId, std::sync::Weak<AletheiaDB>>>,
}

impl TenantManager {
    /// An all-ephemeral manager: every tenant is an in-memory
    /// [`AletheiaDB::new`], nothing is persisted, and nothing survives the
    /// process. The right choice for tests and scratch multi-tenant sessions.
    #[must_use]
    pub fn new_ephemeral() -> Self {
        Self {
            tenants: RwLock::new(HashMap::new()),
            root: None,
            save_lock: parking_lot::Mutex::new(()),
            closing: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    /// Open (or create) a **durable** multi-tenant deployment rooted at `root`.
    ///
    /// Each tenant's data lives under `{root}/tenants/{id}`; the tenant registry
    /// (ids + quotas) is persisted to `{root}/tenants.json`. On open, every
    /// previously-registered tenant's database is reopened from its directory, so
    /// a restart restores every tenant to its last consistent state.
    ///
    /// # Errors
    ///
    /// Returns an error if the root is not writable, the registry sidecar is
    /// present but unreadable in a way that cannot be safely quarantined, or a
    /// tenant database fails to reopen.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(root.join("tenants")).map_err(Error::Io)?;
        let manager = Self {
            tenants: RwLock::new(HashMap::new()),
            root: Some(root.clone()),
            save_lock: parking_lot::Mutex::new(()),
            closing: parking_lot::Mutex::new(HashMap::new()),
        };
        #[cfg(feature = "serde")]
        manager.load_registry()?;
        Ok(manager)
    }

    /// Whether this manager persists tenants durably.
    #[must_use]
    pub fn is_durable(&self) -> bool {
        self.root.is_some()
    }

    /// The number of currently-registered tenants.
    #[must_use]
    pub fn tenant_count(&self) -> usize {
        self.tenants.read().len()
    }

    /// Construct a new tenant's isolated database at the appropriate backing.
    fn build_tenant_db(&self, id: &TenantId) -> Result<(Arc<AletheiaDB>, Option<PathBuf>)> {
        match &self.root {
            None => Ok((Arc::new(AletheiaDB::new()?), None)),
            #[cfg(not(target_arch = "wasm32"))]
            Some(root) => {
                let dir = root.join("tenants").join(id.as_str());
                let db = AletheiaDB::with_unified_config(
                    crate::config::durable_config_for_data_dir(dir.clone()),
                )?;
                Ok((Arc::new(db), Some(dir)))
            }
            // A durable root cannot exist on wasm32 (no `open`), but the match
            // must be total.
            #[cfg(target_arch = "wasm32")]
            Some(_) => Ok((Arc::new(AletheiaDB::new()?), None)),
        }
    }

    /// Make `id` ready for a new database. The caller holds `save_lock` and has
    /// checked that `id` is not registered.
    ///
    /// A deleted tenant whose database is still open keeps its id: refused with
    /// [`TenantError::AlreadyExists`]. A directory left at the tenant's path by a
    /// tenant that is no longer registered (a crash during `delete_tenant`, or a
    /// quarantined registry) is moved aside to `{root}/tenants/.orphaned-{id}-{micros}`
    /// rather than opened, so a new tenant always starts empty. Tenant ids
    /// cannot start with `.`, so the moved directory never collides with one.
    fn claim_unregistered_id(&self, id: &TenantId) -> Result<()> {
        {
            let mut closing = self.closing.lock();
            closing.retain(|_, db| db.strong_count() > 0);
            if closing.contains_key(id) {
                return Err(Error::Tenant(TenantError::AlreadyExists {
                    id: id.as_str().to_string(),
                }));
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(root) = &self.root {
            let dir = root.join("tenants").join(id.as_str());
            if dir.exists() {
                let aside = root.join("tenants").join(format!(
                    ".orphaned-{}-{}",
                    id.as_str(),
                    time::now().wallclock()
                ));
                std::fs::rename(&dir, &aside).map_err(Error::Io)?;
            }
        }
        Ok(())
    }

    /// Create a new tenant with the given quota, returning a bound handle.
    ///
    /// Provisioning is process-restart-free and fast (a single database open).
    ///
    /// # Errors
    ///
    /// - [`TenantError::InvalidId`] (→ `INVALID_ARGUMENT`) if `id` is malformed.
    /// - [`TenantError::AlreadyExists`] (→ `CONFLICT`) if a tenant with that id
    ///   already exists.
    /// - A storage error if the tenant database cannot be created.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_tenant(&self, id: impl AsRef<str>, quota: TenantQuota) -> Result<TenantHandle> {
        let id = TenantId::new(id.as_ref())?;
        let _guard = self.save_lock.lock();
        if self.tenants.read().contains_key(&id) {
            return Err(Error::Tenant(TenantError::AlreadyExists {
                id: id.into_string(),
            }));
        }
        self.claim_unregistered_id(&id)?;
        let (db, data_dir) = self.build_tenant_db(&id)?;
        let tenant = Tenant::new(id.clone(), db, time::now().wallclock(), data_dir, quota);
        self.tenants.write().insert(id, Arc::clone(&tenant));
        #[cfg(feature = "serde")]
        if let Err(e) = self.save_registry_locked() {
            // Roll back the in-memory insert so the registry and the sidecar stay
            // consistent (mirrors the namespace registry's create rollback).
            self.tenants.write().remove(&tenant.id);
            return Err(e);
        }
        Ok(TenantHandle { tenant })
    }

    /// Look up a bound handle for an existing tenant.
    ///
    /// # Errors
    ///
    /// [`TenantError::NotFound`] (→ `NOT_FOUND`) if no such tenant exists.
    /// [`TenantError::InvalidId`] (→ `INVALID_ARGUMENT`) if `id` is malformed.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_tenant(&self, id: impl AsRef<str>) -> Result<TenantHandle> {
        let id = TenantId::new(id.as_ref())?;
        self.tenants
            .read()
            .get(&id)
            .map(|t| TenantHandle {
                tenant: Arc::clone(t),
            })
            .ok_or_else(|| {
                Error::Tenant(TenantError::NotFound {
                    id: id.into_string(),
                })
            })
    }

    /// List all tenants, sorted by id for stable output.
    #[must_use]
    pub fn list_tenants(&self) -> Vec<TenantInfo> {
        let mut infos: Vec<TenantInfo> = self.tenants.read().values().map(|t| t.info()).collect();
        infos.sort_by(|a, b| a.id.cmp(&b.id));
        infos
    }

    /// Public metadata for one tenant, mirroring [`get_namespace`]-style
    /// single-entity lookup.
    ///
    /// [`get_namespace`]: crate::db::AletheiaDB::get_namespace
    ///
    /// # Errors
    ///
    /// [`TenantError::NotFound`] / [`TenantError::InvalidId`] as for
    /// [`get_tenant`](Self::get_tenant).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_tenant_info(&self, id: impl AsRef<str>) -> Result<TenantInfo> {
        Ok(self.get_tenant(id)?.info())
    }

    /// Report one tenant's usage.
    ///
    /// # Errors
    ///
    /// [`TenantError::NotFound`] / [`TenantError::InvalidId`] as for
    /// [`get_tenant`](Self::get_tenant).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn tenant_usage(&self, id: impl AsRef<str>) -> Result<TenantUsage> {
        Ok(self.get_tenant(id)?.usage())
    }

    /// Adjust an existing tenant's quota.
    ///
    /// # Errors
    ///
    /// [`TenantError::NotFound`] / [`TenantError::InvalidId`] as for
    /// [`get_tenant`](Self::get_tenant); or a persistence error if the durable
    /// registry cannot be updated.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn set_tenant_quota(&self, id: impl AsRef<str>, quota: TenantQuota) -> Result<()> {
        let handle = self.get_tenant(id)?;
        handle.set_quota(quota);
        #[cfg(feature = "serde")]
        {
            let _guard = self.save_lock.lock();
            self.save_registry_locked()?;
        }
        Ok(())
    }

    /// Delete a tenant: deregister it (so no further access resolves) and, for a
    /// durable deployment, remove its on-disk directory when its database closes.
    ///
    /// Deleting tenant A has **no effect** on any other tenant — each is a
    /// separate database with a separate directory. A caller still holding a
    /// [`TenantHandle`] (or a clone of [`TenantHandle::db`], or a tenant MCP
    /// server) keeps its `AletheiaDB` alive until that handle drops (so an
    /// in-flight read never tears); the *registry* entry is gone immediately.
    /// The directory is removed when the database closes: at once when nothing
    /// else holds it, else when the last handle drops. Until then the id stays
    /// taken, and `create_tenant` / `restore_tenant` with it answer
    /// [`TenantError::AlreadyExists`], so a new tenant never opens the deleted
    /// tenant's directory.
    ///
    /// # Errors
    ///
    /// [`TenantError::NotFound`] (→ `NOT_FOUND`) if no such tenant exists;
    /// [`TenantError::InvalidId`] if `id` is malformed; or a persistence error
    /// if the durable registry cannot be updated.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_tenant(&self, id: impl AsRef<str>) -> Result<()> {
        let id = TenantId::new(id.as_ref())?;
        let _guard = self.save_lock.lock();
        let removed = {
            let mut tenants = self.tenants.write();
            match tenants.remove(&id) {
                Some(t) => t,
                None => {
                    return Err(Error::Tenant(TenantError::NotFound {
                        id: id.into_string(),
                    }));
                }
            }
        };
        #[cfg(feature = "serde")]
        if let Err(e) = self.save_registry_locked() {
            // Re-insert to keep the registry and sidecar consistent on a save
            // failure.
            self.tenants.write().insert(removed.id.clone(), removed);
            return Err(e);
        }
        // Reclaim the directory once the database has closed, never before: an
        // open database writes to it until its last handle drops (its final
        // index persist would put the deleted data back). The id stays taken
        // until then, so no new tenant opens the same directory.
        if let Some(dir) = &removed.data_dir {
            removed.db.remove_dir_on_close.arm(dir.clone());
            self.closing
                .lock()
                .insert(removed.id.clone(), Arc::downgrade(&removed.db));
        }
        // Usually the last reference: the database closes and its directory is
        // removed here.
        drop(removed);
        self.closing.lock().retain(|_, db| db.strong_count() > 0);
        Ok(())
    }

    /// Restore a previously backed-up tenant from an `.albk` artifact into a new
    /// tenant `id` with the given quota (Issue #3217), independently of every
    /// other tenant.
    ///
    /// # Errors
    ///
    /// [`TenantError::AlreadyExists`] if `id` is taken; [`TenantError::InvalidId`]
    /// if malformed; or any error the backup restore returns.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn restore_tenant(
        &self,
        id: impl AsRef<str>,
        artifact: &std::path::Path,
        quota: TenantQuota,
    ) -> Result<TenantHandle> {
        let id = TenantId::new(id.as_ref())?;
        let _guard = self.save_lock.lock();
        if self.tenants.read().contains_key(&id) {
            return Err(Error::Tenant(TenantError::AlreadyExists {
                id: id.into_string(),
            }));
        }
        self.claim_unregistered_id(&id)?;
        let (db, data_dir) = match &self.root {
            // Durable: restore into the tenant's canonical data dir, then reopen
            // via the normal durable path so it persists across restarts.
            Some(root) => {
                let dir = root.join("tenants").join(id.as_str());
                let restored = AletheiaDB::restore_to_data_dir(artifact, &dir)?;
                drop(restored);
                let db = AletheiaDB::with_unified_config(
                    crate::config::durable_config_for_data_dir(dir.clone()),
                )?;
                (Arc::new(db), Some(dir))
            }
            // Ephemeral: restore into a fresh in-memory database.
            None => (Arc::new(AletheiaDB::restore(artifact)?), None),
        };
        let tenant = Tenant::new(id.clone(), db, time::now().wallclock(), data_dir, quota);
        self.tenants.write().insert(id, Arc::clone(&tenant));
        #[cfg(feature = "serde")]
        if let Err(e) = self.save_registry_locked() {
            self.tenants.write().remove(&tenant.id);
            return Err(e);
        }
        Ok(TenantHandle { tenant })
    }
}

#[cfg(test)]
mod tests;
