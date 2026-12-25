use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::SystemTime;

use uuid::Uuid;

use crate::document::{DocumentId, DocumentSession, RevisionId};
use crate::typography::FontCatalog;
use crate::{PdfCoreError, Result};

use super::materialize::materialize_revision;
use super::validate::validate_pdf_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFingerprint {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl FileFingerprint {
    pub fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub doc_id: DocumentId,
    pub request_seq: u64,
    pub saved_revision: RevisionId,
    pub new_fingerprint: FileFingerprint,
    pub bytes_written: usize,
}

#[derive(Debug, Clone)]
enum StoredSaveError {
    ExternalModification,
    SupersededSave,
    Other(String),
}

impl StoredSaveError {
    fn into_core_error(self) -> PdfCoreError {
        match self {
            Self::ExternalModification => PdfCoreError::ExternalModification,
            Self::SupersededSave => PdfCoreError::SupersededSave,
            Self::Other(msg) => PdfCoreError::Parse(msg),
        }
    }
}

struct PendingSave {
    request_seq: u64,
    session: DocumentSession,
    expected_baseline: Option<FileFingerprint>,
}

#[derive(Default)]
struct SlotState {
    writing: bool,
    latest_completed_seq: u64,
    last_written_doc_id: Option<DocumentId>,
    last_consumed_baseline: Option<FileFingerprint>,
    last_written_fingerprint: Option<FileFingerprint>,
    latest_outcome: Option<std::result::Result<SaveOutcome, StoredSaveError>>,
    pending: Option<PendingSave>,
}

#[derive(Default)]
struct DestinationSlot {
    state: Mutex<SlotState>,
    cv: Condvar,
}

fn normalize_dest_key(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let Some(parent) = path.parent() {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            if let Some(name) = path.file_name() {
                return canon_parent.join(name);
            }
        }
    }
    path.to_path_buf()
}

fn verify_expected_baseline(
    target_path: &Path,
    expected_baseline: Option<FileFingerprint>,
) -> Result<()> {
    if let Some(expected) = expected_baseline {
        match FileFingerprint::from_path(target_path) {
            Some(actual) if actual == expected => Ok(()),
            _ => Err(PdfCoreError::ExternalModification),
        }
    } else {
        Ok(())
    }
}

fn execute_atomic_write(
    request_seq: u64,
    session: &DocumentSession,
    target_path: &Path,
    expected_baseline: Option<FileFingerprint>,
) -> Result<SaveOutcome> {
    verify_expected_baseline(target_path, expected_baseline)?;

    let parent_dir = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent_dir.exists() {
        return Err(PdfCoreError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Target directory does not exist: {}", parent_dir.display()),
        )));
    }

    let rev = session.current_revision();
    let mut catalog = FontCatalog::load_essential_system_fonts(None);
    let pdf_bytes = materialize_revision(session, rev, &mut catalog, None)?;
    validate_pdf_bytes(&pdf_bytes)?;

    let stem = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("document.pdf");
    let tmp_path = parent_dir.join(format!(".{stem}.tmp-{}", Uuid::new_v4()));

    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(&pdf_bytes)?;
        file.sync_all()?;
        drop(file);
        // B2: Re-verify destination fingerprint immediately before atomic rename!
        verify_expected_baseline(target_path, expected_baseline)?;
        fs::rename(&tmp_path, target_path)?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let new_fp = FileFingerprint::from_path(target_path).unwrap_or(FileFingerprint {
        len: pdf_bytes.len() as u64,
        modified: None,
    });

    Ok(SaveOutcome {
        doc_id: session.doc_id,
        request_seq,
        saved_revision: rev,
        new_fingerprint: new_fp,
        bytes_written: pdf_bytes.len(),
    })
}

pub struct SaveCoordinator {
    slots: Mutex<HashMap<PathBuf, Arc<DestinationSlot>>>,
    inflight_count: AtomicUsize,
    next_seq: AtomicU64,
}

impl Default for SaveCoordinator {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            inflight_count: AtomicUsize::new(0),
            next_seq: AtomicU64::new(1),
        }
    }
}

impl SaveCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates a strictly monotonic save request sequence synchronously at user action time (fixes B1).
    pub fn allocate_request_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::SeqCst)
    }

    pub fn has_inflight_saves(&self) -> bool {
        self.inflight_count.load(Ordering::SeqCst) > 0
    }

    pub fn save_session_to_path(
        &self,
        session_snapshot: DocumentSession,
        target_path: &Path,
        expected_baseline: Option<FileFingerprint>,
    ) -> Result<SaveOutcome> {
        let seq = self.allocate_request_seq();
        self.save_session_with_seq(seq, session_snapshot, target_path, expected_baseline)
    }

    pub fn save_session_with_seq(
        &self,
        request_seq: u64,
        session_snapshot: DocumentSession,
        target_path: &Path,
        mut expected_baseline: Option<FileFingerprint>,
    ) -> Result<SaveOutcome> {
        let key = normalize_dest_key(target_path);
        let slot = {
            let mut map = self.slots.lock().unwrap();
            map.entry(key).or_default().clone()
        };

        let req_doc_id = session_snapshot.doc_id;
        let mut guard = slot.state.lock().unwrap();

        // R2-B4: Advance caller's baseline ONLY when the coordinator's previous write belonged to the SAME DocumentId!
        if guard.last_written_doc_id == Some(req_doc_id) {
            if let (Some(req_base), Some(prev_base), Some(prev_written)) = (
                expected_baseline,
                guard.last_consumed_baseline,
                guard.last_written_fingerprint,
            ) {
                if req_base == prev_base {
                    expected_baseline = Some(prev_written);
                }
            }
        }

        // R2-B4: Reject stale sequences per canonical destination independently of DocumentId!
        if !guard.writing && guard.latest_completed_seq > request_seq {
            return match &guard.latest_outcome {
                Some(Ok(prev_ok)) if prev_ok.doc_id == req_doc_id => Ok(prev_ok.clone()),
                _ => Err(PdfCoreError::SupersededSave),
            };
        }

        if guard.writing {
            let is_stale_vs_completed = request_seq < guard.latest_completed_seq;
            let replace_pending = !is_stale_vs_completed
                && guard
                    .pending
                    .as_ref()
                    .map(|p| request_seq >= p.request_seq)
                    .unwrap_or(true);
            if replace_pending {
                guard.pending = Some(PendingSave {
                    request_seq,
                    session: session_snapshot,
                    expected_baseline,
                });
            }
            while guard.writing || guard.pending.is_some() {
                guard = slot.cv.wait(guard).unwrap();
            }
            return match &guard.latest_outcome {
                Some(Ok(ok)) if ok.doc_id == req_doc_id && ok.request_seq >= request_seq => {
                    Ok(ok.clone())
                }
                Some(Ok(_)) => Err(PdfCoreError::SupersededSave),
                Some(Err(err)) => Err(err.clone().into_core_error()),
                None => Err(PdfCoreError::SupersededSave),
            };
        }

        guard.writing = true;
        self.inflight_count.fetch_add(1, Ordering::SeqCst);
        let mut cur_job = PendingSave {
            request_seq,
            session: session_snapshot,
            expected_baseline,
        };
        drop(guard);

        // R2-M7: Unwind-safe RAII guard ensures `writing` and `inflight_count` release even on panic!
        struct WriteCleanupGuard<'a> {
            slot: &'a DestinationSlot,
            inflight: &'a AtomicUsize,
            armed: bool,
        }
        impl Drop for WriteCleanupGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.inflight.fetch_sub(1, Ordering::SeqCst);
                    if let Ok(mut g) = self.slot.state.lock() {
                        g.writing = false;
                        g.pending = None;
                    }
                    self.slot.cv.notify_all();
                }
            }
        }
        let mut cleanup = WriteCleanupGuard {
            slot: &slot,
            inflight: &self.inflight_count,
            armed: true,
        };

        loop {
            let consumed_base = cur_job.expected_baseline;
            let cur_doc_id = cur_job.session.doc_id;
            let res = execute_atomic_write(
                cur_job.request_seq,
                &cur_job.session,
                target_path,
                consumed_base,
            );

            let mut guard = slot.state.lock().unwrap();
            match &res {
                Ok(outcome) => {
                    guard.latest_completed_seq = outcome.request_seq;
                    guard.last_written_doc_id = Some(outcome.doc_id);
                    guard.last_consumed_baseline = consumed_base;
                    guard.last_written_fingerprint = Some(outcome.new_fingerprint);
                    guard.latest_outcome = Some(Ok(outcome.clone()));
                }
                Err(PdfCoreError::ExternalModification) => {
                    guard.latest_outcome = Some(Err(StoredSaveError::ExternalModification));
                }
                Err(PdfCoreError::SupersededSave) => {
                    guard.latest_outcome = Some(Err(StoredSaveError::SupersededSave));
                }
                Err(err) => {
                    guard.latest_outcome = Some(Err(StoredSaveError::Other(err.to_string())));
                }
            }

            if let Some(mut next_pending) = guard.pending.take() {
                if next_pending.request_seq >= guard.latest_completed_seq {
                    if let Ok(outcome) = &res {
                        if next_pending.session.doc_id == cur_doc_id
                            && (next_pending.expected_baseline.is_none()
                                || next_pending.expected_baseline == consumed_base)
                        {
                            next_pending.expected_baseline = Some(outcome.new_fingerprint);
                        }
                    }
                    cur_job = next_pending;
                    drop(guard);
                    continue;
                }
            }

            guard.writing = false;
            cleanup.armed = false;
            self.inflight_count.fetch_sub(1, Ordering::SeqCst);
            slot.cv.notify_all();
            return res;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use crate::content::{interpret_page, LayoutGranularity};
    use crate::document::{BlockContent, ColorRgba, DocumentId, RichSpan, TextAlignment};
    use crate::export::validate_pdf_bytes;
    use crate::geometry::{ParagraphGeometry, RectPt};
    use crate::rendering::{open_pdf_session, MemoryBudgetCache, PageRenderer};
    use crate::typography::FontCatalog;
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    fn build_colored_card_pdf() -> Vec<u8> {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let f1 = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let res_id = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => f1 } });
        let ops = Content {
            operations: vec![
                Operation::new("q", vec![]),
                Operation::new("rg", vec![0.90.into(), 0.95.into(), 1.00.into()]),
                Operation::new("re", vec![40.into(), 680.into(), 480.into(), 80.into()]),
                Operation::new("f", vec![]),
                Operation::new("Q", vec![]),
                Operation::new("BT", vec![]),
                Operation::new("rg", vec![0.0.into(), 0.0.into(), 0.0.into()]),
                Operation::new("Tf", vec!["F1".into(), 16.into()]),
                Operation::new("Td", vec![60.into(), 715.into()]),
                Operation::new("Tj", vec![Object::string_literal("OriginalCardText")]),
                Operation::new("ET", vec![]),
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![60.into(), 620.into()]),
                Operation::new("Tj", vec![Object::string_literal("KeepUntouchedClause")]),
                Operation::new("ET", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let cid = doc.add_object(Stream::new(dictionary! {}, ops));
        let pid = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id, "Contents" => cid,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![pid.into()], "Count" => 1 },
            ),
        );
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn test_lru_memory_budget_evicts_within_cap() {
        let mut cache: MemoryBudgetCache<u32, Vec<u8>> = MemoryBudgetCache::new(1000);
        cache.insert(1, vec![0u8; 400], 400);
        cache.insert(2, vec![0u8; 400], 400);
        assert_eq!(cache.current_bytes(), 800);

        assert!(cache.get(&1).is_some());
        cache.insert(3, vec![0u8; 400], 400);
        assert!(cache.current_bytes() <= 1000);
        assert!(cache.get(&1).is_some());
        assert!(cache.get(&2).is_none());
        assert!(cache.get(&3).is_some());
    }

    #[test]
    fn test_clean_editing_surface_suppresses_target_glyphs_preserving_colored_card() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        let pdf_bytes = build_colored_card_pdf();
        let (sess, pages, _) =
            open_pdf_session(DocumentId(1), pdf_bytes, None, LayoutGranularity::Paragraph).unwrap();
        assert_eq!(pages, 1);

        let card_blk = sess
            .blocks_on_page(0)
            .into_iter()
            .find(|b| b.current.plain_text().contains("OriginalCardText"))
            .unwrap()
            .id;

        let clean_bmp = PageRenderer::render_clean_editing_surface(
            &sess,
            sess.current_revision(),
            0,
            card_blk,
            72.0,
            &mut catalog,
        )
        .unwrap();

        let mut saw_blue_tint = false;
        for y in 105..132 {
            for x in 60..200 {
                let idx = ((y * clean_bmp.width + x) * 4) as usize;
                let (r, g, b) = (
                    clean_bmp.pixels[idx],
                    clean_bmp.pixels[idx + 1],
                    clean_bmp.pixels[idx + 2],
                );
                assert!(
                    r > 200 && g > 215 && b > 235,
                    "Black glyph pixel was not suppressed on Layer 2 clean surface at ({x},{y}): rgb=({r},{g},{b})"
                );
                if b > r + 10 {
                    saw_blue_tint = true;
                }
            }
        }
        assert!(
            saw_blue_tint,
            "Colored card fill was destroyed instead of preserved!"
        );
    }

    #[test]
    fn test_p5_headless_revision_and_serialized_save_integrity() {
        let pdf_bytes = build_colored_card_pdf();
        let (mut sess, _, _) =
            open_pdf_session(DocumentId(7), pdf_bytes.clone(), None, LayoutGranularity::Paragraph)
                .unwrap();
        let blk_id = sess.blocks_on_page(0)[0].id;
        let orig_geom = sess.block(blk_id).unwrap().geometry;

        let make_txt = |s: &str| BlockContent::Text {
            spans: vec![RichSpan {
                text: s.to_string(),
                font_family: "Microsoft YaHei".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::rgb(15, 25, 45),
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.35,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };

        for i in 1..=10 {
            sess.commit_block_edit(blk_id, make_txt(&format!("第{i}次迭代修改内容")), orig_geom, None);
        }
        let g_move1 = ParagraphGeometry::from_page_rect(RectPt::new(62.0, 95.0, 480.0, 140.0));
        let g_move2 = ParagraphGeometry::from_page_rect(RectPt::new(65.0, 98.0, 485.0, 145.0));
        sess.commit_block_edit(blk_id, make_txt("第10次迭代修改内容"), g_move1, None);
        sess.commit_block_edit(blk_id, make_txt("第10次迭代修改内容"), g_move2, None);

        sess.undo();
        sess.undo();
        sess.undo();
        assert_eq!(
            sess.block(blk_id).unwrap().current.plain_text(),
            "第9次迭代修改内容"
        );

        let snap_older = sess.clone();
        sess.commit_block_edit(blk_id, make_txt("最终落盘定稿第十一版"), g_move2, None);
        let snap_newer = sess.clone();
        assert!(snap_newer.current_revision() > snap_older.current_revision());

        let tmp_dir = std::env::temp_dir().join(format!("pdf_rust_p5_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let dest_pdf = tmp_dir.join("contract.pdf");
        fs::write(&dest_pdf, &pdf_bytes).unwrap();
        let baseline = FileFingerprint::from_path(&dest_pdf);

        let coord = Arc::new(SaveCoordinator::new());
        let seq_older = coord.allocate_request_seq();
        let seq_newer = coord.allocate_request_seq();
        let barrier = Arc::new(Barrier::new(2));

        let c1 = coord.clone();
        let b1 = barrier.clone();
        let p1 = dest_pdf.clone();
        let t_older = thread::spawn(move || {
            b1.wait();
            c1.save_session_with_seq(seq_older, snap_older, &p1, baseline)
        });

        let c2 = coord.clone();
        let b2 = barrier.clone();
        let p2 = dest_pdf.clone();
        let t_newer = thread::spawn(move || {
            b2.wait();
            c2.save_session_with_seq(seq_newer, snap_newer, &p2, None)
        });

        let r1 = t_older.join().unwrap();
        let r2 = t_newer.join().unwrap();
        assert!(r1.is_ok() || r2.is_ok());
        assert!(r2.is_ok(), "Newest save failed: {:?}", r2.err());

        let final_disk_bytes = fs::read(&dest_pdf).unwrap();
        assert_eq!(validate_pdf_bytes(&final_disk_bytes).unwrap(), 1);
        let reopened_doc = Document::load_mem(&final_disk_bytes).unwrap();
        let interp = interpret_page(&reopened_doc, 0).unwrap();
        let text_all: String = interp.glyphs.iter().map(|g| g.unicode.as_str()).collect();
        assert!(
            text_all.contains("最终落盘定稿第十一版"),
            "Final disk PDF missing newest revision text, got: {text_all}"
        );
        assert!(!text_all.contains("第9次"));
        assert!(!text_all.contains("OriginalCardText"));
        assert!(text_all.contains("KeepUntouchedClause"));

        let stale_fp = FileFingerprint {
            len: 12,
            modified: None,
        };
        let err_res = coord.save_session_to_path(sess.clone(), &dest_pdf, Some(stale_fp));
        assert!(err_res.is_err());
        assert_eq!(fs::read(&dest_pdf).unwrap(), final_disk_bytes);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_save_after_undo_and_double_ctrl_s_with_same_baseline() {
        let pdf_bytes = build_colored_card_pdf();
        let (mut sess, _, _) =
            open_pdf_session(DocumentId(88), pdf_bytes.clone(), None, LayoutGranularity::Paragraph)
                .unwrap();
        let blk_id = sess.blocks_on_page(0)[0].id;
        let geom = sess.block(blk_id).unwrap().geometry;
        let make_txt = |s: &str| BlockContent::Text {
            spans: vec![RichSpan {
                text: s.to_string(),
                font_family: "SimSun".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            line_height_factor: 1.35,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };

        sess.commit_block_edit(blk_id, make_txt("版本一保留"), geom, None);
        sess.commit_block_edit(blk_id, make_txt("版本二过渡"), geom, None);
        sess.commit_block_edit(blk_id, make_txt("版本三将被撤销"), geom, None);

        let tmp_dir = std::env::temp_dir().join(format!("pdf_rust_b1b2_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let dest_pdf = tmp_dir.join("undo_save.pdf");
        fs::write(&dest_pdf, &pdf_bytes).unwrap();
        let f0 = FileFingerprint::from_path(&dest_pdf);

        let coord = Arc::new(SaveCoordinator::new());
        let out_rev3 = coord
            .save_session_to_path(sess.clone(), &dest_pdf, f0)
            .unwrap();
        assert_eq!(out_rev3.saved_revision, RevisionId(3));

        // B1: Undo twice back to RevisionId(1) and save! Disk MUST contain RevisionId(1)!
        sess.undo();
        sess.undo();
        assert_eq!(sess.current_revision(), RevisionId(1));
        let out_rev1 = coord
            .save_session_to_path(sess.clone(), &dest_pdf, Some(out_rev3.new_fingerprint))
            .unwrap();
        assert_eq!(out_rev1.saved_revision, RevisionId(1));

        let disk_after_undo = fs::read(&dest_pdf).unwrap();
        let doc_undo = Document::load_mem(&disk_after_undo).unwrap();
        let txt_undo: String = interpret_page(&doc_undo, 0)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.unicode)
            .collect();
        assert!(
            txt_undo.contains("版本一保留") && !txt_undo.contains("版本三将被撤销"),
            "Save after Undo left stale revision 3 on disk! Extracted: {txt_undo}"
        );

        // B2: Two ordinary Ctrl+S requests queued with the SAME baseline `Some(f_cur)`!
        let f_cur = Some(out_rev1.new_fingerprint);
        sess.commit_block_edit(blk_id, make_txt("并发第一次保存"), geom, None);
        let snap_a = sess.clone();
        sess.commit_block_edit(blk_id, make_txt("并发第二次最新保存"), geom, None);
        let snap_b = sess.clone();

        let seq_a = coord.allocate_request_seq();
        let seq_b = coord.allocate_request_seq();
        let barrier = Arc::new(Barrier::new(2));
        let c_a = coord.clone();
        let b_a = barrier.clone();
        let p_a = dest_pdf.clone();
        let t_a = thread::spawn(move || {
            b_a.wait();
            c_a.save_session_with_seq(seq_a, snap_a, &p_a, f_cur)
        });

        let c_b = coord.clone();
        let b_b = barrier.clone();
        let p_b = dest_pdf.clone();
        let t_b = thread::spawn(move || {
            b_b.wait();
            c_b.save_session_with_seq(seq_b, snap_b, &p_b, f_cur)
        });

        let ra = t_a.join().unwrap();
        let rb = t_b.join().unwrap();
        assert!(ra.is_ok(), "First Ctrl+S failed: {:?}", ra.err());
        assert!(
            rb.is_ok(),
            "Second Ctrl+S with shared baseline failed with false ExternalModification: {:?}",
            rb.err()
        );

        let disk_b2 = fs::read(&dest_pdf).unwrap();
        let doc_b2 = Document::load_mem(&disk_b2).unwrap();
        let txt_b2: String = interpret_page(&doc_b2, 0)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.unicode)
            .collect();
        assert!(txt_b2.contains("并发第二次最新保存"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_hybrid_native_and_scan_patch_preserves_top_left_edit_and_strips_hidden_ocr() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);
        // Build hybrid PDF: native heading at top-left (y_page ~ 80) + bottom-right scan image with dark ink + hidden Tr=3 OCR
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let f1 = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let mut img_rgb = vec![245u8; 200 * 100 * 3];
        // Paint black ink block inside bottom-right scan image (pixels x=40..140, y=30..60)
        for y in 30..60 {
            for x in 40..140 {
                let i = (y * 200 + x) * 3;
                img_rgb[i] = 20;
                img_rgb[i + 1] = 20;
                img_rgb[i + 2] = 20;
            }
        }
        let im_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 200, "Height" => 100,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            img_rgb,
        ));
        let res_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => f1 },
            "XObject" => dictionary! { "ImBot" => im_id },
        });
        // Image placed at PDF user rect x=300..500, y=142..242 (which is PagePoint y=600..700!)
        let ops = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 16.into()]),
                Operation::new("Td", vec![60.into(), 750.into()]),
                Operation::new("Tj", vec![Object::string_literal("OldTopHeading")]),
                Operation::new("ET", vec![]),
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![200.into(), 0.into(), 0.into(), 100.into(), 300.into(), 142.into()],
                ),
                Operation::new("Do", vec![Object::Name(b"ImBot".to_vec())]),
                Operation::new("Q", vec![]),
                Operation::new("BT", vec![]),
                Operation::new("Tr", vec![3.into()]),
                Operation::new("Tf", vec!["F1".into(), 14.into()]),
                Operation::new("Td", vec![340.into(), 190.into()]),
                Operation::new("Tj", vec![Object::string_literal("StaleHiddenOcrLayer")]),
                Operation::new("ET", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let cid = doc.add_object(Stream::new(dictionary! {}, ops));
        let pid = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id, "Contents" => cid,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![pid.into()], "Count" => 1 },
            ),
        );
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        let mut raw_pdf = Vec::new();
        doc.save_to(&mut raw_pdf).unwrap();

        let (mut sess, _, _) =
            open_pdf_session(DocumentId(99), raw_pdf, None, LayoutGranularity::Paragraph).unwrap();
        let blocks: Vec<_> = sess.blocks_on_page(0).into_iter().cloned().collect();
        let top_blk = blocks
            .iter()
            .find(|b| b.current.plain_text().contains("OldTopHeading"))
            .unwrap();
        let scan_blk = blocks
            .iter()
            .find(|b| b.current.plain_text().contains("StaleHiddenOcrLayer"))
            .unwrap();

        // 1. Replace top native heading with MUCH LONGER text (changes glyph count before hidden OCR!)
        sess.commit_block_edit(
            top_blk.id,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "BrandNewExpandedTopHeadingWithExtraCharacters12345".to_string(),
                    font_family: "Arial".to_string(),
                    font_size_pt: 16.0,
                    color: ColorRgba::rgb(200, 10, 10),
                    bold: true,
                    italic: false,
                }],
                line_height_factor: 1.3,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            top_blk.geometry,
            None,
        );
        // 2. Erase bottom-right scan region (`Deleted`)
        let erase_rect = RectPt::new(335.0, 625.0, 445.0, 665.0);
        sess.commit_block_edit(
            scan_blk.id,
            BlockContent::Deleted,
            ParagraphGeometry::from_page_rect(erase_rect),
            None,
        );

        let materialized =
            materialize_revision(&sess, sess.current_revision(), &mut catalog, None).unwrap();
        let reopened = Document::load_mem(&materialized).unwrap();
        let after_ip = interpret_page(&reopened, 0).unwrap();
        let all_txt: String = after_ip.glyphs.iter().map(|g| g.unicode.as_str()).collect();

        // B4 check: Stale hidden OCR must be completely stripped AND new native heading intact!
        assert!(
            !all_txt.contains("StaleHiddenOcrLayer"),
            "B4 failure: stale hidden OCR survived after native glyph count changed: {all_txt}"
        );
        assert!(
            all_txt.contains("BrandNewExpandedTopHeadingWithExtraCharacters12345"),
            "B4 failure: native replacement glyphs corrupted by scan OCR suppression: {all_txt}"
        );

        // B5 check: Render page via hayro at 72 DPI and verify red pixels exist at top heading (x=60..280, y=70..100)!
        let rendered = PageRenderer::render_full_page_pdf_bytes(&materialized, 0, 72.0).unwrap();
        let mut saw_red_heading = false;
        for y in 70..102 {
            for x in 60..280 {
                let idx = ((y * rendered.width + x) * 4) as usize;
                if rendered.pixels[idx] > 150 && rendered.pixels[idx + 1] < 80 {
                    saw_red_heading = true;
                    break;
                }
            }
        }
        assert!(
            saw_red_heading,
            "B5 failure: bottom-right scan patch extended to (0,0) and covered top-left native edit!"
        );
    }

    #[test]
    fn test_r2_cross_document_stale_save_as_rejected() {
        // R2-B4 + R2-N2: Document A allocates seq 1, Document B allocates seq 2 and finishes writing first.
        // When Document A's delayed worker arrives with seq 1, it MUST NOT overwrite Document B!
        let pdf_bytes = build_colored_card_pdf();
        let (mut doc_a, _, _) =
            open_pdf_session(DocumentId(101), pdf_bytes.clone(), None, LayoutGranularity::Paragraph)
                .unwrap();
        let (mut doc_b, _, _) =
            open_pdf_session(DocumentId(202), pdf_bytes, None, LayoutGranularity::Paragraph)
                .unwrap();

        let bid_a = doc_a.blocks_on_page(0)[0].id;
        let geom_a = doc_a.block(bid_a).unwrap().geometry;
        doc_a.commit_block_edit(
            bid_a,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "旧文档A不应覆盖B".to_string(),
                    font_family: "SimSun".to_string(),
                    font_size_pt: 12.0,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.3,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            geom_a,
            None,
        );

        let bid_b = doc_b.blocks_on_page(0)[0].id;
        let geom_b = doc_b.block(bid_b).unwrap().geometry;
        doc_b.commit_block_edit(
            bid_b,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "新文档B最终定稿".to_string(),
                    font_family: "SimSun".to_string(),
                    font_size_pt: 12.0,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.3,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            geom_b,
            None,
        );

        let tmp_dir = std::env::temp_dir().join(format!("pdf_rust_r2b4_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let dest = tmp_dir.join("shared_save_as.pdf");

        let coord = SaveCoordinator::new();
        let seq_a_older = coord.allocate_request_seq();
        let seq_b_newer = coord.allocate_request_seq();
        assert!(seq_b_newer > seq_a_older);

        // Document B (newer seq) completes Save As first
        let out_b = coord
            .save_session_with_seq(seq_b_newer, doc_b, &dest, None)
            .unwrap();
        assert_eq!(out_b.doc_id, DocumentId(202));

        // Document A (older seq, different DocumentId, Save As baseline None) arrives late -> MUST BE REJECTED!
        let res_a = coord.save_session_with_seq(seq_a_older, doc_a, &dest, None);
        assert!(
            res_a.is_err(),
            "R2-B4 failure: delayed older Save As from Document A was not rejected!"
        );

        let disk = fs::read(&dest).unwrap();
        let reopened = Document::load_mem(&disk).unwrap();
        let txt: String = interpret_page(&reopened, 0)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.unicode)
            .collect();
        assert!(
            txt.contains("新文档B最终定稿") && !txt.contains("旧文档A不应覆盖B"),
            "R2-B4 failure: Document A overwrote Document B on disk! Got: {txt}"
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
