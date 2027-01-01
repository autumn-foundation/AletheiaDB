//! Scans that read a property index.

use super::ResultIterator;
use crate::core::error::Result;
use crate::core::graph::Node;
use crate::core::hasher::IdentityHasher;
use crate::core::id::NodeId;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::property::PropertyValue;
use crate::index::ordered_property_index::{OrderedEntry, OrderedPropertyIndex, ValueRange};
use crate::query::executor::{EntityResult, QueryRow};
use crate::storage::current::CurrentStorage;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::hash::BuildHasherDefault;
use std::sync::Arc;

/// Entries in the first page of an order scan. Each later page is
/// [`PAGE_GROWTH`] times larger, up to [`MAX_PAGE`]: a small `LIMIT` reads few
/// entries, and a filter that drops most rows does not seek for each few.
const FIRST_PAGE: usize = 32;
const PAGE_GROWTH: usize = 4;
const MAX_PAGE: usize = 2048;

/// The node with `id` if it exists and has `label`. A write after the index
/// read can delete or relabel it.
fn node_with_label(current: &CurrentStorage, id: NodeId, label: InternedString) -> Option<Node> {
    current.get_node(id).ok().filter(|node| node.label == label)
}

/// Which of its nodes an [`IndexedNodesIterator`] returns.
#[derive(Clone, Copy)]
enum LabelCheck {
    Any,
    Only(InternedString),
    /// No node ever had the label.
    Never,
}

/// The nodes that an index led to, by ascending id.
pub(crate) struct IndexedNodesIterator {
    current: Arc<CurrentStorage>,
    label: LabelCheck,
    ids: std::vec::IntoIter<NodeId>,
}

impl IndexedNodesIterator {
    /// The nodes with a value in `range`. `None` if the index was dropped after the query was planned.
    pub(crate) fn in_range(
        label: &str,
        key: &str,
        range: &ValueRange,
        current: &Arc<CurrentStorage>,
    ) -> Option<Self> {
        let ids = current.ordered_property_index(label, key)?.ids_in(range);
        Some(Self::over_ids(label, ids, current))
    }

    /// The nodes that hold one of `values`. `None` if the index cannot answer
    /// now (see [`CurrentStorage::find_nodes_by_query_in`]).
    pub(crate) fn with_values(
        label: &str,
        key: &str,
        values: &[PropertyValue],
        current: &Arc<CurrentStorage>,
    ) -> Option<Self> {
        let ids = current.find_nodes_by_query_in(label, key, values)?;
        Some(Self::over_ids(label, ids, current))
    }

    /// The nodes of `ids` that have `label`.
    pub(crate) fn over_ids(label: &str, ids: Vec<NodeId>, current: &Arc<CurrentStorage>) -> Self {
        Self {
            current: Arc::clone(current),
            label: GLOBAL_INTERNER
                .get_id(label)
                .map_or(LabelCheck::Never, LabelCheck::Only),
            ids: ids.into_iter(),
        }
    }

    /// The nodes of `ids`, whatever their label.
    pub(crate) fn over_any_label(ids: Vec<NodeId>, current: &Arc<CurrentStorage>) -> Self {
        Self {
            current: Arc::clone(current),
            label: LabelCheck::Any,
            ids: ids.into_iter(),
        }
    }

    /// The nodes that the scan reads, in order.
    pub(crate) fn into_ids(self) -> Vec<NodeId> {
        self.ids.collect()
    }
}

impl ResultIterator for IndexedNodesIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        let current = &self.current;
        let node = match self.label {
            LabelCheck::Never => None,
            LabelCheck::Any => self.ids.find_map(|id| current.get_node(id).ok()),
            LabelCheck::Only(label) => self.ids.find_map(|id| node_with_label(current, id, label)),
        };
        node.map(|node| Ok(QueryRow::from_entity(EntityResult::Node(node))))
    }
}

/// The nodes of a label in `ORDER BY` order of one property.
///
/// The scan holds no lock between rows, so a write can move a node while the
/// scan runs. Each node is returned at most once. A node that moved ahead of
/// the scan is returned at its new place, and one that moved behind it is
/// returned at once, so no node that keeps its label is lost.
pub(crate) struct PropertyOrderScanIterator {
    current: Arc<CurrentStorage>,
    index: Arc<OrderedPropertyIndex>,
    label: InternedString,
    key: InternedString,
    range: Option<ValueRange>,
    descending: bool,
    page: std::vec::IntoIter<OrderedEntry>,
    page_size: usize,
    /// The last entry of the last page.
    last: Option<OrderedEntry>,
    returned: HashSet<NodeId, BuildHasherDefault<IdentityHasher>>,
}

impl PropertyOrderScanIterator {
    /// `None` if the index was dropped after the query was planned.
    pub(crate) fn new(
        label: &str,
        key: &str,
        range: Option<&ValueRange>,
        descending: bool,
        current: &Arc<CurrentStorage>,
    ) -> Option<Self> {
        Some(Self {
            index: current.ordered_property_index(label, key)?,
            label: GLOBAL_INTERNER.get_id(label)?,
            key: GLOBAL_INTERNER.get_id(key)?,
            current: Arc::clone(current),
            range: range.cloned(),
            descending,
            page: Vec::new().into_iter(),
            page_size: FIRST_PAGE,
            last: None,
            returned: HashSet::default(),
        })
    }

    fn next_entry(&mut self) -> Option<OrderedEntry> {
        if let Some(entry) = self.page.next() {
            return Some(entry);
        }
        let page = self.index.page(
            self.range.as_ref(),
            self.last.as_ref(),
            self.descending,
            self.page_size,
        );
        self.page_size = (self.page_size * PAGE_GROWTH).min(MAX_PAGE);
        self.last = Some(page.last()?.clone());
        self.page = page.into_iter();
        self.page.next()
    }

    /// Whether the node sorts after the entry the scan read for it: the scan
    /// meets it again at its new place.
    fn moved_ahead(&self, node: &Node, entry: &OrderedEntry) -> bool {
        let now = node.properties.get_by_interned_key(&self.key);
        PropertyValue::sort_key_order(now, Some(&entry.value), self.descending) == Ordering::Greater
    }
}

impl ResultIterator for PropertyOrderScanIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        while let Some(entry) = self.next_entry() {
            let Some(node) = node_with_label(&self.current, entry.id, self.label) else {
                continue;
            };
            if self.moved_ahead(&node, &entry) || !self.returned.insert(entry.id) {
                continue;
            }
            return Some(Ok(QueryRow::from_entity(EntityResult::Node(node))));
        }
        None
    }

    fn in_sort_order(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests;
