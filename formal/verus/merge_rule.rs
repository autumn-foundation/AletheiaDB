//! Proof of the merge rule of `src/storage/sorted_files/merge.rs`: a merge
//! changes no answer, and it never drops a value.
//!
//! The model: a file maps keys to records, and a record is a value or a
//! deletion marker. A store is a list of files, oldest first. This proves the
//! rule, not the Rust code: the tests in `store/tests.rs` compare that code
//! with a map.

use vstd::prelude::*;

verus! {

/// `None` is a deletion marker.
pub type Rec<V> = Option<V>;

pub type SortedFile<K, V> = Map<K, Rec<V>>;

/// The newest record of `k`, if a file has one.
pub open spec fn newest<K, V>(files: Seq<SortedFile<K, V>>, k: K) -> Option<Rec<V>>
    decreases files.len(),
{
    if files.len() == 0 {
        None
    } else if files.last().contains_key(k) {
        Some(files.last()[k])
    } else {
        newest(files.drop_last(), k)
    }
}

/// What a read of `k` answers.
pub open spec fn answer<K, V>(files: Seq<SortedFile<K, V>>, k: K) -> Option<V> {
    match newest(files, k) {
        Some(record) => record,
        None => None,
    }
}

/// `keeps` in `merge.rs`.
pub open spec fn keeps(is_value: bool, merges_oldest_file: bool) -> bool {
    is_value || !merges_oldest_file
}

/// `out` has the keys that a merge of `inputs` keeps.
pub open spec fn has_kept_keys<K, V>(
    out: SortedFile<K, V>,
    inputs: Seq<SortedFile<K, V>>,
    merges_oldest_file: bool,
) -> bool {
    forall|k: K| #[trigger]
        out.contains_key(k) <==> newest(inputs, k) is Some && keeps(
            newest(inputs, k)->0 is Some,
            merges_oldest_file,
        )
}

/// What the merge writes for a key that it keeps.
pub open spec fn copies_newest<K, V>(
    out: SortedFile<K, V>,
    inputs: Seq<SortedFile<K, V>>,
) -> bool {
    forall|k: K| #[trigger] out.contains_key(k) ==> newest(inputs, k) == Some(out[k])
}

/// The newer list decides, unless it has no record of the key.
proof fn newest_of_joined<K, V>(old: Seq<SortedFile<K, V>>, new: Seq<SortedFile<K, V>>, k: K)
    ensures
        newest(old + new, k) == (match newest(new, k) {
            Some(record) => Some(record),
            None => newest(old, k),
        }),
    decreases new.len(),
{
    if new.len() == 0 {
        assert(old + new =~= old);
    } else {
        assert((old + new).last() == new.last());
        assert((old + new).drop_last() =~= old + new.drop_last());
        newest_of_joined(old, new.drop_last(), k);
    }
}

/// A merge of `inputs`, between the files `before` and the files `after`,
/// changes no answer. `after` has the files that saves added while it ran.
pub proof fn a_merge_changes_no_answer<K, V>(
    before: Seq<SortedFile<K, V>>,
    inputs: Seq<SortedFile<K, V>>,
    after: Seq<SortedFile<K, V>>,
    out: SortedFile<K, V>,
    k: K,
)
    requires
        has_kept_keys(out, inputs, before.len() == 0),
        copies_newest(out, inputs),
    ensures
        answer(before + seq![out] + after, k) == answer(before + inputs + after, k),
{
    newest_of_joined(before + inputs, after, k);
    newest_of_joined(before, inputs, k);
    newest_of_joined(before + seq![out], after, k);
    newest_of_joined(before, seq![out], k);
    assert(seq![out].last() == out);
    assert(seq![out].drop_last() =~= Seq::empty());
    assert(newest(seq![out], k) == (if out.contains_key(k) {
        Some(out[k])
    } else {
        None
    })) by {
        reveal_with_fuel(newest, 2);
    }
    assert(out.contains_key(k) <==> newest(inputs, k) is Some && keeps(
        newest(inputs, k)->0 is Some,
        before.len() == 0,
    ));
}

/// A version is never deleted, so its newest record is a value, and a merge
/// keeps it in the new file.
pub proof fn a_merge_keeps_every_value<K, V>(
    inputs: Seq<SortedFile<K, V>>,
    out: SortedFile<K, V>,
    merges_oldest_file: bool,
    k: K,
)
    requires
        has_kept_keys(out, inputs, merges_oldest_file),
        copies_newest(out, inputs),
        newest(inputs, k) is Some,
        newest(inputs, k)->0 is Some,
    ensures
        out.contains_key(k),
        newest(inputs, k) == Some(out[k]),
{
    assert(out.contains_key(k) <==> newest(inputs, k) is Some && keeps(
        newest(inputs, k)->0 is Some,
        merges_oldest_file,
    ));
}

} // verus!
fn main() {}
