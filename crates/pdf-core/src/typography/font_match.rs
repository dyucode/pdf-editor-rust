use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cosmic_text::{fontdb, FontSystem};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FontFaceKey {
    pub source_hash: [u8; 32],
    pub face_index: u32,
}

#[derive(Debug, Clone)]
pub struct FontFaceEntry {
    pub key: FontFaceKey,
    pub fontdb_id: fontdb::ID,
    pub family_name: String,
    pub postscript_name: String,
    pub display_label: String,
    pub raw_bytes: Arc<[u8]>,
    pub face_index: u32,
    pub supports_cjk: bool,
    pub is_serif: bool,
    pub is_monospace: bool,
    pub bold: bool,
    pub italic: bool,
    pub embedding_allowed: bool,
    pub units_per_em: u16,
    pub ascender: i16,
    pub descender: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontMatchQuality {
    ExactMatch,
    ApproximateSubstitution,
}

#[derive(Debug, Clone)]
pub struct FontMatchResult {
    pub face_key: FontFaceKey,
    pub family_name: String,
    pub display_label: String,
    pub quality: FontMatchQuality,
    pub confidence: f32,
}

pub struct FontCatalog {
    pub font_system: FontSystem,
    pub faces: HashMap<FontFaceKey, FontFaceEntry>,
    pub by_fontdb_id: HashMap<fontdb::ID, FontFaceKey>,
    pub ordered_keys: Vec<FontFaceKey>,
}

fn candidate_system_font_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(target_os = "windows")]
    {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
        let sys_fonts = PathBuf::from(windir).join("Fonts");
        for name in [
            "msyh.ttc",
            "msyhbd.ttc",
            "simsun.ttc",
            "simhei.ttf",
            "Deng.ttf",
            "Dengb.ttf",
            "simkai.ttf",
            "simfang.ttf",
            "STZHONGS.TTF",
            "STSONG.TTF",
            "STFANGSO.TTF",
            "STKAI.TTF",
            "STXIHEI.TTF",
            "FZXBSJW.TTF",
            "simli.ttf",
            "simyou.ttf",
            "arial.ttf",
            "arialbd.ttf",
            "ariali.ttf",
            "arialbi.ttf",
            "times.ttf",
            "timesbd.ttf",
            "timesi.ttf",
            "timesbi.ttf",
            "cour.ttf",
            "courbd.ttf",
            "couri.ttf",
            "courbi.ttf",
            "georgia.ttf",
            "georgiab.ttf",
            "georgiai.ttf",
            "GARA.TTF",
            "GARABD.TTF",
            "GARAIT.TTF",
            "pala.ttf",
            "palab.ttf",
            "palai.ttf",
            "cambria.ttc",
            "cambriab.ttf",
            "calibri.ttf",
            "calibrib.ttf",
            "tahoma.ttf",
            "tahomabd.ttf",
            "verdana.ttf",
            "verdanab.ttf",
            "consola.ttf",
            "consolab.ttf",
        ] {
            let p = sys_fonts.join(name);
            if p.exists() {
                paths.push(p);
            }
        }
        if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
            let user_fonts = PathBuf::from(local_app)
                .join("Microsoft")
                .join("Windows")
                .join("Fonts");
            if let Ok(entries) = fs::read_dir(user_fonts) {
                for entry in entries.flatten().take(24) {
                    let p = entry.path();
                    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                        if matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc")
                            && fs::metadata(&p).is_ok_and(|m| m.len() <= 25 * 1024 * 1024)
                        {
                            paths.push(p);
                        }
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for p in [
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Supplemental/Songti.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/Supplemental/Kaiti.ttc",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/Times.ttc",
            "/System/Library/Fonts/Menlo.ttc",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Supplemental/Times New Roman.ttf",
            "/System/Library/Fonts/Supplemental/Courier New.ttf",
            "/System/Library/Fonts/Supplemental/Georgia.ttf",
            "/System/Library/Fonts/Supplemental/Palatino.ttc",
            "/System/Library/Fonts/Supplemental/Tahoma.ttf",
        ] {
            let pb = PathBuf::from(p);
            if pb.exists() {
                paths.push(pb);
            }
        }
    }
    paths
}

fn strip_subset_prefix(name: &str) -> &str {
    let b = name.as_bytes();
    if b.len() > 7 && b[6] == b'+' && b[..6].iter().all(|c| c.is_ascii_uppercase()) {
        &name[7..]
    } else {
        name
    }
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{2E80}'..='\u{9FFF}').contains(&c)
            || ('\u{F900}'..='\u{FAFF}').contains(&c)
            || ('\u{FF00}'..='\u{FFEF}').contains(&c)
    })
}

impl FontCatalog {
    /// Creates an isolated empty `FontCatalog` with zero OS fonts loaded (deterministic for missing-glyph tests).
    pub fn empty() -> Self {
        let db = fontdb::Database::new();
        let font_system = FontSystem::new_with_locale_and_db("zh-CN".to_string(), db);
        Self {
            font_system,
            faces: HashMap::new(),
            by_fontdb_id: HashMap::new(),
            ordered_keys: Vec::new(),
        }
    }

    pub fn load_essential_system_fonts(extra_dir: Option<&Path>) -> Self {
        let mut db = fontdb::Database::new();
        let mut files = candidate_system_font_paths();
        if let Some(dir) = extra_dir {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                        if matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc") {
                            files.push(p);
                        }
                    }
                }
            }
        }

        let mut loaded_binaries: Vec<[u8; 32]> = Vec::new();
        for path in files {
            if let Ok(bytes) = fs::read(&path) {
                let mut hasher = Sha256::new();
                hasher.update(&bytes);
                let hash: [u8; 32] = hasher.finalize().into();
                if loaded_binaries.contains(&hash) {
                    continue;
                }
                db.load_font_source(fontdb::Source::Binary(Arc::new(bytes)));
                loaded_binaries.push(hash);
            }
        }

        if loaded_binaries.is_empty() {
            db.load_system_fonts();
        }

        let mut faces = HashMap::new();
        let mut by_fontdb_id = HashMap::new();
        let mut ordered_keys = Vec::new();

        // Snapshot face infos from fontdb and inspect metrics via ttf-parser
        let face_snapshots: Vec<(
            fontdb::ID,
            u32,
            String,
            String,
            bool,
            bool,
            bool,
            Option<Arc<[u8]>>,
        )> = db
            .faces()
            .map(|f| {
                let fam = f
                    .families
                    .first()
                    .map(|(n, _)| n.clone())
                    .unwrap_or_else(|| f.post_script_name.clone());
                let raw_opt: Option<Arc<[u8]>> = match &f.source {
                    fontdb::Source::Binary(b) => {
                        let slice: &[u8] = (**b).as_ref();
                        Some(Arc::from(slice))
                    }
                    fontdb::Source::File(p) => fs::read(p).ok().map(|v| Arc::from(v.into_boxed_slice())),
                    fontdb::Source::SharedFile(_, b) => {
                        let slice: &[u8] = (**b).as_ref();
                        Some(Arc::from(slice))
                    }
                };
                (
                    f.id,
                    f.index,
                    fam,
                    f.post_script_name.clone(),
                    f.weight.0 >= 600,
                    f.style != fontdb::Style::Normal,
                    f.monospaced,
                    raw_opt,
                )
            })
            .collect();

        let mut has_yahei = false;
        let mut has_simsun = false;

        for (fid, index, family_name, ps_name, bold, italic, monospaced, raw_opt) in face_snapshots
        {
            let Some(raw_bytes) = raw_opt else {
                continue;
            };
            let Ok(parsed) = ttf_parser::Face::parse(&raw_bytes, index) else {
                continue;
            };
            // Skip CFF2 or outline-less bitmap faces so subsetter always succeeds
            let has_glyf = parsed
                .raw_face()
                .table(ttf_parser::Tag::from_bytes(b"glyf"))
                .is_some();
            let has_cff = parsed
                .raw_face()
                .table(ttf_parser::Tag::from_bytes(b"CFF "))
                .is_some();
            if !has_glyf && !has_cff {
                continue;
            }

            let mut hasher = Sha256::new();
            hasher.update(&raw_bytes);
            let source_hash: [u8; 32] = hasher.finalize().into();
            let key = FontFaceKey {
                source_hash,
                face_index: index,
            };

            let supports_cjk =
                parsed.glyph_index('中').is_some() && parsed.glyph_index('国').is_some();
            let lower_fam = family_name.to_ascii_lowercase();
            let lower_ps = ps_name.to_ascii_lowercase();
            if lower_fam.contains("yahei") || lower_ps.contains("yahei") {
                has_yahei = true;
            }
            if lower_fam.contains("simsun") || lower_ps.contains("simsun") {
                has_simsun = true;
            }

            let is_serif = lower_fam.contains("sun")
                || lower_fam.contains("song")
                || lower_fam.contains("times")
                || lower_fam.contains("kai")
                || lower_fam.contains("fang")
                || lower_fam.contains("georgia")
                || lower_fam.contains("garamond")
                || lower_fam.contains("palatino")
                || lower_fam.contains("cambria")
                || lower_fam.contains("serif");

            let embedding_allowed = parsed
                .permissions()
                .map(|p| p != ttf_parser::Permissions::Restricted)
                .unwrap_or(true);

            let display_label = match lower_fam.as_str() {
                s if s.contains("microsoft yahei") => "微软雅黑".to_string(),
                s if s.contains("stzhongsong") => "华文中宋".to_string(),
                s if s.contains("stfangsong") => "华文仿宋".to_string(),
                s if s.contains("stkaiti") => "华文楷体".to_string(),
                s if s.contains("stsong") => "华文宋体".to_string(),
                s if s.contains("stxihei") => "华文细黑".to_string(),
                s if s.contains("xiaobiaosong") || s.contains("fzxbs") => "方正小标宋".to_string(),
                s if s.contains("simsun") => "宋体".to_string(),
                s if s.contains("simhei") => "黑体".to_string(),
                s if s.contains("dengxian") => "等线".to_string(),
                s if s.contains("kaiti") => "楷体".to_string(),
                s if s.contains("fangsong") => "仿宋".to_string(),
                s if s.contains("lisu") => "隶书".to_string(),
                s if s.contains("youyuan") => "幼圆".to_string(),
                s if s.contains("courier new") => "Courier New (打字机)".to_string(),
                _ => family_name.clone(),
            };

            let units_per_em = parsed.units_per_em().max(100);
            let ascender = parsed.ascender();
            let descender = parsed.descender();

            by_fontdb_id.insert(fid, key);
            if let std::collections::hash_map::Entry::Vacant(e) = faces.entry(key) {
                ordered_keys.push(key);
                e.insert(FontFaceEntry {
                    key,
                    fontdb_id: fid,
                    family_name,
                    postscript_name: ps_name,
                    display_label,
                    raw_bytes,
                    face_index: index,
                    supports_cjk,
                    is_serif,
                    is_monospace: monospaced,
                    bold,
                    italic,
                    embedding_allowed,
                    units_per_em,
                    ascender,
                    descender,
                });
            }
        }

        if has_yahei {
            db.set_sans_serif_family("Microsoft YaHei");
        }
        if has_simsun {
            db.set_serif_family("SimSun");
        }
        db.set_monospace_family("Consolas");

        let font_system = FontSystem::new_with_locale_and_db("zh-CN".to_string(), db);
        Self {
            font_system,
            faces,
            by_fontdb_id,
            ordered_keys,
        }
    }

    pub fn match_pdf_font(
        &self,
        pdf_postscript_or_family: &str,
        bold: bool,
        italic: bool,
        sample_text: &str,
    ) -> FontMatchResult {
        if self.ordered_keys.is_empty() {
            return FontMatchResult {
                face_key: FontFaceKey {
                    source_hash: [0u8; 32],
                    face_index: 0,
                },
                family_name: pdf_postscript_or_family.to_string(),
                display_label: pdf_postscript_or_family.to_string(),
                quality: FontMatchQuality::ApproximateSubstitution,
                confidence: 0.0,
            };
        }
        let clean = strip_subset_prefix(pdf_postscript_or_family)
            .to_ascii_lowercase()
            .replace(['-', '_', ' '], "");
        let needs_cjk = has_cjk(sample_text);
        let wants_serif = clean.contains("sun")
            || clean.contains("song")
            || clean.contains("times")
            || clean.contains("roman")
            || clean.contains("serif")
            || clean.contains("ming");

        let mut best_key = self.ordered_keys[0];
        let mut best_score = -1000.0f32;
        let mut exact_name_hit = false;

        for key in &self.ordered_keys {
            let entry = &self.faces[key];
            if !entry.embedding_allowed {
                continue;
            }
            let fam_norm = entry
                .family_name
                .to_ascii_lowercase()
                .replace(['-', '_', ' '], "");
            let ps_norm = entry
                .postscript_name
                .to_ascii_lowercase()
                .replace(['-', '_', ' '], "");
            let lbl_norm = entry.display_label.to_lowercase();

            let mut score = 0.0f32;
            let mut is_name_match = false;
            if !clean.is_empty()
                && (fam_norm == clean
                    || ps_norm == clean
                    || lbl_norm == clean
                    || clean.contains(&fam_norm)
                    || fam_norm.contains(&clean))
            {
                score += 65.0;
                is_name_match = true;
            } else {
                // Common alias equivalences
                if (clean.contains("yahei") || clean.contains("msyh") || clean.contains("pingfang"))
                    && fam_norm.contains("yahei")
                {
                    score += 55.0;
                    is_name_match = true;
                } else if (clean.contains("simsun") || clean.contains("stsong") || clean.contains("songti"))
                    && fam_norm.contains("simsun")
                {
                    score += 55.0;
                    is_name_match = true;
                } else if (clean.contains("helvetica") || clean.contains("arial"))
                    && fam_norm.contains("arial")
                {
                    score += 50.0;
                }
            }

            if needs_cjk {
                score += if entry.supports_cjk { 30.0 } else { -80.0 };
            }
            if entry.is_serif == wants_serif {
                score += 10.0;
            }
            if entry.bold == bold {
                score += 12.0;
            }
            if entry.italic == italic {
                score += 8.0;
            }
            // Prefer primary index 0 in .ttc collections on tie
            if entry.face_index == 0 {
                score += 2.0;
            }

            if score > best_score {
                best_score = score;
                best_key = *key;
                exact_name_hit = is_name_match && (!needs_cjk || entry.supports_cjk);
            }
        }

        let chosen = &self.faces[&best_key];
        let confidence = (best_score / 115.0).clamp(0.25, 1.0);
        FontMatchResult {
            face_key: best_key,
            family_name: chosen.family_name.clone(),
            display_label: chosen.display_label.clone(),
            quality: if exact_name_hit {
                FontMatchQuality::ExactMatch
            } else {
                FontMatchQuality::ApproximateSubstitution
            },
            confidence,
        }
    }

    pub fn face(&self, key: &FontFaceKey) -> Option<&FontFaceEntry> {
        self.faces.get(key)
    }

    pub fn face_by_fontdb(&self, id: fontdb::ID) -> Option<&FontFaceEntry> {
        let key = self.by_fontdb_id.get(&id)?;
        self.faces.get(key)
    }

    /// Finds an embeddable catalog face with a verified non-zero glyph ID and exact EM advance for `ch` (fixes R2-M1).
    pub fn resolve_verified_glyph_with_advance(
        &self,
        preferred_family: &str,
        ch: char,
    ) -> Option<(FontFaceKey, u16, f64, bool, bool)> {
        let pref_lower = preferred_family.to_ascii_lowercase();
        let mut fallback_hit = None;
        for key in &self.ordered_keys {
            let entry = &self.faces[key];
            if !entry.embedding_allowed {
                continue;
            }
            if let Ok(parsed) = ttf_parser::Face::parse(&entry.raw_bytes, entry.face_index) {
                if let Some(gid) = parsed.glyph_index(ch) {
                    if gid.0 != 0 {
                        let adv_units = parsed
                            .glyph_hor_advance(gid)
                            .unwrap_or(entry.units_per_em);
                        let adv_em = (adv_units as f64) / (entry.units_per_em.max(1) as f64);
                        let hit = (*key, gid.0, adv_em, entry.bold, entry.italic);
                        if !pref_lower.is_empty()
                            && entry.family_name.to_ascii_lowercase().contains(&pref_lower)
                        {
                            return Some(hit);
                        }
                        if fallback_hit.is_none() {
                            fallback_hit = Some(hit);
                        }
                    }
                }
            }
        }
        fallback_hit
    }

    pub fn list_unique_families(&self) -> Vec<(String, String, bool)> {
        let mut seen = Vec::new();
        for key in &self.ordered_keys {
            let f = &self.faces[key];
            if !seen.iter().any(|(fam, _, _)| fam == &f.family_name) {
                seen.push((f.family_name.clone(), f.display_label.clone(), f.supports_cjk));
            }
        }
        seen
    }
}
