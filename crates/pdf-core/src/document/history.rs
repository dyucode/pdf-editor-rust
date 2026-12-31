use std::sync::Arc;

use super::revision::{RevisionId, RevisionSnapshot};

#[derive(Debug, Clone)]
pub struct RevisionHistory {
    snapshots: Vec<Arc<RevisionSnapshot>>,
    cursor: usize,
}

impl RevisionHistory {
    pub fn new(initial: RevisionSnapshot) -> Self {
        Self {
            snapshots: vec![Arc::new(initial)],
            cursor: 0,
        }
    }

    pub fn current(&self) -> &RevisionSnapshot {
        &self.snapshots[self.cursor]
    }

    pub fn snapshot(&self, rev: RevisionId) -> Option<&RevisionSnapshot> {
        self.snapshots
            .iter()
            .find(|s| s.revision == rev)
            .map(|s| s.as_ref())
    }

    pub fn contains_revision(&self, rev: RevisionId) -> bool {
        self.snapshots.iter().any(|s| s.revision == rev)
    }

    pub fn for_each_snapshot_mut(&mut self, mut f: impl FnMut(&mut RevisionSnapshot)) {
        for arc_snap in &mut self.snapshots {
            f(Arc::make_mut(arc_snap));
        }
    }

    pub fn current_id(&self) -> RevisionId {
        self.current().revision
    }

    pub fn can_undo(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_redo(&self) -> bool {
        self.cursor + 1 < self.snapshots.len()
    }

    pub fn push(&mut self, snapshot: RevisionSnapshot) {
        self.snapshots.truncate(self.cursor + 1);
        self.snapshots.push(Arc::new(snapshot));
        self.cursor += 1;
    }

    pub fn undo(&mut self) -> Option<RevisionId> {
        if self.can_undo() {
            self.cursor -= 1;
            Some(self.current_id())
        } else {
            None
        }
    }

    pub fn redo(&mut self) -> Option<RevisionId> {
        if self.can_redo() {
            self.cursor += 1;
            Some(self.current_id())
        } else {
            None
        }
    }
}
