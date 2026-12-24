use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::SystemTime;

use uuid::Uuid;

use crate::document::{DocumentSession, RevisionId};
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
    pub saved_revision: RevisionId,
    pub new_fingerprint: FileFingerprint,
    pub bytes_written: usize,
}

struct PendingSave {
    session: DocumentSession,
    expected_baseline: Option<FileFingerprint>,
}

#[derive(Default)]
struct SlotState {
    writing: bool,
    latest_written_rev: Option<RevisionId>,
    latest_outcome: Option<std::result::Result<SaveOutcome, String>>,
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

fn execute_atomic_write(
    session: &DocumentSession,
    target_path: &Path,
    expected_baseline: Option<FileFingerprint>,
) -> Result<SaveOutcome> {
    if let Some(expected) = expected_baseline {
        if target_path.exists() {
            if let Some(actual) = FileFingerprint::from_path(target_path) {
                if actual != expected {
                    return Err(PdfCoreError::ExternalModification);
                }
            }
        }
    }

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
        saved_revision: rev,
        new_fingerprint: new_fp,
        bytes_written: pdf_bytes.len(),
    })
}

#[derive(Default)]
pub struct SaveCoordinator {
    slots: Mutex<HashMap<PathBuf, Arc<DestinationSlot>>>,
    inflight_count: AtomicUsize,
}

impl SaveCoordinator {
    pub fn new() -> Self {
        Self::default()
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
        let key = normalize_dest_key(target_path);
        let slot = {
            let mut map = self.slots.lock().unwrap();
            map.entry(key).or_default().clone()
        };

        let req_rev = session_snapshot.current_revision();
        let mut guard = slot.state.lock().unwrap();

        // Never overwrite an already-written newer revision on the same DocumentId!
        if !guard.writing {
            if let Some(written_rev) = guard.latest_written_rev {
                if written_rev > req_rev {
                    if let Some(Ok(prev_ok)) = &guard.latest_outcome {
                        return Ok(prev_ok.clone());
                    }
                }
            }
        }

        if guard.writing {
            // Coalesce onto pending slot if this request is newer or equal
            let replace_pending = guard
                .pending
                .as_ref()
                .map(|p| req_rev >= p.session.current_revision())
                .unwrap_or(true);
            if replace_pending {
                guard.pending = Some(PendingSave {
                    session: session_snapshot,
                    expected_baseline,
                });
            }
            while guard.writing || guard.pending.is_some() {
                guard = slot.cv.wait(guard).unwrap();
            }
            return match &guard.latest_outcome {
                Some(Ok(ok)) => Ok(ok.clone()),
                Some(Err(msg)) => Err(PdfCoreError::Parse(msg.clone())),
                None => Err(PdfCoreError::Parse("Save coordinator empty outcome".into())),
            };
        }

        guard.writing = true;
        self.inflight_count.fetch_add(1, Ordering::SeqCst);
        let mut cur_job = PendingSave {
            session: session_snapshot,
            expected_baseline,
        };
        drop(guard);

        loop {
            let res = execute_atomic_write(
                &cur_job.session,
                target_path,
                cur_job.expected_baseline,
            );

            let mut guard = slot.state.lock().unwrap();
            match &res {
                Ok(outcome) => {
                    guard.latest_written_rev = Some(outcome.saved_revision);
                    guard.latest_outcome = Some(Ok(outcome.clone()));
                }
                Err(err) => {
                    guard.latest_outcome = Some(Err(err.to_string()));
                }
            }

            if let Some(mut next_pending) = guard.pending.take() {
                // Only write `next_pending` if it is at least as recent as what we just wrote
                let should_run = guard
                    .latest_written_rev
                    .map(|written| next_pending.session.current_revision() >= written)
                    .unwrap_or(true);
                if should_run {
                    if let Ok(outcome) = &res {
                        if next_pending.expected_baseline.is_none() {
                            next_pending.expected_baseline = Some(outcome.new_fingerprint);
                        }
                    }
                    cur_job = next_pending;
                    drop(guard);
                    continue;
                }
            }

            guard.writing = false;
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
        let barrier = Arc::new(Barrier::new(2));

        let c1 = coord.clone();
        let b1 = barrier.clone();
        let p1 = dest_pdf.clone();
        let t_older = thread::spawn(move || {
            b1.wait();
            c1.save_session_to_path(snap_older, &p1, baseline)
        });

        let c2 = coord.clone();
        let b2 = barrier.clone();
        let p2 = dest_pdf.clone();
        let t_newer = thread::spawn(move || {
            b2.wait();
            thread::sleep(std::time::Duration::from_millis(5));
            c2.save_session_to_path(snap_newer, &p2, None)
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
}
