// SPDX-License-Identifier: Apache-2.0
//! Track masks (DEF `TRACKS ... MASK n [SAMEMASK]`) through odb's track grid, DEF reader and
//! writer: the colour grid a multi-patterned layer's wires are coloured by.
//!
//! 🔑 odb stores the mask per pattern (`dbTrackGrid::addGridPatternX/Y(origin, count, step,
//! first_mask, samemask)`, `getGridPatternX/Y` with the same two) and writes it back as
//! `MASK n [SAMEMASK]` only when `first_mask` is not 0 (`defout_impl.cpp`).
#![cfg(unix)]

use vyges_opendb::{Db, TrackMask};

fn fixture(f: &str) -> String {
    format!("{}/tests/fixtures/masks/{f}", env!("CARGO_MANIFEST_DIR"))
}

fn tmp(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("vyges_opendb_tracks_{}_{name}", std::process::id()))
}

fn load(def: &str) -> Db {
    let mut db = Db::new();
    db.read_lef(fixture("masks.lef")).unwrap();
    db.read_def(def, "default").unwrap();
    db
}

const NONE: TrackMask = TrackMask { first_mask: 0, same_mask: false };

/// Masks written on new patterns come back from the grid, survive `write_def` + `read_def`, and
/// a pattern written without one stays without.
#[test]
fn track_masks_round_trip_through_the_grid_and_def() {
    let mut db = load(&fixture("masks.def"));
    // The fixture's DEF tracks carry no mask.
    assert_eq!(db.track_pattern_masks("M1").unwrap(), (vec![], vec![NONE]));
    db.add_track_pattern_x_masked("M3", 100, 9, 200, 0, false).unwrap();
    db.add_track_pattern_y_masked("M1", 1050, 5, 100, 2, false).unwrap();
    db.add_track_pattern_x_masked("M2", 1050, 5, 100, 1, true).unwrap();
    let m1 = (vec![], vec![NONE, TrackMask { first_mask: 2, same_mask: false }]);
    let m2 = (vec![NONE, TrackMask { first_mask: 1, same_mask: true }], vec![]);
    assert_eq!(db.track_pattern_masks("M1").unwrap(), m1);
    assert_eq!(db.track_pattern_masks("M2").unwrap(), m2);
    let out = tmp("tracks.def");
    db.write_def(&out).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(text.contains("STEP 100 MASK 2 LAYER M1"), "{text}");
    assert!(text.contains("STEP 100 MASK 1 SAMEMASK LAYER M2"), "{text}");
    let back = load(out.to_str().unwrap());
    assert_eq!(back.track_pattern_masks("M1").unwrap(), m1);
    assert_eq!(back.track_pattern_masks("M2").unwrap(), m2);
    assert_eq!(back.track_pattern_masks("M3").unwrap().0, vec![NONE]);
    let _ = std::fs::remove_file(out);
}

/// A track mask past three is refused rather than handed to odb.
#[test]
fn a_track_mask_past_three_is_refused() {
    let mut db = load(&fixture("masks.def"));
    let err = db.add_track_pattern_y_masked("M1", 50, 5, 100, 4, false).unwrap_err().to_string();
    assert!(err.contains("track mask 4"), "{err}");
}

/// A DEF of its own over the fixture tech: `tracks` are the TRACKS statements, in file order.
fn load_tracks(name: &str, tracks: &str) -> Db {
    let def = tmp(name);
    std::fs::write(
        &def,
        format!(
            "VERSION 5.8 ;\nDIVIDERCHAR \"/\" ;\nBUSBITCHARS \"[]\" ;\nDESIGN masks ;\n\
             UNITS DISTANCE MICRONS 1000 ;\nDIEAREA ( 0 0 ) ( 2000 2000 ) ;\n{tracks}END DESIGN\n"
        ),
    )
    .unwrap();
    let db = load(def.to_str().unwrap());
    let _ = std::fs::remove_file(def);
    db
}

const fn mask(first_mask: u8) -> TrackMask {
    TrackMask { first_mask, same_mask: false }
}

/// 🔑 Upstream rule (odb `dbTrackGrid`, at the pinned revision): a grid keeps ONE list of
/// (first mask, samemask) for its X and Y patterns together, appended in the order the patterns
/// are added, while each axis reads it back by its OWN pattern index. So pattern `i` of either
/// axis reports the mask of the `i`-th pattern added to the grid, whichever axis that was. The
/// DEF writer reads masks the same way, so what it writes follows the same rule.
///
/// Consequences pinned here, all through the DEF reader (the way a foreign floorplan arrives):
/// - X with a mask, then Y without: the Y pattern reports the X pattern's mask;
/// - Y without a mask, then X with one: the X pattern's mask is lost on both axes;
/// - patterns of one axis only: each keeps its own mask (the control).
///
/// Anything that adds masked patterns (a track maker) must therefore choose what it passes per
/// call so that the per-index read gives the intended mask, and must not append to a grid that
/// already holds patterns. A repin that gives each axis its own list fails this test.
#[test]
fn x_and_y_patterns_share_one_mask_list_in_the_order_they_were_added() {
    let x_then_y = load_tracks(
        "xy.def",
        "TRACKS X 50 DO 20 STEP 100 MASK 2 LAYER M2 ;\nTRACKS Y 50 DO 20 STEP 100 LAYER M2 ;\n",
    );
    assert_eq!(x_then_y.track_pattern_masks("M2").unwrap(), (vec![mask(2)], vec![mask(2)]));

    let y_then_x = load_tracks(
        "yx.def",
        "TRACKS Y 50 DO 20 STEP 100 LAYER M2 ;\nTRACKS X 50 DO 20 STEP 100 MASK 2 LAYER M2 ;\n",
    );
    assert_eq!(y_then_x.track_pattern_masks("M2").unwrap(), (vec![NONE], vec![NONE]));
    let out = tmp("yx-out.def");
    y_then_x.write_def(&out).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(out);
    assert!(!text.contains("MASK"), "the X pattern's mask is not written back: {text}");

    let x_only = load_tracks(
        "xx.def",
        "TRACKS X 50 DO 10 STEP 200 MASK 1 LAYER M2 ;\nTRACKS X 150 DO 10 STEP 200 MASK 2 LAYER M2 ;\n",
    );
    assert_eq!(x_only.track_pattern_masks("M2").unwrap(), (vec![mask(1), mask(2)], vec![]));
}
