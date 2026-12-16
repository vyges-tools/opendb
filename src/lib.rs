// SPDX-License-Identifier: Apache-2.0
//! `vyges-opendb` — a safe, ergonomic Rust API over OpenROAD's OpenDB (`libodb`).
//!
//! Wraps the low-level [`vyges_opendb_lib`] FFI: an owned [`Db`] handle, `&self` for reads and
//! `&mut self` for edits (so Rust's borrow checker enforces no read-while-mutate aliasing),
//! and typed [`Error`]s from the C++ layer. Objects are addressed by name.
//!
//! The write primitives + [`Db::insert_buffer`] are the building blocks for the ECO applier
//! (`InsertECOBuffers`). Legalization (incremental routing / detailed placement) is delegated
//! to the OpenROAD engines separately — this layer only mutates the database.

// * `type_complexity` — a reader returns the C++ call's rows as plain tuples, field for field in
//   the order the call yields them; an alias per row would name each shape once and hide it at
//   every call site that destructures it.
// * `too_many_arguments` — a setter takes the C++ call's arguments one for one (the generated
//   accessors included), so the call sites can be read against it.
#![allow(clippy::type_complexity)]
#![allow(clippy::too_many_arguments)]

// The libodb-backed surface (`Db`, `eco`) is unix-only — libodb is not built on non-unix
// targets. `Error`/`Result` stay cross-platform. See vyges-opendb-lib for the rationale.

// The crate's own name inside it: the command-line entry ([`cli_main`]) is built into the
// library too, and its `vyges_opendb::…` paths resolve here.
extern crate self as vyges_opendb;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use cxx::UniquePtr;
#[cfg(unix)]
use vyges_opendb_lib as sys;

#[cfg(unix)]
/// The OpenROAD commit the underlying `libodb` is built from, re-exported so every engine can
/// report the pin it is actually running without carrying a SHA of its own.
///
/// 🔑 **This is the inheritance point.** Each engine already depends on this crate, so the pin
/// arrives with no new plumbing: `openroad-pin.yaml` → `opendb-lib` → here → the engine's
/// `--describe` and its report. See [`vyges_opendb_lib::OPENROAD_PIN`] for what it can and cannot
/// tell you — it names the pin a binary was BUILT against, which is exactly what a harness needs
/// to compare against the oracle it is about to launch.
pub use vyges_opendb_lib::OPENROAD_PIN;

pub mod blox;
#[cfg(unix)]
pub mod d2d;
#[cfg(unix)]
pub mod diodes;
pub mod eco;
pub mod enclosure_edge;
pub mod eol_enclosure;
#[cfg(unix)]
pub mod gds;
#[cfg(unix)]
pub mod gds_layers;
pub mod joint_corner;
pub mod masks;
pub mod masks_decomp;
pub mod masks_forbidden;
pub mod masks_sep;
pub mod masks_check;
pub mod masks_geom;
pub mod masks_log;
pub mod masks_balance;
pub mod prl_two_sides;
#[cfg(unix)]
pub mod nets3d;
#[cfg(unix)]
pub mod oasis;
#[cfg(unix)]
pub mod report;
pub mod verilog;
#[cfg(unix)]
pub mod verilog_link;
#[cfg(unix)]
pub mod view3d;

/// Errors from the OpenDB layer or path handling.
#[derive(Debug)]
pub enum Error {
    /// An error surfaced by the C++ OpenDB layer.
    Odb(String),
    /// A path that is not valid UTF-8.
    NonUtf8Path,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Odb(m) => write!(f, "{m}"),
            Error::NonUtf8Path => write!(f, "path is not valid UTF-8"),
        }
    }
}
impl std::error::Error for Error {}
impl From<cxx::Exception> for Error {
    fn from(e: cxx::Exception) -> Self {
        Error::Odb(explain(e.what()))
    }
}

/// Turn libodb's exception text into a reason a user can act on.
///
/// ⛔ `utl::Logger::error` throws an exception whose text is ONLY the code (`ODB-0421`); the message
/// went to the log. And the readers log the real input mistakes as warnings prefixed `error:` before
/// failing with a generic error — `ODB-0421 DEF parser returns an error!` after a thousand
/// `ODB-0092 error: unknown library cell referenced (…) for instance (…)`. Reported as-is, the user
/// gets `ODB-0421` and nothing to go on.
///
/// So a bare code is rebuilt from what libodb recorded (see `vyges_opendb_lib::take_diagnostics`):
/// the error's own message, then each `error:` warning that preceded it — grouped by code, counted,
/// with its first occurrence — and a hint for the input mistakes that have one. Any other exception
/// text passes through unchanged.
#[cfg(unix)]
fn explain(what: &str) -> String {
    if !is_bare_code(what) {
        return what.to_string();
    }
    explain_from(what, &sys::take_diagnostics())
}
#[cfg(not(unix))]
fn explain(what: &str) -> String {
    what.to_string()
}

/// `ODB-0421`, `GRT-0116` — a tool name and a four-digit id, nothing else.
fn is_bare_code(s: &str) -> bool {
    let Some((tool, id)) = s.split_once('-') else { return false };
    !tool.is_empty() && tool.bytes().all(|b| b.is_ascii_uppercase()) && id.len() == 4 && id.bytes().all(|b| b.is_ascii_digit())
}

/// `[WARNING ODB-0092] error: unknown …` -> (`ODB-0092`, `unknown …`). The `error:` prefix is how the
/// readers mark a warning that is really an input error; it is dropped from the text, not the meaning.
fn split_diagnostic(text: &str) -> Option<(String, String)> {
    let rest = text.trim().strip_prefix('[')?;
    let (head, body) = rest.split_once(']')?;
    let code = head.split_whitespace().find(|t| is_bare_code(t))?.to_string();
    let body = body.trim();
    let body = body.strip_prefix("error:").or_else(|| body.strip_prefix("Error:")).unwrap_or(body).trim();
    Some((code, body.to_string()))
}

/// The rebuilt reason. Pure, so it is testable without a database.
fn explain_from(code: &str, diagnostics: &[(i32, String)]) -> String {
    const SPDLOG_ERR: i32 = 4;
    let parsed: Vec<(i32, bool, String, String)> = diagnostics
        .iter()
        .filter_map(|(level, text)| {
            let marked = text.contains("] error:") || text.contains("] Error:");
            split_diagnostic(text).map(|(c, b)| (*level, marked, c, b))
        })
        .collect();
    // The error's own message: the last error-level record with this code.
    let own = parsed.iter().rev().find(|(l, _, c, _)| *l >= SPDLOG_ERR && c == code).map(|(_, _, _, b)| b.clone());
    let mut out = match own {
        Some(m) => format!("{code}: {m}"),
        None => code.to_string(),
    };
    // Its causes: the warnings the reader marked as errors, grouped by code in first-seen order.
    let mut groups: Vec<(String, String, usize, bool)> = Vec::new(); // code, first text, count, saturated
    for (level, marked, c, b) in &parsed {
        if *level >= SPDLOG_ERR || !*marked && !b.starts_with("message limit") {
            continue;
        }
        let saturated = b.starts_with("message limit");
        match groups.iter_mut().find(|g| &g.0 == c) {
            Some(g) if saturated => g.3 = true,
            Some(g) => g.2 += 1,
            None if saturated => {}
            None => groups.push((c.clone(), b.clone(), 1, false)),
        }
    }
    for (c, first, n, saturated) in &groups {
        let count = if *saturated { format!("{n}+") } else { n.to_string() };
        let times = if *n == 1 && !*saturated { String::new() } else { format!(" ({count} times; first shown)") };
        out.push_str(&format!("; caused by {c}: {first}{times}"));
        if let Some(h) = hint(c) {
            out.push_str(&format!(" — {h}"));
        }
    }
    if groups.is_empty() {
        if let Some(h) = hint(code) {
            out.push_str(&format!(" — {h}"));
        }
    }
    out
}

/// What to do about the input mistakes the LEF/DEF readers report. Each is read from the message the
/// pinned source logs for that code, and says only what that message supports.
fn hint(code: &str) -> Option<&'static str> {
    Some(match code {
        "ODB-0092" => "a LEF defining that cell was not read: add the LEF of the library it belongs to (standard cells, filler/decap/tap cells, or a macro), before the DEF",
        "ODB-0148" => "check the DEF path and that it is readable",
        "ODB-0240" => "check the LEF path and that it is readable",
        "ODB-0191" | "ODB-0193" | "ODB-0212" => "the technology LEF that was read does not define it: read the technology LEF for the DEF's process and metal stack, before the DEF",
        "ODB-0122" | "ODB-0123" => "the DEF names a pin its cell's LEF does not have: the LEF and the DEF are from different library versions",
        "ODB-0228" => "read the technology LEF before any cell LEF or DEF",
        "ODB-0099" => "follows from an earlier error: the component was never created, usually because its cell is unknown",
        _ => return None,
    })
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(unix)]
/// Put the space odb's DEF writer leaves out between a routing point and the wire `MASK` after it
/// (see [`Db::write_def`]), in the NETS and SPECIALNETS sections only.
fn respace_def_masks(path: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, Write};
    let text = std::io::BufReader::new(std::fs::File::open(path)?);
    let tmp = path.with_extension("def.respace");
    let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
    let mut in_nets = false;
    for line in text.lines() {
        let line = line?;
        let t = line.trim_start();
        if t.starts_with("NETS ") || t.starts_with("SPECIALNETS ") {
            in_nets = true;
        } else if t.starts_with("END NETS") || t.starts_with("END SPECIALNETS") {
            in_nets = false;
        }
        if in_nets && line.contains(")MASK ") {
            writeln!(out, "{}", line.replace(")MASK ", ") MASK "))?;
        } else {
            writeln!(out, "{line}")?;
        }
    }
    out.flush()?;
    drop(out);
    std::fs::rename(&tmp, path)
}

fn path_str(p: impl AsRef<Path>) -> Result<String> {
    p.as_ref().to_str().map(str::to_owned).ok_or(Error::NonUtf8Path)
}

// --- centralize libodb's native (C++ utl::Logger) diagnostics through vyges-events ---
#[cfg(unix)]
fn spdlog_level_to_severity(level: i32) -> vyges_events::Severity {
    use vyges_events::Severity::*;
    // spdlog level_enum: trace0 debug1 info2 warn3 err4 critical5 off6(utl `report`)
    match level {
        0 => Trace,
        1 => Debug,
        2 => Info,
        3 => Warn,
        4 | 5 => Error,
        _ => Info,
    }
}

#[cfg(unix)]
fn forward_libodb_log(level: i32, msg: &str) {
    // utl formats "[INFO ODB-0127] <body>" — lift the ODB-0127 id as the clustering code and strip
    // the "[level id]" prefix (the event renderer re-adds its own), leaving a clean body.
    let text = msg.trim_end();
    let (code, body) = match text.strip_prefix('[').and_then(|s| s.split_once(']')) {
        Some((inner, rest)) => (
            inner.split_whitespace().find(|t| t.contains('-')),
            rest.trim_start(),
        ),
        None => (None, text),
    };
    let mut ev = vyges_events::Event::new("vyges-opendb", spdlog_level_to_severity(level), body);
    if let Some(code) = code {
        ev = ev.with_code(code);
    }
    vyges_events::emit(&ev);
}

/// Route libodb's native `utl::Logger` diagnostics (`[INFO ODB-0127] …`) through `vyges-events`,
/// centralizing odb's C++ log output with the rest of the suite's causal trail. Call once at engine
/// start; idempotent. Until called, libodb logs go only to its own stdout (unchanged behavior).
///
/// ⛔ Call it BEFORE the first [`Db::new`] / [`Db::open`]. A database created afterwards logs
/// EVENTS-ONLY: libodb's stdout sink is detached, so an engine's stdout carries nothing but its own
/// report. A database created before keeps writing to stdout as well. [`Db::with_captured_logs`]
/// works in both modes.
#[cfg(unix)]
pub fn init_events_logging() {
    sys::set_log_sink(forward_libodb_log);
}
/// No-op on non-unix (libodb is unavailable there).
#[cfg(not(unix))]
pub fn init_events_logging() {}

/// A scan terminal: a block port, or an instance terminal `(instance, mterm)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DftTerm {
    Port(String),
    Pin(String, String),
}

impl DftTerm {
    fn fields(&self) -> String {
        match self {
            DftTerm::Port(p) => format!("B\t{p}\t"),
            DftTerm::Pin(i, t) => format!("I\t{i}\t{t}"),
        }
    }
}

/// One cell of a recorded scan chain ([`Db::dft_write_scan_chains`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DftScanInst {
    pub inst: String,
    pub bits: u32,
    pub enable: DftTerm,
    pub scan_in: DftTerm,
    pub scan_out: DftTerm,
    pub clock: String,
    pub falling: bool,
}

/// A recorded scan chain: its cells in order and its own enable, in and out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DftScanChain {
    pub name: String,
    pub cells: Vec<DftScanInst>,
    pub enable: DftTerm,
    pub scan_in: DftTerm,
    pub scan_out: DftTerm,
}

/// What scan replacement does with a master's instances ([`Db::dft_scan_replace`]). A master
/// left out of the table has no Liberty cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DftMasterClass {
    /// Nothing to replace: not sequential, or a clock gate.
    Leave,
    /// Already a scan cell (reported).
    AlreadyScan,
    /// Replaced by master `to`, each old pin's net going to the mapped pin `(old, new)`.
    Replace { to: String, ports: Vec<(String, String)> },
    /// No scan cell can replace it (reported).
    NoEquivalent,
}

/// An instance's flags and its terminals' ids in its master's pin order ([`Db::insts_terminals`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstTerminals {
    pub dont_touch: bool,
    pub fixed: bool,
    pub ids: Vec<u32>,
}

/// An instance pin as the estimator reads it ([`Db::net_iterm_places`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ITermPlace {
    /// The terminal's database id.
    pub id: u32,
    /// Its average XY, else its instance's origin.
    pub x: i32,
    pub y: i32,
    /// Its instance is placed.
    pub placed: bool,
}

/// A placed instance's master box, from [`Db::inst_master_boxes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellBox {
    /// Routing layer number.
    pub layer: i64,
    pub rect: [i32; 4],
    /// The LEF mask (0: none).
    pub mask: u8,
    pub obstruction: bool,
    /// An obstruction of a BLOCK master (a memory): an area to keep out of, not metal to draw.
    pub keep_out: bool,
    /// The connected net of a pin box; empty for an obstruction or an unconnected pin.
    pub net: String,
}

/// One routed shape: a metal rectangle on a layer, or a via joining two layers.
///
/// Layers are odb layer *numbers*; resolve with [`Db::layer_name_by_number`]. Vias carry the
/// pair they join rather than a layer of their own — that pair is what makes the routing a
/// three-dimensional graph instead of a stack of unrelated per-layer pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireShape {
    /// Routing layer number, or -1 for a via.
    pub layer: i64,
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    pub is_via: bool,
    /// Via's lower layer number, -1 when not a via.
    pub via_bottom: i64,
    /// Via's upper layer number, -1 when not a via.
    pub via_top: i64,
}

impl WireShape {
    /// Does this shape touch or overlap `other` in the plane? Abutment counts: two segments
    /// that merely share an edge are electrically one piece of metal.
    pub fn touches(&self, other: &WireShape) -> bool {
        self.x0 <= other.x1 && other.x0 <= self.x1 && self.y0 <= other.y1 && other.y0 <= self.y1
    }

    /// Does this shape cover the point? Used to anchor a pin to the metal it connects to.
    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.x0 <= x && x <= self.x1 && self.y0 <= y && y <= self.y1
    }
}

/// One box of routed metal or cut, on a named layer.
///
/// Unlike [`WireShape`] a via is not one object here — it has already been decomposed into the
/// boxes it actually occupies, each on its own layer. `is_routing` separates metal (where the
/// area/side ratios apply) from cut layers (which carry their own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerBox {
    pub layer: i64,
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    pub is_routing: bool,
    /// True when this box came from a via's decomposition rather than a wire segment. Behaves
    /// like wire metal; kept for diagnosis.
    pub from_via: bool,
}

/// A track pattern's DEF mask (`TRACKS ... MASK first_mask [SAMEMASK]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TrackMask {
    /// The first track's mask, 1..=3; 0 when the pattern carries none.
    pub first_mask: u8,
    /// Every track of the pattern on `first_mask`.
    pub same_mask: bool,
}

/// A via's mask colours on a multi-patterned stack, as a DEF `MASK <top><cut><bottom>` gives them:
/// one per layer the via touches, 0 for none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ViaMask {
    pub bottom: u8,
    pub cut: u8,
    pub top: u8,
}

impl ViaMask {
    fn unpack(v: i32) -> Option<ViaMask> {
        (v != 0).then_some(ViaMask { bottom: ((v >> 4) & 3) as u8, cut: ((v >> 2) & 3) as u8, top: (v & 3) as u8 })
    }
}

/// One via box (a design via or a technology via) of a net's special wiring ([`Db::special_vias`]), addressed for
/// [`Db::set_special_via_masks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecialVia {
    pub net: String,
    pub swire: usize,
    pub sbox: usize,
    /// The bottom layer's number and landing-metal bounding box.
    pub bottom: (i64, Option<[i32; 4]>),
    pub top: (i64, Option<[i32; 4]>),
    /// Bottom, cut and top layer masks (0 = none).
    pub masks: [u8; 3],
}

/// One marker of a marker category ([`Db::category_markers`]): what a router reading violations back
/// from the database uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryMarker {
    /// The marker's layer, `None` when it has none.
    pub layer: Option<String>,
    /// Its bounding box (x0, y0, x1, y1).
    pub rect: [i32; 4],
    /// Its NET sources, in the database's source order; instance, terminal and obstruction
    /// sources are left out.
    pub source_nets: Vec<String>,
}

/// One non-via box of a net's special wiring ([`Db::special_boxes`]), addressed for
/// [`Db::set_special_box_mask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecialBox {
    pub net: String,
    /// Index of the special wire among the net's, and of the box within it.
    pub swire: usize,
    pub sbox: usize,
    pub layer: i64,
    pub rect: [i32; 4],
    /// 0 when uncoloured.
    pub mask: u8,
    /// The `dbWireShapeType` name: `"FOLLOWPIN"`, `"STRIPE"`, `"RING"`, …
    pub shape: String,
}

/// The mask-colour state at one record of [`Db::net_wire_decode`]: what odb's wire decoder holds
/// there (`getColor`, `getViaColor`). A metal colour belongs to the one point or patch right after
/// its colour op (the decoder forgets it at the next step, at the b6cfa691 pin), so the colour of
/// a segment is the colour at the point that ENDS it; a via colour carries forward until the wire
/// sets another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WireMaskState {
    /// The metal mask (1..=3) of the shapes at this record, `None` when uncoloured.
    pub color: Option<u8>,
    pub via: Option<ViaMask>,
}

impl LayerBox {
    /// Do the two boxes touch or overlap in the plane? Abutment counts.
    pub fn touches(&self, o: &LayerBox) -> bool {
        self.x0 <= o.x1 && o.x0 <= self.x1 && self.y0 <= o.y1 && o.y0 <= self.y1
    }
}

/// Which diffusion-dependent antenna limit curve to read.
///
/// An enum rather than a string so a caller cannot name a curve the database layer does not
/// know: an unrecognised selector would come back as zero points, which is indistinguishable
/// from "this layer states no such limit" — a silent pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffCurve {
    /// `ANTENNADIFFAREARATIO` — partial area.
    Par,
    /// `ANTENNACUMDIFFAREARATIO` — cumulative area.
    Car,
    /// `ANTENNADIFFSIDEAREARATIO` — partial side area. The only curve sky130 states.
    Psr,
    /// `ANTENNACUMDIFFSIDEAREARATIO` — cumulative side area.
    Csr,
    /// `ANTENNAAREADIFFREDUCEPWL` — area reduction as a function of diffusion.
    AreaDiffReduce,
    /// `ANTENNAGATEPLUSDIFF` in PWL form.
    GatePlusDiff,
}

impl DiffCurve {
    pub fn as_str(self) -> &'static str {
        match self {
            DiffCurve::Par => "par",
            DiffCurve::Car => "car",
            DiffCurve::Psr => "psr",
            DiffCurve::Csr => "csr",
            DiffCurve::AreaDiffReduce => "area_diff_reduce",
            DiffCurve::GatePlusDiff => "gate_plus_diff",
        }
    }
}

/// An OpenDB design database (owns a `dbDatabase` + its logger). Unix-only.
#[cfg(unix)]
pub struct Db {
    inner: UniquePtr<sys::OdbDb>,
}

#[cfg(unix)]
/// One gcell of a congestion map — the `dbMatrix<GCellData>` flattened to a row.
///
/// odb stores congestion as a matrix per layer (or per direction); that type does not cross the
/// FFI, and reading a whole layer one `gcell_capacity` call at a time is O(nx*ny) round trips —
/// which is exactly what a correlation gate does for every layer of every design. So the matrix
/// comes back as rows, in the matrix's own row-major order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GCellCongestion {
    pub x_idx: u32,
    pub y_idx: u32,
    pub usage: f32,
    pub capacity: f32,
}

#[cfg(unix)]
/// The lattice that top-layer pins are placed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopLayerGrid {
    pub layer: String,
    pub x_step: i32,
    pub y_step: i32,
    /// Pin size; a position is legal only if a pin this size fits there.
    pub pin_width: i32,
    pub pin_height: i32,
    /// Clearance a pin must keep from any obstruction.
    pub keepout: i32,
    pub region: (i32, i32, i32, i32),
    /// ⚠️ False means `region` is only an enclosing box. The reference does not handle a
    /// non-rectangular grid either, so this must be checked rather than assumed.
    pub region_is_rect: bool,
}

#[cfg(unix)]
/// A shape that keeps pins away, with the DEF spacing rules it carries (`SPACING`,
/// `DESIGNRULEWIDTH`). A rule it does not carry is `-1`, never `0`: a zero would read as a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuledShape {
    pub layer: i64,
    pub rect: (i32, i32, i32, i32),
    pub min_spacing: i32,
    pub effective_width: i32,
}

/// One fill rectangle ([`Db::fill_rects`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillRect {
    /// Tech layer number.
    pub layer: i64,
    /// `dbFill::maskNumber()`; 0: none.
    pub mask: u8,
    pub rect: [i32; 4],
}

#[cfg(unix)]
/// An obstruction as [`Db::obstruction_shapes_with_rules`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuledObstruction {
    pub shape: RuledShape,
    /// The outside of a polygon die.
    pub system_reserved: bool,
    /// A `+ FILLS` or `+ SLOTS` obstruction; routing metal may still run over it.
    pub fill: bool,
    pub slot: bool,
}

#[cfg(unix)]
/// A box of a bpin whose own placement status is fixed, as [`Db::bpin_shapes_with_rules`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuledBPinShape {
    pub shape: RuledShape,
    /// The term's FIRST pin is fixed, which is what makes the term itself count as fixed.
    pub term_fixed: bool,
    /// The term is POWER or GROUND.
    pub supply: bool,
}

/// Regroup a flat `(layer, x0, y0, x1, y1)` stream into tuples.
fn chunk5(v: Vec<i32>) -> Vec<(i64, i32, i32, i32, i32)> {
    v.chunks(5)
        .filter(|c| c.len() == 5)
        .map(|c| (c[0] as i64, c[1], c[2], c[3], c[4]))
        .collect()
}

/// A layer's V55 parallel-run spacing table, as [`Db::layer_v55_spacing_table`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V55Table {
    /// `getV55SpacingWidthsAndLengths`: `(widths, lengths)`, `None` when the call returns false.
    pub widths_and_lengths: Option<(Vec<u32>, Vec<u32>)>,
    /// `getV55SpacingTable`: rows by width, columns by length; `None` when the call returns false.
    pub table: Option<Vec<Vec<u32>>>,
}

/// A layer's classic TWOWIDTHS spacing table, as [`Db::layer_two_widths_spacing_table`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoWidthsSpacingTable {
    /// Row widths, in LEF order (`getTwoWidthsSpacingTableWidth`).
    pub widths: Vec<i32>,
    /// Row parallel run lengths (`getTwoWidthsSpacingTablePRL`); -1 for a row given without one.
    pub prls: Vec<i32>,
    /// `spacing[row][col]` (`getTwoWidthsSpacingTableEntry`): rows and columns both by width.
    pub spacing: Vec<Vec<i32>>,
}

impl Default for Db {
    fn default() -> Self { Db::new() }
}

impl Db {
    /// Read a `.odb` file.
    pub fn open(path: impl AsRef<Path>) -> Result<Db> {
        // A failure below is explained from what THIS read logs, never an earlier one's warnings.
        sys::clear_diagnostics();
        let inner = sys::open_db(&path_str(path)?)?;
        Ok(Db { inner })
    }

    /// An empty database — the starting point when a design is being **built** rather than read,
    /// such as loading a 3Dblox assembly, which brings its own precision and its own chips.
    pub fn new() -> Db { Db { inner: sys::new_db() } }

    /// Serialize the database to a `.odb` file.
    pub fn write(&self, path: impl AsRef<Path>) -> Result<()> {
        Ok(sys::write_db(self.r(), &path_str(path)?)?)
    }

    /// Export the design to a DEF file (libodb v1 — DEF 5.8).
    ///
    /// ⛔ **odb's DEF writer glues a wire's `MASK` to the point before it** (`( 50 50 )MASK 1
    /// ( 950 * )`, `defout_impl.cpp` writes the mask statement with no leading space), and odb's own
    /// DEF reader then refuses the file (DEFPARS-6017 "Odd punctuation"; OpenROAD issue #12165).
    /// When the technology has a multi-mask layer the written NETS section is therefore re-spaced
    /// here; nothing else in the file is touched, and a design without multi-mask layers is written
    /// exactly as odb writes it.
    pub fn write_def(&self, path: impl AsRef<Path>) -> Result<()> {
        let p = path_str(path)?;
        sys::write_def(self.r(), &p)?;
        let multi_mask = (0..sys::num_layers(self.r())?)
            .filter_map(|i| sys::nth_layer_name(self.r(), i).ok())
            .any(|l| self.layer_get_num_masks(&l) > 1);
        if multi_mask {
            respace_def_masks(Path::new(&p)).map_err(|e| Error::Odb(format!("write_def: {p}: {e}")))?;
        }
        Ok(())
    }

    /// Import a DEF into the design. `mode`: `"default"` (design from scratch), `"floorplan"`
    /// (`Odb.ApplyDEFTemplate` — update DIEAREA/TRACKS/ROWS/COMPONENTS/PINS/NETS from a template),
    /// or `"incremental"` (COMPONENTS/PINS only). Non-default modes need an existing design + libs.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    /// Set a block terminal's direction — `INPUT` / `OUTPUT` / `INOUT` / `FEEDTHRU`.
    ///
    /// ⛔ **Hand-written, so the Verilog handoff does not require `gen-write`.** It was otherwise
    /// generated into that gated surface, and `vyges-opendb` is the shipped binary.
    /// 🔑 Goes through `dbBTerm::setIoType`, which **journals** the change
    /// (`dbBTerm.cpp:326`) — writing the flag directly would leave an ECO rollback blind.
    pub fn bterm_set_io_type(&mut self, bterm: &str, io_type: &str) -> Result<()> {
        Ok(sys::bterm_set_io_type(self.r(), bterm, io_type)?)
    }

    /// Set the block's DEF output units, as `Verilog2db::makeBlock` does with `tech->getLefUnits()`.
    ///
    /// ⚠️ **This is NOT the database scale.** `dbu_per_micron` comes from the TECH when the block
    /// is created (`dbBlock.cpp:2953`), so micron conversions work without this. `def_units_`
    /// defaults to **100**, is serialized, and is compared in block equality — so a DEF written
    /// without it says 100 where sky130 should say 1000.
    pub fn block_set_def_units(&mut self, units: i32) -> Result<()> {
        Ok(sys::block_set_def_units(self.r(), units)?)
    }

    /// Set the block's bus delimiters, as `Verilog2db::makeBlock` does (`dbReadVerilog.cc:266`).
    ///
    /// ⛔ **Not optional for a design built from Verilog.** Without it bus names do not round-trip:
    /// `a[3]` written back is not the name anything else looks up. Upstream sets `'['` and `']'`
    /// immediately after creating the block, alongside `set_def_units`.
    pub fn set_bus_delimiters(&mut self, left: char, right: char) -> Result<()> {
        Ok(sys::block_set_bus_delimiters(self.r(), &left.to_string(), &right.to_string())?)
    }

    /// Read a LEF. **The first one read creates the tech**; later ones add libraries to it.
    ///
    /// 🔑 Transcribes `read_lef`'s own rule (`OpenRoad.tcl:7`): with neither `-tech` nor `-library`
    /// given, a library is always made and a tech only when the database has none. Names come from
    /// the file's rootname, as the Tcl does.
    ///
    /// ⛔ **This is what lets a design be built without OpenROAD at all** — `read_def` needs a tech
    /// and libs, and nothing on our side could create them before.
    pub fn read_lef(&mut self, lef_path: impl AsRef<Path>) -> Result<()> {
        // A failure below is explained from what THIS read logs, never an earlier one's warnings.
        sys::clear_diagnostics();
        Ok(sys::read_lef(self.r(), &path_str(lef_path)?)?)
    }

    pub fn read_def(&mut self, def_path: impl AsRef<Path>, mode: &str) -> Result<()> {
        // A failure below is explained from what THIS read logs, never an earlier one's warnings.
        sys::clear_diagnostics();
        Ok(sys::read_def(self.r(), &path_str(def_path)?, mode)?)
    }

    fn r(&self) -> &sys::OdbDb {
        self.inner.as_ref().expect("vyges-opendb: null db handle")
    }

    // ---- read / inspect ------------------------------------------------------
    pub fn block_name(&self) -> String { sys::block_name(self.r()) }
    pub fn num_insts(&self) -> usize { sys::num_insts(self.r()) }
    pub fn num_nets(&self) -> usize { sys::num_nets(self.r()) }
    pub fn num_bterms(&self) -> usize { sys::num_bterms(self.r()) }

    /// Name of the `i`-th instance (empty if out of range).
    pub fn nth_inst_name(&self, i: usize) -> String { sys::nth_inst_name(self.r(), i) }
    /// All instance names, in database order.
    ///
    /// ⛔ One pass (the generated `block_get_insts`, backed by `all_block_get_insts`), never
    /// `nth_inst_name` per index: each of those walks the table from its start, so listing that way
    /// is quadratic — 239,544 instances took 77 minutes.
    pub fn inst_names(&self) -> Vec<String> {
        self.block_get_insts()
    }
    /// First library master whose name contains `substr` (empty if none).
    pub fn find_master(&self, substr: &str) -> String { sys::find_master(self.r(), substr) }
    /// First input-signal pin name of `inst` (empty if none).
    pub fn input_pin(&self, inst: &str) -> String { sys::input_pin(self.r(), inst) }
    /// First output-signal pin name of `inst` (empty if none).
    pub fn output_pin(&self, inst: &str) -> String { sys::output_pin(self.r(), inst) }
    /// Net connected to `inst/pin` (empty if unconnected).
    pub fn net_of(&self, inst: &str, pin: &str) -> String { sys::net_of(self.r(), inst, pin) }
    /// Instance origin `(x, y)` in DBU (`(0, 0)` if not found).
    pub fn inst_location(&self, inst: &str) -> (i32, i32) {
        (sys::inst_x(self.r(), inst), sys::inst_y(self.r(), inst))
    }
    /// Name of the `i`-th block port (bterm); empty if out of range.
    pub fn nth_bterm_name(&self, i: usize) -> String { sys::nth_bterm_name(self.r(), i) }
    /// All block port (bterm) names.
    pub fn bterm_names(&self) -> Vec<String> {
        self.block_get_b_terms()
    }
    /// Net connected to block port `bterm` (empty if none).
    pub fn bterm_net(&self, bterm: &str) -> String { sys::bterm_net(self.r(), bterm) }
    /// Port first-pin origin `(x, y)` in DBU (`(0, 0)` if none).
    pub fn bterm_location(&self, bterm: &str) -> (i32, i32) {
        (sys::bterm_x(self.r(), bterm), sys::bterm_y(self.r(), bterm))
    }
    /// The master cell name of `inst` (empty if not found).
    pub fn inst_master(&self, inst: &str) -> String { sys::inst_master(self.r(), inst) }
    /// All pin (iterm) names of `inst`.
    pub fn iterm_names(&self, inst: &str) -> Vec<String> {
        (0..sys::num_iterms(self.r(), inst))
            .map(|i| sys::nth_iterm_name(self.r(), inst, i))
            .collect()
    }
    /// Port direction (`INPUT`/`OUTPUT`/`INOUT`/…; empty if not found).
    pub fn bterm_direction(&self, bterm: &str) -> String { sys::bterm_direction(self.r(), bterm) }
    /// Total routed wire length over all nets, in DBU.
    pub fn total_wire_length(&self) -> u64 { sys::total_wire_length(self.r()) }
    /// Each net's routed wire length (DBU), in net order (`nth_net_name`); `-1` = no wire.
    pub fn net_wire_lengths(&self) -> Vec<i64> { sys::net_wire_lengths(self.r()) }

    // ---- antenna ratio inputs (routed substrate) ----------------------------
    // Numerator and denominator for the antenna check in `vyges-ant`. Read off the ROUTED
    // database — the substrate where `RepairAntennas` can still act — not off a GDS.
    //
    // Areas are DBU²; the LEF states gate area in µm², so a caller computing a ratio must
    // divide by `dbu_per_micron()²` first. Mixing them silently is a ~10⁶ error on sky130.

    /// How many routing layers this net has metal on (0 if unrouted or unknown).
    pub fn num_net_wire_layers(&self, net: &str) -> usize { sys::num_net_wire_layers(self.r(), net) }
    /// Name of the net's `i`-th routing layer (empty past the end). Order is stable.
    pub fn nth_net_wire_layer(&self, net: &str, i: usize) -> String { sys::nth_net_wire_layer(self.r(), net, i) }
    /// Metal area of `net` on `layer`, in DBU². Zero if the net has no metal there.
    ///
    /// v0 bound: overlapping shapes on one layer are double-counted (raw rectangle sum, not a
    /// union). Conservative — it over-reports area, hence the ratio, hence never hides a
    /// violation — but it is a real difference from a union-area computation.
    pub fn net_wire_area_on_layer(&self, net: &str, layer: &str) -> i64 { sys::net_wire_area_on_layer(self.r(), net, layer) }
    /// Metal perimeter of `net` on `layer`, in DBU. Side area = this × [`Db::layer_thickness`].
    pub fn net_wire_perimeter_on_layer(&self, net: &str, layer: &str) -> i64 { sys::net_wire_perimeter_on_layer(self.r(), net, layer) }
    /// Layer thickness in DBU from the LEF, or 0 when the LEF states none — which a caller
    /// must not read as a zero-thickness layer. Without it, side-area ratios are unavailable.
    pub fn layer_thickness(&self, layer: &str) -> i32 { sys::layer_thickness(self.r(), layer) }
    /// Gate area (µm²) from the pin's antenna model — the ratio's denominator. Zero when the
    /// pin has no model, which means *not applicable*, not "a gate of zero area".
    pub fn mterm_antenna_gate_area(&self, master: &str, term: &str) -> f64 { sys::mterm_antenna_gate_area(self.r(), master, term) }
    /// Diffusion area (µm²) on the pin — the index into the diff-ratio PWL curves.
    ///
    /// Note the asymmetry in odb: gate area lives on the pin's antenna *model*, diffusion area
    /// directly on the `dbMTerm`. A pin can therefore carry a diffusion area while having no
    /// antenna model at all.
    pub fn mterm_antenna_diff_area(&self, master: &str, term: &str) -> f64 { sys::mterm_antenna_diff_area(self.r(), master, term) }

    /// Every routed shape on `net`, with the connectivity needed to walk it as a graph.
    ///
    /// The per-layer area accessors answer "how much metal does this net have on this layer",
    /// which is the wrong question for an antenna check: the charge a gate collects comes only
    /// from the metal *reachable from that gate* over layers at or below the one being
    /// deposited. Two gates on one net can sit on different branches and see very different
    /// metal until a higher layer joins them.
    ///
    /// One call per net rather than per shape — a per-shape accessor re-walks the wire on every
    /// query, which is quadratic exactly on the big nets that matter.
    pub fn net_wire_shapes(&self, net: &str) -> Vec<WireShape> {
        sys::net_wire_shapes(self.r(), net)
            .as_chunks::<8>().0.iter()
            .map(|c| WireShape {
                layer: c[0],
                x0: c[1] as i32,
                y0: c[2] as i32,
                x1: c[3] as i32,
                y1: c[4] as i32,
                is_via: c[5] != 0,
                via_bottom: c[6],
                via_top: c[7],
            })
            .collect()
    }

    /// Every routed box of a net, with vias **decomposed** onto the layers they occupy.
    ///
    /// [`Db::net_wire_shapes`] reports a via as one bounding box tagged with the pair it joins,
    /// which loses what matters here: a via is a cut plus an enclosure on the layer below and
    /// another above. On a net routed at met1 and up, the via enclosure is the *only* metal on
    /// li1 — where the standard-cell pins are. Without this there is no geometry on the layer
    /// the pins live on.
    pub fn net_wire_boxes(&self, net: &str) -> Vec<LayerBox> {
        sys::net_wire_boxes(self.r(), net)
            .as_chunks::<7>().0.iter()
            .map(|c| LayerBox {
                layer: c[0],
                x0: c[1] as i32,
                y0: c[2] as i32,
                x1: c[3] as i32,
                y1: c[4] as i32,
                is_routing: c[5] != 0,
                from_via: c[6] != 0,
            })
            .collect()
    }

    /// Layer name for an odb layer number (empty when unknown).
    pub fn layer_name_by_number(&self, number: i64) -> String {
        sys::layer_name_by_number(self.r(), number)
    }

    /// Where an instance pin sits, for anchoring a gate to the shape graph.
    ///
    /// `None` when odb cannot place the pin — which a caller must treat as "cannot attribute",
    /// never as the origin. Silently anchoring an unplaced pin at (0,0) would attach it to
    /// whatever happens to be routed near the die corner.
    pub fn iterm_avg_xy(&self, inst: &str, pin: &str) -> Option<(i32, i32)> {
        let (mut x, mut y) = (0i32, 0i32);
        sys::iterm_avg_xy(self.r(), inst, pin, &mut x, &mut y).then_some((x, y))
    }

    /// The pin's own metal, in placed coordinates — every ROUTING-layer box of the terminal
    /// with the instance's transform applied.
    ///
    /// [`Db::iterm_avg_xy`] says where a pin roughly is; this says what it physically touches,
    /// which is what decides the conductor it joins. Matching by proximity instead merges
    /// conductors that are electrically separate.
    pub fn iterm_pin_boxes(&self, inst: &str, pin: &str) -> Vec<WireShape> {
        sys::iterm_pin_boxes(self.r(), inst, pin)
            .as_chunks::<5>().0.iter()
            .map(|c| WireShape {
                layer: c[0],
                x0: c[1] as i32,
                y0: c[2] as i32,
                x1: c[3] as i32,
                y1: c[4] as i32,
                is_via: false,
                via_bottom: -1,
                via_top: -1,
            })
            .collect()
    }

    /// The non-via shapes of an instance terminal, placed, as `(x0, y0, x1, y1)` in the order
    /// odb's terminal shape iterator yields them. [`Db::iterm_pin_boxes`] keeps routing layers
    /// only; this is the iterator's own set (any layer, polygon pieces included, vias skipped).
    pub fn iterm_shape_boxes(&self, inst: &str, pin: &str) -> Vec<(i32, i32, i32, i32)> {
        sys::iterm_shape_boxes(self.r(), inst, pin).as_chunks::<4>().0.iter().map(|c| (c[0], c[1], c[2], c[3])).collect()
    }

    /// The clock-tree builder's blockage merge: every placed block instance (grown by its hard
    /// halo) and hard placement blockage, bloated then shrunk by the margins so gaps narrower than
    /// twice them close. Returns the blocks' largest width and height and each merged region's
    /// extents `(x0, y0, x1, y1)`, in the polygon set's order.
    pub fn cts_merge_blockages(&self, bloat_w: i32, bloat_h: i32) -> (u32, u32, Vec<(i32, i32, i32, i32)>) {
        let v = sys::cts_merge_blockages(self.r(), bloat_w, bloat_h);
        if v.len() < 2 {
            return (0, 0, Vec::new());
        }
        let rects = v[2..].as_chunks::<4>().0.iter().map(|c| (c[0], c[1], c[2], c[3])).collect();
        (v[0] as u32, v[1] as u32, rects)
    }

    /// A diffusion-dependent antenna limit curve.
    ///
    /// LEF states antenna limits either as plain ratios or as these PWL curves, where the limit
    /// is a function of the diffusion area connected to the net. Some technologies — sky130
    /// among them — state *only* the PWL form, so a checker that reads only the plain ratios
    /// finds no limits at all there.
    pub fn layerantenna_diff_pwl(&self, layer: &str, which: DiffCurve) -> Vec<(f64, f64)> {
        // The selector comes from the enum, never from a caller's string, so the underlying
        // "unknown curve" error is unreachable by construction. It exists so that a typo in
        // the FFI layer is loud rather than reading as "this layer states no limit".
        let n = sys::layerantenna_num_diff_pwl(self.r(), layer, which.as_str())
            .expect("DiffCurve always names a curve the shim knows");
        (0..n)
            .map(|i| {
                (
                    sys::layerantenna_diff_pwl_index(self.r(), layer, which.as_str(), i).unwrap_or(0.0),
                    sys::layerantenna_diff_pwl_ratio(self.r(), layer, which.as_str(), i).unwrap_or(0.0),
                )
            })
            .collect()
    }

    /// Run OpenDB's 3D structural lint (`check_3dblox`) over the chiplet assembly and return
    /// the number of violations found — **0 means clean**.
    ///
    /// Covers logical connectivity, floating chips, overlapping dies, unused `INTERNAL_EXT`
    /// regions, connection-region overlap and mating-surface gap versus connection thickness,
    /// bump physical alignment, and alignment markers.
    ///
    /// Violations are filed as ordinary `dbMarker` objects under a `3DBlox` category on the top
    /// chip, one sub-category per check, so the detail is read back through the normal marker
    /// accessors using a slash path — e.g. `3DBlox/Overlapping chips`.
    ///
    /// Takes `&self`: this is a checker, not a repairer. It annotates the in-memory database
    /// with markers and never modifies the design. Errors if there is no top chip.
    pub fn check_3dblox(&self) -> Result<usize> { Ok(sys::check_3dblox(self.r())?) }

    // ---- 3D / chiplet construction ------------------------------------------
    // Until these, the 3D surface was read-only in practice: a chiplet assembly could be
    // inspected and its chips moved, but the only way to bring one into existence was a
    // separate C++ program. These are odb's own `dbChip*::create` statics, hand-bound because
    // their signatures are heterogeneous enough that the generator cannot reach them.
    //
    // Order matters twice, and neither is enforceable by types:
    //   * a master chip's regions and bumps must exist BEFORE any `dbChipInst` of it is
    //     created — `create` derives the region/bump instances from the master as it stands,
    //     and anything added later is silently not instantiated for that inst;
    //   * [`Db::set_top_chip`] must name the assembly, or every unfolded table reads empty.

    /// Create a `dbChip`. `chip_type` is `DIE` | `RDL` | `IP` | `SUBSTRATE` | `HIER`.
    ///
    /// `tech` selects the chip's own `dbTech` by name — the per-chip tech is what lets dies
    /// from different processes coexist in one database. Empty selects the database default,
    /// which is the single-process case.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_chip(&mut self, name: &str, tech: &str, chip_type: &str) -> Result<()> {
        Ok(sys::chip_create(self.r(), name, tech, chip_type)?)
    }

    /// Give a chip its own `dbBlock` — the die's design. The top chip needs one for the
    /// block-level accessors to resolve through it; a die needs one to hold the instances its
    /// bumps wrap.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_chip_block(&mut self, chip: &str, name: &str) -> Result<()> {
        Ok(sys::chip_block_create(self.r(), chip, name)?)
    }

    /// Instantiate `master_chip` inside `parent_chip`. See the ordering note above: the
    /// master's regions and bumps must already exist.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_chip_inst(&mut self, parent_chip: &str, master_chip: &str, name: &str) -> Result<()> {
        Ok(sys::chip_inst_create(self.r(), parent_chip, master_chip, name)?)
    }

    /// Create a bonding region on a chip. `side` is `FRONT` | `BACK` | `INTERNAL` |
    /// `INTERNAL_EXT`; `layer` is a tech-layer name, or empty for none.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_chip_region(&mut self, chip: &str, name: &str, side: &str, layer: &str) -> Result<()> {
        Ok(sys::chip_region_create(self.r(), chip, name, side, layer)?)
    }

    /// Set a region's footprint. Without it the region has no extent, and the checks that
    /// reason about footprints have nothing to test.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn set_chip_region_box(&mut self, chip: &str, region: &str, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<()> {
        Ok(sys::chip_region_set_box(self.r(), chip, region, x1, y1, x2, y2)?)
    }

    /// Place a bump on a region, wrapping an instance in that chip's own block.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_chip_bump(&mut self, chip: &str, region: &str, inst: &str) -> Result<()> {
        Ok(sys::chip_bump_create(self.r(), chip, region, inst)?)
    }

    /// Bond two region instances together with a physical thickness.
    ///
    /// odb takes a *path* of chip instances on each side, to name a region inside a nested
    /// assembly. This binds the direct case — one hop per side — which covers a bond between
    /// two chips in the same parent. Deeper paths are expressible upstream and not here yet.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    #[allow(clippy::too_many_arguments)]
    pub fn create_chip_conn(&mut self, name: &str, parent_chip: &str, top_inst: &str, top_region: &str,
                            bottom_inst: &str, bottom_region: &str, thickness: i32) -> Result<()> {
        Ok(sys::chip_conn_create(self.r(), name, parent_chip, top_inst, top_region, bottom_inst, bottom_region, thickness)?)
    }

    /// Create a logical net spanning bump instances across chips.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_chip_net(&mut self, chip: &str, name: &str) -> Result<()> {
        Ok(sys::chip_net_create(self.r(), chip, name)?)
    }

    /// Create a named traversal route through the assembly.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_chip_path(&mut self, chip: &str, name: &str) -> Result<()> {
        Ok(sys::chip_path_create(self.r(), chip, name)?)
    }

    /// Associate a bump instance with a logical 3D net.
    ///
    /// The bump is addressed by its position in `(chip_inst, region)`. Needed because the
    /// logical-connectivity check compares the nets of physically aligned bump pairs — without
    /// any net associations it has nothing to disagree about and passes on any design.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn add_chip_net_bump(&mut self, chip: &str, net: &str, chip_inst: &str, region: &str, bump_index: usize) -> Result<()> {
        Ok(sys::chip_net_add_bump(self.r(), chip, net, chip_inst, region, bump_index)?)
    }

    /// Declare an alignment-marker rule between two masters, with a tolerance in DBU.
    ///
    /// The alignment-marker check returns immediately when no rule exists, so a design without
    /// one is not so much clean as unexamined.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_alignment_marker_rule(&mut self, master_a: &str, master_b: &str, tolerance: i32) -> Result<()> {
        Ok(sys::alignment_marker_rule_create(self.r(), master_a, master_b, tolerance)?)
    }

    /// Root the assembly at `chip`.
    ///
    /// **Required before any unfolded query or lint.** The unfolded builder starts from the top
    /// chip and walks its chip instances, so with it left pointing at a flat design every
    /// unfolded table reads empty — and nothing says why.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn set_top_chip(&mut self, chip: &str) -> Result<()> {
        Ok(sys::set_top_chip(self.r(), chip)?)
    }

    /// Build a named technology from a LEF file.
    ///
    /// This is how a chiplet gets its **own** technology, from the `APR_tech_file` its `.3dbv`
    /// names — the mechanism that lets dies from different processes share one database.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn tech_from_lef(&mut self, name: &str, lef_path: &str) -> Result<()> {
        Ok(sys::tech_from_lef(self.r(), name, lef_path)?)
    }

    /// A technology and a library from one LEF (`lefin::createTechAndLib`), as a 3Dblox chiplet's
    /// tech LEF is read: the database holds one `dbTech` per process, each found by name.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn tech_and_lib_from_lef(&mut self, tech_name: &str, lib_name: &str, lef_path: &str) -> Result<()> {
        Ok(sys::tech_and_lib_from_lef(self.r(), tech_name, lib_name, lef_path)?)
    }

    /// Whether the database holds a technology of this name (`dbDatabase::findTech`).
    pub fn has_tech(&self, name: &str) -> bool {
        sys::has_tech(self.r(), name)
    }

    /// Create the database's technology, carrying only the precision already set.
    ///
    /// odb refuses to create a `DIE` chip without a technology; a geometry-only 3Dblox read has
    /// no LEF to build a real one from, so this is the placeholder that lets the model exist.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_tech(&mut self, name: &str) -> Result<()> {
        Ok(sys::tech_create(self.r(), name)?)
    }

    /// Database precision, in DBU per micron (0 when unset).
    pub fn dbu_per_micron(&self) -> i32 { sys::dbu_per_micron(self.r()) }

    /// Set the database precision. A 3Dblox header declares the precision its micron
    /// coordinates are written at, and reading one has to reconcile the two.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn set_dbu_per_micron(&mut self, dbu: i32) {
        sys::set_dbu_per_micron(self.r(), dbu)
    }

    /// Rebuild the derived 3D tables (unfolded chip insts, regions, bumps) from the folded
    /// chip hierarchy.
    ///
    /// **Call this after moving or reorienting a `dbChipInst`, before reading any unfolded
    /// query.** The unfolded tables are derived and never serialised — the reader builds them
    /// on open — so nothing rebuilds them when a chip moves, and [`Db::unfoldedregion_get_surface_z`]
    /// and friends keep answering from the previous placement: no error, no warning, just a
    /// stale number.
    ///
    /// [`Db::check_3dblox`] rebuilds the model itself, so the linter does **not** need this —
    /// measured, because assuming otherwise is the natural mistake. Pinned by a test, since a
    /// change upstream would otherwise turn every lint-after-move into a silently stale answer.
    ///
    /// Errors if there is no top chip.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn construct_unfolded_model(&mut self) -> Result<()> {
        Ok(sys::construct_unfolded_model(self.r())?)
    }

    /// Replace an instance's library cell in place — the resize / Vt-swap move.
    ///
    /// Returns `false` when OpenDB refuses because the instance is bound to a block hierarchy.
    /// **Errors** when the instance or master is unknown, and when the instance is marked
    /// don't-touch — OpenDB raises there rather than returning `false`, and a don't-touch
    /// instance being quietly resized is precisely what that flag exists to prevent.
    ///
    /// OpenDB **does** check pin compatibility — the new master must carry the same number of
    /// pins with exactly the same names, else the swap is refused with `false`. A resize
    /// therefore cannot silently strand connections.
    ///
    /// It does **not** check *logical* equivalence: same pins is not same function. Picking a
    /// replacement that actually computes the same thing is the caller's job, which is why a
    /// planner needs library equivalence classes before it can drive this move.
    ///
    /// The swap is journaled, so it rolls back with [`eco_undo`](Self::eco_undo).
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn swap_master(&mut self, inst: &str, master: &str) -> Result<bool> {
        Ok(sys::swap_master(self.r(), inst, master)?)
    }

    // ---- ECO journal: try an edit, keep it or put it back ----

    /// Start recording block edits so they can be rolled back.
    ///
    /// Pair with [`eco_commit`](Self::eco_commit) or [`eco_undo`](Self::eco_undo). Prefer
    /// [`eco_try`](Self::eco_try) when the decision is local; use these directly when the
    /// verdict needs work in between — re-timing, for instance — which is the whole point of
    /// the mechanism.
    ///
    /// # ⚠️ What rolls back, and what does not
    ///
    /// **The netlist rolls back. The geometry does not.**
    ///
    /// | | |
    /// | --- | --- |
    /// | 🔒 **Journaled** | instances (create, destroy, move, reorient, master swap), nets, terminals and their connectivity, the module hierarchy, parasitics, routing guides |
    /// | ⛔ **NOT journaled** | blockages, obstructions, fills, rows, special wires, wires, vias, regions — and anything outside the database, such as a file you wrote or state you cached |
    ///
    /// Every mutating method on this type is marked with which of the two it is. **Those markers
    /// are established by measurement**, not by inspection — see `tests/transactional.rs` in
    /// `vyges-opendb-lib`, which performs each edit inside an ECO, rolls it back, and asserts
    /// whether it returned.
    ///
    /// ⟹ **An engine that writes geometry and wants transaction semantics must undo that
    /// geometry itself.** [`truncate_blockages`](Self::truncate_blockages) is the pattern:
    /// record a baseline count before the edits, and destroy back down to it afterwards.
    pub fn eco_begin(&mut self) -> Result<()> { Ok(sys::eco_begin(self.r())?) }

    /// `endEco`: stop recording, the ECO pushed onto the block's stack (still undoable).
    pub fn eco_end(&mut self) -> Result<()> { Ok(sys::eco_end(self.r())?) }

    /// Keep the changes recorded since [`eco_begin`](Self::eco_begin).
    pub fn eco_commit(&mut self) -> Result<()> { Ok(sys::eco_commit(self.r())?) }

    /// Roll back the changes recorded since [`eco_begin`](Self::eco_begin).
    pub fn eco_undo(&mut self) -> Result<()> { Ok(sys::eco_undo(self.r())?) }

    /// Whether the current ECO has recorded nothing — i.e. the attempt was a no-op.
    pub fn eco_is_empty(&self) -> Result<bool> { Ok(sys::eco_empty(self.r())?) }

    /// Apply `f` speculatively: **keep** its edits if it returns `Ok(true)`, **roll them back**
    /// if it returns `Ok(false)` — or if it fails.
    ///
    /// ⚠️ **Rolls back the netlist only.** Geometry written inside `f` — blockages, fills, rows,
    /// obstructions, special wires — SURVIVES. See [`eco_begin`](Self::eco_begin) for the full
    /// split and for how to undo geometry by hand.
    ///
    /// The error case is the one that matters. A fix that half-applies and then errors would
    /// leave the design in a state neither the caller nor the timer can reason about, so the
    /// rollback happens on the way out regardless. The original error is returned; if the
    /// rollback *itself* fails, that error is returned instead, because at that point the
    /// database state is the more urgent problem.
    ///
    /// Returns whether the edits were kept.
    pub fn eco_try(&mut self, f: impl FnOnce(&mut Db) -> Result<bool>) -> Result<bool> {
        self.eco_begin()?;
        let verdict = f(self);
        match verdict {
            Ok(true) => {
                self.eco_commit()?;
                Ok(true)
            }
            Ok(false) => {
                self.eco_undo()?;
                Ok(false)
            }
            Err(e) => {
                // roll back first, and let a rollback failure win — a corrupt database is worse
                // news than whatever `f` was complaining about
                self.eco_undo()?;
                Err(e)
            }
        }
    }

    /// Run `f` with OpenDB's diagnostics captured instead of written to its default **stdout**
    /// sink, returning `f`'s value alongside the captured text.
    ///
    /// Needed by anything whose stdout must stay machine-readable — OpenDB writes human-readable
    /// `[WARNING ODB-nnnn] …` lines to stdout, which would otherwise interleave with JSON. The
    /// caller decides where the text goes (stderr, a log, a report field).
    ///
    /// Capture detaches the events forwarder for the duration and restores it afterwards, so
    /// messages emitted inside `f` reach the events trail only through what the caller does with
    /// the returned text.
    pub fn with_captured_logs<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> (T, String) {
        sys::log_capture_begin(self.r());
        let out = f(self);
        (out, sys::log_capture_end(self.r()))
    }
    /// All net names.
    pub fn net_names(&self) -> Vec<String> {
        self.block_get_nets()
    }
    /// A net's signal type (`SIGNAL`/`POWER`/`GROUND`/`CLOCK`/…; empty if not found).
    pub fn net_sigtype(&self, net: &str) -> String { sys::net_sigtype(self.r(), net) }
    /// Whether `net` is a special (power/routing) net.
    pub fn net_is_special(&self, net: &str) -> bool { sys::net_is_special(self.r(), net) }
    /// The instance pins (`inst/pin`) connected to `net` — the net's instance-side connectivity.
    ///
    /// ⛔ One pass: through `nth_net_iterm` per index the list is quadratic in the net's fanout.
    pub fn net_iterms(&self, net: &str) -> Vec<String> {
        self.net_get_i_terms(net)
    }
    /// The block ports (bterms) connected to `net`.
    pub fn net_bterms(&self, net: &str) -> Vec<String> {
        self.net_get_b_terms(net)
    }

    // ---- write primitives ----------------------------------------------------
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn create_net(&mut self, name: &str) -> Result<()> {
        Ok(sys::create_net(self.r(), name)?)
    }
    /// Read the cell masters from a LEF into a named library.
    ///
    /// [`Db::tech_from_lef`] reads a LEF's layers; this reads its cells. A bump map names cell
    /// types, and those masters live in the `LEF_file` a `.3dbv` already points at.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn lib_from_lef(&mut self, lib: &str, tech: &str, lef_path: &str) -> Result<()> {
        Ok(sys::lib_from_lef(self.r(), lib, tech, lef_path)?)
    }

    /// A placeholder bump master for a cell type no available LEF defines.
    ///
    /// **Pass `0, 0` unless you know the real geometry.** odb reads a bump's position from the
    /// instance bounding-box *centre* (`dbUnfoldedChipBumpInst::getGlobalPosition`) while a bump
    /// map records its *origin* (`BmapWriter`), so at any other size the two disagree by half the
    /// master and a map written out then read back moves.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_bump_master(&mut self, name: &str, width: i32, height: i32) -> Result<()> {
        Ok(sys::bump_master_create(self.r(), name, width, height)?)
    }

    /// `dbITerm::isOutputSignal(io=true)` — OUTPUT **or INOUT**, and not a supply pin.
    pub fn iterm_is_output_signal(&self, inst: &str, pin: &str) -> bool {
        sys::iterm_is_output_signal(self.r(), inst, pin)
    }

    /// `dbBTerm::getFirstPinLocation` — centre of the first PLACED pin box.
    ///
    /// ⚠️ `None` means the port has no placed pin, which is not the same as being at the origin;
    /// the reference distinguishes them and so must any caller.
    pub fn bterm_first_pin_location(&self, bterm: &str) -> Option<(i32, i32)> {
        let (mut x, mut y) = (0, 0);
        sys::bterm_first_pin_location(self.r(), bterm, &mut x, &mut y).then_some((x, y))
    }

    /// Does the LEF state an antenna DIFFUSION area for this pin?
    pub fn mterm_has_diff_area(&self, master: &str, term: &str) -> bool {
        sys::mterm_has_diff_area(self.r(), master, term)
    }

    /// Does the LEF state an antenna GATE area for this pin?
    pub fn mterm_has_gate_area(&self, master: &str, term: &str) -> bool {
        sys::mterm_has_gate_area(self.r(), master, term)
    }

    /// A PAD-class site in the `FAKE_IO` library — `ICeWall::makeFakeSite`.
    ///
    /// For a pad ring whose LEF defines no IO site of its own. The library is found-or-created, so
    /// repeated calls share one `FAKE_IO` rather than accumulating libraries.
    ///
    /// ⚠️ **`width` and `height` are DATABASE UNITS.** Upstream's `make_fake_io_site` takes microns
    /// and converts with `ord::microns_to_dbu` in Tcl; the conversion belongs at the command
    /// boundary, not here.
    /// ⛔ **NOT TRANSACTIONAL** — library and site creation are not journaled; see
    /// [`eco_try`](Self::eco_try).
    pub fn create_fake_site(&mut self, name: &str, width: i32, height: i32) -> Result<()> {
        Ok(sys::fake_site_create(self.r(), name, width, height)?)
    }

    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn create_inst(&mut self, master: &str, name: &str) -> Result<()> {
        Ok(sys::create_inst(self.r(), master, name)?)
    }
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn set_inst_location(&mut self, inst: &str, x: i32, y: i32) -> Result<()> {
        Ok(sys::set_inst_location(self.r(), inst, x, y)?)
    }
    /// Set an instance's orientation (`R0`/`R90`/`R180`/`R270`/`MX`/`MY`/`MXR90`/`MYR90`).
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn set_inst_orient(&mut self, inst: &str, orient: &str) -> Result<()> {
        Ok(sys::set_inst_orient(self.r(), inst, orient)?)
    }
    /// The technology's `USEMINSPACING OBS` (`dbTech::getUseMinSpacingObs() == ON`; the database's
    /// default when the LEF does not say): obstructions spaced as if of the layer's minimum width.
    pub fn tech_use_min_spacing_obs(&self) -> bool {
        sys::tech_use_min_spacing_obs(self.r())
    }
    /// Set an instance's placement status (`PLACED`, `FIRM`, `LOCKED`, `COVER`, …).
    /// ⛔ **Hand-written, so the shipped binary does not require `gen-write`** (manual macro
    /// placement fixes macros FIRM).
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn set_inst_placement_status(&mut self, inst: &str, status: &str) -> Result<()> {
        Ok(sys::set_inst_placement_status(self.r(), inst, status)?)
    }
    /// `dbInst::setLocationOrient` — change the orient keeping the bounding box's lower-left fixed
    /// ([`Self::set_inst_orient`] keeps the ORIGIN, which moves the box). For mirroring in place.
    pub fn set_inst_location_orient(&mut self, inst: &str, orient: &str) -> Result<()> {
        Ok(sys::set_inst_location_orient(self.r(), inst, orient)?)
    }
    /// Add a routing/PDN obstruction rectangle on `layer` (DBU). Errors if the layer is unknown.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn add_obstruction(&mut self, layer: &str, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<()> {
        Ok(sys::add_obstruction(self.r(), layer, x1, y1, x2, y2)?)
    }
    /// Add a global-route guide on `net`, covering the DBU rect, on `layer`.
    ///
    /// `via_layer` is **not** optional in odb's signature: a wire segment passes the same layer
    /// twice, and only a via segment passes two different ones. `getViaLayer()` is how a reader
    /// tells the two apart, and upstream's `.guideok` goldens distinguish them — so a caller that
    /// always passes `layer` twice silently writes wire guides where vias belong.
    ///
    /// The rect is normalised by `odb::Rect` (`xlo,xhi = minmax(x1,x2)`), so corner order is free.
    ///
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try). ⚠️ Verified against
    /// `odb/src/db/dbJournal.cpp:1776,1941`, which handles `dbGuideObj` in BOTH directions
    /// (undo-create destroys, undo-delete re-creates). Guides are **not** in the same category as
    /// obstructions and blockages, whose geometry the journal does not carry.
    pub fn add_guide(&mut self, net: &str, layer: &str, via_layer: &str,
                     x1: i32, y1: i32, x2: i32, y2: i32, is_congested: bool) -> Result<()> {
        Ok(sys::add_guide(self.r(), net, layer, via_layer, x1, y1, x2, y2, is_congested)?)
    }
    /// Put `net`'s guides back into **creation order**; returns whether a reversal happened.
    ///
    /// ⛔ **`saveGuides` does this and it is easy to miss** — it sits after the loop that does the
    /// visible work. odb's `dbSet` prepends, so a freshly written set iterates newest-first;
    /// upstream normalises that away so the guide file comes out in the order the segments were
    /// emitted. An engine that writes guides and skips this produces the right guides in the
    /// wrong order, and every `.guideok` golden is an ordered diff.
    pub fn reverse_guides(&mut self, net: &str) -> Result<bool> {
        Ok(sys::reverse_guides(self.r(), net)?)
    }
    /// Number of guides on `net`.
    pub fn num_guides(&self, net: &str) -> usize { self.num_net_get_guides(net) }
    /// Drop every net's guides across the whole block; returns how many were removed.
    ///
    /// Per-net clearing is [`net_clear_guides`](Self::net_clear_guides); this is the block-wide
    /// sweep `global_route` does before it writes a fresh set.
    /// 🔒 **Transactional** — see [`add_guide`](Self::add_guide).
    pub fn clear_guides(&mut self) -> usize { sys::clear_guides(self.r()) }
    /// A block-level bool property, or `None` when it is not set.
    ///
    /// ⚠️ **Absent and `false` are different facts**, which is why this is an `Option` rather than
    /// a `bool`. `grt` stamps `use_cugr` on the block in `saveGuides`, so a reader can tell which
    /// router produced the guides — and "nobody recorded it" must not read as "FastRoute".
    pub fn block_bool_property(&self, name: &str) -> Result<Option<bool>> {
        Ok(match sys::block_bool_property(self.r(), name)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        })
    }
    /// `dbDatabase::hasHierarchy`: the design was linked hierarchically (the flag is stored in the
    /// `.odb`). The timer's network then names instances and nets without their parent prefix.
    pub fn has_hierarchy(&self) -> bool {
        sys::db_has_hierarchy(self.r())
    }
    /// A block-level double property, or `None` when it is not set (`set_opt_config`'s sizing
    /// limits live here: `limit_sizing_area`, `limit_sizing_leakage`).
    pub fn block_double_property(&self, name: &str) -> Result<Option<f64>> {
        Ok(sys::block_double_property(self.r(), name)?.first().copied())
    }
    /// A block-level string property, or `None` when it is not set (`gs_presize_mode`).
    pub fn block_string_property(&self, name: &str) -> Result<Option<String>> {
        Ok(sys::block_string_property(self.r(), name)?.into_iter().next())
    }
    /// A block-level int property, or `None` when it is not set (`gs_max_iterations`).
    pub fn block_int_property(&self, name: &str) -> Result<Option<i32>> {
        Ok(sys::block_int_property(self.r(), name)?.first().copied())
    }
    /// Set a block-level double property, creating it if absent and updating it in place if not.
    pub fn block_set_double_property(&mut self, name: &str, value: f64) -> Result<()> {
        Ok(sys::block_set_double_property(self.r(), name, value)?)
    }
    /// Set a block-level bool property, creating it if absent and updating it in place if not.
    pub fn block_set_bool_property(&mut self, name: &str, value: bool) -> Result<()> {
        Ok(sys::block_set_bool_property(self.r(), name, value)?)
    }

    // ---- global-routing congestion grid (dbGCellGrid) ----
    //
    // `grt`'s `FastRouteCore::updateDbCongestion` is the shape these mirror: get-or-create the
    // grid, reset it, re-add the X/Y patterns, then write capacity and usage per (layer, x, y).
    // `gcell_set_capacity` / `gcell_set_usage` are GENERATED and live in the `gen-write` surface.

    /// Get-or-create the block's gcell grid. An existing grid is left alone.
    /// ⚠️ Every other `gcell_*` call errors until this has run — a block need not have one.
    pub fn ensure_gcell_grid(&mut self) -> Result<()> { Ok(sys::ensure_gcell_grid(self.r())?) }
    /// Whether the block has a gcell grid at all.
    pub fn has_gcell_grid(&self) -> bool { sys::has_gcell_grid(self.r()) }
    /// Drop the congestion data **and the grid patterns**.
    /// ⚠️ Not the same as [`gcell_reset_congestion_map`](Self::gcell_reset_congestion_map), which
    /// keeps the patterns. `grt` calls THIS one, then re-adds its patterns immediately.
    pub fn gcell_reset_grid(&mut self) -> Result<()> { Ok(sys::gcell_reset_grid(self.r())?) }
    /// Zero usage and capacity, keeping the grid patterns.
    pub fn gcell_reset_congestion_map(&mut self) -> Result<()> { Ok(sys::gcell_reset_congestion_map(self.r())?) }
    /// Add an X grid pattern: `count` lines from `origin`, `step` apart (DBU).
    pub fn gcell_add_grid_pattern_x(&mut self, origin: i32, count: i32, step: i32) -> Result<()> {
        Ok(sys::gcell_add_grid_pattern_x(self.r(), origin, count, step)?)
    }
    /// Add a Y grid pattern: `count` lines from `origin`, `step` apart (DBU).
    pub fn gcell_add_grid_pattern_y(&mut self, origin: i32, count: i32, step: i32) -> Result<()> {
        Ok(sys::gcell_add_grid_pattern_y(self.r(), origin, count, step)?)
    }
    /// The X grid lines the patterns expand to (DBU).
    pub fn gcell_grid_x(&self) -> Result<Vec<i32>> { Ok(sys::gcell_grid_x(self.r())?.into_iter().collect()) }
    /// The Y grid lines the patterns expand to (DBU).
    pub fn gcell_grid_y(&self) -> Result<Vec<i32>> { Ok(sys::gcell_grid_y(self.r())?.into_iter().collect()) }
    /// X pattern `i` as `(origin, line_count, step)`.
    pub fn gcell_grid_pattern_x(&self, i: usize) -> Result<(i32, i32, i32)> {
        let v = sys::gcell_grid_pattern_x(self.r(), i)?;
        Ok((v[0], v[1], v[2]))
    }
    /// Y pattern `i` as `(origin, line_count, step)`.
    pub fn gcell_grid_pattern_y(&self, i: usize) -> Result<(i32, i32, i32)> {
        let v = sys::gcell_grid_pattern_y(self.r(), i)?;
        Ok((v[0], v[1], v[2]))
    }
    /// The gcell column containing DBU `x`.
    pub fn gcell_x_idx(&self, x: i32) -> Result<u32> { Ok(sys::gcell_x_idx(self.r(), x)?) }
    /// The gcell row containing DBU `y`.
    pub fn gcell_y_idx(&self, y: i32) -> Result<u32> { Ok(sys::gcell_y_idx(self.r(), y)?) }
    /// Capacity of one gcell on `layer`.
    pub fn gcell_capacity(&self, layer: &str, x: u32, y: u32) -> Result<f32> {
        Ok(sys::gcell_capacity(self.r(), layer, x, y)?)
    }
    /// Usage of one gcell on `layer`.
    pub fn gcell_usage(&self, layer: &str, x: u32, y: u32) -> Result<f32> {
        Ok(sys::gcell_usage(self.r(), layer, x, y)?)
    }
    /// A whole layer's congestion, as rows — one [`GCellCongestion`] per gcell, row-major.
    ///
    /// 🔑 **One FFI call for the layer**, not one per cell; see [`GCellCongestion`].
    pub fn gcell_layer_congestion(&self, layer: &str) -> Result<Vec<GCellCongestion>> {
        Ok(Self::rows(sys::gcell_layer_congestion(self.r(), layer)?))
    }
    /// The same, aggregated over every layer of one direction — `"HORIZONTAL"` or `"VERTICAL"`,
    /// odb's own spelling.
    pub fn gcell_direction_congestion(&self, direction: &str) -> Result<Vec<GCellCongestion>> {
        Ok(Self::rows(sys::gcell_direction_congestion(self.r(), direction)?))
    }
    /// 4 doubles per gcell -> typed rows. The indices are integral in f64, so they round-trip.
    fn rows(flat: Vec<f64>) -> Vec<GCellCongestion> {
        flat.as_chunks::<4>().0.iter()
            .map(|c| GCellCongestion {
                x_idx: c[0] as u32,
                y_idx: c[1] as u32,
                usage: c[2] as f32,
                capacity: c[3] as f32,
            })
            .collect()
    }

    /// Number of obstructions currently in the block.
    pub fn num_obstructions(&self) -> usize { sys::num_obstructions(self.r()) }
    /// Destroy all obstructions; returns the count removed.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn clear_obstructions(&mut self) -> usize { sys::clear_obstructions(self.r()) }

    // ---- floorplan write path (the primitives `vyges-ifp` composes) ----

    /// Set the die area, in DBU.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn set_die_area(&mut self, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<()> {
        Ok(sys::block_set_die_area(self.r(), x1, y1, x2, y2)?)
    }
    /// Set a **non-rectangular** die outline, as a flat `[x0, y0, x1, y1, ...]` list of vertices.
    ///
    /// The read side ([`die_area_polygon`](Self::die_area_polygon)) already existed; this is the
    /// write side, and there is no generated equivalent because `setDieArea` is overloaded on
    /// `odb::Polygon`. A floorplan whose die is a rectangle should keep using
    /// [`set_die_area`](Self::set_die_area) — this is for the polygon form of the command.
    ///
    /// ⚠️ Fewer than 4 vertices, or an odd number of coordinates, is an error rather than a
    /// stored degenerate outline.
    pub fn set_die_area_polygon(&mut self, xy: &[i32]) -> Result<()> {
        Ok(sys::block_set_die_area_polygon(self.r(), xy)?)
    }
    /// Set the core area, in DBU. Note a floorplan usually wants
    /// [`set_core_area_from_rows`](Self::set_core_area_from_rows) instead: the core a design
    /// really has is the one its rows cover, not the one that was asked for.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn set_core_area(&mut self, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<()> {
        Ok(sys::block_set_core_area(self.r(), x1, y1, x2, y2)?)
    }
    /// Replace the core area with the extent of the rows — odb's `setCoreArea(computeCoreArea())`.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn set_core_area_from_rows(&mut self) -> Result<()> {
        Ok(sys::block_set_core_area_from_rows(self.r())?)
    }
    /// The extent the rows cover, as `[x_min, y_min, x_max, y_max]` in DBU, **without** storing
    /// it. Empty when there are no rows, which is an answer rather than a zero rectangle.
    pub fn compute_core_area(&self) -> Result<Vec<i32>> {
        Ok(sys::block_compute_core_area(self.r())?)
    }
    /// The technology's manufacturing grid in DBU, or `None` when it states none.
    ///
    /// odb reports "none" as 0; passing that on as a number would make every coordinate look
    /// already-snapped, so absence is kept distinct from a grid of 1.
    pub fn manufacturing_grid(&self) -> Result<Option<i32>> {
        let g = sys::tech_manufacturing_grid(self.r())?;
        Ok(if g > 0 { Some(g) } else { None })
    }
    /// Create a row of `num_sites` copies of `site` at `spacing`, starting at (`x`, `y`) in DBU.
    /// `orient` is an odb orientation (`R0`, `MX`, …) and `direction` is `HORIZONTAL`/`VERTICAL`.
    /// An unknown site is an error, not a skipped row.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    #[allow(clippy::too_many_arguments)]
    pub fn create_row(&mut self, name: &str, site: &str, x: i32, y: i32, orient: &str,
                      direction: &str, num_sites: i32, spacing: i32) -> Result<()> {
        Ok(sys::row_create(self.r(), name, site, x, y, orient, direction, num_sites, spacing)?)
    }
    /// Number of rows in the block.
    pub fn num_rows(&self) -> Result<usize> { Ok(sys::num_rows(self.r())?) }
    /// Destroy all rows; returns the count removed. A floorplan is rebuilt, not appended to.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn clear_rows(&mut self) -> Result<usize> { Ok(sys::clear_rows(self.r())?) }
    /// Number of sites across every library the database has loaded.
    pub fn num_sites(&self) -> Result<usize> { Ok(sys::num_sites(self.r())?) }
    /// Name of the `i`th site, in library order.
    pub fn nth_site_name(&self, i: usize) -> Result<String> { Ok(sys::nth_site_name(self.r(), i)?) }
    /// Every site name the loaded libraries define — what to offer when a caller names one that
    /// does not exist.
    pub fn site_names(&self) -> Result<Vec<String>> {
        (0..self.num_sites()?).map(|i| self.nth_site_name(i)).collect()
    }
    /// Cut the rows around placed macros — odb's own `cutRows`, not a reimplementation.
    ///
    /// `blockage_insts` names the instances to cut around; choosing them (and reporting the ones
    /// skipped) is the caller's job, because that is engine policy rather than database
    /// mechanics. An unknown instance name is an error.
    ///
    /// `min_row_height` gates odb's narrow-region cutting: **0 disables it**, which is what
    /// upstream's own `ifp` callers pass. A caller wanting rows too short for an endcap removed
    /// asks for it explicitly.
    pub fn cut_rows(
        &mut self,
        min_row_width: i32,
        min_row_height: i32,
        blockage_insts: &[String],
        halo_x: i32,
        halo_y: i32,
    ) -> Result<()> {
        Ok(sys::block_cut_rows(self.r(), min_row_width, min_row_height, blockage_insts,
                               halo_x, halo_y)?)
    }
    /// Cut the rows against the block's **own blockages** — odb's `cutRows` again, over the input
    /// `ifp` gives it.
    ///
    /// [`Self::cut_rows`] cuts around instances the caller names, because `tap` picks its
    /// blockages from placed macros. `ifp` picks nothing: `makeRows` ends by passing every
    /// `dbBlockage` in the block, unconditionally, and `cutRows` returns at once when there are
    /// none — so on a design that declares no blockage this is a no-op.
    ///
    /// `min_row_height` gates odb's narrow-region cutting; **0 disables it**, and 0 is what
    /// upstream's own `ifp` passes, as are both halos.
    pub fn cut_rows_at_blockages(
        &mut self,
        min_row_width: i32,
        min_row_height: i32,
        halo_x: i32,
        halo_y: i32,
    ) -> Result<()> {
        Ok(sys::block_cut_rows_at_blockages(self.r(), min_row_width, min_row_height,
                                            halo_x, halo_y)?)
    }
    /// A group's type: `PHYSICAL_CLUSTER`, `VOLTAGE_DOMAIN`, `POWER_DOMAIN` or `VISUAL_DEBUG`.
    ///
    /// ⛔ **There is no proxy for this.** `ifp`'s `updateVoltageDomain` rebuilds the rows crossing
    /// a VOLTAGE_DOMAIN or POWER_DOMAIN group and leaves every other group alone; a physical
    /// cluster may carry a region and a name just the same, so guessing from those holds only on
    /// the designs that happen to be at hand. An unknown group name is an error rather than an
    /// empty string, which would read as a type.
    pub fn group_get_type(&self, group: &str) -> Result<String> {
        Ok(sys::group_get_type(self.r(), group)?)
    }
    /// Does the technology have a single-site-width master? Decides whether tapcell placement
    /// may leave one-site gaps.
    pub fn has_one_site_master(&self) -> bool {
        sys::has_one_site_master(self.r())
    }
    /// Number of masters across every loaded library.
    pub fn num_masters(&self) -> Result<usize> {
        Ok(sys::num_masters(self.r())?)
    }
    /// Name of the `i`th master. Empty when out of range.
    pub fn nth_master_name(&self, i: usize) -> Result<String> {
        Ok(sys::nth_master_name(self.r(), i)?)
    }
    /// Every master name, with its LEF class string (`CORE`, `ENDCAP`,
    /// `ENDCAP_LEF58_LEFTBOTTOMCORNER`, …).
    ///
    /// The type is what answers "which cell is the bottom-left endcap?" — a name substring
    /// cannot, and a library need not name its cells helpfully.
    pub fn masters_with_types(&self) -> Result<Vec<(String, String)>> {
        (0..self.num_masters()?)
            .map(|i| {
                let n = self.nth_master_name(i)?;
                let t = self.master_get_type(&n)?;
                Ok((n, t))
            })
            .collect()
    }
    /// A master's placement boundary (`getPlacementBoundary`) in master coordinates,
    /// `[x_min, y_min, x_max, y_max]`; empty for an unknown master.
    pub fn master_placement_boundary(&self, master: &str) -> Result<Vec<i32>> {
        Ok(sys::master_placement_boundary(self.r(), master)?)
    }
    /// A master's LEF58 cell edges (`getEdgeTypes`), in the database's order:
    /// `(edge type, dir, cell_row, half_row, range_begin, range_end)`, where `dir` is
    /// `dbMasterEdgeType::EdgeDir` — TOP 0, RIGHT 1, LEFT 2, BOTTOM 3 — and `-1` means unset.
    pub fn master_edge_types(&self, master: &str) -> Result<Vec<(String, i32, i32, i32, i32, i32)>> {
        let names = sys::master_edge_type_names(self.r(), master)?;
        let p = sys::master_edge_type_params(self.r(), master)?;
        Ok(names.into_iter().enumerate().map(|(i, n)| (n, p[5 * i], p[5 * i + 1], p[5 * i + 2], p[5 * i + 3], p[5 * i + 4])).collect())
    }
    /// The technology's LEF58 cell-edge spacing table (`getCellEdgeSpacingTable`), in order:
    /// `(first edge type, second edge type, spacing, is_exact, is_except_abutted)`.
    pub fn tech_cell_edge_spacing(&self) -> Result<Vec<(String, String, i32, bool, bool)>> {
        let t = sys::tech_cell_edge_spacing_types(self.r())?;
        let p = sys::tech_cell_edge_spacing_params(self.r())?;
        Ok((0..t.len() / 2).map(|i| (t[2 * i].clone(), t[2 * i + 1].clone(), p[3 * i], p[3 * i + 1] != 0, p[3 * i + 2] != 0)).collect())
    }
    /// Create a block non-default rule (`dbTechNonDefaultRule::create`, as `create_ndr` does).
    /// `false` when a rule of that name already exists.
    /// ⛔ **NOT TRANSACTIONAL** — see [`eco_try`](Self::eco_try).
    pub fn ndr_create(&mut self, name: &str) -> Result<bool> {
        Ok(sys::ndr_create(self.r(), name)?)
    }
    /// Set an NDR's WIDTH on a layer (DBU), creating the layer rule when absent (`getLayerRule`,
    /// else `dbTechLayerRule::create`). `false` when the rule or the layer is unknown.
    pub fn ndr_set_layer_width(&mut self, ndr: &str, layer: &str, width: i32) -> Result<bool> {
        Ok(sys::ndr_layer_rule_set(self.r(), ndr, layer, 0, width)?)
    }
    /// Set an NDR's SPACING on a layer (DBU), creating the layer rule when absent.
    pub fn ndr_set_layer_spacing(&mut self, ndr: &str, layer: &str, spacing: i32) -> Result<bool> {
        Ok(sys::ndr_layer_rule_set(self.r(), ndr, layer, 1, spacing)?)
    }
    /// Add a technology via to an NDR's use-vias (`addUseVia`, as `create_ndr -via` does, in
    /// order). `false` when the rule or the via is unknown.
    pub fn ndr_add_use_via(&mut self, ndr: &str, via: &str) -> Result<bool> {
        Ok(sys::ndr_add_use_via(self.r(), ndr, via)?)
    }
    /// A power domain's elements (`getElements`), in order; empty for an unknown domain.
    pub fn pwr_domain_elements(&self, domain: &str) -> Result<Vec<String>> {
        Ok(sys::pwr_domain_elements(self.r(), domain)?)
    }
    /// A logic port's direction (`getDirection`); empty for an unknown port.
    pub fn logic_port_direction(&self, port: &str) -> Result<String> {
        Ok(sys::logic_port_direction(self.r(), port)?)
    }
    /// A power switch's port, state or port-map records, in the database's order, as
    /// `(a, b, c)` -- see the field table on `pwr_switch_records` in the shim header.
    /// `field`: `output`, `input`, `control`, `on_state`, `ack`, `port_map`.
    pub fn pwr_switch_records(&self, sw: &str, field: &str) -> Result<Vec<(String, String, String)>> {
        let v = sys::pwr_switch_records(self.r(), sw, field)?;
        Ok(v.as_chunks::<3>().0.iter().map(|[a, b, c]| (a.clone(), b.clone(), c.clone())).collect())
    }
    /// A level shifter's `elements` or `exclude_elements`, in order.
    pub fn level_shifter_list(&self, ls: &str, field: &str) -> Result<Vec<String>> {
        Ok(sys::level_shifter_records(self.r(), ls, field)?)
    }
    /// A level shifter's `(instance, port)` pairs (`getInstances`), in order.
    pub fn level_shifter_instances(&self, ls: &str) -> Result<Vec<(String, String)>> {
        let v = sys::level_shifter_records(self.r(), ls, "instances")?;
        Ok(v.as_chunks::<2>().0.iter().map(|[a, b]| (a.clone(), b.clone())).collect())
    }
    /// Does a power-intent object exist (`find*` on the block)? `kind`: `power_domain`,
    /// `logic_port`, `power_switch`, `isolation`, `level_shifter`, `inst`, `net`, or `master` (any
    /// library, in the database's order).
    pub fn upf_find(&self, kind: &str, name: &str) -> Result<bool> {
        Ok(sys::upf_find(self.r(), kind, name)?)
    }
    /// `dbPowerDomain::create`; `false` when the name is taken.
    /// ⛔ **NOT TRANSACTIONAL** — the power-intent creates and adders below are not journalled.
    pub fn pwr_domain_create(&mut self, name: &str) -> Result<bool> {
        Ok(sys::pwr_domain_create(self.r(), name)?)
    }
    /// `dbPowerDomain::addElement`, appended.
    pub fn pwr_domain_add_element(&mut self, domain: &str, element: &str) -> Result<()> {
        Ok(sys::pwr_domain_add_element(self.r(), domain, element)?)
    }
    /// `dbPowerDomain::addPowerSwitch`, appended.
    pub fn pwr_domain_add_power_switch(&mut self, domain: &str, sw: &str) -> Result<()> {
        Ok(sys::pwr_domain_add_power_switch(self.r(), domain, sw)?)
    }
    /// `dbPowerDomain::addIsolation`, appended.
    pub fn pwr_domain_add_isolation(&mut self, domain: &str, iso: &str) -> Result<()> {
        Ok(sys::pwr_domain_add_isolation(self.r(), domain, iso)?)
    }
    /// `dbPowerDomain::setArea` (DBU).
    pub fn pwr_domain_set_area(&mut self, domain: &str, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<()> {
        Ok(sys::pwr_domain_set_area(self.r(), domain, x1, y1, x2, y2)?)
    }
    /// `dbLogicPort::create` (an empty direction is stored as `in`); `false` when the name is taken.
    pub fn logic_port_create(&mut self, name: &str, direction: &str) -> Result<bool> {
        Ok(sys::logic_port_create(self.r(), name, direction)?)
    }
    /// `dbPowerSwitch::create`; `false` when the name is taken.
    pub fn pwr_switch_create(&mut self, name: &str) -> Result<bool> {
        Ok(sys::pwr_switch_create(self.r(), name)?)
    }
    /// `dbPowerSwitch::addInSupplyPort`, appended.
    pub fn pwr_switch_add_in_supply_port(&mut self, sw: &str, port: &str, net: &str) -> Result<()> {
        Ok(sys::pwr_switch_add_in_supply_port(self.r(), sw, port, net)?)
    }
    /// `dbPowerSwitch::addControlPort`, appended.
    pub fn pwr_switch_add_control_port(&mut self, sw: &str, port: &str, net: &str) -> Result<()> {
        Ok(sys::pwr_switch_add_control_port(self.r(), sw, port, net)?)
    }
    /// `dbPowerSwitch::addAcknowledgePort`, appended.
    pub fn pwr_switch_add_acknowledge_port(&mut self, sw: &str, port: &str, net: &str, expr: &str) -> Result<()> {
        Ok(sys::pwr_switch_add_acknowledge_port(self.r(), sw, port, net, expr)?)
    }
    /// `dbPowerSwitch::addOnState`, appended.
    pub fn pwr_switch_add_on_state(&mut self, sw: &str, state: &str, port: &str, expr: &str) -> Result<()> {
        Ok(sys::pwr_switch_add_on_state(self.r(), sw, state, port, expr)?)
    }
    /// `dbPowerSwitch::addPortMap(model port, switch port)`: the switch port names a terminal of
    /// the mapped cell. Errors as odb does when there is no cell or no such terminal.
    pub fn pwr_switch_add_port_map(&mut self, sw: &str, model_port: &str, switch_port: &str) -> Result<()> {
        Ok(sys::pwr_switch_add_port_map(self.r(), sw, model_port, switch_port)?)
    }
    /// `dbIsolation::create`; `false` when the name is taken.
    pub fn isolation_create(&mut self, name: &str) -> Result<bool> {
        Ok(sys::isolation_create(self.r(), name)?)
    }
    /// `dbIsolation::addIsolationCell`, appended (a name; not resolved until read).
    pub fn isolation_add_isolation_cell(&mut self, iso: &str, cell: &str) -> Result<()> {
        Ok(sys::isolation_add_isolation_cell(self.r(), iso, cell)?)
    }
    /// `dbLevelShifter::create(block, name, domain)`, which also adds it to the domain; `false`
    /// when the name is taken or the domain does not exist.
    pub fn level_shifter_create(&mut self, name: &str, domain: &str) -> Result<bool> {
        Ok(sys::level_shifter_create(self.r(), name, domain)?)
    }
    /// `dbLevelShifter::addElement`, appended.
    pub fn level_shifter_add_element(&mut self, ls: &str, element: &str) -> Result<()> {
        Ok(sys::level_shifter_add_element(self.r(), ls, element)?)
    }
    /// `dbLevelShifter::addExcludeElement`, appended.
    pub fn level_shifter_add_exclude_element(&mut self, ls: &str, element: &str) -> Result<()> {
        Ok(sys::level_shifter_add_exclude_element(self.r(), ls, element)?)
    }
    /// `dbLevelShifter::addInstance`, appended.
    pub fn level_shifter_add_instance(&mut self, ls: &str, inst: &str, port: &str) -> Result<()> {
        Ok(sys::level_shifter_add_instance(self.r(), ls, inst, port)?)
    }
    /// A power domain's area (`getArea`): `[x1, y1, x2, y2]`, or `None` when it was never set.
    pub fn pwr_domain_area(&self, domain: &str) -> Result<Option<[i32; 4]>> {
        let v = sys::pwr_domain_area(self.r(), domain)?;
        Ok(<[i32; 4]>::try_from(v.as_slice()).ok())
    }
    /// `dbRegion::create`; `false` where odb returns nullptr (the name is taken).
    pub fn region_create(&mut self, name: &str) -> Result<bool> {
        Ok(sys::region_create(self.r(), name)?)
    }
    /// `dbRegion::setRegionType`: INCLUSIVE, EXCLUSIVE or SUGGESTED.
    pub fn region_set_type(&mut self, region: &str, kind: &str) -> Result<()> {
        Ok(sys::region_set_type(self.r(), region, kind)?)
    }
    /// `dbBox::create(region, …)`: one more boundary; `false` where odb returns nullptr.
    pub fn region_add_boundary(&mut self, region: &str, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<bool> {
        Ok(sys::region_add_boundary(self.r(), region, x1, y1, x2, y2)?)
    }
    /// `dbGroup::create(region, name)`; `false` where the group name is taken.
    pub fn group_create_in_region(&mut self, region: &str, name: &str) -> Result<bool> {
        Ok(sys::group_create_in_region(self.r(), region, name)?)
    }
    /// `dbGroup::setType`: PHYSICAL_CLUSTER, VOLTAGE_DOMAIN, POWER_DOMAIN or VISUAL_DEBUG.
    pub fn group_set_type(&mut self, group: &str, kind: &str) -> Result<()> {
        Ok(sys::group_set_type(self.r(), group, kind)?)
    }
    /// `dbGroup::addInst`: moves the instance out of any group it is in; the group's list is
    /// prepended to.
    pub fn group_add_inst(&mut self, group: &str, inst: &str) -> Result<()> {
        Ok(sys::group_add_inst(self.r(), group, inst)?)
    }
    /// `dbNet::create`; `false` where the name is taken.
    pub fn net_try_create(&mut self, name: &str) -> Result<bool> {
        Ok(sys::net_try_create(self.r(), name)?)
    }
    /// `dbBTerm::create` on the named net; `false` where odb returns nullptr.
    pub fn bterm_try_create(&mut self, net: &str, name: &str) -> Result<bool> {
        Ok(sys::bterm_try_create(self.r(), net, name)?)
    }
    /// The children of `module` ("" = the top module) in `getChildren` order: (hierarchical name of
    /// the dbModInst, name of its master module).
    pub fn module_children_paths(&self, module: &str) -> Result<Vec<(String, String)>> {
        Ok(sys::module_children_paths(self.r(), module)?.chunks(2).map(|c| (c[0].clone(), c[1].clone())).collect())
    }
    /// Every instance in `getInsts` order with its module's path: "" for none, "." for the top
    /// module, else the hierarchical name of the module's dbModInst.
    pub fn inst_module_paths(&self) -> Result<Vec<(String, String)>> {
        Ok(sys::inst_module_paths(self.r())?.chunks(2).map(|c| (c[0].clone(), c[1].clone())).collect())
    }
    /// An instance's iterms in `getITerms` order: (mterm, io type as odb names it, net or "").
    pub fn inst_iterm_info(&self, inst: &str) -> Result<Vec<(String, String, String)>> {
        Ok(sys::inst_iterm_info(self.r(), inst)?.chunks(3).map(|c| (c[0].clone(), c[1].clone(), c[2].clone())).collect())
    }
    /// A net's iterms in `getITerms` order (as connects and disconnects leave it): (instance, mterm).
    pub fn net_iterm_pairs(&self, net: &str) -> Result<Vec<(String, String)>> {
        Ok(sys::net_iterm_pairs(self.r(), net)?.chunks(2).map(|c| (c[0].clone(), c[1].clone())).collect())
    }
    /// A power domain's own isolation strategies, in its order.
    pub fn pwr_domain_isolations(&self, domain: &str) -> Result<Vec<String>> {
        Ok(sys::pwr_domain_isolations(self.r(), domain)?)
    }
    /// A power domain's own level-shifter strategies, in its order.
    pub fn pwr_domain_level_shifters(&self, domain: &str) -> Result<Vec<String>> {
        Ok(sys::pwr_domain_level_shifters(self.r(), domain)?)
    }
    /// `getIsolationCells`: each cell name looked up as a master, "" where there is none.
    pub fn isolation_cell_masters(&self, iso: &str) -> Result<Vec<String>> {
        Ok(sys::isolation_cell_masters(self.r(), iso)?)
    }
    /// Every master of every library, in `getLibs` then `getMasters` order.
    pub fn masters_in_lib_order(&self) -> Result<Vec<String>> {
        Ok(sys::masters_in_lib_order(self.r())?)
    }
    /// A master's mterms in order: (name, io type as odb names it).
    pub fn master_mterm_io(&self, master: &str) -> Result<Vec<(String, String)>> {
        Ok(sys::master_mterm_io(self.r(), master)?.chunks(2).map(|c| (c[0].clone(), c[1].clone())).collect())
    }
    /// `dbMaster::getArea`: width * height, in DBU^2.
    pub fn master_area(&self, master: &str) -> Result<i64> {
        Ok(sys::master_area(self.r(), master)?)
    }
    /// `dbInst::create`; `false` where odb returns nullptr.
    pub fn inst_try_create(&mut self, master: &str, name: &str) -> Result<bool> {
        Ok(sys::inst_try_create(self.r(), master, name)?)
    }
    /// An NDR's use-vias (`getUseVias`), in order.
    pub fn ndr_use_vias(&self, ndr: &str) -> Result<Vec<String>> {
        Ok(sys::ndr_use_vias(self.r(), ndr)?)
    }
    /// An NDR's use-via generate rules (`getUseViaRules`), in order.
    pub fn ndr_use_via_rules(&self, ndr: &str) -> Result<Vec<String>> {
        Ok(sys::ndr_use_via_rules(self.r(), ndr)?)
    }
    /// An NDR's wire extension per layer rule (`getWireExtension`), in [`ndr_layer_rules`](Self::ndr_layer_rules) order.
    pub fn ndr_layer_rule_wire_exts(&self, ndr: &str) -> Result<Vec<i32>> {
        Ok(sys::ndr_layer_rule_wire_exts(self.r(), ndr)?)
    }
    /// An NDR's layer rules (`getLayerRules`), in the database's order: `(layer, width, spacing)`.
    /// Empty when the rule is unknown. A width or spacing never set reads 0.
    pub fn ndr_layer_rules(&self, ndr: &str) -> Result<Vec<(String, i32, i32)>> {
        let layers = sys::ndr_layer_rule_layers(self.r(), ndr)?;
        let p = sys::ndr_layer_rule_params(self.r(), ndr)?;
        Ok(layers.into_iter().enumerate().map(|(i, l)| (l, p[2 * i], p[2 * i + 1])).collect())
    }
    /// How many access points the block's terminals carry: instance terminals' preferred ones plus
    /// block pins'. grt reads pin positions from them when present; zero means none to model.
    pub fn block_access_point_count(&self) -> Result<usize> {
        Ok(sys::block_access_point_count(self.r())?)
    }
    /// An instance terminal's PREFERRED access points (the detailed router's), in
    /// `getPrefAccessPoints` order (by master pin), as `(x, y, routing level)` — the point as
    /// stored, relative to the instance's location.
    pub fn iterm_pref_access_points(&self, inst: &str, pin: &str) -> Result<Vec<(i32, i32, i32)>> {
        Ok(sys::iterm_pref_access_points(self.r(), inst, pin)?.chunks(3).filter(|c| c.len() == 3).map(|c| (c[0], c[1], c[2])).collect())
    }
    /// EVERY access point of an instance terminal (`getAccessPoints`): master pins by ascending
    /// id, each pin's points in stored order, as `(x, y, routing level)` — the point as stored,
    /// relative to the instance's location. What a non-core terminal's router reads.
    pub fn iterm_access_points(&self, inst: &str, pin: &str) -> Result<Vec<(i32, i32, i32)>> {
        Ok(sys::iterm_access_points(self.r(), inst, pin)?.chunks(3).filter(|c| c.len() == 3).map(|c| (c[0], c[1], c[2])).collect())
    }
    /// How many access points an instance terminal has over all its master pins.
    pub fn iterm_access_point_count(&self, inst: &str, pin: &str) -> Result<usize> {
        Ok(sys::iterm_access_point_count(self.r(), inst, pin)?)
    }
    /// A net's routed wire as the wire decoder walks it: `T|<wire type>`, then one record per op
    /// (`<opcode>|fields`, opcodes numbered as the decoder's: 0–3 path kinds `|layer`, 4 point
    /// `|x|y`, 5 point with extension `|x|y|ext`, 6 block via / 7 tech via `|name|bottom|top`, 8
    /// rect `|l|b|r|t`, 9 iterm, 10 bterm, 11 rule), ending `12`. Empty without a wire.
    pub fn net_wire_decode(&self, net: &str) -> Result<Vec<String>> {
        Ok(sys::net_wire_decode(self.r(), net)?)
    }
    /// The mask-colour state at each record of [`Self::net_wire_decode`], record for record (the
    /// `T|` header included, uncoloured). Empty without a wire.
    pub fn net_wire_decode_masks(&self, net: &str) -> Result<Vec<WireMaskState>> {
        Ok(sys::net_wire_decode_masks(self.r(), net)?
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| WireMaskState { color: (c[0] != 0).then_some(c[0] as u8), via: ViaMask::unpack(c[1]) })
            .collect())
    }
    /// The mask of each box [`Self::net_wire_boxes`] returns, box for box (0 none): a segment or
    /// patch takes the metal colour in force at it; a via's boxes take the via's bottom, cut or top
    /// colour by the layer they are on.
    pub fn net_wire_box_masks(&self, net: &str) -> Result<Vec<u8>> {
        Ok(sys::net_wire_box_masks(self.r(), net)?.into_iter().map(|m| m as u8).collect())
    }
    /// A net's global-route guides in stored order: `(layer, via layer (empty for a wire guide),
    /// box, congested)`.
    #[allow(clippy::type_complexity)]
    pub fn net_guides(&self, net: &str) -> Result<Vec<(String, String, [i32; 4], bool)>> {
        Ok(sys::net_guides(self.r(), net)?
            .into_iter()
            .filter_map(|g| {
                let f: Vec<&str> = g.split(',').collect();
                let n = |i: usize| f.get(i)?.parse::<i32>().ok();
                Some((f.first()?.to_string(), f.get(1)?.to_string(), [n(2)?, n(3)?, n(4)?, n(5)?], n(6)? != 0))
            })
            .collect())
    }
    /// A layer's LEF58_TYPE (`NWELL`, `PWELL`, `DIFFUSION`, …; `NONE` when it has none; empty
    /// when the layer is unknown).
    pub fn layer_lef58_type(&self, layer: &str) -> String {
        sys::layer_lef58_type(self.r(), layer)
    }
    /// A layer's string properties, `(name, value)`, read-only, in odb's order. odb's LEF reader
    /// keeps EVERY layer `PROPERTY` this way, the ones it parses into rules and the ones it does
    /// not (its ODB-0388 "unsupported property" INFO), so a consumer can list what odb left
    /// unparsed from the database alone. Empty for a layer the technology does not have.
    pub fn layer_string_properties(&self, layer: &str) -> Vec<(String, String)> {
        sys::layer_string_properties(self.r(), layer)
            .into_iter()
            .filter_map(|e| e.split_once('\t').map(|(k, v)| (k.to_string(), v.to_string())))
            .collect()
    }
    /// Which rule families a layer carries, `(family, count)` for each present — for a consumer
    /// to REFUSE what it does not model rather than silently ignore it. Families: `min_step`,
    /// `lef58_min_step`, `min_cut`, `lef58_min_cut`, `two_widths_spacing`, `v55_influence`,
    /// `lef58_cut_class`, `lef58_cut_spacing`, `lef58_cut_spacing_table`, `lef58_spacing_eol`,
    /// `lef58_eol_keepout`, `lef58_eol_extension`, `lef58_spacing_table_prl`,
    /// `lef58_corner_spacing`, `lef58_area`, `lef58_forbidden_spacing`, `lef58_keepout_zone`,
    /// `cut_spacing` (plain LEF 5.4 cut spacing), `cut_spacing_with_clauses` (stacking, centre
    /// to centre, same net, parallel overlap, second layer or adjacent cuts),
    /// `metal_width_via_map` (on its cut layer).
    pub fn layer_rule_census(&self, layer: &str) -> Vec<(String, usize)> {
        sys::layer_rule_census(self.r(), layer)
            .into_iter()
            .filter_map(|e| {
                let (k, v) = e.split_once('=')?;
                Some((k.to_string(), v.parse().ok()?))
            })
            .collect()
    }
    /// A block pin's access points, stored order, as `(x, y, routing level)` in absolute DBU.
    pub fn bpin_access_points(&self, bterm: &str, pin: usize) -> Result<Vec<(i32, i32, i32)>> {
        Ok(sys::bpin_access_points(self.r(), bterm, pin)?.chunks(3).filter(|c| c.len() == 3).map(|c| (c[0], c[1], c[2])).collect())
    }
    /// Add an access point to a master pin (`pin`-th of the terminal) at unique-class index
    /// `pin_access_idx`: point relative to the class, layer, accesses (bits N 1, S 2, E 4, W 8,
    /// U 16, D 32), low/high cost type (on-grid 0 … nearby 4), single-cut vias by name, segments
    /// (`x0 y0 x1 y1 begin_trunc end_trunc` each). Returns its index among the pin's points there.
    #[allow(clippy::too_many_arguments)]
    pub fn mpin_add_access_point(&mut self, master: &str, term: &str, pin: usize, pin_access_idx: u32, point: (i32, i32), layer: &str, accesses: u8, types: (i32, i32), vias: &[String], segs: &[i32]) -> Result<i32> {
        Ok(sys::mpin_add_access_point(self.r(), master, term, pin, pin_access_idx, point.0, point.1, layer, accesses, types.0, types.1, vias, segs)?)
    }
    /// Set an instance terminal pin's preferred access point: the `ap`-th of its master pin's
    /// points at `pin_access_idx`, or none.
    pub fn iterm_set_access_point(&mut self, inst: &str, term: &str, pin: usize, pin_access_idx: u32, ap: Option<usize>) -> Result<()> {
        Ok(sys::iterm_set_access_point(self.r(), inst, term, pin, pin_access_idx, ap.map_or(-1, |a| a as i32))?)
    }
    /// Add an access point to a block pin (absolute point; the rest as `mpin_add_access_point`).
    #[allow(clippy::too_many_arguments)]
    pub fn bpin_add_access_point(&mut self, bterm: &str, pin: usize, point: (i32, i32), layer: &str, accesses: u8, types: (i32, i32), vias: &[String], segs: &[i32]) -> Result<()> {
        Ok(sys::bpin_add_access_point(self.r(), bterm, pin, point.0, point.1, layer, accesses, types.0, types.1, vias, segs)?)
    }
    /// Replace a net's routing with paths from a flat op stream (records): `0 layer ndr` a new
    /// ROUTED path on `names[layer]` (ndr 1: with the net's rule for that layer), `1 x y` a
    /// point, `2 x y ext` a point with its extension, `3 via` the tech via `names[via]`, `4 via`
    /// the block via `names[via]`, `5 xl yl xh yh` a rectangle about the last point; mask colour:
    /// `6 c` metal colour 1..=3 for the ONE point or rectangle that follows (odb's decoder at the
    /// b6cfa691 pin forgets a metal colour at the next step), `7` none, `8 b c t` via colours 0..=3
    /// (bottom, cut, top) for every later via until changed, `9` no via colour.
    pub fn net_write_wire(&mut self, net: &str, ops: &[i32], names: &[String]) -> Result<()> {
        Ok(sys::net_write_wire(self.r(), net, ops, names)?)
    }
    /// A router-made via as a default block via (nothing when one of the name exists): `boxes`
    /// records `(0 layer1 | 1 cut | 2 layer2, xl, yl, xh, yh)`, created in order.
    pub fn block_create_via(&mut self, name: &str, layers: (&str, &str, &str), boxes: &[i32]) -> Result<()> {
        Ok(sys::block_create_via(self.r(), name, layers.0, layers.1, layers.2, boxes)?)
    }
    /// The block's gcell grid set to one uniform pattern per axis `(origin, count, step)`: created
    /// when absent, kept when identical, an error when different.
    pub fn block_set_gcell_grid(&mut self, x: (i32, i32, i32), y: (i32, i32, i32)) -> Result<()> {
        Ok(sys::block_set_gcell_grid(self.r(), x.0, x.1, x.2, y.0, y.1, y.2)?)
    }
    /// Replace the block's gcell grid with one pattern per axis — `resetGrid` first, as global
    /// routing's `updateDbCongestion` does after every route. [`Db::block_set_gcell_grid`] keeps an
    /// identical grid and refuses a different one; this replaces whatever is there.
    pub fn block_reset_gcell_grid(&mut self, x: (i32, i32, i32), y: (i32, i32, i32)) -> Result<()> {
        Ok(sys::block_reset_gcell_grid(self.r(), x.0, x.1, x.2, y.0, y.1, y.2)?)
    }
    /// A layer's MINENCLOSEDAREA rules without a width (the detailed router skips those with one),
    /// each rule's area. Empty when the layer has none.
    pub fn layer_min_enclosed_areas(&self, layer: &str) -> Vec<i64> {
        sys::layer_min_enclosed_areas(self.r(), layer)
    }
    /// LEF58_MINIMUMCUT rule `idx` of `layer`, its per-cut-class counts (`MINIMUMCUT CUTCLASS c n
    /// …`) as (class, count) in the database's map order (by class name). Empty for a rule
    /// written without CUTCLASS, or one not found.
    pub fn mincutrule_cut_class_cuts(&self, layer: &str, idx: usize) -> Vec<(String, i32)> {
        sys::mincutrule_cut_class_cuts(self.r(), layer, idx)
            .into_iter()
            .filter_map(|s| {
                let (c, n) = s.split_once('\t')?;
                Some((c.to_string(), n.parse().ok()?))
            })
            .collect()
    }
    /// A master's LEF class string. Empty when the master is unknown.
    pub fn master_get_type(&self, master: &str) -> Result<String> {
        Ok(sys::master_get_type(self.r(), master)?)
    }
    /// An instance's bounding box in placed coordinates, `[x_min, y_min, x_max, y_max]`.
    /// Empty when the instance is unknown. Reflects orientation, which origin + master size does
    /// not.
    pub fn inst_bbox(&self, inst: &str) -> Result<Vec<i32>> {
        Ok(sys::inst_bbox(self.r(), inst)?)
    }
    /// Create a **physical-only** instance: a cell in the layout but not the netlist, which is
    /// what every tap, endcap and filler is. Use this rather than [`create_inst`](Self::create_inst)
    /// for anything a placer inserts, or the cell lands in the hierarchy.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_physical_inst(&mut self, master: &str, name: &str) -> Result<()> {
        Ok(sys::create_physical_inst(self.r(), master, name)?)
    }
    /// Routing track coordinates on a layer: `(x tracks, y tracks)`.
    ///
    /// Every legal pin slot sits on a track, so this is the foundation of pin placement. A layer
    /// with no track grid — a cut layer, say — reports empty vectors, which is an answer rather
    /// than an error.
    /// Add an X track pattern to `layer`'s grid, creating the grid if it has none.
    ///
    /// 🔑 **Mirrors `dbTrackGrid::addGridPatternX`, and the find-or-create of
    /// `InitFloorplan::makeTracks`** — repeated calls for one layer ADD patterns to the same grid.
    /// ⚠️ `origin` and `step` are DATABASE UNITS, not microns.
    pub fn add_track_pattern_x(&mut self, layer: &str, origin: i32, count: i32, step: i32)
        -> Result<()> {
        Ok(sys::add_track_pattern_x(self.r(), layer, origin, count, step)?)
    }

    /// Add a Y track pattern to `layer`'s grid, creating the grid if it has none.
    /// ⚠️ `origin` and `step` are DATABASE UNITS, not microns.
    pub fn add_track_pattern_y(&mut self, layer: &str, origin: i32, count: i32, step: i32)
        -> Result<()> {
        Ok(sys::add_track_pattern_y(self.r(), layer, origin, count, step)?)
    }

    /// [`Self::add_track_pattern_x`] with a DEF track mask (`TRACKS ... MASK first_mask
    /// [SAMEMASK]`): the first track's mask (1..=3, 0 for none), from which the masks then
    /// alternate track by track, or stay on it with `same_mask`.
    pub fn add_track_pattern_x_masked(&mut self, layer: &str, origin: i32, count: i32, step: i32, first_mask: i32, same_mask: bool)
        -> Result<()> {
        Ok(sys::add_track_pattern_x_masked(self.r(), layer, origin, count, step, first_mask, same_mask)?)
    }

    /// [`Self::add_track_pattern_y`] with a DEF track mask; see [`Self::add_track_pattern_x_masked`].
    pub fn add_track_pattern_y_masked(&mut self, layer: &str, origin: i32, count: i32, step: i32, first_mask: i32, same_mask: bool)
        -> Result<()> {
        Ok(sys::add_track_pattern_y_masked(self.r(), layer, origin, count, step, first_mask, same_mask)?)
    }

    /// The DEF track mask of each pattern [`Self::track_patterns`] returns, x and y, pattern for
    /// pattern.
    ///
    /// 🔑 Each axis reads its own patterns' masks, whatever order the X and Y patterns were added
    /// or listed in a DEF (opendb-lib keeps the grid's one mask list as X entries, then Y; the
    /// pinned odb would read pattern `i` of either axis from entry `i`). `tests/track_masks.rs`.
    pub fn track_pattern_masks(&self, layer: &str) -> Result<(Vec<TrackMask>, Vec<TrackMask>)> {
        let pairs = |v: Vec<i32>| -> Vec<TrackMask> {
            v.chunks(2)
                .filter(|c| c.len() == 2)
                .map(|c| TrackMask { first_mask: c[0] as u8, same_mask: c[1] != 0 })
                .collect()
        };
        Ok((pairs(sys::track_pattern_masks_x(self.r(), layer)?), pairs(sys::track_pattern_masks_y(self.r(), layer)?)))
    }

    pub fn track_grid(&self, layer: &str) -> Result<(Vec<i32>, Vec<i32>)> {
        Ok((sys::track_grid_x(self.r(), layer)?, sys::track_grid_y(self.r(), layer)?))
    }
    /// Track **patterns** on a layer as `(origin, count, step)`, x and y.
    ///
    /// [`track_grid`](Self::track_grid) answers "where are the tracks"; this is the grid itself.
    /// Pin placement indexes tracks by number from a pattern's origin, and a layer may carry
    /// several patterns with different pitches.
    pub fn track_patterns(&self, layer: &str) -> Result<(Vec<(i32, i32, i32)>, Vec<(i32, i32, i32)>)> {
        let trip = |v: Vec<i32>| -> Vec<(i32, i32, i32)> {
            v.chunks(3).filter(|c| c.len() == 3).map(|c| (c[0], c[1], c[2])).collect()
        };
        Ok((
            trip(sys::track_patterns_x(self.r(), layer)?),
            trip(sys::track_patterns_y(self.r(), layer)?),
        ))
    }
    /// A **master's own** shapes, in master coordinates: `(layer number, x0, y0, x1, y1)`.
    ///
    /// Master coordinates, not placed ones — a placer asks "would this cell fit here" about a cell
    /// it has not put anywhere yet, so it needs the shapes before any transform.
    ///
    /// Obstructions and pin shapes are separate because they are treated differently: an
    /// obstruction on an OVERLAP-type layer is the cell's true **outline**, while pin shapes take
    /// part in the per-layer clearance check.
    pub fn master_obstruction_boxes(&self, master: &str) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(chunk5(sys::master_obstruction_boxes(self.r(), master)?))
    }

    /// Each of the master's obstructions' `(DESIGNRULEWIDTH, SPACING)`, in the order
    /// [`Db::master_obstruction_boxes`] returns the boxes; `-1` where the LEF gave none. An
    /// obstruction carrying either is a blockage with its own rule, not part of the layer's merged
    /// shapes, so a reader that does not model that rule should refuse such a master.
    pub fn master_obstruction_rules(&self, master: &str) -> Result<Vec<(i32, i32)>> {
        Ok(sys::master_obstruction_rules(self.r(), master)?.as_chunks::<2>().0.iter().map(|c| (c[0], c[1])).collect())
    }

    /// A master's pin shapes, in master coordinates: `(layer number, x0, y0, x1, y1)`.
    pub fn master_pin_boxes(&self, master: &str) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(chunk5(sys::master_pin_boxes(self.r(), master)?))
    }

    /// How many MPins one terminal of a master has.
    pub fn num_mpins(&self, master: &str, term: &str) -> usize {
        self.num_mterm_get_m_pins(master, term)
    }

    /// Pin rectangles of **one MPin** of one terminal: `(layer number, x0, y0, x1, y1)` in master
    /// coordinates.
    ///
    /// 🔑 [`Self::mterm_pin_boxes`] flattens every MPin of the terminal into one list, which loses
    /// the grouping. A rule that asks *which layer does this pin sit on* reads the answer from the
    /// **MPin's first box**, not from the box under examination — so on a terminal with two MPins
    /// on different layers, the flattened form answers a different question and never says so.
    pub fn mpin_boxes(
        &self,
        master: &str,
        term: &str,
        idx: usize,
    ) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(chunk5(sys::mpin_boxes(self.r(), master, term, idx)?))
    }

    /// The instance's halo as `(left, bottom, right, top, is_soft)`, or `None` if it has none.
    ///
    /// ⚠️ **The four numbers are per-side DISTANCES, not a rectangle** — odb stores them in a
    /// `dbBox` and the field names read like coordinates. A hard halo is floored by the command's
    /// base halo side by side; a soft one is taken as it stands.
    pub fn inst_halo(&self, inst: &str) -> Result<Option<(i64, i64, i64, i64, bool)>> {
        let v = sys::inst_halo(self.r(), inst)?;
        if v.len() < 5 {
            return Ok(None);
        }
        Ok(Some((v[0], v[1], v[2], v[3], v[4] != 0)))
    }
    /// Every terminal of a master, as `(name, signal type)` — `POWER`, `GROUND`, `SIGNAL`, …
    ///
    /// 🔑 **The signal type is why this exists.** Selecting a master's supply pins — which is how
    /// `dpl` decides whether a cell's power rails line up with a row's — needs the `dbSigType`,
    /// and no other accessor here carries it for a master terminal.
    ///
    /// ⚠️ Empty for an unknown master, which is indistinguishable from a master with no terminals.
    /// Check the master exists first if that distinction matters.
    pub fn master_mterms(&self, master: &str) -> Result<Vec<(String, String)>> {
        Ok(sys::master_mterms(self.r(), master)?
            .into_iter()
            .filter_map(|row| {
                let (n, t) = row.split_once('\t')?;
                Some((n.to_string(), t.to_string()))
            })
            .collect())
    }

    /// Pin rectangles of **one** terminal, as `(layer number, x0, y0, x1, y1)` in master coordinates.
    ///
    /// ⚠️ [`Self::master_pin_boxes`] merges every terminal's shapes together, which throws away
    /// which terminal a shape belongs to. Connection by abutment turns on exactly that.
    pub fn mterm_pin_boxes(&self, master: &str, term: &str) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(chunk5(sys::mterm_pin_boxes(self.r(), master, term)?))
    }

    /// The same pin rectangles, but **without** the ones a POLYGON port decomposes into.
    ///
    /// ⚠️ `dbMPin::getGeometry()` includes decomposed polygons by default, so a caller that also
    /// reads the polygons back would count an octagonal pad twice — once as an octagon, once as
    /// the staircase of rectangles it splits into. Pair this with [`Db::iterm_pin_polygons`].
    pub fn mterm_pin_boxes_excluding_polygons(
        &self,
        master: &str,
        term: &str,
    ) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(chunk5(sys::mterm_pin_boxes_excluding_polygons(self.r(), master, term)?))
    }

    /// The POLYGON ports of an instance terminal, **already through the instance transform**.
    ///
    /// Returned as `(layer number, points)` per polygon. The transform is applied inside the
    /// binding, so nothing here has to reimplement `dbTransform` on a polygon.
    pub fn iterm_pin_polygons(&self, iterm: &str) -> Result<Vec<(i64, Vec<(i32, i32)>)>> {
        let flat = sys::iterm_pin_polygons(self.r(), iterm)?;
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + 1 < flat.len() {
            let layer = flat[i] as i64;
            let n = flat[i + 1].max(0) as usize;
            i += 2;
            if i + 2 * n > flat.len() {
                break;
            }
            out.push((layer, (0..n).map(|k| (flat[i + 2 * k], flat[i + 2 * k + 1])).collect()));
            i += 2 * n;
        }
        Ok(out)
    }

    /// Start a fresh special wire on a net, so the wires written after it group separately.
    ///
    /// 🔑 The RDL router creates one `dbSWire` per **segment**, not one per net. The grouping is
    /// visible in the DEF — each swire prints its own status keyword and its remaining wires print
    /// `NEW` — so a writer that creates one per net emits a different file for identical geometry.
    pub fn new_swire(&mut self, net: &str, fixed: bool) -> Result<()> {
        sys::net_new_swire(self.r(), net, fixed)?;
        Ok(())
    }

    /// A boolean property on an instance terminal — `Some(value)`, or `None` when absent.
    ///
    /// ⚠️ **Absent is not false.** Callers that treat a missing property as `false` invert the
    /// meaning of every terminal that simply never had one.
    pub fn iterm_bool_property(&self, iterm: &str, name: &str) -> Result<Option<bool>> {
        Ok(match sys::iterm_bool_property(self.r(), iterm, name)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        })
    }

    /// The same property on the **master** terminal, which a whole library shares.
    pub fn mterm_bool_property(
        &self,
        master: &str,
        term: &str,
        name: &str,
    ) -> Result<Option<bool>> {
        Ok(match sys::mterm_bool_property(self.r(), master, term, name)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        })
    }

    /// Grow (or, with a negative margin, shrink) a polygon — `odb::Polygon::bloat`.
    ///
    /// 🔑 The result is a **closed, counter-clockwise** ring, and for a non-rectilinear polygon the
    /// offset is not a per-edge shift. This calls the library the reference calls rather than
    /// reimplementing it, so the two cannot drift apart.
    pub fn polygon_bloat(&self, points: &[(i32, i32)], margin: i32) -> Result<Vec<(i32, i32)>> {
        let flat: Vec<i32> = points.iter().flat_map(|&(x, y)| [x, y]).collect();
        let out = sys::polygon_bloat(&flat, margin)?;
        Ok(out.as_chunks::<2>().0.iter().map(|c| (c[0], c[1])).collect())
    }

    /// A layer's **type** — `ROUTING`, `CUT`, `OVERLAP`, and so on.
    ///
    /// ⚠️ The type, not the name. A layer named `OVERLAP` in one technology is a coincidence; the
    /// type is what marks an obstruction as an outline rather than as metal.
    pub fn layer_get_type(&self, layer: &str) -> Result<String> {
        Ok(sys::layer_get_type(self.r(), layer)?)
    }

    /// `dbBlock::getCoreAreaPolygon()`: the core outline's vertices in order (a rectangular core:
    /// its four corners). The resizer clamps a cell into a rectilinear core's rectangles
    /// (OpenROAD #12555).
    pub fn core_area_polygon(&self) -> Result<Vec<(i32, i32)>> {
        Ok(sys::block_get_core_area_polygon(self.r())?
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| (c[0], c[1]))
            .collect())
    }

    /// The die outline as a closed polygon of `(x, y)` points.
    ///
    /// ⚠️ **A rectangle reports five points**, the last repeating the first. More than five means a
    /// genuinely rectilinear die, and that count is exactly how the reference decides whether to
    /// place pins on four edges or on an arbitrary outline — so it is a branch condition, not a
    /// description.
    pub fn die_area_polygon(&self) -> Result<Vec<(i32, i32)>> {
        Ok(sys::die_area_polygon(self.r())?
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| (c[0], c[1]))
            .collect())
    }

    /// The **top-layer pin grid**, if the design defines one
    /// (`define_pin_shape_pattern`): the layer, the step in each direction, the pin size, the
    /// keepout, the region's enclosing rectangle, and whether that region really is a rectangle.
    ///
    /// Pins assigned to this grid sit on a 2-D lattice *inside* the die rather than on its
    /// boundary — a different placement surface, not a variation on the edges.
    pub fn bterm_top_layer_grid(&self) -> Result<Option<TopLayerGrid>> {
        let v = sys::bterm_top_layer_grid(self.r())?;
        let [x_step, y_step, pin_width, pin_height, keepout, x0, y0, x1, y1] = v[..] else {
            return Ok(None);
        };
        Ok(Some(TopLayerGrid {
            layer: sys::bterm_top_layer_grid_layer(self.r())?,
            x_step,
            y_step,
            pin_width,
            pin_height,
            keepout,
            region: (x0, y0, x1, y1),
            region_is_rect: sys::bterm_top_layer_grid_is_rect(self.r())?,
        }))
    }

    /// Regions no pin may occupy — `exclude_io_pin_region`, as `(x0, y0, x1, y1)`.
    ///
    /// Read back from the block for the same reason constraints are: the design records them, so
    /// a placer told them separately could disagree with what it reads. A degenerate rectangle is
    /// an interval along one edge.
    pub fn blocked_regions_for_pins(&self) -> Result<Vec<(i32, i32, i32, i32)>> {
        Ok(sys::blocked_regions_for_pins(self.r())?
            .chunks(4)
            .filter(|c| c.len() == 4)
            .map(|c| (c[0], c[1], c[2], c[3]))
            .collect())
    }

    /// Every metal shape of every port already placed **fixed**: `(layer number, x0, y0, x1, y1)`.
    ///
    /// A fixed port is not ours to move — and the positions its metal covers are not ours to fill
    /// either. Resolve layer numbers with [`layer_name_by_number`](Self::layer_name_by_number).
    pub fn fixed_bterm_shapes(&self) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::fixed_bterm_shapes(self.r())?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0], c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32))
            .collect())
    }

    /// The **pin groups** the design declares: ports that must land on adjacent slots, and
    /// whether their declared order matters.
    ///
    /// A group is a placement primitive, not a hint: its members occupy a contiguous run of slots,
    /// so a group that cannot find one has to be handled rather than spread out.
    pub fn bterm_groups(&self) -> Result<Vec<(Vec<String>, bool)>> {
        (0..sys::num_bterm_groups(self.r())?)
            .map(|i| Ok((sys::nth_bterm_group(self.r(), i)?, sys::nth_bterm_group_ordered(self.r(), i)?)))
            .collect()
    }

    /// A port's **constraint region**, if the design declares one: `(x0, y0, x1, y1)`.
    ///
    /// `set_io_pin_constraint -region` writes this onto the port in the database rather than
    /// passing it to a tool, so it survives a write/read cycle and is read back here — a placer
    /// must not be told the constraints separately, or the two can disagree.
    ///
    /// ⚠️ **Read the rectangle's shape, not just its extent.** A DEGENERATE rectangle (zero width
    /// or zero height) is an interval along one die edge, which is the ordinary case. One with
    /// real area is a top-layer region, an entirely different placement path.
    pub fn bterm_constraint_region(&self, bterm: &str) -> Result<Option<(i32, i32, i32, i32)>> {
        let v = sys::bterm_constraint_region(self.r(), bterm)?;
        Ok(match v[..] {
            [x0, y0, x1, y1] => Some((x0, y0, x1, y1)),
            _ => None,
        })
    }

    /// The metal of every SPECIAL-net via, decomposed onto its layers (`dbSBox::getViaBoxes`: block
    /// and tech vias, cut layers included): `(layer number, x0, y0, x1, y1)`. With
    /// [`Self::special_wire_boxes`] it is what detailed placement's `Grid::markBlocked` reads.
    pub fn special_via_boxes(&self) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::special_via_boxes(self.r())?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0], c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32))
            .collect())
    }

    /// Every routing layer name, in stack order, with its routing direction
    /// (`HORIZONTAL`/`VERTICAL`/`NONE`).
    ///
    /// Direction is not in the generated surface, and it decides how a fill shape is oriented and
    /// which axis a line-end spacing applies to.
    pub fn layers_with_direction(&self) -> Result<Vec<(String, String)>> {
        (0..sys::num_layers(self.r())?)
            .map(|i| {
                let n = sys::nth_layer_name(self.r(), i)?;
                let d = sys::layer_direction(self.r(), &n)?;
                Ok((n, d))
            })
            .collect()
    }
    /// Every shape of every **placed** instance: `(layer number, x0, y0, x1, y1)` in placed
    /// coordinates.
    ///
    /// This is the design's own metal — pins and internal routing — and it is what density fill
    /// must not land on. Resolve layer numbers with [`layer_name_by_number`](Self::layer_name_by_number).
    pub fn inst_shapes(&self) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::inst_shapes(self.r())?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0], c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32))
            .collect())
    }
    /// Every **special**-wire box as `(layer number, x0, y0, x1, y1)`, with via enclosures
    /// decomposed onto the layers they occupy.
    ///
    /// Special wires are the power grid. They are a separate collection from routed signal wires,
    /// and anything reasoning about occupied metal needs both.
    pub fn swire_boxes(&self) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::swire_boxes(self.r())?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0], c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32))
            .collect())
    }
    /// The mask of each box [`Self::swire_boxes`] returns, box for box (0 none): a wire's DEF
    /// `MASK`; a via's boxes its bottom, cut or top mask by the layer they are on.
    pub fn swire_box_masks(&self) -> Result<Vec<u8>> {
        Ok(sys::swire_box_masks(self.r())?.into_iter().map(|m| m as u8).collect())
    }
    /// The net of each box [`Self::swire_boxes`] returns, box for box.
    pub fn swire_box_nets(&self) -> Result<Vec<String>> {
        Ok(sys::swire_box_nets(self.r())?)
    }
    /// Every placed instance's master pin and obstruction boxes (vias excluded), placed, with the
    /// mask the cell LEF gives each (`RECT MASK n`; 0 when none) and the net of the terminal a pin
    /// box belongs to (empty for an obstruction or an unconnected pin).
    /// Set each master box's mask from a cell LEF's `RECT MASK n`, for a db whose masters came
    /// from an `.odb` written by a tool whose LEF reader dropped them (every LEF read through
    /// this crate keeps them). Returns `(boxes set, statements with no unset box to match)`.
    pub fn apply_lef_macro_masks(&self, lef: impl AsRef<std::path::Path>) -> Result<(u64, u64)> {
        let p = lef.as_ref().to_string_lossy();
        let v = sys::lef_apply_macro_masks(self.r(), &p)?;
        Ok((v.first().copied().unwrap_or(0), v.get(1).copied().unwrap_or(0)))
    }
    pub fn inst_master_boxes(&self) -> Result<Vec<CellBox>> {
        let recs = sys::inst_master_box_records(self.r())?;
        let nets = sys::inst_master_box_nets(self.r())?;
        Ok(recs
            .as_chunks::<7>().0.iter()
            .zip(nets)
            .map(|(c, net)| CellBox {
                layer: c[0],
                rect: [c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32],
                mask: c[5] as u8,
                obstruction: c[6] != 0,
                keep_out: c[6] == 2,
                net,
            })
            .collect())
    }
    /// The WIRE (non-via) boxes of every SPECIAL net: `(layer number, x0, y0, x1, y1, shape)`,
    /// `shape` the `dbWireShapeType` name (`"STRIPE"`, `"DRCFILL"`, …).
    ///
    /// ⛔ **Not [`Self::swire_boxes`] filtered.** That one serves density fill — vias decomposed onto
    /// their layers, every shape kept, specialness not asked — and detailed placement's
    /// `Grid::markBlocked` asks the other way on all three.
    pub fn special_wire_boxes(&self) -> Result<Vec<(i64, i32, i32, i32, i32, String)>> {
        let flat = sys::special_wire_boxes(self.r())?;
        let mut names: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
        let mut out = Vec::with_capacity(flat.len() / 6);
        for c in flat.chunks(6).filter(|c| c.len() == 6) {
            let shape = match names.get(&c[5]) {
                Some(n) => n.clone(),
                None => {
                    let n = sys::wire_shape_type_name(c[5] as i32)?;
                    names.insert(c[5], n.clone());
                    n
                }
            };
            out.push((c[0], c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32, shape));
        }
        Ok(out)
    }
    /// Every marker of the top-level marker category `name` and of every category under it, in
    /// the database's own order for that walk (`dbMarkerCategory::getAllMarkers`: by marker id,
    /// then by category, so sibling categories interleave). An absent category gives no markers.
    /// Read-only.
    pub fn category_markers(&self, name: &str) -> Result<Vec<CategoryMarker>> {
        let recs = sys::marker_category_all_records(self.r(), name)?;
        let layers = sys::marker_category_all_layers(self.r(), name)?;
        let mut nets = sys::marker_category_all_source_nets(self.r(), name)?.into_iter();
        let mut out = Vec::with_capacity(layers.len());
        for (c, layer) in recs.chunks(6).filter(|c| c.len() == 6).zip(layers) {
            out.push(CategoryMarker {
                layer: (c[0] != 0).then_some(layer),
                rect: [c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32],
                source_nets: nets.by_ref().take(c[5] as usize).collect(),
            });
        }
        Ok(out)
    }
    /// The non-via boxes of every net's special wiring, each with its address (net, swire, sbox)
    /// for [`Self::set_special_box_mask`], its layer mask and its shape type name.
    pub fn special_boxes(&self) -> Result<Vec<SpecialBox>> {
        let flat = sys::special_sbox_records(self.r())?;
        let nets = sys::special_sbox_record_nets(self.r())?;
        let mut names: std::collections::BTreeMap<i64, String> = std::collections::BTreeMap::new();
        let mut out = Vec::with_capacity(nets.len());
        for (c, net) in flat.chunks(9).filter(|c| c.len() == 9).zip(nets) {
            let shape = match names.get(&c[8]) {
                Some(n) => n.clone(),
                None => {
                    let n = sys::wire_shape_type_name(c[8] as i32)?;
                    names.insert(c[8], n.clone());
                    n
                }
            };
            out.push(SpecialBox {
                net,
                swire: c[0] as usize,
                sbox: c[1] as usize,
                layer: c[2],
                rect: [c[3] as i32, c[4] as i32, c[5] as i32, c[6] as i32],
                mask: c[7] as u8,
                shape,
            });
        }
        Ok(out)
    }
    /// Set the layer mask (0 = none, 1..=3) of one non-via special box, addressed as
    /// [`Self::special_boxes`] lists it. A via box is refused (its masks are per layer).
    pub fn set_special_box_mask(&mut self, net: &str, swire: usize, sbox: usize, mask: u8) -> Result<()> {
        Ok(sys::sbox_set_layer_mask(self.r(), net, swire, sbox, u32::from(mask))?)
    }
    /// Every block-via special box with its landing metal below and above (each the bounding box
    /// of the via's shapes on that layer; `None` when it has none) and its three layer masks.
    pub fn special_vias(&self) -> Result<Vec<SpecialVia>> {
        let flat = sys::special_via_records(self.r())?;
        let nets = sys::special_via_record_nets(self.r())?;
        let rect = |c: &[i64]| (c[0] <= c[2] && c[1] <= c[3]).then(|| [c[0] as i32, c[1] as i32, c[2] as i32, c[3] as i32]);
        Ok(flat
            .chunks(16)
            .filter(|c| c.len() == 16)
            .zip(nets)
            .map(|(c, net)| SpecialVia {
                net,
                swire: c[0] as usize,
                sbox: c[1] as usize,
                bottom: (c[2], rect(&c[3..7])),
                top: (c[7], rect(&c[8..12])),
                masks: [c[12] as u8, c[13] as u8, c[14] as u8],
            })
            .collect())
    }
    /// Set a via special box's bottom, cut and top masks (0 = none).
    pub fn set_special_via_masks(&mut self, net: &str, swire: usize, sbox: usize, masks: [u8; 3]) -> Result<()> {
        let [b, c, t] = masks.map(u32::from);
        Ok(sys::sbox_set_via_masks(self.r(), net, swire, sbox, b, c, t)?)
    }
    /// Obstruction rectangles as `(layer number, x0, y0, x1, y1)`.
    pub fn obstruction_boxes(&self) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::obstruction_boxes(self.r())?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0], c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32))
            .collect())
    }
    /// The obstructions a pin placement keeps clear of: every one with a layer except a
    /// system-reserved, fill or slot obstruction. `(layer number, x0, y0, x1, y1)`.
    pub fn pin_obstruction_boxes(&self) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::pin_obstruction_boxes(self.r())?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0], c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32))
            .collect())
    }
    /// Every obstruction with a layer, in block order, with its DEF spacing rules and its kind.
    /// Unfiltered: a pin placer's boundary pass skips system-reserved obstructions and its top-layer
    /// pass keeps them, so the filter belongs to the caller.
    pub fn obstruction_shapes_with_rules(&self) -> Result<Vec<RuledObstruction>> {
        Ok(sys::obstruction_shapes_with_rules(self.r())?
            .chunks(8)
            .filter(|c| c.len() == 8)
            .map(|c| RuledObstruction {
                shape: RuledShape { layer: c[0], rect: (c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32), min_spacing: c[5] as i32, effective_width: c[6] as i32 },
                system_reserved: c[7] & 1 != 0,
                fill: c[7] & 2 != 0,
                slot: c[7] & 4 != 0,
            })
            .collect())
    }
    /// Every box of every bpin whose OWN status is fixed (a multi-bpin term can mix statuses), in
    /// term / bpin / box order, with the bpin's DEF spacing rules. Whether the term counts as fixed
    /// and whether it is a supply are reported, not filtered.
    pub fn bpin_shapes_with_rules(&self) -> Result<Vec<RuledBPinShape>> {
        Ok(sys::bpin_shapes_with_rules(self.r())?
            .chunks(9)
            .filter(|c| c.len() == 9)
            .map(|c| RuledBPinShape {
                shape: RuledShape { layer: c[0], rect: (c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32), min_spacing: c[5] as i32, effective_width: c[6] as i32 },
                term_fixed: c[7] != 0,
                supply: c[8] != 0,
            })
            .collect())
    }
    /// Obstruction rectangles marked `+ FILLS`, as `(layer, x0, y0, x1, y1)`.
    ///
    /// ⛔ **Only these exclude metal fill.** Upstream `DensityFill.cpp::orNonFills()`:
    /// `if (obstruction->isFillObstruction() && box->getTechLayer() == layer)`. A plain ROUTING
    /// obstruction does NOT exclude fill — it constrains the router, and fill is not routed.
    /// Our issue [#11285] → upstream PR#11380.
    ///
    /// 🔑 **Do not reimplement this by filtering [`Self::obstruction_boxes`] with
    /// `obs_is_fill_obstruction(i)`.** That function skips any obstruction whose box carries no
    /// tech layer, so its output is not a dense index into the obstruction list, and the pairing
    /// would be off by one per skipped obstruction — silently, and only on designs that have one.
    /// The filtering is done in the shim where the obstruction pointer is in hand.
    pub fn fill_obstruction_boxes(&self) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::fill_obstruction_boxes(self.r())?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0], c[1] as i32, c[2] as i32, c[3] as i32, c[4] as i32))
            .collect())
    }
    /// Placement blockage rectangles as `(x0, y0, x1, y1)`.
    ///
    /// ⚠️ Distinct from [`Self::obstruction_boxes`], which are *routing* obstructions and carry a
    /// layer. A placement blockage has no layer: it forbids cells outright, everywhere in its box.
    pub fn blockage_boxes(&self) -> Result<Vec<(i32, i32, i32, i32)>> {
        Ok(sys::blockage_boxes(self.r())?
            .chunks(4)
            .filter(|c| c.len() == 4)
            .map(|c| (c[0], c[1], c[2], c[3]))
            .collect())
    }
    /// Create a PLACEMENT blockage over a rectangle, optionally associated with an instance.
    ///
    /// 🔑 `mpl` creates one soft blockage per placed macro over its **haloed** bbox
    /// (`HierRTLMP::commitMacroPlacementToDb`), and `block_macro_channels` creates them around
    /// fixed macros. 34 of upstream's 36 `mpl` DEF goldens carry a `BLOCKAGES` section, so this
    /// is on the main path, not a corner.
    ///
    /// `inst` empty means "not associated with an instance". A non-empty name that does not
    /// resolve is an error, never a silently unassociated blockage.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn create_blockage(
        &mut self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        inst: &str,
        soft: bool,
    ) -> Result<()> {
        Ok(sys::blockage_create(self.r(), x1, y1, x2, y2, inst, soft)?)
    }
    /// Number of placement blockages in the block.
    pub fn num_blockages(&self) -> Result<usize> {
        Ok(sys::num_blockages(self.r())?)
    }
    /// Destroy the blockage at `idx`.
    ///
    /// ⛔ **NOT TRANSACTIONAL** — see [`eco_try`](Self::eco_try). Undo with
    /// [`truncate_blockages`](Self::truncate_blockages).
    pub fn destroy_blockage(&mut self, idx: usize) -> Result<()> {
        Ok(sys::blockage_destroy(self.r(), idx)?)
    }
    /// Destroy every blockage beyond the first `keep`, restoring a recorded baseline.
    ///
    /// 🔑 **This is the manual half of a rollback.** Record `num_blockages()` before the edits;
    /// call this with that number to undo them. Works backwards, because destroying one shifts
    /// the indices of those after it.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn truncate_blockages(&mut self, keep: usize) -> Result<usize> {
        let have = self.num_blockages()?;
        for idx in (keep..have).rev() {
            self.destroy_blockage(idx)?;
        }
        Ok(have.saturating_sub(keep))
    }
    /// Create a fill rectangle. `mask` 0 means "no mask", which is what a single-mask layer wants.
    #[allow(clippy::too_many_arguments)]
    pub fn create_fill(
        &mut self,
        needs_opc: bool,
        mask: u32,
        layer: &str,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
    ) -> Result<()> {
        Ok(sys::fill_create(self.r(), needs_opc, mask, layer, x1, y1, x2, y2)?)
    }
    /// Number of fill shapes in the block.
    pub fn num_fills(&self) -> Result<usize> {
        Ok(sys::num_fills(self.r())?)
    }
    /// Every fill of the block with its layer and mask, in odb's `getFills()` order. A fill
    /// without a tech layer is skipped.
    pub fn fill_rects(&self) -> Result<Vec<FillRect>> {
        Ok(sys::fill_records(self.r())?
            .chunks(6)
            .filter(|c| c.len() == 6)
            .map(|c| FillRect {
                layer: c[0],
                mask: u8::try_from(c[1]).unwrap_or(u8::MAX),
                rect: [c[2] as i32, c[3] as i32, c[4] as i32, c[5] as i32],
            })
            .collect())
    }
    /// Destroy every fill; returns the count removed. Fill is regenerated, not patched.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn clear_fills(&mut self) -> Result<usize> {
        Ok(sys::clear_fills(self.r())?)
    }
    /// Destroy an instance. Errors when it does not exist, so a typo cannot pass as a no-op.
    /// Delete a net. Its terminals are left disconnected rather than deleted.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn destroy_net(&mut self, net: &str) -> Result<()> {
        Ok(sys::net_destroy(self.r(), net)?)
    }
    /// Append a special-wire box to a net, making the wire container if it has none.
    pub fn add_swire_box(
        &mut self,
        net: &str,
        layer: &str,
        rect: (i32, i32, i32, i32),
        fixed: bool,
    ) -> Result<()> {
        Ok(sys::swire_add_box(self.r(), net, fixed, layer, rect.0, rect.1, rect.2, rect.3)?)
    }
    /// The cut rectangle a `VIARULE GENERATE` declares for one of its layers.
    ///
    /// ⚠️ Returns `None` where the rule declares no rectangle — a via layer rule may carry an
    /// enclosure or a spacing without one, so an absent rect is ordinary rather than an error.
    pub fn via_layer_rule_rect(&self, gen_idx: usize, layer_idx: usize) -> Option<(i32, i32, i32, i32)> {
        let v = sys::techvialayerrule_rect(self.r(), gen_idx, layer_idx).ok()?;
        (v.len() == 4).then(|| (v[0], v[1], v[2], v[3]))
    }
    /// Create a **generated via** with explicit cut geometry, or leave an existing one of that
    /// name untouched.
    ///
    /// ⚠️ `cut_spacing` is **edge-to-edge**, which is what the database stores — not the
    /// centre-to-centre pitch a via generator works in. Passing the pitch spreads every cut array
    /// by one cut width.
    #[allow(clippy::too_many_arguments)]
    pub fn create_generated_via(
        &mut self,
        name: &str,
        rule: &str,
        layers: (&str, &str, &str),
        cut: (i32, i32),
        cut_spacing: (i32, i32),
        bottom_enclosure: (i32, i32),
        top_enclosure: (i32, i32),
        rows: i32,
        columns: i32,
        // The via's own centre offset. ⚠️ A via built from a technology-declared one carries
        // the offset of that via's cut extent; one built from a generate rule is centred already
        // and passes (0, 0).
        origin: (i32, i32),
    ) -> Result<()> {
        Ok(sys::via_create_generated(
            self.r(), name, rule, layers.0, layers.1, layers.2,
            cut.0, cut.1, cut_spacing.0, cut_spacing.1,
            bottom_enclosure.0, bottom_enclosure.1, top_enclosure.0, top_enclosure.1,
            rows, columns, origin.0, origin.1,
        )?)
    }
    /// Place a via on a net's special wire.
    ///
    /// ⚠️ A via is placed by its **centre**, unlike [`Self::add_swire_box`], which is given corners.
    pub fn add_swire_via(
        &mut self,
        net: &str,
        via: &str,
        at: (i32, i32),
        fixed: bool,
        shape: &str,
    ) -> Result<()> {
        Ok(sys::swire_add_via(self.r(), net, fixed, via, at.0, at.1, shape)?)
    }
    /// **LEF 5.5 `SPACINGTABLE PARALLELRUNLENGTH`** — the spacing a wire of `width` must keep from
    /// its neighbours when it runs alongside them for `prl`.
    ///
    /// ⚠️ Both arguments matter and both are looked up as thresholds: the table is indexed by the
    /// widest `WIDTH` row at or below `width` and the longest run-length column at or below `prl`,
    /// so a long wide wire takes a far larger spacing than its layer's nominal one. Nangate45's
    /// metal4 gives 280 for a minimum wire and 1800 for a 1um wire running the height of the core.
    ///
    /// Returns 0 where the layer declares no such table.
    /// The spacing the database itself would use for a shape of this width running `length`
    /// alongside another — `dbTechLayer::getSpacing(width, length)`.
    ///
    /// 🔑 **Three rules and a default, not one table:** the V5.4 range rules, then the V5.5
    /// `SPACINGTABLE` which overwrites them, then the smallest V5.4 rule whose range ends below
    /// the width, and only then the layer's plain `SPACING`.
    ///
    /// ⚠️ [`Self::layer_find_v55_spacing`] is the second of those alone. Reading it as "the
    /// spacing" gives a keep-out short by whatever the range rules add; patching that gap with the
    /// plain `SPACING` skips the range rules instead, which is a different wrong answer.
    pub fn layer_get_spacing_for(&self, layer: &str, width: i32, length: i32) -> Result<i32> {
        Ok(sys::layer_get_spacing_for(self.r(), layer, width, length)?)
    }
    pub fn layer_find_v55_spacing(&self, layer: &str, width: i32, prl: i32) -> Result<i32> {
        Ok(sys::layer_find_v55_spacing(self.r(), layer, width, prl)?)
    }
    /// The `SPACINGTABLE TWOWIDTHS` answer for two shapes of the given widths running `prl`
    /// alongside each other; `0` where the layer declares no such table.
    ///
    /// ⚠️ **A companion to [`Self::layer_find_v55_spacing`], not an alternative.** A layer may
    /// declare both and a keep-out must take the LARGER of the two — OpenROAD's own
    /// `TechLayer::getSpacing` is `max(getSpacing(width, length), findTwSpacing(width, width,
    /// length))`. Asking one alone gives a halo short by whatever the other rule adds, which
    /// shows up as a shape cut a few hundred units further along than it should be.
    pub fn layer_find_tw_spacing(
        &self,
        layer: &str,
        width1: i32,
        width2: i32,
        prl: i32,
    ) -> Result<i32> {
        Ok(sys::layer_find_tw_spacing(self.r(), layer, width1, width2, prl)?)
    }

    /// The power-grid engine's tech table, flat: the layout is documented at the shim
    /// (`psm_tech_layers` in the opendb-lib shim) and decoded by that engine alone.
    pub fn psm_tech_layers(&self) -> Result<Vec<i64>> {
        Ok(sys::psm_tech_layers(self.r())?)
    }

    /// The power-grid solve's database inputs: die and core areas and each tech layer's type,
    /// width and resistance (`psm_solve_inputs` in the opendb-lib shim), decoded by that engine.
    pub fn psm_solve_inputs(&self, net: &str) -> Result<Vec<f64>> {
        Ok(sys::psm_solve_inputs(self.r(), net)?)
    }

    /// One supply net's special wires, instance terminals and block-terminal pins, read in the
    /// database's own iteration order in one call (layout at the shim, `psm_net`).
    pub fn psm_net(&self, net: &str) -> Result<Vec<i64>> {
        Ok(sys::psm_net(self.r(), net)?)
    }

    /// Every iterm name, then every bterm name, of a net — in [`Self::psm_net`]'s order.
    pub fn psm_net_names(&self, net: &str) -> Result<Vec<String>> {
        Ok(sys::psm_net_names(self.r(), net)?)
    }

    /// A supply net's octilinear swire points and its pins' polygons with the positions of their
    /// own boxes, in [`Self::psm_net`]'s order (layout at the shim, `psm_net_45`).
    pub fn psm_net_45(&self, net: &str) -> Result<Vec<i64>> {
        Ok(sys::psm_net_45(self.r(), net)?)
    }

    /// Everything the power-grid short check walks besides the net itself — the other nets, the
    /// instances and their masters, block obstructions and fill — in the database's own order
    /// (layout at the shim, `psm_short_inputs`).
    pub fn psm_short_inputs(&self, net: &str) -> Result<Vec<i64>> {
        Ok(sys::psm_short_inputs(self.r(), net)?)
    }

    /// The names [`Self::psm_short_inputs`] indexes, in its order.
    pub fn psm_short_names(&self, net: &str) -> Result<Vec<String>> {
        Ok(sys::psm_short_names(self.r(), net)?)
    }

    /// Record the power-grid check's markers for `net` in the database and write the net's marker
    /// group as a TR report to `path` (layout at the shim, `psm_write_error_file`).
    pub fn psm_write_error_file(&self, net: &str, v: &[i64], names: &[String], path: &str) -> Result<()> {
        Ok(sys::psm_write_error_file(self.r(), net, v, names, path)?)
    }

    /// Scan replacement's instance walk over every block, in the database's order (layout at the
    /// shim, `dft_scan_replace`): `classes` maps master names to what happens to their instances.
    /// Returns the walk's events in order as `(kind, instance, master)`.
    /// The scan chains as `execute_dft_plan` records them (layout at the shim,
    /// `dft_write_scan_chains`): per chain a chain, one partition `default`, one scan list; per cell
    /// the list's `add` then its bits, enable, access pins, clock and edge; then the chain's ends.
    pub fn dft_write_scan_chains(&mut self, chains: &[DftScanChain]) -> Result<()> {
        let mut rows = Vec::new();
        for c in chains {
            rows.push(format!("chain\t{}", c.name));
            for i in &c.cells {
                let edge = if i.falling { "falling" } else { "rising" };
                rows.push(format!("cell\t{}\t{}\t{}\t{}\t{}\t{}\t{edge}", i.inst, i.bits, i.enable.fields(), i.scan_in.fields(), i.scan_out.fields(), i.clock));
            }
            rows.push(format!("ends\t{}\t{}\t{}", c.enable.fields(), c.scan_in.fields(), c.scan_out.fields()));
        }
        Ok(sys::dft_write_scan_chains(self.r(), &rows)?)
    }

    pub fn dft_scan_replace(&mut self, classes: &[(String, DftMasterClass)]) -> Result<Vec<(String, String, String)>> {
        let (mut masters, mut codes, mut to, mut maps) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (m, c) in classes {
            masters.push(m.clone());
            let (code, target, ports) = match c {
                DftMasterClass::Leave => (1, String::new(), String::new()),
                DftMasterClass::AlreadyScan => (2, String::new(), String::new()),
                DftMasterClass::Replace { to, ports } => (3, to.clone(), ports.iter().map(|(a, b)| format!("{a}\t{b}")).collect::<Vec<_>>().join("\n")),
                DftMasterClass::NoEquivalent => (4, String::new(), String::new()),
            };
            codes.push(code);
            to.push(target);
            maps.push(ports);
        }
        let events = sys::dft_scan_replace(self.r(), &masters, &codes, &to, &maps)?;
        events
            .into_iter()
            .map(|e| {
                let mut f = e.splitn(3, '\t').map(String::from);
                match (f.next(), f.next(), f.next()) {
                    (Some(k), Some(i), Some(m)) => Ok((k, i, m)),
                    _ => Err(Error::Odb(format!("dft_scan_replace: malformed event {e:?}"))),
                }
            })
            .collect()
    }

    /// The layer's LEF58 `WIDTHTABLE` rules as `(is_wrong_direction, widths)`, widths in database
    /// units, in the order the technology states them.
    ///
    /// ⚠️ **A table is a whitelist, and `WRONGDIRECTION` says WHICH shapes it whitelists** — a
    /// plain table constrains a wire running the layer's own way, a `WRONGDIRECTION` one
    /// constrains a wire running across it. The two never apply to the same shape, so a reader
    /// that treats the flag as an extra condition rather than an inversion checks the wrong
    /// shapes in both directions.
    ///
    /// ℹ️ Returned raw. Whether a given width is legal depends on the shape's direction and on
    /// the table's last entry as well as on membership, and that rule lives with its caller.
    pub fn layer_width_tables(&self, layer: &str) -> Result<Vec<(bool, Vec<i32>)>> {
        let n = sys::num_width_table_rules(self.r(), layer)?;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push((
                sys::width_table_rule_is_wrong_direction(self.r(), layer, i)?,
                sys::width_table_rule_widths(self.r(), layer, i)?,
            ));
        }
        Ok(out)
    }
    /// The minimum area a shape on this layer must have, in square database units.
    ///
    /// ⚠️ Where LEF58 `AREA` rules exist the **largest** of them governs and the layer's own
    /// `AREA` is ignored entirely rather than combined with them. A rule of 0 is skipped rather
    /// than treated as a minimum.
    ///
    /// Returns 0 where the layer sets no minimum, which is the common case.
    pub fn layer_min_area(&self, layer: &str) -> Result<i64> {
        Ok(sys::layer_min_area(self.r(), layer)?)
    }
    /// A layer's own minimum AREA (`dbTechLayer::getArea`): its AREA value, 0 when it sets none.
    ///
    /// ⚠️ **Not [`Self::layer_min_area`]**, which lets LEF58 AREA rules govern. A reader that takes
    /// the raw field — CUGR's min-length rule does — gets a different number from that one on any
    /// layer carrying LEF58 rules.
    pub fn layer_get_area(&self, layer: &str) -> Result<i64> {
        Ok(sys::layer_get_area(self.r(), layer)?)
    }
    /// A layer's V55 parallel-run spacing table exactly as its two getters return it.
    ///
    /// The two are independent calls upstream and fail independently:
    /// `getV55SpacingWidthsAndLengths` is `None` unless the layer has V55 rules, and
    /// `getV55SpacingTable` is `None` when the matrix holds no element. Rows are widths, columns
    /// lengths.
    pub fn layer_v55_spacing_table(&self, layer: &str) -> Result<V55Table> {
        let v = sys::layer_v55_spacing_table(self.r(), layer)?;
        let (nw, nl) = (v[1] as usize, v[2] as usize);
        let widths_and_lengths = (v[0] == 1).then(|| (v[3..3 + nw].to_vec(), v[3 + nw..3 + nw + nl].to_vec()));
        let t = 3 + nw + nl;
        let (rows, cols) = (v[t + 1] as usize, v[t + 2] as usize);
        let table = (v[t] == 1).then(|| v[t + 3..t + 3 + rows * cols].chunks(cols.max(1)).map(<[u32]>::to_vec).collect());
        Ok(V55Table { widths_and_lengths, table })
    }
    /// A layer's classic TWOWIDTHS spacing table, `None` unless `hasTwoWidthsSpacingRules` (rows
    /// present and a non-empty matrix). The lookup on it is [`Self::layer_find_tw_spacing`].
    pub fn layer_two_widths_spacing_table(&self, layer: &str) -> Result<Option<TwoWidthsSpacingTable>> {
        let v = sys::layer_two_widths_spacing_table(self.r(), layer)?;
        if v.first() != Some(&1) {
            return Ok(None);
        }
        let n = v[1] as usize;
        let spacing: Vec<Vec<i32>> = v[2 + 2 * n..2 + 2 * n + n * n].chunks(n.max(1)).map(<[i32]>::to_vec).collect();
        Ok(Some(TwoWidthsSpacingTable { widths: v[2..2 + n].to_vec(), prls: v[2 + n..2 + 2 * n].to_vec(), spacing }))
    }
    /// `dbNet::getFirstDriverTerm`, by name: `I:<inst>/<mterm>` for an instance terminal,
    /// `B:<bterm>` for a block terminal, empty when there is none.
    ///
    /// The rule it answers (odb's): the first instance terminal, in the net's order, that is not
    /// supply, not clocked, and is OUTPUT or INOUT; failing that the first non-supply block terminal
    /// that is INPUT or INOUT. A supply net has no driver.
    pub fn net_first_driver_term(&self, net: &str) -> Result<String> {
        Ok(sys::net_first_driver_term(self.r(), net)?)
    }
    /// Every box of a net's special wires with each via EXPANDED into its shapes
    /// (`dbSBox::getViaBoxes`), as `(layer_number, from_via, x0, y0, x1, y1)`, in `getSWires()` then
    /// `getWires()` order. A box with no tech layer reports layer number -1.
    ///
    /// ⚠️ Distinct from [`Self::net_swire_obstacles`], which skips via boxes entirely.
    pub fn net_swire_expanded_boxes(&self, net: &str) -> Result<Vec<(i64, bool, i32, i32, i32, i32)>> {
        Ok(sys::net_swire_expanded_boxes(self.r(), net)?
            .chunks(6)
            .filter(|c| c.len() == 6)
            .map(|c| (c[0], c[1] != 0, c[2] as i32, c[3] as i32, c[4] as i32, c[5] as i32))
            .collect())
    }
    /// Every box of a named tech via as `(layer_number, x0, y0, x1, y1)`.
    ///
    /// A tech via is fixed geometry declared by the technology — cut boxes on its cut layer and
    /// metal boxes on its two routing layers. Empty when no via of that name exists.
    pub fn tech_via_boxes(&self, via: &str) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::tech_via_boxes(self.r(), via)?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0] as i64, c[1], c[2], c[3], c[4]))
            .collect())
    }
    /// Every box of one block pin as `(layer_number, x0, y0, x1, y1)`.
    ///
    /// ⚠️ Distinct from the pin's bounding box, which carries no layer: a pin may have boxes on
    /// several layers, and an obstruction belongs to the layer its box is on.
    pub fn bpin_layer_boxes(&self, bterm: &str, pin: usize) -> Result<Vec<(i64, i32, i32, i32, i32)>> {
        Ok(sys::bpin_layer_boxes(self.r(), bterm, pin)?
            .chunks(5)
            .filter(|c| c.len() == 5)
            .map(|c| (c[0] as i64, c[1], c[2], c[3], c[4]))
            .collect())
    }
    /// The DEF `MASK` of each box [`Self::bpin_layer_boxes`] returns, box for box (0 none).
    pub fn bpin_layer_box_masks(&self, bterm: &str, pin: usize) -> Result<Vec<u8>> {
        Ok(sys::bpin_layer_box_masks(self.r(), bterm, pin)?.into_iter().map(|m| m as u8).collect())
    }
    /// Every boundary rectangle of a named region.
    ///
    /// 🔑 **A region may be more than one rectangle.** DEF allows a non-rectangular region,
    /// expressed as several boxes, so this returns all of them — taking only the first silently
    /// shrinks the domain a grid is built for.
    ///
    /// ⚠️ `num_region_get_boundaries` on the generated bridge gives the COUNT and nothing else;
    /// this is the geometry.
    pub fn region_boundaries(&self, region: &str) -> Result<Vec<(i32, i32, i32, i32)>> {
        Ok(sys::region_boundaries(self.r(), region)?
            .chunks(4)
            .filter(|c| c.len() == 4)
            .map(|c| (c[0], c[1], c[2], c[3]))
            .collect())
    }
    /// One net's existing **special**-wire shapes as
    /// `(layer number, x0, y0, x1, y1, wire shape type, octilinear)`.
    ///
    /// The type is the DEF wire shape: `0` NONE, `1` RING, `2` PADRING, `3` BLOCKRING, `4` STRIPE,
    /// `5` FOLLOWPIN, `6` IOWIRE, `7` COREWIRE, `8` BLOCKWIRE, `9` BLOCKAGEWIRE, `10` FILLWIRE,
    /// `11` DRCFILL. It decides what a shape may be connected to, so it cannot be discarded: a
    /// stripe and a ring are landing targets where a follow pin is not.
    ///
    /// Via boxes are decomposed onto the layers their metal occupies, at the via's own placement.
    ///
    /// ⚠️ **An octilinear box's corners are its bounding box, not its metal** — the shape is a
    /// 45-degree segment somewhere inside. Treat it as occupied space and never as a target.
    ///
    /// ⚠️ Distinct from [`Self::swire_boxes`], which flattens every net together and carries
    /// neither the net nor the type. That answers *is this occupied*; this one also answers
    /// *whose is it, and of what kind*.
    pub fn net_swire_shapes(&self, net: &str) -> Result<Vec<(i64, i32, i32, i32, i32, i32, bool)>> {
        Ok(sys::net_swire_shapes(self.r(), net)?
            .chunks(7)
            .filter(|c| c.len() == 7)
            .map(|c| {
                (
                    c[0],
                    c[1] as i32,
                    c[2] as i32,
                    c[3] as i32,
                    c[4] as i32,
                    c[5] as i32,
                    c[6] != 0,
                )
            })
            .collect())
    }
    /// Every **special**-wire box of one net as
    /// `(layer number, swire is FIXED, box is OCTILINEAR, x0, y0, x1, y1, width)`.
    ///
    /// 🔑 **The discriminator is the SWIRE's wire type, not the box's shape type.**
    /// `RDLRouter::populateObstructions` inserts every swire box on the routing layer as an
    /// obstruction and skips only `swire->getWireType() != dbWireType::FIXED` on the nets it is
    /// routing now — because those are the wires it is about to destroy and rebuild. A FIXED swire
    /// on a net being routed therefore still blocks that net's own router.
    ///
    /// ⚠️ [`Self::net_swire_shapes`] cannot answer this: it reports each box's
    /// `getWireShapeType()` (IOWIRE, STRIPE, …), a different field, and it flattens an octagon to
    /// its bounding rectangle. Here an OCTILINEAR box gives the octagon's **centre-low and
    /// centre-high points and its width**, so the true shape can be rebuilt; a rectangle gives its
    /// box and a width of 0.
    #[allow(clippy::type_complexity)]
    pub fn net_swire_obstacles(
        &self,
        net: &str,
    ) -> Result<Vec<(i64, bool, bool, i32, i32, i32, i32, i32)>> {
        Ok(sys::net_swire_obstacles(self.r(), net)?
            .chunks(8)
            .filter(|c| c.len() == 8)
            .map(|c| {
                (c[0], c[1] != 0, c[2] != 0, c[3] as i32, c[4] as i32,
                 c[5] as i32, c[6] as i32, c[7] as i32)
            })
            .collect())
    }
    /// A tech via's bottom (`"bottom"`) or top (`"top"`) routing layer name.
    pub fn tech_via_layer(&self, via: &str, which: &str) -> Result<String> {
        Ok(sys::tech_via_layer(self.r(), via, which)?)
    }
    /// Every LEF58 `ARRAYSPACING` rule this cut layer states, as
    /// `(cut class, parallel overlap, long array, array width, cut spacing, (cuts, spacing) pairs)`.
    ///
    /// A rule says that once a via holds enough cuts in a row they must be grouped: `cuts` per
    /// group at the ordinary pitch, with `spacing` between groups.
    ///
    /// ⚠️ **An empty cut class means EVERY class, not none** — `ViaGenerator::isCutClass` returns
    /// true whenever either side is null.
    ///
    /// ⚠️ **A zero `array_width` means the rule states no width limit**, and a zero `cut_spacing`
    /// means it states none and the via keeps the pitch it already had. Neither is a limit of
    /// nothing: the reference skips a rule only on `getArrayWidth() != 0 && getArrayWidth() > width`.
    #[allow(clippy::type_complexity)]
    pub fn layer_array_spacing_rules(
        &self,
        layer: &str,
    ) -> Result<Vec<(String, bool, bool, i32, i32, Vec<(i32, i32)>)>> {
        let n = sys::num_array_spacing_rules(self.r(), layer)?;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push((
                sys::array_spacing_rule_cut_class(self.r(), layer, i)?,
                sys::array_spacing_rule_is_parallel_overlap(self.r(), layer, i)?,
                sys::array_spacing_rule_is_long_array(self.r(), layer, i)?,
                sys::array_spacing_rule_array_width(self.r(), layer, i)?,
                sys::array_spacing_rule_cut_spacing(self.r(), layer, i)?,
                sys::array_spacing_rule_cuts_spacing(self.r(), layer, i)?
                    .chunks(2)
                    .filter(|c| c.len() == 2)
                    .map(|c| (c[0], c[1]))
                    .collect(),
            ));
        }
        Ok(out)
    }
    /// A cut layer's LEF 5.4 adjacent-cut spacing rules, as `(cuts, spacing, except_same_pgnet)`.
    ///
    /// 🔑 **`SPACING <s> ADJACENTCUTS <n> WITHIN <w>` widens a via array once enough of its cuts
    /// are adjacent** — the cut layer's plain `SPACING` no longer applies. A rule stating no
    /// adjacent-cut clause comes back with zero cuts and is not a rule of this kind.
    ///
    /// ⚠️ `WITHIN` is not returned because the generator never consults it: it decides adjacency
    /// from the array's own shape, not from a distance.
    /// Whether the net has a routed-wire object (`dbNet::getWire() != nullptr`).
    pub fn net_has_wire(&self, net: &str) -> bool {
        sys::net_has_wire(self.r(), net)
    }

    /// Whether a tech via carries the string property `name` (e.g. `OR_DEFAULT`, which is NOT
    /// the via's `DEFAULT` flag).
    pub fn techvia_has_string_property(&self, via: &str, name: &str) -> bool {
        sys::techvia_has_string_property(self.r(), via, name)
    }

    /// A layer's LEF 5.4 spacing rules, in the technology's order: each rule's spacing, and the
    /// `(min, max)` width range it is limited to where it has one.
    pub fn layer_v54_spacing_rules(&self, layer: &str) -> Result<Vec<(u32, Option<(u32, u32)>)>> {
        let n = sys::num_v54_spacing_rules(self.r(), layer)?;
        Ok((0..n)
            .map(|i| {
                let range = sys::v54_spacing_rule_range(self.r(), layer, i);
                (sys::v54_spacing_rule_spacing(self.r(), layer, i), (range.len() == 2).then(|| (range[0], range[1])))
            })
            .collect())
    }

    /// A layer's LEF 5.4 END-OF-LINE spacing rules, in the technology's order: `(spacing, eol
    /// width, within, parallel edge)`, the parallel edge as `(space, within, two edges)`.
    #[allow(clippy::type_complexity)]
    pub fn layer_v54_eol_rules(&self, layer: &str) -> Result<Vec<(u32, i32, i32, Option<(i32, i32, bool)>)>> {
        let n = sys::num_v54_spacing_rules(self.r(), layer)?;
        let mut out = Vec::new();
        for i in 0..n {
            let e = sys::v54_spacing_rule_eol(self.r(), layer, i)?;
            if e.len() != 6 {
                continue;
            }
            let par = (e[2] != 0).then_some((e[3], e[4], e[5] != 0));
            out.push((sys::v54_spacing_rule_spacing(self.r(), layer, i), e[0], e[1], par));
        }
        Ok(out)
    }

    /// `Network::visitConnectedPins(pin)` from an instance pin, as the database network answers
    /// it: the pin's MODULE net, when it has one, walked through the hierarchy (its instance pins,
    /// ports and hierarchical pins, then down each hierarchical pin into the child module's net,
    /// then up each module port), else its flat net's instance pins then ports. Each pin is
    /// tagged `I:inst/pin`, `B:port` or `M:modinst/pin`, in visit order.
    pub fn visit_connected_pins(&self, inst: &str, pin: &str) -> Result<Vec<String>> {
        Ok(sys::visit_connected_pins(self.r(), inst, pin)?)
    }

    pub fn layer_v54_adjacent_cut_rules(&self, layer: &str) -> Result<Vec<(u32, i32, bool)>> {
        let n = sys::num_v54_spacing_rules(self.r(), layer)?;
        let mut out = Vec::new();
        for i in 0..n {
            let cuts = sys::v54_spacing_rule_adjacent_cuts(self.r(), layer, i)?;
            if cuts == 0 {
                continue;
            }
            out.push((
                cuts,
                sys::v54_spacing_rule_adjacent_spacing(self.r(), layer, i)?,
                sys::v54_spacing_rule_adjacent_except_same_pgnet(self.r(), layer, i)?,
            ));
        }
        Ok(out)
    }
    /// How many LEF58 cut spacing tables this cut layer states.
    ///
    /// ⚠️ Where a cut layer states no `SPACING` of its own — every ASAP7 cut layer — this table is
    /// the only place a cut pitch comes from, so an empty answer is not the same as "no spacing".
    pub fn num_cut_spacing_table_rules(&self, layer: &str) -> Result<usize> {
        Ok(sys::num_cut_spacing_table_rules(self.r(), layer)?)
    }
    /// The largest spacing this rule states for a cut class against itself, `MIN` strategy.
    ///
    /// Used for a **square** cut, where the side/end distinction cannot be drawn.
    pub fn cut_spacing_table_max_spacing(&self, layer: &str, idx: usize, cls: &str) -> Result<i32> {
        Ok(sys::cut_spacing_table_max_spacing(self.r(), layer, idx, cls)?)
    }
    /// The spacing for a cut class against itself, each side flagged as a SIDE or an END.
    ///
    /// ⚠️ **The flags are crossed against the axis being asked about.** The x pitch is asked with
    /// the *y* side flag, because a cut's `dx` is its side when `dx > dy`.
    pub fn cut_spacing_table_spacing(
        &self,
        layer: &str,
        idx: usize,
        cls: &str,
        side1: bool,
        side2: bool,
    ) -> Result<i32> {
        Ok(sys::cut_spacing_table_spacing(self.r(), layer, idx, cls, side1, side2)?)
    }
    /// Whether this rule measures centre-to-edge, in which case its value is already a spacing.
    pub fn cut_spacing_table_is_center_and_edge(
        &self,
        layer: &str,
        idx: usize,
        cls: &str,
    ) -> Result<bool> {
        Ok(sys::cut_spacing_table_is_center_and_edge(self.r(), layer, idx, cls)?)
    }
    /// Whether this rule measures centre-to-centre, in which case a cut must be subtracted.
    pub fn cut_spacing_table_is_center_to_center(
        &self,
        layer: &str,
        idx: usize,
        cls: &str,
    ) -> Result<bool> {
        Ok(sys::cut_spacing_table_is_center_to_center(self.r(), layer, idx, cls)?)
    }
    /// A special-wire box carrying an explicit **shape annotation** — `"FOLLOWPIN"`, `"STRIPE"`,
    /// `"RING"`, and so on.
    ///
    /// ⚠️ [`Self::add_swire_box`] writes `IOWIRE`, which is what a wire with no particular role is.
    /// Every wire in a power grid has one, and a DEF comparison sees the difference: identical
    /// geometry under the wrong annotation matches nothing.
    pub fn add_swire_box_shaped(
        &mut self,
        net: &str,
        layer: &str,
        rect: (i32, i32, i32, i32),
        fixed: bool,
        shape: &str,
    ) -> Result<()> {
        Ok(sys::swire_add_box_shaped(
            self.r(), net, fixed, layer, rect.0, rect.1, rect.2, rect.3, shape,
        )?)
    }
    /// A **diagonal** (octilinear) special wire — a 45-degree route segment.
    ///
    /// ⛔ **Endpoints and a width, not a rectangle.** `rect` here is the segment's two ends, and
    /// `width` is carried separately; the reference's `dbSBox::create` takes a different overload
    /// for this and deliberately discards the bounding box it computes for axis-aligned wires.
    /// Passing a bbox to [`add_swire_box`](Self::add_swire_box) instead puts a rectangle where a
    /// 45 belongs.
    ///
    /// ⚠️ Without this a caller has no way to express a diagonal at all, and skipping the piece
    /// leaves the straight wires either side of it not meeting — a **disconnected** net rather
    /// than a slightly shorter one.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn add_swire_octilinear(
        &mut self,
        net: &str,
        layer: &str,
        from: (i32, i32),
        to: (i32, i32),
        width: i32,
        fixed: bool,
        shape: &str,
    ) -> Result<()> {
        Ok(sys::swire_add_box_octilinear(
            self.r(), net, fixed, layer, from.0, from.1, to.0, to.1, width, shape,
        )?)
    }
    /// Remove a net's **routed** special wires, keeping any marked fixed.
    /// ⛔ **NOT TRANSACTIONAL** — geometry is not journaled; see [`eco_try`](Self::eco_try).
    pub fn clear_routed_swires(&mut self, net: &str) -> Result<usize> {
        Ok(sys::swire_clear_routed(self.r(), net)?)
    }
    /// The database's own identifier for a terminal.
    ///
    /// ⚠️ It reflects **creation order**, so it cannot be reconstructed from geometry or names.
    /// Reference tools use it to settle ordering ties, where any other tie-break gives a different
    /// — and equally self-consistent — answer.
    pub fn iterm_id(&self, inst: &str, pin: &str) -> Result<u32> {
        Ok(sys::iterm_get_id(self.r(), inst, pin)?)
    }
    /// A block terminal's database id — with [`iterm_id`](Self::iterm_id), what the timer orders
    /// pins by (`PinIdLess`: an instance terminal's id doubled, a block terminal's doubled plus one).
    pub fn bterm_id(&self, bterm: &str) -> Result<u32> {
        Ok(sys::bterm_get_id(self.r(), bterm)?)
    }
    /// Every net's database id, in the block's net order (aligned with `block_get_nets`): the
    /// identity a rename keeps (the observer log's net events carry it).
    pub fn net_ids(&self) -> Vec<u32> {
        sys::block_net_ids(self.r())
    }
    /// The database's own identifier for an instance. Maps keyed by instance iterate in this order.
    pub fn inst_id(&self, inst: &str) -> Result<u32> {
        Ok(sys::inst_get_id(self.r(), inst)?)
    }
    /// The database's own identifier for a net (kept across a rename); an error when there is no
    /// net of that name. The block iterates its nets in this order.
    pub fn net_id(&self, net: &str) -> Result<u32> {
        Ok(sys::net_get_id(self.r(), net)?)
    }
    /// Per instance pin of `net`, aligned with [`Db::net_iterms`]: its id, where it sits
    /// ([`Db::iterm_avg_xy`], else its instance's origin) and whether its instance is placed.
    /// ⭐ One lookup by name for the net; those three by pin cost two each.
    pub fn net_iterm_places(&self, net: &str) -> Vec<ITermPlace> {
        sys::net_iterm_places(self.r(), net)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| ITermPlace { id: c[0] as u32, x: c[1] as i32, y: c[2] as i32, placed: c[3] != 0 })
            .collect()
    }
    /// For each of `insts`, in order: its do-not-touch and fixed flags and its terminals' ids in
    /// its master's pin order (the order [`Db::master_get_m_terms`] lists them in), or `None` when
    /// there is no such instance.
    /// ⭐ One lookup by name per instance; [`Db::iterm_id`] costs two per terminal.
    pub fn insts_terminals(&self, insts: &[String]) -> Vec<Option<InstTerminals>> {
        let raw = sys::insts_iterm_ids(self.r(), insts);
        let mut out = Vec::with_capacity(insts.len());
        let mut k = 0;
        while k + 1 < raw.len() {
            let (flags, n) = (raw[k], raw[k + 1] as usize);
            let ids = raw[k + 2..k + 2 + n].to_vec();
            k += 2 + n;
            out.push((flags & 4 == 0).then_some(InstTerminals { dont_touch: flags & 1 != 0, fixed: flags & 2 != 0, ids }));
        }
        out
    }
    /// `dbNet::insertBufferBeforeLoads` — odb's OWN buffer insertion, not a re-implementation: a
    /// buffer of `master` before `loads` (instance pins as `(inst, pin)`, then ports), named by
    /// odb's block-wide uniquifier from `buf_base` and `net_base` (`None`: odb's default `net`), at
    /// `loc` when given. With `net` `None`, the net of the FIRST load in odb's object-id order, as
    /// the resizer asks. `uniquify`: `ALWAYS` (the default), `ALWAYS_WITH_UNDERSCORE`, `IF_NEEDED`,
    /// `IF_NEEDED_WITH_UNDERSCORE`. Returns the new instance's name.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_buffer_before_loads(
        &mut self,
        net: Option<&str>,
        iterms: &[(String, String)],
        bterms: &[String],
        master: &str,
        loc: Option<(i32, i32)>,
        buf_base: &str,
        net_base: Option<&str>,
        uniquify: &str,
        loads_on_diff_nets: bool,
    ) -> Result<String> {
        let insts: Vec<String> = iterms.iter().map(|(i, _)| i.clone()).collect();
        let pins: Vec<String> = iterms.iter().map(|(_, p)| p.clone()).collect();
        let (has_loc, (x, y)) = match loc {
            Some(p) => (true, p),
            None => (false, (0, 0)),
        };
        Ok(sys::insert_buffer_before_loads(self.r(), net.unwrap_or(""), &insts, &pins, bterms, master, has_loc, x, y, buf_base, net_base.unwrap_or(""), uniquify, loads_on_diff_nets)?)
    }

    /// `dbNet::insertBufferAfterDriver` — odb's OWN insertion: a buffer of `master` after the
    /// driver `term` (an instance pin `Some(inst), pin`, or the port `None, pin`). Which side keeps
    /// the original net is odb's rule, not the caller's: an instance-pin driver moves to the NEW
    /// net and the loads keep the old one; a port keeps its net and the loads move. Placed at
    /// `loc`, or (None) where odb puts it — at the driver. Named as [`insert_buffer_before_loads`](Self::insert_buffer_before_loads)
    /// names it (`net_base` `None`: odb's default `net`). Returns the new instance's name.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn insert_buffer_after_driver(
        &mut self,
        term: (Option<&str>, &str),
        master: &str,
        loc: Option<(i32, i32)>,
        buf_base: &str,
        net_base: Option<&str>,
        uniquify: &str,
    ) -> Result<String> {
        let (has_loc, (x, y)) = loc.map_or((false, (0, 0)), |p| (true, p));
        Ok(sys::insert_buffer_after_driver(self.r(), term.0.unwrap_or(""), term.1, master, has_loc, x, y, buf_base, net_base.unwrap_or(""), uniquify)?)
    }
    /// `dbNet::insertBufferBeforeLoad` — odb's OWN insertion: a buffer of `master` before the one
    /// load `term` (as for [`insert_buffer_after_driver`](Self::insert_buffer_after_driver)): the
    /// buffer's input stays on the net, its output takes the load onto a new one — or, for a port
    /// load, the port keeps its net and the driver side moves. Placed at `loc` or (None) at the
    /// load. Returns the new instance's name.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn insert_buffer_before_load(
        &mut self,
        term: (Option<&str>, &str),
        master: &str,
        loc: Option<(i32, i32)>,
        buf_base: &str,
        net_base: Option<&str>,
        uniquify: &str,
    ) -> Result<String> {
        let (has_loc, (x, y)) = loc.map_or((false, (0, 0)), |p| (true, p));
        Ok(sys::insert_buffer_before_load(self.r(), term.0.unwrap_or(""), term.1, master, has_loc, x, y, buf_base, net_base.unwrap_or(""), uniquify)?)
    }

    /// Create a block terminal on a net.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn create_bterm(&mut self, net: &str, name: &str) -> Result<()> {
        Ok(sys::bterm_create(self.r(), net, name)?)
    }
    /// Add a pin shape to a block terminal, returning the new pin's index.
    ///
    /// ⚠️ The pin and its box are made in one call because a `dbBPin` has no name — there is no
    /// way to address the pin in between. The index returned is what the `bpin_*` accessors take.
    pub fn create_bterm_pin(
        &mut self,
        bterm: &str,
        layer: &str,
        rect: (i32, i32, i32, i32),
    ) -> Result<usize> {
        Ok(sys::bterm_create_pin(self.r(), bterm, layer, rect.0, rect.1, rect.2, rect.3)?)
    }
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn destroy_inst(&mut self, inst: &str) -> Result<()> {
        Ok(sys::destroy_inst(self.r(), inst)?)
    }
    /// The database half of removing buffer `inst` (input pin `in_pin`, output pin `out_pin`):
    /// both pins disconnected, one net merged into the other by odb's own `dbNet::mergeNet` (the
    /// terminals keep odb's reconnection order), the instance destroyed, the survivor renamed to
    /// the shallower name when it is the deeper one. The input net survives unless only the output
    /// net has a port. Returns the survivor's name, empty when the output had no net.
    ///
    /// ⚠️ The legality checks (`canRemoveBuffer`) are the caller's: this one edits.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn remove_buffer(&mut self, inst: &str, in_pin: &str, out_pin: &str) -> Result<String> {
        Ok(sys::remove_buffer(self.r(), inst, in_pin, out_pin)?)
    }
    /// The reference's `eliminate_dead_logic` (`Resizer::eliminateDeadLogic(true)`) on a flat block:
    /// every leaf that drives nothing reaching a top port, a non-CORE master, or a dont-touch object
    /// is destroyed, then every net left with no terminal (not special, not dont-touch). Returns
    /// (instances removed, nets removed). Errors on a hierarchical block (not modelled).
    pub fn eliminate_dead_logic(&mut self) -> Result<(usize, usize)> {
        let r = sys::eliminate_dead_logic(self.r(), true)?;
        Ok((r[0] as usize, r[1] as usize))
    }
    /// The database half of `Resizer::swapPins`: `inst`'s pins `pin1` and `pin2` trade nets (pin1
    /// moved first, each to the other's flat net then module net). `false` (nothing done) when
    /// either has no net.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn swap_pins(&mut self, inst: &str, pin1: &str, pin2: &str) -> Result<bool> {
        Ok(sys::swap_pins(self.r(), inst, pin1, pin2)?)
    }
    /// Start recording the block's edit callbacks — what a timer and a parasitics estimator
    /// listening to the block are told, in the order the database raises them (connect AFTER the
    /// connection, disconnect BEFORE it, a master swap before and after, …). One line each:
    /// `inst_create|I|master`, `inst_destroy|I`, `swap_before|I|from|to|terms`,
    /// `swap_after|I|terms`, `net_create|N`, `net_destroy|N|pins`, `net_merge|N|removed`,
    /// `iterm_connect|I/P|N|pins`,
    /// `iterm_disconnect|I/P|N|pins`, `iterm_destroy|I/P|N`, `bterm_create|B`, `bterm_destroy|B`,
    /// `bterm_connect|B|N|pins`, `bterm_disconnect|B|N|pins` — `pins`: the net's terminals at
    /// that moment (`I/P`, then ports), comma-separated; on a connect or disconnect of a terminal
    /// that cannot drive (a load), the net's `drivers` only (a load's wires come from them; the
    /// whole net per load made a fanout repair O(fanout²)); `terms`: the instance's terminals
    /// `T=net=drivers`, `;`-separated, `drivers` the net's terminals that can drive it (an
    /// instance pin the LEF does not call INPUT, a port it does not call OUTPUT — a swap's
    /// readers need a term net's drivers only; the whole net cost a resize on a clock net every
    /// pin of it), none for a supply terminal (`USE POWER` / `GROUND`: no timing port).
    /// Restarting clears the log.
    pub fn edit_log_start(&self) -> Result<()> {
        Ok(sys::edit_log_start(self.r())?)
    }
    /// The edit callbacks recorded since the last take; recording continues.
    pub fn edit_log_take(&self) -> Vec<String> {
        sys::edit_log_take(self.r())
    }
    /// A second recorder of the same callbacks, independent of the edit log: what a placer
    /// listening to the block sees while another tool edits it, starting and restarting its own
    /// edit log. The same format, each net event with the net's id after it (`net_create|N|id`,
    /// `net_destroy|N|pins|id`; see [`Db::net_id`]) — a rename raises no callback, the id survives
    /// it. Restarting it clears it.
    pub fn observer_log_start(&self) -> Result<()> {
        Ok(sys::observer_log_start(self.r())?)
    }
    /// The observer's callbacks since the last take; recording continues.
    pub fn observer_log_take(&self) -> Vec<String> {
        sys::observer_log_take(self.r())
    }
    /// `dbBlock::makeNewInstName(nullptr, base, uniquify)`: the next instance name odb would give
    /// (advancing its counter). `uniquify`: ALWAYS, IF_NEEDED, … as for buffer insertion.
    pub fn make_new_inst_name(&mut self, base: &str, uniquify: &str) -> Result<String> {
        Ok(sys::make_new_inst_name(self.r(), base, uniquify)?)
    }
    /// `dbBlock::makeNewNetName(nullptr, base, uniquify)`.
    pub fn make_new_net_name(&mut self, base: &str, uniquify: &str) -> Result<String> {
        Ok(sys::make_new_net_name(self.r(), base, uniquify)?)
    }
    /// `dbBlock::makeNewInstName` scoped to `owner`'s module: in a hierarchical database, the
    /// module `owner` belongs to (its `dbModInst`), else the top.
    pub fn make_new_inst_name_beside(&mut self, owner: &str, base: &str, uniquify: &str) -> Result<String> {
        Ok(sys::make_new_inst_name_beside(self.r(), owner, base, uniquify)?)
    }
    /// `dbBlock::makeNewNetName` scoped to `owner`'s module (see
    /// [`make_new_inst_name_beside`](Self::make_new_inst_name_beside)).
    pub fn make_new_net_name_beside(&mut self, owner: &str, base: &str, uniquify: &str) -> Result<String> {
        Ok(sys::make_new_net_name_beside(self.r(), owner, base, uniquify)?)
    }
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try). An instance created in
    /// `owner`'s module (`dbInst::create(.., parent module)`), at the top when that is the top.
    pub fn create_inst_beside(&mut self, master: &str, name: &str, owner: &str) -> Result<()> {
        Ok(sys::create_inst_beside(self.r(), master, name, owner)?)
    }
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try). `inst/pin` joined to the
    /// hierarchical net (`dbModNet`) of `from_inst/from_pin`; `false` when that has none.
    pub fn connect_mod_net_of(&mut self, inst: &str, pin: &str, from_inst: &str, from_pin: &str) -> Result<bool> {
        Ok(sys::connect_mod_net_of(self.r(), inst, pin, from_inst, from_pin)?)
    }
    /// The netlist half of the resizer's BufferToInvertersMove: buffer `inst` (pins `in_pin`,
    /// `out_pin`) disconnected and DESTROYED, then two `inv_master` instances `<name>_inv1`,
    /// `<name>_inv2` and a mid net `<name>_mid_net` made in its module (IF_NEEDED names; the mid net
    /// takes the input net's signal type), chained input → inv1 → mid → inv2 → output, the module
    /// nets re-attached to inv1's input and inv2's output. `<name>` is the buffer's name inside its
    /// module.
    ///
    /// 🔑 Destroy-then-create is the reference's order and is observable: inv1 reuses the buffer's
    /// odb slot (its id). `Ok(None)` — nothing changed — when either pin has no flat net.
    /// Placement is the caller's.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn buffer_to_inverters(&mut self, inst: &str, in_pin: &str, out_pin: &str, inv_master: &str, inv_in: &str, inv_out: &str) -> Result<Option<(String, String, String)>> {
        let v = sys::buffer_to_inverters(self.r(), inst, in_pin, out_pin, inv_master, inv_in, inv_out)?;
        Ok(match <[String; 3]>::try_from(v) {
            Ok([a, b, c]) => Some((a, b, c)),
            Err(_) => None,
        })
    }
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try). `dbModNet::destroy` of
    /// the hierarchical net on `inst/pin` (on port `pin` when `inst` is empty); `false` when it has
    /// none.
    pub fn destroy_pin_mod_net(&mut self, inst: &str, pin: &str) -> Result<bool> {
        Ok(sys::destroy_pin_mod_net(self.r(), inst, pin)?)
    }
    /// Whether two instances belong to the same module (always, in a flat database).
    pub fn same_owning_module(&self, a: &str, b: &str) -> Result<bool> {
        Ok(sys::same_owning_module(self.r(), a, b)?)
    }
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try). The driver
    /// `src_inst/src_pin` connected to the load `dst_inst/dst_pin` through the module hierarchy:
    /// the flat connection, then module ports and nets up to the lowest module both share (an
    /// existing way into the load's module reused), the pins re-associated, the flat net renamed
    /// after its highest modnet, unused module ports removed. `connection` names what is made.
    pub fn hierarchical_connect(&mut self, src_inst: &str, src_pin: &str, dst_inst: &str, dst_pin: &str, connection: &str) -> Result<()> {
        Ok(sys::hierarchical_connect(self.r(), src_inst, src_pin, dst_inst, dst_pin, connection)?)
    }
    /// The flat and the module views as lines in odb's orders — for comparing two databases.
    pub fn dump_hierarchy(&self) -> Result<Vec<String>> {
        Ok(sys::dump_hierarchy(self.r())?)
    }
    /// `dbModule::create(block, name)`; an error when the name is taken.
    pub fn module_create(&mut self, name: &str) -> Result<()> {
        Ok(sys::module_create(self.r(), name)?)
    }
    /// `dbModInst::create(parent, module, name)`; `""` is the top module.
    pub fn mod_inst_create(&mut self, parent: &str, module: &str, name: &str) -> Result<()> {
        Ok(sys::mod_inst_create(self.r(), parent, module, name)?)
    }
    /// `dbInst::create(block, master, name, false, module)`; `""` is the top module.
    pub fn create_inst_in_module(&mut self, master: &str, name: &str, module: &str) -> Result<()> {
        Ok(sys::create_inst_in_module(self.r(), master, name, module)?)
    }
    /// A module's child and instance lists put back in creation order when odb holds them
    /// reversed (the end of `Verilog2db::makeChildInsts`).
    pub fn module_unreverse_lists(&mut self, module: &str) -> Result<()> {
        Ok(sys::module_unreverse_lists(self.r(), module)?)
    }
    /// `dbStringProperty::create` on a `"block"`, `"inst"` or `"module"` owner;
    /// an error when the owner already has it.
    pub fn create_string_property(&mut self, kind: &str, owner: &str, name: &str, value: &str) -> Result<()> {
        Ok(sys::create_string_property(self.r(), kind, owner, name, value)?)
    }
    /// `dbStringProperty::create` on the module instance `name` of module `parent` (`""` = top).
    pub fn create_mod_inst_string_property(&mut self, parent: &str, name: &str, key: &str, value: &str) -> Result<()> {
        Ok(sys::create_mod_inst_string_property(self.r(), parent, name, key, value)?)
    }
    /// `dbIntProperty::create`, owners as [`create_string_property`](Self::create_string_property).
    pub fn create_int_property(&mut self, kind: &str, owner: &str, name: &str, value: i32) -> Result<()> {
        Ok(sys::create_int_property(self.r(), kind, owner, name, value)?)
    }
    /// The module view and the properties as lines (modules, module instances, block and
    /// instance properties, child blocks; with `ports`, module ports and module-instance pins;
    /// with `nets`, module nets and their members) —
    /// the hierarchical-import gate's dump format.
    pub fn dump_modules(&self, ports: bool, nets: bool) -> Result<Vec<String>> {
        Ok(sys::dump_modules(self.r(), ports, nets)?)
    }
    /// `module->getModNet(name)`, else `dbModNet::create(module, name)`; `true` when made.
    pub fn mod_net_find_or_create(&mut self, module: &str, name: &str) -> Result<bool> {
        Ok(sys::mod_net_find_or_create(self.r(), module, name)?)
    }
    /// `<terminal>->connect(modnet)` for module net `net` of `module` (`""` = top): `kind`
    /// `"iterm"` (`a` instance, `b` pin), `"bterm"` (`a` port), `"moditerm"` (`a` module instance
    /// of `module`, `b` its pin) or `"modbterm"` (`a` port of `module`).
    pub fn mod_net_connect(&mut self, module: &str, net: &str, kind: &str, a: &str, b: &str) -> Result<()> {
        Ok(sys::mod_net_connect(self.r(), module, net, kind, a, b)?)
    }
    /// `dbModBTerm::create(module, name)`, then `setIoType(io)` (`"INPUT"`, `"OUTPUT"`, `"INOUT"`).
    pub fn mod_bterm_create(&mut self, module: &str, name: &str, io: &str) -> Result<()> {
        Ok(sys::mod_bterm_create(self.r(), module, name, io)?)
    }
    /// `dbBusPort::create(module, root, from, to)`, then `root->setBusPort`.
    pub fn bus_port_create(&mut self, module: &str, root: &str, from: i32, to: i32) -> Result<()> {
        Ok(sys::bus_port_create(self.r(), module, root, from, to)?)
    }
    /// The bus port of `root`: `setMembers(member)`, or `setLast(member)` when `last`.
    pub fn bus_port_set_member(&mut self, module: &str, root: &str, member: &str, last: bool) -> Result<()> {
        Ok(sys::bus_port_set_member(self.r(), module, root, member, last)?)
    }
    /// `module->getModBTerms().reverse()`.
    pub fn module_reverse_mod_bterms(&mut self, module: &str) -> Result<()> {
        Ok(sys::module_reverse_mod_bterms(self.r(), module)?)
    }
    /// `dbModITerm::create(modinst, name, its master's port name)`; the module instance is
    /// `modinst` of module `parent` (`""` = top).
    pub fn mod_iterm_create(&mut self, parent: &str, modinst: &str, name: &str) -> Result<()> {
        Ok(sys::mod_iterm_create(self.r(), parent, modinst, name)?)
    }
    /// `dbNet::canMergeNet`: neither net is dont_touch, nor any instance on `removed`.
    pub fn net_can_merge(&self, survivor: &str, removed: &str) -> Result<bool> {
        Ok(sys::net_can_merge(self.r(), survivor, removed)?)
    }
    /// The `i`th row's `(bbox, site, orientation)`, addressed by INDEX.
    ///
    /// ⚠️ **Use this, not the by-name `row_get_*` accessors, to walk rows.** Row names are **not
    /// unique** — one upstream test case has 699 rows over 692 names — and the by-name accessors
    /// return the first match, so a walk by name silently reads one row's geometry for another
    /// and loses the rest.
    pub fn nth_row(&self, i: usize) -> Result<Option<(Vec<i32>, String, String)>> {
        let bbox = sys::nth_row_bbox(self.r(), i)?;
        if bbox.len() != 4 {
            return Ok(None);
        }
        Ok(Some((bbox, sys::nth_row_site(self.r(), i)?, sys::nth_row_orient(self.r(), i)?)))
    }
    /// Remove a block terminal outright.
    ///
    /// 🔑 **Only a terminal this run created and then left empty should go.** One the design
    /// arrived with is not a generator's to remove, empty or not.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn bterm_destroy(&mut self, bterm: &str) -> Result<()> {
        Ok(sys::bterm_destroy(self.r(), bterm)?)
    }
    /// Remove a terminal's generator-owned pin geometry, keeping anything placed FIXED.
    ///
    /// ⚠️ **FIXED is the exemption and it is the whole rule.** A generator republishing a supply
    /// terminal owns what it produced last time and must leave alone what a person placed.
    /// Returns how many pins were removed.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn bterm_clear_unfixed_bpins(&mut self, bterm: &str) -> Result<usize> {
        Ok(sys::bterm_clear_unfixed_bpins(self.r(), bterm)?)
    }
    /// Add one rectangle to a terminal's pin geometry; `false` if it was already there.
    ///
    /// 🔑 **Every rectangle goes on ONE pin object, not one pin per rectangle.** A `dbBPin` is a
    /// DEF `PORT`, so a terminal built pin-per-rectangle writes several PORT blocks with separate
    /// placements where one PORT carrying several LAYER lines is meant — a difference visible in
    /// the DEF for geometry that is otherwise identical.
    pub fn bterm_add_pin_box(
        &mut self,
        bterm: &str,
        layer: &str,
        rect: (i32, i32, i32, i32),
    ) -> Result<bool> {
        Ok(sys::bterm_add_pin_box(self.r(), bterm, layer, rect.0, rect.1, rect.2, rect.3)?)
    }
    /// The direction the `i`th row's sites step in — `"HORIZONTAL"` or `"VERTICAL"`.
    ///
    /// ⚠️ **A row's direction is stated, not measured.** A single-site row's bounding box says
    /// nothing about which way it runs, and the rails laid along it follow the stated direction.
    pub fn nth_row_direction(&self, i: usize) -> Result<String> {
        Ok(sys::nth_row_direction(self.r(), i)?)
    }
    /// Name of the `i`th row. Empty when out of range.
    ///
    /// odb hands rows back in **reverse creation order**; anything that numbers or iterates rows
    /// inherits that.
    pub fn nth_row_name(&self, i: usize) -> Result<String> {
        Ok(sys::nth_row_name(self.r(), i)?)
    }
    /// Every row name, in odb's order.
    pub fn row_names(&self) -> Result<Vec<String>> {
        (0..self.num_rows()?).map(|i| self.nth_row_name(i)).collect()
    }
    /// A site's class (`CORE`, `PAD`, …). Empty when the site is unknown.
    pub fn site_get_class(&self, site: &str) -> Result<String> {
        Ok(sys::site_get_class(self.r(), site)?)
    }
    /// A hybrid site's row pattern as `(site name, orientation)`, in order.
    ///
    /// Empty when the site declares no pattern, which is the ordinary single-height case — the
    /// caller reads "no pattern" from an empty vector rather than having to ask twice.
    pub fn row_pattern(&self, site: &str) -> Result<Vec<(String, String)>> {
        (0..sys::site_row_pattern_len(self.r(), site)?)
            .map(|i| {
                Ok((
                    sys::site_row_pattern_site(self.r(), site, i)?,
                    sys::site_row_pattern_orient(self.r(), site, i)?,
                ))
            })
            .collect()
    }
    /// Place a port (`bterm`) pin box on `layer` at the given DBU rectangle. Errors on unknown
    /// bterm/layer.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn place_bterm(&mut self, bterm: &str, layer: &str, x1: i32, y1: i32, x2: i32, y2: i32) -> Result<()> {
        Ok(sys::place_bterm(self.r(), bterm, layer, x1, y1, x2, y2)?)
    }
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn connect(&mut self, inst: &str, pin: &str, net: &str) -> Result<()> {
        Ok(sys::connect(self.r(), inst, pin, net)?)
    }
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn disconnect(&mut self, inst: &str, pin: &str) -> Result<()> {
        Ok(sys::disconnect(self.r(), inst, pin)?)
    }
    /// `dbBTerm::connect(net)`: the port moves onto `net`, off any net it was on.
    /// 🔒 **Transactional** — rolled back by [`eco_try`](Self::eco_try).
    pub fn bterm_connect(&mut self, bterm: &str, net: &str) -> Result<()> {
        Ok(sys::bterm_connect(self.r(), bterm, net)?)
    }

    // ---- composed ECO op -----------------------------------------------------
    /// Insert `buffer_master` (named `buf_name`, placed at `x,y`) on `target_inst/target_pin`.
    ///
    /// The pin's current driver net now feeds the buffer input; the buffer output drives a
    /// fresh net (`{buf_name}_net`) that the target pin is moved onto. Legalization is a
    /// separate, engine-delegated step.
    pub fn insert_buffer(
        &mut self,
        target_inst: &str,
        target_pin: &str,
        buffer_master: &str,
        buf_name: &str,
        x: i32,
        y: i32,
    ) -> Result<()> {
        let driver = self.net_of(target_inst, target_pin);
        if driver.is_empty() {
            return Err(Error::Odb(format!("no net on {target_inst}/{target_pin}")));
        }
        let new_net = format!("{buf_name}_net");
        self.create_net(&new_net)?;
        self.create_inst(buffer_master, buf_name)?;
        self.set_inst_location(buf_name, x, y)?;

        let a = self.input_pin(buf_name);
        let z = self.output_pin(buf_name);
        if a.is_empty() || z.is_empty() {
            return Err(Error::Odb(format!("{buffer_master} lacks an input or output pin")));
        }
        self.connect(buf_name, &a, &driver)?; // buffer input  <- original driver net
        self.connect(buf_name, &z, &new_net)?; // buffer output -> new net
        self.disconnect(target_inst, target_pin)?; // target pin off the original net
        self.connect(target_inst, target_pin, &new_net)?; // target pin -> new net
        Ok(())
    }

    /// Tie an antenna diode (`diode_master`, named `diode_name`, placed at `x,y`) onto the net at
    /// `target_inst/target_pin`.
    ///
    /// Unlike [`insert_buffer`](Self::insert_buffer), a diode is a **leaf**: its single antenna pin
    /// joins the *existing* net — no new net, no rewiring, the original connectivity is unchanged.
    /// This is the ECO antenna-fix primitive (LibreLane `Odb.InsertECODiodes`). Legalization is a
    /// separate, engine-delegated step.
    pub fn insert_diode(
        &mut self,
        target_inst: &str,
        target_pin: &str,
        diode_master: &str,
        diode_name: &str,
        x: i32,
        y: i32,
    ) -> Result<()> {
        let net = self.net_of(target_inst, target_pin);
        if net.is_empty() {
            return Err(Error::Odb(format!("no net on {target_inst}/{target_pin}")));
        }
        self.insert_diode_on_net(&net, diode_master, diode_name, x, y)
    }

    /// Tie an antenna diode onto a named `net` directly (the leaf-tie primitive behind
    /// [`insert_diode`](Self::insert_diode); used for port diodes where the net is known).
    pub fn insert_diode_on_net(
        &mut self,
        net: &str,
        diode_master: &str,
        diode_name: &str,
        x: i32,
        y: i32,
    ) -> Result<()> {
        self.create_inst(diode_master, diode_name)?;
        self.set_inst_location(diode_name, x, y)?;
        // A diode cell's antenna pin is its (single) input-signal pin, e.g. sky130 `DIODE`.
        let pin = self.input_pin(diode_name);
        if pin.is_empty() {
            return Err(Error::Odb(format!("{diode_master} has no input pin to tie the diode")));
        }
        self.connect(diode_name, &pin, net)?; // diode antenna pin -> the net being protected
        Ok(())
    }
}

// Machine-generated read accessors (scripts/generate-bindings.py) — a second `impl Db` block.
#[cfg(unix)]
include!("generated_api.rs");

// Runtime registry over the generated surface: field discovery + get/set dispatch (drives the
// generic `get`/`set`/`fields` CLI subcommands and, through them, `vyges mcp`).
#[cfg(unix)]
pub mod registry {
    include!("generated_registry.rs");
}

// Machine-generated setters — a third `impl Db` block, gated behind `gen-write` (L2/write).
#[cfg(all(unix, feature = "gen-write"))]
include!("generated_write_api.rs");

// Hand-written compositions over the generated setters, where calling them individually has a
// trap the generator cannot know about.
#[cfg(all(unix, feature = "gen-write"))]
impl Db {
    /// Place a chip instance in the 3D stack: set its orientation, then its location.
    ///
    /// **Use this rather than calling `chipinst_set_orient` and `chipinst_set_loc` yourself.**
    /// The two are coupled and order-dependent. `dbChipInst::setLoc` does not store the point it
    /// is given — it orients the master chip's cuboid and stores the *delta* that lands that
    /// cuboid's lower-left-lower corner on the requested point, and the location you read back is
    /// derived by re-applying the **current** orientation. So placing first and re-orienting
    /// afterwards silently moves the chip, with no error and no warning.
    ///
    /// Calling them in this order is the whole point of this method: after it returns,
    /// `chipinst_get_loc_{x,y,z}` reads back exactly the `(x, y, z)` passed in.
    ///
    /// `orient` is a `dbOrientType3D` string — a 2D orientation with an optional `MZ_` prefix
    /// for the Z mirror, e.g. `R0`, `R90`, `MZ` , `MZ_R90`.
    pub fn place_chip_inst(
        &mut self,
        chip: &str,
        inst: &str,
        orient: &str,
        x: i32,
        y: i32,
        z: i32,
    ) -> Result<()> {
        self.chipinst_set_orient(chip, inst, orient)?;
        self.chipinst_set_loc(chip, inst, x, y, z)
    }
}

/// `RDLSegment::preprocess`'s geometry — does a segment's source terminal already touch this
/// destination, and if only within spacing, what stubs bridge the gap?
///
/// Takes no database handle: it is pure geometry, so it can be tested without a design.
///
/// Returns `(verdict, stubs)`:
/// - `0` — no contact even bloated; the segment needs a route.
/// - `1` — the shapes **interact** as they are: upstream locks the segment and writes **no wire at
///   all**.
/// - `2` — they interact once bloated by `min_dist` (the LAYER's spacing, not the command's
///   `-spacing`): locked, and `stubs` are written in place of a route.
///
/// 🔑 **Bound, not reimplemented, and `interact` is why.** `polygon_90_set_data::interact` is TOUCH
/// connectivity — it decomposes the set, builds a touch graph through `touch_90_operation` (the
/// same scanline machinery behind `connectivity_extraction_90`), and keeps WHOLE polygons whose
/// label meets the other set. Two shapes sharing an edge with zero gap interact while their
/// intersection is empty, so writing `a & b` instead looks like an obvious simplification and
/// silently routes a pair the reference locks. `tests/rdl_preprocess.rs` fails on that substitution.
#[allow(clippy::type_complexity)]
pub fn rdl_preprocess(
    source_rects: &[(i32, i32, i32, i32)],
    dest_rects: &[(i32, i32, i32, i32)],
    min_dist: i32,
) -> Result<(i32, Vec<(i32, i32, i32, i32)>)> {
    let flat = |v: &[(i32, i32, i32, i32)]| -> Vec<i32> {
        v.iter().flat_map(|r| [r.0, r.1, r.2, r.3]).collect()
    };
    let out = sys::rdl_preprocess(&flat(source_rects), &flat(dest_rects), min_dist)?;
    let Some((&verdict, rest)) = out.split_first() else {
        return Ok((0, Vec::new()));
    };
    Ok((verdict, rest.as_chunks::<4>().0.iter().map(|c| (c[0], c[1], c[2], c[3])).collect()))
}

#[cfg(test)]
mod explain_tests {
    use super::{explain_from, is_bare_code, split_diagnostic};

    const WARN: i32 = 3;
    const ERR: i32 = 4;

    #[test]
    fn a_bare_code_is_recognised_and_a_message_is_not() {
        assert!(is_bare_code("ODB-0421"));
        assert!(is_bare_code("GRT-0116"));
        assert!(!is_bare_code("ODB-421"));
        assert!(!is_bare_code("ODB-0421: DEF parser returns an error!"));
        assert!(!is_bare_code("cannot open x.def"));
    }

    #[test]
    fn the_error_prefix_is_dropped_from_the_text() {
        let (c, b) = split_diagnostic("[WARNING ODB-0092] error: unknown library cell referenced (X) for instance (u1)").unwrap();
        assert_eq!((c.as_str(), b.as_str()), ("ODB-0092", "unknown library cell referenced (X) for instance (u1)"));
    }

    /// The case that motivated this: a DEF using cells no LEF defined. The reason carries the error,
    /// its cause with the first instance and the count (saturated at libodb's message limit), and
    /// the hint — and not the unrelated obsolete-syntax warning.
    #[test]
    fn a_def_read_failure_names_its_cause_count_and_fix() {
        let mut d = vec![(WARN, "[WARNING ODB-0220] WARNING (LEFPARS-2008): NOWIREEXTENSIONATPIN statement is obsolete".to_string())];
        for i in 0..3 {
            d.push((WARN, format!("[WARNING ODB-0092] error: unknown library cell referenced (decap_40_12) for instance (FILLER_{i})")));
        }
        d.push((WARN, "[WARNING ODB-0092] message limit (1000) reached. This message will no longer print.".to_string()));
        d.push((ERR, "[ERROR ODB-0421] DEF parser returns an error!".to_string()));
        let r = explain_from("ODB-0421", &d);
        assert!(r.starts_with("ODB-0421: DEF parser returns an error!; caused by ODB-0092: unknown library cell referenced (decap_40_12) for instance (FILLER_0) (3+ times; first shown) — a LEF defining that cell was not read"), "{r}");
        assert!(!r.contains("LEFPARS"), "an unmarked warning is not a cause: {r}");
    }

    /// With nothing recorded (a capture held the log), the code still comes back — never an empty
    /// or invented reason.
    #[test]
    fn nothing_recorded_leaves_the_code() {
        assert_eq!(explain_from("ODB-0421", &[]), "ODB-0421");
        assert_eq!(explain_from("ODB-0148", &[]), "ODB-0148 — check the DEF path and that it is readable");
    }
}

/// The `vyges-opendb` command-line entry (the binary's `main`), built into the library too so a
/// suite binary can link every engine and run the one it is invoked as.
#[cfg(feature = "suite")]
#[doc(hidden)]
#[path = "bin/vyges-opendb.rs"]
pub mod cli_main;
