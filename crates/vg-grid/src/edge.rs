//! Ctrl+Arrow "jump to the data edge" off the UI thread.
//!
//! [`scan_edge`] implements Excel's data-edge rule over any `GridModel` by fetching the active
//! column (or row) in chunks; [`EdgeSeeker`] runs jumps on its own thread, one at a time and in
//! order, so holding Ctrl+Down on a 100M-row file never stalls a frame.
use crate::{Cursor, NavKey};
use std::sync::Arc;
use std::time::Duration;
use vg_core::{Cancel, GridModel, Notifier};

/// A model-specific fast path for the edge search (for example `DemoModel::data_edge`).
/// Returns `None` when cancelled.
pub type EdgeFn = Arc<dyn Fn(Cursor, NavKey, &Cancel) -> Option<Cursor> + Send + Sync>;

/// Excel's Ctrl+Arrow target from `from` (only `NavKey::Ctrl{Up,Down,Left,Right}`; other keys
/// return `Some(from)`). `None` when `cancel` fired first.
pub fn scan_edge(
    _model: &dyn GridModel,
    _from: Cursor,
    _key: NavKey,
    _cancel: &Cancel,
) -> Option<Cursor> {
    todo!()
}

/// A finished jump, in the order the keys were pushed.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EdgeMove {
    pub key: NavKey,
    /// Shift was held: extend the selection instead of moving it.
    pub extend: bool,
    pub target: Cursor,
}

/// Background Ctrl+Arrow worker. See the module docs.
pub struct EdgeSeeker {
    _private: (),
}

impl EdgeSeeker {
    /// `fast` replaces [`scan_edge`] when given. `notify.wake()` is called when a move is ready.
    pub fn new(
        _model: Arc<dyn GridModel>,
        _fast: Option<EdgeFn>,
        _notify: Arc<dyn Notifier>,
    ) -> Self {
        todo!()
    }

    /// Queues a jump. When idle it starts from `from`; while earlier jumps are pending it starts
    /// from the previous jump's target (so repeated Ctrl+Down walks block by block).
    pub fn push(&mut self, _from: Cursor, _key: NavKey, _extend: bool) {
        todo!()
    }

    /// Next finished move, waiting at most `wait` (use `Duration::ZERO` on the UI thread except
    /// for a tiny budget right after a push).
    pub fn poll(&mut self, _wait: Duration) -> Option<EdgeMove> {
        todo!()
    }

    /// Jumps are queued or running.
    pub fn busy(&self) -> bool {
        todo!()
    }

    /// Drops queued jumps and cancels the running one (Esc, a click, a model change).
    pub fn cancel(&mut self) {
        todo!()
    }
}
