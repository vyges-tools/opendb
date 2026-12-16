// SPDX-License-Identifier: Apache-2.0
//! The two tapeout gates, end to end through the binary on the synthetic two-mask fixture
//! (`tests/fixtures/masks/`, M1 and M2 `MASK 2`, invented values):
//!
//! * `color-masks --require-coloured` REFUSES (exit 3) a design that still has an uncoloured shape
//!   on a multi-mask layer after the pass, and passes one that has none;
//! * `check-gds-layers` REFUSES (exit 3) a layout using a pair outside the allowed list, a drawn
//!   shape on a pair the map sends uncoloured multi-mask shapes to, and (with `--check-map`) a map
//!   targeting a pair outside the list; it says exit 2 when asked to check nothing.
//!
//! Each gate is shown to FIRE on a bad input before it is trusted on a good one.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

fn fixture(f: &str) -> String {
    format!("{}/tests/fixtures/masks/{f}", env!("CARGO_MANIFEST_DIR"))
}

fn tmp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("vyges_opendb_tapeout_{}_{name}", std::process::id()))
}

/// Exit code, stdout, stderr.
fn run(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_vyges-opendb")).env("VYGES_LOG_FORMAT", "text").args(args).output().unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into(), String::from_utf8_lossy(&o.stderr).into())
}

fn s(p: &std::path::Path) -> &str {
    p.to_str().unwrap()
}

/// The fixture design, with its one uncoloured block-pin box (M1) given mask 1 when `pin_mask`.
fn design(name: &str, pin_mask: bool) -> PathBuf {
    let mut def = std::fs::read_to_string(fixture("masks.def")).unwrap();
    if pin_mask {
        let (from, to) = ("+ LAYER M1 ( -50 0 )", "+ LAYER M1 MASK 1 ( -50 0 )");
        assert!(def.contains(from), "fixture changed");
        def = def.replace(from, to);
    }
    let d = tmp(&format!("{name}.def"));
    std::fs::write(&d, def).unwrap();
    let odb = tmp(&format!("{name}.odb"));
    let (rc, _, err) = run(&["import", "--lef", &fixture("masks.lef"), "--def", s(&d), "--output", s(&odb)]);
    assert_eq!(rc, 0, "{err}");
    odb
}

/// Colour the design (exit code, stderr) into `<name>.col.odb`.
fn colour(odb: &std::path::Path, name: &str, require: bool) -> (i32, String, PathBuf) {
    let out = tmp(&format!("{name}.col.odb"));
    let mut a = vec!["color-masks", "--input", s(odb), "--output", s(&out)];
    if require {
        a.push("--require-coloured");
    }
    let (rc, _, err) = run(&a);
    (rc, err, out)
}

fn stream(odb: &std::path::Path, name: &str) -> PathBuf {
    let gds = tmp(&format!("{name}.gds"));
    let cells = format!("{}/tests/fixtures/sky130_fd_sc_hd__inv_1.gds", env!("CARGO_MANIFEST_DIR"));
    let (rc, _, err) = run(&["write-gds", "--input", s(odb), "--map", &fixture("masks.map"), "--gds", &cells, "--output", s(&gds)]);
    assert_eq!(rc, 0, "{err}");
    gds
}

// Rule (tapeout): every shape on a multi-patterned layer carries a mask. The fixture's M1 block
// pin box has none and no track decides one (the pass reports, never forces): refused, exit 3,
// the shape named. With the pin box coloured, the same run passes. Without the flag the run
// reports the shape as a finding and exits 0, as before.
#[test]
fn require_coloured_refuses_an_uncoloured_shape_and_passes_a_coloured_design() {
    let bad = design("bad", false);
    let (rc, err, _) = colour(&bad, "bad", true);
    assert_eq!(rc, 3, "{err}");
    assert!(err.contains("REFUSED: 1 shape(s) on multi-mask layer(s) carry no mask"), "{err}");
    assert!(err.contains("\"layer\":\"M1\""), "the shape is named: {err}");
    let (rc, err, _) = colour(&bad, "bad2", false);
    assert_eq!(rc, 0, "without the gate the finding is reported, not refused: {err}");

    let good = design("good", true);
    let (rc, err, out) = colour(&good, "good", true);
    assert_eq!(rc, 0, "{err}");
    // The gate on the coloured result alone (the flow's re-check) passes too.
    let (rc, _, err) = run(&["color-masks", "--input", s(&out), "--check-only", "--require-coloured"]);
    assert_eq!(rc, 0, "{err}");
}

// The log: each finding is an event on stderr with its layer and net, causes before effects (the
// uncoloured pin box before the pre-coloured shape that disagrees with its track), and a closing
// event; the report on stdout is the same with the log off.
#[test]
fn color_masks_logs_each_finding_in_debug_order() {
    let (odb, out) = (design("log", false), tmp("log.col.odb"));
    let go = |level: &str| {
        Command::new(env!("CARGO_BIN_EXE_vyges-opendb"))
            .args(["color-masks", "--input", s(&odb), "--output", s(&out)])
            .env("VYGES_LOG_FORMAT", "json")
            .env("VYGES_LOG", level)
            .output()
            .unwrap()
    };
    let (on, off) = (go("info"), go("error"));
    let log = String::from_utf8_lossy(&on.stderr).into_owned();
    let events: Vec<serde_json::Value> = log.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let mask: Vec<&serde_json::Value> = events.iter().filter(|e| e["code"].as_str().is_some_and(|c| c.starts_with("ODB-MASK-"))).collect();
    let at = |code: &str| mask.iter().position(|e| e["code"] == code).unwrap_or_else(|| panic!("{code}: {log}"));
    assert!(at("ODB-MASK-UNCOLOURED") < at("ODB-MASK-PRECOLOURED-MISMATCH"), "{log}");
    assert_eq!(at("ODB-MASK-DONE"), mask.len() - 1, "{log}");
    assert_eq!(mask[at("ODB-MASK-UNCOLOURED")]["objects"][0], "layer:M1", "{log}");
    let report: serde_json::Value = serde_json::from_slice(&on.stdout).unwrap();
    assert_eq!(report["findings"].as_array().unwrap().len(), mask.len() - 1, "one event per finding: {log}");
    assert_eq!(on.stdout, off.stdout);
}

// Rule (tapeout): a layout uses only the allowed pairs. Listing every pair the layout holds
// passes; leaving one out is refused, exit 3, the pair named.
#[test]
fn a_pair_outside_the_allowed_list_is_refused() {
    let (_, _, col) = colour(&design("pairs", true), "pairs", true);
    let gds = stream(&col, "pairs");
    let (rc, out, err) = run(&["check-gds-layers", "--gds", s(&gds), "--allowed-pairs", "/dev/null"]);
    assert_eq!(rc, 3, "an empty list allows nothing: {err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let used: Vec<String> = v["pairs"].as_array().unwrap().iter().map(|p| format!("{} {}", p["layer"], p["datatype"])).collect();
    assert!(used.contains(&"10 1".to_string()) && used.contains(&"20 2".to_string()), "{used:?}");
    let all = tmp("pairs.txt");
    std::fs::write(&all, used.join("\n")).unwrap();
    let (rc, _, err) = run(&["check-gds-layers", "--gds", s(&gds), "--allowed-pairs", s(&all)]);
    assert_eq!(rc, 0, "{err}");
    let fewer = tmp("fewer.txt");
    std::fs::write(&fewer, used.iter().filter(|p| *p != "20 2").cloned().collect::<Vec<_>>().join("\n")).unwrap();
    let (rc, _, err) = run(&["check-gds-layers", "--gds", s(&gds), "--allowed-pairs", s(&fewer)]);
    assert_eq!(rc, 3, "{err}");
    assert!(err.contains("pair 20/2 is not on the allowed list") && err.contains("REFUSED"), "{err}");
}

// Rule (tapeout): no drawn shape on a pair the map sends UNCOLOURED shapes of a multi-mask
// layer to (here 10/0 and 20/0: M1 and M2 are MASK 2). The layout of the uncoloured design
// (colouring not required) holds the M1 pin box on 10/0: refused. The coloured design's layout
// holds nothing there: clean. The M3 shapes (30/0) are single-mask and never count.
#[test]
fn an_uncoloured_multi_mask_shape_in_the_layout_is_refused() {
    let (rc, _, col_bad) = colour(&design("ubad", false), "ubad", false);
    assert_eq!(rc, 0);
    let bad = stream(&col_bad, "ubad");
    let args = |g: &PathBuf| vec!["check-gds-layers".to_string(), "--gds".into(), s(g).into(), "--map".into(), fixture("masks.map"), "--lef".into(), fixture("masks.lef")];
    let a = args(&bad);
    let (rc, out, err) = run(&a.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(rc, 3, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["uncoloured"]["multi_mask_layers"], serde_json::json!(["M1", "M2"]));
    let targets: Vec<(i64, i64)> = v["uncoloured"]["targets"].as_array().unwrap().iter().map(|t| (t["layer"].as_i64().unwrap(), t["datatype"].as_i64().unwrap())).collect();
    assert_eq!(targets, [(10, 0), (20, 0)]);
    assert!(err.contains("pair 10/0 holds 1 uncoloured shape(s) of multi-mask layer(s) M1"), "{err}");

    let (rc, _, col_good) = colour(&design("ugood", true), "ugood", true);
    assert_eq!(rc, 0);
    let good = stream(&col_good, "ugood");
    let a = args(&good);
    let (rc, out, err) = run(&a.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(rc, 0, "{err}\n{out}");
}

// With --check-map, a map entry targeting a pair outside the allowed list is refused even when no
// shape went there (the map would emit it on another design).
#[test]
fn check_map_refuses_a_map_target_outside_the_allowed_list() {
    let (_, _, col) = colour(&design("map", true), "map", true);
    let gds = stream(&col, "map");
    let (_, out, _) = run(&["check-gds-layers", "--gds", s(&gds), "--allowed-pairs", "/dev/null"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let used: Vec<String> = v["pairs"].as_array().unwrap().iter().map(|p| format!("{} {}", p["layer"], p["datatype"])).collect();
    let pairs = tmp("map-pairs.txt");
    std::fs::write(&pairs, used.join("\n")).unwrap();
    let base = ["check-gds-layers", "--gds", s(&gds), "--allowed-pairs", s(&pairs), "--map", &fixture("masks.map"), "--lef", &fixture("masks.lef")];
    let (rc, _, err) = run(&base);
    assert_eq!(rc, 0, "without --check-map the map's unused targets are not judged: {err}");
    let mut with = base.to_vec();
    with.push("--check-map");
    let (rc, _, err) = run(&with);
    assert_eq!(rc, 3, "{err}");
    assert!(err.contains("layer map entry targets a pair not on the allowed list"), "{err}");
}

// A pass word never comes from a run that checked nothing: no check asked for, or a layout with
// no shapes, is exit 2.
#[test]
fn a_run_that_checks_nothing_is_exit_2() {
    let (_, _, col) = colour(&design("none", true), "none", true);
    let gds = stream(&col, "none");
    assert_eq!(run(&["check-gds-layers", "--gds", s(&gds)]).0, 2);
    assert_eq!(run(&["check-gds-layers", "--gds", s(&gds), "--map", &fixture("masks.map")]).0, 2, "a map without the tech");
    let empty = tmp("empty.gds");
    let rec = |t: u8, dt: u8, d: &[u8]| -> Vec<u8> {
        let mut v = ((d.len() + 4) as u16).to_be_bytes().to_vec();
        v.extend([t, dt]);
        v.extend(d);
        v
    };
    let mut b = rec(0x00, 0x02, &600i16.to_be_bytes());
    b.extend(rec(0x01, 0x02, &[0; 24]));
    b.extend(rec(0x04, 0x00, &[]));
    std::fs::write(&empty, b).unwrap();
    assert_eq!(run(&["check-gds-layers", "--gds", s(&empty), "--allowed-pairs", "/dev/null"]).0, 2);
}

/// One instance of the CM cell; its obstruction the cell LEF leaves uncoloured moved to the fifth
/// M1 track (mask 1 by parity), 50 from the cell's own mask 1 metal. With its cell layout: the pin
/// and the coloured metal on their masks, that one box on M1's uncoloured pair (10/0).
fn cell_design(name: &str) -> (PathBuf, PathBuf) {
    use vyges_layout::gds::{Cell, Element, Library};
    let lef = std::fs::read_to_string(fixture("cells.lef")).unwrap();
    let (from, to) = ("RECT 0.25 0.525 0.35 0.575", "RECT 0.25 0.425 0.35 0.475");
    assert!(lef.contains(from), "fixture changed");
    let l = tmp(&format!("{name}.lef"));
    std::fs::write(&l, lef.replace(from, to)).unwrap();
    let odb = tmp(&format!("{name}.odb"));
    let (rc, _, err) = run(&["import", "--lef", &fixture("masks.lef"), "--lef", s(&l), "--def", &fixture("cells.def"), "--output", s(&odb)]);
    assert_eq!(rc, 0, "{err}");
    let shape = |datatype, r: [i32; 4]| Element::Boundary { layer: 10, datatype, pts: vec![(r[0], r[1]), (r[2], r[1]), (r[2], r[3]), (r[0], r[3]), (r[0], r[1])] };
    let cm = Cell { name: "CM".into(), elements: vec![shape(2, [100, 25, 200, 75]), shape(1, [250, 325, 350, 375]), shape(0, [250, 425, 350, 475])] };
    let gds = tmp(&format!("{name}.cells.gds"));
    Library { cells: vec![cm], ..Library::default() }.save(s(&gds)).unwrap();
    (odb, gds)
}

// Rule (tapeout): a cell library may leave a layer's metal uncoloured, for whoever places the cell
// to colour; every such shape must then lie under coloured metal. The box gets the mask its own
// neighbour leaves it (2: mask 1 metal is 50 away, under the same-mask spacing given, though its
// track says 1), and the layout with that mask drawn over the cell is clean. Without the cover, or
// with one that is short of the shape by a strip, it is refused.
#[test]
fn uncoloured_cell_metal_is_coloured_where_placed_and_its_cover_is_checked() {
    let (odb, cells) = cell_design("cover");
    let (out, masks) = (tmp("cover.col.odb"), tmp("cover.masks"));
    let base = ["color-masks", "--input", s(&odb), "--output", s(&out), "--same-mask-spacing", "M1:100", "--colour-cell-metal", "M1"];
    let (rc, _, err) = run(&base);
    assert_ne!(rc, 0, "nowhere to put the masks is an error: {err}");
    let mut a = base.to_vec();
    a.extend(["--cell-masks", s(&masks), "--require-coloured"]);
    let (rc, o, err) = run(&a);
    assert_eq!(rc, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&o).unwrap();
    assert_eq!((&v["cell_metal_coloured"], &v["cell_metal_unmasked"]), (&serde_json::json!(1), &serde_json::json!(0)));
    let text = std::fs::read_to_string(&masks).unwrap();
    assert_eq!(text.lines().last(), Some("M1 2 550 425 650 475"), "{text}");
    let check = |cover: Option<&str>, name: &str| {
        let gds = tmp(&format!("{name}.gds"));
        let mut a = vec!["write-gds", "--input", s(&out), "--map", &fixture("masks.map"), "--gds", s(&cells), "--output", s(&gds)].into_iter().map(String::from).collect::<Vec<_>>();
        if let Some(c) = cover {
            let f = tmp(&format!("{name}.masks"));
            std::fs::write(&f, c).unwrap();
            a.extend(["--cell-masks".to_string(), s(&f).to_string()]);
        }
        let (rc, _, err) = run(&a.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(rc, 0, "{err}");
        let (rc, o, err) = run(&["check-gds-layers", "--gds", s(&gds), "--map", &fixture("masks.map"), "--lef", &fixture("masks.lef")]);
        (rc, serde_json::from_str::<serde_json::Value>(&o).unwrap(), err)
    };
    let (rc, v, err) = check(None, "cover-none");
    assert_eq!(rc, 3, "{err}");
    assert_eq!(v["uncoloured"]["found"][0]["pieces_not_covered"], 1);
    let (rc, _, err) = check(Some("M1 2 550 425 649 475\n"), "cover-short");
    assert_eq!(rc, 3, "a strip 1 wide is bare: {err}");
    let (rc, v, err) = check(Some(&text), "cover-full");
    assert_eq!(rc, 0, "{err}");
    assert_eq!((&v["uncoloured"]["found"][0]["shapes"], &v["uncoloured"]["found"][0]["pieces_not_covered"]), (&serde_json::json!(1), &serde_json::json!(0)));
    // another layer's coloured metal in the same place covers nothing
    let (rc, _, err) = check(Some("M2 2 550 425 650 475\n"), "cover-other");
    assert_eq!(rc, 3, "{err}");
    // a line that is no mask is refused, not skipped
    let f = tmp("cover-bad.masks");
    std::fs::write(&f, "M1 0 550 425 650 475\n").unwrap();
    let (rc, _, err) = run(&["write-gds", "--input", s(&out), "--map", &fixture("masks.map"), "--gds", s(&cells), "--cell-masks", s(&f), "--output", s(&tmp("cover-bad.gds"))]);
    assert_ne!(rc, 0, "{err}");
}
