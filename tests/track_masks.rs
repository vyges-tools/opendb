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

/// 🔑 Rule (ours; upstream odb at the pin differs): each axis of a track grid keeps its own
/// masks, whatever order its X and Y patterns were added in.
///
/// Upstream `dbTrackGrid` at the pin keeps ONE (first mask, samemask) list for both axes,
/// appended in add order, and reads pattern `i` of either axis from entry `i`. A DEF that lists
/// an unmasked Y before a masked X therefore reads X's mask as none (and its DEF writer drops
/// it); an X mask listed first is read onto Y. We keep that list as the X entries first, then
/// the Y entries (the DEF writer's own order, so any odb-written DEF reads back unchanged), and
/// read and write it per axis: on every add, after `read_def` (the axes come from the file's
/// TRACKS statements, the db does not record them) and in `write_def`.
///
/// Pinned here, through the DEF reader (the way a foreign floorplan arrives) and the writer:
/// - X with a mask, then Y without: Y stays without;
/// - Y without, then X with: X keeps its mask, and the DEF writer writes it;
/// - interleaved axes, both masked: each keeps its own, through `write_def` + `read_def` and
///   through the database file;
/// - patterns of one axis only: each keeps its own (the control: upstream agrees here).
#[test]
fn each_axis_of_a_track_grid_keeps_its_own_masks() {
    let x_then_y = load_tracks(
        "xy.def",
        "TRACKS X 50 DO 20 STEP 100 MASK 2 LAYER M2 ;\nTRACKS Y 50 DO 20 STEP 100 LAYER M2 ;\n",
    );
    assert_eq!(x_then_y.track_pattern_masks("M2").unwrap(), (vec![mask(2)], vec![NONE]));

    let y_then_x = load_tracks(
        "yx.def",
        "TRACKS Y 50 DO 20 STEP 100 LAYER M2 ;\nTRACKS X 50 DO 20 STEP 100 MASK 2 LAYER M2 ;\n",
    );
    assert_eq!(y_then_x.track_pattern_masks("M2").unwrap(), (vec![mask(2)], vec![NONE]));
    let text = def_text(&y_then_x, "yx-out.def");
    assert!(text.contains("TRACKS X 50 DO 20 STEP 100 MASK 2 LAYER M2 ;"), "{text}");
    assert!(text.contains("TRACKS Y 50 DO 20 STEP 100 LAYER M2 ;"), "{text}");

    let tracks = "TRACKS Y 50 DO 20 STEP 100 LAYER M2 ;\n\
                  TRACKS X 50 DO 20 STEP 100 MASK 2 LAYER M2 ;\n\
                  # a comment naming TRACKS X 0 DO 1 STEP 1 LAYER M2 ;\n\
                  TRACKS Y 150 DO 20 STEP 100 MASK 1 SAMEMASK LAYER M2 ;\n\
                  TRACKS X 150 DO 20 STEP 100 MASK 1 LAYER M2 ;\n";
    let want = (vec![mask(2), mask(1)], vec![NONE, TrackMask { first_mask: 1, same_mask: true }]);
    let mixed = load_tracks("mixed.def", tracks);
    assert_eq!(mixed.track_pattern_masks("M2").unwrap(), want);
    let text = def_text(&mixed, "mixed-out.def");
    for line in [
        "TRACKS X 50 DO 20 STEP 100 MASK 2 LAYER M2 ;",
        "TRACKS X 150 DO 20 STEP 100 MASK 1 LAYER M2 ;",
        "TRACKS Y 50 DO 20 STEP 100 LAYER M2 ;",
        "TRACKS Y 150 DO 20 STEP 100 MASK 1 SAMEMASK LAYER M2 ;",
    ] {
        assert!(text.contains(line), "{line} in {text}");
    }
    let def = tmp("mixed-again.def");
    std::fs::write(&def, &text).unwrap();
    let again = load(def.to_str().unwrap());
    let _ = std::fs::remove_file(def);
    assert_eq!(again.track_pattern_masks("M2").unwrap(), want);
    let odb = tmp("mixed.odb");
    mixed.write(&odb).unwrap();
    let reopened = Db::open(&odb).unwrap();
    let _ = std::fs::remove_file(odb);
    assert_eq!(reopened.track_pattern_masks("M2").unwrap(), want);

    let x_only = load_tracks(
        "xx.def",
        "TRACKS X 50 DO 10 STEP 200 MASK 1 LAYER M2 ;\nTRACKS X 150 DO 10 STEP 200 MASK 2 LAYER M2 ;\n",
    );
    assert_eq!(x_only.track_pattern_masks("M2").unwrap(), (vec![mask(1), mask(2)], vec![]));
}

/// The adders keep the same rule: a Y pattern added before an X one does not take its mask.
#[test]
fn adding_patterns_in_any_axis_order_keeps_each_axis_mask() {
    let mut db = load_tracks("add.def", "");
    db.add_track_pattern_y_masked("M2", 50, 5, 100, 0, false).unwrap();
    db.add_track_pattern_x_masked("M2", 50, 5, 100, 2, false).unwrap();
    db.add_track_pattern_y("M2", 150, 5, 100).unwrap();
    db.add_track_pattern_x_masked("M2", 150, 5, 100, 1, true).unwrap();
    assert_eq!(
        db.track_pattern_masks("M2").unwrap(),
        (vec![mask(2), TrackMask { first_mask: 1, same_mask: true }], vec![NONE, NONE])
    );
}

fn def_text(db: &Db, name: &str) -> String {
    let out = tmp(name);
    db.write_def(&out).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(out);
    text
}
