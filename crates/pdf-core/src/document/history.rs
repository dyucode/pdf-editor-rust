use super::revision::{RevisionId, RevisionSnapshot};

#[derive(Debug, Clone)]
pub struct RevisionHistory {
    snapshots: Vec<RevisionSnapshot>,
    cursor: usize,
}

impl RevisionHistory {
    pub fn new(initial: RevisionSnapshot) -> Self {
        Self {
            snapshots: vec![initial],
            cursor: 0,
        }
    }

    pub fn current(&self) -> &RevisionSnapshot {
        &self.snapshots[self.cursor]
    }

    pub fn snapshot(&self, rev: RevisionId) -> Option<&RevisionSnapshot> {
        self.snapshots.iter().find(|s| s.revision == rev)
    }

    pub fn snapshots_mut(&mut self) -> &mut [RevisionSnapshot] {
        &mut self.snapshots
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
        self.snapshots.push(snapshot);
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
