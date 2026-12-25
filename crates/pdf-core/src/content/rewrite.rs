use std::collections::{BTreeMap, HashMap, HashSet};
use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream, StringFormat};

use crate::{PdfCoreError, Result};

use super::interpreter::interpret_page;
use super::provenance::{FormInvocation, SourceGlyph};
use super::xobjects::{get_inherited_resources, get_page_content_stream_ids, resolve_page_object_id};

#[derive(Debug, Clone, Default)]
pub struct StreamReplacement {
    pub suppressed_glyph_uids: Vec<u64>,
    /// Replacement operations already positioned in PDF user space.
    /// Empty when purely deleting/stripping a block or hidden OCR layer.
    pub replacement_ops_user_space: Vec<Operation>,
    /// Subset font resource bindings `(resource_name, font_obj_id)` required by `replacement_ops_user_space`.
    pub font_resources: Vec<(Vec<u8>, ObjectId)>,
}

fn attach_font_bindings_to_form_stream(
    doc: &mut Document,
    form_stream_id: ObjectId,
    bindings: &[(Vec<u8>, ObjectId)],
) {
    if bindings.is_empty() {
        return;
    }
    let existing_res = doc
        .get_object(form_stream_id)
        .and_then(|o| o.as_stream())
        .ok()
        .and_then(|s| s.dict.get(b"Resources").ok())
        .and_then(|r| match r {
            Object::Dictionary(d) => Some(d.clone()),
            Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
            _ => None,
        })
        .unwrap_or_default();

    let mut res = existing_res;
    let mut font_dict = res
        .get(b"Font")
        .ok()
        .and_then(|f| match f {
            Object::Dictionary(d) => Some(d.clone()),
            Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
            _ => None,
        })
        .unwrap_or_default();

    for (name, fid) in bindings {
        font_dict.set(name.clone(), Object::Reference(*fid));
    }
    res.set("Font", Object::Dictionary(font_dict));

    if let Ok(Object::Stream(form_stream)) = doc.get_object_mut(form_stream_id) {
        form_stream.dict.set("Resources", Object::Dictionary(res));
    }
}

fn ensure_page_owns_top_stream_slot(
    doc: &mut Document,
    page_id: ObjectId,
    top_slot: usize,
    stream_id: ObjectId,
) -> ObjectId {
    let mut ref_count = 0usize;
    for (_, pid) in doc.get_pages() {
        for sid in get_page_content_stream_ids(doc, pid) {
            if sid == stream_id {
                ref_count += 1;
            }
        }
    }
    if ref_count <= 1 {
        return stream_id;
    }
    let mut page_streams = get_page_content_stream_ids(doc, page_id);
    let Some(cloned_obj) = doc.get_object(stream_id).ok().cloned() else {
        return stream_id;
    };
    let new_sid = doc.add_object(cloned_obj);
    // R2-B3: Replace strictly `top_slot` so repeated occurrences of `stream_id` at other slots on
    // the same page (as well as sibling pages) remain 100% untouched!
    if let Some(slot_ref) = page_streams.get_mut(top_slot) {
        if *slot_ref == stream_id {
            *slot_ref = new_sid;
        }
    }
    let rewritten_refs: Vec<Object> = page_streams.into_iter().map(Object::Reference).collect();
    if let Ok(page_dict) = doc.get_dictionary_mut(page_id) {
        if rewritten_refs.len() == 1 {
            page_dict.set("Contents", rewritten_refs.into_iter().next().unwrap());
        } else {
            page_dict.set("Contents", Object::Array(rewritten_refs));
        }
    }
    new_sid
}

fn resolve_owned_top_stream_slot(
    doc: &mut Document,
    page_id: ObjectId,
    top_slot: usize,
    orig_stream_id: ObjectId,
    owned_top_stream_slots: &mut HashMap<usize, ObjectId>,
) -> ObjectId {
    if let Some(&mapped) = owned_top_stream_slots.get(&top_slot) {
        return mapped;
    }
    let resolved = ensure_page_owns_top_stream_slot(doc, page_id, top_slot, orig_stream_id);
    owned_top_stream_slots.insert(top_slot, resolved);
    resolved
}

/// Wraps the page's existing `/Contents` streams inside a balanced `q ... Q` scope so any
/// subsequently appended net-new vector stream or scan overlay stream executes in clean initial
/// page user space without inheriting persistent `cm` transforms or clipping paths (fixes R2-M9).
pub fn isolate_page_initial_graphics_state(doc: &mut Document, page_id: ObjectId) {
    let existing_ids = get_page_content_stream_ids(doc, page_id);
    if existing_ids.is_empty() {
        return;
    }
    let mut open_q_depth: i32 = 0;
    for &sid in &existing_ids {
        if let Ok(st) = doc.get_object(sid).and_then(|o| o.as_stream()) {
            let raw = st
                .decompressed_content()
                .unwrap_or_else(|_| st.content.clone());
            if let Ok(decoded) = Content::decode(&raw) {
                for op in decoded.operations {
                    if op.operator == "q" {
                        open_q_depth += 1;
                    } else if op.operator == "Q" && open_q_depth > 0 {
                        open_q_depth -= 1;
                    }
                }
            }
        }
    }

    let push_bytes = Content {
        operations: vec![Operation::new("q", vec![])],
    }
    .encode()
    .unwrap_or_default();
    let pop_ops: Vec<Operation> = (0..(1 + open_q_depth.max(0)))
        .map(|_| Operation::new("Q", vec![]))
        .collect();
    let pop_bytes = Content {
        operations: pop_ops,
    }
    .encode()
    .unwrap_or_default();

    let push_id = doc.add_object(Stream::new(Dictionary::new(), push_bytes));
    let pop_id = doc.add_object(Stream::new(Dictionary::new(), pop_bytes));

    let mut wrapped: Vec<Object> = Vec::with_capacity(existing_ids.len() + 2);
    wrapped.push(Object::Reference(push_id));
    for sid in existing_ids {
        wrapped.push(Object::Reference(sid));
    }
    wrapped.push(Object::Reference(pop_id));
    if let Ok(pdict) = doc.get_dictionary_mut(page_id) {
        pdict.set("Contents", Object::Array(wrapped));
    }
}

fn clone_form_invocation_chain_cow(
    doc: &mut Document,
    page_id: ObjectId,
    top_slot: usize,
    path: &[FormInvocation],
    cow_cache: &mut HashMap<(usize, Vec<(ObjectId, usize)>), ObjectId>,
    owned_top_stream_slots: &mut HashMap<usize, ObjectId>,
) -> Result<ObjectId> {
    let raw_key: Vec<(ObjectId, usize)> = path
        .iter()
        .map(|inv| (inv.parent_stream_id, inv.do_operator_index))
        .collect();
    let full_key = (top_slot, raw_key.clone());
    if let Some(&cached) = cow_cache.get(&full_key) {
        return Ok(cached);
    }

    let mut current_parent_stream = resolve_owned_top_stream_slot(
        doc,
        page_id,
        top_slot,
        path[0].parent_stream_id,
        owned_top_stream_slots,
    );
    let mut current_parent_owner_dict_id = page_id;

    for (depth, inv) in path.iter().enumerate() {
        let prefix_key = (top_slot, raw_key[..=depth].to_vec());
        if let Some(&existing_cloned_form) = cow_cache.get(&prefix_key) {
            current_parent_stream = existing_cloned_form;
            current_parent_owner_dict_id = existing_cloned_form;
            continue;
        }

        let orig_form_stream = doc
            .get_object(inv.form_id)
            .and_then(|o| o.as_stream())
            .map_err(|e| PdfCoreError::Parse(format!("Missing Form XObject {:?}: {e}", inv.form_id)))?
            .clone();
        let new_form_id = doc.add_object(Object::Stream(orig_form_stream));
        let fresh_name = format!(
            "{}__cow{}",
            String::from_utf8_lossy(&inv.xobject_name),
            new_form_id.0
        )
        .into_bytes();

        // Register `fresh_name -> new_form_id` inside an unshared Resources/XObject dict on parent owner
        let mut parent_res: Dictionary = if current_parent_owner_dict_id == page_id {
            get_inherited_resources(doc, page_id)
        } else {
            doc.get_object(current_parent_owner_dict_id)
                .and_then(|o| o.as_stream())
                .ok()
                .and_then(|s| s.dict.get(b"Resources").ok())
                .and_then(|r| match r {
                    Object::Dictionary(d) => Some(d.clone()),
                    Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
                    _ => None,
                })
                .unwrap_or_default()
        };

        let mut xobj_dict = parent_res
            .get(b"XObject")
            .ok()
            .and_then(|o| match o {
                Object::Dictionary(d) => Some(d.clone()),
                Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
                _ => None,
            })
            .unwrap_or_default();
        xobj_dict.set(fresh_name.clone(), Object::Reference(new_form_id));
        parent_res.set("XObject", Object::Dictionary(xobj_dict));

        if current_parent_owner_dict_id == page_id {
            if let Ok(pdict) = doc.get_dictionary_mut(page_id) {
                pdict.set("Resources", Object::Dictionary(parent_res));
            }
        } else if let Ok(Object::Stream(pstream)) = doc.get_object_mut(current_parent_owner_dict_id) {
            pstream.dict.set("Resources", Object::Dictionary(parent_res));
        }

        // Rewrite ONLY `do_operator_index` inside `current_parent_stream` to call `fresh_name`
        let p_stream = doc
            .get_object(current_parent_stream)
            .and_then(|o| o.as_stream())
            .map_err(|e| PdfCoreError::Parse(format!("Parent stream missing: {e}")))?;
        let raw = p_stream
            .decompressed_content()
            .unwrap_or_else(|_| p_stream.content.clone());
        let mut content = Content::decode(&raw)
            .map_err(|e| PdfCoreError::Parse(format!("Decode parent stream failed: {e}")))?;
        if let Some(do_op) = content.operations.get_mut(inv.do_operator_index) {
            if do_op.operator == "Do" {
                do_op.operands = vec![Object::Name(fresh_name)];
            }
        }
        let encoded = content
            .encode()
            .map_err(|e| PdfCoreError::Parse(format!("Encode parent stream failed: {e}")))?;
        let mut updated_stream = Stream::new(p_stream.dict.clone(), encoded);
        updated_stream.dict.remove(b"Filter");
        doc.objects
            .insert(current_parent_stream, Object::Stream(updated_stream));

        cow_cache.insert(prefix_key, new_form_id);
        current_parent_stream = new_form_id;
        current_parent_owner_dict_id = new_form_id;
    }

    Ok(current_parent_stream)
}

fn build_compensated_tj_array(
    orig_items: &[Object],
    glyphs_in_op: &[&SourceGlyph],
    suppressed_set: &HashSet<u64>,
) -> Vec<Object> {
    let mut out: Vec<Object> = Vec::new();
    let push_num = |out: &mut Vec<Object>, val: f64| {
        if val.abs() < 1e-6 {
            return;
        }
        if let Some(last) = out.last_mut() {
            if let Object::Real(prev) = last {
                *prev += val;
                return;
            } else if let Object::Integer(prev_i) = last {
                *last = Object::Real(*prev_i as f64 + val);
                return;
            }
        }
        out.push(Object::Real(val));
    };

    for (item_idx, item) in orig_items.iter().enumerate() {
        if item.as_str().is_ok() {
            let mut item_glyphs: Vec<&&SourceGlyph> = glyphs_in_op
                .iter()
                .filter(|g| g.tj_item_index == item_idx)
                .collect();
            item_glyphs.sort_by_key(|g| g.char_offset_in_item);

            let mut kept_buf: Vec<u8> = Vec::new();
            for g in item_glyphs {
                if suppressed_set.contains(&g.glyph_uid) {
                    if !kept_buf.is_empty() {
                        out.push(Object::String(
                            std::mem::take(&mut kept_buf),
                            StringFormat::Literal,
                        ));
                    }
                    let denom = g.raw_font_size * (g.horiz_scale_pct / 100.0);
                    let tj_adj = if denom.abs() > 1e-6 {
                        -(g.advance_text_space / denom) * 1000.0
                    } else {
                        0.0
                    };
                    push_num(&mut out, tj_adj);
                } else {
                    kept_buf.extend_from_slice(&g.raw_code);
                }
            }
            if !kept_buf.is_empty() {
                out.push(Object::String(kept_buf, StringFormat::Literal));
            }
        } else {
            out.push(item.clone());
        }
    }
    out
}

fn is_actual_text_bdc(op: &Operation) -> bool {
    op.operator == "BDC"
        && op.operands.get(1).is_some_and(|o| {
            o.as_dict()
                .ok()
                .is_some_and(|d| d.get(b"ActualText").is_ok())
        })
}

fn strip_empty_actual_text_spans(ops: Vec<Operation>) -> Vec<Operation> {
    let mut out: Vec<Operation> = Vec::with_capacity(ops.len());
    let mut i = 0;
    while i < ops.len() {
        if is_actual_text_bdc(&ops[i]) {
            let mut depth = 1i32;
            let mut j = i + 1;
            let mut has_showing_glyphs = false;
            while j < ops.len() && depth > 0 {
                let op_name = ops[j].operator.as_str();
                if op_name == "BDC" || op_name == "BMC" {
                    depth += 1;
                } else if op_name == "EMC" {
                    depth -= 1;
                } else if matches!(op_name, "Tj" | "'" | "\"") {
                    has_showing_glyphs = true;
                } else if op_name == "TJ" {
                    if let Some(Object::Array(arr)) = ops[j].operands.first() {
                        if arr.iter().any(|it| it.as_str().is_ok_and(|s| !s.is_empty())) {
                            has_showing_glyphs = true;
                        }
                    }
                }
                if depth == 0 {
                    break;
                }
                j += 1;
            }
            if depth == 0 && !has_showing_glyphs {
                // Keep any non-text positioning adjustments (such as compensated numeric `TJ` shifts!)
                // while removing the obsolete `/ActualText` `BDC .. EMC` wrapper (fixes R3-B3)!
                for inner in &ops[i + 1..j] {
                    out.push(inner.clone());
                }
                i = j + 1;
                continue;
            }
        }
        out.push(ops[i].clone());
        i += 1;
    }
    out
}

pub fn rewrite_page_streams(
    doc: &mut Document,
    page_index: u32,
    replacements: &[StreamReplacement],
) -> Result<()> {
    if replacements.is_empty() {
        return Ok(());
    }
    let interpreted = interpret_page(doc, page_index)?;
    let page_id = resolve_page_object_id(doc, page_index)?;

    let glyph_by_uid: HashMap<u64, &SourceGlyph> = interpreted
        .glyphs
        .iter()
        .map(|g| (g.glyph_uid, g))
        .collect();

    // Group work by target stream (resolving CoW Form XObjects first!)
    #[derive(Default)]
    struct StreamEditPlan {
        orig_top_slot: usize,
        orig_stream_id: ObjectId,
        orig_path: Vec<FormInvocation>,
        suppressed_uids: HashSet<u64>,
        font_bindings: Vec<(Vec<u8>, ObjectId)>,
        // Keyed by anchor operator_index -> list of (stream_ctm, replacement_ops)
        insertions_at_anchor: BTreeMap<usize, Vec<(crate::geometry::Affine2D, Vec<Operation>)>>,
    }

    let orig_top_streams = get_page_content_stream_ids(doc, page_id);
    let mut owned_top_stream_slots: HashMap<usize, ObjectId> = HashMap::new();
    let mut cow_cache: HashMap<(usize, Vec<(ObjectId, usize)>), ObjectId> = HashMap::new();
    let mut plans: BTreeMap<ObjectId, StreamEditPlan> = BTreeMap::new();
    let mut net_new_page_insertions: Vec<Vec<Operation>> = Vec::new();

    for rep in replacements {
        let matched: Vec<&SourceGlyph> = rep
            .suppressed_glyph_uids
            .iter()
            .filter_map(|uid| glyph_by_uid.get(uid).copied())
            .collect();

        if matched.is_empty() {
            if !rep.replacement_ops_user_space.is_empty() {
                net_new_page_insertions.push(rep.replacement_ops_user_space.clone());
            }
            continue;
        }

        // Partition suppression across EVERY stream/Form invocation covered by `matched`
        // using slot-scoped `owned_top_stream_slots` so repeated streams & sibling pages stay 100% isolated (fixes R2-B1 & R2-B3)!
        for g in &matched {
            let sid = if g.invocation_path.is_empty() {
                resolve_owned_top_stream_slot(
                    doc,
                    page_id,
                    g.top_stream_slot,
                    g.stream_id,
                    &mut owned_top_stream_slots,
                )
            } else {
                clone_form_invocation_chain_cow(
                    doc,
                    page_id,
                    g.top_stream_slot,
                    &g.invocation_path,
                    &mut cow_cache,
                    &mut owned_top_stream_slots,
                )?
            };
            let plan = plans.entry(sid).or_default();
            plan.orig_top_slot = g.top_stream_slot;
            plan.orig_stream_id = g.stream_id;
            plan.orig_path = g.invocation_path.clone();
            plan.suppressed_uids.insert(g.glyph_uid);
        }

        // Emit logical replacement operations once at the primary drawing-order anchor glyph
        let anchor_glyph = matched.iter().max_by_key(|g| g.draw_sequence).unwrap();
        let anchor_sid = if anchor_glyph.invocation_path.is_empty() {
            resolve_owned_top_stream_slot(
                doc,
                page_id,
                anchor_glyph.top_stream_slot,
                anchor_glyph.stream_id,
                &mut owned_top_stream_slots,
            )
        } else {
            clone_form_invocation_chain_cow(
                doc,
                page_id,
                anchor_glyph.top_stream_slot,
                &anchor_glyph.invocation_path,
                &mut cow_cache,
                &mut owned_top_stream_slots,
            )?
        };

        if !rep.replacement_ops_user_space.is_empty() {
            let plan = plans.entry(anchor_sid).or_default();
            plan.orig_top_slot = anchor_glyph.top_stream_slot;
            plan.orig_stream_id = anchor_glyph.stream_id;
            plan.orig_path = anchor_glyph.invocation_path.clone();
            if !anchor_glyph.invocation_path.is_empty() {
                plan.font_bindings.extend(rep.font_resources.iter().cloned());
            }
            plan.insertions_at_anchor
                .entry(anchor_glyph.operator_index)
                .or_default()
                .push((
                    anchor_glyph.stream_ctm,
                    rep.replacement_ops_user_space.clone(),
                ));
        }
    }

    let emit_wrapped_payload =
        |out: &mut Vec<Operation>, ctm: crate::geometry::Affine2D, ops: Vec<Operation>| {
            out.push(Operation::new("q", vec![]));
            if ctm != crate::geometry::Affine2D::IDENTITY {
                if let Some(inv) = ctm.inverse() {
                    out.push(Operation::new(
                        "cm",
                        vec![
                            inv.a.into(),
                            inv.b.into(),
                            inv.c.into(),
                            inv.d.into(),
                            inv.e.into(),
                            inv.f.into(),
                        ],
                    ));
                }
            }
            out.extend(ops);
            out.push(Operation::new("Q", vec![]));
        };

    // Helper that rewrites a single stream while sharing `(inside_bt, deferred_until_et)` across
    // split top-level `/Contents` streams so nested `BT` or premature `ET` never occur (fixes R2-B2)!
    let rewrite_single_stream = |doc: &mut Document,
                                 target_sid: ObjectId,
                                 orig_top_slot: usize,
                                 orig_sid: ObjectId,
                                 orig_path: &[FormInvocation],
                                 plan_opt: Option<&StreamEditPlan>,
                                 inside_bt: &mut bool,
                                 deferred_until_et: &mut Vec<(
                                     crate::geometry::Affine2D,
                                     Vec<Operation>,
                                 )>,
                                 force_flush_at_end: bool|
     -> Result<()> {
        if let Some(plan) = plan_opt {
            if !orig_path.is_empty() && !plan.font_bindings.is_empty() {
                attach_font_bindings_to_form_stream(doc, target_sid, &plan.font_bindings);
            }
        }

        let stream_obj = doc
            .get_object(target_sid)
            .and_then(|o| o.as_stream())
            .map_err(|e| PdfCoreError::Parse(format!("Target stream missing: {e}")))?;
        let raw = stream_obj
            .decompressed_content()
            .unwrap_or_else(|_| stream_obj.content.clone());
        let decoded = Content::decode(&raw)
            .map_err(|e| PdfCoreError::Parse(format!("Decode stream failed: {e}")))?;

        // Fast-path untouched top-level streams when no deferred replacement is waiting for `ET`
        if plan_opt.is_none() && deferred_until_et.is_empty() {
            for op in &decoded.operations {
                if op.operator == "BT" {
                    *inside_bt = true;
                } else if op.operator == "ET" {
                    *inside_bt = false;
                }
            }
            return Ok(());
        }

        let stream_glyphs: Vec<&SourceGlyph> = interpreted
            .glyphs
            .iter()
            .filter(|g| {
                g.top_stream_slot == orig_top_slot
                    && g.stream_id == orig_sid
                    && g.invocation_path == orig_path
            })
            .collect();
        let mut glyphs_by_op: HashMap<usize, Vec<&SourceGlyph>> = HashMap::new();
        for g in &stream_glyphs {
            glyphs_by_op.entry(g.operator_index).or_default().push(*g);
        }

        let mut new_ops: Vec<Operation> = Vec::with_capacity(decoded.operations.len() + 16);
        for (op_idx, op) in decoded.operations.into_iter().enumerate() {
            if op.operator == "BT" {
                *inside_bt = true;
            }

            let has_suppressed_here = plan_opt.is_some_and(|plan| {
                glyphs_by_op
                    .get(&op_idx)
                    .is_some_and(|gs| gs.iter().any(|g| plan.suppressed_uids.contains(&g.glyph_uid)))
            });

            if let (true, Some(plan)) = (has_suppressed_here, plan_opt) {
                let op_glyphs = &glyphs_by_op[&op_idx];
                match op.operator.as_str() {
                    "Tj" if op.operands.len() == 1 => {
                        let arr = build_compensated_tj_array(
                            std::slice::from_ref(&op.operands[0]),
                            op_glyphs,
                            &plan.suppressed_uids,
                        );
                        if !arr.is_empty() {
                            new_ops.push(Operation::new("TJ", vec![Object::Array(arr)]));
                        }
                    }
                    "'" if op.operands.len() == 1 => {
                        new_ops.push(Operation::new("T*", vec![]));
                        let arr = build_compensated_tj_array(
                            std::slice::from_ref(&op.operands[0]),
                            op_glyphs,
                            &plan.suppressed_uids,
                        );
                        if !arr.is_empty() {
                            new_ops.push(Operation::new("TJ", vec![Object::Array(arr)]));
                        }
                    }
                    "\"" if op.operands.len() == 3 => {
                        new_ops.push(Operation::new("Tw", vec![op.operands[0].clone()]));
                        new_ops.push(Operation::new("Tc", vec![op.operands[1].clone()]));
                        new_ops.push(Operation::new("T*", vec![]));
                        let arr = build_compensated_tj_array(
                            std::slice::from_ref(&op.operands[2]),
                            op_glyphs,
                            &plan.suppressed_uids,
                        );
                        if !arr.is_empty() {
                            new_ops.push(Operation::new("TJ", vec![Object::Array(arr)]));
                        }
                    }
                    "TJ" if op.operands.len() == 1 => {
                        if let Object::Array(orig_items) = &op.operands[0] {
                            let arr = build_compensated_tj_array(
                                orig_items,
                                op_glyphs,
                                &plan.suppressed_uids,
                            );
                            if !arr.is_empty() {
                                new_ops.push(Operation::new("TJ", vec![Object::Array(arr)]));
                            }
                        }
                    }
                    _ => new_ops.push(op.clone()),
                }
            } else {
                if op.operator == "ET" {
                    *inside_bt = false;
                }
                new_ops.push(op);
            }

            if let Some(payloads) = plan_opt.and_then(|p| p.insertions_at_anchor.get(&op_idx)) {
                if *inside_bt {
                    deferred_until_et.extend(payloads.iter().cloned());
                } else {
                    for (ctm, ops) in payloads {
                        emit_wrapped_payload(&mut new_ops, *ctm, ops.clone());
                    }
                }
            }

            if !*inside_bt && !deferred_until_et.is_empty() {
                for (ctm, ops) in deferred_until_et.drain(..) {
                    emit_wrapped_payload(&mut new_ops, ctm, ops);
                }
            }
        }

        if force_flush_at_end && !deferred_until_et.is_empty() {
            if *inside_bt {
                new_ops.push(Operation::new("ET", vec![]));
                *inside_bt = false;
            }
            for (ctm, ops) in deferred_until_et.drain(..) {
                emit_wrapped_payload(&mut new_ops, ctm, ops);
            }
        }

        let cleaned_ops = strip_empty_actual_text_spans(new_ops);
        let encoded = Content {
            operations: cleaned_ops,
        }
        .encode()
        .map_err(|e| PdfCoreError::Parse(format!("Encode modified stream failed: {e}")))?;
        let mut updated = Stream::new(stream_obj.dict.clone(), encoded);
        updated.dict.remove(b"Filter");
        doc.objects.insert(target_sid, Object::Stream(updated));
        Ok(())
    };

    // 1. Process top-level page `/Contents` streams in order with shared `(page_inside_bt, page_deferred)`
    let any_top_plan = plans.values().any(|p| p.orig_path.is_empty());
    if any_top_plan {
        let mut page_inside_bt = false;
        let mut page_deferred = Vec::new();
        let total_top = orig_top_streams.len();
        for (idx, &orig_sid) in orig_top_streams.iter().enumerate() {
            let mut target_sid = owned_top_stream_slots.get(&idx).copied().unwrap_or(orig_sid);
            let plan_opt = plans
                .get(&target_sid)
                .filter(|p| p.orig_path.is_empty() && p.orig_top_slot == idx);
            if plan_opt.is_none() && !page_deferred.is_empty() {
                // Ensure slot ownership if a deferred replacement from Stream 1 flushes at `ET` in Stream 2!
                target_sid = resolve_owned_top_stream_slot(
                    doc,
                    page_id,
                    idx,
                    orig_sid,
                    &mut owned_top_stream_slots,
                );
            }
            let is_last = idx + 1 == total_top;
            rewrite_single_stream(
                doc,
                target_sid,
                idx,
                orig_sid,
                &[],
                plan_opt,
                &mut page_inside_bt,
                &mut page_deferred,
                is_last,
            )?;
        }
    }

    // 2. Process cloned Form XObject plans independently
    let form_plan_keys: Vec<ObjectId> = plans
        .iter()
        .filter(|(_, p)| !p.orig_path.is_empty())
        .map(|(&k, _)| k)
        .collect();
    for form_sid in form_plan_keys {
        let plan = &plans[&form_sid];
        let mut form_bt = false;
        let mut form_deferred = Vec::new();
        rewrite_single_stream(
            doc,
            form_sid,
            plan.orig_top_slot,
            plan.orig_stream_id,
            &plan.orig_path,
            Some(plan),
            &mut form_bt,
            &mut form_deferred,
            true,
        )?;
    }

    // 3. R2-M9: Append net-new page insertions AFTER isolating initial page graphics state!
    if !net_new_page_insertions.is_empty() {
        isolate_page_initial_graphics_state(doc, page_id);
        let mut tail_ops = Vec::new();
        for ops in net_new_page_insertions {
            emit_wrapped_payload(&mut tail_ops, crate::geometry::Affine2D::IDENTITY, ops);
        }
        let encoded = Content {
            operations: tail_ops,
        }
        .encode()
        .map_err(|e| PdfCoreError::Parse(format!("Encode net-new stream failed: {e}")))?;
        let new_sid = doc.add_object(Stream::new(Dictionary::new(), encoded));
        let mut current_ids: Vec<Object> = get_page_content_stream_ids(doc, page_id)
            .into_iter()
            .map(Object::Reference)
            .collect();
        current_ids.push(Object::Reference(new_sid));
        if let Ok(pdict) = doc.get_dictionary_mut(page_id) {
            pdict.set("Contents", Object::Array(current_ids));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::{interpret_page, reconstruct_paragraphs, LayoutGranularity};
    use crate::document::{BlockEngineKind, EditCapability, SourceAnchor};
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    fn make_base_pdf_with_helvetica(content_ops: Vec<Operation>) -> (Document, lopdf::ObjectId) {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });
        let content_bytes = Content {
            operations: content_ops,
        }
        .encode()
        .unwrap();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        (doc, page_id)
    }

    #[test]
    fn test_suppress_glyphs_preserves_surviving_tj_and_tlm_positions() {
        let ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new(
                "Tm",
                vec![1.into(), 0.into(), 0.into(), 1.into(), 60.into(), 750.into()],
            ),
            Operation::new(
                "TJ",
                vec![Object::Array(vec![
                    Object::string_literal("Invoice "),
                    (-120).into(),
                    Object::string_literal("OLD-001 "),
                    50.into(),
                    Object::string_literal("KeptRight"),
                ])],
            ),
            Operation::new("Td", vec![0.into(), (-18).into()]),
            Operation::new("Tj", vec![Object::string_literal("SecondLineSurvives")]),
            Operation::new("ET", vec![]),
        ];
        let (mut doc, _) = make_base_pdf_with_helvetica(ops);
        let before = interpret_page(&doc, 0).unwrap();

        let kept_right_before: Vec<_> = before
            .glyphs
            .iter()
            .filter(|g| g.operator_index == 3 && g.tj_item_index == 4)
            .collect();
        assert_eq!(kept_right_before.len(), 9);

        let line2_before: Vec<_> = before
            .glyphs
            .iter()
            .filter(|g| g.operator_index == 5)
            .collect();
        assert_eq!(line2_before.len(), "SecondLineSurvives".len());

        let old_uids: Vec<u64> = before
            .glyphs
            .iter()
            .filter(|g| g.operator_index == 3 && g.tj_item_index == 2)
            .map(|g| g.glyph_uid)
            .collect();
        assert_eq!(old_uids.len(), 8);

        rewrite_page_streams(
            &mut doc,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: old_uids,
                replacement_ops_user_space: vec![],
                ..Default::default()
            }],
        )
        .unwrap();

        let after = interpret_page(&doc, 0).unwrap();
        let full_text: String = after.glyphs.iter().map(|g| g.unicode.as_str()).collect();
        assert!(!full_text.contains("OLD-001"));
        assert!(full_text.contains("KeptRight"));
        assert!(full_text.contains("SecondLineSurvives"));

        let kept_right_after: Vec<_> = after
            .glyphs
            .iter()
            .skip_while(|g| g.unicode != "K")
            .take(9)
            .collect();
        for (gb, ga) in kept_right_before.iter().zip(kept_right_after.iter()) {
            let dx = (gb.page_quad.points[0].x - ga.page_quad.points[0].x).abs();
            let dy = (gb.page_quad.points[0].y - ga.page_quad.points[0].y).abs();
            assert!(dx <= 0.05 && dy <= 0.05, "KeptRight drifted by ({dx}, {dy})");
        }

        let line2_after: Vec<_> = after
            .glyphs
            .iter()
            .rev()
            .take("SecondLineSurvives".len())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        for (gb, ga) in line2_before.iter().zip(line2_after.iter()) {
            let dx = (gb.page_quad.points[0].x - ga.page_quad.points[0].x).abs();
            let dy = (gb.page_quad.points[0].y - ga.page_quad.points[0].y).abs();
            assert!(
                dx <= 0.05 && dy <= 0.05,
                "SecondLine drifted by ({dx}, {dy})"
            );
        }
    }

    #[test]
    fn test_shared_form_xobject_copy_on_write_isolation() {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let form_ops = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![50.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("SharedBadge")]),
                Operation::new("ET", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
                "Resources" => dictionary! {
                    "Font" => dictionary! { "F1" => font_id },
                },
            },
            form_ops,
        ));
        let res_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "XObject" => dictionary! { "FmShared" => form_id },
        });
        let invoke_bytes = Content {
            operations: vec![Operation::new("Do", vec!["FmShared".into()])],
        }
        .encode()
        .unwrap();
        let c1 = doc.add_object(Stream::new(dictionary! {}, invoke_bytes.clone()));
        let c2 = doc.add_object(Stream::new(dictionary! {}, invoke_bytes));
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id, "Contents" => c1,
        });
        let p2 = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id, "Contents" => c2,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![p1.into(), p2.into()], "Count" => 2,
            }),
        );
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);

        let interp_p1 = interpret_page(&doc, 0).unwrap();
        let uids_p1: Vec<u64> = interp_p1.glyphs.iter().map(|g| g.glyph_uid).collect();
        assert_eq!(uids_p1.len(), "SharedBadge".len());

        let replacement_ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![50.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal("EditedPage1Only")]),
            Operation::new("ET", vec![]),
        ];
        rewrite_page_streams(
            &mut doc,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: uids_p1,
                replacement_ops_user_space: replacement_ops,
                ..Default::default()
            }],
        )
        .unwrap();

        let after_p1: String = interpret_page(&doc, 0)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.unicode)
            .collect();
        let after_p2: String = interpret_page(&doc, 1)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.unicode)
            .collect();
        assert_eq!(after_p1, "EditedPage1Only");
        assert_eq!(after_p2, "SharedBadge");
    }

    #[test]
    fn test_clipping_text_marked_view_only_and_foreground_z_order_preserved() {
        let ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Tr", vec![0.into()]),
            Operation::new("Td", vec![50.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal("BodyUnderStamp")]),
            Operation::new("ET", vec![]),
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 24.into()]),
            Operation::new("Tr", vec![7.into()]),
            Operation::new("Td", vec![50.into(), 600.into()]),
            Operation::new("Tj", vec![Object::string_literal("ClipMaskTitle")]),
            Operation::new("ET", vec![]),
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 14.into()]),
            Operation::new("Tr", vec![0.into()]),
            Operation::new("Td", vec![55.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal("TopWatermark")]),
            Operation::new("ET", vec![]),
        ];
        let (mut doc, _) = make_base_pdf_with_helvetica(ops);
        let page = interpret_page(&doc, 0).unwrap();
        let blocks = reconstruct_paragraphs(&page, LayoutGranularity::SingleLine, 1);

        let clip_blk = blocks
            .iter()
            .find(|b| b.current.plain_text().contains("ClipMaskTitle"))
            .unwrap();
        assert_eq!(clip_blk.capability, EditCapability::ViewOnly);

        let body_blk = blocks
            .iter()
            .find(|b| b.current.plain_text().contains("BodyUnderStamp"))
            .unwrap();
        let SourceAnchor::NativeGlyphs { glyph_ids, .. } = &body_blk.source else {
            panic!("expected native glyphs");
        };

        rewrite_page_streams(
            &mut doc,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: glyph_ids.clone(),
                replacement_ops_user_space: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![50.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal("ReplacedBody")]),
                    Operation::new("ET", vec![]),
                ],
                ..Default::default()
            }],
        )
        .unwrap();

        let after = interpret_page(&doc, 0).unwrap();
        let rep_seq = after
            .glyphs
            .iter()
            .find(|g| g.unicode == "R")
            .unwrap()
            .draw_sequence;
        let wm_seq = after
            .glyphs
            .iter()
            .find(|g| g.unicode == "T")
            .unwrap()
            .draw_sequence;
        assert!(
            rep_seq < wm_seq,
            "Replacement jumped above foreground watermark!"
        );
    }

    #[test]
    fn test_hidden_ocr_layer_classified_and_stripped() {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let img_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => 10, "Height" => 10,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
            },
            vec![240u8; 300],
        ));
        let res_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
            "XObject" => dictionary! { "Im0" => img_id },
        });
        let ops = Content {
            operations: vec![
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![595.into(), 0.into(), 0.into(), 842.into(), 0.into(), 0.into()],
                ),
                Operation::new("Do", vec!["Im0".into()]),
                Operation::new("Q", vec![]),
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Tr", vec![3.into()]),
                Operation::new("Td", vec![80.into(), 720.into()]),
                Operation::new("Tj", vec![Object::string_literal("HiddenScanOcrLine")]),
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

        let page = interpret_page(&doc, 0).unwrap();
        let blocks = reconstruct_paragraphs(&page, LayoutGranularity::Paragraph, 1);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].engine, BlockEngineKind::ScannedImage);
        assert_eq!(blocks[0].capability, EditCapability::ScanEditable);

        let SourceAnchor::ScanRegion {
            hidden_ocr_glyph_ids,
            ..
        } = &blocks[0].source
        else {
            panic!("expected ScanRegion anchor for Tr=3 text over raster scan");
        };
        assert!(!hidden_ocr_glyph_ids.is_empty());

        rewrite_page_streams(
            &mut doc,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: hidden_ocr_glyph_ids.clone(),
                replacement_ops_user_space: vec![],
                ..Default::default()
            }],
        )
        .unwrap();

        let after = interpret_page(&doc, 0).unwrap();
        assert!(after.glyphs.is_empty(), "Stale hidden OCR text remained!");
    }

    #[test]
    fn test_table_barrier_prevents_cross_cell_paragraph_merge() {
        let ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![60.into(), 700.into()]),
            Operation::new(
                "Tj",
                vec![Object::string_literal(
                    "Row one cell text continues near margin",
                )],
            ),
            Operation::new("ET", vec![]),
            Operation::new("m", vec![50.into(), 693.into()]),
            Operation::new("l", vec![500.into(), 693.into()]),
            Operation::new("S", vec![]),
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![60.into(), 684.into()]),
            Operation::new("Tj", vec![Object::string_literal("Row two separate table cell")]),
            Operation::new("ET", vec![]),
        ];
        let (doc, _) = make_base_pdf_with_helvetica(ops);
        let page = interpret_page(&doc, 0).unwrap();
        let blocks = reconstruct_paragraphs(&page, LayoutGranularity::Paragraph, 1);
        assert_eq!(
            blocks.len(),
            2,
            "Table border failed to prevent cross-cell paragraph merge"
        );
    }

    #[test]
    fn test_helvetica_afm_widths_multistream_and_rotated_classification() {
        // 1. M1: Unembedded Type1 Helvetica 'WWW' width is 3 * 944 = 2832 thousandths (not 3 * 833 = 2499!)
        // Verify hayro-rendered pixel column of 'I' after 'WWW' stays within <= 1 px at 144 DPI when 'WWW' is suppressed!
        let ops_w = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 18.into()]),
            Operation::new("Td", vec![60.into(), 720.into()]),
            Operation::new("Tj", vec![Object::string_literal("WWWI")]),
            Operation::new("ET", vec![]),
        ];
        let (mut doc_w, _) = make_base_pdf_with_helvetica(ops_w);
        let mut orig_bytes = Vec::new();
        doc_w.save_to(&mut orig_bytes).unwrap();

        let ip_before = interpret_page(&doc_w, 0).unwrap();
        let w_uids: Vec<u64> = ip_before
            .glyphs
            .iter()
            .filter(|g| g.unicode == "W")
            .map(|g| g.glyph_uid)
            .collect();
        assert_eq!(w_uids.len(), 3);

        rewrite_page_streams(
            &mut doc_w,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: w_uids,
                replacement_ops_user_space: vec![],
                ..Default::default()
            }],
        )
        .unwrap();
        let mut after_bytes = Vec::new();
        doc_w.save_to(&mut after_bytes).unwrap();

        let bmp_orig =
            crate::rendering::PageRenderer::render_full_page_pdf_bytes(&orig_bytes, 0, 144.0)
                .unwrap();
        let bmp_after =
            crate::rendering::PageRenderer::render_full_page_pdf_bytes(&after_bytes, 0, 144.0)
                .unwrap();
        let rightmost_dark_x = |bmp: &crate::rendering::RgbaBitmap| -> u32 {
            let mut max_x = 0;
            for y in 210..260 {
                for x in 100..400 {
                    let idx = ((y * bmp.width + x) * 4) as usize;
                    if bmp.pixels[idx] < 120 {
                        max_x = max_x.max(x);
                    }
                }
            }
            max_x
        };
        let x_orig = rightmost_dark_x(&bmp_orig);
        let x_after = rightmost_dark_x(&bmp_after);
        assert!(
            x_orig.abs_diff(x_after) <= 1,
            "M1 failure: surviving 'I' drifted after suppressing 'WWW': orig_px={x_orig}, after_px={x_after}"
        );

        // 2. M2: Split content streams `/Contents [s1, s2]` continuing one text block + M9 rotated 90-deg label
        let mut doc_ms = Document::with_version("1.7");
        let pages_id = doc_ms.new_object_id();
        let f1 = doc_ms.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let res_id = doc_ms.add_object(dictionary! { "Font" => dictionary! { "F1" => f1 } });
        let s1 = doc_ms.add_object(Stream::new(
            dictionary! {},
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![60.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal("PartOne ")]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let s2 = doc_ms.add_object(Stream::new(
            dictionary! {},
            Content {
                operations: vec![
                    Operation::new("Tj", vec![Object::string_literal("PartTwo")]),
                    Operation::new("ET", vec![]),
                    // 90-deg vertical rotated side label
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new(
                        "Tm",
                        vec![0.into(), 1.into(), (-1).into(), 0.into(), 30.into(), 400.into()],
                    ),
                    Operation::new("Tj", vec![Object::string_literal("SideRotatedLabel")]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let pid = doc_ms.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id,
            "Contents" => vec![s1.into(), s2.into()],
        });
        doc_ms.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![pid.into()], "Count" => 1 },
            ),
        );
        let cat = doc_ms.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc_ms.trailer.set("Root", cat);

        let ip_ms = interpret_page(&doc_ms, 0).unwrap();
        let blocks_ms = reconstruct_paragraphs(&ip_ms, LayoutGranularity::Paragraph, 1);
        let rot_blk = blocks_ms
            .iter()
            .find(|b| b.current.plain_text().contains("SideRotatedLabel"))
            .expect("rotated block should be detected");
        assert_eq!(
            rot_blk.capability,
            EditCapability::ManualRegionOnly,
            "M9 failure: 90-deg rotated text should be ManualRegionOnly until rotated reflow is supported"
        );

        let split_blk = blocks_ms
            .iter()
            .find(|b| b.current.plain_text().contains("PartOne"))
            .unwrap();
        assert!(
            split_blk.current.plain_text().contains("PartTwo"),
            "M2 failure: BT..ET split across /Contents streams lost Tlm/Tm continuity"
        );
        let SourceAnchor::NativeGlyphs { glyph_ids, .. } = &split_blk.source else {
            panic!("expected NativeGlyphs");
        };
        rewrite_page_streams(
            &mut doc_ms,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: glyph_ids.clone(),
                replacement_ops_user_space: vec![],
                ..Default::default()
            }],
        )
        .unwrap();
        let after_ms: String = interpret_page(&doc_ms, 0)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.unicode)
            .collect();
        assert!(
            !after_ms.contains("PartOne") && !after_ms.contains("PartTwo"),
            "M2 failure: multi-stream suppression left partial text behind: {after_ms}"
        );
    }

    #[test]
    fn test_r2_shared_top_stream_isolation_and_split_bt_et_replacement() {
        // 1. R2-B1: Page 1 and Page 2 directly share top-level `/Contents` stream `S0` containing "ABC".
        // Editing "ABC" on Page 1 MUST leave Page 2 byte-equivalent ("ABC") and visually unchanged!
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let f1 = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let res_id = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => f1 } });
        let shared_ops = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 14.into()]),
                Operation::new("Td", vec![60.into(), 720.into()]),
                Operation::new("Tj", vec![Object::string_literal("ABC")]),
                Operation::new("ET", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let s0 = doc.add_object(Stream::new(dictionary! {}, shared_ops.clone()));
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id, "Contents" => s0,
        });
        let p2 = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_id, "Contents" => s0,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![p1.into(), p2.into()], "Count" => 2 },
            ),
        );
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);

        let mut initial_bytes = Vec::new();
        doc.save_to(&mut initial_bytes).unwrap();
        let p2_pixels_before =
            crate::rendering::PageRenderer::render_full_page_pdf_bytes(&initial_bytes, 1, 72.0)
                .unwrap()
                .pixels;

        let uids_p1: Vec<u64> = interpret_page(&doc, 0)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.glyph_uid)
            .collect();
        assert_eq!(uids_p1.len(), 3);

        rewrite_page_streams(
            &mut doc,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: uids_p1,
                replacement_ops_user_space: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 14.into()]),
                    Operation::new("Td", vec![60.into(), 720.into()]),
                    Operation::new("Tj", vec![Object::string_literal("REPLACED_P1")]),
                    Operation::new("ET", vec![]),
                ],
                ..Default::default()
            }],
        )
        .unwrap();

        let txt_p1: String = interpret_page(&doc, 0)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.unicode)
            .collect();
        let txt_p2: String = interpret_page(&doc, 1)
            .unwrap()
            .glyphs
            .into_iter()
            .map(|g| g.unicode)
            .collect();
        assert_eq!(txt_p1, "REPLACED_P1", "R2-B1 failure on Page 1: {txt_p1}");
        assert_eq!(
            txt_p2, "ABC",
            "R2-B1 failure: editing Page 1 corrupted sibling Page 2 sharing /Contents! Got: {txt_p2}"
        );
        let p2_sids = crate::content::xobjects::get_page_content_stream_ids(&doc, p2);
        assert_eq!(p2_sids, vec![s0]);
        let p2_decoded_after = doc
            .get_object(p2_sids[0])
            .unwrap()
            .as_stream()
            .unwrap()
            .decompressed_content()
            .unwrap_or_else(|_| doc.get_object(p2_sids[0]).unwrap().as_stream().unwrap().content.clone());
        assert_eq!(
            p2_decoded_after, shared_ops,
            "R2-B1 failure: Page 2 decoded /Contents stream is not byte-equivalent!"
        );
        let mut rewritten_bytes = Vec::new();
        doc.save_to(&mut rewritten_bytes).unwrap();
        let p2_pixels_after =
            crate::rendering::PageRenderer::render_full_page_pdf_bytes(&rewritten_bytes, 1, 72.0)
                .unwrap()
                .pixels;
        assert_eq!(
            p2_pixels_before, p2_pixels_after,
            "R2-B1 failure: Page 2 rendered pixels changed after editing Page 1!"
        );

        // 2. R2-B2: Split `BT..ET` across `/Contents [s1, s2]` WITH non-empty replacement AND surviving `Td` line!
        let mut doc2 = Document::with_version("1.7");
        let pages2 = doc2.new_object_id();
        let f2 = doc2.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
        });
        let res2 = doc2.add_object(dictionary! { "Font" => dictionary! { "F1" => f2 } });
        let s1 = doc2.add_object(Stream::new(
            dictionary! {},
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![60.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal("PartOne ")]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let s2 = doc2.add_object(Stream::new(
            dictionary! {},
            Content {
                operations: vec![
                    Operation::new("Tj", vec![Object::string_literal("PartTwo")]),
                    Operation::new("Td", vec![0.into(), (-20).into()]),
                    Operation::new("Tj", vec![Object::string_literal("KeepLine2")]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let p_split = doc2.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages2,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res2,
            "Contents" => vec![s1.into(), s2.into()],
        });
        doc2.objects.insert(
            pages2,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![p_split.into()], "Count" => 1 },
            ),
        );
        let cat2 = doc2.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages2 });
        doc2.trailer.set("Root", cat2);

        let before2 = interpret_page(&doc2, 0).unwrap();
        let keep_before = before2
            .glyphs
            .iter()
            .find(|g| g.unicode == "K")
            .unwrap()
            .page_quad
            .points[0];
        let part_uids: Vec<u64> = before2
            .glyphs
            .iter()
            .filter(|g| g.page_quad.points[0].y < 148.0)
            .map(|g| g.glyph_uid)
            .collect();

        rewrite_page_streams(
            &mut doc2,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: part_uids,
                replacement_ops_user_space: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![60.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal("UnifiedLine1")]),
                    Operation::new("ET", vec![]),
                ],
                ..Default::default()
            }],
        )
        .unwrap();

        // Check balanced BT..ET across concatenated top-level streams!
        let mut bt_depth = 0i32;
        for sid in crate::content::xobjects::get_page_content_stream_ids(&doc2, p_split) {
            let st = doc2.get_object(sid).unwrap().as_stream().unwrap();
            let raw = st.decompressed_content().unwrap_or_else(|_| st.content.clone());
            let c = Content::decode(&raw).unwrap();
            for op in c.operations {
                if op.operator == "BT" {
                    bt_depth += 1;
                    assert_eq!(
                        bt_depth, 1,
                        "R2-B2 failure: nested BT emitted inside open split-stream BT..ET!"
                    );
                } else if op.operator == "ET" {
                    bt_depth -= 1;
                    assert_eq!(
                        bt_depth, 0,
                        "R2-B2 failure: unbalanced ET emitted across split streams!"
                    );
                }
            }
        }
        assert_eq!(bt_depth, 0);

        let after2 = interpret_page(&doc2, 0).unwrap();
        let keep_after = after2
            .glyphs
            .iter()
            .find(|g| g.unicode == "K")
            .unwrap()
            .page_quad
            .points[0];
        assert!(
            (keep_before.x - keep_after.x).abs() <= 0.05
                && (keep_before.y - keep_after.y).abs() <= 0.05,
            "R2-B2 failure: surviving KeepLine2 drifted!"
        );

        // 3. R2-M3: Times-Italic per-glyph AFM width authority (<= 0.05 pt tolerance) & unverified Type0 CMap guard!
        // In official Adobe Times-Italic.afm, 'W' = 889, 'z' = 389, 'A' = 611 (unlike Times-Roman where 'W'=944, 'z'=444, 'A'=722!).
        let mut doc_ti = Document::with_version("1.7");
        let pages_ti = doc_ti.new_object_id();
        let f_ti = doc_ti.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => "Times-Italic", "Encoding" => "WinAnsiEncoding",
        });
        let f_unver = doc_ti.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type0",
            "BaseFont" => "CustomVarLenFont", "Encoding" => "GBK-EUC-H",
        });
        let res_ti = doc_ti.add_object(dictionary! {
            "Font" => dictionary! { "FTI" => f_ti, "FUNV" => f_unver }
        });
        let s_ti = doc_ti.add_object(Stream::new(
            dictionary! {},
            Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["FTI".into(), 20.into()]),
                    Operation::new("Td", vec![50.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal("WzAKeep")]),
                    Operation::new("ET", vec![]),
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["FUNV".into(), 12.into()]),
                    Operation::new("Td", vec![50.into(), 650.into()]),
                    Operation::new("Tj", vec![Object::string_literal("AB")]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .unwrap(),
        ));
        let p_ti = doc_ti.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_ti,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => res_ti, "Contents" => s_ti,
        });
        doc_ti.objects.insert(
            pages_ti,
            Object::Dictionary(
                dictionary! { "Type" => "Pages", "Kids" => vec![p_ti.into()], "Count" => 1 },
            ),
        );
        let cat_ti = doc_ti.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_ti });
        doc_ti.trailer.set("Root", cat_ti);

        let ip_ti_before = interpret_page(&doc_ti, 0).unwrap();
        let blocks_ti = reconstruct_paragraphs(&ip_ti_before, LayoutGranularity::Paragraph, 1);
        let unver_blk = blocks_ti
            .iter()
            .find(|b| b.geometry.page_bounds().y0 > 170.0)
            .unwrap();
        assert_eq!(
            unver_blk.capability,
            EditCapability::ManualRegionOnly,
            "R2-M3 failure: Type0 font with unverified GBK-EUC-H CMap was treated as FullReflow!"
        );

        let expected_k_x = 50.0 + ((889.0 + 389.0 + 611.0) / 1000.0) * 20.0; // exact 87.78 pt (vs 92.20 pt in Times-Roman)!
        let k_before = ip_ti_before
            .glyphs
            .iter()
            .find(|g| g.unicode == "K")
            .unwrap()
            .page_quad
            .points[0]
            .x;
        assert!(
            (k_before - expected_k_x).abs() <= 0.05,
            "R2-M3 failure: Times-Italic 'WzA' advance was {k_before}, expected {expected_k_x}!"
        );
        let wza_uids: Vec<u64> = ip_ti_before
            .glyphs
            .iter()
            .filter(|g| matches!(g.unicode.as_str(), "W" | "z" | "A"))
            .map(|g| g.glyph_uid)
            .collect();
        rewrite_page_streams(
            &mut doc_ti,
            0,
            &[StreamReplacement {
                suppressed_glyph_uids: wza_uids,
                replacement_ops_user_space: vec![],
                ..Default::default()
            }],
        )
        .unwrap();
        let k_after = interpret_page(&doc_ti, 0)
            .unwrap()
            .glyphs
            .into_iter()
            .find(|g| g.unicode == "K")
            .unwrap()
            .page_quad
            .points[0]
            .x;
        assert!(
            (k_after - expected_k_x).abs() <= 0.05,
            "R2-M3 failure: surviving 'Keep' drifted to {k_after} (expected {expected_k_x} within 0.05 pt)!"
        );
    }
}
