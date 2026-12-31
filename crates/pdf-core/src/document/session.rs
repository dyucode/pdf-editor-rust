use std::collections::BTreeMap;
use std::sync::Arc;

use crate::geometry::ParagraphGeometry;

use super::capability::{BlockEngineKind, EditCapability};
use super::history::RevisionHistory;
use super::revision::{
    BlockContent, BlockId, DocumentId, EditableBlock, RevisionId, RevisionSnapshot,
    ScanRepairParams, SourceAnchor, SynthesizedScanPatch,
};

#[derive(Debug, Clone)]
pub struct DocumentSession {
    pub doc_id: DocumentId,
    pub source_bytes: Arc<[u8]>,
    history: RevisionHistory,
    baseline_scan_params: BTreeMap<BlockId, ScanRepairParams>,
    frozen_atlas_cutoffs: BTreeMap<(RevisionId, u32), u64>,
    ocr_atlas_generation: u64,
    next_revision_num: u64,
    next_block_num: u64,
    next_z_order: u64,
    saved_revision: RevisionId,
}

impl DocumentSession {
    pub fn new(
        doc_id: DocumentId,
        source_bytes: Vec<u8>,
        initial_blocks: Vec<EditableBlock>,
    ) -> Self {
        let mut map = BTreeMap::new();
        let mut baseline_scan_params = BTreeMap::new();
        let mut max_block = 0u64;
        let mut max_z = 0u64;
        for blk in initial_blocks {
            max_block = max_block.max(blk.id.0);
            max_z = max_z.max(blk.z_order);
            baseline_scan_params.insert(blk.id, blk.scan_params);
            map.insert(blk.id, blk);
        }
        let initial = RevisionSnapshot {
            revision: RevisionId(0),
            blocks: map,
        };
        let out = Self {
            doc_id,
            source_bytes: Arc::from(source_bytes.into_boxed_slice()),
            history: RevisionHistory::new(initial),
            baseline_scan_params,
            frozen_atlas_cutoffs: BTreeMap::new(),
            ocr_atlas_generation: 1,
            next_revision_num: 1,
            next_block_num: max_block + 1,
            next_z_order: max_z + 1,
            saved_revision: RevisionId(0),
        };
        let mut out = out;
        let init_blocks = &out.history.current().blocks;
        let mut init_pages = Vec::new();
        for b in init_blocks.values() {
            if b.dirty
                && b.current != BlockContent::Deleted
                && b.scan_params.prefer_same_page_glyphs
                && b.active_synthesized_patch().is_none()
            {
                let p = b.source.page_index();
                if !init_pages.contains(&p) {
                    init_pages.push(p);
                }
            }
        }
        for p in init_pages {
            let max_id = init_blocks
                .values()
                .filter(|b| {
                    b.source.page_index() == p
                        && matches!(b.source, SourceAnchor::ScanRegion { .. })
                })
                .map(|b| b.id.0)
                .max()
                .unwrap_or(0);
            out.frozen_atlas_cutoffs.insert((RevisionId(0), p), max_id);
        }
        out
    }

    fn live_max_scan_block_id(&self, page_index: u32) -> u64 {
        self.history
            .current()
            .blocks
            .values()
            .filter(|b| {
                b.source.page_index() == page_index
                    && matches!(b.source, SourceAnchor::ScanRegion { .. })
            })
            .map(|b| b.id.0)
            .max()
            .unwrap_or(0)
    }

    fn max_live_frozen_id(&self, page_index: u32) -> u64 {
        self.frozen_atlas_cutoffs
            .iter()
            .filter(|((rev, p), _)| *p == page_index && self.history.contains_revision(*rev))
            .map(|(_, &cut)| cut)
            .max()
            .unwrap_or(0)
    }

    /// Centralized revision creator: prunes discarded redo-branch cutoffs, inherits all parent
    /// revision frozen atlas cutoffs unchanged, and refreshes ONLY pages explicitly requested in
    /// `refresh_atlas_pages` (fixes B1 & M1).
    fn push_revision(
        &mut self,
        next_blocks: BTreeMap<BlockId, EditableBlock>,
        refresh_atlas_pages: &[u32],
    ) -> RevisionId {
        let parent_rev = self.current_revision();
        let rev = RevisionId(self.next_revision_num);
        self.next_revision_num += 1;

        self.history.push(RevisionSnapshot {
            revision: rev,
            blocks: next_blocks,
        });

        // Prune cutoffs belonging to discarded redo branches in O(K) using a HashSet
        let live_revs: std::collections::HashSet<RevisionId> = self
            .frozen_atlas_cutoffs
            .keys()
            .map(|(r, _)| *r)
            .filter(|r| self.history.contains_revision(*r))
            .collect();
        self.frozen_atlas_cutoffs
            .retain(|(r, _), _| live_revs.contains(r));

        // Inherit every parent revision cutoff verbatim
        let inherited: Vec<(u32, u64)> = self
            .frozen_atlas_cutoffs
            .iter()
            .filter(|((r, _), _)| *r == parent_rev)
            .map(|((_, p), &cut)| (*p, cut))
            .collect();
        for (p, cut) in inherited {
            self.frozen_atlas_cutoffs.insert((rev, p), cut);
        }

        // Refresh or establish cutoffs ONLY for explicitly targeted pages
        let cur_blocks = &self.history.current().blocks;
        for &p in refresh_atlas_pages {
            let needs_freeze = cur_blocks.values().any(|b| {
                b.source.page_index() == p
                    && b.dirty
                    && b.current != BlockContent::Deleted
                    && b.scan_params.prefer_same_page_glyphs
                    && b.active_synthesized_patch().is_none()
            });
            if needs_freeze {
                let max_id = cur_blocks
                    .values()
                    .filter(|b| {
                        b.source.page_index() == p
                            && matches!(b.source, SourceAnchor::ScanRegion { .. })
                    })
                    .map(|b| b.id.0)
                    .max()
                    .unwrap_or(0);
                self.frozen_atlas_cutoffs.insert((rev, p), max_id);
            }
        }

        rev
    }

    pub fn ocr_atlas_generation(&self) -> u64 {
        self.ocr_atlas_generation
    }

    /// Returns all live OCR/ScanRegion blocks on `page_index` for active interactive editing.
    pub fn atlas_source_blocks(&self, page_index: u32) -> Vec<&EditableBlock> {
        let mut out: Vec<&EditableBlock> = self
            .history
            .current()
            .blocks
            .values()
            .filter(|b| {
                b.source.page_index() == page_index
                    && matches!(b.source, SourceAnchor::ScanRegion { .. })
            })
            .collect();
        out.sort_by_key(|b| b.id);
        out
    }

    /// Returns the deterministic, frozen OCR/ScanRegion source set for committed revision `rev`
    /// so subsequent background or manual OCR discovery never alters the materialized pixels of an
    /// already-committed or already-saved revision (fixes R3-M2).
    pub fn atlas_source_blocks_at_revision(
        &self,
        rev: RevisionId,
        page_index: u32,
    ) -> Vec<&EditableBlock> {
        let Some(snap) = self.history.snapshot(rev) else {
            return Vec::new();
        };
        let cutoff = self.frozen_atlas_cutoffs.get(&(rev, page_index)).copied();
        let mut out: Vec<&EditableBlock> = snap
            .blocks
            .values()
            .filter(|b| {
                b.source.page_index() == page_index
                    && matches!(b.source, SourceAnchor::ScanRegion { .. })
                    && cutoff.map_or(true, |max_id| b.id.0 <= max_id)
            })
            .collect();
        out.sort_by_key(|b| b.id);
        out
    }

    fn compute_block_dirty(&self, blk: &EditableBlock) -> bool {
        if matches!(blk.source, SourceAnchor::Inserted { .. }) {
            return true;
        }
        let base_scan = self
            .baseline_scan_params
            .get(&blk.id)
            .copied()
            .unwrap_or_default();
        let matches_original = blk.current == blk.original_content
            && blk.geometry == blk.original_geometry
            && blk.scan_params == base_scan
            && blk.active_synthesized_patch().is_none();
        !matches_original
    }

    pub fn current_revision(&self) -> RevisionId {
        self.history.current_id()
    }

    pub fn is_dirty(&self) -> bool {
        self.current_revision() != self.saved_revision
    }

    pub fn mark_saved(&mut self, rev: RevisionId) {
        self.saved_revision = rev;
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    pub fn block(&self, id: BlockId) -> Option<&EditableBlock> {
        self.history.current().blocks.get(&id)
    }

    pub fn block_at_revision(&self, rev: RevisionId, id: BlockId) -> Option<&EditableBlock> {
        self.history.snapshot(rev)?.blocks.get(&id)
    }

    pub fn blocks_on_page(&self, page_index: u32) -> Vec<&EditableBlock> {
        self.blocks_at_revision(self.current_revision(), page_index)
    }

    pub fn blocks_at_revision(&self, rev: RevisionId, page_index: u32) -> Vec<&EditableBlock> {
        let Some(snap) = self.history.snapshot(rev) else {
            return Vec::new();
        };
        let mut out: Vec<&EditableBlock> = snap
            .blocks
            .values()
            .filter(|b| b.source.page_index() == page_index && b.current != BlockContent::Deleted)
            .collect();
        out.sort_by_key(|b| b.z_order);
        out
    }

    pub fn resolved_dirty_blocks_on_page(&self, page_index: u32) -> Vec<&EditableBlock> {
        self.resolved_dirty_blocks_at_revision(self.current_revision(), page_index)
    }

    pub fn resolved_dirty_blocks_at_revision(
        &self,
        rev: RevisionId,
        page_index: u32,
    ) -> Vec<&EditableBlock> {
        let Some(snap) = self.history.snapshot(rev) else {
            return Vec::new();
        };
        let mut out: Vec<&EditableBlock> = snap
            .blocks
            .values()
            .filter(|b| b.source.page_index() == page_index && b.dirty)
            .collect();
        out.sort_by_key(|b| b.z_order);
        out
    }

    /// Injects asynchronously detected OCR blocks for `page_index` without adding an Undo step,
    /// preserving any dirty block, currently edited `protected_block`, or existing hidden-OCR-paired block (fixes M6).
    pub fn populate_detected_scan_blocks(
        &mut self,
        page_index: u32,
        ocr_blocks: Vec<EditableBlock>,
        protected_block: Option<BlockId>,
    ) {
        // M2: Use a single consistent preservation predicate covering dirty, protected,
        // hidden-OCR-paired, AND live frozen-cutoff blocks so clean frozen OCR blocks are never duplicated!
        let max_frozen_id = self.max_live_frozen_id(page_index);
        let is_preserved = |b: &EditableBlock| -> bool {
            b.dirty
                || Some(b.id) == protected_block
                || b.id.0 <= max_frozen_id
                || matches!(
                    &b.source,
                    SourceAnchor::ScanRegion {
                        hidden_ocr_glyph_ids,
                        ..
                    } if !hidden_ocr_glyph_ids.is_empty()
                )
        };
        let existing_preserved_rects: Vec<crate::geometry::RectPt> = self
            .history
            .current()
            .blocks
            .values()
            .filter(|b| b.source.page_index() == page_index && is_preserved(b))
            .map(|b| b.geometry.page_bounds())
            .collect();

        let mut assigned = Vec::with_capacity(ocr_blocks.len());
        for mut blk in ocr_blocks {
            let r = blk.geometry.page_bounds();
            if existing_preserved_rects.iter().any(|er| er.intersects(&r)) {
                continue;
            }
            blk.id = BlockId(self.next_block_num);
            self.next_block_num += 1;
            blk.z_order = self.next_z_order;
            self.next_z_order += 1;
            blk.dirty = false;
            self.baseline_scan_params.insert(blk.id, blk.scan_params);
            assigned.push(blk);
        }
        self.ocr_atlas_generation = self.ocr_atlas_generation.wrapping_add(1);
        self.history.for_each_snapshot_mut(|snap| {
            snap.blocks.retain(|_, existing| {
                let is_replaceable_pure_ocr = existing.source.page_index() == page_index
                    && existing.engine == BlockEngineKind::ScannedImage
                    && !is_preserved(existing);
                !is_replaceable_pure_ocr
            });
            for blk in &assigned {
                snap.blocks.insert(blk.id, blk.clone());
            }
        });
    }

    /// Commits an edit to `id`. Returns `Some(new_revision)` if state materially changed,
    /// or `None` if it was a no-op (leaving revision history untouched).
    pub fn commit_block_edit(
        &mut self,
        id: BlockId,
        new_content: BlockContent,
        new_geometry: ParagraphGeometry,
        scan_params: Option<ScanRepairParams>,
    ) -> Option<RevisionId> {
        self.commit_block_edit_with_patch(id, new_content, new_geometry, scan_params, None)
    }

    /// Atomically commits content, geometry, scan parameters, and an optional explicit
    /// `SynthesizedScanPatch` override in a SINGLE revision step (fixes M3 & M9).
    pub fn commit_block_edit_with_patch(
        &mut self,
        id: BlockId,
        new_content: BlockContent,
        new_geometry: ParagraphGeometry,
        scan_params: Option<ScanRepairParams>,
        patch_override: Option<Option<SynthesizedScanPatch>>,
    ) -> Option<RevisionId> {
        let existing = self.history.current().blocks.get(&id)?;
        let resolved_scan = scan_params.unwrap_or(existing.scan_params);
        let new_plain = new_content.plain_text();
        let next_patch = if new_content == BlockContent::Deleted {
            None
        } else if let Some(explicit) = patch_override {
            explicit.filter(|p| p.for_plain_text == new_plain)
        } else {
            existing
                .synthesized_patch
                .clone()
                .filter(|p| p.for_plain_text == new_plain)
        };

        let page_idx = existing.source.page_index();
        let atlas_sources_expanded = resolved_scan.prefer_same_page_glyphs
            && next_patch.is_none()
            && self
                .frozen_atlas_cutoffs
                .get(&(self.current_revision(), page_idx))
                .is_some_and(|&cut| self.live_max_scan_block_id(page_idx) > cut);

        if existing.current == new_content
            && existing.geometry == new_geometry
            && existing.scan_params == resolved_scan
            && existing.synthesized_patch == next_patch
            && !atlas_sources_expanded
        {
            return None;
        }

        let mut next_blocks = self.history.current().blocks.clone();
        let blk = next_blocks.get_mut(&id)?;
        blk.synthesized_patch = next_patch;
        blk.current = new_content;
        blk.geometry = new_geometry;
        blk.scan_params = resolved_scan;
        blk.version += 1;
        blk.z_order = self.next_z_order;
        self.next_z_order += 1;
        let is_dirty = self.compute_block_dirty(blk);
        blk.dirty = is_dirty;
        let should_refresh_atlas = is_dirty
            && blk.current != BlockContent::Deleted
            && blk.scan_params.prefer_same_page_glyphs
            && blk.active_synthesized_patch().is_none();

        let refresh_pages: [u32; 1] = [page_idx];
        let refresh_slice = if should_refresh_atlas {
            &refresh_pages[..]
        } else {
            &[]
        };
        Some(self.push_revision(next_blocks, refresh_slice))
    }

    pub fn commit_block_synthesized_patch(
        &mut self,
        id: BlockId,
        patch: Option<SynthesizedScanPatch>,
    ) -> Option<RevisionId> {
        let existing = self.history.current().blocks.get(&id)?;
        let cur_plain = existing.current.plain_text();
        let normalized = if existing.current == BlockContent::Deleted {
            None
        } else {
            patch.filter(|p| p.for_plain_text == cur_plain)
        };
        if existing.synthesized_patch == normalized {
            return None;
        }
        let mut next_blocks = self.history.current().blocks.clone();
        let blk = next_blocks.get_mut(&id)?;
        let page_idx = blk.source.page_index();
        blk.synthesized_patch = normalized;
        blk.version += 1;
        blk.z_order = self.next_z_order;
        self.next_z_order += 1;
        let is_dirty = self.compute_block_dirty(blk);
        blk.dirty = is_dirty;
        let should_refresh_atlas = is_dirty
            && blk.current != BlockContent::Deleted
            && blk.scan_params.prefer_same_page_glyphs
            && blk.active_synthesized_patch().is_none();

        let refresh_pages: [u32; 1] = [page_idx];
        let refresh_slice = if should_refresh_atlas {
            &refresh_pages[..]
        } else {
            &[]
        };
        Some(self.push_revision(next_blocks, refresh_slice))
    }

    pub fn delete_block(&mut self, id: BlockId) -> Option<RevisionId> {
        let geom = self.block(id)?.geometry;
        self.commit_block_edit(id, BlockContent::Deleted, geom, None)
    }

    pub fn delete_block_with_scan_params(
        &mut self,
        id: BlockId,
        scan_params: Option<ScanRepairParams>,
    ) -> Option<RevisionId> {
        let geom = self.block(id)?.geometry;
        self.commit_block_edit(id, BlockContent::Deleted, geom, scan_params)
    }

    /// Registers a newly recognized manual OCR `ScanRegion` block in an unedited (`dirty = false`) state
    /// without pushing a revision or erasing background pixels until the user actually edits or deletes it (fixes R2-B5).
    pub fn register_unedited_scan_region_block(&mut self, mut block: EditableBlock) -> BlockId {
        let id = BlockId(self.next_block_num);
        self.next_block_num += 1;
        let z = self.next_z_order;
        self.next_z_order += 1;
        block.id = id;
        block.z_order = z;
        block.dirty = false;
        block.version = 0;
        block.original_content = block.current.clone();
        block.original_geometry = block.geometry;
        self.baseline_scan_params.insert(id, block.scan_params);
        self.ocr_atlas_generation = self.ocr_atlas_generation.wrapping_add(1);
        self.history.for_each_snapshot_mut(|snap| {
            snap.blocks.insert(id, block.clone());
        });
        id
    }

    /// Commits a manual marquee `ScanRegion` block (either OCR text replacement or erase-only `Deleted`)
    /// while preserving `SourceAnchor::ScanRegion { original_bounds, hidden_ocr_glyph_ids, .. }` so Telea
    /// background repair erases the underlying scanned pixels (fixes B3).
    pub fn insert_scan_region_block(&mut self, mut block: EditableBlock) -> (BlockId, RevisionId) {
        let id = BlockId(self.next_block_num);
        self.next_block_num += 1;
        let z = self.next_z_order;
        self.next_z_order += 1;
        block.id = id;
        block.z_order = z;
        block.dirty = true;
        block.version = 1;

        let page_idx = block.source.page_index();
        let should_refresh_atlas = block.current != BlockContent::Deleted
            && block.scan_params.prefer_same_page_glyphs
            && block.active_synthesized_patch().is_none();
        let mut next_blocks = self.history.current().blocks.clone();
        next_blocks.insert(id, block);
        self.ocr_atlas_generation = self.ocr_atlas_generation.wrapping_add(1);
        let refresh_pages: [u32; 1] = [page_idx];
        let refresh_slice = if should_refresh_atlas {
            &refresh_pages[..]
        } else {
            &[]
        };
        let rev = self.push_revision(next_blocks, refresh_slice);
        (id, rev)
    }

    pub fn insert_new_block(
        &mut self,
        page_index: u32,
        engine: BlockEngineKind,
        content: BlockContent,
        geometry: ParagraphGeometry,
    ) -> (BlockId, RevisionId) {
        let id = BlockId(self.next_block_num);
        self.next_block_num += 1;
        let z = self.next_z_order;
        self.next_z_order += 1;
        let capability = match engine {
            BlockEngineKind::NativeVector => EditCapability::NativeEditable,
            BlockEngineKind::ScannedImage => EditCapability::ScanEditable,
        };
        let blk = EditableBlock {
            id,
            engine,
            capability,
            source: SourceAnchor::Inserted { page_index },
            original_content: content.clone(),
            original_geometry: geometry,
            current: content,
            geometry,
            scan_params: ScanRepairParams::default(),
            synthesized_patch: None,
            z_order: z,
            dirty: true,
            version: 1,
        };

        let mut next_blocks = self.history.current().blocks.clone();
        next_blocks.insert(id, blk);
        let rev = self.push_revision(next_blocks, &[]);
        (id, rev)
    }

    pub fn undo(&mut self) -> Option<RevisionId> {
        self.history.undo()
    }

    pub fn redo(&mut self) -> Option<RevisionId> {
        self.history.redo()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{ColorRgba, RichSpan, TextAlignment};
    use crate::geometry::RectPt;

    fn sample_content(text: &str) -> BlockContent {
        BlockContent::Text {
            spans: vec![RichSpan {
                text: text.to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 11.5,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.35,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        }
    }

    fn make_block(id: u64, text: &str, y: f64) -> EditableBlock {
        let rect = RectPt::new(50.0, y, 450.0, y + 40.0);
        let geom = ParagraphGeometry::from_page_rect(rect);
        let content = sample_content(text);
        EditableBlock {
            id: BlockId(id),
            engine: BlockEngineKind::NativeVector,
            capability: EditCapability::NativeEditable,
            source: SourceAnchor::NativeGlyphs {
                page_index: 0,
                glyph_ids: vec![id * 10, id * 10 + 1],
                original_bounds: rect,
                source_font_postscript: "SimSun".to_string(),
                original_char_quads: Vec::new(),
            },
            original_content: content.clone(),
            original_geometry: geom,
            current: content,
            geometry: geom,
            scan_params: ScanRepairParams::default(),
            synthesized_patch: None,
            z_order: id,
            dirty: false,
            version: 0,
        }
    }

    #[test]
    fn test_repeated_edits_on_same_block_id_resolve_to_single_block_and_noop_creates_no_revision() {
        let raw_pdf = b"%PDF-1.7 immutable bytes".to_vec();
        let b1 = make_block(1, "Original Paragraph A", 100.0);
        let b2 = make_block(2, "Untouched Paragraph B", 200.0);

        let mut sess = DocumentSession::new(DocumentId(1), raw_pdf.clone(), vec![b1.clone(), b2]);
        assert_eq!(sess.current_revision(), RevisionId(0));
        assert!(!sess.is_dirty());

        let noop = sess.commit_block_edit(BlockId(1), b1.current.clone(), b1.geometry, None);
        assert_eq!(noop, None);
        assert_eq!(sess.current_revision(), RevisionId(0));
        assert!(!sess.can_undo());

        for i in 1..=10 {
            let rev = sess
                .commit_block_edit(
                    BlockId(1),
                    sample_content(&format!("Edited Version {i}")),
                    b1.geometry,
                    None,
                )
                .expect("should commit new revision");
            assert_eq!(rev, RevisionId(i));
        }
        let moved_geom_1 = ParagraphGeometry::from_page_rect(RectPt::new(60.0, 110.0, 460.0, 150.0));
        let moved_geom_2 = ParagraphGeometry::from_page_rect(RectPt::new(72.0, 125.0, 472.0, 165.0));
        sess.commit_block_edit(BlockId(1), sample_content("Edited Version 10"), moved_geom_1, None);
        sess.commit_block_edit(BlockId(1), sample_content("Edited Version 10"), moved_geom_2, None);
        assert_eq!(sess.current_revision(), RevisionId(12));

        let dirty = sess.resolved_dirty_blocks_on_page(0);
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].id, BlockId(1));
        assert_eq!(dirty[0].current.plain_text(), "Edited Version 10");
        assert_eq!(dirty[0].geometry, moved_geom_2);
        assert_eq!(&*sess.source_bytes, raw_pdf.as_slice());

        sess.undo();
        sess.undo();
        sess.undo();
        let blk_after_undo = sess.block(BlockId(1)).unwrap();
        assert_eq!(blk_after_undo.current.plain_text(), "Edited Version 9");
        assert_eq!(blk_after_undo.geometry, b1.geometry);

        sess.redo();
        assert_eq!(
            sess.block(BlockId(1)).unwrap().current.plain_text(),
            "Edited Version 10"
        );

        let saved_rev = sess.current_revision();
        sess.mark_saved(saved_rev);
        assert!(!sess.is_dirty());
        sess.delete_block(BlockId(1));
        assert!(sess.is_dirty());
        assert_eq!(sess.block(BlockId(1)).unwrap().current, BlockContent::Deleted);

        let (new_id, _) = sess.insert_new_block(
            0,
            BlockEngineKind::NativeVector,
            sample_content("Blank space note"),
            ParagraphGeometry::from_page_rect(RectPt::new(80.0, 300.0, 260.0, 325.0)),
        );
        assert_eq!(sess.blocks_on_page(0).len(), 2); // BlockId(2) + new_id (since BlockId(1) was deleted)
        assert_eq!(
            sess.block(new_id).unwrap().current.plain_text(),
            "Blank space note"
        );
    }
}
