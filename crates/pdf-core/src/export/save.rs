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
    highest_accepted_seq: u64,
    latest_completed_seq: u64,
    last_written_doc_id: Option<DocumentId>,
    last_consumed_baseline: Option<FileFingerprint>,
    last_written_fingerprint: Option<FileFingerprint>,
    latest_durable_outcome: Option<SaveOutcome>,
    latest_outcome: Option<std::result::Result<SaveOutcome, StoredSaveError>>,
    pending: Option<PendingSave>,
}

#[derive(Default)]
struct DestinationSlot {
    state: Mutex<SlotState>,
    cv: Condvar,
}

fn normalize_dest_key(path: &Path) -> PathBuf {
    let resolved = if let Ok(canon) = fs::canonicalize(path) {
        canon
    } else if let Some(parent) = path.parent() {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            if let Some(name) = path.file_name() {
                canon_parent.join(name)
            } else {
                path.to_path_buf()
            }
        } else {
            path.to_path_buf()
        }
    } else {
        path.to_path_buf()
    };
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Atomically writes `data` to `target_path` via a sibling `create_new` temporary file, `sync_all()`,
/// and `fs::rename`, cleaning up the temp file and leaving `target_path` untouched on any failure (fixes R2-M3).
pub fn atomic_write_bytes_to_path(target_path: &Path, data: &[u8]) -> Result<()> {
    let parent_dir = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent_dir.exists() {
        return Err(PdfCoreError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("目标目录不存在: {}", parent_dir.display()),
        )));
    }
    let stem = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output.bin");
    let tmp_path = parent_dir.join(format!(".{stem}.tmp-{}", Uuid::new_v4()));
    let res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, target_path)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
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
    extra_fonts_dir: Option<&Path>,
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
    let mut catalog = FontCatalog::load_essential_system_fonts(extra_fonts_dir);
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
    extra_fonts_dir: Option<PathBuf>,
}

impl Default for SaveCoordinator {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            inflight_count: AtomicUsize::new(0),
            next_seq: AtomicU64::new(1),
            extra_fonts_dir: None,
        }
    }
}

impl SaveCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_extra_fonts_dir(extra_fonts_dir: Option<PathBuf>) -> Self {
        Self {
            extra_fonts_dir,
            ..Self::default()
        }
    }

    /// Allocates a strictly monotonic save request sequence synchronously at user action time (fixes B1).
    pub fn allocate_request_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::SeqCst)
    }

    pub fn has_inflight_saves(&self) -> bool {
        self.inflight_count.load(Ordering::SeqCst) > 0
    }

    /// Synchronously reserves an in-flight save slot before spawning a background save thread
    /// so `has_inflight_saves()` is immediately true with zero spawn race window (fixes M3).
    pub fn begin_inflight_save_guard(self: &Arc<Self>) -> InflightSaveGuard {
        self.inflight_count.fetch_add(1, Ordering::SeqCst);
        InflightSaveGuard {
            coord: Arc::clone(self),
        }
    }

    pub fn latest_durable_outcome(&self, target_path: &Path) -> Option<SaveOutcome> {
        let key = normalize_dest_key(target_path);
        let slot = {
            let map = self.slots.lock().unwrap();
            map.get(&key).cloned()
        }?;
        let guard = slot.state.lock().unwrap();
        guard.latest_durable_outcome.clone()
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

        // M4 & R2-B4: Reject stale sequences per canonical destination against `highest_accepted_seq`
        // (independent of whether a newer request succeeded or failed!).
        if !guard.writing && guard.highest_accepted_seq > request_seq {
            return match &guard.latest_outcome {
                Some(Ok(prev_ok)) if prev_ok.doc_id == req_doc_id && prev_ok.request_seq >= request_seq => {
                    Ok(prev_ok.clone())
                }
                _ => Err(PdfCoreError::SupersededSave),
            };
        }

        if guard.writing {
            let is_stale_vs_accepted = request_seq < guard.highest_accepted_seq;
            let replace_pending = !is_stale_vs_accepted
                && guard
                    .pending
                    .as_ref()
                    .map(|p| request_seq >= p.request_seq)
                    .unwrap_or(true);
            if replace_pending {
                guard.highest_accepted_seq = guard.highest_accepted_seq.max(request_seq);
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
                Some(Err(err)) => {
                    if request_seq < guard.highest_accepted_seq {
                        Err(PdfCoreError::SupersededSave)
                    } else {
                        Err(err.clone().into_core_error())
                    }
                }
                None => Err(PdfCoreError::SupersededSave),
            };
        }

        guard.writing = true;
        guard.highest_accepted_seq = guard.highest_accepted_seq.max(request_seq);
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
                self.extra_fonts_dir.as_deref(),
            );

            let mut guard = slot.state.lock().unwrap();
            match &res {
                Ok(outcome) => {
                    guard.latest_completed_seq = outcome.request_seq;
                    guard.last_written_doc_id = Some(outcome.doc_id);
                    guard.last_consumed_baseline = consumed_base;
                    guard.last_written_fingerprint = Some(outcome.new_fingerprint);
                    guard.latest_durable_outcome = Some(outcome.clone());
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
                if next_pending.request_seq >= guard.highest_accepted_seq
                    && next_pending.request_seq >= guard.latest_completed_seq
                {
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

pub struct InflightSaveGuard {
    coord: Arc<SaveCoordinator>,
}

impl Drop for InflightSaveGuard {
    fn drop(&mut self) {
        self.coord.inflight_count.fetch_sub(1, Ordering::SeqCst);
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

    #[test]
    fn test_r3_actual_text_reedit_scan_missing_glyph_durable_coalesce_and_giant_budget() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);

        // 1. R3-B3: Build a genuine multi-glyph `/Span << /ActualText <FEFF00430061006600E9> >> BDC (Caf) Tj (e') Tj EMC`
        // stream (2 separate painted Tj operators covering 5 physical glyphs inside one /ActualText cluster!),
        // open as a DocumentSession, re-edit to "PlainReplacement", materialize & reopen -> ZERO leftover continuation glyphs!
        let mut base_doc = Document::with_version("1.7");
        let pages_id = base_doc.new_object_id();
        let f_helv = base_doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let res_act = base_doc.add_object(dictionary! { "Font" => dictionary! { "F1" => f_helv } });
        let page_id = base_doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_act,
        });
        base_doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 },
            ),
        );
        let cat_id = base_doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        base_doc.trailer.set("Root", cat_id);

        let geom0 = ParagraphGeometry::from_page_rect(RectPt::new(60.0, 100.0, 320.0, 140.0));
        let bdc_props = dictionary! {
            "ActualText" => Object::String(
                vec![0xFE, 0xFF, 0x00, 0x43, 0x00, 0x61, 0x00, 0x66, 0x00, 0xE9],
                lopdf::StringFormat::Hexadecimal,
            ),
        };
        let cid0 = base_doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 14.into()]),
                    Operation::new("Td", vec![60.into(), 720.into()]),
                    Operation::new("BDC", vec![Object::Name(b"Span".to_vec()), Object::Dictionary(bdc_props)]),
                    Operation::new("Tj", vec![Object::string_literal("Caf")]),
                    Operation::new("Tj", vec![Object::string_literal("e'")]),
                    Operation::new("EMC", vec![]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        base_doc
            .get_dictionary_mut(page_id)
            .unwrap()
            .set("Contents", cid0);
        let mut step1_bytes = Vec::new();
        base_doc.save_to(&mut step1_bytes).unwrap();

        // Reopen as an editable session and replace the entire `/ActualText` paragraph!
        let (mut sess_act, _, _) =
            open_pdf_session(DocumentId(301), step1_bytes, None, LayoutGranularity::Paragraph)
                .unwrap();
        let act_bid = sess_act.blocks_on_page(0)[0].id;
        let act_geom = sess_act.block(act_bid).unwrap().geometry;
        sess_act.commit_block_edit(
            act_bid,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "PlainReplacement".to_string(),
                    font_family: "Arial".to_string(),
                    font_size_pt: 14.0,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.35,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            act_geom,
            None,
        );
        let step2_bytes =
            materialize_revision(&sess_act, sess_act.current_revision(), &mut catalog, None)
                .unwrap();
        let reopened2 = Document::load_mem(&step2_bytes).unwrap();
        let ip2 = interpret_page(&reopened2, 0).unwrap();
        let txt2: String = ip2.glyphs.iter().map(|g| g.unicode.as_str()).collect();
        assert_eq!(
            txt2, "PlainReplacement",
            "R3-B3 failure: re-editing /ActualText paragraph left ghost glyphs or stale /ActualText! Got `{txt2}` (glyph count = {})",
            ip2.glyphs.len()
        );
        assert_eq!(
            ip2.glyphs.len(),
            "PlainReplacement".len(),
            "R3-B3 failure: physical continuation glyphs from replaced /ActualText cluster survived in stream!"
        );

        // 2. R3-B2 & R3-N1: Controlled empty FontCatalog MUST reject SCAN text replacement with FontUnavailable!
        let mut empty_catalog = FontCatalog::empty();
        let mut sess_scan = DocumentSession::new(
            DocumentId(302),
            build_colored_card_pdf(),
            vec![crate::document::EditableBlock {
                id: crate::document::BlockId(1),
                engine: crate::document::BlockEngineKind::ScannedImage,
                capability: crate::document::EditCapability::ScanEditable,
                source: crate::document::SourceAnchor::ScanRegion {
                    page_index: 0,
                    original_bounds: RectPt::new(60.0, 100.0, 220.0, 140.0),
                    hidden_ocr_glyph_ids: Vec::new(),
                    ocr_confidence: 0.99,
                },
                original_content: BlockContent::Deleted,
                original_geometry: geom0,
                current: BlockContent::Text {
                    spans: vec![RichSpan {
                        text: "扫描生僻字保护".to_string(),
                        font_family: "SimSun".to_string(),
                        font_size_pt: 14.0,
                        color: ColorRgba::BLACK,
                        bold: false,
                        italic: false,
                    }],
                    line_height_factor: 1.3,
                    alignment: TextAlignment::Left,
                    auto_shrink: false,
                },
                geometry: geom0,
                scan_params: crate::document::ScanRepairParams::default(),
                synthesized_patch: None,
                z_order: 1,
                dirty: true,
                version: 1,
            }],
        );
        let scan_rev = sess_scan.commit_block_edit(
            crate::document::BlockId(1),
            sess_scan.block(crate::document::BlockId(1)).unwrap().current.clone(),
            geom0,
            None,
        );
        // Force a new dirty revision
        let _ = scan_rev;
        let scan_missing_res = materialize_revision(
            &sess_scan,
            sess_scan.current_revision(),
            &mut empty_catalog,
            None,
        );
        assert!(
            matches!(scan_missing_res, Err(PdfCoreError::FontUnavailable(_))),
            "R3-B2/N1 failure: scan replacement with missing glyphs in controlled catalog did not fail with FontUnavailable! Got: {:?}",
            scan_missing_res.err()
        );

        // 3. R3-M1: Non-identity Type0 `UniGB-UCS2-H` MUST NOT be treated as verified direct-edit width authority!
        let mut doc_unigb = Document::with_version("1.7");
        let pages_u = doc_unigb.new_object_id();
        let cid_desc = doc_unigb.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "CIDFontType2",
            "BaseFont" => "STSong-Light", "DW" => 1000,
        });
        let f_unigb = doc_unigb.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type0",
            "BaseFont" => "STSong-Light", "Encoding" => "UniGB-UCS2-H",
            "DescendantFonts" => vec![cid_desc.into()],
        });
        let res_u = doc_unigb.add_object(dictionary! { "Font" => dictionary! { "F1" => f_unigb } });
        let s_u = doc_unigb.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![60.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::String(vec![0x4E, 0x2D, 0x56, 0xFD], lopdf::StringFormat::Hexadecimal)]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let p_u = doc_unigb.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_u,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_u, "Contents" => s_u,
        });
        doc_unigb.objects.insert(
            pages_u,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![p_u.into()], "Count" => 1 }),
        );
        let cat_u = doc_unigb.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_u });
        doc_unigb.trailer.set("Root", cat_u);
        let ip_u = interpret_page(&doc_unigb, 0).unwrap();
        let blks_u = crate::content::reconstruct_paragraphs(&ip_u, LayoutGranularity::Paragraph, 1);
        assert_eq!(
            blks_u[0].capability,
            crate::document::EditCapability::ManualRegionOnly,
            "R3-M1 failure: UniGB-UCS2-H non-identity CMap was falsely treated as verified direct-edit authority!"
        );

        // 4. R3-M2: Durable Revision 1 outcome survives subsequent failed Revision 2 save!
        let tmp_dir = std::env::temp_dir().join(format!("pdf_rust_r3m2_{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let dest = tmp_dir.join("durable_track.pdf");
        let (mut sess_d, _, _) = open_pdf_session(
            DocumentId(303),
            build_colored_card_pdf(),
            None,
            LayoutGranularity::Paragraph,
        )
        .unwrap();
        let bid_d = sess_d.blocks_on_page(0)[0].id;
        let geom_d = sess_d.block(bid_d).unwrap().geometry;
        sess_d.commit_block_edit(
            bid_d,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "第一版成功落盘".to_string(),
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
            geom_d,
            None,
        );
        let coord = SaveCoordinator::new();
        let out1 = coord.save_session_to_path(sess_d.clone(), &dest, None).unwrap();
        assert_eq!(out1.saved_revision, RevisionId(1));

        // Revision 2 contains unassigned Supplementary PUA-B `\u{10FFFD}` -> save fails, disk still has Revision 1!
        sess_d.commit_block_edit(
            bid_d,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "第二版失败\u{10FFFD}".to_string(),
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
            geom_d,
            None,
        );
        let res2 = coord.save_session_to_path(sess_d, &dest, Some(out1.new_fingerprint));
        assert!(res2.is_err());
        let durable = coord.latest_durable_outcome(&dest);
        assert_eq!(
            durable.map(|d| d.saved_revision),
            Some(RevisionId(1)),
            "R3-M2 failure: SaveCoordinator failed to preserve latest_durable_outcome(RevisionId(1)) after Revision 2 failure!"
        );
        let _ = fs::remove_dir_all(&tmp_dir);

        // 5. R3-M3: Giant 14400x14400 pt page respects <= 2 MiB thumbnail cap AND <= 48 MiB OCR/scan cap in PageRenderer!
        let mut giant_doc = Document::with_version("1.7");
        let g_pages = giant_doc.new_object_id();
        let g_stream = giant_doc.add_object(Stream::new(lopdf::Dictionary::new(), Vec::new()));
        let g_page = giant_doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => g_pages,
            "MediaBox" => vec![0.into(), 0.into(), 14_400.into(), 14_400.into()],
            "Resources" => lopdf::Dictionary::new(),
            "Contents" => g_stream,
        });
        giant_doc.objects.insert(
            g_pages,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![g_page.into()], "Count" => 1 }),
        );
        let g_cat = giant_doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => g_pages });
        giant_doc.trailer.set("Root", g_cat);
        let mut giant_bytes = Vec::new();
        giant_doc.save_to(&mut giant_bytes).unwrap();

        let thumb_bmp = PageRenderer::render_full_page_pdf_bytes(&giant_bytes, 0, 3.6).unwrap();
        assert!(
            thumb_bmp.byte_len() <= 2 * 1024 * 1024,
            "R3-M3 failure: giant thumbnail RGBA allocated {} bytes (> 2 MiB cap due to 0.15 scale floor)!",
            thumb_bmp.byte_len()
        );
        let ocr_bmp = PageRenderer::render_full_page_pdf_bytes(&giant_bytes, 0, 200.0).unwrap();
        assert!(
            ocr_bmp.byte_len() <= 48 * 1024 * 1024,
            "R3-M3 failure: giant 200-DPI OCR render allocated {} bytes (> 48 MiB safety cap)!",
            ocr_bmp.byte_len()
        );
    }

    #[test]
    fn test_joint_audit_unverified_unicode_scan_overflow_indirect_contents_and_text_state() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);

        // 1. Malformed CMap UTF-8 slicing safety (`xobjects.rs:782`): invalid raw bytes MUST NOT panic!
        let mut bad_cmap = b"1 beginbfchar <0001> <0041".to_vec();
        bad_cmap.extend_from_slice(&[0xFF, 0xFE, b'1', b'2', b'3', b'4', b'>']);
        bad_cmap.extend_from_slice(b" endbfchar");

        // 2. B3: Identity-H without `/ToUnicode` AND custom `/Differences` without `/ToUnicode`
        // MUST NOT be granted `NativeEditable`!
        let mut doc_b3 = Document::with_version("1.7");
        let pages_b3 = doc_b3.new_object_id();
        let bad_tu_id = doc_b3.add_object(Stream::new(lopdf::Dictionary::new(), bad_cmap));
        let cid_desc = doc_b3.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "CIDFontType2",
            "BaseFont" => "CustomSubset", "DW" => 1000,
        });
        let f_ident_no_tu = doc_b3.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type0",
            "BaseFont" => "CustomSubset", "Encoding" => "Identity-H",
            "DescendantFonts" => vec![cid_desc.into()],
        });
        let f_diff_no_tu = doc_b3.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "CustomDiffFont",
            "FirstChar" => 65, "LastChar" => 66, "Widths" => vec![600.into(), 600.into()],
            "Encoding" => dictionary! {
                "Type" => "Encoding",
                "Differences" => vec![65.into(), Object::Name(b"bullet".to_vec())],
            },
            "ToUnicode" => bad_tu_id,
        });
        let res_b3 = doc_b3.add_object(dictionary! {
            "Font" => dictionary! { "FID" => f_ident_no_tu, "FDF" => f_diff_no_tu }
        });
        let s1 = doc_b3.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["FID".into(), 12.into()]),
                    Operation::new("Td", vec![60.into(), 720.into()]),
                    Operation::new("Tj", vec![Object::String(vec![0x00, 0x03, 0x00, 0x04], lopdf::StringFormat::Hexadecimal)]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let s2 = doc_b3.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["FDF".into(), 12.into()]),
                    Operation::new("Td", vec![60.into(), 660.into()]),
                    Operation::new("Tj", vec![Object::string_literal("AB")]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        // M12: Indirectly referenced `/Contents` array (`15 0 R -> [s1, s2]`)!
        let indirect_contents_arr = doc_b3.add_object(Object::Array(vec![s1.into(), s2.into()]));
        let p_b3 = doc_b3.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_b3,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_b3,
            "Contents" => indirect_contents_arr,
        });
        doc_b3.objects.insert(
            pages_b3,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![p_b3.into()], "Count" => 1 }),
        );
        let cat_b3 = doc_b3.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_b3 });
        doc_b3.trailer.set("Root", cat_b3);

        let ip_b3 = interpret_page(&doc_b3, 0).expect("M12 failure: indirect /Contents array failed to interpret!");
        assert!(
            ip_b3.glyphs.len() >= 4,
            "M12 failure: indirect /Contents array did not read both content streams!"
        );
        let blks_b3 = crate::content::reconstruct_paragraphs(&ip_b3, LayoutGranularity::Paragraph, 1);
        for blk in &blks_b3 {
            assert_eq!(
                blk.capability,
                crate::document::EditCapability::ManualRegionOnly,
                "B3 failure: font without verified Unicode decoding was granted {:?} instead of ManualRegionOnly!",
                blk.capability
            );
        }

        // 3. B2: 1-line scan block edited to 3 overflowing lines MUST NOT silently crop lines 2 & 3 on save!
        let tight_rect = RectPt::new(60.0, 100.0, 260.0, 118.0);
        let tight_geom = ParagraphGeometry::from_page_rect(tight_rect);
        let mut scan_doc = Document::with_version("1.7");
        let sp_pages = scan_doc.new_object_id();
        let white_img = scan_doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 200, "Height" => 200,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            vec![248u8; 200 * 200 * 3],
        ));
        let sp_res = scan_doc.add_object(dictionary! { "XObject" => dictionary! { "Im0" => white_img } });
        let sp_c = scan_doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("q", vec![]),
                    Operation::new("cm", vec![595.into(), 0.into(), 0.into(), 842.into(), 0.into(), 0.into()]),
                    Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
                    Operation::new("Q", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let sp_p = scan_doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => sp_pages,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => sp_res, "Contents" => sp_c,
        });
        scan_doc.objects.insert(
            sp_pages,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![sp_p.into()], "Count" => 1 }),
        );
        let sp_cat = scan_doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => sp_pages });
        scan_doc.trailer.set("Root", sp_cat);
        let mut raw_scan = Vec::new();
        scan_doc.save_to(&mut raw_scan).unwrap();

        let multiline_content = BlockContent::Text {
            spans: vec![RichSpan {
                text: "第一行扫描内容\n第二行超出原框\n第三行绝不裁剪".to_string(),
                font_family: "SimHei".to_string(),
                font_size_pt: 14.0,
                color: ColorRgba::rgb(18, 18, 18),
                bold: true,
                italic: false,
            }],
            line_height_factor: 1.35,
            alignment: TextAlignment::Left,
            auto_shrink: false,
        };
        let sess_b2 = DocumentSession::new(
            DocumentId(401),
            raw_scan,
            vec![crate::document::EditableBlock {
                id: crate::document::BlockId(1),
                engine: crate::document::BlockEngineKind::ScannedImage,
                capability: crate::document::EditCapability::ScanEditable,
                source: crate::document::SourceAnchor::ScanRegion {
                    page_index: 0,
                    original_bounds: tight_rect,
                    hidden_ocr_glyph_ids: Vec::new(),
                    ocr_confidence: 0.99,
                },
                original_content: BlockContent::Deleted,
                original_geometry: tight_geom,
                current: multiline_content,
                geometry: tight_geom,
                scan_params: crate::document::ScanRepairParams {
                    scan_realism: 0.0,
                    ..Default::default()
                },
                synthesized_patch: None,
                z_order: 1,
                dirty: true,
                version: 1,
            }],
        );
        let saved_b2 =
            materialize_revision(&sess_b2, sess_b2.current_revision(), &mut catalog, None).unwrap();
        let bmp_b2 = PageRenderer::render_full_page_pdf_bytes(&saved_b2, 0, 72.0).unwrap();
        let mut third_line_dark_px = 0usize;
        for y in 136..162 {
            for x in 60..220 {
                let idx = ((y * bmp_b2.width + x) * 4) as usize;
                if bmp_b2.pixels[idx] < 120 {
                    third_line_dark_px += 1;
                }
            }
        }
        assert!(
            third_line_dark_px > 20,
            "B2 failure: 3rd line of overflowing scan replacement was silently cropped on save! dark_px={third_line_dark_px}"
        );

        // 4. B4: Huge paragraph rasterization at 288 DPI MUST obey <= 4096 side & <= 16 MiB RGBA budget!
        let huge_spans = vec![RichSpan {
            text: "超长多行粘贴测试\n".repeat(120),
            font_family: "SimSun".to_string(),
            font_size_pt: 16.0,
            color: ColorRgba::BLACK,
            bold: false,
            italic: false,
        }];
        let huge_lay = crate::typography::shape_paragraph(
            &mut catalog,
            &huge_spans,
            RectPt::new(0.0, 0.0, 1600.0, 3200.0),
            1.4,
            TextAlignment::Left,
        );
        let huge_rgba =
            crate::scan::rasterize_layout_to_rgba(&mut catalog, &huge_lay, 288.0, 0.0, 1);
        assert!(
            huge_rgba.width() <= 4096 && huge_rgba.height() <= 4096,
            "B4 failure: paragraph texture dimensions {}x{} exceeded 4096 GPU side cap!",
            huge_rgba.width(),
            huge_rgba.height()
        );
        assert!(
            huge_rgba.as_raw().len() <= 16 * 1024 * 1024,
            "B4 failure: paragraph RGBA buffer allocated {} bytes (> 16 MiB budget)!",
            huge_rgba.as_raw().len()
        );
    }

    #[test]
    fn test_r2_release_gates_scan_scale_under_budget_auto_decrypt_and_repeated_contents() {
        let mut catalog = FontCatalog::load_essential_system_fonts(None);

        // 1. R2-B2: Real RC4-128 encrypted PDF with EMPTY user password `""` and owner password `"owner-secret"`
        // (`lopdf::load_mem` auto-decrypts it -> `open_pdf_session` MUST still detect `was_unlocked == true`!)
        let mut enc_doc = Document::load_mem(&build_colored_card_pdf()).unwrap();
        enc_doc.trailer.set(
            "ID",
            vec![
                Object::String(b"0123456789abcdef".to_vec(), lopdf::StringFormat::Literal),
                Object::String(b"0123456789abcdef".to_vec(), lopdf::StringFormat::Literal),
            ],
        );
        let enc_state = lopdf::EncryptionState::try_from(lopdf::EncryptionVersion::V2 {
            document: &enc_doc,
            owner_password: "owner-secret",
            user_password: "",
            key_length: 128,
            permissions: lopdf::Permissions::PRINTABLE,
        })
        .unwrap();
        enc_doc.encrypt(&enc_state).unwrap();
        let mut enc_bytes = Vec::new();
        enc_doc.save_to(&mut enc_bytes).unwrap();

        let (_, _, was_unlocked) =
            open_pdf_session(DocumentId(501), enc_bytes, None, LayoutGranularity::Paragraph)
                .unwrap();
        assert!(
            was_unlocked,
            "R2-B2 failure: automatic lopdf decryption of empty-user-password PDF was NOT detected (`was_unlocked == false`)!"
        );

        // 2. R2-B3: Indirect `/Contents` array with REPEATED stream reference `[s_draw1, s_box, s_shift, s_box, s_txt]`!
        // Editing `s_txt` MUST preserve BOTH drawn occurrences of `s_box` (`y_pdf = 740` AND `y_pdf = 440`)!
        let mut rep_doc = Document::with_version("1.7");
        let rep_pages = rep_doc.new_object_id();
        let f_rep = rep_doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let res_rep = rep_doc.add_object(dictionary! { "Font" => dictionary! { "F1" => f_rep } });
        let s_box = rep_doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("q", vec![]),
                    Operation::new("rg", vec![0.1.into(), 0.1.into(), 0.1.into()]),
                    Operation::new("re", vec![80.into(), 720.into(), 120.into(), 40.into()]),
                    Operation::new("f", vec![]),
                    Operation::new("Q", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let s_shift = rep_doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![Operation::new(
                    "cm",
                    vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), (-300).into()],
                )],
            }
            .encode()
            .unwrap(),
        ));
        let s_txt = rep_doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![80.into(), 500.into()]),
                    Operation::new("Tj", vec![Object::string_literal("EditMeOnly")]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let indirect_rep_arr = rep_doc.add_object(Object::Array(vec![
            s_box.into(),
            s_shift.into(),
            s_box.into(),
            s_txt.into(),
        ]));
        let p_rep = rep_doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => rep_pages,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_rep, "Contents" => indirect_rep_arr,
        });
        rep_doc.objects.insert(
            rep_pages,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![p_rep.into()], "Count" => 1 }),
        );
        let cat_rep = rep_doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => rep_pages });
        rep_doc.trailer.set("Root", cat_rep);
        let mut raw_rep = Vec::new();
        rep_doc.save_to(&mut raw_rep).unwrap();

        let (mut sess_rep, _, _) =
            open_pdf_session(DocumentId(502), raw_rep, None, LayoutGranularity::Paragraph).unwrap();
        let bid_rep = sess_rep.blocks_on_page(0)[0].id;
        let geom_rep = sess_rep.block(bid_rep).unwrap().geometry;
        sess_rep.commit_block_edit(
            bid_rep,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "UpdatedText".to_string(),
                    font_family: "Arial".to_string(),
                    font_size_pt: 12.0,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.3,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            geom_rep,
            None,
        );
        let out_rep =
            materialize_revision(&sess_rep, sess_rep.current_revision(), &mut catalog, None)
                .unwrap();
        let bmp_rep = PageRenderer::render_full_page_pdf_bytes(&out_rep, 0, 72.0).unwrap();
        // First box at PDF y=720..760 -> page y = 82..122; second box shifted -300 -> PDF y=420..460 -> page y = 382..422!
        let idx_top = ((100 * bmp_rep.width + 120) * 4) as usize;
        let idx_bot = ((400 * bmp_rep.width + 120) * 4) as usize;
        assert!(
            bmp_rep.pixels[idx_top] < 60 && bmp_rep.pixels[idx_bot] < 60,
            "R2-B3 failure: second occurrence of repeated /Contents stream vanished! top_r={}, bot_r={}",
            bmp_rep.pixels[idx_top],
            bmp_rep.pixels[idx_bot]
        );

        // 2b. R2-B3 (text-bearing repeated stream CoW): `/Contents [s_label, s_shift_lbl, s_label]`
        // Editing the SECOND occurrence of `s_label` MUST leave the FIRST occurrence untouched!
        let mut rep_txt_doc = Document::with_version("1.7");
        let rt_pages = rep_txt_doc.new_object_id();
        let f_rt = rep_txt_doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let res_rt = rep_txt_doc.add_object(dictionary! { "Font" => dictionary! { "F1" => f_rt } });
        let s_label = rep_txt_doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![80.into(), 720.into()]),
                    Operation::new("Tj", vec![Object::string_literal("RepeatedLabel")]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let s_shift_lbl = rep_txt_doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![Operation::new(
                    "cm",
                    vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), (-250).into()],
                )],
            }
            .encode()
            .unwrap(),
        ));
        let p_rt = rep_txt_doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => rt_pages,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_rt,
            "Contents" => vec![s_label.into(), s_shift_lbl.into(), s_label.into()],
        });
        rep_txt_doc.objects.insert(
            rt_pages,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![p_rt.into()], "Count" => 1 }),
        );
        let cat_rt = rep_txt_doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => rt_pages });
        rep_txt_doc.trailer.set("Root", cat_rt);
        let mut raw_rt = Vec::new();
        rep_txt_doc.save_to(&mut raw_rt).unwrap();

        let (mut sess_rt, _, _) =
            open_pdf_session(DocumentId(504), raw_rt, None, LayoutGranularity::Paragraph).unwrap();
        let blks_rt = sess_rt.blocks_on_page(0);
        assert_eq!(
            blks_rt.len(),
            2,
            "R2-B3 failure: expected 2 independent blocks for repeated text-bearing stream!"
        );
        let second_bid = blks_rt[1].id;
        let second_geom = blks_rt[1].geometry;
        sess_rt.commit_block_edit(
            second_bid,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "SecondCopyEdited".to_string(),
                    font_family: "Arial".to_string(),
                    font_size_pt: 12.0,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.3,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            second_geom,
            None,
        );
        let out_rt =
            materialize_revision(&sess_rt, sess_rt.current_revision(), &mut catalog, None)
                .unwrap();
        let rt_reloaded = Document::load_mem(&out_rt).unwrap();
        let rt_ip = interpret_page(&rt_reloaded, 0).unwrap();
        let rt_text: String = rt_ip.glyphs.iter().map(|g| g.unicode.as_str()).collect();
        assert!(
            rt_text.contains("RepeatedLabel") && rt_text.contains("SecondCopyEdited"),
            "R2-B3 failure: editing 2nd occurrence of repeated text stream corrupted 1st occurrence! text={rt_text}"
        );

        // 3. R2-B1, R2-M5 & R3-M2: Genuine 216-DPI (`2700 x 4200` on `900 x 1400 pt`) scan paragraph
        // demonstrably triggers raster budget downscaling (`pixels_per_point < 3.0`), yet MUST preserve
        // physical glyph coordinates in the composited PDF!
        let mut big_scan = Document::with_version("1.7");
        let bs_pages = big_scan.new_object_id();
        let mut flate_enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut flate_enc, &vec![250u8; 2700 * 4200]).unwrap();
        let compressed_gray = flate_enc.finish().unwrap();
        let bs_im = big_scan.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 2700, "Height" => 4200,
                "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
                "Filter" => "FlateDecode",
            },
            compressed_gray,
        ));
        let bs_res = big_scan.add_object(dictionary! { "XObject" => dictionary! { "ImBig" => bs_im } });
        let bs_c = big_scan.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("q", vec![]),
                    Operation::new("cm", vec![900.into(), 0.into(), 0.into(), 1400.into(), 0.into(), 0.into()]),
                    Operation::new("Do", vec![Object::Name(b"ImBig".to_vec())]),
                    Operation::new("Q", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let bs_p = big_scan.add_object(dictionary! {
            "Type" => "Page", "Parent" => bs_pages,
            "MediaBox" => vec![0.into(), 0.into(), 900.into(), 1400.into()],
            "Resources" => bs_res, "Contents" => bs_c,
        });
        big_scan.objects.insert(
            bs_pages,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![bs_p.into()], "Count" => 1 }),
        );
        let bs_cat = big_scan.add_object(dictionary! { "Type" => "Catalog", "Pages" => bs_pages });
        big_scan.trailer.set("Root", bs_cat);
        let mut raw_bs = Vec::new();
        big_scan.save_to(&mut raw_bs).unwrap();

        // Paragraph box spans y = 100..1300 (height = 1200 pt, width = 800 pt), with 28 blank lines then dark ink at bottom (~y = 1007 pt)!
        // At 216 DPI (`3.0 px/pt`), unbudgeted bitmap would be `2400 x 3600 = 8.64M px > 4.19M px`,
        // forcing `clamp_paragraph_raster_dpi` to reduce `pixels_per_point` below `2.2`!
        let big_rect = RectPt::new(50.0, 100.0, 850.0, 1300.0);
        let big_geom = ParagraphGeometry::from_page_rect(big_rect);
        let mut bottom_heavy_txt = "\n".repeat(28);
        bottom_heavy_txt.push_str("底部物理位置保持不缩小验证██████████");
        let bs_spans = vec![RichSpan {
            text: bottom_heavy_txt.clone(),
            font_family: "SimHei".to_string(),
            font_size_pt: 24.0,
            color: ColorRgba::rgb(10, 10, 10),
            bold: true,
            italic: false,
        }];
        let bs_probe_lay = crate::typography::shape_paragraph(
            &mut catalog,
            &bs_spans,
            big_geom.local_bounds,
            1.35,
            TextAlignment::Left,
        );
        let bs_probe_raster = crate::scan::rasterize_layout_with_scale(
            &mut catalog,
            &bs_probe_lay,
            216.0,
            0.0,
            1,
            crate::scan::MAX_PARAGRAPH_TEXTURE_SIDE,
        );
        assert!(
            bs_probe_raster.pixels_per_point < 2.2,
            "R3-M2 precondition failure: expected budget downscaling (< 2.2 px/pt vs 3.0 requested), got {}",
            bs_probe_raster.pixels_per_point
        );

        let sess_bs = DocumentSession::new(
            DocumentId(503),
            raw_bs,
            vec![crate::document::EditableBlock {
                id: crate::document::BlockId(1),
                engine: crate::document::BlockEngineKind::ScannedImage,
                capability: crate::document::EditCapability::ScanEditable,
                source: crate::document::SourceAnchor::ScanRegion {
                    page_index: 0,
                    original_bounds: RectPt::new(50.0, 100.0, 200.0, 130.0),
                    hidden_ocr_glyph_ids: Vec::new(),
                    ocr_confidence: 0.99,
                },
                original_content: BlockContent::Deleted,
                original_geometry: big_geom,
                current: BlockContent::Text {
                    spans: bs_spans,
                    line_height_factor: 1.35,
                    alignment: TextAlignment::Left,
                    auto_shrink: false,
                },
                geometry: big_geom,
                scan_params: crate::document::ScanRepairParams {
                    scan_realism: 0.0,
                    ..Default::default()
                },
                synthesized_patch: None,
                z_order: 1,
                dirty: true,
                version: 1,
            }],
        );
        let out_bs =
            materialize_revision(&sess_bs, sess_bs.current_revision(), &mut catalog, None).unwrap();
        let bmp_bs = PageRenderer::render_full_page_pdf_bytes(&out_bs, 0, 72.0).unwrap();
        // 28 newlines * (24 * 1.35 = 32.4 pt) = 907 pt local -> page y = 100 + 907 = ~1007 pt!
        // Without bilinear scaling by `src_scale`, ink would shrink up around page y ~ 710 pt instead of 975..1075 pt!
        let mut dark_at_intended_bottom = 0usize;
        for y in 975..1075 {
            for x in 50..500 {
                let idx = ((y * bmp_bs.width + x) * 4) as usize;
                if bmp_bs.pixels[idx] < 120 {
                    dark_at_intended_bottom += 1;
                }
            }
        }
        assert!(
            dark_at_intended_bottom > 30,
            "R2-B1 failure: budget-clamped scan paragraph shrunk physically instead of landing at y=975..1075! dark_px={dark_at_intended_bottom}"
        );

        // R3-U2: Small reported device cap (< 64) MUST be respected without raising to 64!
        let tiny_cap = crate::scan::rasterize_layout_with_scale(
            &mut catalog,
            &bs_probe_lay,
            72.0,
            0.0,
            1,
            32,
        );
        assert!(
            tiny_cap.image.width() <= 32 && tiny_cap.image.height() <= 32,
            "R3-U2 failure: reported max_side=32 was raised to {}x{}!",
            tiny_cap.image.width(),
            tiny_cap.image.height()
        );

        // R2-M5 extreme 300,000 x 300,000 pt box check
        let extreme_lay = crate::typography::shape_paragraph(
            &mut catalog,
            &[RichSpan {
                text: "A".to_string(),
                font_family: "Arial".to_string(),
                font_size_pt: 12.0,
                color: ColorRgba::BLACK,
                bold: false,
                italic: false,
            }],
            RectPt::new(0.0, 0.0, 300_000.0, 300_000.0),
            1.2,
            TextAlignment::Left,
        );
        let extreme_rgba =
            crate::scan::rasterize_layout_to_rgba(&mut catalog, &extreme_lay, 72.0, 0.0, 1);
        assert!(
            extreme_rgba.as_raw().len() <= 16 * 1024 * 1024,
            "R2-M5 failure: extreme 300,000pt paragraph allocated {} bytes (> 16 MiB cap) due to minimum scale floor!",
            extreme_rgba.as_raw().len()
        );

        // 4. R2-M6: Hidden `Tr=3` OCR layer using `Identity-H` WITHOUT `/ToUnicode` over a raster image
        // MUST NOT be trusted as `ScanEditable` with garbage CID characters — it MUST downgrade to `ManualRegionOnly`!
        let mut hid_doc = Document::with_version("1.7");
        let hid_pages = hid_doc.new_object_id();
        let hid_im = hid_doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 200, "Height" => 100,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            vec![245u8; 200 * 100 * 3],
        ));
        let hid_cid = hid_doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "CIDFontType2",
            "BaseFont" => "NoUnicodeOCR", "DW" => 1000,
        });
        let hid_f = hid_doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type0",
            "BaseFont" => "NoUnicodeOCR", "Encoding" => "Identity-H",
            "DescendantFonts" => vec![hid_cid.into()],
        });
        let hid_res = hid_doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im0" => hid_im },
            "Font" => dictionary! { "F0" => hid_f },
        });
        let hid_c = hid_doc.add_object(Stream::new(
            lopdf::Dictionary::new(),
            Content {
                operations: vec![
                    Operation::new("q", vec![]),
                    Operation::new("cm", vec![595.into(), 0.into(), 0.into(), 842.into(), 0.into(), 0.into()]),
                    Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
                    Operation::new("Q", vec![]),
                    Operation::new("BT", vec![]),
                    Operation::new("Tr", vec![3.into()]),
                    Operation::new("Tf", vec!["F0".into(), 14.into()]),
                    Operation::new("Td", vec![80.into(), 700.into()]),
                    Operation::new(
                        "Tj",
                        vec![Object::String(vec![0x00, 0x41, 0x00, 0x42], lopdf::StringFormat::Hexadecimal)],
                    ),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let hid_p = hid_doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => hid_pages,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => hid_res, "Contents" => hid_c,
        });
        hid_doc.objects.insert(
            hid_pages,
            Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![hid_p.into()], "Count" => 1 }),
        );
        let hid_cat = hid_doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => hid_pages });
        hid_doc.trailer.set("Root", hid_cat);
        let ip_hid = interpret_page(&hid_doc, 0).unwrap();
        let blks_hid = crate::content::reconstruct_paragraphs(&ip_hid, LayoutGranularity::Paragraph, 1);
        assert_eq!(blks_hid.len(), 1);
        assert_eq!(
            blks_hid[0].capability,
            crate::document::EditCapability::ManualRegionOnly,
            "R2-M6 failure: unverified Identity-H hidden OCR layer bypassed Unicode check as {:?}!",
            blks_hid[0].capability
        );

        // 5. R2-M7: Ink sampler on a certificate crop containing dark text + bright red official seal
        // MUST pick the neutral dark text ink rather than skewing red!
        let mut cert_crop = image::RgbImage::from_pixel(120, 40, image::Rgb([246, 245, 240]));
        // Neutral dark text pixels (~3% of crop: 144 pixels)
        for y in 14..22 {
            for x in 15..33 {
                cert_crop.put_pixel(x, y, image::Rgb([28, 30, 34]));
            }
        }
        // Larger bright red seal overlap (~8% of crop: 384 pixels)
        for y in 8..24 {
            for x in 70..94 {
                cert_crop.put_pixel(x, y, image::Rgb([210, 28, 28]));
            }
        }
        let sampled = crate::scan::sample_deep_ink_and_paper(&cert_crop);
        assert!(
            sampled.ink_color.r < 90 && sampled.ink_color.r.abs_diff(sampled.ink_color.b) < 35,
            "R2-M7 failure: red official seal polluted sampled text ink color: {:?}",
            sampled.ink_color
        );
    }

    #[test]
    fn test_codex_m4_older_save_superseded_even_when_newer_save_fails() {
        let dir = std::env::temp_dir().join(format!("pdf_codex_m4_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("m4_dest.pdf");

        let raw_pdf = build_colored_card_pdf();
        let (mut sess_valid, _, _) =
            open_pdf_session(DocumentId(701), raw_pdf.clone(), None, LayoutGranularity::Paragraph)
                .unwrap();
        let bid = sess_valid.blocks_on_page(0)[0].id;
        let geom = sess_valid.block(bid).unwrap().geometry;
        sess_valid.commit_block_edit(
            bid,
            BlockContent::Text {
                spans: vec![RichSpan {
                    text: "OLD-SEQ1".into(),
                    font_family: "Helvetica".into(),
                    font_size_pt: 14.0,
                    color: ColorRgba::BLACK,
                    bold: false,
                    italic: false,
                }],
                line_height_factor: 1.2,
                alignment: TextAlignment::Left,
                auto_shrink: false,
            },
            geom,
            None,
        );

        // Corrupt session (fails during materialization) for newer Seq 2
        let sess_fail = DocumentSession::new(DocumentId(701), b"NOT_A_PDF".to_vec(), Vec::new());

        let coord = Arc::new(SaveCoordinator::new());
        let seq1 = coord.allocate_request_seq();
        let seq2 = coord.allocate_request_seq();
        assert!(seq2 > seq1);

        // Simulate Seq 2 failing FIRST (e.g. validation/materialization error on newer save)
        let r2 = coord.save_session_with_seq(seq2, sess_fail, &dest, None);
        assert!(r2.is_err(), "Newer Seq 2 should fail on invalid PDF bytes");

        // Now older Seq 1 arrives late; it MUST be rejected as SupersededSave and NEVER write `dest`!
        let r1 = coord.save_session_with_seq(seq1, sess_valid.clone(), &dest, None);
        assert!(
            matches!(r1, Err(PdfCoreError::SupersededSave)),
            "M4 regression: older Seq 1 succeeded or returned wrong error after newer Seq 2 failed: {r1:?}"
        );
        assert!(
            !dest.exists(),
            "M4 regression: older Seq 1 wrote file to disk after newer Seq 2 failed!"
        );

        // A brand-new Seq 3 MUST still succeed cleanly!
        let seq3 = coord.allocate_request_seq();
        let r3 = coord.save_session_with_seq(seq3, sess_valid, &dest, None);
        assert!(r3.is_ok(), "Seq 3 should succeed after Seq 2 failed: {r3:?}");
        assert!(validate_pdf_bytes(&fs::read(&dest).unwrap()).is_ok());

        // Also test begin_inflight_save_guard synchronously flips has_inflight_saves()
        assert!(!coord.has_inflight_saves());
        let guard = coord.begin_inflight_save_guard();
        assert!(coord.has_inflight_saves());
        drop(guard);
        assert!(!coord.has_inflight_saves());

        let _ = fs::remove_dir_all(&dir);
    }
}
