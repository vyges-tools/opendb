// SPDX-License-Identifier: Apache-2.0
//! Mask colouring of routed wires on multi-patterned (multi-mask) routing layers.
//!
//! A multi-patterned layer is routed one way and on its tracks; its masks then alternate track by
//! track, so the mask of a wire is the mask of the track it sits on. This pass assigns exactly
//! that and **reports, never forces**, everything that does not fit:
//!
//! * a shape off every track, or running the wrong way, is left as it is (coloured if it already
//!   was, uncoloured otherwise) and reported;
//! * a shape that already carries a mask keeps it; a mask that disagrees with its track's is
//!   reported;
//! * after colouring, every pair of shapes on one layer closer than the same-mask spacing is a
//!   conflict edge: a conflict between two shapes of the SAME mask is reported (on one track, that
//!   is a line-end pair), and on a two-mask layer an odd cycle of conflict edges — which no
//!   assignment of two masks can satisfy — is reported with its shapes.
//!
//! Only the routing layers the tech marks multi-mask are coloured. A via's cut mask, and any
//! mask on a layer the tech marks single-mask (cut or contact layers included), passes through
//! exactly as the design or the cell library carried it: this step never assigns one and never
//! clears one.
//!
//! The colours are written back through odb's own wire encoder (`dbWireEncoder::setColor` /
//! `setViaColor`), so odb's DEF writer emits `MASK` and the GDS stream-out maps them to datatypes.
//!
//! The track-parity rule and the policy of reporting odd cycles rather than colouring them follow
//! the approach of OpenROAD PR #10857 (unmerged) and the upstream guidance to route multi-patterned
//! layers one way on-grid and colour by alternating tracks; the code here is our own. Unlike that
//! PR, the track is taken from the block's track grid (with its DEF `MASK`/`SAMEMASK`), not from
//! the layer pitch, and an off-track shape is reported instead of snapped to the nearest track.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::{Db, FillRect, Result, ViaMask, WireMaskState};
use crate::masks_check::SameMaskRulesDbu;
use vyges_loom::lef58_samemask::SameMaskRules;

// ---- the colour grid ----------------------------------------------------------------------------

/// One track pattern across a layer's preferred direction, as the track grid stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackPattern {
    pub origin: i32,
    pub count: i32,
    pub step: i32,
    /// The DEF `TRACKS ... MASK` of the first track; 0 when the tracks carry none.
    pub first_mask: u8,
    /// DEF `SAMEMASK`: every track of the pattern has the first track's mask.
    pub same_mask: bool,
}

/// A multi-mask routing layer as the colouring sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskLayer {
    pub name: String,
    pub number: i64,
    pub num_masks: u8,
    /// Preferred direction horizontal: its tracks are Y coordinates and its wires run in X.
    pub horizontal: bool,
    /// The patterns ACROSS the preferred direction (Y patterns for a horizontal layer).
    pub tracks: Vec<TrackPattern>,
    /// Every distinct track centreline across the preferred direction, in increasing order, when
    /// the layer has several patterns and none carries a DEF mask ([`unmasked_order`]); empty
    /// otherwise.
    pub order: Vec<i32>,
    /// Required spacing between two shapes of the same mask.
    pub same_mask_spacing: i32,
    /// Where [`MaskLayer::same_mask_spacing`] came from.
    pub spacing_source: SpacingSource,
    /// The layer's LEF58 same-mask rules in DBU, checked pair by pair; `None` without rules or
    /// when the option overrides them.
    pub rules: Option<SameMaskRulesDbu>,
}

/// The origin of a layer's same-mask spacing, most specific first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpacingSource {
    /// `--same-mask-spacing` / [`ColourOptions::same_mask_spacing`].
    Option,
    /// The layer's LEF58 SAMEMASK rules ([`SameMaskRules::min_spacing`]).
    Lef58SameMask,
    /// No same-mask rule known: the layer's base SPACING (else its table at minimum width).
    BaseSpacing,
}

impl SpacingSource {
    /// The word written in the report.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SpacingSource::Option => "option",
            SpacingSource::Lef58SameMask => "lef58_samemask",
            SpacingSource::BaseSpacing => "base_spacing",
        }
    }
}

/// Where a coordinate falls on a layer's track grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackHit {
    /// On a track: its pattern, its index in the pattern and its mask.
    On { pattern: usize, index: i32, mask: u8 },
    Off,
}

impl MaskLayer {
    /// The track at `coord` (a Y for a horizontal layer) and its mask. Tracks without a DEF mask
    /// start at mask 1. The first pattern holding the coordinate decides.
    ///
    /// DEF rule: `MASK n` is the mask of a pattern's first track and the masks then cycle
    /// (1, 2, 1, 2 … for two masks); with `SAMEMASK` every track has mask `n`.
    ///
    /// Several patterns and no DEF mask on any (a non-uniform grid, as `make_tracks` lays for a
    /// LEF58_PITCH FIRSTLASTPITCH layer: one pattern per track of a row, each stepping a row
    /// height), the masks cycle over the layer's tracks in coordinate order, every pattern
    /// together: neighbouring tracks never share a mask. Counting each pattern on its own would
    /// give every track of a row the same mask.
    pub fn track_at(&self, coord: i32) -> TrackHit {
        for (k, p) in self.tracks.iter().enumerate() {
            if p.step <= 0 || p.count <= 0 {
                continue;
            }
            let d = coord as i64 - p.origin as i64;
            if d < 0 || d % p.step as i64 != 0 || d / p.step as i64 >= p.count as i64 {
                continue;
            }
            let index = (d / p.step as i64) as i32;
            let first = if p.first_mask == 0 { 1 } else { p.first_mask };
            let mask = if let Ok(rank) = self.order.binary_search(&coord) {
                (rank % self.num_masks as usize) as u8 + 1
            } else if p.same_mask {
                first
            } else {
                ((first as i64 - 1 + index as i64) % self.num_masks as i64) as u8 + 1
            };
            return TrackHit::On { pattern: k, index, mask };
        }
        TrackHit::Off
    }

    /// The coordinate that names a shape's track: Y for a horizontal layer, X for a vertical one.
    fn across(&self, p: (i32, i32)) -> i32 {
        if self.horizontal {
            p.1
        } else {
            p.0
        }
    }

    /// How many distinct track centrelines lie in `[lo, hi]` (closed) across the preferred
    /// direction, over every pattern.
    pub fn tracks_within(&self, lo: i32, hi: i32) -> usize {
        let mut seen = std::collections::BTreeSet::new();
        for p in &self.tracks {
            if p.step <= 0 || p.count <= 0 || hi < lo {
                continue;
            }
            let (o, st) = (p.origin as i64, p.step as i64);
            let first = ((lo as i64 - o) + st - 1).div_euclid(st).max(0);
            let last = (hi as i64 - o).div_euclid(st).min(p.count as i64 - 1);
            for k in first..=last {
                seen.insert(o + k * st);
            }
        }
        seen.len()
    }

    /// Where a special-wire rectangle sits on this layer's tracks ([`SpecialFit`]).
    pub fn special_fit(&self, r: [i32; 4]) -> SpecialFit {
        let (along, across) = if self.horizontal { ((r[0], r[2]), (r[1], r[3])) } else { ((r[1], r[3]), (r[0], r[2])) };
        if along.1 - along.0 < across.1 - across.0 {
            return SpecialFit::WrongWay;
        }
        let sum = across.0 as i64 + across.1 as i64;
        if sum % 2 != 0 {
            return SpecialFit::Off;
        }
        match self.track_at((sum / 2) as i32) {
            TrackHit::Off => SpecialFit::Off,
            TrackHit::On { mask, .. } => match self.tracks_within(across.0, across.1) {
                1 => SpecialFit::Track(mask),
                n => SpecialFit::Multi(n),
            },
        }
    }

    /// The colour track parity gives a point, `None` off the grid.
    fn mask_at(&self, p: (i32, i32)) -> Option<u8> {
        match self.track_at(self.across(p)) {
            TrackHit::On { mask, .. } => Some(mask),
            TrackHit::Off => None,
        }
    }
}

/// A special-wire rectangle against its layer's tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialFit {
    /// Runs the preferred direction, its centreline is a track, and it reaches no other track
    /// centreline: the track's mask.
    Track(u8),
    /// Its centreline is no track (a followpin between tracks).
    Off,
    /// Centred on a track but reaching this many track centrelines (a wide strap).
    Multi(usize),
    /// Shorter along the preferred direction than across it.
    WrongWay,
}

// ---- a wire, as the decoder walks it ------------------------------------------------------------

/// One record of [`Db::net_wire_decode`], parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireRec {
    /// A new path (decoder opcode 0) on a layer; opcodes 1–3 (junction, short, virtual wire) are
    /// `Other`: a wire holding them is not rewritten.
    Path(String),
    Point(i32, i32),
    PointExt(i32, i32, i32),
    /// A block via (`block` true) or a tech via, its name and bottom and top layers.
    Via { block: bool, name: String, bottom: String, top: String },
    Rect(i32, i32, i32, i32),
    Rule,
    End,
    Other(i32),
}

/// Parse the decoder records (the `T|` header excluded).
pub fn parse_records(recs: &[String]) -> std::result::Result<Vec<WireRec>, String> {
    let mut out = Vec::with_capacity(recs.len());
    for r in recs {
        let f: Vec<&str> = r.split('|').collect();
        let n = |i: usize| -> std::result::Result<i32, String> {
            f.get(i).and_then(|v| v.parse().ok()).ok_or_else(|| format!("wire record {r}"))
        };
        let st = |i: usize| -> std::result::Result<String, String> {
            f.get(i).map(|v| v.to_string()).ok_or_else(|| format!("wire record {r}"))
        };
        let code: i32 = f[0].parse().map_err(|_| format!("wire record {r}"))?;
        out.push(match code {
            0 => WireRec::Path(st(1)?),
            4 => WireRec::Point(n(1)?, n(2)?),
            5 => WireRec::PointExt(n(1)?, n(2)?, n(3)?),
            6 | 7 => WireRec::Via { block: code == 6, name: st(1)?, bottom: st(2)?, top: st(3)? },
            8 => WireRec::Rect(n(1)?, n(2)?, n(3)?, n(4)?),
            11 => WireRec::Rule,
            12 => WireRec::End,
            c => WireRec::Other(c),
        });
    }
    Ok(out)
}

// ---- findings -----------------------------------------------------------------------------------

/// What the pass reports. Nothing here is ever "fixed" by forcing a colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// A shape on a multi-mask layer off every track (left as it was).
    OffTrack { net: String, layer: String, at: (i32, i32) },
    /// A wire segment running across the layer's preferred direction (left as it was).
    WrongWay { net: String, layer: String, from: (i32, i32), to: (i32, i32) },
    /// A pre-coloured shape whose mask differs from its track's (kept).
    PrecolouredMismatch { net: String, layer: String, at: (i32, i32), has: u8, track: u8 },
    /// A wire this pass cannot re-encode exactly (left untouched).
    NotRewritten { net: String, why: String },
    /// A shape on a multi-mask layer with no mask after the pass.
    Uncoloured { net: String, layer: String, rect: [i32; 4] },
    /// A special-wire shape centred on a track but reaching `tracks` track centrelines (a wide
    /// strap): no single track names its mask, so it is left as it was.
    MultiTrack { net: String, layer: String, rect: [i32; 4], tracks: usize },
    /// Two shapes of the same mask closer than the same-mask spacing. `same_track`: they share a
    /// track (a line-end pair).
    SameMaskSpacing {
        layer: String,
        mask: u8,
        a: (String, [i32; 4]),
        b: (String, [i32; 4]),
        gap: i64,
        same_track: bool,
        /// The spacing the pair must keep and the rule that sets it: a LEF58 SAMEMASK rule
        /// ([`crate::masks_check`]) or, without one, the layer's same-mask spacing.
        required: i32,
        rule: &'static str,
    },
    /// An odd cycle of conflict edges on a two-mask layer: no two-colouring exists.
    OddCycle { layer: String, shapes: Vec<(String, [i32; 4])> },
    /// Anchored (pre-coloured) shapes no colouring can keep together: the decomposition left
    /// their component as it was.
    AnchorConflict { layer: String, shapes: Vec<(String, [i32; 4])> },
    /// A shape rule broken among one mask's shapes ([`crate::masks_check`]): `rule` is
    /// FORBIDDENSPACING, EOLEXTENSIONSPACING or JOINTCORNERSPACING SAMEMASK, `index` its place among the layer's rules
    /// of that kind, `marker` the reference checker's marker box, `nets` its source nets.
    SameMaskRule { layer: String, mask: u8, rule: &'static str, index: usize, marker: [i32; 4], nets: Vec<String> },
}

impl Finding {
    pub fn kind(&self) -> &'static str {
        match self {
            Finding::OffTrack { .. } => "off_track",
            Finding::WrongWay { .. } => "wrong_way",
            Finding::PrecolouredMismatch { .. } => "precoloured_mismatch",
            Finding::NotRewritten { .. } => "not_rewritten",
            Finding::Uncoloured { .. } => "uncoloured",
            Finding::MultiTrack { .. } => "multi_track",
            Finding::SameMaskSpacing { .. } => "same_mask_spacing",
            Finding::OddCycle { .. } => "odd_cycle",
            Finding::AnchorConflict { .. } => "anchor_conflict",
            Finding::SameMaskRule { rule, .. } if *rule == crate::masks_check::RULE_FORBIDDEN => "forbidden_spacing",
            Finding::SameMaskRule { rule, .. } if *rule == crate::joint_corner::RULE_JOINT_CORNER => "joint_corner_spacing",
            Finding::SameMaskRule { rule, .. } if *rule == crate::masks_check::RULE_EOL_SPACING => "eol_spacing",
            Finding::SameMaskRule { .. } => "eol_extension_spacing",
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::json;
        let mut v = match self {
            Finding::OffTrack { net, layer, at } => json!({"net": net, "layer": layer, "at": [at.0, at.1]}),
            Finding::WrongWay { net, layer, from, to } => {
                json!({"net": net, "layer": layer, "from": [from.0, from.1], "to": [to.0, to.1]})
            }
            Finding::PrecolouredMismatch { net, layer, at, has, track } => {
                json!({"net": net, "layer": layer, "at": [at.0, at.1], "mask": has, "track_mask": track})
            }
            Finding::NotRewritten { net, why } => json!({"net": net, "why": why}),
            Finding::Uncoloured { net, layer, rect } => json!({"net": net, "layer": layer, "rect": rect}),
            Finding::MultiTrack { net, layer, rect, tracks } => {
                json!({"net": net, "layer": layer, "rect": rect, "tracks": tracks})
            }
            Finding::SameMaskSpacing { layer, mask, a, b, gap, same_track, required, rule } => json!({
                "layer": layer, "mask": mask, "a": {"net": a.0, "rect": a.1}, "b": {"net": b.0, "rect": b.1},
                "gap": gap, "same_track": same_track, "required": required, "rule": rule,
            }),
            Finding::OddCycle { layer, shapes } | Finding::AnchorConflict { layer, shapes } => json!({
                "layer": layer,
                "shapes": shapes.iter().map(|(n, r)| json!({"net": n, "rect": r})).collect::<Vec<_>>(),
            }),
            Finding::SameMaskRule { layer, mask, rule, index, marker, nets } => json!({
                "layer": layer, "mask": mask, "rule": rule, "rule_index": index, "marker": marker, "nets": nets,
            }),
        };
        v["kind"] = json!(self.kind());
        v
    }
}

// ---- stage 1: plan one net's colours ------------------------------------------------------------

/// The colours one net's wire should carry: per record, the metal colour (segment-ending points
/// and patches) and the via colour (vias); `None` where the record keeps what it has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetPlan {
    pub color: Vec<Option<u8>>,
    pub via: Vec<Option<ViaMask>>,
    /// Some record's colour differs from what the wire holds.
    pub changed: bool,
}

/// Plan the colours of one net from its records and the colour state at each (`state` is
/// [`Db::net_wire_decode_masks`] without the header). A record's colour becomes its track's,
/// unless it is already coloured (kept), off-track or wrong-way (left, reported).
/// The point that names a patch (`RECT` record) offset from the path's point `at`: the centre of
/// its own rectangle. 🔑 A patch need not cover the path's point (it can sit on the next track),
/// so the point would name the neighbouring wire's track and shape, not the patch's.
fn patch_centre((x, y): (i32, i32), (x0, y0, x1, y1): (i32, i32, i32, i32)) -> (i32, i32) {
    (x + (x0 + x1).div_euclid(2), y + (y0 + y1).div_euclid(2))
}

pub fn plan_net(
    net: &str,
    layers: &BTreeMap<String, MaskLayer>,
    recs: &[WireRec],
    state: &[WireMaskState],
    findings: &mut Vec<Finding>,
) -> NetPlan {
    let mut plan = NetPlan {
        color: state.iter().map(|s| s.color).collect(),
        via: state.iter().map(|s| s.via).collect(),
        changed: false,
    };
    let mut layer: Option<&MaskLayer> = None;
    let mut layer_name = String::new();
    let mut prev: Option<(i32, i32)> = None;
    for (i, r) in recs.iter().enumerate() {
        let have = state.get(i).copied().unwrap_or_default();
        match r {
            WireRec::Path(l) => {
                layer_name = l.clone();
                layer = layers.get(l);
                prev = None;
            }
            WireRec::Point(x, y) | WireRec::PointExt(x, y, _) => {
                let p = (*x, *y);
                if let (Some(q), Some(ml)) = (prev, layer) {
                    let want = segment_mask(net, ml, q, p, have.color, findings);
                    if want != have.color {
                        plan.color[i] = want;
                        plan.changed = true;
                    }
                }
                prev = Some(p);
            }
            WireRec::Via { bottom, top, .. } => {
                let Some(at) = prev else { continue };
                let digit = |name: &str, has: u8, findings: &mut Vec<Finding>| -> u8 {
                    let Some(ml) = layers.get(name) else { return has };
                    match (has, ml.mask_at(at)) {
                        (0, Some(m)) => m,
                        (0, None) => {
                            findings.push(Finding::OffTrack { net: net.into(), layer: name.into(), at });
                            0
                        }
                        (h, Some(m)) if h != m => {
                            findings.push(Finding::PrecolouredMismatch {
                                net: net.into(), layer: name.into(), at, has: h, track: m,
                            });
                            h
                        }
                        (h, _) => h,
                    }
                };
                let old = have.via.unwrap_or_default();
                let new = ViaMask {
                    bottom: digit(bottom, old.bottom, findings),
                    cut: old.cut,
                    top: digit(top, old.top, findings),
                };
                let want = (new != ViaMask::default()).then_some(new);
                if want != have.via {
                    plan.via[i] = want;
                    plan.changed = true;
                }
                // The via moves the path to its other layer; the next point continues from here.
                let other = if *bottom == layer_name { top } else { bottom };
                layer_name = other.clone();
                layer = layers.get(other);
            }
            WireRec::Rect(x0, y0, x1, y1) => {
                let (Some(p), Some(ml)) = (prev, layer) else { continue };
                let at = patch_centre(p, (*x0, *y0, *x1, *y1));
                let want = match (have.color, ml.mask_at(at)) {
                    (Some(c), _) => Some(c),
                    (None, Some(m)) => Some(m),
                    (None, None) => {
                        findings.push(Finding::OffTrack { net: net.into(), layer: layer_name.clone(), at });
                        None
                    }
                };
                if want != have.color {
                    plan.color[i] = want;
                    plan.changed = true;
                }
            }
            WireRec::Rule | WireRec::End | WireRec::Other(_) => {}
        }
    }
    plan
}

/// The mask a segment from `q` to `p` should carry on `ml`, given the mask it has.
fn segment_mask(
    net: &str,
    ml: &MaskLayer,
    q: (i32, i32),
    p: (i32, i32),
    has: Option<u8>,
    findings: &mut Vec<Finding>,
) -> Option<u8> {
    let along_ok = if ml.horizontal { q.1 == p.1 } else { q.0 == p.0 };
    if !along_ok {
        findings.push(Finding::WrongWay { net: net.into(), layer: ml.name.clone(), from: q, to: p });
        return has;
    }
    match (has, ml.mask_at(p)) {
        (Some(h), Some(m)) if h != m => {
            findings.push(Finding::PrecolouredMismatch { net: net.into(), layer: ml.name.clone(), at: p, has: h, track: m });
            Some(h)
        }
        (Some(h), _) => Some(h),
        (None, Some(m)) => Some(m),
        (None, None) => {
            findings.push(Finding::OffTrack { net: net.into(), layer: ml.name.clone(), at: p });
            None
        }
    }
}

// ---- stage 2: re-encode the wire with its planned colours ---------------------------------------

/// The op stream [`Db::net_write_wire`] takes for these records with these colours, or why the
/// wire cannot be re-encoded exactly (a junction, short or virtual wire, a terminal op, a rule op
/// that does not follow a path).
///
/// odb's wire-colour rules the stream must respect (dbWireCodec.cpp at the b6cfa691 pin, upstream
/// 7adac9a76c): a METAL colour op applies only to the one point or patch right after it, because
/// the decoder forgets the metal colour at every step; so every coloured point or patch gets its
/// own colour op, and an uncoloured one needs none. A VIA colour is still state: it holds for every
/// later via until the stream sets another, so it is written only where it changes. (Up to the
/// f11b4276 pin a metal colour was state too, and one op coloured a run of points.)
///
/// ⚠️ A coloured segment that would end on an odd point is still started as a new path at its
/// first point (the same rectangles, each segment keeping its end extensions, one segment per
/// path). That was for the DEF writer of the older pins, which wrote a wire `MASK` only before
/// the 2nd, 4th, 6th … point of a path (OpenROAD #12166) while the reader's colour was sticky;
/// upstream's writer at b6cfa691 writes every mask (#12169), so the split is no longer needed for
/// DEF. Dropping it changes the paths this step writes, so it is left for its own change.
pub fn encode_ops(
    recs: &[WireRec],
    plan: &NetPlan,
) -> std::result::Result<(Vec<i32>, Vec<String>), String> {
    fn name_ix(n: &str, names: &mut Vec<String>) -> i32 {
        match names.iter().position(|m| m == n) {
            Some(k) => k as i32,
            None => {
                names.push(n.to_string());
                names.len() as i32 - 1
            }
        }
    }
    let mut ops = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let (mut cur_color, mut cur_via): (Option<u8>, Option<ViaMask>) = (None, None);
    // The running path: its layer, its rule flag, how many points it has, the last point (as
    // the op that wrote it).
    let (mut layer, mut ndr, mut points) = (String::new(), 0, 0usize);
    let mut last: Vec<i32> = Vec::new();
    for (i, r) in recs.iter().enumerate() {
        match r {
            WireRec::Path(l) => {
                ndr = matches!(recs.get(i + 1), Some(WireRec::Rule)) as i32;
                layer = l.clone();
                ops.extend([0, name_ix(l, &mut names), ndr]);
                points = 0;
            }
            WireRec::Rule => {
                if !matches!(i.checked_sub(1).and_then(|k| recs.get(k)), Some(WireRec::Path(_))) {
                    return Err("a rule op not right after a path".into());
                }
            }
            WireRec::Point(..) | WireRec::PointExt(..) => {
                let op: Vec<i32> = match r {
                    WireRec::Point(x, y) => vec![1, *x, *y],
                    WireRec::PointExt(x, y, e) => vec![2, *x, *y, *e],
                    _ => unreachable!("matched as a point above"),
                };
                if points > 0 {
                    let want = plan.color[i];
                    if (points + 1) % 2 == 1 && (want.is_some() || cur_color.is_some()) {
                        ops.extend([0, name_ix(&layer, &mut names), ndr]);
                        ops.extend(&last);
                        points = 1;
                    }
                    // a metal colour reaches only the next point: one op per coloured point
                    if let Some(c) = want {
                        ops.extend([6, c as i32]);
                    }
                    cur_color = want;
                }
                ops.extend(&op);
                last = op;
                points += 1;
            }
            WireRec::Via { block, name, bottom, top } => {
                let want = plan.via[i];
                if want != cur_via {
                    match want {
                        Some(v) => ops.extend([8, v.bottom as i32, v.cut as i32, v.top as i32]),
                        None => ops.push(9),
                    }
                    cur_via = want;
                }
                ops.extend([if *block { 4 } else { 3 }, name_ix(name, &mut names)]);
                cur_color = None; // no metal colour carries past a via
                layer = if *bottom == layer { top.clone() } else { bottom.clone() };
            }
            WireRec::Rect(a, b, c, d) => {
                let want = plan.color[i];
                // a metal colour reaches only the next patch: one op per coloured patch
                if let Some(c) = want {
                    ops.extend([6, c as i32]);
                }
                cur_color = want;
                ops.extend([5, *a, *b, *c, *d]);
            }
            WireRec::End => break,
            WireRec::Other(c) => return Err(format!("decoder op {c} is not re-encoded")),
        }
    }
    Ok((ops, names))
}

// ---- stage 3: conflicts after colouring ---------------------------------------------------------

/// A shape on a multi-mask layer after colouring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskShape {
    pub net: String,
    pub rect: [i32; 4],
    /// 0: none.
    pub mask: u8,
    /// A fixed shape (special wire, block pin) rather than routing, as the reference checker
    /// loads them; it decides which merged edges and rectangles are fixed.
    pub fixed: bool,
}

/// Squared edge-to-edge gap of two rectangles; `None` when they touch or overlap.
fn gap2(a: &[i32; 4], b: &[i32; 4]) -> Option<i64> {
    let dx = (a[0] as i64 - b[2] as i64).max(b[0] as i64 - a[2] as i64).max(0);
    let dy = (a[1] as i64 - b[3] as i64).max(b[1] as i64 - a[3] as i64).max(0);
    (dx > 0 || dy > 0).then_some(dx * dx + dy * dy)
}

/// Conflict edges on one layer: pairs `(i, j)`, `i < j`, closer than `spacing` (Euclidean, edge
/// to edge). Touching or overlapping shapes are connected metal, not a conflict, when they belong
/// to one net; of two nets they are a short, which is not this pass's to report.
pub fn conflict_edges(shapes: &[MaskShape], spacing: i32) -> Vec<(usize, usize, i64)> {
    let s = spacing.max(1) as i64;
    // Bucket by a grid of `spacing`-sized cells over each shape bloated by the spacing.
    let cell = s.max(1);
    let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (k, sh) in shapes.iter().enumerate() {
        let r = sh.rect;
        for cx in (r[0] as i64).div_euclid(cell)..=(r[2] as i64).div_euclid(cell) {
            for cy in (r[1] as i64).div_euclid(cell)..=(r[3] as i64).div_euclid(cell) {
                grid.entry((cx, cy)).or_default().push(k);
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for (k, sh) in shapes.iter().enumerate() {
        let r = sh.rect;
        let lo = ((r[0] as i64 - s).div_euclid(cell), (r[1] as i64 - s).div_euclid(cell));
        let hi = ((r[2] as i64 + s).div_euclid(cell), (r[3] as i64 + s).div_euclid(cell));
        for cx in lo.0..=hi.0 {
            for cy in lo.1..=hi.1 {
                let Some(v) = grid.get(&(cx, cy)) else { continue };
                for &j in v {
                    if j <= k {
                        continue;
                    }
                    if let Some(g2) = gap2(&r, &shapes[j].rect) {
                        if g2 < s * s {
                            seen.insert((k, j, g2));
                        }
                    }
                }
            }
        }
    }
    let mut out: Vec<(usize, usize, i64)> = Vec::new();
    for e in seen {
        if out.last().is_some_and(|l| l.0 == e.0 && l.1 == e.1) {
            continue;
        }
        out.push(e);
    }
    out
}

/// Odd cycles of a conflict graph (no two-colouring exists): one cycle per offending component,
/// as node indices in cycle order. BFS from the lowest node of each component; an edge between
/// two nodes at the same depth closes an odd cycle through their lowest common ancestor.
pub fn odd_cycles(n: usize, edges: &[(usize, usize, i64)]) -> Vec<Vec<usize>> {
    let mut adj = vec![Vec::new(); n];
    for &(a, b, _) in edges {
        adj[a].push(b);
        adj[b].push(a);
    }
    let (mut depth, mut parent) = (vec![usize::MAX; n], vec![usize::MAX; n]);
    let mut out = Vec::new();
    for root in 0..n {
        if depth[root] != usize::MAX || adj[root].is_empty() {
            continue;
        }
        depth[root] = 0;
        let mut q = VecDeque::from([root]);
        let mut found: Option<(usize, usize)> = None;
        while let Some(u) = q.pop_front() {
            for &v in &adj[u] {
                if depth[v] == usize::MAX {
                    depth[v] = depth[u] + 1;
                    parent[v] = u;
                    q.push_back(v);
                } else if depth[v] == depth[u] && found.is_none() {
                    found = Some((u, v));
                }
            }
        }
        if let Some((u, v)) = found {
            let (mut a, mut b) = (u, v);
            let (mut left, mut right) = (vec![a], vec![b]);
            while a != b {
                a = parent[a];
                b = parent[b];
                left.push(a);
                if a != b {
                    right.push(b);
                }
            }
            right.reverse();
            left.extend(right);
            out.push(left);
        }
    }
    out
}

/// For each shape, the polygon it belongs to, named by its lowest shape index: shapes of one net
/// and one mask (uncoloured counted as a mask of its own) joined through shapes that overlap or
/// share an edge of positive length, as a per-net polygon merge joins them. Shapes meeting only at
/// a corner, or of two masks (a stitch), stay apart.
#[must_use]
pub fn net_polygons(shapes: &[MaskShape]) -> Vec<usize> {
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    let mut p: Vec<usize> = (0..shapes.len()).collect();
    let mut groups: BTreeMap<(&str, u8), Vec<usize>> = BTreeMap::new();
    for (k, s) in shapes.iter().enumerate() {
        groups.entry((s.net.as_str(), s.mask)).or_default().push(k);
    }
    for v in groups.values_mut() {
        v.sort_by_key(|&k| shapes[k].rect[0]);
        for x in 0..v.len() {
            let a = shapes[v[x]].rect;
            for &k in &v[x + 1..] {
                let b = shapes[k].rect;
                if b[0] > a[2] {
                    break;
                }
                let ox = a[2].min(b[2]) as i64 - a[0].max(b[0]) as i64;
                let oy = a[3].min(b[3]) as i64 - a[1].max(b[1]) as i64;
                if ox >= 0 && oy >= 0 && (ox > 0 || oy > 0) {
                    let (ra, rb) = (find(&mut p, v[x]), find(&mut p, k));
                    let (lo, hi) = (ra.min(rb), ra.max(rb));
                    p[hi] = lo;
                }
            }
        }
    }
    (0..shapes.len()).map(|k| find(&mut p, k)).collect()
}

/// The conflict graph over polygons: each pair of `near` under the screening spacing becomes an
/// edge between the polygons (`poly`, from [`net_polygons`]) of its two shapes, the closest pair
/// kept per polygon pair; a pair inside one polygon is none.
#[must_use]
pub fn polygon_conflicts(near: &[(usize, usize, i64)], poly: &[usize], screen: i64) -> Vec<(usize, usize, i64)> {
    let mut all: BTreeMap<(usize, usize), i64> = BTreeMap::new();
    for &(i, j, g2) in near.iter().filter(|e| e.2 < screen * screen && poly[e.0] != poly[e.1]) {
        let g = all.entry((poly[i].min(poly[j]), poly[i].max(poly[j]))).or_insert(g2);
        *g = (*g).min(g2);
    }
    all.into_iter().map(|((a, b), g)| (a, b, g)).collect()
}

/// Check one layer's coloured shapes: uncoloured shapes, same-mask pairs under the spacing, and
/// (two masks) odd cycles.
pub fn check_layer(layer: &MaskLayer, shapes: &[MaskShape], findings: &mut Vec<Finding>) {
    for s in shapes.iter().filter(|s| s.mask == 0) {
        findings.push(Finding::Uncoloured { net: s.net.clone(), layer: layer.name.clone(), rect: s.rect });
    }
    // The rules can reach farther than the screening spacing: search to the farthest, keep the
    // screening spacing for the conflict graph.
    let rules = layer.rules.as_ref().filter(|r| r.has_checked_rules());
    let radius = rules.map_or(0, SameMaskRulesDbu::max_required).max(layer.same_mask_spacing);
    // One net's touching shapes of one mask are one polygon (the reference checks merged per-net
    // polygons, never two parts of one): a pair inside one polygon is no conflict, and the
    // conflict graph's nodes are the polygons.
    let poly = net_polygons(shapes);
    let near: Vec<(usize, usize, i64)> = conflict_edges(shapes, radius).into_iter().filter(|e| poly[e.0] != poly[e.1]).collect();
    let screen = layer.same_mask_spacing as i64;
    let all = polygon_conflicts(&near, &poly, screen);
    // Shapes of ONE net that do not touch still conflict; touching ones of one net never reach
    // here (gap2 is None), and touching ones of two nets are shorts, also excluded.
    for &(i, j, g2) in &near {
        let (a, b) = (&shapes[i], &shapes[j]);
        let (required, rule) = match rules {
            Some(r) => match r.required(&a.rect, &b.rect) {
                Some(x) => x,
                None => continue,
            },
            None => (layer.same_mask_spacing, "layer same-mask spacing"),
        };
        if g2 >= (required as i64) * (required as i64) {
            continue;
        }
        if a.mask != 0 && a.mask == b.mask {
            let same_track = if layer.horizontal {
                a.rect[1] < b.rect[3] && b.rect[1] < a.rect[3]
            } else {
                a.rect[0] < b.rect[2] && b.rect[0] < a.rect[2]
            };
            findings.push(Finding::SameMaskSpacing {
                layer: layer.name.clone(),
                mask: a.mask,
                a: (a.net.clone(), a.rect),
                b: (b.net.clone(), b.rect),
                gap: (g2 as f64).sqrt().round() as i64,
                same_track,
                required,
                rule,
            });
        }
    }
    if let Some(r) = layer.rules.as_ref().filter(|r| r.has_shape_rules()) {
        check_shape_rules_per_mask(layer, shapes, r, findings);
    }
    if layer.num_masks == 2 {
        for cyc in odd_cycles(shapes.len(), &all) {
            findings.push(Finding::OddCycle {
                layer: layer.name.clone(),
                shapes: cyc.into_iter().map(|k| (shapes[k].net.clone(), shapes[k].rect)).collect(),
            });
        }
    }
}

/// The shape rules on each mask's shapes as a layer of their own: merged per net, checked as the
/// reference checks the rule (see [`crate::masks_check`]).
fn check_shape_rules_per_mask(layer: &MaskLayer, shapes: &[MaskShape], rules: &SameMaskRulesDbu, findings: &mut Vec<Finding>) {
    let nets: Vec<String> = shapes.iter().map(|s| s.net.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    for mask in 1..=layer.num_masks {
        let on_mask: Vec<crate::masks_geom::Shape> = shapes
            .iter()
            .filter(|s| s.mask == mask)
            .map(|s| crate::masks_geom::Shape {
                net: nets.binary_search(&s.net).expect("the net list was built from these shapes"),
                rect: s.rect,
                fixed: s.fixed,
            })
            .collect();
        if on_mask.is_empty() {
            continue;
        }
        let model = crate::masks_geom::LayerModel::build(&on_mask);
        for m in crate::masks_check::check_shape_rules(&model, layer.horizontal, rules, &nets) {
            findings.push(Finding::SameMaskRule {
                layer: layer.name.clone(),
                mask,
                rule: m.rule,
                index: m.index,
                marker: m.bbox,
                nets: m.nets.iter().map(|&n| nets[n].clone()).collect(),
            });
        }
    }
}

// ---- the pass over a database -------------------------------------------------------------------

/// Options of [`colour_masks`].
#[derive(Debug, Clone, Default)]
pub struct ColourOptions {
    /// Same-mask spacing per layer (DBU), overriding everything else.
    pub same_mask_spacing: BTreeMap<String, i32>,
    /// LEF58 same-mask rules per layer, read from the tech LEF (odb drops them). Microns.
    pub same_mask_rules: BTreeMap<String, SameMaskRules>,
    /// Only check; write no colour.
    pub check_only: bool,
    /// How a SAMEMASK end-of-line rule's WITHIN and TWOSIDES are read (default: as written, a
    /// divergence from the reference by decision, OpenROAD#12182 and #12181; the reference's
    /// readings stay selectable for correlation).
    pub eol_within: crate::masks_check::EolWithin,
    pub eol_two_sides: crate::masks_check::EolTwoSides,
    /// Colour by track parity only: no decomposition stage ([`crate::masks_decomp`]).
    pub parity_only: bool,
    /// Same-mask line-end rules per layer (DBU), hard constraints of the decomposition beside the
    /// same-mask spacing (a sign-off deck's line-end windows, which the tech LEF may state more
    /// loosely or not at all).
    pub eol_windows: BTreeMap<String, Vec<crate::masks_decomp::EolWindow>>,
    /// Same-mask forbidden spacing of sandwiched wires per layer (DBU), hard constraints of the
    /// decomposition ([`crate::masks_forbidden`]).
    pub forbidden: BTreeMap<String, Vec<crate::masks_forbidden::ForbiddenSpacing>>,
    /// Long-range separators per layer (DBU): shapes closer than this, not already a hard pair,
    /// prefer opposite masks (colour balance; never forced, see [`crate::masks_decomp`] step 4).
    pub long_range: BTreeMap<String, i32>,
    /// Prioritised separator bands per layer ([`crate::masks_sep`]): soft pairs at several
    /// distances, each band at its priority. The `long_range` pairs, where given too, join them
    /// at priority 0 (the strongest).
    pub separators: BTreeMap<String, Vec<crate::masks_sep::Separator>>,
    /// Colour-balance rules per layer, stepped over the die area (step 5 of
    /// [`crate::masks_decomp`]).
    pub balance: BTreeMap<String, Vec<crate::masks_decomp::BalanceRule>>,
    /// Fill shapes on the two-mask layers take part in the decomposition as free shapes (no
    /// anchor, their own net), so the balance step colours them too; their masks are written back.
    pub colour_fill: bool,
    /// Power-grid layers whose special-wire shapes all take ONE mask (a kit's same-colour power
    /// stripes) instead of each its own track's: every uncoloured special shape on the layer takes
    /// it, whatever its fit (a track of another mask, between tracks, across several, the wrong
    /// way). Pre-coloured shapes are kept, and reported where they differ. Nothing is forced past a
    /// rule: the same-mask check after the pass reports any spacing the choice breaks.
    pub special_same_mask: BTreeMap<String, u8>,
    /// Two-mask layers on which the cell library leaves its own metal uncoloured (in the cell LEF
    /// AND the cell layout), for whoever places the cells to colour: each such box joins the
    /// decomposition as a free shape, one piece of metal with a wire landing on it, and its mask is
    /// returned ([`ColourReport::cell_masks`]), as the database has no mask per placed box. Never
    /// guessed for a layer not named here: a LEF may leave out a mask its layout has.
    pub colour_cell_metal: BTreeSet<String>,
}

/// What [`colour_masks`] did.
#[derive(Debug, Clone, Default)]
pub struct ColourReport {
    pub layers: Vec<MaskLayer>,
    /// Layers whose tracks carry no DEF mask (mask 1 assumed on each pattern's first track).
    pub unmasked_tracks: Vec<String>,
    pub nets_checked: usize,
    pub nets_recoloured: usize,
    /// Special-wire shapes (power grid) given their track's mask by [`colour_special_nets`].
    pub special_coloured: usize,
    /// Special vias whose landing metal took the mask of the coloured shape holding it.
    pub special_vias_coloured: usize,
    /// Shapes on multi-mask layers after the pass, and how many carry a mask.
    pub shapes: usize,
    pub coloured: usize,
    pub findings: Vec<Finding>,
    /// What the decomposition stage did, per layer.
    pub decomposition: BTreeMap<String, DecompStats>,
    /// Cell pin and obstruction boxes on multi-mask layers that the cell LEF gives no mask: the
    /// pass cannot hold the routing to their colour (the layout check sees them on the
    /// uncoloured target).
    pub cell_metal_unmasked: usize,
    /// The masks given to uncoloured cell metal ([`ColourOptions::colour_cell_metal`]), to be drawn
    /// over it in the layout ([`crate::gds::write_gds_covered`]).
    pub cell_masks: Vec<CellMask>,
}

/// One box of cell metal, as placed, and the mask it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellMask {
    pub layer: String,
    pub mask: u8,
    pub rect: [i32; 4],
}

/// The cover file: one `LAYER MASK X0 Y0 X1 Y1` line per box (DBU), `#` comments.
#[must_use]
pub fn write_cell_masks(cells: &[CellMask]) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("# masks of cell metal the library leaves uncoloured: LAYER MASK X0 Y0 X1 Y1 (DBU)\n");
    for c in cells {
        let [x0, y0, x1, y1] = c.rect;
        let _ = writeln!(out, "{} {} {x0} {y0} {x1} {y1}", c.layer, c.mask);
    }
    out
}

/// Read what [`write_cell_masks`] writes; a line that is not one is an error naming it.
pub fn parse_cell_masks(text: &str) -> std::result::Result<Vec<CellMask>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let w: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
        if w.is_empty() {
            continue;
        }
        let bad = || format!("cell masks line {}: want LAYER MASK X0 Y0 X1 Y1, got {line:?}", n + 1);
        let [layer, mask, coords @ ..] = &w[..] else { return Err(bad()) };
        let mask: u8 = mask.parse().ok().filter(|m| (1..=3).contains(m)).ok_or_else(bad)?;
        let v: Vec<i32> = coords.iter().map(|c| c.parse()).collect::<std::result::Result<_, _>>().map_err(|_| bad())?;
        let rect: [i32; 4] = v.try_into().map_err(|_| bad())?;
        if rect[0] >= rect[2] || rect[1] >= rect[3] {
            return Err(bad());
        }
        out.push(CellMask { layer: (*layer).to_string(), mask, rect });
    }
    Ok(out)
}

/// One layer's decomposition, counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecompStats {
    pub polygons: usize,
    pub components: usize,
    pub flipped: usize,
    pub odd_components: usize,
    pub anchor_conflicts: usize,
    pub anchors: usize,
    /// Hard pairs only a line-end window made (not already a same-mask spacing pair).
    pub eol_pairs: usize,
    /// Hard pairs only a forbidden-spacing rule made (not already one of the pairs above).
    pub forbidden_pairs: usize,
    /// Forbidden-spacing pairs left out: with the pairs above and the anchors, two masks cannot hold them.
    pub forbidden_left: usize,
    /// Long-range (soft) pairs, how many end on opposite masks, and the free components they flipped.
    pub soft_pairs: usize,
    pub soft_met: usize,
    pub soft_flips: usize,
    /// Per separator priority: (pairs given, pairs on opposite masks).
    pub soft_by_priority: BTreeMap<u8, (usize, usize)>,
    /// Per balance rule: windows measured, outside the range before and after the balance step.
    pub balance: Vec<(usize, usize, usize)>,
    pub balance_flips: usize,
    /// Fill shapes that took part ([`ColourOptions::colour_fill`]), and how many changed mask.
    pub fills: usize,
    pub fills_changed: usize,
}

/// The shapes left uncoloured on a multi-mask layer after the pass (routed and special wires,
/// via landings, block pins: everything [`check_block`] collects). The tapeout gate refuses a
/// design with any (`color-masks --require-coloured`): a multi-patterned layer is written to its
/// masks only through the colours, so an uncoloured shape has no mask to go to. Cell metal is
/// the cell library's and is checked on the final layout (`check-gds-layers`).
pub fn uncoloured(rep: &ColourReport) -> Vec<&Finding> {
    rep.findings.iter().filter(|f| matches!(f, Finding::Uncoloured { .. })).collect()
}

/// [`MaskLayer::order`] for `tracks`: every distinct centreline in increasing order when there are
/// several patterns and none carries a DEF mask (`MASK` or `SAMEMASK`); empty otherwise.
#[must_use]
pub fn unmasked_order(tracks: &[TrackPattern]) -> Vec<i32> {
    if tracks.len() < 2 || tracks.iter().any(|t| t.first_mask != 0 || t.same_mask) {
        return Vec::new();
    }
    let mut v: Vec<i32> = tracks
        .iter()
        .filter(|p| p.step > 0 && p.count > 0)
        .flat_map(|p| (0..p.count).map(move |k| (p.origin as i64 + k as i64 * p.step as i64) as i32))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The block's multi-mask routing layers and their track grids.
pub fn mask_layers(db: &Db, opts: &ColourOptions) -> Result<Vec<MaskLayer>> {
    let mut out = Vec::new();
    for (name, dir) in db.layers_with_direction()? {
        if db.layer_get_type(&name)? != "ROUTING" || db.layer_get_num_masks(&name) < 2 {
            continue;
        }
        let horizontal = dir == "HORIZONTAL";
        let (px, py) = db.track_patterns(&name)?;
        let (mx, my) = db.track_pattern_masks(&name)?;
        let (pats, masks) = if horizontal { (py, my) } else { (px, mx) };
        let tracks: Vec<TrackPattern> = pats
            .iter()
            .enumerate()
            .map(|(k, &(origin, count, step))| {
                let m = masks.get(k).copied().unwrap_or_default();
                TrackPattern { origin, count, step, first_mask: m.first_mask, same_mask: m.same_mask }
            })
            .collect();
        // odb drops the SAMEMASK forms of LEF58 spacing, so they come from the tech LEF
        // through `same_mask_rules`; the option overrides both. Without either, the base rule: a
        // layer with a spacing table and no plain SPACING reads 0 there, so its table at minimum
        // width and no parallel run stands in.
        let lef58 = opts.same_mask_rules.get(&name).and_then(SameMaskRules::min_spacing);
        let dbu = f64::from(db.dbu_per_micron());
        let rules = if opts.same_mask_spacing.contains_key(&name) {
            None
        } else {
            let mut rules = opts.same_mask_rules.get(&name).map(|r| SameMaskRulesDbu::from_um(r, dbu));
            // JOINTCORNERSPACING: odb keeps only the raw text, on the layer
            let (jc, jc_nc) = crate::joint_corner::rules_from_properties(&db.layer_string_properties(&name), dbu);
            let (eol, eol_nc) = crate::masks_check::eol_spacing_rules(db, &name, opts.eol_within, opts.eol_two_sides);
            if !eol.is_empty() || !eol_nc.is_empty() {
                let r = rules.get_or_insert_with(SameMaskRulesDbu::default);
                r.eol_spacing = eol;
                r.not_checked.extend(eol_nc);
            }
            if !jc.is_empty() || !jc_nc.is_empty() {
                let r = rules.get_or_insert_with(SameMaskRulesDbu::default);
                r.joint_corner = jc;
                r.not_checked.extend(jc_nc);
            }
            rules
        };
        let (spacing, spacing_source) = match (opts.same_mask_spacing.get(&name), lef58) {
            (Some(&s), _) => (s, SpacingSource::Option),
            (None, Some(um)) => ((um * dbu).round() as i32, SpacingSource::Lef58SameMask),
            (None, None) => {
                let base = match db.layer_get_spacing(&name) {
                    0 => db.layer_find_v55_spacing(&name, db.layer_get_width(&name) as i32, 0).unwrap_or(0),
                    s => s,
                };
                (base, SpacingSource::BaseSpacing)
            }
        };
        out.push(MaskLayer {
            number: db.layer_get_number(&name) as i64,
            num_masks: db.layer_get_num_masks(&name).min(3) as u8,
            horizontal,
            order: unmasked_order(&tracks),
            tracks,
            same_mask_spacing: spacing,
            spacing_source,
            rules,
            name,
        });
    }
    Ok(out)
}

/// Colour every regular net's wires on the multi-mask layers by track parity, write the colours
/// back, then check the result. One stage per step, in order.
pub fn colour_masks(db: &mut Db, opts: &ColourOptions) -> Result<ColourReport> {
    let mut rep = ColourReport { layers: mask_layers(db, opts)?, ..ColourReport::default() };
    if rep.layers.is_empty() {
        return Ok(rep);
    }
    rep.unmasked_tracks = rep
        .layers
        .iter()
        .filter(|l| l.tracks.iter().all(|t| t.first_mask == 0))
        .map(|l| l.name.clone())
        .collect();
    let by_name: BTreeMap<String, MaskLayer> = rep.layers.iter().map(|l| (l.name.clone(), l.clone())).collect();
    for (name, &m) in &opts.special_same_mask {
        let Some(layer) = by_name.get(name) else {
            return Err(crate::Error::Odb(format!("special same mask: {name} is not a multi-mask layer")));
        };
        if m == 0 || m > layer.num_masks {
            return Err(crate::Error::Odb(format!("special same mask: {name} has masks 1..={}, not {m}", layer.num_masks)));
        }
    }
    for name in &opts.colour_cell_metal {
        if by_name.get(name).is_none_or(|l| l.num_masks != 2) {
            return Err(crate::Error::Odb(format!("colour cell metal: {name} is not a two-mask layer")));
        }
    }
    // The colours the design came in with: the decomposition never flips them.
    let anchors = if opts.check_only || opts.parity_only { Anchors::default() } else { precoloured(db, &by_name)? };
    for net in db.block_get_nets() {
        if db.net_is_special(&net) {
            continue;
        }
        let recs = db.net_wire_decode(&net)?;
        if recs.is_empty() {
            continue;
        }
        rep.nets_checked += 1;
        if !opts.check_only {
            colour_net(db, &net, &recs, &by_name, &mut rep)?;
        }
    }
    if !opts.check_only {
        colour_special_nets(db, &by_name, &opts.special_same_mask, &mut rep)?;
        if !opts.parity_only {
            decompose_block(db, &by_name, &anchors, opts, &mut rep)?;
        }
    }
    check_block(db, &by_name, opts, &mut rep)?;
    Ok(rep)
}

/// Stage: plan, re-encode, write back and verify one net.
fn colour_net(
    db: &mut Db,
    net: &str,
    recs: &[String],
    layers: &BTreeMap<String, MaskLayer>,
    rep: &mut ColourReport,
) -> Result<()> {
    let wire_type = recs[0].strip_prefix("T|").unwrap_or("");
    let parsed = match parse_records(&recs[1..]) {
        Ok(p) => p,
        Err(why) => {
            rep.findings.push(Finding::NotRewritten { net: net.into(), why });
            return Ok(());
        }
    };
    let state = db.net_wire_decode_masks(net)?;
    let state = &state[1.min(state.len())..];
    let plan = plan_net(net, layers, &parsed, state, &mut rep.findings);
    write_net_plan(db, net, wire_type, &parsed, state, &plan, rep)
}

/// Write `plan` into `net`'s wire, verified: the wire's geometry must not change, else the old
/// wire is restored and the net reported. Counts the net as recoloured when written.
fn write_net_plan(
    db: &mut Db,
    net: &str,
    wire_type: &str,
    parsed: &[WireRec],
    state: &[WireMaskState],
    plan: &NetPlan,
    rep: &mut ColourReport,
) -> Result<()> {
    if !plan.changed {
        return Ok(());
    }
    if wire_type != "ROUTED" {
        let why = format!("{wire_type} wire (only ROUTED wires are re-encoded)");
        rep.findings.push(Finding::NotRewritten { net: net.into(), why });
        return Ok(());
    }
    let keep = NetPlan {
        color: state.iter().map(|s| s.color).collect(),
        via: state.iter().map(|s| s.via).collect(),
        changed: false,
    };
    let (ops, names, old_ops, old_names) = match (encode_ops(parsed, plan), encode_ops(parsed, &keep)) {
        (Ok((o, n)), Ok((oo, on))) => (o, n, oo, on),
        (Err(why), _) | (_, Err(why)) => {
            rep.findings.push(Finding::NotRewritten { net: net.into(), why });
            return Ok(());
        }
    };
    let mut before = db.net_wire_boxes(net);
    before.sort_by_key(|b| (b.layer, b.x0, b.y0, b.x1, b.y1, b.from_via));
    db.net_write_wire(net, &ops, &names)?;
    let mut after = db.net_wire_boxes(net);
    after.sort_by_key(|b| (b.layer, b.x0, b.y0, b.x1, b.y1, b.from_via));
    if after != before {
        // Undo: the re-encoded wire must have exactly the old geometry.
        db.net_write_wire(net, &old_ops, &old_names)?;
        let why = "re-encoding changed the wire's geometry; the original wire was restored".to_string();
        rep.findings.push(Finding::NotRewritten { net: net.into(), why });
        return Ok(());
    }
    rep.nets_recoloured += 1;
    Ok(())
}

/// Stage: give power-grid shapes (special wires: followpins, straps) on multi-mask layers their
/// track's mask. The pdn engine is a transcription of a reference that colours nothing, so the
/// colours are this add-on's. Policy, shape by shape (vias are not special boxes here):
/// - on a layer of [`ColourOptions::special_same_mask`] (same-colour stripes): an uncoloured shape
///   takes that mask whatever its fit; a pre-coloured one is kept and reported where it differs
///   (`track` in the finding is the mask asked for); none of the rules below apply;
/// - pre-coloured: kept; a single-track shape on a track of another mask is reported;
/// - [`SpecialFit::Track`]: takes the track's mask;
/// - off-track, multi-track and wrong-way shapes are reported and never forced: no single track
///   names their mask;
/// - a via's landing metal (bottom or top) on a multi-mask layer takes the mask of the same net's
///   coloured shapes that wholly contain it, when they agree; a pre-coloured landing that differs
///   is reported and kept; any other landing is left uncoloured (reported by [`check_block`]).
///   The cut's mask passes through.
///
/// Same-mask spacing to the neighbours is then checked by [`check_block`] with everything else.
fn colour_special_nets(
    db: &mut Db,
    layers: &BTreeMap<String, MaskLayer>,
    same_mask: &BTreeMap<String, u8>,
    rep: &mut ColourReport,
) -> Result<()> {
    let by_number: BTreeMap<i64, &MaskLayer> = layers.values().map(|l| (l.number, l)).collect();
    for b in db.special_boxes()? {
        let Some(layer) = by_number.get(&b.layer) else { continue };
        let r = b.rect;
        // A same-colour layer: one mask for every shape, the track's colour not consulted.
        if let Some(&m) = same_mask.get(&layer.name) {
            if b.mask == 0 {
                db.set_special_box_mask(&b.net, b.swire, b.sbox, m)?;
                rep.special_coloured += 1;
            } else if b.mask != m {
                let at = ((r[0] + r[2]) / 2, (r[1] + r[3]) / 2);
                rep.findings.push(Finding::PrecolouredMismatch { net: b.net.clone(), layer: layer.name.clone(), at, has: b.mask, track: m });
            }
            continue;
        }
        let fit = layer.special_fit(r);
        let centre = ((r[0] + r[2]) / 2, (r[1] + r[3]) / 2);
        let (net, name) = (b.net.clone(), layer.name.clone());
        match fit {
            SpecialFit::Track(t) if b.mask != 0 => {
                if t != b.mask {
                    rep.findings.push(Finding::PrecolouredMismatch { net, layer: name, at: centre, has: b.mask, track: t });
                }
            }
            _ if b.mask != 0 => {}
            SpecialFit::Track(t) => {
                db.set_special_box_mask(&b.net, b.swire, b.sbox, t)?;
                rep.special_coloured += 1;
            }
            SpecialFit::Off => rep.findings.push(Finding::OffTrack { net, layer: name, at: centre }),
            SpecialFit::Multi(n) => rep.findings.push(Finding::MultiTrack { net, layer: name, rect: r, tracks: n }),
            SpecialFit::WrongWay => {
                let (from, to) = if layer.horizontal {
                    ((centre.0, r[1]), (centre.0, r[3]))
                } else {
                    ((r[0], centre.1), (r[2], centre.1))
                };
                rep.findings.push(Finding::WrongWay { net, layer: name, from, to });
            }
        }
    }
    colour_special_vias(db, &by_number, rep)
}

/// Stage: a special via's landing metal takes the mask of the coloured shapes holding it.
fn colour_special_vias(db: &mut Db, by_number: &BTreeMap<i64, &MaskLayer>, rep: &mut ColourReport) -> Result<()> {
    let boxes = db.special_boxes()?;
    for v in db.special_vias()? {
        let mut masks = v.masks;
        for (slot, (num, rect)) in [(0, v.bottom), (2, v.top)] {
            let (Some(layer), Some(r)) = (by_number.get(&num), rect) else { continue };
            let holders: BTreeSet<u8> = boxes
                .iter()
                .filter(|b| b.net == v.net && b.layer == num && b.mask != 0)
                .filter(|b| b.rect[0] <= r[0] && b.rect[1] <= r[1] && b.rect[2] >= r[2] && b.rect[3] >= r[3])
                .map(|b| b.mask)
                .collect();
            let [m] = holders.iter().copied().collect::<Vec<_>>()[..] else { continue };
            if masks[slot] == 0 {
                masks[slot] = m;
            } else if masks[slot] != m {
                let at = ((r[0] + r[2]) / 2, (r[1] + r[3]) / 2);
                let (net, name) = (v.net.clone(), layer.name.clone());
                rep.findings.push(Finding::PrecolouredMismatch { net, layer: name, at, has: masks[slot], track: m });
            }
        }
        if masks != v.masks {
            db.set_special_via_masks(&v.net, v.swire, v.sbox, masks)?;
            rep.special_vias_coloured += 1;
        }
    }
    Ok(())
}

/// Stage: collect every shape on each multi-mask layer with its mask (routed wires, special
/// wires, block pins) and check it.
fn check_block(db: &Db, layers: &BTreeMap<String, MaskLayer>, opts: &ColourOptions, rep: &mut ColourReport) -> Result<()> {
    let by_number: BTreeMap<i64, &MaskLayer> = layers.values().map(|l| (l.number, l)).collect();
    let mut shapes = block_shapes(db, &by_number)?;
    // uncoloured cell metal: on the layers asked for with the mask it was given (none: reported as
    // any uncoloured shape is), elsewhere only counted
    let given: BTreeMap<(&str, [i32; 4]), u8> = rep.cell_masks.iter().map(|c| ((c.layer.as_str(), c.rect), c.mask)).collect();
    rep.cell_metal_unmasked = 0;
    for (num, mut s) in cell_metal(db, &by_number)?.1 {
        let name = &by_number[&num].name;
        if opts.colour_cell_metal.contains(name) {
            s.mask = given.get(&(name.as_str(), s.rect)).copied().unwrap_or(0);
            shapes.entry(num).or_default().push(s);
        } else {
            rep.cell_metal_unmasked += 1;
        }
    }
    for (num, v) in &shapes {
        let layer = by_number[num];
        rep.shapes += v.len();
        rep.coloured += v.iter().filter(|s| s.mask != 0).count();
        check_layer(layer, v, &mut rep.findings);
    }
    Ok(())
}

/// Every shape on the multi-mask layers, per layer number: routed wires (net order, box order),
/// then special wires, then block pins, then the cell metal the cell LEF colours (pin and
/// obstruction boxes with a `MASK`), all but the routed wires fixed. Cell metal is part of the
/// layer the mask is made from: a wire that lands on a pin is one piece of metal with it and
/// takes its mask, and every wire keeps the same-mask spacing to it. Cell metal the LEF leaves
/// uncoloured is not here: [`ColourOptions::colour_cell_metal`] says what becomes of it.
fn block_shapes(db: &Db, by_number: &BTreeMap<i64, &MaskLayer>) -> Result<BTreeMap<i64, Vec<MaskShape>>> {
    let mut shapes: BTreeMap<i64, Vec<MaskShape>> = BTreeMap::new();
    for net in db.block_get_nets() {
        if db.net_is_special(&net) {
            continue;
        }
        let boxes = db.net_wire_boxes(&net);
        let masks = db.net_wire_box_masks(&net)?;
        for (b, &m) in boxes.iter().zip(&masks) {
            if by_number.contains_key(&b.layer) {
                shapes.entry(b.layer).or_default().push(MaskShape {
                    net: net.clone(),
                    rect: [b.x0, b.y0, b.x1, b.y1],
                    mask: m,
                    fixed: false,
                });
            }
        }
    }
    let sw = db.swire_boxes()?;
    let swm = db.swire_box_masks()?;
    let swn = db.swire_box_nets()?;
    for ((b, &m), n) in sw.iter().zip(&swm).zip(&swn) {
        if by_number.contains_key(&b.0) {
            shapes.entry(b.0).or_default().push(MaskShape { net: n.clone(), rect: [b.1, b.2, b.3, b.4], mask: m, fixed: true });
        }
    }
    for t in db.block_get_b_terms() {
        let net = db.bterm_get_net(&t);
        for p in 0..db.num_bterm_get_b_pins(&t) {
            let boxes = db.bpin_layer_boxes(&t, p)?;
            let masks = db.bpin_layer_box_masks(&t, p)?;
            for (b, &m) in boxes.iter().zip(&masks) {
                if by_number.contains_key(&b.0) {
                    shapes.entry(b.0).or_default().push(MaskShape {
                        net: net.clone(),
                        rect: [b.1, b.2, b.3, b.4],
                        mask: m,
                        fixed: true,
                    });
                }
            }
        }
    }
    for c in cell_metal(db, by_number)?.0 {
        shapes.entry(c.0).or_default().push(c.1);
    }
    Ok(shapes)
}

/// The net name cell metal with no net (an obstruction, an unconnected pin) is grouped under.
pub const CELL_METAL: &str = "(cell metal)";

/// Cell metal on the multi-mask layers as fixed shapes, each with its layer number.
type CellShapes = Vec<(i64, MaskShape)>;

/// Cell metal on the multi-mask layers: the boxes the LEF colours, and those it leaves uncoloured.
/// ⛔ An uncoloured obstruction of a BLOCK is neither: it is a box over the whole block to keep wires
/// out, and colouring it would draw a plate over a memory that shorts every wire in it.
fn cell_metal(db: &Db, by_number: &BTreeMap<i64, &MaskLayer>) -> Result<(CellShapes, CellShapes)> {
    let (mut coloured, mut unmasked) = (Vec::new(), Vec::new());
    for c in db.inst_master_boxes()? {
        if !by_number.contains_key(&c.layer) || (c.keep_out && c.mask == 0) {
            continue;
        }
        let net = if c.net.is_empty() { CELL_METAL.to_string() } else { c.net };
        let to = if c.mask == 0 { &mut unmasked } else { &mut coloured };
        to.push((c.layer, MaskShape { net, rect: c.rect, mask: c.mask, fixed: true }));
    }
    Ok((coloured, unmasked))
}

// ---- stage: decomposition (constraint colouring over polygons) --------------------------------

/// Points where a routed net came in coloured: per (net, layer), each point and its mask.
#[derive(Debug, Clone, Default)]
pub struct Anchors {
    pub at: BTreeMap<(String, String), Vec<((i32, i32), u8)>>,
}

/// Walk a wire's records: for each record that carries a colour on a multi-mask layer, its
/// layer, the point that names its shape (a segment's end, a via's location, the centre of a
/// patch's own rectangle) and, for
/// a via, which digit (`Some(true)` bottom, `Some(false)` top). One walk shared by the anchor
/// collection and the recolouring, as [`plan_net`] walks them.
fn record_sites(recs: &[WireRec]) -> Vec<(usize, String, (i32, i32), Option<bool>)> {
    let mut out = Vec::new();
    let (mut layer, mut prev): (String, Option<(i32, i32)>) = (String::new(), None);
    for (i, r) in recs.iter().enumerate() {
        match r {
            WireRec::Path(l) => {
                layer = l.clone();
                prev = None;
            }
            WireRec::Point(x, y) | WireRec::PointExt(x, y, _) => {
                if prev.is_some() {
                    out.push((i, layer.clone(), (*x, *y), None));
                }
                prev = Some((*x, *y));
            }
            WireRec::Via { bottom, top, .. } => {
                if let Some(at) = prev {
                    out.push((i, bottom.clone(), at, Some(true)));
                    out.push((i, top.clone(), at, Some(false)));
                }
                layer = if *bottom == layer { top.clone() } else { bottom.clone() };
            }
            WireRec::Rect(x0, y0, x1, y1) => {
                // named by the point, it would take the mask of whatever shape holds the point (a
                // neighbouring wire of the net), not its own
                if let Some(p) = prev {
                    out.push((i, layer.clone(), patch_centre(p, (*x0, *y0, *x1, *y1)), None));
                }
            }
            WireRec::Rule | WireRec::End | WireRec::Other(_) => {}
        }
    }
    out
}

/// The pre-colours of every routed net, before this pass colours anything.
fn precoloured(db: &Db, layers: &BTreeMap<String, MaskLayer>) -> Result<Anchors> {
    let mut a = Anchors::default();
    for net in db.block_get_nets() {
        if db.net_is_special(&net) {
            continue;
        }
        let recs = db.net_wire_decode(&net)?;
        let Ok(parsed) = parse_records(recs.get(1..).unwrap_or(&[])) else { continue };
        let state = db.net_wire_decode_masks(&net)?;
        let state = &state[1.min(state.len())..];
        for (i, layer, at, digit) in record_sites(&parsed) {
            if !layers.contains_key(&layer) {
                continue;
            }
            let st = state.get(i).copied().unwrap_or_default();
            let m = match digit {
                None => st.color.unwrap_or(0),
                Some(true) => st.via.map_or(0, |v| v.bottom),
                Some(false) => st.via.map_or(0, |v| v.top),
            };
            if m != 0 {
                a.at.entry((net.clone(), layer)).or_default().push((at, m));
            }
        }
    }
    Ok(a)
}

/// Shape pairs on `layer` that would break a same-mask rule if they shared a mask: the check's
/// own predicate ([`check_layer`]), so the colouring and the check agree on what conflicts.
#[must_use]
pub fn hard_pairs(layer: &MaskLayer, shapes: &[MaskShape]) -> Vec<(usize, usize)> {
    let rules = layer.rules.as_ref().filter(|r| r.has_checked_rules());
    let radius = rules.map_or(0, SameMaskRulesDbu::max_required).max(layer.same_mask_spacing);
    conflict_edges(shapes, radius)
        .into_iter()
        .filter(|&(i, j, g2)| {
            let required = match rules {
                Some(r) => match r.required(&shapes[i].rect, &shapes[j].rect) {
                    Some((x, _)) => x,
                    None => return false,
                },
                None => layer.same_mask_spacing,
            };
            g2 < (required as i64) * (required as i64)
        })
        .map(|(i, j, _)| (i, j))
        .collect()
}

/// Decompose every two-mask layer and rewrite the nets whose polygons changed mask.
fn decompose_block(
    db: &mut Db,
    layers: &BTreeMap<String, MaskLayer>,
    anchors: &Anchors,
    opts: &ColourOptions,
    rep: &mut ColourReport,
) -> Result<()> {
    let (eol_windows, long_range, separators) = (&opts.eol_windows, &opts.long_range, &opts.separators);
    let die = vyges_layout::geom::Rect {
        x0: db.block_get_die_area_x_min(),
        y0: db.block_get_die_area_y_min(),
        x1: db.block_get_die_area_x_max(),
        y1: db.block_get_die_area_y_max(),
    };
    let by_number: BTreeMap<i64, &MaskLayer> = layers.values().map(|l| (l.number, l)).collect();
    let mut shapes = block_shapes(db, &by_number)?;
    // fill as free shapes of their own net, in odb's fill order; `fill_at[layer]` maps each one
    // back to its fill index. Only when every fill has a tech layer, so the order is odb's.
    let mut fill_at: BTreeMap<i64, Vec<(usize, usize)>> = BTreeMap::new();
    let fills = if opts.colour_fill { db.fill_rects()? } else { Vec::new() };
    let fill_order_ok = fills.len() == db.num_fills()?;
    if opts.colour_fill && !fill_order_ok {
        rep.findings.push(Finding::NotRewritten { net: FILL.to_string(), why: "a fill without a tech layer: fill order unknown, fill left as it is".to_string() });
    }
    if fill_order_ok {
        for (i, f) in fills.iter().enumerate() {
            if by_number.get(&f.layer).is_some_and(|l| l.num_masks == 2) {
                let v = shapes.entry(f.layer).or_default();
                fill_at.entry(f.layer).or_default().push((v.len(), i));
                v.push(MaskShape { net: FILL.to_string(), rect: f.rect, mask: f.mask, fixed: false });
            }
        }
    }
    // uncoloured cell metal on the layers asked for, as free shapes seeded with their track's mask
    // (a preference, as a wire's is); `cell_at[layer]` is where they start, to the end of the list
    let mut cell_at: BTreeMap<i64, usize> = BTreeMap::new();
    for (num, mut s) in cell_metal(db, &by_number)?.1 {
        let layer = by_number[&num];
        if !opts.colour_cell_metal.contains(&layer.name) {
            continue;
        }
        if let SpecialFit::Track(m) = layer.special_fit(s.rect) {
            s.mask = m;
        }
        s.fixed = false;
        let v = shapes.entry(num).or_default();
        cell_at.entry(num).or_insert(v.len());
        v.push(s);
    }
    let mut fill_mask: Vec<u8> = fills.iter().map(|f| f.mask).collect();
    // per net: (layer, rect, mask) of every shape the decomposition placed
    let mut placed: BTreeMap<String, Vec<(String, [i32; 4], u8)>> = BTreeMap::new();
    let mut touched: BTreeSet<String> = BTreeSet::new();
    for (num, v) in &shapes {
        let layer = by_number[num];
        if layer.num_masks != 2 {
            continue;
        }
        let cells_from = cell_at.get(num).copied().unwrap_or(v.len());
        let anchored: Vec<bool> = v
            .iter()
            .enumerate()
            .map(|(k, s)| {
                (s.fixed && s.mask != 0)
                    || k < cells_from && anchors.at.get(&(s.net.clone(), layer.name.clone())).is_some_and(|pts| {
                        pts.iter().any(|&((x, y), m)| m == s.mask && s.rect[0] <= x && x <= s.rect[2] && s.rect[1] <= y && y <= s.rect[3])
                    })
            })
            .collect();
        let mut pairs = hard_pairs(layer, v);
        let eol = crate::masks_decomp::eol_pairs(v, eol_windows.get(&layer.name).map_or(&[][..], Vec::as_slice));
        let eol_only = eol.iter().filter(|p| pairs.binary_search(p).is_err()).count();
        pairs.extend(eol);
        pairs.sort_unstable();
        pairs.dedup();
        let fs = crate::masks_forbidden::forbidden_pairs(v, opts.forbidden.get(&layer.name).map_or(&[][..], Vec::as_slice));
        let fs: Vec<(usize, usize)> = fs.into_iter().filter(|p| pairs.binary_search(p).is_err()).collect();
        let (fs, fs_left) = crate::masks_forbidden::admit(v, &pairs, &anchored, &fs);
        let fs_only = fs.len();
        pairs.extend(fs);
        pairs.sort_unstable();
        pairs.dedup();
        let mut soft: Vec<(usize, usize, u8)> = match long_range.get(&layer.name) {
            Some(&r) => conflict_edges(v, r).into_iter().map(|(i, j, _)| (i, j, 0)).collect(),
            None => Vec::new(),
        };
        if let Some(seps) = separators.get(&layer.name) {
            soft.extend(crate::masks_sep::separator_pairs(v, seps));
        }
        soft.retain(|&(i, j, _)| pairs.binary_search(&(i, j)).is_err());
        let targets: Vec<crate::masks_decomp::WindowTarget> =
            opts.balance.get(&layer.name).map_or_else(Vec::new, |rs| rs.iter().map(|r| r.over(&die)).collect());
        let d = crate::masks_decomp::decompose_goals(v, &pairs, &soft, &targets, &anchored);
        for c in &d.anchor_conflicts {
            rep.findings.push(Finding::AnchorConflict {
                layer: layer.name.clone(),
                shapes: c.iter().map(|&k| (v[k].net.clone(), v[k].rect)).collect(),
            });
        }
        rep.decomposition.insert(layer.name.clone(), DecompStats {
            polygons: d.polygons,
            components: d.components,
            flipped: d.flipped,
            odd_components: d.odd_components,
            anchor_conflicts: d.anchor_conflicts.len(),
            anchors: anchored.iter().filter(|&&a| a).count(),
            eol_pairs: eol_only,
            forbidden_pairs: fs_only,
            forbidden_left: fs_left,
            soft_pairs: d.soft_pairs,
            soft_met: d.soft_met,
            soft_flips: d.soft_flips,
            soft_by_priority: d.soft_by_priority.clone(),
            balance: d.balance.clone(),
            balance_flips: d.balance_flips,
            fills: fill_at.get(num).map_or(0, Vec::len),
            fills_changed: fill_at.get(num).map_or(0, |fs| fs.iter().filter(|&&(k, _)| d.mask[k].is_some_and(|m| m != v[k].mask)).count()),
        });
        for &(k, i) in fill_at.get(num).map_or(&[][..], Vec::as_slice) {
            if let Some(m) = d.mask[k] {
                fill_mask[i] = m;
            }
        }
        for (k, s) in v.iter().enumerate().skip(cells_from) {
            let mask = d.mask[k].unwrap_or(s.mask);
            if mask != 0 {
                rep.cell_masks.push(CellMask { layer: layer.name.clone(), mask, rect: s.rect });
            }
        }
        for (k, m) in d.mask.iter().enumerate().take(cells_from) {
            let Some(m) = *m else { continue };
            if v[k].fixed || v[k].net == FILL {
                continue;
            }
            placed.entry(v[k].net.clone()).or_default().push((layer.name.clone(), v[k].rect, m));
            if m != v[k].mask {
                touched.insert(v[k].net.clone());
            }
        }
    }
    for net in touched {
        let recs = db.net_wire_decode(&net)?;
        let wire_type = recs.first().and_then(|r| r.strip_prefix("T|")).unwrap_or("").to_string();
        let parsed = match parse_records(recs.get(1..).unwrap_or(&[])) {
            Ok(p) => p,
            Err(why) => {
                rep.findings.push(Finding::NotRewritten { net: net.clone(), why });
                continue;
            }
        };
        let state = db.net_wire_decode_masks(&net)?;
        let state = state[1.min(state.len())..].to_vec();
        let at = |layer: &str, (x, y): (i32, i32)| -> Option<u8> {
            placed.get(&net)?.iter().find(|(l, r, _)| l == layer && r[0] <= x && x <= r[2] && r[1] <= y && y <= r[3]).map(|t| t.2)
        };
        let plan = plan_recolour(&parsed, &state, at);
        write_net_plan(db, &net, &wire_type, &parsed, &state, &plan, rep)?;
    }
    if fill_order_ok && fills.iter().zip(&fill_mask).any(|(f, &m)| f.mask != m) {
        write_fill_masks(db, &fills, &fill_mask)?;
    }
    Ok(())
}

/// The net name fill shapes take in the decomposition.
pub const FILL: &str = "(fill)";

/// Rewrite every fill with its new mask, in the same order, keeping its layer and OPC flag: odb
/// has no mask setter on a fill, so the fill is made again.
fn write_fill_masks(db: &mut Db, fills: &[FillRect], masks: &[u8]) -> Result<()> {
    let keep: Vec<(bool, String)> = (0..fills.len()).map(|i| (db.fill_needs_o_p_c(i), db.fill_get_tech_layer(i))).collect();
    db.clear_fills()?;
    // made last to first: odb hands the freed table slots back last-freed first, so this puts each
    // fill back at its own index and `getFills()` keeps its order (pinned by a test)
    for ((f, &m), (opc, layer)) in fills.iter().zip(masks).zip(keep).rev() {
        db.create_fill(opc, u32::from(m), &layer, f.rect[0], f.rect[1], f.rect[2], f.rect[3])?;
    }
    Ok(())
}

/// The colours one net's wire should carry after the decomposition: each record's metal (or
/// via digit) takes the mask `at` gives the shape at its site; where `at` gives none, the record
/// keeps what it has.
pub fn plan_recolour(recs: &[WireRec], state: &[WireMaskState], at: impl Fn(&str, (i32, i32)) -> Option<u8>) -> NetPlan {
    let mut plan = NetPlan {
        color: state.iter().map(|s| s.color).collect(),
        via: state.iter().map(|s| s.via).collect(),
        changed: false,
    };
    for (i, layer, p, digit) in record_sites(recs) {
        let Some(m) = at(&layer, p) else { continue };
        match digit {
            None => {
                if plan.color.get(i).copied().flatten() != Some(m) && i < plan.color.len() {
                    plan.color[i] = Some(m);
                    plan.changed = true;
                }
            }
            Some(bottom) => {
                if i >= plan.via.len() {
                    continue;
                }
                let mut v = plan.via[i].unwrap_or_default();
                let d = if bottom { &mut v.bottom } else { &mut v.top };
                if *d != m {
                    *d = m;
                    plan.via[i] = Some(v);
                    plan.changed = true;
                }
            }
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(horizontal: bool, tracks: Vec<TrackPattern>) -> MaskLayer {
        MaskLayer { name: "M1".into(), number: 1, num_masks: 2, horizontal, order: unmasked_order(&tracks), tracks, same_mask_spacing: 60,
                    spacing_source: SpacingSource::Option, rules: None }
    }

    fn pat(origin: i32, count: i32, step: i32, first_mask: u8, same_mask: bool) -> TrackPattern {
        TrackPattern { origin, count, step, first_mask, same_mask }
    }

    /// Rule (a patch takes its own shape's mask): a RECT record is offset from the path's point
    /// and need not cover it. The net's wire on one track ends at
    /// (5000, 1000); a patch RECT ( 20 62 90 98 ) from that point lies on the next track up,
    /// inside a wire the decomposition put on the other mask. The patch takes that wire's mask
    /// (2), not the mask of the wire holding its anchor point (1).
    #[test]
    fn a_patch_takes_the_mask_of_its_own_rectangle() {
        let recs = vec![
            WireRec::Path("M2".into()),
            WireRec::Point(4600, 1000),
            WireRec::Point(5000, 1000),
            WireRec::Path("M2".into()),
            WireRec::Point(4940, 1080),
            WireRec::Point(5300, 1080),
            WireRec::Path("M2".into()),
            WireRec::Point(5000, 1000),
            WireRec::Rect(20, 62, 90, 98),
        ];
        let state = vec![WireMaskState::default(); recs.len()];
        // the decomposition's placement: lower track on mask 1, upper track and the patch on 2
        let placed = [([4582, 982, 5018, 1018], 1u8), ([4922, 1062, 5318, 1098], 2), ([5020, 1062, 5090, 1098], 2)];
        let at = |l: &str, (x, y): (i32, i32)| -> Option<u8> {
            (l == "M2").then(|| placed.iter().find(|(r, _)| r[0] <= x && x <= r[2] && r[1] <= y && y <= r[3]).map(|t| t.1)).flatten()
        };
        let plan = plan_recolour(&recs, &state, at);
        assert_eq!(plan.color[8], Some(2), "the patch");
        assert_eq!((plan.color[2], plan.color[5]), (Some(1), Some(2)), "the two wires");
    }

    /// Same-mask shape rules see one mask's shapes as a layer of their own: a forbidden gap with a
    /// third wire of the SAME mask in it is a marker; with the third wire on the other mask the
    /// pair has nothing between them on their mask, so no marker.
    #[test]
    fn shape_rules_run_per_mask() {
        let mut rules = vyges_loom::lef58_samemask::SameMaskRules::default();
        rules.read_property("LEF58_FORBIDDENSPACING", "FORBIDDENSPACING 0.2 0.3 SAMEMASK WIDTH 0.1 PRL 0.15 TWOEDGES 0.25 ;");
        let mut l = layer(true, vec![pat(50, 40, 100, 1, false)]);
        l.rules = Some(SameMaskRulesDbu::from_um(&rules, 1000.0));
        let wire = |n: &str, y: i32, m: u8| sh(n, [0, y - 25, 1000, y + 25], m);
        // d, a, c, b, e as in the reference oracle, all mask 1; then c moved to mask 2
        let one = vec![wire("d", 850, 1), wire("a", 1050, 1), wire("c", 1250, 1), wire("b", 1350, 1), wire("e", 1550, 1)];
        let mut f = Vec::new();
        check_layer(&l, &one, &mut f);
        let fs: Vec<&Finding> = f.iter().filter(|x| x.kind() == "forbidden_spacing").collect();
        assert_eq!(fs.len(), 2, "{f:?}");
        let mut two = one.clone();
        two[2].mask = 2;
        let mut f = Vec::new();
        check_layer(&l, &two, &mut f);
        assert!(!f.iter().any(|x| x.kind() == "forbidden_spacing"), "{f:?}");
    }

    /// A special-wire rectangle takes a track's mask only when it runs the preferred direction,
    /// its centreline is a track, and it reaches no other track centreline (closed interval: an
    /// edge on a neighbour's centreline reaches it).
    #[test]
    fn a_special_shape_fits_one_track_or_none() {
        let h = layer(true, vec![pat(50, 20, 100, 1, false)]);
        assert_eq!(h.tracks_within(25, 75), 1);
        assert_eq!(h.tracks_within(50, 150), 2);
        assert_eq!(h.tracks_within(51, 149), 0);
        assert_eq!(h.tracks_within(-500, 5000), 20, "clipped to the pattern");
        assert_eq!(h.special_fit([0, 325, 1000, 375]), SpecialFit::Track(2));
        assert_eq!(h.special_fit([0, 75, 1000, 125]), SpecialFit::Off, "between tracks");
        assert_eq!(h.special_fit([0, 325, 1000, 376]), SpecialFit::Off, "odd span: centre off the grid, not rounded onto y = 350");
        assert_eq!(h.special_fit([0, 425, 1000, 675]), SpecialFit::Multi(3));
        assert_eq!(h.special_fit([0, 250, 1000, 450]), SpecialFit::Multi(3), "edges on neighbours count");
        assert_eq!(h.special_fit([0, 325, 49, 375]), SpecialFit::WrongWay);
        assert_eq!(h.special_fit([0, 325, 50, 375]), SpecialFit::Track(2), "a square is not wrong-way");
        let v = layer(false, vec![pat(50, 20, 100, 2, false)]);
        assert_eq!(v.special_fit([1525, 0, 1575, 2000]), SpecialFit::Track(1));
        assert_eq!(v.special_fit([0, 325, 1000, 375]), SpecialFit::WrongWay);
    }

    /// DEF `TRACKS ... MASK n`: the first track has mask n and the masks then cycle; `SAMEMASK`
    /// keeps every track on mask n; no MASK starts at 1. Off the pattern is off-track.
    #[test]
    fn track_masks_follow_the_def_track_mask_rule() {
        let l = layer(true, vec![pat(50, 10, 100, 2, false)]);
        assert_eq!(l.track_at(50), TrackHit::On { pattern: 0, index: 0, mask: 2 });
        assert_eq!(l.track_at(150), TrackHit::On { pattern: 0, index: 1, mask: 1 });
        assert_eq!(l.track_at(250), TrackHit::On { pattern: 0, index: 2, mask: 2 });
        assert_eq!(l.track_at(100), TrackHit::Off, "between tracks");
        assert_eq!(l.track_at(1050), TrackHit::Off, "past the last track");
        assert_eq!(l.track_at(-50), TrackHit::Off, "before the first track");
        let same = layer(true, vec![pat(50, 10, 100, 2, true)]);
        assert_eq!(same.track_at(150), TrackHit::On { pattern: 0, index: 1, mask: 2 });
        let none = layer(true, vec![pat(50, 10, 100, 0, false)]);
        assert_eq!(none.track_at(50), TrackHit::On { pattern: 0, index: 0, mask: 1 });
        let three = MaskLayer { num_masks: 3, ..layer(true, vec![pat(0, 10, 10, 3, false)]) };
        let m: Vec<u8> = (0..5).map(|i| match three.track_at(i * 10) {
            TrackHit::On { mask, .. } => mask,
            TrackHit::Off => 0,
        }).collect();
        assert_eq!(m, vec![3, 1, 2, 3, 1], "three masks cycle from the first track's");
    }

    /// Rule: with several track patterns and no DEF mask on any — the non-uniform grid
    /// `make_tracks` lays for a LEF58_PITCH FIRSTLASTPITCH layer, one pattern per track of a row,
    /// each stepping a row height — the masks alternate over the tracks in coordinate order, all
    /// patterns together, so no two neighbouring tracks share a mask. Here a 200 row with three
    /// tracks at 20, 80, 140 and a first/last track on the row boundary (patterns 20, 80, 140,
    /// 200, each step 200): masks 1, 2, 1, 2, 1, 2 … up the rows. A DEF mask on any pattern keeps
    /// the DEF rule per pattern.
    #[test]
    fn unmasked_patterns_alternate_in_coordinate_order() {
        let rows = layer(true, vec![pat(20, 3, 200, 0, false), pat(80, 3, 200, 0, false), pat(140, 3, 200, 0, false), pat(200, 2, 200, 0, false)]);
        let at = |l: &MaskLayer, y: i32| match l.track_at(y) {
            TrackHit::On { mask, .. } => mask,
            TrackHit::Off => 0,
        };
        let ys = [20, 80, 140, 200, 220, 280, 340, 400, 420];
        assert_eq!(ys.map(|y| at(&rows, y)), [1, 2, 1, 2, 1, 2, 1, 2, 1]);
        assert_eq!(rows.track_at(80), TrackHit::On { pattern: 1, index: 0, mask: 2 }, "the pattern and index stay the pattern's own");
        assert_eq!(at(&rows, 100), 0, "between tracks");
        // a duplicated pattern (odb may hold one twice) counts each track once
        let twice = layer(true, vec![pat(0, 4, 100, 0, false), pat(0, 4, 100, 0, false)]);
        assert_eq!([0, 100, 200, 300].map(|y| at(&twice, y)), [1, 2, 1, 2]);
        // three masks cycle the same way
        let three = MaskLayer { num_masks: 3, ..rows.clone() };
        assert_eq!(ys.map(|y| at(&three, y)), [1, 2, 3, 1, 2, 3, 1, 2, 3]);
        // a DEF mask on one pattern: every pattern by the DEF rule, unmasked ones from 1
        let def = layer(true, vec![pat(20, 3, 200, 2, false), pat(80, 3, 200, 0, false)]);
        assert!(def.order.is_empty());
        assert_eq!([20, 220, 80, 280].map(|y| at(&def, y)), [2, 1, 1, 2]);
        // one pattern: its own count, as before
        assert!(layer(true, vec![pat(50, 10, 100, 0, false)]).order.is_empty());
    }

    fn st(c: Option<u8>) -> WireMaskState {
        WireMaskState { color: c, via: None }
    }

    /// A segment takes its track's mask; a pre-coloured one keeps its own (and a disagreement is
    /// reported); off-track and wrong-way segments are left uncoloured and reported.
    #[test]
    fn segments_take_their_tracks_mask_and_the_rest_is_reported() {
        let ml = layer(true, vec![pat(50, 10, 100, 1, false)]);
        let layers = BTreeMap::from([("M1".to_string(), ml)]);
        let recs = vec![
            WireRec::Path("M1".into()), WireRec::Point(0, 150), WireRec::Point(900, 150), // track 1: mask 2
            WireRec::Path("M1".into()), WireRec::Point(0, 250), WireRec::Point(900, 250), // pre-coloured 2, track mask 1
            WireRec::Path("M1".into()), WireRec::Point(0, 200), WireRec::Point(900, 200), // off-track
            WireRec::Path("M1".into()), WireRec::Point(0, 50), WireRec::Point(0, 350),    // wrong way
            WireRec::End,
        ];
        let mut state = vec![st(None); recs.len()];
        state[5] = st(Some(2));
        let mut f = Vec::new();
        let plan = plan_net("n", &layers, &recs, &state, &mut f);
        assert!(plan.changed);
        assert_eq!(plan.color[2], Some(2));
        assert_eq!(plan.color[5], Some(2), "kept");
        assert_eq!(plan.color[8], None);
        assert_eq!(plan.color[11], None);
        let kinds: Vec<&str> = f.iter().map(Finding::kind).collect();
        assert_eq!(kinds, vec!["precoloured_mismatch", "off_track", "wrong_way"]);
    }

    /// A via's metal digits take the track masks of the via point on each multi-mask layer it
    /// touches; its cut digit is left as it was.
    #[test]
    fn via_metal_digits_take_their_tracks_masks() {
        let h = MaskLayer { name: "M1".into(), ..layer(true, vec![pat(50, 10, 100, 1, false)]) };
        let v = MaskLayer { name: "M2".into(), number: 2, ..layer(false, vec![pat(50, 10, 100, 2, false)]) };
        let layers = BTreeMap::from([("M1".to_string(), h), ("M2".to_string(), v)]);
        let recs = vec![
            WireRec::Path("M1".into()),
            WireRec::Point(50, 150),
            WireRec::Point(150, 150),
            WireRec::Via { block: false, name: "V12".into(), bottom: "M1".into(), top: "M2".into() },
            WireRec::Point(150, 350),
            WireRec::End,
        ];
        let mut f = Vec::new();
        let plan = plan_net("n", &layers, &recs, &vec![st(None); recs.len()], &mut f);
        assert!(f.is_empty(), "{f:?}");
        // y 150 is M1 track 1 (mask 2); x 150 is M2 track 1 from first mask 2 (mask 1).
        assert_eq!(plan.via[3], Some(ViaMask { bottom: 2, cut: 0, top: 1 }));
        assert_eq!(plan.color[2], Some(2));
        assert_eq!(plan.color[4], Some(1), "the M2 segment after the via");
    }

    /// Rule (the parity stage names a patch by its own rectangle): an uncoloured patch takes the
    /// track parity of its own centre, not of the path's point it is offset from. As on the routed
    /// block: the point is on one track (y 50, mask 1), the patch on the next one up (y 150, mask 2).
    #[test]
    fn an_uncoloured_patch_takes_the_parity_of_its_own_centre() {
        let h = MaskLayer { name: "M1".into(), ..layer(true, vec![pat(50, 10, 100, 1, false)]) };
        let layers = BTreeMap::from([("M1".to_string(), h)]);
        let recs = vec![
            WireRec::Path("M1".into()),
            WireRec::Point(0, 50),
            WireRec::Point(100, 50),
            WireRec::Path("M1".into()),
            WireRec::Point(100, 50),
            WireRec::Rect(16, 84, 75, 116),
            WireRec::End,
        ];
        let mut f = Vec::new();
        let plan = plan_net("n", &layers, &recs, &vec![st(None); recs.len()], &mut f);
        assert!(f.is_empty(), "{f:?}");
        assert_eq!(plan.color[2], Some(1), "the wire on y 50");
        assert_eq!(plan.color[5], Some(2), "the patch centred on y 150");
    }

    /// The colour step assigns masks ONLY on the multi-mask routing layers. A via's cut digit, and
    /// the digit of any layer the tech marks single-mask, pass through exactly as the design (or
    /// the cell library) carried them: never assigned, never cleared. Here M2 is single-mask, so
    /// only the M1 digit is taken from its track.
    #[test]
    fn cut_and_single_mask_digits_pass_through_unchanged() {
        let h = MaskLayer { name: "M1".into(), ..layer(true, vec![pat(50, 10, 100, 1, false)]) };
        let layers = BTreeMap::from([("M1".to_string(), h)]);
        let recs = vec![
            WireRec::Path("M1".into()),
            WireRec::Point(50, 150),
            WireRec::Point(150, 150),
            WireRec::Via { block: false, name: "V12".into(), bottom: "M1".into(), top: "M2".into() },
            WireRec::Point(150, 350),
            WireRec::End,
        ];
        for carried in [ViaMask { bottom: 0, cut: 2, top: 0 }, ViaMask { bottom: 0, cut: 1, top: 2 }] {
            let mut state = vec![st(None); recs.len()];
            state[3].via = Some(carried);
            let mut f = Vec::new();
            let plan = plan_net("n", &layers, &recs, &state, &mut f);
            assert!(f.is_empty(), "{f:?}");
            let want = ViaMask { bottom: 2, ..carried };
            assert_eq!(plan.via[3], Some(want), "cut and single-mask top kept from {carried:?}");
        }
        // Nothing to assign and nothing carried: the via stays uncoloured on its single-mask side.
        let mut f = Vec::new();
        let plan = plan_net("n", &layers, &recs, &vec![st(None); recs.len()], &mut f);
        assert_eq!(plan.via[3], Some(ViaMask { bottom: 2, cut: 0, top: 0 }));
    }

    /// The re-encoded stream puts a metal colour op before EVERY coloured point (at b6cfa691 the
    /// decoder applies a metal colour to the next point or patch only) and writes the via colour
    /// only where it changes (a via colour is still state in the decoder).
    #[test]
    fn encoding_follows_the_decoders_colour_rules() {
        let recs = vec![
            WireRec::Path("M1".into()),
            WireRec::Point(0, 0),
            WireRec::Point(10, 0),
            WireRec::Point(20, 0),
            WireRec::Via { block: false, name: "V".into(), bottom: "M1".into(), top: "M2".into() },
            WireRec::Point(20, 10),
            WireRec::Path("M1".into()),
            WireRec::Rule,
            WireRec::Point(0, 5),
            WireRec::PointExt(5, 5, 7),
            WireRec::End,
        ];
        let mut plan = NetPlan { color: vec![None; recs.len()], via: vec![None; recs.len()], changed: true };
        plan.color[2] = Some(1);
        plan.color[3] = Some(1);
        plan.via[4] = Some(ViaMask { bottom: 1, cut: 0, top: 2 });
        plan.color[5] = Some(1);
        plan.color[9] = Some(2);
        let (ops, names) = encode_ops(&recs, &plan).unwrap();
        assert_eq!(names, vec!["M1".to_string(), "V".to_string(), "M2".to_string()]);
        #[rustfmt::skip]
        assert_eq!(ops, vec![
            0, 0, 0, 1, 0, 0,
            6, 1, 1, 10, 0,
            0, 0, 0, 1, 10, 0,    // 3rd point coloured: a new path from the 2nd
            6, 1, 1, 20, 0,       // still colour 1: its own op (a metal colour is not state)
            8, 1, 0, 2, 3, 1,     // via colour, then the tech via
            0, 2, 0, 1, 20, 0,    // the 3rd point of the path again: new path on M2
            6, 1, 1, 20, 10,      // colour 1 after the via: its own op
            0, 0, 1, 1, 0, 5,     // path with the net's rule
            6, 2, 2, 5, 5, 7,
        ]);
        let bad = vec![WireRec::Other(1), WireRec::End];
        let p = NetPlan { color: vec![None; 2], via: vec![None; 2], changed: true };
        assert!(encode_ops(&bad, &p).unwrap_err().contains("op 1"));
    }

    fn sh(net: &str, r: [i32; 4], mask: u8) -> MaskShape {
        MaskShape { net: net.into(), rect: r, mask, fixed: false }
    }

    /// Conflicts are pairs under the spacing, edge to edge (Euclidean at corners); touching shapes
    /// are not conflicts.
    #[test]
    fn conflict_edges_are_pairs_under_the_spacing() {
        let s = vec![
            sh("a", [0, 0, 100, 50], 1),
            sh("b", [150, 0, 250, 50], 1),  // 50 to the right of a
            sh("c", [0, 120, 100, 170], 2), // 70 above a
            sh("d", [140, 80, 200, 120], 2), // corner to a: dx 40, dy 30 -> 50
            sh("e", [100, 0, 140, 50], 1),  // touches a
        ];
        let e: Vec<(usize, usize)> = conflict_edges(&s, 60).into_iter().map(|(a, b, _)| (a, b)).collect();
        assert!(e.contains(&(0, 1)) && e.contains(&(0, 3)));
        assert!(!e.contains(&(0, 2)), "70 >= 60");
        assert!(!e.contains(&(0, 4)), "touching");
    }

    /// Rule (reference GC: each net's shapes are merged per layer into polygons, and spacing is
    /// checked between polygons, never between two parts of one): two shapes of one net and one
    /// mask joined through a third that overlaps or abuts both (a via pad, a wire, a pad) are one
    /// polygon, so a gap between the two is no same-mask finding and no conflict-graph edge. A real
    /// gap (nothing of the net between them), a join only at a corner, and a join through a shape
    /// of the other mask (a stitch) all stay findings.
    #[test]
    fn one_nets_touching_shapes_of_one_mask_are_one_polygon() {
        let l = layer(true, vec![pat(25, 10, 100, 1, false)]);
        let same = |f: &[Finding]| f.iter().filter(|x| x.kind() == "same_mask_spacing").count();
        let pads = |bridge: Option<([i32; 4], u8)>| {
            let mut s = vec![sh("n", [0, 0, 80, 50], 1), sh("n", [90, 0, 170, 50], 1)];
            if let Some((r, m)) = bridge {
                s.push(sh("n", r, m));
            }
            let mut f = Vec::new();
            check_layer(&l, &s, &mut f);
            same(&f)
        };
        assert_eq!(pads(None), 1, "a real gap of 10");
        assert_eq!(pads(Some(([40, 0, 130, 50], 1))), 0, "a wire over both pads");
        assert_eq!(pads(Some(([80, 0, 90, 50], 1))), 0, "a patch abutting both on an edge");
        assert_eq!(pads(Some(([80, 50, 90, 60], 1))), 1, "corners only: not joined");
        assert_eq!(pads(Some(([40, 0, 130, 50], 2))), 1, "the other mask: a stitch, not one polygon");
        // another net's wire over the gap joins nothing (and is a short, not this pass's)
        let mut s = vec![sh("n", [0, 0, 80, 50], 1), sh("n", [90, 0, 170, 50], 1), sh("m", [40, 0, 130, 50], 1)];
        let mut f = Vec::new();
        check_layer(&l, &s, &mut f);
        assert_eq!(same(&f), 1);
        // the conflict graph's nodes are polygons: two pads of one polygon and a neighbour close
        // to both are an edge, not a triangle, so no odd cycle; split the polygon and it is one
        s = vec![sh("n", [0, 0, 80, 50], 0), sh("n", [90, 0, 170, 50], 0), sh("n", [40, 0, 130, 50], 0), sh("m", [0, 90, 170, 140], 0)];
        let mut f = Vec::new();
        check_layer(&l, &s, &mut f);
        assert_eq!(f.iter().filter(|x| x.kind() == "odd_cycle").count(), 0, "{f:?}");
        s.remove(2);
        let mut f = Vec::new();
        check_layer(&l, &s, &mut f);
        assert_eq!(f.iter().filter(|x| x.kind() == "odd_cycle").count(), 1, "{f:?}");
        assert_eq!(net_polygons(&[sh("n", [0, 0, 10, 10], 1), sh("n", [20, 0, 30, 10], 1), sh("n", [5, 0, 25, 10], 1)]), vec![0, 0, 0]);
    }

    /// The conflict graph is over polygons: a path a1 - b - c - a2 whose ends are one polygon is
    /// the triangle a - b - c, an odd cycle, though no three shapes are pairwise close.
    #[test]
    fn the_conflict_graph_is_over_polygons() {
        let near = [(0, 2, 1600), (2, 3, 1600), (3, 1, 1600), (0, 1, 100)];
        let g = polygon_conflicts(&near, &[0, 0, 2, 3], 60);
        assert_eq!(g, vec![(0, 2, 1600), (0, 3, 1600), (2, 3, 1600)]);
        assert_eq!(odd_cycles(4, &g).len(), 1);
        assert!(polygon_conflicts(&near, &[0, 0, 2, 3], 40).is_empty(), "only pairs under the screening spacing");
        // two pairs between the same two polygons: one edge, the closer gap
        assert_eq!(polygon_conflicts(&[(0, 2, 900), (1, 2, 400)], &[0, 0, 2], 60), vec![(0, 2, 400)]);
    }

    /// Rule: a hard must-differ pair for the decomposition is exactly a pair the check would
    /// report on one mask: the gap strictly under the required spacing (60 here). At 60 the pair
    /// may share a mask; at 59 it may not. Mask and net do not enter.
    #[test]
    fn a_hard_pair_is_a_pair_under_the_same_mask_spacing() {
        let l = layer(true, vec![pat(25, 10, 100, 1, false)]);
        let at = |gap: i32| vec![sh("a", [0, 0, 100, 50], 1), sh("b", [100 + gap, 0, 200 + gap, 50], 2)];
        assert!(hard_pairs(&l, &at(60)).is_empty());
        assert_eq!(hard_pairs(&l, &at(59)), vec![(0, 1)]);
        // with a width table the requirement is the pair's own, not the screening radius: two
        // narrow wires need 60 (60 apart: free), two wide ones 120 (100 apart: a pair)
        let mut r = vyges_loom::lef58_samemask::SameMaskRules::default();
        r.read_property("LEF58_SPACINGTABLE", "SPACINGTABLE TWOWIDTHS SAMEMASK WIDTH 0 0.06 0.06 WIDTH 0.1 0.06 0.12 ;");
        let mut t = l.clone();
        t.rules = Some(SameMaskRulesDbu::from_um(&r, 1000.0));
        assert!(hard_pairs(&t, &at(60)).is_empty());
        let wide = vec![sh("a", [0, 0, 1000, 200], 1), sh("b", [0, 300, 1000, 500], 1)];
        assert_eq!(hard_pairs(&t, &wide), vec![(0, 1)]);
    }

    /// Same-mask pairs under the spacing are reported (on one track: a line-end pair); different
    /// masks are not. A K3 on two masks is an odd cycle.
    #[test]
    fn same_mask_pairs_and_odd_cycles_are_reported() {
        let l = layer(true, vec![pat(25, 10, 100, 1, false)]);
        let s = vec![sh("a", [0, 0, 100, 50], 1), sh("b", [140, 0, 240, 50], 1), sh("c", [0, 100, 100, 150], 2)];
        let mut f = Vec::new();
        check_layer(&l, &s, &mut f);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(matches!(&f[0], Finding::SameMaskSpacing { same_track: true, gap: 40, .. }));
        // The triangle of the PR's odd-cycle test, in our units: three shapes all closer than the
        // spacing to each other.
        let tri = vec![sh("a", [0, 0, 100, 50], 0), sh("b", [0, 90, 100, 140], 0), sh("c", [130, 45, 230, 95], 0)];
        let mut f = Vec::new();
        check_layer(&l, &tri, &mut f);
        let cycles: Vec<&Finding> = f.iter().filter(|x| x.kind() == "odd_cycle").collect();
        assert_eq!(cycles.len(), 1);
        let Finding::OddCycle { shapes, .. } = cycles[0] else { unreachable!() };
        assert_eq!(shapes.len(), 3);
        assert_eq!(f.iter().filter(|x| x.kind() == "uncoloured").count(), 3);
        // An even cycle (a square) is two-colourable: no odd cycle.
        let sq = vec![(0, 1, 1), (1, 2, 1), (2, 3, 1), (3, 0, 1)];
        assert!(odd_cycles(4, &sq).is_empty());
        let pent = vec![(0, 1, 1), (1, 2, 1), (2, 3, 1), (3, 4, 1), (4, 0, 1)];
        let c = odd_cycles(5, &pent);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].len(), 5);
    }
}
