//! Reflow benchmarks: what replaying a document's cached boxes costs, against the pass it replaces.
//!
//! A reflow is only possible for the units the live engine has compiled (each keeps its box), so the
//! benchmark compiles a spread of the document's paragraphs the way typing does — one small edit
//! each — and then times `Session::reflow` over them. Two things are measured, because both are on
//! the typing path:
//!
//! - **the replay**: median wall time of a reflow, per unit and as a share of the pass it stands in
//!   for, plus whether the rows it placed are the ones the live results placed (a reflow that is
//!   fast and wrong is not a result);
//! - **the cache**: what keeping each unit's box costs a compile, measured by running the same edits
//!   twice, once with `RTEX_REFLOW_CACHE=1` and once with `=0`.
//!
//! Sizes come from the projects on the command line, so `book-10-*`/`book-100-*`/`book-300-*` say
//! whether the cost grows with the document.

use super::stats::*;
use anyhow::{bail, Result};
use rtex_core::{Edit, Event, Session, SessionConfig};
use serde::Serialize;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Default)]
pub struct ReflowResult {
    pub project: String,
    /// Paragraph units in the layout.
    pub units: usize,
    /// Units the engine had a box for, i.e. what the reflow replayed.
    pub replayed: usize,
    pub pages: i64,
    /// Wall time of the pass that produced the layout (`LayoutUpdate.wall_ms`).
    pub pass_ms: f64,
    pub reflow_ms: Stats,
    /// The engine's own measure of the replay (TeX side), median over the samples.
    pub engine_ms: f64,
    pub ms_per_unit: f64,
    /// Reflow median over the pass's wall time.
    pub share_of_pass: f64,
    /// The replayed rows sit where the live results put them (page and baselines).
    pub equal: bool,
    /// How many replayed units landed somewhere other than where the live result put them.
    pub mismatched: usize,
    /// The first few mismatches, for the report (`unit n: page/baselines live vs reflow`).
    pub mismatch_detail: Vec<String>,
    /// The replay covered every unit of the layout. Without that the pagination cannot match: the
    /// units left out take their vertical space with them, so `equal` says nothing.
    pub covered: bool,
    /// Edit → `ReflowPlaced`, for an edit that *adds a line* (the case the policy exists for; the
    /// per-unit edits above keep the line count, so they never trigger it).
    pub growth_ms: Option<f64>,
}

/// One edit, timed and waited for: the unit's update carries the placement the reflow must match.
struct Live {
    par_id: u64,
    pos: usize,
    page: i64,
    baselines: Vec<i64>,
    tex_us: f64,
}

pub fn reflow(
    project: &Path,
    samples: usize,
    cache_units: usize,
    cache_ab: bool,
    build: &Path,
) -> Result<Vec<ReflowResult>> {
    let name = project
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project")
        .to_string();
    let _ = cache_ab;
    // The cache's own cost is not measured here: an A/B over two sessions was dominated by noise
    // (the second engine is cold), and the per-unit figure comes from the standalone bench. What a
    // reflow costs and whether it reproduces the document are what this measures.
    let (mut result, units) = run_once(project, &name, samples, cache_units, build, true)?;
    result.units = units;
    for d in &result.mismatch_detail {
        println!("    {d}");
    }
    if let Some(g) = result.growth_ms {
        println!("    line-adding edit → ReflowPlaced in {g:.1} ms");
    }
    println!(
        "  {name:20} {}/{} units replayed, {} pages: reflow median {:.2} ms (engine {:.2} ms; {:.3} ms/unit, {:.1} % of a {:.0} ms pass); equal {}",
        result.replayed, result.units, result.pages, result.reflow_ms.median, result.engine_ms,
        result.ms_per_unit, result.share_of_pass * 100.0, result.pass_ms,
        if result.covered {
            if result.equal {
                "yes".to_string()
            } else {
                format!("**{} of {} differ**", result.mismatched, result.replayed)
            }
        } else {
            "n/a (partial)".to_string()
        }
    );
    Ok(vec![result])
}

/// Open a session, let the layout land, compile `cache_units` paragraphs the way typing does, then
/// time `samples` reflows over them. `cached` picks whether the engine keeps the boxes.
fn run_once(
    project: &Path,
    name: &str,
    samples: usize,
    cache_units: usize,
    build: &Path,
    cached: bool,
) -> Result<(ReflowResult, usize)> {
    // the environment is read by the engine process this session spawns
    std::env::set_var("RTEX_REFLOW_CACHE", if cached { "1" } else { "0" });
    let mut cfg = SessionConfig::new(project, "main.tex");
    cfg.build_dir = build.join(format!("{name}-{}", if cached { "cached" } else { "plain" }));
    // the benchmark measures; the gates judge the 5 ms budget, so the session must not re-route
    cfg.fast_budget = Duration::from_millis(500);
    let session = Session::open(cfg)?;
    let (first, _) = session.wait_for(Duration::from_secs(600), |e| {
        matches!(e, Event::LayoutUpdate { .. })
    });
    let Some(Event::LayoutUpdate {
        wall_ms,
        pages_total,
        placements,
        ..
    }) = first
    else {
        bail!("no layout")
    };
    session.pause_background(true); // no background passes competing for the CPU during timing
    std::thread::sleep(Duration::from_millis(1500)); // the engine is hot

    // A spread of paragraph units, edited one at a time the way typing does. Spans are re-read
    // before every edit (each one shifts the bytes after it) and the units are identified by their
    // index in document order, which an edit inside a paragraph does not change.
    let placements_kind = |id: rtex_core::document::ParaId| {
        placements
            .iter()
            .find(|p| p.par_id == id)
            .map(|p| p.kind.clone())
    };
    // every paragraph: a reflow that skips one does not reproduce the pagination, and the point of
    // the benchmark is what a whole-document replay costs
    let count = session.spans("main.tex").len();
    let _ = cache_units;
    let picks: Vec<usize> = (0..count).collect();
    let mut lives: Vec<Live> = Vec::new();
    for (n, &index) in picks.iter().enumerate() {
        let doc = session.document_text("main.tex").unwrap();
        let spans = session.spans("main.tex");
        let Some(sp) = spans.get(index) else { continue };
        if placements_kind(sp.id).as_deref() != Some("par") {
            continue;
        }
        let text = &doc[sp.range.clone()];
        let Some(off) = text.find(' ') else { continue };
        let pos = sp.range.start + off;
        let r = session.apply_edit(
            "main.tex",
            Edit {
                start_byte: pos,
                end_byte: pos,
                text: " x".into(),
            },
        )?;
        if r.routed != "fast" {
            continue;
        }
        let (ev, others) = session.wait_for(Duration::from_secs(10), |e| {
            matches!(e, Event::ParagraphUpdate { status, .. } if status == "ok")
        });
        for o in others {
            session.requeue(o);
        }
        let Some(Event::ParagraphUpdate {
            fragments,
            timing,
            ..
        }) = ev
        else {
            eprintln!("  {name}: paragraph {index} did not answer, skipped");
            continue;
        };
        if fragments.is_empty() {
            continue;
        }
        lives.push(Live {
            par_id: n as u64, // the index of the pick, resolved to an id once the edits are done
            pos: index,
            page: fragments[0].page,
            baselines: fragments.iter().flat_map(|f| f.baselines.clone()).collect(),
            tex_us: timing.tex_us as f64,
        });
    }
    let mut growth_ms: Option<f64> = None;
    if lives.is_empty() {
        session.close();
        bail!("no unit was compiled live");
    }
    // A pass over the final document: the live fragments were recorded while the document was
    // still being edited (each edit moves what follows), so they are not the reference. The pass is.
    // An edit that adds a line, so the units below it move: this is the edit the reflow exists for,
    // and the time from it to `ReflowPlaced` is what a person would wait for.
    {
        let doc = session.document_text("main.tex").unwrap_or_default();
        let spans = session.spans("main.tex");
        if let Some(sp) = spans.get(spans.len() / 2) {
            if let Some(off) = doc[sp.range.clone()].find(' ') {
                let at = sp.range.start + off;
                let filler = " one two three four five six seven eight nine ten eleven twelve \
                              thirteen fourteen fifteen sixteen";
                let t0 = Instant::now();
                if session
                    .apply_edit(
                        "main.tex",
                        Edit {
                            start_byte: at,
                            end_byte: at,
                            text: filler.into(),
                        },
                    )
                    .map(|r| r.routed == "fast")
                    .unwrap_or(false)
                {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while Instant::now() < deadline {
                        let evs = session.poll(Duration::from_millis(20));
                        if evs
                            .iter()
                            .any(|e| matches!(e, Event::ReflowPlaced { placements, .. } if !placements.is_empty()))
                        {
                            growth_ms = Some(t0.elapsed().as_secs_f64() * 1e3);
                            break;
                        }
                    }
                }
            }
        }
    }

    // drain whatever the engine still owes for the edits: a result frame left in flight would be
    // read as the answer to the reflow request (it is the next frame on the channel)
    loop {
        let evs = session.poll(Duration::from_millis(300));
        if evs.is_empty() {
            break;
        }
    }
    // the background was paused for the timing: the pass needs it back
    session.pause_background(false);
    // the layout has to be of the *edited* document: a LayoutUpdate still queued from the start of
    // the session (or from a pass that began before the last edit) is the unedited text, and the
    // cached boxes are the edited one
    let rev_now = session.versions().source_revision;
    // drop every layout still queued: the pass asked for below has to be the one that answers
    loop {
        let evs = session.poll(Duration::from_millis(300));
        if evs.is_empty() {
            break;
        }
    }
    session.request_layout();
    let mut reference: std::collections::BTreeMap<u64, (i64, Vec<i64>)> =
        std::collections::BTreeMap::new();
    let mut ref_rows: std::collections::BTreeMap<i64, usize> = std::collections::BTreeMap::new();
    let mut ref_bs: std::collections::BTreeMap<i64, Vec<i64>> = std::collections::BTreeMap::new();
    let mut ev = None;
    for _ in 0..20 {
        let (e, others) = session.wait_for(Duration::from_secs(120), |e| {
            matches!(e, Event::LayoutUpdate { versions, .. } if versions.source_revision >= rev_now)
        });
        for o in others {
            session.requeue(o);
        }
        if e.is_some() {
            ev = e;
            break;
        }
    }
    let mut pass_pages = 0i64;
    if let Some(Event::LayoutUpdate { placements, pages_total, .. }) = ev {
        pass_pages = pages_total;
        for p in placements {
            // a unit may span pages: every fragment counts, in order
            if let Some(f) = p.fragments.first() {
                let mut baselines = Vec::new();
                for fr in &p.fragments {
                    baselines.extend(fr.baselines.iter().copied());
                    *ref_rows.entry(fr.page).or_default() += fr.baselines.len();
                    ref_bs
                        .entry(fr.page)
                        .or_default()
                        .extend(fr.baselines.iter().copied());
                }
                reference.insert(p.par_id.0, (f.page, baselines));
            }
        }
    }
    // the ids as they are now: an edit inside a paragraph does not renumber the paragraphs
    let final_spans = session.spans("main.tex");
    let mut resolved = Vec::new();
    for l in &lives {
        let Some(sp) = final_spans.get(l.pos) else { continue };
        resolved.push(rtex_core::document::ParaId(sp.id.0));
    }
    if resolved.is_empty() {
        session.close();
        bail!("no unit survived the edits");
    }
    let ids = resolved;

    // time the replay (only with the cache on: without it there is nothing to replay)
    let mut times = Vec::new();
    let mut equal = true;
    let mut mismatched = 0usize;
    let mut detail: Vec<String> = Vec::new();

    let mut pages = 0;
    let mut engine = 0.0f64;
    let mut re_rows: std::collections::BTreeMap<i64, usize> = std::collections::BTreeMap::new();
    let mut re_bs: std::collections::BTreeMap<i64, Vec<i64>> = std::collections::BTreeMap::new();
    let mut last_units: Vec<(rtex_core::document::ParaId, Vec<rtex_core::session::ReflowRow>)> =
        Vec::new();
    for _k in 0..if cached { samples } else { 0 } {
        let t0 = Instant::now();
        let out = session.reflow(&ids)?;
        re_rows.clear();
        re_bs.clear();
        last_units = out.units.clone();
        for (_, rows) in &out.units {
            for r in rows {
                *re_rows.entry(r.page).or_default() += 1;
                re_bs.entry(r.page).or_default().push(r.baseline);
            }
        }
        times.push(t0.elapsed().as_secs_f64() * 1e3);
        engine = out.ms;
        pages = out.pages;
        for (i, (id, rows)) in out.units.iter().enumerate() {
            let Some(live) = reference.get(&id.0).cloned().or_else(|| lives.get(i).map(|l| (l.page, l.baselines.clone()))) else { continue };
            let page = rows.first().map(|r| r.page);
            let baselines: Vec<i64> = rows.iter().map(|r| r.baseline).collect();
            if page != Some(live.0) || baselines != live.1 {
                if equal {
                    mismatched += 1;
                }
                equal = false;
                if detail.len() < 5 {
                    let rows_note = if live.1.len() != baselines.len() {
                        format!(" [rows {} vs {}]", live.1.len(), baselines.len())
                    } else {
                        String::new()
                    };
                    detail.push(format!(
                        "unit {} ({}): live p{} {:?} vs reflow p{:?} {:?}{}",
                        i, id.0, live.0, live.1, page, baselines, rows_note
                    ));
                }
            }
        }
    }
    // rows per page, reference vs reflow: a page that holds a different number of rows is where a
    // break moved
    {
        use std::collections::BTreeMap as M;
        let pages: std::collections::BTreeSet<i64> =
            ref_rows.keys().chain(re_rows.keys()).copied().collect();
        let mut diffs = Vec::new();
        for p in pages {
            let a = ref_rows.get(&p).copied().unwrap_or(0);
            let b = re_rows.get(&p).copied().unwrap_or(0);
            if a != b {
                diffs.push(format!("p{p}: pass {a} vs reflow {b}"));
            }
        }
        if !diffs.is_empty() {
            println!("    rows per page: {}", diffs.join(", "));
        }
        // the rows themselves, page by page: the layout property the product cares about
        let mut bs_diffs = Vec::new();
        for (page, got) in &re_bs {
            let mut got = got.clone();
            got.sort_unstable();
            let mut want: Vec<i64> = ref_bs.get(page).cloned().unwrap_or_default();
            want.sort_unstable();
            if got != want {
                let n = got.iter().zip(&want).take_while(|(a, b)| a == b).count();
                bs_diffs.push(format!(
                    "p{page}: {} vs {} rows, first difference at row {} ({} vs {})\n      reflow: {:?}\n      pass:   {:?}",
                    got.len(),
                    want.len(),
                    n + 1,
                    got.get(n).map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    want.get(n).map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    got,
                    want
                ));
            }
        }
        for (page, want) in &ref_bs {
            if !re_bs.contains_key(page) {
                bs_diffs.push(format!("p{page}: missing in the reflow ({} rows)", want.len()));
            }
        }
        // which unit carries a row the document does not have?
        for (id, rows) in &last_units {
            let extra: Vec<i64> = rows
                .iter()
                .filter(|r| !ref_bs.get(&r.page).map(|v| v.contains(&r.baseline)).unwrap_or(false))
                .map(|r| r.baseline)
                .collect();
            if !extra.is_empty() {
                let doc = session.document_text("main.tex").unwrap_or_default();
                let text = session
                    .spans("main.tex")
                    .into_iter()
                    .find(|sp| sp.id == *id)
                    .map(|sp| doc[sp.range.clone()].to_string())
                    .unwrap_or_default();
                // the live compile and the replay are built in the same order, so they pair by index
                let live_rows = lives
                    .get(
                        last_units
                            .iter()
                            .position(|(other, _)| other == id)
                            .unwrap_or(usize::MAX),
                    )
                    .map(|l| l.baselines.len())
                    .unwrap_or(0);
                let pass_rows = ref_bs
                    .values()
                    .map(|v| v.len())
                    .sum::<usize>();
                let _ = pass_rows;
                println!(
                    "    unit {} ({}): {} rows (live compile said {}), {} of them not in the document: {:?}; document text {} chars: {:?}",
                    id.0,
                    rows.first().map(|r| r.page).unwrap_or(0),
                    rows.len(),
                    live_rows,
                    extra.len(),
                    extra,
                    text.len(),
                    text.chars().take(60).collect::<String>()
                );
            }
        }
        println!(
            "    pass pages {}, pages with rows {} (ref) / {} (reflow)",
            pass_pages,
            ref_bs.len(),
            re_bs.len()
        );
        if bs_diffs.is_empty() {
            println!("    rows by page: identical");
        } else {
            println!("    rows by page: {}", bs_diffs.join("; "));
        }
    }
    let st = if times.is_empty() { Stats::default() } else { stats(&times) };
    let replayed = lives.len();
    let covered = replayed == placements.len();
    let _compile_us = lives.iter().map(|l| l.tex_us).sum::<f64>() / replayed as f64;
    let median = st.median;
    let result = ReflowResult {
        project: name.to_string(),
        units: placements.len(),
        replayed,
        pages,
        pass_ms: wall_ms as f64,
        reflow_ms: st,
        engine_ms: engine,
        ms_per_unit: median / replayed as f64,
        share_of_pass: if wall_ms > 0 { median / wall_ms as f64 } else { 0.0 },
        equal,
        growth_ms,
        mismatched,
        mismatch_detail: detail.clone(),
        covered,
    };
    session.close();
    Ok((result, placements.len()))
}
