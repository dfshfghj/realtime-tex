//! Running an instrumented full LuaLaTeX pass (`rtex-capture`) and reading its results.

use crate::texlive::TexLive;
use anyhow::{bail, Context, Result};
use rtex_dl::{DisplayList, Sp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Nfss {
    pub enc: Option<String>,
    pub family: Option<String>,
    pub series: Option<String>,
    pub shape: Option<String>,
    pub size: Option<String>,
    pub baselineskip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ParaBegin {
    pub line: i64,
    /// Defaulted because a `begin_same` paragraph omits it (see `begin_same`).
    #[serde(default)]
    pub nest: i64,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub font: Option<i64>,
    #[serde(default)]
    pub nfss: Nfss,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub mathversion: Option<String>,
    /// `\if@nobreak` at paragraph start (true right after a heading).
    #[serde(default)]
    pub nobreak: bool,
    /// Unit the paragraph belongs to.
    #[serde(default)]
    pub unit: Option<i64>,
    /// The state fields (everything but `line` and `unit`) are the previous paragraph's: the
    /// capture leaves them out and `finalize` fills them in. A paragraph's font, colour and
    /// `\everypar` change far less often than there are paragraphs.
    #[serde(default, skip_serializing)]
    pub begin_same: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Placement {
    pub page: i64,
    /// 1-based row index within the unit.
    #[serde(default)]
    pub row: i64,
    /// Capture paragraph sequence number of the row's line (0 for display rows), and its line index.
    #[serde(default)]
    pub par: i64,
    #[serde(default)]
    pub line: i64,
    pub x: Sp,
    pub y: Sp,
    pub w: Sp,
    pub h: Sp,
    pub d: Sp,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GroupState {
    #[serde(default)]
    pub nfss: Nfss,
    #[serde(default)]
    pub color: Option<String>,
}

/// Numbers per row in the capture's flat placement run: page, par, line, x, y, w, h, d. The row
/// number is the position in the run, so it is not written (see `place_row` in rtex-capture.lua).
pub const PLACEMENT_STRIDE: usize = 8;

/// Read a unit's placements: the flat run of numbers the capture writes, or the array of objects
/// an older capture wrote (`page`, `row`, …).
fn de_placements<'de, D>(d: D) -> Result<Vec<Placement>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let raw = Vec::<serde_json::Value>::deserialize(d)?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if raw[0].is_object() {
        return raw
            .into_iter()
            .map(|v| serde_json::from_value(v).map_err(D::Error::custom))
            .collect();
    }
    let nums: Vec<i64> = raw
        .into_iter()
        .map(|v| {
            v.as_i64()
                .ok_or_else(|| D::Error::custom("placement value is not an integer"))
        })
        .collect::<Result<_, _>>()?;
    if nums.len() % PLACEMENT_STRIDE != 0 {
        return Err(D::Error::custom(
            "placement run length is not a multiple of 8",
        ));
    }
    Ok(nums
        .chunks(PLACEMENT_STRIDE)
        .enumerate()
        .map(|(i, n)| Placement {
            page: n[0],
            row: i as i64 + 1,
            par: n[1],
            line: n[2],
            x: n[3],
            y: n[4],
            w: n[5],
            h: n[6],
            d: n[7],
        })
        .collect())
}

/// The same for a paragraph's optional placements (absent means the pass recorded none).
fn de_placements_opt<'de, D>(d: D) -> Result<Option<Vec<Placement>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = de_placements(d)?;
    Ok(if v.is_empty() { None } else { Some(v) })
}


/// A fast-path unit as seen by the capture run: a top-level paragraph, a block environment
/// or a heading, with the state in force when it began and where its rows were shipped.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CapturedUnit {
    pub uid: i64,
    /// "par" | "env" | "heading"
    pub kind: String,
    /// Environment or sectioning command name for env/heading units.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    pub begin_line: i64,
    #[serde(default)]
    pub end_line: Option<i64>,
    /// The file of `end_line` when it is not `file`: an `\input` file's last paragraph goes on
    /// after it.
    #[serde(default)]
    pub end_file: Option<String>,
    #[serde(default)]
    pub nest: i64,
    #[serde(default)]
    pub seqs: Vec<i64>,
    #[serde(default, deserialize_with = "de_placements")]
    pub placements: Vec<Placement>,
    #[serde(default)]
    pub rows: i64,
    /// Counter values that changed since the previous unit (delta encoding; see `abs_counters`).
    /// An empty Lua table arrives as `[]`, hence the loose type.
    #[serde(default)]
    pub counters: serde_json::Value,
    /// Counters the unit advanced: name → value at the unit's end (absent when none).
    #[serde(default)]
    pub advanced: Option<BTreeMap<String, i64>>,
    /// `\the<counter>` bodies that changed since the previous unit (delta; see `abs_thefmt`).
    #[serde(default)]
    pub thefmt: serde_json::Value,
    /// Absolute `\the<counter>` bodies at unit begin (filled by `CaptureJson::finalize`).
    #[serde(skip)]
    pub abs_thefmt: BTreeMap<String, String>,
    /// Meanings of the macros the body (re)defines that changed since the previous unit (delta).
    #[serde(default)]
    pub macros: serde_json::Value,
    /// Absolute meanings at unit begin (filled by `CaptureJson::finalize`).
    #[serde(skip)]
    pub abs_macros: BTreeMap<String, String>,
    #[serde(default)]
    pub everypar: String,
    #[serde(default)]
    pub nobreak: bool,
    #[serde(default)]
    pub afterindent: bool,
    #[serde(default)]
    pub noskipsec: bool,
    /// A heading the class sets run-in (`\paragraph`, IEEEtran's `\subsubsection`): its title
    /// goes into the next paragraph or list item, whose lines the unit has.
    #[serde(default)]
    pub runin: bool,
    #[serde(default)]
    pub nfss: Nfss,
    #[serde(default)]
    pub color: Option<String>,
    /// A paragraph after which a group was still open: the font and color in that group (`nfss`
    /// and `color` are the ones outside of it).
    #[serde(default)]
    pub group: Option<GroupState>,
    #[serde(default)]
    pub ints: BTreeMap<String, i64>,
    #[serde(default)]
    pub dims: BTreeMap<String, i64>,
    #[serde(default)]
    pub glues: BTreeMap<String, Vec<f64>>,
    #[serde(default)]
    pub parshape: Option<serde_json::Value>,
    /// The context block (`ints` … `parshape`) is the previous unit's: the fields are absent from
    /// the capture and `finalize` fills them in. Context repeats from unit to unit, and it was
    /// half of the capture JSON. It is an encoding detail, so it is not part of what a
    /// `CaptureJson` says: `finalize` resolves it and nothing serialises it.
    #[serde(default, skip_serializing)]
    pub ctx_same: bool,
    /// Absolute counter values at unit begin (filled by `CaptureJson::finalize`).
    #[serde(skip)]
    pub abs_counters: BTreeMap<String, i64>,
}

impl CapturedParagraph {
    /// How many lines the \parshape beside a wrapfig figure describes (0 elsewhere).
    pub fn line_widths(&self) -> usize {
        self.parshape
            .as_ref()
            .and_then(|s| s.as_array())
            .map_or(0, Vec::len)
    }
}

/// A paragraph as seen by `pre_linebreak_filter` in the instrumented run, with its context.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CapturedParagraph {
    pub seq: i64,
    pub groupcode: String,
    pub nest: i64,
    pub end_line: i64,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub lines: Option<i64>,
    #[serde(default)]
    pub ints: BTreeMap<String, i64>,
    #[serde(default)]
    pub dims: BTreeMap<String, i64>,
    #[serde(default)]
    pub glues: BTreeMap<String, Vec<f64>>,
    #[serde(default)]
    pub parshape: Option<serde_json::Value>,
    #[serde(default)]
    pub everypar: String,
    #[serde(default)]
    pub flags: BTreeMap<String, i64>,
    /// The context block is the previous paragraph's (see `CapturedUnit::ctx_same`).
    #[serde(default, skip_serializing)]
    pub ctx_same: bool,
    #[serde(default)]
    pub begin: Option<ParaBegin>,
    #[serde(default, deserialize_with = "de_placements_opt")]
    pub placements: Option<Vec<Placement>>,
}

impl CapturedParagraph {
    pub fn is_top_level(&self) -> bool {
        self.groupcode.is_empty() && self.nest == 1
    }
    /// Source line range (1-based, inclusive start, inclusive end as reported by the filter).
    pub fn start_line(&self) -> Option<i64> {
        self.begin.as_ref().map(|b| b.line)
    }
    /// The context the fast server needs (serialized as the `ctx` of a `context` request).
    pub fn context_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ints": self.ints, "dims": self.dims, "glues": self.glues,
            "parshape": self.parshape, "everypar": self.everypar,
            "begin": self.begin,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CaptureJson {
    pub version: i64,
    pub jobname: String,
    pub pages: i64,
    /// Byte boundaries of the page display lists in the background pass's page stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_offsets: Option<Vec<u64>>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub paragraphs: Vec<CapturedParagraph>,
    #[serde(default)]
    pub units: Vec<CapturedUnit>,
    /// LaTeX counter names known to the document (from `\cl@@ckpt`).
    #[serde(default)]
    pub counters: Vec<String>,
    /// Where this pass drew each picture environment (`file:line` → position), for the
    /// picture cache. An empty Lua table arrives as `[]`, hence the loose type.
    #[serde(default)]
    pub pics: serde_json::Value,
    /// Keys of cached pictures whose skipped body did not end on the line the source scan
    /// predicted (the cache forgets them; see `piccache::PicCache::absorb`).
    #[serde(default)]
    pub pic_mismatch: Vec<String>,
}

impl CaptureJson {
    /// `pics` as a map (empty when the pass recorded none).
    pub fn recorded_pics(&self) -> BTreeMap<String, crate::piccache::RecordedPic> {
        serde_json::from_value(self.pics.clone()).unwrap_or_default()
    }

    /// Reconstruct absolute counter values from the per-unit deltas (units are in document order).
    ///
    /// The context block (`ints`, `dims`, `glues`, `nfss`, `color`, `everypar`, `parshape`) arrives
    /// as a delta too: the capture leaves it out of every record whose block equals the last full
    /// one and sets `ctx_same`. Both lists are in document order, so a single pass forward fills
    /// the missing blocks in — the resulting struct is exactly what the capture used to write in
    /// full, which is what every reader of a `CaptureJson` sees.
    pub fn finalize(&mut self) {
        expand_unit_ctx(&mut self.units);
        expand_par_ctx(&mut self.paragraphs);
        expand_begin(&mut self.paragraphs);
        let mut acc: BTreeMap<String, i64> = BTreeMap::new();
        let mut fmt: BTreeMap<String, String> = BTreeMap::new();
        let mut mac: BTreeMap<String, String> = BTreeMap::new();
        for u in &mut self.units {
            if let serde_json::Value::Object(m) = &u.counters {
                for (k, v) in m {
                    if let Some(n) = v.as_i64() {
                        acc.insert(k.clone(), n);
                    }
                }
            }
            if let serde_json::Value::Object(m) = &u.thefmt {
                for (k, v) in m {
                    if let Some(b) = v.as_str() {
                        fmt.insert(k.clone(), b.to_string());
                    }
                }
            }
            if let serde_json::Value::Object(m) = &u.macros {
                for (k, v) in m {
                    if let Some(b) = v.as_str() {
                        mac.insert(k.clone(), b.to_string());
                    }
                }
            }
            u.abs_counters = acc.clone();
            u.abs_thefmt = fmt.clone();
            u.abs_macros = mac.clone();
        }
    }
    pub fn unit(&self, uid: i64) -> Option<&CapturedUnit> {
        self.units.iter().find(|u| u.uid == uid)
    }
}

#[derive(Debug, Clone, Default)]
struct UnitCtx {
    ints: BTreeMap<String, i64>,
    dims: BTreeMap<String, i64>,
    glues: BTreeMap<String, Vec<f64>>,
    nfss: Nfss,
    color: Option<String>,
    everypar: String,
    parshape: Option<serde_json::Value>,
}

/// Fill in the context blocks a `ctx_same` unit left out (see `CaptureJson::finalize`). A record
/// that carries its own block keeps it: it is the one the following `ctx_same` records copy.
fn expand_unit_ctx(units: &mut [CapturedUnit]) {
    let mut prev = UnitCtx::default();
    for u in units {
        if u.ctx_same {
            u.ints = prev.ints.clone();
            u.dims = prev.dims.clone();
            u.glues = prev.glues.clone();
            u.nfss = prev.nfss.clone();
            u.color = prev.color.clone();
            u.everypar = prev.everypar.clone();
            u.parshape = prev.parshape.clone();
        } else {
            prev = UnitCtx {
                ints: u.ints.clone(),
                dims: u.dims.clone(),
                glues: u.glues.clone(),
                nfss: u.nfss.clone(),
                color: u.color.clone(),
                everypar: u.everypar.clone(),
                parshape: u.parshape.clone(),
            };
        }
    }
}

/// The same for paragraphs, whose block has no font or colour of its own (`begin` carries those).
fn expand_par_ctx(paras: &mut [CapturedParagraph]) {
    let mut ints: BTreeMap<String, i64> = BTreeMap::new();
    let mut dims: BTreeMap<String, i64> = BTreeMap::new();
    let mut glues: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut everypar = String::new();
    let mut parshape: Option<serde_json::Value> = None;
    for p in paras {
        if p.ctx_same {
            p.ints = ints.clone();
            p.dims = dims.clone();
            p.glues = glues.clone();
            p.everypar = everypar.clone();
            p.parshape = parshape.clone();
        } else {
            ints = p.ints.clone();
            dims = p.dims.clone();
            glues = p.glues.clone();
            everypar = p.everypar.clone();
            parshape = p.parshape.clone();
        }
    }
}

/// Fill in the state fields a `begin_same` paragraph left out: everything but `line` and `unit`,
/// which every paragraph writes for itself.
fn expand_begin(paras: &mut [CapturedParagraph]) {
    let mut prev: Option<ParaBegin> = None;
    for p in paras {
        let Some(b) = p.begin.as_mut() else { continue };
        if b.begin_same {
            if let Some(q) = &prev {
                b.nest = q.nest;
                b.file = q.file.clone();
                b.font = q.font;
                b.nfss = q.nfss.clone();
                b.color = q.color.clone();
                b.mathversion = q.mathversion.clone();
                b.nobreak = q.nobreak;
            }
        } else {
            prev = Some(b.clone());
        }
    }
}

#[derive(Debug)]
pub struct CaptureResult {
    pub out_dir: PathBuf,
    pub jobname: String,
    pub json: CaptureJson,
    pub pdf: PathBuf,
    pub log: PathBuf,
    pub wall: std::time::Duration,
    pub exit_ok: bool,
}

impl CaptureResult {
    pub fn page(&self, n: i64) -> Result<DisplayList> {
        Ok(DisplayList::from_binary(&self.page_bytes(n)?)?)
    }
    /// The capture's binary display list of page `n`.
    pub fn page_bytes(&self, n: i64) -> Result<Vec<u8>> {
        self.page_reader()?.read(n)
    }
    pub(crate) fn page_reader(&self) -> Result<PageReader<'_>> {
        let stream = if let Some(offsets) = &self.json.page_offsets {
            anyhow::ensure!(
                i64::try_from(offsets.len())
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    == Some(self.json.pages)
                    && offsets.first() == Some(&0),
                "invalid capture page offsets"
            );
            if self.json.pages > 0 {
                let path = self
                    .out_dir
                    .join(format!("{}.rtex-pages.bin", self.jobname));
                let file = std::fs::File::open(&path)
                    .with_context(|| format!("opening {}", path.display()))?;
                let len = file.metadata()?.len();
                anyhow::ensure!(
                    offsets.last() == Some(&len) && offsets.windows(2).all(|w| w[0] <= w[1]),
                    "invalid capture page offsets in {}",
                    path.display()
                );
                Some((file, offsets.as_slice()))
            } else {
                None
            }
        } else {
            None
        };
        Ok(PageReader {
            cap: self,
            stream,
            position: 0,
        })
    }
    pub fn paragraph(&self, seq: i64) -> Option<&CapturedParagraph> {
        self.json.paragraphs.iter().find(|p| p.seq == seq)
    }
}

pub(crate) struct PageReader<'a> {
    cap: &'a CaptureResult,
    stream: Option<(std::fs::File, &'a [u64])>,
    position: u64,
}

impl PageReader<'_> {
    pub(crate) fn read(&mut self, n: i64) -> Result<Vec<u8>> {
        if let Some((file, offsets)) = &mut self.stream {
            use std::io::{Read, Seek, SeekFrom};

            anyhow::ensure!(
                (1..=self.cap.json.pages).contains(&n),
                "missing capture page {n}"
            );
            let i = usize::try_from(n)?;
            let (start, end) = (offsets[i - 1], offsets[i]);
            anyhow::ensure!(end > start, "missing capture page {n}");
            if start != self.position {
                self.position = file.seek(SeekFrom::Start(start))?;
            }
            let mut bytes = vec![0; usize::try_from(end - start)?];
            file.read_exact(&mut bytes)
                .with_context(|| format!("reading capture page {n}"))?;
            self.position = end;
            return Ok(bytes);
        }
        let path = self
            .cap
            .out_dir
            .join(format!("{}.rtex-page{n}.bin", self.cap.jobname));
        std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
    }
}

/// Run `lualatex '\RequirePackage{rtex-capture}\input{main}'` in `src_dir`, writing to `out_dir`.
/// `instrumented=false` runs the same build without the capture package (clean reference).
pub fn run_capture(
    tl: &TexLive,
    src_dir: &Path,
    main: &str,
    out_dir: &Path,
    instrumented: bool,
) -> Result<CaptureResult> {
    run_capture_with(tl, src_dir, main, out_dir, instrumented, "", None)
}

/// `run_capture` with extra unit environments (comma separated, `$RTEX_UNIT_ENVS`): theorem-like
/// environments the capture should treat as units. A run that takes longer than `limit` is
/// killed and fails.
pub fn run_capture_with(
    tl: &TexLive,
    src_dir: &Path,
    main: &str,
    out_dir: &Path,
    instrumented: bool,
    unit_envs: &str,
    limit: Option<Duration>,
) -> Result<CaptureResult> {
    let (mut cmd, jobname, out_dir) =
        capture_command(tl, src_dir, main, out_dir, instrumented, unit_envs)?;
    let hook = crate::texlive::INPUT_PATH_HOOK;
    cmd.arg(if instrumented {
        format!("{hook}\\RequirePackage{{rtex-capture}}\\input{{{main}}}")
    } else {
        format!("{hook}\\input{{{main}}}")
    });
    let t0 = Instant::now();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = crate::texlive::spawn(&mut cmd).context("spawning lualatex")?;
    let (status, stdout) = wait_within(&mut child, limit)?;
    collect_capture(
        &out_dir,
        &jobname,
        instrumented,
        status,
        &stdout,
        t0.elapsed(),
    )
}

/// Wait for a pass's lualatex, reading its stdout (a full pipe would block it). After `limit`
/// it is killed and the pass fails: a document can loop forever (`\directlua{while true do
/// end}`), and nothing else stops a pass.
pub fn wait_within(child: &mut Child, limit: Option<Duration>) -> Result<(ExitStatus, Vec<u8>)> {
    let mut so = child
        .stdout
        .take()
        .context("lualatex without a stdout pipe")?;
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        tx.send(b).ok();
    });
    // stdout closes when lualatex exits
    let stdout = match limit {
        None => rx.recv().unwrap_or_default(),
        Some(limit) => match rx.recv_timeout(limit) {
            Ok(b) => b,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "lualatex was stopped after {} s, the time limit of a pass (does the document \
                     loop forever?)",
                    limit.as_secs_f64()
                );
            }
        },
    };
    Ok((child.wait().context("waiting for lualatex")?, stdout))
}

/// The lualatex command for a pass over `src_dir`, without its final `\input` argument.
/// Returns (command, jobname, canonical out_dir).
pub fn capture_command(
    tl: &TexLive,
    src_dir: &Path,
    main: &str,
    out_dir: &Path,
    instrumented: bool,
    unit_envs: &str,
) -> Result<(Command, String, std::path::PathBuf)> {
    std::fs::create_dir_all(out_dir)?;
    let out_dir = crate::paths::canonical(out_dir)?;
    crate::background::mirror_dirs(src_dir, &out_dir, 0)?;
    let jobname = Path::new(main)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main")
        .to_string();
    // a run that ends in the preamble (\stop) writes no capture: never collect the last one's
    let _ = std::fs::remove_file(out_dir.join(format!("{jobname}.rtex.json")));
    // nor its PDF: a run that stops before its first page writes none
    let _ = std::fs::remove_file(out_dir.join(format!("{jobname}.pdf")));
    // nor a page of the pass that ran here before, should this run fail to write one
    let page_prefix = format!("{jobname}.rtex-page");
    for e in std::fs::read_dir(&out_dir)?.flatten() {
        if e.file_name().to_string_lossy().starts_with(&page_prefix) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let mut cmd = tl.lualatex_cmd(src_dir);
    cmd.arg("-interaction=nonstopmode")
        .arg("-file-line-error")
        .arg(format!("--jobname={jobname}"))
        .arg(format!(
            "--output-directory={}",
            crate::paths::tex(&out_dir)
        ))
        .env("RTEX_CAPTURE_DIR", &out_dir)
        .env(
            "RTEX_CAPTURE_PAGE_STREAM",
            if instrumented { "1" } else { "0" },
        )
        .env("RTEX_UNIT_ENVS", unit_envs);
    Ok((cmd, jobname, out_dir))
}

/// Read the outputs of a finished pass (log, PDF, capture JSON when instrumented).
pub fn collect_capture(
    out_dir: &Path,
    jobname: &str,
    instrumented: bool,
    status: ExitStatus,
    stdout: &[u8],
    wall: std::time::Duration,
) -> Result<CaptureResult> {
    let (exit_ok, exit_code) = (status.success(), status.code());
    // killed by a signal (a CPU limit, the OOM killer): its outputs are partial, whatever
    // pages it wrote
    if exit_code.is_none() {
        bail!("lualatex was killed ({status})");
    }
    let log = out_dir.join(format!("{jobname}.log"));
    let pdf = out_dir.join(format!("{jobname}.pdf"));
    let json = if instrumented {
        let jp = out_dir.join(format!("{jobname}.rtex.json"));
        if !jp.exists() {
            bail!(
                "capture run produced no {}; lualatex exit {:?}\n{}",
                jp.display(),
                exit_code,
                String::from_utf8_lossy(stdout)
                    .chars()
                    .rev()
                    .take(2000)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>()
            );
        }
        {
            let mut j: CaptureJson = serde_json::from_str(&std::fs::read_to_string(&jp)?)
                .with_context(|| format!("parsing capture json {}", jp.display()))?;
            j.finalize();
            j
        }
    } else {
        CaptureJson {
            jobname: jobname.to_string(),
            ..Default::default()
        }
    };
    Ok(CaptureResult {
        out_dir: out_dir.to_path_buf(),
        jobname: jobname.to_string(),
        json,
        pdf,
        log,
        wall,
        exit_ok,
    })
}
