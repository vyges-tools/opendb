// SPDX-License-Identifier: Apache-2.0
//! The colour step's findings as events (`vyges-events/1.0`), in the order they are best debugged.
//!
//! One finding can be the effect of another: a group of shapes that cannot be coloured keeps the
//! masks it had, and so leaves same-mask spacing findings behind. The log therefore lists the
//! causes first ([`debug_rank`]); the JSON report keeps its own order. Nothing here decides what
//! is a finding.
//!
//! One event per finding, at most [`MAX_PER_KIND`] per kind and then one line saying how many more
//! there are, and a closing `ODB-MASK-DONE` event, so a clean run still says what it looked at.
//! `code` is `ODB-MASK-<KIND>` (the clustering key); `objects` names the layer and every net.

use vyges_events::{Event, Severity};

use crate::masks::{ColourReport, Finding};

const TOOL: &str = "vyges-opendb";

/// Findings of one kind logged one by one; the rest are counted (all are in the report).
pub const MAX_PER_KIND: usize = vyges_events::logger::MAX_MESSAGE_PRINT as usize;

/// Where a finding stands in the debug order, causes before effects:
/// 1. a shape the pass could not colour (off track, wrong way, over several tracks, a wire it
///    cannot rewrite, or simply uncoloured);
/// 2. an odd cycle: no two-colouring exists;
/// 3. pre-coloured shapes no colouring can keep together;
/// 4. a same-mask rule broken, which 2 and 3 leave behind;
/// 5. a pre-coloured shape that disagrees with its track (kept, often on purpose).
pub fn debug_rank(f: &Finding) -> u8 {
    match f {
        Finding::OffTrack { .. }
        | Finding::WrongWay { .. }
        | Finding::MultiTrack { .. }
        | Finding::NotRewritten { .. }
        | Finding::Uncoloured { .. } => 1,
        Finding::OddCycle { .. } => 2,
        Finding::AnchorConflict { .. } => 3,
        Finding::SameMaskSpacing { .. } | Finding::SameMaskRule { .. } => 4,
        Finding::PrecolouredMismatch { .. } => 5,
    }
}

fn rect(r: &[i32; 4]) -> String {
    format!("({} {} {} {})", r[0], r[1], r[2], r[3])
}

fn shapes(v: &[(String, [i32; 4])]) -> String {
    v.iter().map(|(n, r)| format!("{n} {}", rect(r))).collect::<Vec<_>>().join(", ")
}

/// What a finding says, the layer it is on and the nets it names.
fn describe(f: &Finding) -> (String, Option<&str>, Vec<&str>) {
    match f {
        Finding::OffTrack { net, layer, at } => (format!("net {net}: shape at ({} {}) is on no track", at.0, at.1), Some(layer), vec![net]),
        Finding::WrongWay { net, layer, from, to } => (
            format!("net {net}: segment ({} {}) to ({} {}) runs across the layer's direction", from.0, from.1, to.0, to.1),
            Some(layer),
            vec![net],
        ),
        Finding::PrecolouredMismatch { net, layer, at, has, track } => (
            format!("net {net}: shape at ({} {}) came in on mask {has}, its track is mask {track}; kept", at.0, at.1),
            Some(layer),
            vec![net],
        ),
        Finding::NotRewritten { net, why } => (format!("net {net}: wire left as it was: {why}"), None, vec![net]),
        Finding::Uncoloured { net, layer, rect: r } => (format!("net {net}: shape {} has no mask", rect(r)), Some(layer), vec![net]),
        Finding::MultiTrack { net, layer, rect: r, tracks } => {
            (format!("net {net}: shape {} covers {tracks} tracks, no one of them names its mask", rect(r)), Some(layer), vec![net])
        }
        Finding::SameMaskSpacing { layer, mask, a, b, gap, required, rule, .. } => (
            format!("mask {mask}: {} {} and {} {} are {gap} apart, {required} required ({rule})", a.0, rect(&a.1), b.0, rect(&b.1)),
            Some(layer),
            vec![&a.0, &b.0],
        ),
        Finding::OddCycle { layer, shapes: v } => (
            format!("odd cycle of {} shapes, two masks cannot separate them: {}", v.len(), shapes(v)),
            Some(layer),
            v.iter().map(|s| s.0.as_str()).collect(),
        ),
        Finding::AnchorConflict { layer, shapes: v } => (
            format!("pre-coloured shapes no colouring can keep together: {}", shapes(v)),
            Some(layer),
            v.iter().map(|s| s.0.as_str()).collect(),
        ),
        Finding::SameMaskRule { layer, mask, rule, index, marker, nets } => {
            (format!("mask {mask}: {rule} rule {index} broken at {}", rect(marker)), Some(layer), nets.iter().map(String::as_str).collect())
        }
    }
}

fn event(f: &Finding, text: String, objects: Vec<String>) -> Event {
    Event::new(TOOL, Severity::Warn, text).with_code(format!("ODB-MASK-{}", f.kind().to_uppercase().replace('_', "-"))).with_objects(objects)
}

fn finding_event(f: &Finding) -> Event {
    let (text, layer, nets) = describe(f);
    let mut objects: Vec<String> = layer.iter().map(|l| format!("layer:{l}")).collect();
    for n in nets {
        let o = format!("net:{n}");
        if !objects.contains(&o) {
            objects.push(o);
        }
    }
    let text = layer.map_or(text.clone(), |l| format!("{l}: {text}"));
    event(f, text, objects)
}

/// The events of `findings`, in debug order, kinds of one rank together, each kind in report order.
pub fn finding_events(findings: &[Finding]) -> Vec<Event> {
    let mut order: Vec<&Finding> = findings.iter().collect();
    order.sort_by_key(|f| (debug_rank(f), f.kind())); // stable
    let mut out = Vec::new();
    for kind in order.chunk_by(|a, b| a.kind() == b.kind()) {
        out.extend(kind.iter().take(MAX_PER_KIND).map(|f| finding_event(f)));
        if kind.len() > MAX_PER_KIND {
            out.push(event(kind[0], format!("{} more {} finding(s) not logged, all in the report", kind.len() - MAX_PER_KIND, kind[0].kind()), Vec::new()));
        }
    }
    out
}

/// The events of one run: its findings, then what it looked at.
pub fn events(rep: &ColourReport) -> Vec<Event> {
    let mut out = finding_events(&rep.findings);
    let severity = if rep.findings.is_empty() { Severity::Info } else { Severity::Warn };
    let text = format!(
        "color-masks complete: {} finding(s), {} of {} shape(s) coloured on {} multi-mask layer(s)",
        rep.findings.len(),
        rep.coloured,
        rep.shapes,
        rep.layers.len()
    );
    out.push(Event::new(TOOL, severity, text).with_code("ODB-MASK-DONE"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: [i32; 4] = [0, 0, 10, 10];

    fn s(n: &str) -> (String, [i32; 4]) {
        (n.into(), R)
    }

    fn same(a: &str, b: &str) -> Finding {
        Finding::SameMaskSpacing { layer: "M1".into(), mask: 1, a: s(a), b: s(b), gap: 5, same_track: false, required: 9, rule: "r" }
    }

    /// Causes come before effects whatever order the report has, and a finding names its layer
    /// and each of its nets once.
    #[test]
    fn causes_are_logged_before_effects() {
        let f = [
            Finding::PrecolouredMismatch { net: "p".into(), layer: "M1".into(), at: (1, 2), has: 1, track: 2 },
            same("a", "b"),
            Finding::AnchorConflict { layer: "M1".into(), shapes: vec![s("a"), s("c")] },
            Finding::OddCycle { layer: "M1".into(), shapes: vec![s("a"), s("b"), s("a")] },
            Finding::Uncoloured { net: "u".into(), layer: "M2".into(), rect: R },
        ];
        let e = finding_events(&f);
        let codes: Vec<&str> = e.iter().map(|e| e.code.as_deref().unwrap()).collect();
        assert_eq!(
            codes,
            ["ODB-MASK-UNCOLOURED", "ODB-MASK-ODD-CYCLE", "ODB-MASK-ANCHOR-CONFLICT", "ODB-MASK-SAME-MASK-SPACING", "ODB-MASK-PRECOLOURED-MISMATCH"]
        );
        assert_eq!(e[1].objects, ["layer:M1", "net:a", "net:b"]);
        assert_eq!(e[3].raw_msg, "M1: mask 1: a (0 0 10 10) and b (0 0 10 10) are 5 apart, 9 required (r)");
    }

    /// A kind with more findings than the limit says how many it left out, and does not use up
    /// another kind's share.
    #[test]
    fn the_limit_is_per_kind_and_is_said() {
        let mut f = vec![same("a", "b"); MAX_PER_KIND + 2];
        f.push(Finding::NotRewritten { net: "n".into(), why: "w".into() });
        let e = finding_events(&f);
        assert_eq!(e.len(), 1 + MAX_PER_KIND + 1);
        assert_eq!(e[0].raw_msg, "net n: wire left as it was: w");
        assert_eq!(e.last().unwrap().raw_msg, "2 more same_mask_spacing finding(s) not logged, all in the report");
    }
}
