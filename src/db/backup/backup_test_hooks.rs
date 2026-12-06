use crate::storage::snapshot::CurrentStorageSnapshot;
use std::sync::{Arc, Mutex};

type Hook = Arc<dyn Fn(&CurrentStorageSnapshot) + Send + Sync>;

static POST_CURRENT_SNAPSHOT_HOOK: Mutex<Option<Hook>> = Mutex::new(None);

/// Install a hook fired just after `backup()` captures its current snapshot.
pub(crate) fn set_post_current_snapshot_hook(hook: Hook) {
    *POST_CURRENT_SNAPSHOT_HOOK
        .lock()
        .expect("backup post-snapshot hook mutex poisoned") = Some(hook);
}

/// Remove any installed post-snapshot hook.
pub(crate) fn clear_post_current_snapshot_hook() {
    *POST_CURRENT_SNAPSHOT_HOOK
        .lock()
        .expect("backup post-snapshot hook mutex poisoned") = None;
}

/// Invoke the installed post-snapshot hook, if any.
///
/// The `Arc` is cloned out from under the mutex so the hook body never runs
/// while holding the registry lock.
pub(crate) fn run_post_current_snapshot_hook(snapshot: &CurrentStorageSnapshot) {
    let hook = POST_CURRENT_SNAPSHOT_HOOK
        .lock()
        .expect("backup post-snapshot hook mutex poisoned")
        .clone();
    if let Some(hook) = hook {
        hook(snapshot);
    }
}
