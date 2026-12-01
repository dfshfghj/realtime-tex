//! Speculative typesetting for the editor caret. Only the preview receives the result.

use super::events::{CaretStatus, Event};
use super::state::{FastRequest, Shared};
use super::Session;
use crate::document::{in_math_at, SpanKind};
use crate::engine::CompileResult;
use std::sync::atomic::Ordering::SeqCst;

const PROBE: char = '\u{f0000}';

impl Session {
    /// Queue the latest math caret position, identified by the host's selection serial.
    pub fn move_caret(&self, path: &str, byte: usize, id: u64) -> CaretStatus {
        let s = &self.shared;
        {
            let mut pending = s.pending_caret.lock();
            s.latest_caret.store(id, SeqCst);
            *pending = None;
        }
        let path = self.rel_key(path);
        let files = s.files.lock();
        let Some(fb) = files.get(&path) else {
            return CaretStatus::Text;
        };
        if !fb.text.is_char_boundary(byte) {
            return CaretStatus::Hold;
        }
        let Some(span) = fb.spans.iter().find(|sp| sp.range.contains(&byte)) else {
            return CaretStatus::Text;
        };
        let offset = byte - span.range.start;
        if matches!(span.kind, SpanKind::Preamble | SpanKind::Trailer)
            || !in_math_at(&fb.text[span.range.clone()], offset)
        {
            return CaretStatus::Text;
        }
        let layout = s.layout.lock();
        if layout.unit(span.id).is_none() {
            return CaretStatus::Hold;
        }
        let revision = s.source_revision.load(SeqCst);
        let (req, _) = self.route_span(
            &path,
            &files,
            fb,
            span,
            revision,
            0,
            &layout,
            &s.policy.lock(),
        );
        let Some(mut req) = req else {
            return CaretStatus::Hold;
        };
        if !req.source.is_char_boundary(offset) || req.source.contains(PROBE) {
            return CaretStatus::Hold;
        }
        req.source.insert(offset, PROBE);
        req.caret_id = Some(id);
        // A caret compile has its own result handling and never records an eligibility verdict.
        req.probe = false;
        let mut pending = s.pending_caret.lock();
        if s.latest_caret.load(SeqCst) != id {
            return CaretStatus::Hold;
        }
        *pending = Some(req);
        drop(pending);
        s.pending_signal.0.send(()).ok();
        CaretStatus::Queued
    }
}

pub(super) fn current(s: &Shared, req: &FastRequest) -> bool {
    req.caret_id == Some(s.latest_caret.load(SeqCst))
        && s.source_revision.load(SeqCst) == req.versions.source_revision
        && s.engine_generation.load(SeqCst) == req.versions.engine_generation
        && s.layout.lock().layout_version == req.versions.layout_version
}

pub(super) fn deliver(s: &Shared, req: FastRequest, result: CompileResult) {
    if !current(s, &req)
        || !result.errors.is_empty()
        || result.internal.is_some()
        || !result.leaks.is_empty()
        || result.status == "error"
        || (req.pics_n > 0 && result.pics_seen.is_some_and(|n| n != req.pics_n as i64))
        || (req.pics_required && result.pics_used != Some(req.pics_n as i64))
    {
        return;
    }
    let (Some(id), Some(marker), Some(mut dl)) = (req.caret_id, result.caret, result.dl) else {
        return;
    };
    dl.images.extend(result.images);
    let Some(line) = marker.row.checked_sub(1).and_then(|i| dl.lines.get(i)) else {
        return;
    };
    let rows: Vec<_> = dl.lines.iter().map(|line| (line.x, line.y)).collect();
    let layout = s.layout.lock();
    if layout.layout_version != req.versions.layout_version {
        return;
    }
    let Some((fragments, _)) = layout.fragments(req.par_id, &rows) else {
        return;
    };
    if !layout.fragments_on_page(&fragments) {
        return;
    }
    let row = marker.row as i64;
    let Some(fragment) = fragments
        .iter()
        .find(|f| (f.first_line..=f.last_line).contains(&row))
    else {
        return;
    };
    let i = (row - fragment.first_line) as usize;
    s.events
        .send(Event::CaretUpdate {
            id,
            par_id: req.par_id,
            versions: req.versions,
            page: fragment.page,
            x: marker.x - line.x + fragment.xs[i],
            y: marker.y - line.y + fragment.baselines[i],
            height: marker.height,
            depth: marker.depth,
            fragments,
            dl,
        })
        .ok();
}
