// SPDX-License-Identifier: Apache-2.0
//! `Db::insts_terminals` — one lookup by name per instance — answers as the per-pin and
//! per-instance calls it replaces: each terminal's id (`iterm_id`) in its master's pin order
//! (`master_get_m_terms`), and the instance's do-not-touch and fixed flags.

use vyges_opendb::Db;

#[test]
fn an_instances_terminals_answer_as_the_per_pin_calls() {
    let mut db = Db::new();
    db.read_lef("tests/fixtures/insert_buffer/cells.lef").expect("lef");
    db.read_def("tests/fixtures/insert_buffer/top.def", "default").expect("def");
    for (m, n) in [("BUF_X1", "drvr"), ("BUF_X4", "a"), ("BUF_X1", "b")] {
        db.create_inst(m, n).unwrap();
    }
    db.set_inst_placement_status("a", "FIRM").unwrap();
    #[cfg(feature = "gen-write")]
    db.inst_set_do_not_touch("b", true).unwrap();

    let mut names = db.inst_names();
    names.push("no_such_inst".to_string());
    let got = db.insts_terminals(&names);
    assert_eq!(got.len(), names.len(), "one answer per instance asked");
    let (mut terms, mut fixed) = (0, 0);
    for (name, t) in names.iter().zip(&got) {
        if name == "no_such_inst" {
            assert!(t.is_none(), "an unknown instance answers None");
            continue;
        }
        let t = t.as_ref().unwrap_or_else(|| panic!("{name}: found"));
        let master = db.inst_get_master(name);
        let pins = db.master_get_m_terms(&master);
        assert_eq!(t.ids.len(), pins.len(), "{name}: one id per master pin");
        for (pin, id) in pins.iter().zip(&t.ids) {
            assert_eq!(*id, db.iterm_id(name, pin).unwrap(), "{name}/{pin}: id");
            terms += 1;
        }
        assert_eq!(t.fixed, db.inst_is_fixed(name), "{name}: fixed");
        assert_eq!(t.dont_touch, db.inst_is_do_not_touch(name), "{name}: do-not-touch");
        fixed += usize::from(t.fixed);
    }
    assert!(terms > 0 && fixed > 0, "terminals and a fixed instance seen: {terms}, {fixed}");
    #[cfg(feature = "gen-write")]
    assert!(got.iter().flatten().any(|t| t.dont_touch), "the do-not-touch instance seen");
}
