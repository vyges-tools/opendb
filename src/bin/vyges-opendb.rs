// SPDX-License-Identifier: Apache-2.0
//! `vyges-opendb` — OpenROAD's OpenDB (libodb) design-database CLI, shipped by `vyges install opendb`.
//!
//! A thin multi-tool over the safe [`vyges_opendb`] API (OpenROAD's OpenDB / libodb). Unix-only:
//! libodb is native C++ and is not built on non-unix targets.
//!
//! Subcommands:
//!   info                 read a `.odb` and print a one-line block summary (read path).
//!   insert-eco-buffers   splice ECO buffers into a `.odb` (Loom step; LibreLane-compatible
//!                        `Odb.InsertECOBuffers` database surgery). Legalization is separate.
//!
//! Arg parsing is deliberately hand-rolled (no clap) to match the rest of the suite and keep
//! the dependency surface minimal.
use serde::Deserialize;
use vyges_opendb::{eco, report, Db};

/// A diagnostic as a structured event (`vyges-events/1.0`) rather than a bare stderr line: `usage:`
/// and indented help stay plain; `vyges-opendb: error: …` is ODB-ERROR, `[WARNING] …` ODB-WARNING;
/// a step's `<step>: …` status line is information under `ODB-<STEP>`.
fn diag_line(msg: String) {
    use vyges_events::{emit, Event, Severity};
    if msg.starts_with("usage:") || msg.starts_with(' ') || msg.is_empty() {
        eprintln!("{msg}");
        return;
    }
    let (severity, code, text) = if let Some(t) = msg.strip_prefix("vyges-opendb: error: ") {
        (Severity::Error, "ODB-ERROR".to_string(), t.to_string())
    } else if let Some(t) = msg.strip_prefix("[ERROR] ") {
        (Severity::Error, "ODB-ERROR".to_string(), t.to_string())
    } else if let Some(t) = msg.strip_prefix("[WARNING] ") {
        (Severity::Warn, "ODB-WARNING".to_string(), t.to_string())
    } else {
        match msg.split_once(": ") {
            Some((step, _)) if !step.is_empty() && step.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') => {
                (Severity::Info, format!("ODB-{}", step.to_ascii_uppercase()), msg.clone())
            }
            _ => (Severity::Info, "ODB-INFO".to_string(), msg.clone()),
        }
    };
    emit(&Event::new("vyges-opendb", severity, text).with_code(code));
}

macro_rules! diag {
    ($($t:tt)*) => { diag_line(format!($($t)*)) };
}


type Fail = Box<dyn std::error::Error>;

const USAGE: &str = "\
vyges opendb — the OpenDB (libodb) design database

usage:
  vyges opendb <command> [options]

commands:
  info                --input <f.odb>
                      Print a one-line summary: block name + inst/net/bterm counts.

  insert-eco-buffers  --input <in.odb> --output <out.odb> [--config <eco.json>]
                      Insert ECO buffers (INSERT_ECO_BUFFERS in the config) into the design.

  insert-eco-diodes   --input <in.odb> --output <out.odb> [--config <eco.json>]
                      Tie antenna diodes (INSERT_ECO_DIODES in the config) onto target nets.

  manual-global-placement  --input <in.odb> --output <out.odb> [--config <cfg.json>]
                      Set instance origins (MANUAL_GLOBAL_PLACEMENT in the config).

  manual-macro-placement   --input <in.odb> --output <out.odb> [--config <cfg.json>] [--placement <f.cfg>] [--fixed]
                      Place + orient macros (MANUAL_MACRO_PLACEMENT in the config).

  diodes-on-ports     --input <in.odb> --output <out.odb> [--config <cfg.json>]
                      Tie antenna diodes onto I/O port nets (DIODES_ON_PORTS in the config).

  cell-frequency-tables     --input <f.odb>
                      Print a JSON table of instance count per master cell (report).

  report-disconnected-pins  --input <f.odb>
                      Print a JSON list of pins/ports with no net (report).
  place-diodes              --input <f.odb> [--output <f.odb>] [--threshold UM]
                      Insert antenna diodes on long nets (LibreLane Odb.FuzzyDiodePlacement /
                      Odb.PortDiodePlacement). Geometric heuristic, not ratio analysis.
  check-antenna-properties  --input <f.odb> [--cell NAME]...
                      Report pins whose LEF states no antenna gate/diffusion area (report).
                      Defaults to every master the design instantiates.

  set-power-connections     --input <in.odb> --output <out.odb> [--config <cfg.json>]
                      Wire instance pins to (power) nets (SET_POWER_CONNECTIONS in the config).

  add-obstructions          --input <in.odb> --output <out.odb> [--config <cfg.json>]
                      Add routing/PDN obstruction rects (OBSTRUCTIONS in the config).

  remove-obstructions       --input <in.odb> --output <out.odb>
                      Remove all obstructions.

  eliminate-dead-logic      --input <in.odb> --output <out.odb>
                      Remove logic that reaches no output port (the reference's eliminate_dead_logic).

  write-verilog-header      --input <f.odb> [--output <f.v>]
                      Emit a Verilog module header (ports + directions).

  write-verilog             --input <f.odb> [--output <f.v>] [--include-pwr-gnd] [--remove-cell MASTER]...
                      Write the block's netlist as structural Verilog: ports, wires, every
                      instance with its connected pins (flat blocks).

  report-wire-length        --input <f.odb> [--threshold <um>] [--report-out <csv>]
                      Every routed net's length, longest first, as JSON; with --threshold, exit 1
                      when the longest is above it (report).

  report-connectivity       --input <f.odb>
                      Dump the netlist connectivity graph as JSON (report).

  color-masks               --input <in.odb> [--output <out.odb>] [--lef <tech.lef>]...
                            [--same-mask-spacing LAYER:DBU]...
                            [--check-only] [--parity-only] [--report <f.json>] [--fail-on-findings]
                            [--require-coloured]
                      Colour routed wires on multi-mask layers by track parity (DEF TRACKS MASK, or
                      mask 1 on the first track), and power-grid shapes that sit on one track (their
                      via landings follow), keep pre-coloured shapes; then recolour whole polygons
                      where parity breaks a same-mask rule and a two-colouring exists (pre-coloured
                      shapes never flipped; --parity-only skips this); then check: off-track,
                      wrong-way, multi-track, uncoloured, same-mask pairs under the spacing, odd
                      cycles (report). --require-coloured: exit 3, REFUSED, when any shape on a
                      multi-mask layer is still uncoloured afterwards (the tapeout gate).

  check-gds-layers          --gds <f.gds|f.oas> [--allowed-pairs <f.txt>]
                            [--map <f.map> (--lef <tech.lef> | --input <f.odb>)] [--check-map]
                            [--report <f.json>]
                      The (layer, datatype) pairs a finished layout uses, checked: every pair on
                      the allowed list (--allowed-pairs); no drawn shape on a pair the map sends
                      UNCOLOURED shapes of a multi-mask layer to, unless coloured metal of the layer
                      covers it (--map with the tech); with
                      --check-map, no map target outside the allowed list. Exit 3, REFUSED, on any
                      finding; 2 when no check was asked for or the file holds no shapes.

  check-enclosure-edge      (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... [--def <f.def>])
                            [--report <f.json>] [--fail-on-findings]
                      LEF58 ENCLOSUREEDGE rules of the cut layers, read from the layer's own LEF
                      text: OPPOSITE and OPPOSITE NOCONCAVECORNER checked on every routed and
                      special-wire cut against the merged metal above; every other form listed as
                      not checked with its clause; without a block only the rules are read (report).

  check-eol-enclosure       (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... [--def <f.def>])
                            [--min-side <um>] [--report <f.json>] [--fail-on-findings]
                      LEF58 EOLENCLOSURE rules of the cut layers, read from the layer's own LEF text:
                      the overhang of every routed and special-wire cut onto an end-of-line edge of
                      the metal below and/or above (all edges, or SHORTEDGEONLY / LONGEDGEONLY, with
                      an exact overhang); every other form listed as not checked with its clause;
                      without a block only the rules are read (report). --min-side: an
                      edge with a shorter side beside it is no line end.

  check-prl-two-sides       (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... [--def <f.def>])
                            [--report <f.json>] [--fail-on-findings]
                      LEF58 PRLTWOSIDESSPACING rules of the cut layers, read from the layer's own LEF
                      text: the centre-to-centre spacing of every pair of routed and special-wire
                      cuts of the named classes, prlSpacing when their PRLs fall in the two ranges,
                      nonPrlSpacing otherwise; every other form listed as not checked (report).

  check-mask-balance        (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... --def <f.def>)
                            --balance-window <um> --balance-step <um> --balance-range <lo>,<hi>
                            [--report <f.json>] [--fail-on-findings]
                      Mask-1 share of the metal on every multi-mask routing layer, per window of the
                      die (design of every mask, uncoloured design and cell metal, fill of every
                      mask; merged per category): each window outside the closed range is reported.
                      No defaults: window, step and range are required (report).

  read-3dblox               --input <f.3dbx> --output <out.odb> [--into <in.odb>]
                      Read a 3Dblox assembly (the 2.5D/3D interchange format) into a
                      database, so it can be linted or queried. Reports anything the
                      format expresses and the database cannot.
  view-3dblox               --input <f.3dbx|f.odb> --output <out.svg|out.png> [--heatmap]
                            [--top <chip>] [--scale <n>]
                      Draw the assembly: cross-section + plan, with any check-3dblox
                      findings listed on it. Format follows the output extension.
                      --heatmap shades MEASURED die-to-die misalignment onto the
                      plan view (from check-d2d); it is not a yield prediction.
  check-d2d                 --input <stack.3dbx> | --top <a.bmap> --bottom <b.bmap>
                            [--offset-x <um>] [--offset-y <um>] [--flip-x]
                            [--tolerance <um>]
                      Check a die-to-die interface: unmated bumps, misalignment, net
                      and bump-cell mismatch across the bond. Emits JSON.
  check-3d-nets             --input <stack.3dbx> [--tolerance <um>] [--no-tsv-inference]
                      Check net continuity across the whole stack: a net a die cannot
                      carry from one face to the other, and nets the bonding shorts
                      together. Emits JSON.
  check-3dblox              --input <f.odb>
                      3D/chiplet structural sign-off lint; reports violations as JSON (check).

  apply-eco-plan            --input <in.odb> --plan <plan.json> --output <out.odb>
                      Replay a timing-repair plan (all-or-nothing) into the design.

  custom-io-placement       --input <in.odb> --output <out.odb> [--config <cfg.json>]
                      Place I/O port pins (CUSTOM_IO_PLACEMENT in the config).

  write-def                 --input <f.odb> --output <f.def>
  read-gds                  --input <f.gds|f.oas> [--output <f.gds|f.oas>]   (odb gdsin / gdsout)
  write-gds                 (--input <f.odb> | --lef <f.lef>... --def <f.def>) --map <f.map>
                            [--allowed-pairs <f.txt>] --gds <cells.gds>... --output <f.gds|f.oas>
                      Export the design to a DEF 5.8 file (libodb v1 LEF/DEF I/O).

  read-def                  --input <in.odb> --def <f.def> --output <out.odb>
                      Import a DEF into the design (libodb v1 LEF/DEF I/O).

  import                    --lef <tech.lef> [--lef <lib.lef>]... [--def <f.def>]
                            [--verilog <f.v> [--top <module>] [--module-cache-mb N]]
                            --output <out.odb>
                      Build a database from LEF + DEF or a structural Verilog netlist,
                      starting from nothing. The FIRST --lef creates the tech. A netlist of
                      several modules is linked into a flat design (read_verilog + link_design).

  apply-def-template        --input <in.odb> --template <f.def> --output <out.odb>
                      Apply a template DEF's floorplan (Odb.ApplyDEFTemplate).

  fields              [--class <dbClass>] [--writable]
                      List the generated instrumentation fields (discovery; JSON).

  get                 --input <f.odb> --class <dbClass> --field <name> [--key <k>]...
                      Read any generated field by (class, field) + addressing keys (JSON).

  set                 --input <in.odb> --output <out.odb> --class <dbClass> --field <name>
                      [--key <k>]... [--value <v>]...
                      Apply a generated setter (requires a build with --features gen-write).

  --version, -V       Print the version.
  --help,    -h       Print this help.
";

// On Linux the whole binary (Rust, C and C++) allocates through TCMalloc, as the reference does: naming
// the crate links it in place of `malloc` and `operator new`. See Cargo.toml for the pin.
// Not when this file is built into the library as `cli_main` (feature `suite`): the suite's binaries link
// it themselves.
#[cfg(all(feature = "tcmalloc", not(feature = "suite")))]
extern crate vyges_tcmalloc_lib;

pub fn main() {
    // Centralize libodb's native (C++ utl::Logger) diagnostics through vyges-events, alongside the
    // Rust-surface events — so everything odb emits lands in the MCP causal trail.
    vyges_opendb::init_events_logging();
    if let Err(e) = run() {
        diag!("vyges-opendb: error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Fail> {
    // `vyges mcp` appends `--json` to every engine call (the Loom envelope convention). Our read
    // subcommands already emit JSON and the rest write files, so accept it globally as a no-op —
    // otherwise every opendb call through MCP dies on "unknown argument: --json".
    let mut args = std::env::args().skip(1).filter(|a| a != "--json");
    let cmd = args.next().unwrap_or_default();
    match cmd.as_str() {
        "info" => info(args),
        "insert-eco-buffers" => insert_eco_buffers(args),
        "insert-eco-diodes" => insert_eco_diodes(args),
        "manual-global-placement" => manual_global_placement(args),
        "manual-macro-placement" => manual_macro_placement(args),
        "diodes-on-ports" => diodes_on_ports(args),
        "cell-frequency-tables" => cell_frequency_tables(args),
        "report-disconnected-pins" => report_disconnected_pins(args),
        "check-antenna-properties" => check_antenna_properties(args),
        "place-diodes" => place_diodes(args),
        "set-power-connections" => set_power_connections(args),
        "add-obstructions" => add_obstructions(args),
        "remove-obstructions" => remove_obstructions(args),
        "eliminate-dead-logic" => eliminate_dead_logic(args),
        "write-verilog-header" => write_verilog_header(args),
        "write-verilog" => write_verilog(args),
        "report-wire-length" => report_wire_length(args),
        "read-3dblox" => read_3dblox(args),
        "view-3dblox" => view_3dblox(args),
        "check-d2d" => check_d2d(args),
        "check-3d-nets" => check_3d_nets(args),
        "check-3dblox" => check_3dblox(args),
        "apply-eco-plan" => apply_eco_plan(args),
        "report-connectivity" => report_connectivity(args),
        "custom-io-placement" => custom_io_placement(args),
        "write-def" => write_def(args),
        "read-gds" => read_gds(args),
        "write-gds" => write_gds(args),
        "color-masks" => color_masks(args),
        "check-gds-layers" => check_gds_layers(args),
        "check-enclosure-edge" => check_enclosure_edge(args),
        "check-eol-enclosure" => check_eol_enclosure(args),
        "check-prl-two-sides" => check_prl_two_sides(args),
        "check-mask-balance" => check_mask_balance(args),
        "read-def" => read_def(args),
        "import" => import(args),
        "apply-def-template" => apply_def_template(args),
        "fields" => fields(args),
        "get" => get(args),
        "set" => set(args),
        "-V" | "--version" => {
            println!("vyges-opendb {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "--describe" => {
            println!("{TOOL_DESCRIBE}");
            Ok(())
        }
        "" | "-h" | "--help" => {
            print!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command '{other}'. Try 'vyges-opendb --help'.").into()),
    }
}

/// Tool-level contract (`vyges-opendb --describe`). Per-step contracts stay on the steps
/// (`vyges-opendb <step> --describe`); this one declares what the *binary* is and which schema it
/// speaks, so a caller can interrogate it without already knowing a step name — the uniform
/// interrogation point every other Vyges engine already offers.
///
/// Deliberately carries no `invocation`: this binary is not callable as a single operation, and a
/// descriptor without one is ignored by MCP's engine parser rather than exposed as a broken tool.
///
/// The whole crate moves in unison — the step surface is a function of the pinned upstream
/// OpenROAD odb source (`vyges-opendb-lib`, `openroad-pin.yaml`), not an independently versioned
/// list — so `steps` ships and is reviewed with the dispatch table it describes.
const TOOL_DESCRIBE: &str = r#"{
  "schema": "vyges-tool-descriptor/1.1",
  "kind": "multi-step",
  "name": "opendb",
  "summary": "OpenDB (.odb) database surgery, inspection, and D2D/3D checks",
  "describe_per_step": true,
  "steps": [
    "info",
    "insert-eco-buffers",
    "insert-eco-diodes",
    "manual-global-placement",
    "manual-macro-placement",
    "diodes-on-ports",
    "cell-frequency-tables",
    "report-disconnected-pins",
    "check-antenna-properties",
    "place-diodes",
    "set-power-connections",
    "add-obstructions",
    "remove-obstructions",
    "eliminate-dead-logic",
    "write-verilog-header",
    "write-verilog",
    "report-wire-length",
    "read-3dblox",
    "view-3dblox",
    "check-d2d",
    "check-3d-nets",
    "check-3dblox",
    "apply-eco-plan",
    "report-connectivity",
    "custom-io-placement",
    "write-def",
    "read-gds",
    "write-gds",
    "color-masks",
    "check-gds-layers",
    "check-enclosure-edge",
    "check-eol-enclosure",
    "check-prl-two-sides",
    "check-mask-balance",
    "read-def",
    "import",
    "apply-def-template",
    "fields",
    "get",
    "set"
  ]
}"#;

/// `info --input <f.odb>` — read a design and print a one-line summary.
fn info(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let mut input = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "-h" | "--help" => {
                diag!("usage: vyges-opendb info --input <f.odb>");
                return Ok(());
            }
            other => return Err(format!("info: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("info: --input <f.odb> required")?;
    let db = Db::open(&input)?;
    println!(
        "{input}: block={} insts={} nets={} bterms={}",
        db.block_name(),
        db.num_insts(),
        db.num_nets(),
        db.num_bterms(),
    );
    Ok(())
}

#[derive(Deserialize, Default)]
struct EcoConfig {
    #[serde(rename = "INSERT_ECO_BUFFERS", default)]
    insert_eco_buffers: Vec<eco::EcoBuffer>,
}

/// Machine-readable step contract (the Vyges/Loom step convention): identity, the CLI args, and
/// the config schema — so an orchestrator (Sley / Loom auto-mode) can introspect a step without
/// running it. `insert-eco-buffers --describe` emits this; every step ships the same shape.
const INSERT_ECO_BUFFERS_DESCRIBE: &str = r#"{
  "step": "insert-eco-buffers",
  "summary": "Splice ECO buffers into a placed .odb (database surgery; legalization is a separate step).",
  "librelane_equivalent": "Odb.InsertECOBuffers",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output .odb after ECO" },
    { "name": "--config", "kind": "config", "type": "path", "required": false, "description": "JSON with INSERT_ECO_BUFFERS (default: no-op)" }
  ],
  "config_schema": {
    "INSERT_ECO_BUFFERS": {
      "type": "array",
      "description": "buffers to insert; each rewires the target pin's driver through a new buffer",
      "item": {
        "target": { "type": "string", "description": "instance/pin to buffer, e.g. inst42/A" },
        "buffer": { "type": "string", "description": "library cell master, e.g. sky130_fd_sc_hd__buf_2" }
      }
    }
  }
}"#;

/// `insert-eco-buffers --input <in.odb> --output <out.odb> [--config <eco.json>] | --describe`.
fn insert_eco_buffers(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut config) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--config" | "-c" => config = args.next(),
            "--describe" => {
                println!("{INSERT_ECO_BUFFERS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb insert-eco-buffers --input <in.odb> --output <out.odb> --config <eco.json>");
                diag!("       vyges-opendb insert-eco-buffers --describe   # JSON step contract");
                return Ok(());
            }
            other => return Err(format!("insert-eco-buffers: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("insert-eco-buffers: --input <in.odb> required")?;
    let output = output.ok_or("insert-eco-buffers: --output <out.odb> required")?;
    let cfg: EcoConfig = match config {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p)?)?,
        None => EcoConfig::default(),
    };

    let mut db = Db::open(&input)?;
    let n = eco::insert_eco_buffers(&mut db, &cfg.insert_eco_buffers)?;
    db.write(&output)?;
    diag!("insert-eco-buffers: inserted {n} buffer(s), {input} -> {output}");
    Ok(())
}

#[derive(Deserialize, Default)]
struct DiodeConfig {
    #[serde(rename = "INSERT_ECO_DIODES", default)]
    insert_eco_diodes: Vec<eco::EcoDiode>,
}

const INSERT_ECO_DIODES_DESCRIBE: &str = r#"{
  "step": "insert-eco-diodes",
  "summary": "Tie antenna diodes onto target nets in a placed .odb (database surgery; a diode is a leaf, no rewiring).",
  "librelane_equivalent": "Odb.InsertECODiodes",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output .odb after ECO" },
    { "name": "--config", "kind": "config", "type": "path", "required": false, "description": "JSON with INSERT_ECO_DIODES (default: no-op)" }
  ],
  "config_schema": {
    "INSERT_ECO_DIODES": {
      "type": "array",
      "description": "diodes to insert; each ties an antenna diode onto the target pin's net (no rewiring)",
      "item": {
        "target": { "type": "string", "description": "instance/pin whose net gets a diode, e.g. inst42/A" },
        "diode":  { "type": "string", "description": "antenna-diode master, e.g. sky130_fd_sc_hd__diode_2" }
      }
    }
  }
}"#;

/// `insert-eco-diodes --input <in.odb> --output <out.odb> [--config <eco.json>] | --describe`.
fn insert_eco_diodes(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut config) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--config" | "-c" => config = args.next(),
            "--describe" => {
                println!("{INSERT_ECO_DIODES_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb insert-eco-diodes --input <in.odb> --output <out.odb> --config <eco.json>");
                diag!("       vyges-opendb insert-eco-diodes --describe   # JSON step contract");
                return Ok(());
            }
            other => return Err(format!("insert-eco-diodes: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("insert-eco-diodes: --input <in.odb> required")?;
    let output = output.ok_or("insert-eco-diodes: --output <out.odb> required")?;
    let cfg: DiodeConfig = match config {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p)?)?,
        None => DiodeConfig::default(),
    };

    let mut db = Db::open(&input)?;
    let n = eco::insert_eco_diodes(&mut db, &cfg.insert_eco_diodes)?;
    db.write(&output)?;
    diag!("insert-eco-diodes: inserted {n} diode(s), {input} -> {output}");
    Ok(())
}

#[derive(Deserialize, Default)]
struct GlobalPlacementConfig {
    #[serde(rename = "MANUAL_GLOBAL_PLACEMENT", default)]
    manual_global_placement: Vec<eco::GlobalPlacement>,
}

const MANUAL_GLOBAL_PLACEMENT_DESCRIBE: &str = r#"{
  "step": "manual-global-placement",
  "summary": "Set instance origins in a .odb before global placement (database surgery).",
  "librelane_equivalent": "Odb.ManualGlobalPlacement",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output .odb after placement" },
    { "name": "--config", "kind": "config", "type": "path", "required": false, "description": "JSON with MANUAL_GLOBAL_PLACEMENT (default: no-op)" }
  ],
  "config_schema": {
    "MANUAL_GLOBAL_PLACEMENT": {
      "type": "array",
      "description": "instances to fix at an origin",
      "item": {
        "instance": { "type": "string",  "description": "instance name" },
        "x":        { "type": "integer", "description": "origin x in DBU" },
        "y":        { "type": "integer", "description": "origin y in DBU" }
      }
    }
  }
}"#;

/// `manual-global-placement --input <in.odb> --output <out.odb> [--config <cfg.json>] | --describe`.
fn manual_global_placement(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut config) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--config" | "-c" => config = args.next(),
            "--describe" => {
                println!("{MANUAL_GLOBAL_PLACEMENT_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb manual-global-placement --input <in.odb> --output <out.odb> --config <cfg.json>");
                return Ok(());
            }
            other => return Err(format!("manual-global-placement: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("manual-global-placement: --input <in.odb> required")?;
    let output = output.ok_or("manual-global-placement: --output <out.odb> required")?;
    let cfg: GlobalPlacementConfig = match config {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p)?)?,
        None => GlobalPlacementConfig::default(),
    };

    let mut db = Db::open(&input)?;
    let n = eco::manual_global_placement(&mut db, &cfg.manual_global_placement)?;
    db.write(&output)?;
    diag!("manual-global-placement: placed {n} instance(s), {input} -> {output}");
    Ok(())
}

#[derive(Deserialize, Default)]
struct MacroPlacementConfig {
    #[serde(rename = "MANUAL_MACRO_PLACEMENT", default)]
    manual_macro_placement: Vec<eco::MacroPlacement>,
}

const MANUAL_MACRO_PLACEMENT_DESCRIBE: &str = r#"{
  "step": "manual-macro-placement",
  "summary": "Place + orient macros in a .odb (database surgery).",
  "librelane_equivalent": "Odb.ManualMacroPlacement",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output .odb after placement" },
    { "name": "--config", "kind": "config", "type": "path", "required": false, "description": "JSON with MANUAL_MACRO_PLACEMENT (default: no-op)" },
    { "name": "--placement", "kind": "config", "type": "path", "required": false, "description": "placement file, one `instance x y orientation` per line: microns (exact decimals, truncated to DBU, then snapped to 5 DBU), LEF (N S W E FN FS FW FE) or database orientation, # comments" },
    { "name": "--fixed", "kind": "flag", "type": "bool", "required": false, "description": "placement status FIRM (default PLACED)" }
  ],
  "config_schema": {
    "MANUAL_MACRO_PLACEMENT": {
      "type": "array",
      "description": "macros to place + orient",
      "item": {
        "instance": { "type": "string",  "description": "macro instance name" },
        "x":        { "type": "integer", "description": "origin x in DBU" },
        "y":        { "type": "integer", "description": "origin y in DBU" },
        "orient":   { "type": "string",  "description": "R0/R90/R180/R270/MX/MY/MXR90/MYR90 (optional)" }
      }
    }
  }
}"#;

/// `manual-macro-placement --input <in.odb> --output <out.odb> [--config <cfg.json>] | --describe`.
fn manual_macro_placement(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut config, mut placement, mut fixed) = (None, None, None, None, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--config" | "-c" => config = args.next(),
            "--placement" => placement = args.next(),
            "--fixed" | "-f" => fixed = true,
            "--describe" => {
                println!("{MANUAL_MACRO_PLACEMENT_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb manual-macro-placement --input <in.odb> --output <out.odb> [--config <cfg.json>] [--placement <f.cfg>] [--fixed]");
                return Ok(());
            }
            other => return Err(format!("manual-macro-placement: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("manual-macro-placement: --input <in.odb> required")?;
    let output = output.ok_or("manual-macro-placement: --output <out.odb> required")?;
    let cfg: MacroPlacementConfig = match config {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p)?)?,
        None => MacroPlacementConfig::default(),
    };

    let mut db = Db::open(&input)?;
    let mut specs = cfg.manual_macro_placement;
    if let Some(p) = placement {
        specs.extend(eco::parse_macro_placement(&std::fs::read_to_string(&p)?, i64::from(db.block_get_db_units_per_micron()))?);
    }
    let n = eco::manual_macro_placement(&mut db, &specs, fixed)?;
    db.write(&output)?;
    diag!("manual-macro-placement: placed {n} macro(s), {input} -> {output}");
    Ok(())
}

#[derive(Deserialize, Default)]
struct DiodesOnPortsConfig {
    #[serde(rename = "DIODES_ON_PORTS")]
    diodes_on_ports: Option<eco::DiodesOnPorts>,
}

const DIODES_ON_PORTS_DESCRIBE: &str = r#"{
  "step": "diodes-on-ports",
  "summary": "Tie antenna diodes onto I/O port nets in a placed .odb (database surgery).",
  "librelane_equivalent": "Odb.DiodesOnPorts",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output .odb after ECO" },
    { "name": "--config", "kind": "config", "type": "path", "required": false, "description": "JSON with DIODES_ON_PORTS (default: no-op)" }
  ],
  "config_schema": {
    "DIODES_ON_PORTS": {
      "type": "object",
      "description": "tie an antenna diode onto each selected port's net",
      "item": {
        "diode": { "type": "string", "description": "antenna-diode master, e.g. sky130_fd_sc_hd__diode_2" },
        "ports": { "type": "array",  "description": "specific port names; omitted/empty = all ports" }
      }
    }
  }
}"#;

/// `diodes-on-ports --input <in.odb> --output <out.odb> [--config <cfg.json>] | --describe`.
fn diodes_on_ports(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut config) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--config" | "-c" => config = args.next(),
            "--describe" => {
                println!("{DIODES_ON_PORTS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb diodes-on-ports --input <in.odb> --output <out.odb> --config <cfg.json>");
                return Ok(());
            }
            other => return Err(format!("diodes-on-ports: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("diodes-on-ports: --input <in.odb> required")?;
    let output = output.ok_or("diodes-on-ports: --output <out.odb> required")?;
    let cfg: DiodesOnPortsConfig = match config {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p)?)?,
        None => DiodesOnPortsConfig::default(),
    };

    let mut db = Db::open(&input)?;
    let n = match &cfg.diodes_on_ports {
        Some(spec) => eco::diodes_on_ports(&mut db, spec)?,
        None => 0,
    };
    db.write(&output)?;
    diag!("diodes-on-ports: inserted {n} diode(s), {input} -> {output}");
    Ok(())
}

const CELL_FREQUENCY_TABLES_DESCRIBE: &str = r#"{
  "step": "cell-frequency-tables",
  "summary": "Report instance count per master cell as JSON (read-only).",
  "librelane_equivalent": "Odb.CellFrequencyTables",
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": true, "description": "input .odb design" }
  ],
  "output": "JSON array of { master, count } on stdout, most-used first"
}"#;

/// `cell-frequency-tables --input <f.odb> | --describe` — read-only report to stdout (JSON).
fn cell_frequency_tables(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let mut input = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--describe" => {
                println!("{CELL_FREQUENCY_TABLES_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb cell-frequency-tables --input <f.odb>");
                return Ok(());
            }
            other => return Err(format!("cell-frequency-tables: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("cell-frequency-tables: --input <f.odb> required")?;
    let db = Db::open(&input)?;
    println!("{}", serde_json::to_string_pretty(&report::cell_frequency_table(&db))?);
    Ok(())
}

const REPORT_DISCONNECTED_PINS_DESCRIBE: &str = r#"{
  "step": "report-disconnected-pins",
  "summary": "Count disconnected pins, and the critical ones that likely leave a dead design, as JSON (read-only). Exit 1 when any is critical.",
  "librelane_equivalent": "Odb.ReportDisconnectedPins + Checker.DisconnectedPins",
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": true, "description": "input .odb design" },
    { "name": "--ignore-module", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "a block or master name to skip (IGNORE_DISCONNECTED_MODULES)" }
  ],
  "rules": "An instance pin is connected when it has a net; a port when its net reaches an instance pin. Critical, for the block: every input, output, power or ground inout when none of that kind is connected. For an instance, the first of: disconnected inputs; every output when none is connected; disconnected power inouts; disconnected ground inouts. Instances named clkload* (dummy clock loads) are skipped.",
  "output": "JSON object on stdout: disconnected_pin_count, critical_disconnected_pin_count, modules_checked, rows (each module with a disconnected pin), errors; metrics as design__disconnected_pin__count and design__critical_disconnected_pin__count",
  "exit": "0 when no pin is critical, 1 when any is, 2 when no module was checked"
}"#;

/// `report-disconnected-pins --input <f.odb> [--ignore-module M]... | --describe` — read-only report
/// to stdout (JSON); exit 1 on a critical disconnected pin, as `Checker.DisconnectedPins` errors.
fn report_disconnected_pins(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let mut input = None;
    let mut ignore = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--ignore-module" => ignore.extend(args.next()),
            "--describe" => {
                println!("{REPORT_DISCONNECTED_PINS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb report-disconnected-pins --input <f.odb> [--ignore-module M]...");
                return Ok(());
            }
            other => return Err(format!("report-disconnected-pins: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("report-disconnected-pins: --input <f.odb> required")?;
    let db = Db::open(&input)?;
    let report = report::disconnected_pin_report(&db, &ignore);
    for e in &report.errors {
        diag!("{e}");
    }
    diag!(
        "Found {} disconnected pin(s), of which {} are critical.",
        report.disconnected_pin_count, report.critical_disconnected_pin_count
    );
    let mut out = serde_json::to_value(&report)?;
    out["metrics"] = serde_json::json!({
        "design__disconnected_pin__count": report.disconnected_pin_count,
        "design__critical_disconnected_pin__count": report.critical_disconnected_pin_count,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    // A pass word never comes from a run that looked at nothing.
    if report.modules_checked == 0 {
        std::process::exit(2);
    }
    fail_on(report.critical_disconnected_pin_count)
}

/// The narrowest site any row uses, in DBU — `0` when the design has no rows.
fn min_site_width(db: &Db) -> i64 {
    (0..db.num_rows().unwrap_or(0))
        .filter_map(|i| db.nth_row(i).ok().flatten())
        .map(|(_, site, _)| db.site_get_width(&site) as i64)
        .filter(|w| *w > 0)
        .min()
        .unwrap_or(0)
}

fn place_diodes(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    use vyges_opendb::diodes::{self, PortProtect, SideStrategy};
    let (mut input, mut output) = (None, None);
    let mut cell = "sky130_fd_sc_hd__diode_2".to_string();
    let mut pin = "DIODE".to_string();
    let (mut side, mut protect) = (SideStrategy::Source, PortProtect::In);
    let (mut threshold_um, mut seed, mut dry) = (None::<f64>, 1u64, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--diode-cell" | "-c" => cell = args.next().unwrap_or(cell),
            "--diode-pin" | "-p" => pin = args.next().unwrap_or(pin),
            "--side-strategy" => {
                let v = args.next().unwrap_or_default();
                side = SideStrategy::parse(&v)
                    .ok_or("--side-strategy: source|pin|balanced|random")?;
            }
            "--port-protect" => {
                let v = args.next().unwrap_or_default();
                protect = PortProtect::parse(&v).ok_or("--port-protect: none|in|out|both")?;
            }
            "--threshold" | "-t" => {
                threshold_um = Some(args.next().unwrap_or_default().parse()
                    .map_err(|_| "--threshold wants microns")?);
            }
            "--seed" => seed = args.next().unwrap_or_default().parse().unwrap_or(1),
            "--dry-run" => dry = true,
            "-h" | "--help" => {
                diag!("usage: vyges-opendb place-diodes --input <f.odb> [--output <f.odb>] \
                           [--diode-cell M] [--diode-pin P] [--side-strategy S] \
                           [--port-protect none|in|out|both] [--threshold UM] [--dry-run]");
                return Ok(());
            }
            other => return Err(format!("place-diodes: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("place-diodes: --input <f.odb> required")?;
    let mut db = Db::open(&input)?;
    let dbu = db.dbu_per_micron().max(1) as f64;
    // ⚠️ **The default is `200 x the MINIMUM site width`**, as the reference documents, and it is
    // resolved from the design rather than hard-coded — a hard-coded micron default would be
    // wrong on every technology but the one it was measured on.
    let threshold_dbu = match threshold_um {
        Some(um) => (um * dbu) as i64,
        // The MINIMUM site width across the design's rows — resolved from the technology, not
        // hard-coded, because a micron default is wrong on every process but the measured one.
        None => 200 * min_site_width(&db),
    };
    let opts = diodes::Options {
        diode_cell: cell, diode_pin: pin, threshold_dbu, side_strategy: side,
        port_protect: protect, seed,
    };
    let plan = diodes::plan(&db, &opts);
    diag!("place-diodes: threshold {} dbu, {} diode(s) planned", threshold_dbu, plan.len());
    if !dry {
        // 🔒 Reuses the existing transactional leaf-tie primitive rather than raw setters, so
        // these edits are journaled and `eco_try` can roll them back.
        for d in &plan {
            db.insert_diode_on_net(&d.net, &opts.diode_cell, &d.name, d.x, d.y)?;
            db.set_inst_orient(&d.name, &d.orient)?;
        }
        if let Some(out) = output.as_deref() {
            db.write(out)?;
        }
    }
    println!("{}", serde_json::to_string_pretty(&plan)?);
    Ok(())
}

fn check_antenna_properties(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut cells) = (None, Vec::new());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            // ⚠️ Repeatable, as the reference's `-c/--cell-name` is (`multiple=True`).
            "--cell" | "-c" => cells.extend(args.next()),
            "-h" | "--help" => {
                diag!("usage: vyges-opendb check-antenna-properties --input <f.odb> \
                           [--cell NAME]...");
                return Ok(());
            }
            other => {
                return Err(format!("check-antenna-properties: unknown argument: {other}").into())
            }
        }
    }
    let input = input.ok_or("check-antenna-properties: --input <f.odb> required")?;
    let db = Db::open(&input)?;
    // ⛔ No `--cell` means every master the design instantiates, not "nothing". The reference
    // requires the flag, but its caller passes the macro list; defaulting to nothing here would
    // make the common invocation report clean without looking at anything.
    if cells.is_empty() {
        let mut seen: std::collections::BTreeSet<String> = Default::default();
        for i in 0..db.num_insts() {
            seen.insert(db.inst_master(&db.nth_inst_name(i)));
        }
        cells = seen.into_iter().collect();
    }
    let report = report::antenna_properties(&db, &cells);
    let flagged: usize = report.iter().map(|e| e.inout.len() + e.input.len() + e.output.len()).sum();
    for e in &report {
        if !e.inout.is_empty() {
            diag!("[WARNING] Cell '{}' has ({}) inout pin(s) with neither antenna gate nor \
                       diffusion information. They might be disconnected.", e.cell, e.inout.len());
        }
        if !e.input.is_empty() {
            diag!("[WARNING] Cell '{}' has ({}) input pin(s) without antenna gate \
                       information. They might not be connected to a gate.", e.cell, e.input.len());
        }
        if !e.output.is_empty() {
            diag!("[WARNING] Cell '{}' has ({}) output pin(s) without antenna diffusion \
                       information. They might not be driven.", e.cell, e.output.len());
        }
    }
    diag!("check-antenna-properties: {} cell(s) checked, {flagged} pin(s) flagged",
              report.len());
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[derive(Deserialize, Default)]
struct PowerConnectionsConfig {
    #[serde(rename = "SET_POWER_CONNECTIONS", default)]
    set_power_connections: Vec<eco::PowerConnection>,
}

const SET_POWER_CONNECTIONS_DESCRIBE: &str = r#"{
  "step": "set-power-connections",
  "summary": "Wire instance pins to (power) nets in a .odb (database surgery).",
  "librelane_equivalent": "Odb.SetPowerConnections",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output .odb" },
    { "name": "--config", "kind": "config", "type": "path", "required": false, "description": "JSON with SET_POWER_CONNECTIONS (default: no-op)" }
  ],
  "config_schema": {
    "SET_POWER_CONNECTIONS": {
      "type": "array",
      "item": {
        "instance": { "type": "string", "description": "instance name" },
        "pin":      { "type": "string", "description": "power/ground pin, e.g. VPWR" },
        "net":      { "type": "string", "description": "net to connect it to, e.g. VDD" }
      }
    }
  }
}"#;

/// `set-power-connections --input <in.odb> --output <out.odb> [--config <cfg.json>] | --describe`.
fn set_power_connections(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut config) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--config" | "-c" => config = args.next(),
            "--describe" => {
                println!("{SET_POWER_CONNECTIONS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb set-power-connections --input <in.odb> --output <out.odb> --config <cfg.json>");
                return Ok(());
            }
            other => return Err(format!("set-power-connections: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("set-power-connections: --input <in.odb> required")?;
    let output = output.ok_or("set-power-connections: --output <out.odb> required")?;
    let cfg: PowerConnectionsConfig = match config {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p)?)?,
        None => PowerConnectionsConfig::default(),
    };
    let mut db = Db::open(&input)?;
    let n = eco::set_power_connections(&mut db, &cfg.set_power_connections)?;
    db.write(&output)?;
    diag!("set-power-connections: connected {n} pin(s), {input} -> {output}");
    Ok(())
}

#[derive(Deserialize, Default)]
struct ObstructionsConfig {
    #[serde(rename = "OBSTRUCTIONS", default)]
    obstructions: Vec<eco::Obstruction>,
}

const ADD_OBSTRUCTIONS_DESCRIBE: &str = r#"{
  "step": "add-obstructions",
  "summary": "Add routing/PDN obstruction rectangles to a .odb (database surgery).",
  "librelane_equivalent": "Odb.AddPDNObstructions / Odb.AddRoutingObstructions",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output .odb" },
    { "name": "--config", "kind": "config", "type": "path", "required": false, "description": "JSON with OBSTRUCTIONS (default: no-op)" }
  ],
  "config_schema": {
    "OBSTRUCTIONS": {
      "type": "array",
      "item": {
        "layer": { "type": "string",  "description": "tech layer name, e.g. met1" },
        "llx":   { "type": "integer", "description": "lower-left x (DBU)" },
        "lly":   { "type": "integer", "description": "lower-left y (DBU)" },
        "urx":   { "type": "integer", "description": "upper-right x (DBU)" },
        "ury":   { "type": "integer", "description": "upper-right y (DBU)" }
      }
    }
  }
}"#;

/// `add-obstructions --input <in.odb> --output <out.odb> [--config <cfg.json>] | --describe`.
fn add_obstructions(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut config) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--config" | "-c" => config = args.next(),
            "--describe" => {
                println!("{ADD_OBSTRUCTIONS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb add-obstructions --input <in.odb> --output <out.odb> --config <cfg.json>");
                return Ok(());
            }
            other => return Err(format!("add-obstructions: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("add-obstructions: --input <in.odb> required")?;
    let output = output.ok_or("add-obstructions: --output <out.odb> required")?;
    let cfg: ObstructionsConfig = match config {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p)?)?,
        None => ObstructionsConfig::default(),
    };
    let mut db = Db::open(&input)?;
    let n = eco::add_obstructions(&mut db, &cfg.obstructions)?;
    db.write(&output)?;
    diag!("add-obstructions: added {n} obstruction(s), {input} -> {output}");
    Ok(())
}

/// `remove-obstructions --input <in.odb> --output <out.odb>` — clear all obstructions.
fn remove_obstructions(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output) = (None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "-h" | "--help" => {
                diag!("usage: vyges-opendb remove-obstructions --input <in.odb> --output <out.odb>");
                return Ok(());
            }
            other => return Err(format!("remove-obstructions: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("remove-obstructions: --input <in.odb> required")?;
    let output = output.ok_or("remove-obstructions: --output <out.odb> required")?;
    let mut db = Db::open(&input)?;
    let n = eco::remove_obstructions(&mut db);
    db.write(&output)?;
    diag!("remove-obstructions: removed {n} obstruction(s), {input} -> {output}");
    Ok(())
}

const ELIMINATE_DEAD_LOGIC_DESCRIBE: &str = r#"{
  "step": "eliminate-dead-logic",
  "summary": "Remove every standard cell whose output reaches no top-level output port, macro, pad or dont-touch object, then the nets left with no terminal; as the reference's eliminate_dead_logic (run after synthesis, before floorplanning). Flat blocks only.",
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true, "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true, "description": "output .odb design" }
  ],
  "output": "the design without its dead logic; counts on stderr"
}"#;

/// `eliminate-dead-logic --input <in.odb> --output <out.odb> | --describe`.
fn eliminate_dead_logic(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output) = (None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--describe" => {
                println!("{ELIMINATE_DEAD_LOGIC_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb eliminate-dead-logic --input <in.odb> --output <out.odb>");
                return Ok(());
            }
            other => return Err(format!("eliminate-dead-logic: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("eliminate-dead-logic: --input <in.odb> required")?;
    let output = output.ok_or("eliminate-dead-logic: --output <out.odb> required")?;
    let mut db = Db::open(&input)?;
    let (insts, nets) = db.eliminate_dead_logic()?;
    db.write(&output)?;
    // The reference's own report line, word for word.
    diag!("Removed {insts} unused instances and {nets} unused nets.");
    diag!("eliminate-dead-logic: {input} -> {output}");
    Ok(())
}

const WRITE_VERILOG_HEADER_DESCRIBE: &str = r#"{
  "step": "write-verilog-header",
  "summary": "Emit a Verilog module header (ports + directions) from a .odb (read-only).",
  "librelane_equivalent": "Odb.WriteVerilogHeader",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": false, "description": "write here instead of stdout" }
  ],
  "output": "Verilog module header text"
}"#;

const WRITE_VERILOG_DESCRIBE: &str = r#"{
  "step": "write-verilog",
  "summary": "Write the block's netlist as structural Verilog (ports, wires, instances, assigns) from a .odb (read-only).",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": false, "description": "write here instead of stdout" },
    { "name": "--include-pwr-gnd", "kind": "flag", "type": "bool", "required": false, "description": "keep supply ports, pins and nets" },
    { "name": "--remove-cell", "kind": "option", "type": "string", "required": false, "description": "leave out instances of this master (repeatable)" }
  ],
  "output": "Verilog netlist text"
}"#;

/// `write-verilog --input <f.odb> [--output <f.v>] [--include-pwr-gnd] [--remove-cell M]... | --describe`.
fn write_verilog(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut pg, mut remove) = (None, None, false, Vec::new());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--include-pwr-gnd" => pg = true,
            "--remove-cell" => remove.extend(args.next()),
            "--describe" => {
                println!("{WRITE_VERILOG_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb write-verilog --input <f.odb> [--output <f.v>] [--include-pwr-gnd] [--remove-cell MASTER]...");
                return Ok(());
            }
            other => return Err(format!("write-verilog: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("write-verilog: --input <f.odb> required")?;
    let text = vyges_opendb::verilog::write_verilog(&Db::open(&input)?, pg, &remove)?;
    match output {
        Some(p) => std::fs::write(&p, text)?,
        None => print!("{text}"),
    }
    Ok(())
}

/// `write-verilog-header --input <f.odb> [--output <f.v>] | --describe`.
fn write_verilog_header(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output) = (None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--describe" => {
                println!("{WRITE_VERILOG_HEADER_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb write-verilog-header --input <f.odb> [--output <f.v>]");
                return Ok(());
            }
            other => return Err(format!("write-verilog-header: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("write-verilog-header: --input <f.odb> required")?;
    let header = report::verilog_header(&Db::open(&input)?);
    match output {
        Some(p) => std::fs::write(&p, header)?,
        None => print!("{header}"),
    }
    Ok(())
}

const APPLY_ECO_PLAN_DESCRIBE: &str = r#"{
  "step": "apply-eco-plan",
  "summary": "Replay a timing-repair ECO plan (vyges-eco-plan-v1, as emitted by vyges-sta-si) into the design. All-or-nothing: any failing fix rolls the whole plan back. Does NOT legalize — run detailed placement, re-extract parasitics and re-time afterwards.",
  "librelane_equivalent": null,
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": true, "description": "input .odb design" },
    { "name": "--plan", "kind": "input", "type": "path", "required": true, "description": "ECO plan JSON (vyges-eco-plan-v1)" },
    { "name": "--output", "kind": "output", "type": "path", "required": true, "description": "output .odb" },
    { "name": "--any-design", "kind": "flag", "type": "bool", "required": false, "description": "skip the plan/design name check" }
  ],
  "output": "JSON { applied, inserted: [names] } on stdout"
}"#;

/// `apply-eco-plan --input <in.odb> --plan <p.json> --output <out.odb> | --describe`.
fn apply_eco_plan(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut plan, mut output) = (None, None, None);
    let mut strict = true;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--plan" | "-p" => plan = args.next(),
            "--output" | "-o" => output = args.next(),
            "--any-design" => strict = false,
            "--describe" => {
                println!("{APPLY_ECO_PLAN_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb apply-eco-plan --input <in.odb> --plan <plan.json> --output <out.odb> [--any-design]");
                return Ok(());
            }
            other => return Err(format!("apply-eco-plan: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("apply-eco-plan: --input <in.odb> required")?;
    let plan_path = plan.ok_or("apply-eco-plan: --plan <plan.json> required")?;
    let output = output.ok_or("apply-eco-plan: --output <out.odb> required")?;

    let plan_json = std::fs::read_to_string(&plan_path)
        .map_err(|e| format!("apply-eco-plan: cannot read {plan_path}: {e}"))?;
    let mut db = Db::open(&input)?;
    // OpenDB logs to stdout; keep this subcommand's stdout parseable.
    let (res, logs) = db.with_captured_logs(|db| {
        vyges_opendb::eco::apply_eco_plan(db, &plan_json, strict)
    });
    if !logs.is_empty() {
        eprint!("{logs}");
    }
    let applied = res?;
    db.write(&output)?;
    println!(
        "{}",
        serde_json::json!({ "applied": applied.applied, "inserted": applied.inserted })
    );
    Ok(())
}

const READ_3DBLOX_DESCRIBE: &str = r#"{
  "name": "read-3dblox",
  "summary": "read a 3Dblox 2.5D/3D assembly description into an OpenDB database",
  "maturity": "experimental",
  "provenance_limitations": [
      "Nested instance paths and virtual bonds (`bot: ~`) are read and reported as unrepresented.",
      "Polygonal regions collapse to their bounding rectangle; each loss is reported by name.",
      "One technology per database: a stack whose dies use different processes cannot be fully represented."
  ],
  "invocation": {
    "args_template": ["read-3dblox", "--input", "{input}", "--output", "{output}"],
    "optional": [ { "arg": "into", "flag": "--into" } ],
    "emits_json": false
  },
  "inputs": {
    "type": "object",
    "required": ["input", "output"],
    "properties": {
      "input":  { "type": "string", "description": "3Dblox assembly file (.3dbx)" },
      "output": { "type": "string", "description": "database to write" },
      "into":   { "type": "string", "description": "start from this database instead of an empty one" }
    }
  },
  "artifacts": [ { "role": "odb", "field": "output" } ]
}
"#;

const CHECK_3DBLOX_DESCRIBE: &str = r#"{
  "step": "check-3dblox",
  "summary": "3D/chiplet structural sign-off lint over a multi-die assembly: logical connectivity, floating chips, overlapping dies, unused internal_ext regions, connection-region overlap and mating-surface gap vs connection thickness, bump alignment, and alignment markers. Read-only: reports violations as markers, never modifies the design.",
  "librelane_equivalent": null,
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": true, "description": "input .odb design" }
  ],
  "output": "JSON { violations, categories: [{ category, count, markers: [{ name, comment }] }] } on stdout; exit 0 regardless of findings"
}"#;

/// `check-3dblox --input <f.odb> | --describe`.
/// Read a 3Dblox assembly into a database.
///
/// Without this the reader was library-only: everything needed to load a `.3dbx` existed, and no
/// one holding one could do anything with the shipped binary. `read-3dblox` + `check-3dblox` is
/// the pipeline — an assembly description in, structural findings out.
///
/// `--into` starts from an existing database (so a stack can be read on top of collateral that
/// is already loaded); without it the read starts from an empty one, which is the common case.
///
/// Behind `gen-write` because building an assembly means constructing chips through the generated
/// setter surface. Release builds enable it; a default build does not, and says so.
#[cfg(feature = "gen-write")]
fn read_3dblox(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut into) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--into" => into = args.next(),
            "--describe" => {
                println!("{READ_3DBLOX_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!(
                    "usage: vyges-opendb read-3dblox --input <f.3dbx> --output <out.odb> \
                     [--into <in.odb>]"
                );
                return Ok(());
            }
            other => return Err(format!("read-3dblox: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("read-3dblox: --input <f.3dbx> required")?;
    let output = output.ok_or("read-3dblox: --output <out.odb> required")?;
    let mut db = match &into {
        Some(p) => Db::open(p)?,
        None => Db::new(),
    };
    let lossy = db.read_3dblox(&input)?;
    db.write(&output)?;
    // What the format said and the database could not hold. Silence here would be the lie: a
    // polygonal bond region squared off to its bounding box is a different assembly.
    if !lossy.is_empty() {
        diag!(
            "read-3dblox: {} element(s) the database cannot represent:",
            lossy.len()
        );
        for l in &lossy {
            diag!("  {l}");
        }
    }
    diag!("read-3dblox: {input} -> {output}");
    Ok(())
}

#[cfg(not(feature = "gen-write"))]
fn read_3dblox(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    // --describe must answer on any build: a caller discovering the command surface should not
    // have to guess whether it exists from a build flag it cannot see.
    for a in args.by_ref() {
        if a == "--describe" {
            println!("{READ_3DBLOX_DESCRIBE}");
            return Ok(());
        }
    }
    Err("read-3dblox requires a build with --features gen-write (constructing an assembly \
         uses the L2/write surface); released binaries have it"
        .into())
}

/// Collect `check_3dblox` markers as (category, name) pairs.
///
/// Shared with `check-3dblox` rather than reimplemented: the seven category names are a list the
/// linter owns, and two copies of it would drift the moment upstream adds an eighth.
#[cfg(all(unix, feature = "gen-write"))] // its one caller, view-3dblox, needs the write surface
fn blox_findings(db: &Db) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for check in BLOX_CHECKS {
        let path = format!("3DBlox/{check}");
        let count = vyges_opendb::registry::get(db, "dbMarkerCategory", "get_marker_count",
                                                std::slice::from_ref(&path))
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let nameable = !UNNAMEABLE_MARKER_CATEGORIES.contains(&check);
        for i in 0..count {
            let field = if nameable { "get_name" } else { "get_comment" };
            let name = vyges_opendb::registry::get(db, "dbMarker", field,
                                                   &[path.clone(), i.to_string()])
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            out.push((check.to_string(), name));
        }
    }
    out
}

/// Draw an assembly. Accepts the interchange file directly, so going from a `.3dbx` someone sent
/// you to a picture is one command rather than three.
///
/// A `.odb` needs `--top` because the database has no getter for the top chip — the name is not
/// recoverable from the file, so guessing it would mean drawing an empty page and calling it a
/// clean assembly.
#[cfg(all(unix, feature = "gen-write"))]
fn view_3dblox(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    use vyges_opendb::view3d::{to_png, to_svg, Assembly3d};
    let (mut input, mut output, mut top) = (None, None, None);
    let mut scale = 2.0f64;
    let mut heatmap = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--top" => top = args.next(),
            "--heatmap" => heatmap = true,
            "--scale" => {
                let v = args.next().ok_or("view-3dblox: --scale needs a number")?;
                scale = v
                    .parse()
                    .map_err(|_| format!("view-3dblox: --scale: not a number: {v}"))?;
            }
            "--describe" => {
                println!("{VIEW_3DBLOX_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!(
                    "usage: vyges-opendb view-3dblox --input <f.3dbx|f.odb> \
                     --output <out.svg|out.png> [--top <chip>] [--scale <n>] [--heatmap]"
                );
                return Ok(());
            }
            other => return Err(format!("view-3dblox: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("view-3dblox: --input <f.3dbx|f.odb> required")?;
    let output = output.ok_or("view-3dblox: --output <out.svg|out.png> required")?;
    // Extension picks the format. A --format flag that could disagree with the filename is a
    // way to write PNG bytes into a file called .svg, which nothing downstream will open.
    let png = match std::path::Path::new(&output)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => true,
        Some("svg") | None => false,
        Some(other) => {
            return Err(format!(
                "view-3dblox: unknown output format '.{other}' — use .svg or .png"
            )
            .into())
        }
    };

    let is_dbx = input.ends_with(".3dbx");
    let (mut db, top) = if is_dbx {
        // The assembly file names its own design, so --top is redundant here.
        let raw = std::fs::read_to_string(&input)?;
        let dbx = vyges_opendb::blox::parse_dbx(&input, &raw).map_err(|e| format!("{e}"))?;
        let name = dbx.design_name.clone();
        let mut db = Db::new();
        let (r, logs) = db.with_captured_logs(|db| db.read_3dblox(&input));
        if !logs.is_empty() {
            eprint!("{logs}");
        }
        r?;
        (db, top.unwrap_or(name))
    } else {
        let top = top.ok_or(
            "view-3dblox: --top <chip> required for a .odb input (the database has no top-chip \
             getter; read-3dblox prints the design name)",
        )?;
        (Db::open(&input)?, top)
    };

    // Lint first so the drawing can carry the findings. Failing to lint is not a reason to
    // refuse a picture — a malformed assembly is exactly when someone wants to look at it.
    let (violations, logs) = db.with_captured_logs(|db| db.check_3dblox());
    if !logs.is_empty() {
        eprint!("{logs}");
    }
    let findings = match violations {
        Ok(_) => blox_findings(&db),
        Err(e) => {
            diag!("view-3dblox: lint skipped ({e}); drawing geometry only");
            Vec::new()
        }
    };

    // When the input is an assembly file we can also check its die-to-die interfaces, and we
    // must: `check_3dblox` does not look at whether bumps mate, so a drawing carrying only its
    // verdict captions a broken interface "no violations". Measured on a released binary —
    // check-d2d reported 5 violations on an assembly whose drawing said it was clean.
    let mut findings = findings;
    // (x, y, separation) in microns, assembly frame — scaled to DBU once `dbu` is known.
    let mut overlay_um: Vec<(f64, f64, f64)> = Vec::new();
    if is_dbx {
        for p in vyges_opendb::blox::bonded_pairs(&input)? {
            let load = |s: &vyges_opendb::blox::BondedSide| {
                let (Some(b), Some((w, h))) = (&s.bmap, s.design_area) else { return None };
                Some((
                    vyges_opendb::d2d::BumpMap::load(b).ok()?,
                    vyges_opendb::d2d::Placement {
                        orient: s.orient.clone(),
                        loc_x: s.loc.0,
                        loc_y: s.loc.1,
                        die_w: w,
                        die_h: h,
                    },
                ))
            };
            let (Some((tm, tp)), Some((bm, bp))) = (load(&p.top), load(&p.bottom)) else {
                continue;
            };
            if let Ok(r) = vyges_opendb::d2d::check_placed(&tm, &tp, &bm, &bp, None) {
                if heatmap {
                    overlay_um.extend(r.samples.iter().map(|s| (s.x, s.y, s.distance_um)));
                }
                for f in &r.findings {
                    findings.push((format!("d2d/{}", f.kind()), f.message()));
                }
            }
        }
    }

    let mut asm = Assembly3d::read(&db, &top)?.with_findings(findings);
    if asm.dies.is_empty() {
        diag!(
            "view-3dblox: warning: no chip instances under top chip '{top}' — the drawing will \
             be empty. Is --top the assembly rather than a die?"
        );
    }
    // A database with no precision set would divide every dimension by zero and print `inf`.
    let dbu = match db.dbu_per_micron() {
        0 => 1000.0,
        d => f64::from(d),
    };
    if heatmap {
        if overlay_um.is_empty() {
            diag!(
                "view-3dblox: --heatmap: no mated bumps to map. A heat map needs bump maps on \
                 both mating faces (.3dbv `bmap:`) and a .3dbx input; drawing without it."
            );
        }
        asm.overlay = vyges_opendb::view3d::Overlay {
            points: overlay_um
                .iter()
                .map(|(x, y, v)| vyges_opendb::view3d::OverlayPoint {
                    x: x * dbu,
                    y: y * dbu,
                    value: *v,
                })
                .collect(),
            label: "misalignment".into(),
            unit: "um".into(),
        };
    }
    if png {
        std::fs::write(&output, to_png(&asm, dbu, scale))?;
    } else {
        std::fs::write(&output, to_svg(&asm, dbu))?;
    }
    diag!(
        "view-3dblox: {input} -> {output} ({} die(s), {} bond(s), {} finding(s))",
        asm.dies.len(),
        asm.bonds.len(),
        asm.findings.len()
    );
    Ok(())
}

#[cfg(all(unix, not(feature = "gen-write")))]
fn view_3dblox(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    for a in args.by_ref() {
        if a == "--describe" {
            println!("{VIEW_3DBLOX_DESCRIBE}");
            return Ok(());
        }
    }
    Err("view-3dblox requires a build with --features gen-write; released binaries have it".into())
}

/// Categories whose markers carry a `dbChipBumpInst` source.
///
/// `dbMarker::getName()` switches on its sources' object types and calls `logger->error()` on
/// anything it does not handle — and `dbChipBumpInst` is not handled. `utl::Logger::error` throws,
/// our generated getter is bound infallible, and the process **aborts**. Measured, not feared: a
/// single bump outside its region killed `check-3dblox` outright.
///
/// So for these two, read the comment and leave the name alone. The comment is a stored string
/// and carries the useful text anyway ("Bump is outside its parent region ..."). Both checks add
/// `marker->addSource(bump->getChipBumpInst())`, which is why it is these two and not one.
const UNNAMEABLE_MARKER_CATEGORIES: [&str; 2] = ["Bump Alignment", "Logical Connectivity"];

const BLOX_CHECKS: [&str; 7] = [
    "Logical Connectivity",
    "Floating chips",
    "Overlapping chips",
    "Unused internal_ext",
    "Connection regions",
    "Bump Alignment",
    "Alignment Markers",
];

const VIEW_3DBLOX_DESCRIBE: &str = r#"{
  "name": "view-3dblox",
  "summary": "draw a chiplet assembly as SVG or PNG: cross-section, plan, linter findings, and an optional die-to-die misalignment heat map",
  "maturity": "experimental",
  "provenance_limitations": [
      "The Z axis is exaggerated so the stack is legible; the factor is printed on the drawing and dimensions must not be measured off it.",
      "Geometry only: no routing, no bumps drawn individually, no per-die layer stack.",
      "--heatmap shows MEASURED die-to-die misalignment, not predicted yield. Yield needs process inputs (particle density, Cu recess, surface roughness) that no layout carries; this is the layout-side input such a model consumes.",
      "--heatmap needs a .3dbx input with bump maps on both mating faces; without them the drawing is produced without a map and a note is written to stderr.",
      "Heat-map samples are drawn at a legible minimum size, so a dense bump field merges into regions rather than resolving individual bumps.",
      "A .odb input needs --top because the database has no top-chip getter."
  ],
  "invocation": {
    "args_template": ["view-3dblox", "--input", "{input}", "--output", "{output}"],
    "optional": [ { "arg": "top", "flag": "--top" }, { "arg": "scale", "flag": "--scale" }, { "arg": "heatmap", "flag": "--heatmap", "type": "boolean" } ],
    "emits_json": false
  },
  "inputs": {
    "type": "object",
    "required": ["input", "output"],
    "properties": {
      "input":  { "type": "string", "description": "3Dblox assembly (.3dbx) or database (.odb)" },
      "output": { "type": "string", "description": "file to write; .svg or .png picks the format" },
      "top":    { "type": "string", "description": "top chip name; required for .odb input" },
      "scale":  { "type": "number", "default": 2.0, "description": "PNG device pixels per drawing unit; ignored for SVG" }
    }
  },
  "artifacts": [ { "role": "drawing", "field": "output" } ]
}
"#;

/// Check one die-to-die interface from two bump maps.
///
/// Bump maps rather than a database because that is what a user *has*: two dies hardened in
/// separate runs produce two `.bmap` files, and "do these interfaces agree?" is answerable before
/// either die is placed into an assembly.
#[cfg(unix)]
fn check_d2d(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    use vyges_opendb::d2d::{check, check_placed, BumpMap, Placement, Transform};
    let (mut top, mut bottom, mut tol) = (None, None, None);
    let mut input = None;
    let mut tf = Transform::default();
    let num = |a: Option<String>, what: &str| -> Result<f64, Fail> {
        let v = a.ok_or_else(|| format!("check-d2d: {what} needs a number"))?;
        v.parse::<f64>()
            .map_err(|_| format!("check-d2d: {what}: not a number: {v}").into())
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--top" => top = args.next(),
            "--bottom" => bottom = args.next(),
            "--offset-x" => tf.dx = num(args.next(), "--offset-x")?,
            "--offset-y" => tf.dy = num(args.next(), "--offset-y")?,
            "--flip-x" => tf.flip_x = true,
            "--tolerance" => tol = Some(num(args.next(), "--tolerance")?),
            "--describe" => {
                println!("{CHECK_D2D_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!(
                    "usage: vyges-opendb check-d2d --input <stack.3dbx>\n   \
                     or: vyges-opendb check-d2d --top <a.bmap> --bottom <b.bmap> \
                     [--offset-x <um>] [--offset-y <um>] [--flip-x] [--tolerance <um>]"
                );
                return Ok(());
            }
            other => return Err(format!("check-d2d: unknown argument: {other}").into()),
        }
    }
    // Assembly mode. The placement comes from the file, so nothing about how the dies sit has
    // to be asserted on the command line — which is where the two-file form is easiest to get
    // wrong, and where getting it wrong reports a dead interface as clean.
    if let Some(input) = input {
        if top.is_some() || bottom.is_some() {
            return Err("check-d2d: --input reads both sides from the assembly; \
                        drop --top/--bottom"
                .into());
        }
        let pairs = vyges_opendb::blox::bonded_pairs(&input)?;
        let mut interfaces = Vec::new();
        let mut violations = 0usize;
        let mut skipped = Vec::new();
        for p in &pairs {
            let load = |s: &vyges_opendb::blox::BondedSide| -> Result<Option<(BumpMap, Placement)>, Fail> {
                let (Some(bmap), Some((w, h))) = (&s.bmap, s.design_area) else {
                    return Ok(None);
                };
                Ok(Some((
                    BumpMap::load(bmap).map_err(|e| format!("check-d2d: {bmap}: {e}"))?,
                    Placement {
                        orient: s.orient.clone(),
                        loc_x: s.loc.0,
                        loc_y: s.loc.1,
                        die_w: w,
                        die_h: h,
                    },
                )))
            };
            // A bond whose surfaces declare no bump map is not a failure — most `internal`
            // regions carry none — but it is also not checked, and saying so is the difference
            // between "clean" and "not looked at".
            let (Some((tm, tp)), Some((bm, bp))) = (load(&p.top)?, load(&p.bottom)?) else {
                skipped.push(format!(
                    "{}: no bump map on {} or {}{}",
                    p.connection,
                    p.top.region,
                    p.bottom.region,
                    if p.top.design_area.is_none() || p.bottom.design_area.is_none() {
                        " (or the chiplet declares no design_area)"
                    } else {
                        ""
                    }
                ));
                continue;
            };
            let r = check_placed(&tm, &tp, &bm, &bp, tol).map_err(|e| format!("check-d2d: {e}"))?;
            violations += r.violations();
            let mut j = r.to_json();
            j["connection"] = serde_json::json!(p.connection);
            j["top"] = serde_json::json!(format!("{}.{}", p.top.inst, p.top.region));
            j["bottom"] = serde_json::json!(format!("{}.{}", p.bottom.inst, p.bottom.region));
            interfaces.push(j);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "violations": violations,
                "interfaces_checked": interfaces.len(),
                "interfaces_skipped": skipped,
                "interfaces": interfaces,
            }))?
        );
        for s in &skipped {
            diag!("check-d2d: not checked — {s}");
        }
        return fail_on(violations);
    }

    let top = top.ok_or("check-d2d: --input <stack.3dbx>, or --top and --bottom, required")?;
    let bottom = bottom.ok_or("check-d2d: --bottom <b.bmap> required")?;

    let report = check(
        &BumpMap::load(&top).map_err(|e| format!("check-d2d: {top}: {e}"))?,
        &BumpMap::load(&bottom).map_err(|e| format!("check-d2d: {bottom}: {e}"))?,
        tf,
        tol,
    );
    println!("{}", serde_json::to_string_pretty(&report.to_json())?);
    // A malformed line is not a violation, but it does mean the check saw less than the file
    // holds — silence there would overstate the coverage of a clean result.
    if !report.parse_errors.is_empty() {
        diag!(
            "check-d2d: {} unparseable line(s); those bumps were not checked",
            report.parse_errors.len()
        );
    }
    // Non-zero on violations, matching every other sign-off engine in the suite. A checker that
    // always exits 0 cannot gate anything: a CI job would go green over a dead interface, which
    // is the exact failure this command exists to prevent.
    fail_on(report.violations())
}

/// Exit code for a check: 0 clean, 1 when it found something.
fn fail_on(violations: usize) -> Result<(), Fail> {
    if violations > 0 {
        std::process::exit(1);
    }
    Ok(())
}

const CHECK_D2D_DESCRIBE: &str = r#"{
  "name": "check-d2d",
  "summary": "check a die-to-die interface from two bump maps: unmated bumps, misalignment, net and cell mismatch",
  "maturity": "experimental",
  "provenance_limitations": [
      "With --input the frame comes from the assembly. In the two-file form the relative placement is NOT inferred — pass --offset-x/--offset-y/--flip-x. Either way the frame used is echoed in the report.",
      "A bonded pair whose regions declare no bmap is listed under interfaces_skipped, not counted as clean.",
      "Compares bump maps, not extracted layout: it checks what the maps claim, not what was fabricated.",
      "Default tolerance is half the smaller bump pitch, derived from the maps; --tolerance overrides."
  ],
  "invocation": {
    "args_template": ["check-d2d", "--input", "{input}"],
    "optional": [
      { "arg": "top",      "flag": "--top" },
      { "arg": "bottom",   "flag": "--bottom" },
      { "arg": "offset_x", "flag": "--offset-x" },
      { "arg": "offset_y", "flag": "--offset-y" },
      { "arg": "flip_x",   "flag": "--flip-x", "kind": "flag" },
      { "arg": "tolerance","flag": "--tolerance" }
    ],
    "emits_json": true
  },
  "inputs": {
    "type": "object",
    "properties": {
      "input":     { "type": "string", "description": "3Dblox assembly (.3dbx) — checks every bonded pair, deriving each die's frame from its placement" },
      "top":       { "type": "string", "description": "bump map of the upper die (.bmap)" },
      "bottom":    { "type": "string", "description": "bump map of the lower die (.bmap)" },
      "offset_x":  { "type": "number", "description": "shift the bottom map, microns" },
      "offset_y":  { "type": "number", "description": "shift the bottom map, microns" },
      "flip_x":    { "type": "boolean", "description": "mirror the bottom map in X (face-to-face bonding)" },
      "tolerance": { "type": "number", "description": "match radius in microns; default is half the bump pitch" }
    }
  },
  "output": "JSON on stdout. Two shapes: with --input, { interfaces: [...], interfaces_checked, interfaces_skipped, violations }; with --top/--bottom, one interface object directly. An interface carries { violations, by_kind, top_bumps, bottom_bumps, matched, tolerance_um, tolerance_source, frame, transform, findings, parse_errors }. Every finding is DATA, not only prose: { kind, message, x_um, y_um } always, plus distance_um and signed dx_um/dy_um for 'misaligned', and top/bottom bump objects { inst, cell, x_um, y_um, port, net } for every paired kind. Exits non-zero when violations > 0.",
  "consumers": [
      "vyges-opendb view-3dblox --heatmap shades distance_um onto the plan view.",
      "Signed dx_um/dy_um separate a systematic error (a field displaced one way — placement or thermal expansion) from random overlay scatter; the magnitude alone cannot.",
      "The same fields are the layout-side input a bonding-yield model (e.g. UCLA's YAP, which reads them over a file interface) consumes. This tool measures geometry; it does NOT predict yield, which needs process inputs (particle density, Cu recess, surface roughness) no layout carries."
  ]
}
"#;

const CHECK_3D_NETS_DESCRIBE: &str = r#"{
  "name": "check-3d-nets",
  "summary": "check net continuity across a whole chiplet stack: a net a die cannot carry from one face to the other, and nets the bonding shorts together",
  "maturity": "experimental",
  "provenance_limitations": [
      "Net names come from the .bmap files the assembly points at, not from a netlist or a loaded database — the report always states net_source.",
      "A netName belongs to its own die's netlist, so net identity comes from the graph (same name within one die, plus whatever the bonding mates) and never from name equality across unbonded dies. Anything needing an assembly netlist is declined rather than guessed.",
      "A through-path inside a TSV die is inferred from net names matching across the die's two faces. 3Dblox and odb's 3D chip schema carry only a per-die tsv boolean, no TSV positions; odb can hold TSV shapes on a dbTechLayer of LEF58 type TSV/TSVMETAL, but that is the LEF_file/DEF_file leg this reader does not read. --no-tsv-inference turns the inference off.",
      "A bond whose surfaces declare no bmap, a virtual bond, and a nested instance path are listed under interfaces_skipped, not counted as clean.",
      "Read-only: it never modifies the assembly or any database."
  ],
  "invocation": {
    "args_template": ["check-3d-nets", "--input", "{input}"],
    "optional": [
      { "arg": "tolerance", "flag": "--tolerance" },
      { "arg": "no_tsv_inference", "flag": "--no-tsv-inference", "kind": "flag" }
    ],
    "emits_json": true
  },
  "inputs": {
    "type": "object",
    "required": ["input"],
    "properties": {
      "input":     { "type": "string", "description": "3Dblox assembly (.3dbx)" },
      "tolerance": { "type": "number", "description": "bump match radius in microns; default is half the bump pitch, per bond" },
      "no_tsv_inference": { "type": "boolean", "description": "do not join a TSV die's two faces by matching net name" }
    }
  },
  "output": "JSON { violations, by_kind, nets, bumps, groups, unnetted_bumps, net_source, tsv_inference, interfaces_checked, bonds, interfaces_skipped, regions_skipped, findings, parse_errors } on stdout. Finding kinds: severed and net-merged are violations; unresolved and tsv-unused are informational. Exits non-zero when violations > 0.",
  "consumers": [
      "Complements check-d2d rather than repeating it: check-d2d asks whether one interface is wired right, this asks whether a net is right across the stack."
  ]
}
"#;

/// `check-3d-nets --input <stack.3dbx>`.
///
/// The stack-level counterpart to `check-d2d`. Deliberately `.3dbx`-only: the database has a
/// `dbChipNet` class, but every traversal edge it would need is unbridged at our pin and
/// `dbChipBump::setNet` is too, so a database we built carries no chip nets — a database-driven
/// check would report every stack clean. Refusing a `.odb` and saying why beats that.
fn check_3d_nets(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    use vyges_opendb::nets3d::{check_assembly, Options};
    let mut input = None;
    let mut opts = Options::default();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--tolerance" => {
                let v = args.next().ok_or("check-3d-nets: --tolerance needs a number")?;
                opts.tolerance_um = Some(
                    v.parse::<f64>()
                        .map_err(|_| format!("check-3d-nets: --tolerance: not a number: {v}"))?,
                );
            }
            "--no-tsv-inference" => opts.tsv_inference = false,
            "--describe" => {
                println!("{CHECK_3D_NETS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!(
                    "usage: vyges-opendb check-3d-nets --input <stack.3dbx> \
                     [--tolerance <um>] [--no-tsv-inference]"
                );
                return Ok(());
            }
            other => return Err(format!("check-3d-nets: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("check-3d-nets: --input <stack.3dbx> required")?;
    if input.ends_with(".odb") {
        return Err("check-3d-nets: reads a 3Dblox assembly (.3dbx), not a database. Net \
                    continuity needs the per-bump net names, which live in the .bmap files the \
                    assembly points at; the database's own chip nets are not reachable at this \
                    pin (dbUnfoldedChipNet::getConnectedBumps and dbChipRegion::getChipBumps are \
                    not bound, and dbChipBump::setNet is not either, so a database built here \
                    carries none)."
            .into());
    }
    let report = check_assembly(&input, &opts)?;
    println!("{}", serde_json::to_string_pretty(&report.to_json())?);
    // Skipped work goes to stderr as well as into the report: a clean stdout that nobody reads
    // past is exactly how "not looked at" gets mistaken for "looked and found nothing".
    for s in &report.interfaces_skipped {
        diag!("check-3d-nets: not checked — {s}");
    }
    for s in &report.regions_skipped {
        diag!("check-3d-nets: not placed — {s}");
    }
    if !report.parse_errors.is_empty() {
        diag!(
            "check-3d-nets: {} unparseable bump-map line(s); those bumps were not checked",
            report.parse_errors.len()
        );
    }
    fail_on(report.violations())
}

fn check_3dblox(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let mut input = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--describe" => {
                println!("{CHECK_3DBLOX_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb check-3dblox --input <f.odb>");
                return Ok(());
            }
            other => return Err(format!("check-3dblox: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("check-3dblox: --input <f.odb> required")?;
    let mut db = Db::open(&input)?;
    // OpenDB writes its human-readable warnings to stdout, which would interleave with the JSON
    // below and make this subcommand unparseable. Capture them and re-emit on stderr, where
    // diagnostics belong when stdout is a data channel.
    let (violations, logs) = db.with_captured_logs(|db| db.check_3dblox());
    if !logs.is_empty() {
        eprint!("{logs}");
    }
    let violations = violations?;

    // Report the findings themselves, not just counts. The markers live in the in-memory
    // database and are never written back, so a caller could not fetch them in a second
    // command — this output has to be self-contained to be useful.
    let get = |class: &str, field: &str, keys: &[String]| {
        vyges_opendb::registry::get(&db, class, field, keys).ok()
    };
    let mut categories = Vec::new();
    for check in BLOX_CHECKS {
        let path = format!("3DBlox/{check}");
        let count = get("dbMarkerCategory", "get_marker_count", std::slice::from_ref(&path))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if count == 0 {
            continue; // checks that passed are omitted rather than listed as zero
        }
        // See UNNAMEABLE_MARKER_CATEGORIES: asking these for a name aborts the process.
        let nameable = !UNNAMEABLE_MARKER_CATEGORIES.contains(&check);
        let markers: Vec<serde_json::Value> = (0..count)
            .map(|i| {
                let keys = [path.clone(), i.to_string()];
                serde_json::json!({
                    "name": if nameable { get("dbMarker", "get_name", &keys) } else { None },
                    "comment": get("dbMarker", "get_comment", &keys),
                })
            })
            .collect();
        categories.push(serde_json::json!({
            "category": check, "count": count, "markers": markers,
        }));
    }
    println!(
        "{}",
        serde_json::json!({ "violations": violations, "categories": categories })
    );
    // Non-zero on violations, so this gates CI like the rest of the suite.
    fail_on(violations)
}

const REPORT_WIRE_LENGTH_DESCRIBE: &str = r#"{
  "step": "report-wire-length",
  "summary": "Report every routed net's wire length, longest first, and the longest as route__wirelength__max (read-only). With --threshold, exit 1 when the longest is above it.",
  "librelane_equivalent": "Odb.ReportWireLength + Checker.WireLength",
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": true, "description": "input .odb design" },
    { "name": "--threshold", "kind": "option", "type": "number", "required": false, "description": "microns (WIRE_LENGTH_THRESHOLD); without it the check is skipped, as the checker skips" },
    { "name": "--report-out", "kind": "output", "type": "path", "required": false, "description": "CSV net,length_um as the flow step writes it (lengths in µm/mm/m)" }
  ],
  "rules": "A net's length is dbWire::getLength (every non-via shape's |dx - dy|) over the block's DEF units, printed exact. Nets with no wire are not listed. Equal lengths keep the block's net order. The check fails when the longest is strictly above the threshold.",
  "output": "JSON { max_length_um, total_wire_length_dbu, nets_with_wire, threshold_um, check, rows, metrics } on stdout; check is pass, fail or skipped (no threshold); exit 2 when no net has a wire and a threshold was given"
}"#;

/// `report-wire-length --input <f.odb> [--threshold <um>] [--report-out <csv>] | --describe`.
fn report_wire_length(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut threshold, mut report_out) = (None, None::<f64>, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--threshold" => {
                let v = args.next().ok_or("report-wire-length: --threshold <um>")?;
                threshold = Some(v.parse().map_err(|_| format!("report-wire-length: --threshold {v}: not a number"))?);
            }
            "--report-out" | "-R" => report_out = args.next(),
            "--describe" => {
                println!("{REPORT_WIRE_LENGTH_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb report-wire-length --input <f.odb> [--threshold <um>] [--report-out <csv>]");
                return Ok(());
            }
            other => return Err(format!("report-wire-length: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("report-wire-length: --input <f.odb> required")?;
    let db = Db::open(&input)?;
    let (names, lengths) = (db.net_names(), db.net_wire_lengths());
    if names.len() != lengths.len() {
        return Err(format!("report-wire-length: {} net names but {} lengths", names.len(), lengths.len()).into());
    }
    let dbu = db.block_get_def_units() as i64;
    let report = report::wire_length_report(&names, &lengths, dbu);
    if let Some(path) = &report_out {
        let mut csv = String::from("net,length_um\n");
        for r in &report.rows {
            csv.push_str(&format!("{},{}\n", r.net, report::wire_length_si(r.length_dbu as u64, dbu as u64)));
        }
        std::fs::write(path, csv)?;
    }
    let check = match threshold {
        None => "skipped",
        Some(t) if report.max_length_um > t => "fail",
        Some(_) => "pass",
    };
    if threshold.is_none() {
        diag!("Threshold for threshold-surpassing long wires is not set. The check is skipped.");
    } else if check == "fail" {
        diag!("{} threshold-surpassing long wires found.", report.max_length_um);
    }
    let mut out = serde_json::to_value(&report)?;
    out["nets_with_wire"] = serde_json::json!(report.rows.len());
    out["threshold_um"] = serde_json::json!(threshold);
    out["check"] = serde_json::json!(check);
    out["metrics"] = serde_json::json!({ "route__wirelength__max": report.max_length_um });
    println!("{}", serde_json::to_string_pretty(&out)?);
    // A pass word never comes from a run that looked at nothing.
    if threshold.is_some() && report.rows.is_empty() {
        std::process::exit(2);
    }
    fail_on(usize::from(check == "fail"))
}

const REPORT_CONNECTIVITY_DESCRIBE: &str = r#"{
  "step": "report-connectivity",
  "summary": "Dump the netlist connectivity graph (per-net sig-type, special flag, and pins) as JSON, highest-degree net first (read-only).",
  "librelane_equivalent": null,
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": true, "description": "input .odb design" }
  ],
  "output": "JSON array of { net, sig_type, special, iterms, bterms, degree } on stdout"
}"#;

/// `report-connectivity --input <f.odb> | --describe` — read-only netlist graph dump (JSON).
fn report_connectivity(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let mut input = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--describe" => {
                println!("{REPORT_CONNECTIVITY_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb report-connectivity --input <f.odb>");
                return Ok(());
            }
            other => return Err(format!("report-connectivity: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("report-connectivity: --input <f.odb> required")?;
    let db = Db::open(&input)?;
    println!("{}", serde_json::to_string_pretty(&report::net_connectivity(&db))?);
    Ok(())
}

#[derive(Deserialize, Default)]
struct IoPlacementConfig {
    #[serde(rename = "CUSTOM_IO_PLACEMENT", default)]
    custom_io_placement: Vec<eco::IoPlacement>,
}

const CUSTOM_IO_PLACEMENT_DESCRIBE: &str = r#"{
  "step": "custom-io-placement",
  "summary": "Place I/O port pins at fixed locations/layers in a .odb (database surgery).",
  "librelane_equivalent": "Odb.CustomIOPlacement",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output .odb" },
    { "name": "--config", "kind": "config", "type": "path", "required": false, "description": "JSON with CUSTOM_IO_PLACEMENT (default: no-op)" }
  ],
  "config_schema": {
    "CUSTOM_IO_PLACEMENT": {
      "type": "array",
      "item": {
        "port":  { "type": "string",  "description": "port (bterm) name" },
        "layer": { "type": "string",  "description": "tech layer, e.g. met3" },
        "llx":   { "type": "integer", "description": "lower-left x (DBU)" },
        "lly":   { "type": "integer", "description": "lower-left y (DBU)" },
        "urx":   { "type": "integer", "description": "upper-right x (DBU)" },
        "ury":   { "type": "integer", "description": "upper-right y (DBU)" }
      }
    }
  }
}"#;

/// `custom-io-placement --input <in.odb> --output <out.odb> [--config <cfg.json>] | --describe`.
fn custom_io_placement(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut config) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--config" | "-c" => config = args.next(),
            "--describe" => {
                println!("{CUSTOM_IO_PLACEMENT_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb custom-io-placement --input <in.odb> --output <out.odb> --config <cfg.json>");
                return Ok(());
            }
            other => return Err(format!("custom-io-placement: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("custom-io-placement: --input <in.odb> required")?;
    let output = output.ok_or("custom-io-placement: --output <out.odb> required")?;
    let cfg: IoPlacementConfig = match config {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p)?)?,
        None => IoPlacementConfig::default(),
    };
    let mut db = Db::open(&input)?;
    let n = eco::custom_io_placement(&mut db, &cfg.custom_io_placement)?;
    db.write(&output)?;
    diag!("custom-io-placement: placed {n} port(s), {input} -> {output}");
    Ok(())
}

const WRITE_DEF_DESCRIBE: &str = r#"{
  "step": "write-def",
  "summary": "Export a placed design to a DEF 5.8 file (libodb v1 LEF/DEF I/O).",
  "librelane_equivalent": "odb write_def",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true, "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path", "required": true, "description": "output .def file" }
  ]
}"#;

/// `write-def --input <f.odb> --output <f.def> | --describe`.
fn write_def(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output) = (None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--describe" => {
                println!("{WRITE_DEF_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb write-def --input <f.odb> --output <f.def>");
                return Ok(());
            }
            other => return Err(format!("write-def: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("write-def: --input <f.odb> required")?;
    let output = output.ok_or("write-def: --output <f.def> required")?;
    Db::open(&input)?.write_def(&output)?;
    diag!("write-def: {input} -> {output}");
    Ok(())
}

const READ_GDS_DESCRIBE: &str = r#"{
  "step": "read-gds",
  "summary": "Read a GDS with odb's own GDS reader (an .oas/.oasis file with the OASIS reader) and summarise it; with --output, write it back as GDS with odb's GDS writer, or as OASIS when the output is named .oas/.oasis.",
  "librelane_equivalent": "odb gdsin / gdsout",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "GDS or OASIS (.oas/.oasis) file" },
    { "name": "--output", "kind": "output", "type": "path", "required": false, "description": "GDS or OASIS (.oas/.oasis) file to write the library back to" }
  ]
}"#;

/// `read-gds --input <f.gds|f.oas> [--output <f.gds|f.oas>] | --describe` — odb's GDS reader (or
/// the OASIS one), a JSON summary on stdout, and with `--output` odb's GDS writer (or OASIS).
/// GDS → OASIS → GDS is a conversion either way.
fn read_gds(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output) = (None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--describe" => {
                println!("{READ_GDS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb read-gds --input <f.gds|f.oas> [--output <f.gds|f.oas>]");
                return Ok(());
            }
            other => return Err(format!("read-gds: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("read-gds: --input <f.gds> required")?;
    let mut db = Db::new();
    let lib = db.layout_read(&input)?;
    let (uu, m) = db.gds_units(lib)?;
    let mut structures = Vec::new();
    for name in db.gds_structures(lib)? {
        let mut n = [0usize; 6];
        for e in db.gds_elements(lib, &name)? {
            use vyges_opendb::gds::GdsElement as E;
            n[match e {
                E::Boundary { .. } => 0,
                E::Box { .. } => 1,
                E::Path { .. } => 2,
                E::SRef { .. } => 3,
                E::ARef { .. } => 4,
                E::Text { .. } => 5,
            }] += 1;
        }
        structures.push(serde_json::json!({
            "name": name, "boundaries": n[0], "boxes": n[1], "paths": n[2], "srefs": n[3], "arefs": n[4], "texts": n[5],
        }));
    }
    let summary = serde_json::json!({
        "libname": db.gds_lib_name(lib)?, "user_units_per_dbu": uu, "dbu_in_meters": m, "structures": structures,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    if let Some(out) = output {
        db.layout_write(lib, &out)?;
        diag!("read-gds: {input} -> {out}");
    }
    Ok(())
}

const WRITE_GDS_DESCRIBE: &str = r#"{
  "step": "write-gds",
  "summary": "Stream a placed and routed design out as GDSII: standard-cell contents from the cell GDS, routing, pins and labels through the PDK's LEF/DEF layer map, written by odb's GDS writer — or as OASIS when the output is named .oas/.oasis.",
  "librelane_equivalent": "KLayout.StreamOut",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": false, "description": "design .odb (or give --lef and --def)" },
    { "name": "--lef",    "kind": "input",  "type": "path", "required": false, "repeatable": true, "description": "LEF; the first is the technology LEF" },
    { "name": "--def",    "kind": "input",  "type": "path", "required": false, "description": "routed DEF (with --lef)" },
    { "name": "--map",    "kind": "input",  "type": "path", "required": true,  "description": "the PDK's KLayout LEF/DEF layer map (.map)" },
    { "name": "--allowed-pairs", "kind": "input", "type": "path", "required": false, "description": "the foundry's allowed GDS layer/datatype pairs, one `L D` per line; map targets outside it are dropped and listed" },
    { "name": "--gds",    "kind": "input",  "type": "path", "required": true,  "repeatable": true, "description": "cell GDS or OASIS (.oas/.oasis); the first file defining a cell wins" },
    { "name": "--cell-masks", "kind": "input", "type": "path", "required": false, "description": "masks of cell metal the library leaves uncoloured (color-masks --cell-masks), drawn over the placed cells" },
    { "name": "--output", "kind": "output", "type": "path", "required": true,  "description": "output GDS, or OASIS when named .oas/.oasis" }
  ]
}"#;

/// `write-gds (--input <f.odb> | --lef <f.lef>... --def <f.def>) --map <f.map> --gds <cells.gds>...
/// --output <f.gds> | --describe`.
fn write_gds(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut lefs, mut def, mut map, mut gds, mut output) = (None, Vec::new(), None, None, Vec::new(), None);
    let mut allowed = None;
    let mut cover_path: Option<String> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--lef" => lefs.push(args.next().ok_or("write-gds: --lef needs a FILE")?),
            "--def" => def = args.next(),
            "--map" => map = args.next(),
            "--allowed-pairs" => allowed = Some(args.next().ok_or("write-gds: --allowed-pairs needs a FILE")?),
            "--gds" => gds.push(args.next().ok_or("write-gds: --gds needs a FILE")?),
            "--cell-masks" => cover_path = Some(args.next().ok_or("write-gds: --cell-masks needs a FILE")?),
            "--output" | "-o" => output = args.next(),
            "--describe" => {
                println!("{WRITE_GDS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb write-gds (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... --def <f.def>)\n\
                       \x20                       --map <pdk.map> [--allowed-pairs <pairs.txt>]\n\
                       \x20                       --gds <cells.gds> [--gds <more.gds>]... [--cell-masks <f.txt>] --output <f.gds|f.oas>");
                return Ok(());
            }
            other => return Err(format!("write-gds: unknown argument: {other}").into()),
        }
    }
    let map_path = map.ok_or("write-gds: --map <pdk.map> required")?;
    let output = output.ok_or("write-gds: --output <f.gds> required")?;
    if gds.is_empty() {
        return Err("write-gds: at least one --gds <cells.gds> is required".into());
    }
    let mut db = match (input, def) {
        (Some(i), None) if lefs.is_empty() => Db::open(&i)?,
        (None, Some(d)) if !lefs.is_empty() => {
            let mut db = Db::new();
            for l in &lefs {
                db.read_lef(l)?;
            }
            db.read_def(&d, "default")?;
            db
        }
        _ => return Err("write-gds: give --input <f.odb>, or --lef ... with --def <f.def>".into()),
    };
    let mut map = vyges_opendb::gds::LayerMap::parse(&std::fs::read_to_string(&map_path)?)?;
    if let Some(path) = allowed {
        let pairs = vyges_opendb::gds::parse_allowed_pairs(&std::fs::read_to_string(&path)?)?;
        for line in map.restrict_to(&pairs) {
            diag!("[WARNING] write-gds: layer map entry outside the allowed pairs dropped: {line}");
        }
    }
    let cover = match &cover_path {
        Some(p) => vyges_opendb::masks::parse_cell_masks(&std::fs::read_to_string(p)?).map_err(|e| format!("write-gds: {p}: {e}"))?,
        None => Vec::new(),
    };
    let so = vyges_opendb::gds::write_gds_covered(&mut db, &map, &gds, &cover, &output)?;
    if so.unplaced > 0 {
        diag!("[WARNING] write-gds: {} unplaced instance(s) not streamed", so.unplaced);
    }
    if so.unmapped_masked > 0 {
        diag!("[WARNING] write-gds: {} shape(s) carry a mask the layer map has no entry for; not streamed", so.unmapped_masked);
    }
    if so.masked_on_single_mask > 0 {
        diag!("[WARNING] write-gds: {} shape(s) carry a mask on a layer the technology marks single-mask", so.masked_on_single_mask);
    }
    diag!("write-gds: {output}: {} cells, {} instances, {} shapes, {} labels", so.cells, so.instances, so.shapes, so.labels);
    Ok(())
}

const COLOR_MASKS_DESCRIBE: &str = r#"{
  "step": "color-masks",
  "summary": "Assign mask colours to routed wires on multi-mask (multi-patterned) layers by track parity, keep pre-coloured shapes, and report what cannot be coloured cleanly: off-track or wrong-way shapes, uncoloured shapes, same-mask pairs closer than the same-mask spacing, odd conflict cycles on two-mask layers. Never forces a colour.",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true,  "description": "routed design .odb" },
    { "name": "--output", "kind": "output", "type": "path", "required": false, "description": "coloured .odb (default: in place); not written with --check-only" },
    { "name": "--lef", "kind": "input", "type": "path", "required": false, "repeatable": true, "description": "tech LEF whose LEF58 SAMEMASK spacing rules (dropped by odb) set the same-mask spacing" },
    { "name": "--same-mask-spacing", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "LAYER:DBU, the same-mask spacing to check (default: the --lef SAMEMASK rules, else the layer's SPACING, else its spacing table at minimum width)" },
    { "name": "--cell-lef", "kind": "input", "type": "path", "required": false, "repeatable": true, "description": "cell LEF whose PIN/OBS RECT MASK colours are set on the design's masters first (for an .odb written by a tool whose LEF reader dropped them); the colour step anchors routing on coloured cell metal" },
    { "name": "--long-range", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "LAYER:DBU, long-range separators for colour balance: shapes of different polygons closer than DBU that are not a hard pair prefer opposite masks; they only choose the phase of a component with no anchor, never break a hard constraint" },
    { "name": "--separator", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "LAYER:PRIORITY,EDGES,LO,HI[,eolmax=N,adjmin=N], a prioritised separator band for colour balance (DBU): facing boundary edges of class EDGES (any, major = long sides, minor = ends, notend = not a line end, which needs eolmax and adjmin) on different polygons, each seeing the other (shielded), with a gap in [LO, HI), prefer opposite masks; a lower PRIORITY is stronger, compared lexicographically; only the phase of a component with no anchor moves" },
    { "name": "--balance", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "LAYER:WINDOW,STEP,MIN,MAX, a colour-balance rule (window and step DBU, range as fractions): windows stepped over the die area from its lower left, the last backed up to end on it; a component with no anchor flips when that lowers the total area-weighted distance of the windows outside [MIN, MAX] of the mask-1 share of the layer's metal; applied after the separators and over them" },
    { "name": "--special-same-mask", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "LAYER:MASK, same-colour power stripes: every uncoloured special-wire (power grid) shape on LAYER takes MASK instead of its track's, whatever its fit; pre-coloured shapes are kept and reported where they differ; the same-mask check reports any spacing this breaks" },
    { "name": "--colour-cell-metal", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "LAYER, a two-mask layer on which the cell library leaves its metal uncoloured for whoever places the cells: those boxes join the decomposition as free shapes and their masks go to --cell-masks (required with it)" },
    { "name": "--cell-masks", "kind": "output", "type": "path", "required": false, "description": "the masks given to uncoloured cell metal, one `LAYER MASK X0 Y0 X1 Y1` line per box (DBU); write-gds --cell-masks draws them" },
    { "name": "--colour-fill", "kind": "flag", "required": false, "description": "fill shapes on the two-mask layers take part in the decomposition as free shapes of their own (no anchor), so the separators and the balance step colour them too; their new masks are written back (every fill is made again, in its order, with its layer and OPC flag)" },
    { "name": "--eol-window", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "LAYER:SPACE,EOLMAX,ADJMIN,EXT[,toeol][,lenlt=N][,lenge=N] (DBU), a same-mask line-end rule the decomposition holds as a hard constraint: a line end (an edge no longer than EOLMAX, convex corners, neighbouring edges at least ADJMIN) and any shape (toeol: a facing line end) within SPACE outward, widened by EXT along it, take opposite masks" },
    { "name": "--forbidden-spacing", "kind": "option", "type": "string", "required": false, "repeatable": true, "description": "LAYER:WLO,WHI,S,RUN,DLO,DHI (DBU, inclusive), a same-mask forbidden spacing the decomposition holds as a hard constraint: a wire WLO..WHI wide with other metal no more than S away on both sides, and metal DLO..DHI away from its side, take opposite masks; every measurement side to side over a run of at least RUN" },
    { "name": "--check-only", "kind": "flag", "type": "bool", "required": false, "description": "check the colours the design has; write nothing" },
    { "name": "--parity-only", "kind": "flag", "type": "bool", "required": false, "description": "colour by track parity only, without the decomposition stage (by default whole polygons are recoloured where parity breaks a same-mask rule and a legal two-colouring exists; pre-coloured shapes are never flipped)" },
    { "name": "--report", "kind": "output", "type": "path", "required": false, "description": "write the JSON report here as well as to stdout" },
    { "name": "--fail-on-findings", "kind": "flag", "type": "bool", "required": false, "description": "exit 1 when anything is reported" },
    { "name": "--require-coloured", "kind": "flag", "type": "bool", "required": false, "description": "the tapeout gate: exit 3, REFUSED, when any shape on a multi-mask layer (routed and special wires, via landings, block pins) is uncoloured after the pass" }
  ]
}"#;

/// `color-masks --input <in.odb> [--output <out.odb>] [--lef <tech.lef>]... [--same-mask-spacing LAYER:DBU]...
/// [--check-only] [--report <f.json>] [--fail-on-findings] [--require-coloured] | --describe`.
fn color_masks(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut report) = (None, None, None);
    let mut opts = vyges_opendb::masks::ColourOptions::default();
    let (mut fail_on_findings, mut require_coloured) = (false, false);
    let mut cell_lefs: Vec<String> = Vec::new();
    let mut cell_masks_out: Option<String> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--report" => report = args.next(),
            "--cell-lef" => cell_lefs.push(args.next().ok_or("color-masks: --cell-lef needs a cell LEF path")?),
            "--check-only" => opts.check_only = true,
            "--parity-only" => opts.parity_only = true,
            "--fail-on-findings" => fail_on_findings = true,
            "--require-coloured" | "--require-colored" => require_coloured = true,
            "--lef" => {
                let path = args.next().ok_or("color-masks: --lef needs a tech LEF path")?;
                let lef = vyges_loom::lef::Lef::load(&path).map_err(|e| format!("color-masks: {path}: {}", e.0))?;
                for (name, layer) in lef.layers {
                    if !layer.same_mask.is_empty() {
                        opts.same_mask_rules.insert(name, layer.same_mask);
                    }
                }
            }
            "--same-mask-spacing" => {
                let v = args.next().ok_or("color-masks: --same-mask-spacing needs LAYER:DBU")?;
                let (l, d) = v.split_once(':').ok_or("color-masks: --same-mask-spacing wants LAYER:DBU")?;
                let d: i32 = d.parse().map_err(|_| format!("color-masks: not a DBU value: {d}"))?;
                opts.same_mask_spacing.insert(l.to_string(), d);
            }
            "--eol-window" => {
                let v = args.next().ok_or("color-masks: --eol-window needs LAYER:SPACE,EOLMAX,ADJMIN,EXT[,toeol]")?;
                let (l, w) = vyges_opendb::masks_decomp::EolWindow::parse(&v).map_err(|e| format!("color-masks: --eol-window {e}"))?;
                opts.eol_windows.entry(l).or_default().push(w);
            }
            "--forbidden-spacing" => {
                let v = args.next().ok_or("color-masks: --forbidden-spacing needs LAYER:WLO,WHI,S,RUN,DLO,DHI")?;
                let (l, r) = vyges_opendb::masks_forbidden::ForbiddenSpacing::parse(&v).map_err(|e| format!("color-masks: --forbidden-spacing {e}"))?;
                opts.forbidden.entry(l).or_default().push(r);
            }
            "--long-range" => {
                let v = args.next().ok_or("color-masks: --long-range needs LAYER:DBU")?;
                let (l, d) = v.split_once(':').ok_or("color-masks: --long-range wants LAYER:DBU")?;
                let d: i32 = d.parse().ok().filter(|d| *d > 0).ok_or_else(|| format!("color-masks: not a positive DBU value: {d}"))?;
                opts.long_range.insert(l.to_string(), d);
            }
            "--balance" => {
                let v = args.next().ok_or("color-masks: --balance needs LAYER:WINDOW,STEP,MIN,MAX")?;
                let (l, r) = vyges_opendb::masks_decomp::BalanceRule::parse(&v).map_err(|e| format!("color-masks: --balance {e}"))?;
                opts.balance.entry(l).or_default().push(r);
            }
            "--colour-fill" => opts.colour_fill = true,
            "--colour-cell-metal" => {
                opts.colour_cell_metal.insert(args.next().ok_or("color-masks: --colour-cell-metal needs a LAYER")?);
            }
            "--cell-masks" => cell_masks_out = Some(args.next().ok_or("color-masks: --cell-masks needs a FILE")?),
            "--special-same-mask" => {
                let v = args.next().ok_or("color-masks: --special-same-mask needs LAYER:MASK")?;
                let (l, m) = v.split_once(':').ok_or("color-masks: --special-same-mask wants LAYER:MASK")?;
                let m: u8 = m.parse().ok().filter(|m| *m > 0).ok_or_else(|| format!("color-masks: not a mask number: {m}"))?;
                opts.special_same_mask.insert(l.to_string(), m);
            }
            "--separator" => {
                let v = args.next().ok_or("color-masks: --separator needs LAYER:PRIORITY,EDGES,LO,HI")?;
                let (l, sep) = vyges_opendb::masks_sep::Separator::parse(&v).map_err(|e| format!("color-masks: --separator {e}"))?;
                opts.separators.entry(l).or_default().push(sep);
            }
            "--describe" => {
                println!("{COLOR_MASKS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb color-masks --input <in.odb> [--output <out.odb>] [--lef <tech.lef>]...\n\
                       \x20                         [--same-mask-spacing LAYER:DBU]... [--cell-lef <cells.lef>]... [--eol-window LAYER:SPACE,EOLMAX,ADJMIN,EXT[,toeol][,lenlt=N][,lenge=N]]... [--forbidden-spacing LAYER:WLO,WHI,S,RUN,DLO,DHI]... [--long-range LAYER:DBU]... [--separator LAYER:PRIORITY,EDGES,LO,HI[,eolmax=N,adjmin=N]]... [--balance LAYER:WINDOW,STEP,MIN,MAX]... [--colour-fill] [--special-same-mask LAYER:MASK]... [--colour-cell-metal LAYER]... [--cell-masks <f.txt>]\n\
                       \x20                         [--check-only] [--parity-only] [--report <f.json>] [--fail-on-findings] [--require-coloured]");
                return Ok(());
            }
            other => return Err(format!("color-masks: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("color-masks: --input <in.odb> required")?;
    if !opts.colour_cell_metal.is_empty() && !opts.check_only && cell_masks_out.is_none() {
        return Err("color-masks: --colour-cell-metal needs --cell-masks <f.txt>: the masks have no place in the .odb, and write-gds must draw them".into());
    }
    let mut db = Db::open(&input)?;
    let mut cell_masks = Vec::new();
    for lef in &cell_lefs {
        let (set, unmatched) = db.apply_lef_macro_masks(lef).map_err(|e| format!("color-masks: --cell-lef {lef}: {e}"))?;
        cell_masks.push(serde_json::json!({"lef": lef, "boxes_set": set, "unmatched": unmatched}));
    }
    let rep = vyges_opendb::masks::colour_masks(&mut db, &opts)?;
    // the log on stderr, causes before effects; the report keeps its own order
    for e in vyges_opendb::masks_log::events(&rep) {
        vyges_events::emit(&e);
    }
    for l in &rep.layers {
        for (kind, n) in l.rules.iter().flat_map(|r| r.not_checked.iter()) {
            diag!("color-masks: {}: {n} {kind} rule(s) stated, not checked", l.name);
        }
        if let Some(n) = l.rules.as_ref().map(|r| r.approximated()).filter(|&n| n > 0) {
            diag!("color-masks: {}: {n} EOLEXTENSIONSPACING SAMEMASK rule(s) checked without a second EXTENSION value or a TWOSIDES that has no MINLENGTH", l.name);
        }
    }
    // A SAMEMASK statement the reader could not place is said, never dropped quietly.
    let mut unread = serde_json::Map::new();
    for (layer, r) in &opts.same_mask_rules {
        if !r.unread.is_empty() {
            diag!("color-masks: {layer}: {} LEF58 SAMEMASK statement(s) not read", r.unread.len());
            unread.insert(layer.clone(), serde_json::json!(r.unread));
        }
    }
    let mut by_kind: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for f in &rep.findings {
        *by_kind.entry(f.kind()).or_default() += 1;
    }
    // 🔑 A pass word never comes from a run that did nothing: no multi-mask layer is its own
    // status, not "applied".
    let status = if rep.layers.is_empty() {
        "no_multi_mask_layers"
    } else if opts.check_only {
        "checked"
    } else if rep.nets_recoloured == 0 && rep.special_coloured == 0 && rep.special_vias_coloured == 0 {
        "up_to_date"
    } else {
        "applied"
    };
    let written = if !opts.check_only && (rep.nets_recoloured > 0 || rep.special_coloured > 0 || rep.special_vias_coloured > 0) {
        let out = output.unwrap_or_else(|| input.clone());
        db.write(&out)?;
        Some(out)
    } else {
        None
    };
    if let Some(path) = &cell_masks_out {
        std::fs::write(path, vyges_opendb::masks::write_cell_masks(&rep.cell_masks))?;
    }
    let json = serde_json::json!({
        "tool": "vyges-opendb",
        "command": "color-masks",
        "status": status,
        "layers": rep.layers.iter().map(|l| serde_json::json!({
            "layer": l.name, "masks": l.num_masks, "horizontal": l.horizontal,
            "track_patterns": l.tracks.len(), "same_mask_spacing": l.same_mask_spacing,
            "same_mask_spacing_source": l.spacing_source.as_str(),
            // the LEF58 SAMEMASK rules checked pair by pair, and those stated but not checked
            "same_mask_rules": l.rules.as_ref().map(|r| serde_json::json!({
                "spacing": r.spacing, "two_widths_tables": r.two_widths.len(),
                "forbidden_spacing": r.forbidden.len(), "eol_extension_spacing": r.eol_extension.len(),
                "joint_corner_spacing": r.joint_corner.len(),
                "eol_spacing": r.eol_spacing.len(),
                // EOL-extension rules checked without a second EXTENSION value or a lone TWOSIDES
                "eol_extension_approximated": r.approximated(),
                "not_checked": r.not_checked.iter().map(|(k, n)| (k.to_string(), serde_json::json!(n)))
                    .collect::<serde_json::Map<_, _>>(),
            })),
        })).collect::<Vec<_>>(),
        "same_mask_rules_unread": unread,
        "tracks_without_mask": rep.unmasked_tracks,
        "nets_checked": rep.nets_checked,
        "nets_recoloured": rep.nets_recoloured,
        "special_shapes_coloured": rep.special_coloured,
        "special_vias_coloured": rep.special_vias_coloured,
        "shapes": rep.shapes,
        "coloured": rep.coloured,
        "cell_metal_unmasked": rep.cell_metal_unmasked,
        "cell_metal_coloured": rep.cell_masks.len(),
        "cell_masks": cell_masks_out,
        "cell_lefs": cell_masks,
        "decomposition": rep.decomposition.iter().map(|(l, d)| (l.clone(), serde_json::json!({
            "polygons": d.polygons, "components": d.components, "flipped": d.flipped,
            "odd_components": d.odd_components, "anchor_conflicts": d.anchor_conflicts, "anchors": d.anchors, "eol_pairs": d.eol_pairs, "forbidden_pairs": d.forbidden_pairs, "forbidden_left": d.forbidden_left,
            "soft_pairs": d.soft_pairs, "soft_met": d.soft_met, "soft_flips": d.soft_flips,
            "balance": d.balance.iter().map(|(m, b, a)| serde_json::json!({"windows": m, "outside_before": b, "outside_after": a})).collect::<Vec<_>>(),
            "balance_flips": d.balance_flips,
            "fills": d.fills, "fills_changed": d.fills_changed,
            "soft_by_priority": d.soft_by_priority.iter().map(|(p, (n, m))| (p.to_string(), serde_json::json!({"pairs": n, "met": m}))).collect::<serde_json::Map<String, serde_json::Value>>(),
        }))).collect::<serde_json::Map<_, _>>(),
        "findings_by_kind": by_kind,
        "findings": rep.findings.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
        "odb_written": written,
    });
    let text = serde_json::to_string_pretty(&json)?;
    if let Some(r) = report {
        std::fs::write(&r, &text)?;
    }
    println!("{text}");
    // ⛔ The tapeout gate: a multi-patterned layer reaches the masks only through its colours, so
    // a shape left uncoloured has no mask to be written to. Refused loudly, with every shape named,
    // never passed with a warning. Exit 3 (refused) is not exit 1 (findings standing).
    if require_coloured {
        let unc = vyges_opendb::masks::uncoloured(&rep);
        if !unc.is_empty() {
            for f in unc.iter().take(50) {
                diag!("[ERROR] color-masks: uncoloured on a multi-mask layer: {}", f.to_json());
            }
            if unc.len() > 50 {
                diag!("[ERROR] color-masks: ... and {} more (all in the report)", unc.len() - 50);
            }
            diag!(
                "[ERROR] color-masks: REFUSED: {} shape(s) on multi-mask layer(s) carry no mask; a multi-patterned layer must be fully coloured for tapeout",
                unc.len()
            );
            std::process::exit(3);
        }
    }
    if fail_on_findings && !rep.findings.is_empty() {
        return Err(format!("color-masks: {} finding(s)", rep.findings.len()).into());
    }
    Ok(())
}

const CHECK_GDS_LAYERS_DESCRIBE: &str = r#"{
  "step": "check-gds-layers",
  "summary": "Check the (layer, datatype) pairs a finished layout (GDSII or OASIS) uses, read with no code shared with any writer: every pair must be on the allowed list; no drawn shape may sit on a pair the layer map sends uncoloured shapes of a multi-mask layer to; optionally, no map target outside the allowed list. Any finding is a refusal (exit 3). Nothing about any foundry is built in: the list and the map are inputs.",
  "unix_only": true,
  "args": [
    { "name": "--gds", "kind": "input", "type": "path", "required": true, "description": "the layout to check (.gds, or .oas/.oasis)" },
    { "name": "--allowed-pairs", "kind": "input", "type": "path", "required": false, "description": "the allowed GDS layer/datatype pairs, one `L D` per line" },
    { "name": "--map", "kind": "input", "type": "path", "required": false, "description": "the LEF/DEF layer map the layout was streamed with; with --lef or --input it names the pairs an uncoloured shape of a multi-mask layer goes to" },
    { "name": "--lef", "kind": "input", "type": "path", "required": false, "description": "tech LEF: which routing layers are multi-mask (MASK n, n >= 2)" },
    { "name": "--input", "kind": "input", "type": "path", "required": false, "description": "a design .odb, instead of --lef, for the same" },
    { "name": "--check-map", "kind": "flag", "type": "bool", "required": false, "description": "also refuse map targets outside the allowed list (needs --map and --allowed-pairs)" },
    { "name": "--report", "kind": "output", "type": "path", "required": false, "description": "write the JSON report here as well as to stdout" }
  ]
}"#;

/// `check-gds-layers --gds <f> [--allowed-pairs <f>] [--map <f> (--lef <tech.lef> | --input <f.odb>)]
/// [--check-map] [--report <f.json>] | --describe`.
fn check_gds_layers(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    use vyges_opendb::gds_layers as gl;
    let (mut gds, mut allowed, mut map, mut input, mut report) = (None, None, None, None, None);
    let (mut lefs, mut check_map) = (Vec::new(), false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--gds" => gds = args.next(),
            "--allowed-pairs" => allowed = Some(args.next().ok_or("check-gds-layers: --allowed-pairs needs a FILE")?),
            "--map" => map = Some(args.next().ok_or("check-gds-layers: --map needs a FILE")?),
            "--lef" => lefs.push(args.next().ok_or("check-gds-layers: --lef needs a FILE")?),
            "--input" | "-i" => input = args.next(),
            "--check-map" => check_map = true,
            "--report" => report = args.next(),
            "--describe" => {
                println!("{CHECK_GDS_LAYERS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb check-gds-layers --gds <f.gds|f.oas> [--allowed-pairs <pairs.txt>]\n\
                       \x20                              [--map <f.map> (--lef <tech.lef> | --input <f.odb>)] [--check-map]\n\
                       \x20                              [--report <f.json>]");
                return Ok(());
            }
            other => return Err(format!("check-gds-layers: unknown argument: {other}").into()),
        }
    }
    let bad = |m: &str| -> ! {
        diag!("vyges-opendb: error: check-gds-layers: {m}");
        std::process::exit(2);
    };
    let Some(gds) = gds else { bad("--gds <f.gds|f.oas> required") };
    if map.is_some() != (!lefs.is_empty() || input.is_some()) {
        bad("--map and the tech (--lef <tech.lef> or --input <f.odb>) go together");
    }
    if check_map && (map.is_none() || allowed.is_none()) {
        bad("--check-map needs --map and --allowed-pairs");
    }
    // 🔑 A pass word never comes from a run that checked nothing.
    if allowed.is_none() && map.is_none() {
        bad("nothing to check: give --allowed-pairs and/or --map with the tech");
    }
    let census = gl::census_path(&gds)?;
    if census.elements == 0 {
        bad(&format!("{gds}: the layout holds no shapes; nothing was checked"));
    }
    let pairs = match &allowed {
        Some(p) => Some(vyges_opendb::gds::parse_allowed_pairs(&std::fs::read_to_string(p)?)?),
        None => None,
    };
    let mut refusals: Vec<String> = Vec::new();
    let not_allowed = pairs.as_ref().map(|p| gl::not_allowed(&census, p));
    for ld in not_allowed.iter().flatten() {
        let u = &census.pairs[ld];
        refusals.push(format!("pair {}/{} is not on the allowed list ({} element(s) in {} structure(s))", ld.0, ld.1, u.by_kind.values().sum::<usize>(), u.structures.len()));
    }
    let (mut multi_mask, mut targets, mut uncoloured, mut map_bad) = (Vec::new(), Default::default(), Vec::new(), None);
    let mut bare: std::collections::BTreeMap<gl::Ld, gl::Bare> = Default::default();
    if let Some(m) = &map {
        let lm = vyges_opendb::gds::LayerMap::parse(&std::fs::read_to_string(m)?)?;
        let db = match &input {
            Some(i) => Db::open(i)?,
            None => {
                let mut db = Db::new();
                for l in &lefs {
                    db.read_lef(l)?;
                }
                db
            }
        };
        for (name, _) in db.layers_with_direction()? {
            if db.layer_get_type(&name)? == "ROUTING" && db.layer_get_num_masks(&name) >= 2 {
                multi_mask.push(name);
            }
        }
        let mm: std::collections::BTreeSet<String> = multi_mask.iter().cloned().collect();
        targets = gl::uncoloured_targets(&lm, &mm);
        if !mm.is_empty() && targets.is_empty() {
            diag!("[WARNING] check-gds-layers: the map sends no uncoloured shape of a multi-mask layer anywhere: such a shape is not streamed at all, so the GDS cannot show it; the design-side gate is color-masks --require-coloured");
        }
        uncoloured = gl::uncoloured_found(&census, &targets);
        bare = gl::uncovered(&gds, &lm, &uncoloured).map_err(|e| format!("check-gds-layers: cover of the uncoloured shapes: {e}"))?;
        for u in &uncoloured {
            let Some(left) = bare.get(&u.ld) else { continue };
            diag!("check-gds-layers: pair {}/{}: {} piece(s) under no coloured shape, one in {} at ({}, {})", u.ld.0, u.ld.1, left.pieces, left.at.0, left.at.1.0, left.at.1.1);
            let names: Vec<&str> = u.structures.iter().take(10).map(String::as_str).collect();
            refusals.push(format!(
                "pair {}/{} holds {} uncoloured shape(s) of multi-mask layer(s) {} (structures: {}{})",
                u.ld.0, u.ld.1, u.drawn, u.layers.iter().cloned().collect::<Vec<_>>().join(","), names.join(","),
                if u.structures.len() > 10 { format!(" and {} more", u.structures.len() - 10) } else { String::new() }
            ));
        }
        if check_map {
            let v = gl::map_not_allowed(&lm, pairs.as_ref().expect("checked above"));
            for line in &v {
                refusals.push(format!("layer map entry targets a pair not on the allowed list: {line}"));
            }
            map_bad = Some(v);
        }
    }
    let json = serde_json::json!({
        "tool": "vyges-opendb",
        "command": "check-gds-layers",
        "status": if refusals.is_empty() { "clean" } else { "refused" },
        "layout": gds,
        "format": census.format,
        "structures": census.structures,
        "elements": census.elements,
        "pairs": census.pairs.iter().map(|(ld, u)| serde_json::json!({
            "layer": ld.0, "datatype": ld.1, "elements": u.by_kind, "structures": u.structures.len(),
            "allowed": pairs.as_ref().map(|p| p.contains(ld)),
        })).collect::<Vec<_>>(),
        "allowed_pairs": allowed.as_ref().map(|f| serde_json::json!({
            "file": f, "listed": pairs.as_ref().map_or(0, |p| p.len()),
            "not_allowed": not_allowed.iter().flatten().map(|ld| [ld.0, ld.1]).collect::<Vec<_>>(),
        })),
        "uncoloured": map.as_ref().map(|f| serde_json::json!({
            "map": f, "multi_mask_layers": multi_mask,
            "targets": targets.iter().map(|(ld, ls)| serde_json::json!({"layer": ld.0, "datatype": ld.1, "from": ls})).collect::<Vec<_>>(),
            "found": uncoloured.iter().map(|u| serde_json::json!({
                "layer": u.ld.0, "datatype": u.ld.1, "from": u.layers, "shapes": u.drawn, "structures": u.structures,
                "pieces_not_covered": bare.get(&u.ld).map_or(0, |b| b.pieces),
            })).collect::<Vec<_>>(),
        })),
        "map_targets_not_allowed": map_bad,
        "refusals": refusals,
    });
    let text = serde_json::to_string_pretty(&json)?;
    if let Some(r) = report {
        std::fs::write(&r, &text)?;
    }
    println!("{text}");
    if !refusals.is_empty() {
        for r in &refusals {
            diag!("[ERROR] check-gds-layers: {r}");
        }
        diag!("[ERROR] check-gds-layers: REFUSED: {gds}: {} finding(s); this layout is not fit for tapeout", refusals.len());
        std::process::exit(3);
    }
    diag!("check-gds-layers: {gds}: clean ({} pair(s), {} element(s))", census.pairs.len(), census.elements);
    Ok(())
}

const CHECK_ENCLOSURE_EDGE_DESCRIBE: &str = r#"{
  "step": "check-enclosure-edge",
  "summary": "Pre-screen the LEF58 ENCLOSUREEDGE rules of every cut layer: read the rules from the layer's LEF text (odb keeps it but builds no rule), check the OPPOSITE forms (with NOCONCAVECORNER and EXCEPTEOL) on every routed and special-wire cut against the merged metal above, and list every other form as not checked with its clause. Reports only; changes nothing.",
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": false, "description": "design .odb (or give --lef)" },
    { "name": "--lef", "kind": "input", "type": "path", "required": false, "repeatable": true, "description": "tech LEF, then cell LEFs, read into a new database" },
    { "name": "--def", "kind": "input", "type": "path", "required": false, "description": "DEF read after the --lef files; without it only the rules are read" },
    { "name": "--report", "kind": "output", "type": "path", "required": false, "description": "write the JSON report here as well as to stdout" },
    { "name": "--fail-on-findings", "kind": "flag", "type": "bool", "required": false, "description": "exit 1 when anything is reported" }
  ]
}"#;

/// `check-enclosure-edge (--input <f.odb> | --lef <tech.lef>... [--def <f.def>]) [--report <f.json>]
/// [--fail-on-findings] | --describe`.
fn check_enclosure_edge(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut def, mut report) = (None, None, None);
    let mut lefs: Vec<String> = Vec::new();
    let mut fail_on_findings = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--lef" => lefs.push(args.next().ok_or("check-enclosure-edge: --lef needs a path")?),
            "--def" => def = args.next(),
            "--report" => report = args.next(),
            "--fail-on-findings" => fail_on_findings = true,
            "--describe" => {
                println!("{CHECK_ENCLOSURE_EDGE_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb check-enclosure-edge (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... [--def <f.def>])\n\
                       \x20                                  [--report <f.json>] [--fail-on-findings]");
                return Ok(());
            }
            other => return Err(format!("check-enclosure-edge: unknown argument: {other}").into()),
        }
    }
    let db = match (input, lefs.is_empty()) {
        (Some(i), true) if def.is_none() => Db::open(&i)?,
        (None, false) => {
            let mut db = Db::new();
            for l in &lefs {
                db.read_lef(l)?;
            }
            if let Some(d) = &def {
                db.read_def(d, "default")?;
            }
            db
        }
        _ => return Err("check-enclosure-edge: give --input <f.odb>, or --lef ... [--def <f.def>]".into()),
    };
    let rep = vyges_opendb::enclosure_edge::check_enclosure_edges(&db)?;
    // Clause and count only: the statement text is the technology's and stays out of the log.
    for l in &rep.layers {
        let mut by_clause: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for nc in &l.rules.not_checked {
            *by_clause.entry(nc.clause).or_default() += 1;
        }
        for (clause, n) in by_clause {
            diag!("check-enclosure-edge: {}: {n} ENCLOSUREEDGE rule(s) not checked: {clause}", l.rules.cut_layer);
        }
    }
    let mut by_kind: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for f in &rep.findings {
        *by_kind.entry(f.kind()).or_default() += 1;
    }
    // 🔑 A pass word never comes from a run that did nothing: each case is its own status.
    let status = if rep.layers.is_empty() {
        "no_rules"
    } else if rep.rules_checked() == 0 {
        "nothing_checkable"
    } else if !rep.has_block {
        "rules_read"
    } else {
        "checked"
    };
    let json = serde_json::json!({
        "tool": "vyges-opendb",
        "command": "check-enclosure-edge",
        "status": status,
        "rules_checked": rep.rules_checked(),
        "rules_not_checked": rep.not_checked_by_clause(),
        "layers": rep.layers.iter().map(|l| serde_json::json!({
            "layer": l.rules.cut_layer, "above": l.rules.above_layer,
            "statements": l.rules.statements, "rules_checked": l.rules.rules.len(),
            "rules_not_checked": l.rules.not_checked.len(),
            "cuts": l.cuts, "cuts_checked": l.cuts_checked,
        })).collect::<Vec<_>>(),
        "findings_by_kind": by_kind,
        "findings": rep.findings.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
    });
    let text = serde_json::to_string_pretty(&json)?;
    if let Some(r) = report {
        std::fs::write(&r, &text)?;
    }
    println!("{text}");
    if fail_on_findings && !rep.findings.is_empty() {
        return Err(format!("check-enclosure-edge: {} finding(s)", rep.findings.len()).into());
    }
    Ok(())
}

const CHECK_EOL_ENCLOSURE_DESCRIBE: &str = r#"{
  "step": "check-eol-enclosure",
  "summary": "Pre-screen the LEF58 EOLENCLOSURE rules of every cut layer: read the rules from the layer's LEF text (odb keeps it but builds no rule), check the overhang of every routed and special-wire cut onto an end-of-line edge of the merged metal below and/or above (all edges, SHORTEDGEONLY or LONGEDGEONLY, with an exact overhang), and list every other form as not checked with its clause. Reports only; changes nothing.",
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": false, "description": "design .odb (or give --lef)" },
    { "name": "--lef", "kind": "input", "type": "path", "required": false, "repeatable": true, "description": "tech LEF, then cell LEFs, read into a new database" },
    { "name": "--def", "kind": "input", "type": "path", "required": false, "description": "DEF read after the --lef files; without it only the rules are read" },
    { "name": "--report", "kind": "output", "type": "path", "required": false, "description": "write the JSON report here as well as to stdout" },
    { "name": "--min-side", "kind": "option", "type": "number", "required": false, "description": "shortest side, in microns, a line end may have beside it; a shorter one makes it no line end (default 0: any)" },
    { "name": "--fail-on-findings", "kind": "flag", "type": "bool", "required": false, "description": "exit 1 when anything is reported" }
  ]
}"#;

/// `check-eol-enclosure (--input <f.odb> | --lef <tech.lef>... [--def <f.def>]) [--report <f.json>]
/// [--fail-on-findings] | --describe`.
fn check_eol_enclosure(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut def, mut report) = (None, None, None);
    let mut lefs: Vec<String> = Vec::new();
    let mut fail_on_findings = false;
    let mut min_side = 0.0_f64;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--lef" => lefs.push(args.next().ok_or("check-eol-enclosure: --lef needs a path")?),
            "--def" => def = args.next(),
            "--report" => report = args.next(),
            "--min-side" => {
                min_side = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|v: &f64| v.is_finite() && *v >= 0.0)
                    .ok_or("check-eol-enclosure: --min-side needs a length in microns, 0 or more")?;
            }
            "--fail-on-findings" => fail_on_findings = true,
            "--describe" => {
                println!("{CHECK_EOL_ENCLOSURE_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb check-eol-enclosure (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... [--def <f.def>])\n\
                       \x20                                 [--min-side <um>] [--report <f.json>] [--fail-on-findings]");
                return Ok(());
            }
            other => return Err(format!("check-eol-enclosure: unknown argument: {other}").into()),
        }
    }
    let db = match (input, lefs.is_empty()) {
        (Some(i), true) if def.is_none() => Db::open(&i)?,
        (None, false) => {
            let mut db = Db::new();
            for l in &lefs {
                db.read_lef(l)?;
            }
            if let Some(d) = &def {
                db.read_def(d, "default")?;
            }
            db
        }
        _ => return Err("check-eol-enclosure: give --input <f.odb>, or --lef ... [--def <f.def>]".into()),
    };
    let rep = vyges_opendb::eol_enclosure::check_eol_enclosures_with(&db, min_side)?;
    // Clause and count only: the statement text is the technology's and stays out of the log.
    for l in &rep.layers {
        let mut by_clause: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for nc in &l.rules.not_checked {
            *by_clause.entry(nc.clause).or_default() += 1;
        }
        for (clause, n) in by_clause {
            diag!("check-eol-enclosure: {}: {n} EOLENCLOSURE rule(s) not checked: {clause}", l.rules.cut_layer);
        }
    }
    let mut by_kind: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for f in &rep.findings {
        *by_kind.entry(f.kind()).or_default() += 1;
    }
    // 🔑 A pass word never comes from a run that did nothing: each case is its own status.
    let status = if rep.layers.is_empty() {
        "no_rules"
    } else if rep.rules_checked() == 0 {
        "nothing_checkable"
    } else if !rep.has_block {
        "rules_read"
    } else {
        "checked"
    };
    let json = serde_json::json!({
        "tool": "vyges-opendb",
        "command": "check-eol-enclosure",
        "status": status,
        "min_side_um": min_side,
        "rules_checked": rep.rules_checked(),
        "rules_not_checked": rep.not_checked_by_clause(),
        "layers": rep.layers.iter().map(|l| serde_json::json!({
            "layer": l.rules.cut_layer, "below": l.rules.below_layer, "above": l.rules.above_layer,
            "statements": l.rules.statements, "rules_checked": l.rules.rules.len(),
            "rules_not_checked": l.rules.not_checked.len(),
            "cuts": l.cuts, "cuts_checked": l.cuts_checked,
        })).collect::<Vec<_>>(),
        "findings_by_kind": by_kind,
        "findings": rep.findings.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
    });
    let text = serde_json::to_string_pretty(&json)?;
    if let Some(r) = report {
        std::fs::write(&r, &text)?;
    }
    println!("{text}");
    if fail_on_findings && !rep.findings.is_empty() {
        return Err(format!("check-eol-enclosure: {} finding(s)", rep.findings.len()).into());
    }
    Ok(())
}

const CHECK_PRL_TWO_SIDES_DESCRIBE: &str = r#"{
  "step": "check-prl-two-sides",
  "summary": "Pre-screen the LEF58 PRLTWOSIDESSPACING rules of every cut layer: read the rules from the layer's LEF text (odb keeps it but builds no rule), check the centre-to-centre spacing of every pair of routed and special-wire cuts of the named classes (prlSpacing when one axis's PRL is in the first range and the other's in the second, nonPrlSpacing otherwise), and list every other form as not checked with its clause. Reports only; changes nothing.",
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": false, "description": "design .odb (or give --lef)" },
    { "name": "--lef", "kind": "input", "type": "path", "required": false, "repeatable": true, "description": "tech LEF, then cell LEFs, read into a new database" },
    { "name": "--def", "kind": "input", "type": "path", "required": false, "description": "DEF read after the --lef files; without it only the rules are read" },
    { "name": "--report", "kind": "output", "type": "path", "required": false, "description": "write the JSON report here as well as to stdout" },
    { "name": "--fail-on-findings", "kind": "flag", "type": "bool", "required": false, "description": "exit 1 when anything is reported" }
  ]
}"#;

/// `check-prl-two-sides (--input <f.odb> | --lef <tech.lef>... [--def <f.def>]) [--report <f.json>]
/// [--fail-on-findings] | --describe`.
fn check_prl_two_sides(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut def, mut report) = (None, None, None);
    let mut lefs: Vec<String> = Vec::new();
    let mut fail_on_findings = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--lef" => lefs.push(args.next().ok_or("check-prl-two-sides: --lef needs a path")?),
            "--def" => def = args.next(),
            "--report" => report = args.next(),
            "--fail-on-findings" => fail_on_findings = true,
            "--describe" => {
                println!("{CHECK_PRL_TWO_SIDES_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb check-prl-two-sides (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... [--def <f.def>])\n\
                       \x20                                 [--report <f.json>] [--fail-on-findings]");
                return Ok(());
            }
            other => return Err(format!("check-prl-two-sides: unknown argument: {other}").into()),
        }
    }
    let db = match (input, lefs.is_empty()) {
        (Some(i), true) if def.is_none() => Db::open(&i)?,
        (None, false) => {
            let mut db = Db::new();
            for l in &lefs {
                db.read_lef(l)?;
            }
            if let Some(d) = &def {
                db.read_def(d, "default")?;
            }
            db
        }
        _ => return Err("check-prl-two-sides: give --input <f.odb>, or --lef ... [--def <f.def>]".into()),
    };
    let rep = vyges_opendb::prl_two_sides::check_prl_two_sides(&db)?;
    // Clause and count only: the statement text is the technology's and stays out of the log.
    for l in &rep.layers {
        let mut by_clause: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for nc in &l.rules.not_checked {
            *by_clause.entry(nc.clause).or_default() += 1;
        }
        for (clause, n) in by_clause {
            diag!("check-prl-two-sides: {}: {n} PRLTWOSIDESSPACING rule(s) not checked: {clause}", l.rules.cut_layer);
        }
    }
    let mut by_kind: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for f in &rep.findings {
        *by_kind.entry(f.kind()).or_default() += 1;
    }
    // 🔑 A pass word never comes from a run that did nothing: each case is its own status.
    let status = if rep.layers.is_empty() {
        "no_rules"
    } else if rep.rules_checked() == 0 {
        "nothing_checkable"
    } else if !rep.has_block {
        "rules_read"
    } else {
        "checked"
    };
    let json = serde_json::json!({
        "tool": "vyges-opendb",
        "command": "check-prl-two-sides",
        "status": status,
        "rules_checked": rep.rules_checked(),
        "rules_not_checked": rep.not_checked_by_clause(),
        "layers": rep.layers.iter().map(|l| serde_json::json!({
            "layer": l.rules.cut_layer,
            "statements": l.rules.statements, "rules_checked": l.rules.rules.len(),
            "rules_not_checked": l.rules.not_checked.len(),
            "cuts": l.cuts, "cuts_checked": l.cuts_checked,
        })).collect::<Vec<_>>(),
        "findings_by_kind": by_kind,
        "findings": rep.findings.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
    });
    let text = serde_json::to_string_pretty(&json)?;
    if let Some(r) = report {
        std::fs::write(&r, &text)?;
    }
    println!("{text}");
    if fail_on_findings && !rep.findings.is_empty() {
        return Err(format!("check-prl-two-sides: {} finding(s)", rep.findings.len()).into());
    }
    Ok(())
}

const CHECK_MASK_BALANCE_DESCRIBE: &str = r#"{
  "step": "check-mask-balance",
  "summary": "Pre-screen per-window mask balance on every multi-mask routing layer: over windows of the die (side --balance-window, stepped --balance-step, clipped at the die edge), the mask-1 share = mask-1 area / all metal area (every mask, uncoloured design and cell metal, fill of every mask; each category merged), reported for every window outside the closed --balance-range. Reports only; changes nothing. No reference tool checks this rule.",
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input", "type": "path", "required": false, "description": "design .odb (or give --lef and --def)" },
    { "name": "--lef", "kind": "input", "type": "path", "required": false, "repeatable": true, "description": "tech LEF, then cell LEFs, read into a new database" },
    { "name": "--def", "kind": "input", "type": "path", "required": false, "description": "DEF read after the --lef files (required with --lef)" },
    { "name": "--balance-window", "kind": "param", "type": "float", "required": true, "description": "window side, microns" },
    { "name": "--balance-step", "kind": "param", "type": "float", "required": true, "description": "window step, microns (no larger than the window)" },
    { "name": "--balance-range", "kind": "param", "type": "string", "required": true, "description": "allowed mask-1 share as lo,hi (closed, 0 <= lo <= hi <= 1)" },
    { "name": "--report", "kind": "output", "type": "path", "required": false, "description": "write the JSON report here as well as to stdout" },
    { "name": "--fail-on-findings", "kind": "flag", "type": "bool", "required": false, "description": "exit 1 when a window is outside the range" }
  ]
}"#;

/// `check-mask-balance (--input <f.odb> | --lef <tech.lef>... --def <f.def>) --balance-window <um>
/// --balance-step <um> --balance-range <lo>,<hi> [--report <f.json>] [--fail-on-findings] | --describe`.
fn check_mask_balance(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut def, mut report) = (None, None, None);
    let (mut window, mut step, mut range) = (None, None, None);
    let mut lefs: Vec<String> = Vec::new();
    let mut fail_on_findings = false;
    let um = |flag: &str, v: Option<String>| -> Result<f64, Fail> {
        let v = v.ok_or(format!("check-mask-balance: {flag} needs a value in microns"))?;
        v.parse::<f64>().map_err(|_| format!("check-mask-balance: {flag}: not a number: {v}").into())
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--lef" => lefs.push(args.next().ok_or("check-mask-balance: --lef needs a path")?),
            "--def" => def = args.next(),
            "--report" => report = args.next(),
            "--balance-window" => window = Some(um("--balance-window", args.next())?),
            "--balance-step" => step = Some(um("--balance-step", args.next())?),
            "--balance-range" => {
                let v = args.next().ok_or("check-mask-balance: --balance-range needs lo,hi")?;
                let parts: Vec<&str> = v.split(',').collect();
                let [lo, hi] = parts[..] else {
                    return Err(format!("check-mask-balance: --balance-range: expected lo,hi, got {v}").into());
                };
                match (lo.trim().parse::<f64>(), hi.trim().parse::<f64>()) {
                    (Ok(lo), Ok(hi)) => range = Some((lo, hi)),
                    _ => return Err(format!("check-mask-balance: --balance-range: not numbers: {v}").into()),
                }
            }
            "--fail-on-findings" => fail_on_findings = true,
            "--describe" => {
                println!("{CHECK_MASK_BALANCE_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb check-mask-balance (--input <f.odb> | --lef <tech.lef> [--lef <cells.lef>]... --def <f.def>)\n\
                       \x20                                 --balance-window <um> --balance-step <um> --balance-range <lo>,<hi>\n\
                       \x20                                 [--report <f.json>] [--fail-on-findings]");
                return Ok(());
            }
            other => return Err(format!("check-mask-balance: unknown argument: {other}").into()),
        }
    }
    // No defaults: the window, step and range are the rule's, and no value is assumed.
    let (Some(window), Some(step), Some((lo, hi))) = (window, step, range) else {
        return Err("check-mask-balance: give --balance-window, --balance-step and --balance-range".into());
    };
    let db = match (input, lefs.is_empty(), def) {
        (Some(i), true, None) => Db::open(&i)?,
        (None, false, Some(d)) => {
            let mut db = Db::new();
            for l in &lefs {
                db.read_lef(l)?;
            }
            db.read_def(&d, "default")?;
            db
        }
        _ => return Err("check-mask-balance: give --input <f.odb>, or --lef ... --def <f.def>".into()),
    };
    let dbu = f64::from(db.dbu_per_micron());
    let to_dbu = |v: f64| (v * dbu).round();
    let (w, s) = (to_dbu(window), to_dbu(step));
    if !(1.0..=f64::from(i32::MAX)).contains(&w) || !(1.0..=f64::from(i32::MAX)).contains(&s) {
        return Err(format!("check-mask-balance: window {window} um and step {step} um must be at least 1 DBU").into());
    }
    let opts = vyges_opendb::masks_balance::BalanceOptions::new(w as i32, s as i32, lo, hi)
        .map_err(|e| format!("check-mask-balance: {e}"))?;
    let rep = vyges_opendb::masks_balance::check_mask_balance(&db, &opts)?;
    // 🔑 A pass word never comes from a run that did nothing: each case is its own status.
    let status = if rep.layers.is_empty() {
        "no_multi_mask_layers"
    } else if rep.windows_checked() == 0 {
        "nothing_checkable"
    } else {
        "checked"
    };
    let json = serde_json::json!({
        "tool": "vyges-opendb",
        "command": "check-mask-balance",
        "status": status,
        "window_dbu": opts.window,
        "step_dbu": opts.step,
        "range": [opts.lo, opts.hi],
        "die": rep.die,
        "windows_checked": rep.windows_checked(),
        "windows_outside": rep.findings.len(),
        "layers": rep.layers.iter().map(|l| serde_json::json!({
            "layer": l.layer, "masks": l.num_masks,
            "design_shapes": l.design_shapes, "fill_shapes": l.fill_shapes,
            "windows": l.windows, "windows_checked": l.windows_checked,
            "windows_empty": l.windows_empty, "windows_outside": l.windows_outside,
            "min_share": l.min_share, "max_share": l.max_share,
        })).collect::<Vec<_>>(),
        "findings": rep.findings.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
    });
    let text = serde_json::to_string_pretty(&json)?;
    if let Some(r) = report {
        std::fs::write(&r, &text)?;
    }
    println!("{text}");
    if fail_on_findings && !rep.findings.is_empty() {
        return Err(format!("check-mask-balance: {} window(s) outside the range", rep.findings.len()).into());
    }
    Ok(())
}

const READ_DEF_DESCRIBE: &str = r#"{
  "step": "read-def",
  "summary": "Import a DEF into an existing design (its tech/libs) — libodb v1 LEF/DEF I/O.",
  "librelane_equivalent": "odb read_def",
  "unix_only": true,
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path", "required": true, "description": "input .odb (provides tech + libs)" },
    { "name": "--def",    "kind": "input",  "type": "path", "required": true, "description": "DEF file to import" },
    { "name": "--output", "kind": "output", "type": "path", "required": true, "description": "output .odb" }
  ]
}"#;

/// `read-def --input <in.odb> --def <f.def> --output <out.odb> | --describe`.
fn read_def(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut def, mut output) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--def" => def = args.next(),
            "--output" | "-o" => output = args.next(),
            "--describe" => {
                println!("{READ_DEF_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb read-def --input <in.odb> --def <f.def> --output <out.odb>");
                return Ok(());
            }
            other => return Err(format!("read-def: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("read-def: --input <in.odb> required")?;
    let def = def.ok_or("read-def: --def <f.def> required")?;
    let output = output.ok_or("read-def: --output <out.odb> required")?;
    let mut db = Db::open(&input)?;
    db.read_def(&def, "default")?;
    db.write(&output)?;
    diag!("read-def: {input} + {def} -> {output}");
    Ok(())
}

const IMPORT_DESCRIBE: &str = r#"{
  "step": "import",
  "summary": "Build a design database from LEF plus a DEF or a structural Verilog netlist, with no other tool in the loop.",
  "inputs": ["lef", "def", "verilog"],
  "outputs": ["odb"]
}"#;

/// `import`: LEF(s) + DEF -> `.odb`, starting from an EMPTY database.
///
/// ⛔ **This closes the last thing only OpenROAD could do.** `read-def` needs a tech and libraries
/// to read against, and until `read_lef` existed nothing on our side could create them — so every
/// chain had to begin with an OpenROAD-built handoff.
///
/// 🔑 **LEF ORDER MATTERS and is the caller's**: the first `--lef` creates the tech, every later one
/// adds a library to it, exactly as `read_lef` does. Give the technology LEF first.
fn import(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut lefs, mut def, mut output) = (Vec::new(), None, None);
    let mut verilog: Option<String> = None;
    let mut top: Option<String> = None;
    let mut cache_mb: Option<usize> = None;
    let mut omit_filename_prop = false;
    let mut hierarchy = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--lef" => lefs.push(args.next().ok_or("import: --lef needs a FILE")?),
            "--top" => top = Some(args.next().ok_or("import: --top needs a MODULE")?),
            "--module-cache-mb" => {
                let v = args.next().ok_or("import: --module-cache-mb needs a number")?;
                cache_mb = Some(v.parse().map_err(|_| format!("import: --module-cache-mb {v}: not a number"))?);
            }
            "--omit-filename-prop" => omit_filename_prop = true,
            "--hier" => hierarchy = true,
            "--def" => def = args.next(),
            "--verilog" => verilog = args.next(),
            "--output" | "-o" => output = args.next(),
            "--describe" => {
                println!("{IMPORT_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb import --lef <tech.lef> [--lef <more.lef> ...] \
                           [--def <f.def>] [--verilog <f.v> [--top <module>] [--module-cache-mb N] [--omit-filename-prop] [--hier]] --output <out.odb>\n\
                           \n  The FIRST --lef creates the tech; give the technology LEF first.\n\
                           \n  --def and --verilog are alternative ways to bring in the design.\n\
                           \n  The netlist is linked hierarchically into a flat design, as read_verilog +\n\
                           \n  link_design <top> does; --top names the top (default: the one module no other\n\
                           \n  instantiates; for a one-module file, that module). Each module instance gets its\n\
                           \n  own uniquely named module and module instance, each leaf is owned by its module, and a Yosys src attribute becomes\n\
                           \n  src / src_file_id / src_file_line instance properties (--omit-filename-prop: none).\n\
                           \n  --hier (link_design -hier) also makes module ports, module-instance pins and\n\
                           \n  module nets; the hierarchy flag is not set yet.");
                return Ok(());
            }
            other => return Err(format!("import: unknown argument: {other}").into()),
        }
    }
    if lefs.is_empty() {
        return Err("import: at least one --lef is required (the first creates the tech)".into());
    }
    let output = output.ok_or("import: --output <out.odb> required")?;

    let mut db = Db::new();
    for lef in &lefs {
        db.read_lef(lef)?;
    }
    if let Some(def) = &def {
        db.read_def(def, "default")?;
    }
    if let Some(v) = &verilog {
        // 🔑 Every netlist goes through the link, as `read_verilog` + `link_design` does; with one
        // module the top is that module. The old flat path for single-module files was retired
        // 2026-11-13: it differed from the reference on 17 of 19 single-module cases (instance
        // order, constant nets), the link on none.
        let mut opts = vyges_opendb::verilog_link::LinkOptions { top: top.clone(), omit_filename_prop, hierarchy, ..Default::default() };
        if let Some(mb) = cache_mb {
            opts.cache_bytes = mb << 20;
        }
        let mut sink = vyges_opendb::verilog_link::DbSink { db: &mut db };
        // Parse errors already name the file; errors from the database do not.
        let r = vyges_opendb::verilog_link::link_file(v, &opts, &mut sink).map_err(|e| {
            if e.starts_with(v.as_str()) { format!("import: {e}") } else { format!("import: {v}: {e}") }
        })?;
        for (code, msg) in &r.warnings {
            diag!("[WARNING {code}] {msg}");
        }
        diag!(
            "import: linked {v} at top {}: {} instances ({} module instances flattened, {} modules), {} nets, {} ports, {} pins; \
             {} module bodies parsed, {} from cache",
            r.top, r.insts, r.module_instances, r.modules, r.nets, r.bterms, r.iterms, r.bodies_parsed, r.bodies_cached
        );
    }
    db.write(&output)?;
    diag!(
        "import: {} LEF(s){}{} -> {output}",
        lefs.len(),
        def.as_ref().map(|d| format!(" + {d}")).unwrap_or_default(),
        verilog.as_ref().map(|v| format!(" + {v}")).unwrap_or_default()
    );
    Ok(())
}

const APPLY_DEF_TEMPLATE_DESCRIBE: &str = r#"{
  "step": "apply-def-template",
  "summary": "Apply a template DEF's floorplan (DIEAREA/TRACKS/ROWS/COMPONENTS/PINS) to a design.",
  "librelane_equivalent": "Odb.ApplyDEFTemplate",
  "unix_only": true,
  "args": [
    { "name": "--input",    "kind": "input",  "type": "path", "required": true, "description": "input .odb design" },
    { "name": "--template", "kind": "input",  "type": "path", "required": true, "description": "template DEF (floorplan)" },
    { "name": "--output",   "kind": "output", "type": "path", "required": true, "description": "output .odb" }
  ]
}"#;

/// `apply-def-template --input <in.odb> --template <f.def> --output <out.odb> | --describe`.
fn apply_def_template(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut template, mut output) = (None, None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--template" => template = args.next(),
            "--output" | "-o" => output = args.next(),
            "--describe" => {
                println!("{APPLY_DEF_TEMPLATE_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb apply-def-template --input <in.odb> --template <f.def> --output <out.odb>");
                return Ok(());
            }
            other => return Err(format!("apply-def-template: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("apply-def-template: --input <in.odb> required")?;
    let template = template.ok_or("apply-def-template: --template <f.def> required")?;
    let output = output.ok_or("apply-def-template: --output <out.odb> required")?;
    let mut db = Db::open(&input)?;
    db.read_def(&template, "floorplan")?;
    db.write(&output)?;
    diag!("apply-def-template: {input} + {template} -> {output}");
    Ok(())
}

// ---- generic instrumentation surface (get / set / fields) --------------------------------
// Drive the whole machine-generated accessor surface (scripts/generate-bindings.py) by name,
// so `vyges mcp` reaches it through three stable subcommands instead of hundreds.

const FIELDS_DESCRIBE: &str = r#"{
  "step": "fields",
  "summary": "List the generated instrumentation fields (class, field, value/keys) for discovery.",
  "unix_only": true,
  "args": [
    { "name": "--class",    "kind": "filter", "type": "string", "required": false, "description": "restrict to one dbClass" },
    { "name": "--writable", "kind": "flag",   "type": "bool",   "required": false, "description": "list settable fields (needs gen-write)" }
  ],
  "output": "JSON array of { class, field, value|values, keys } on stdout"
}"#;

const GET_DESCRIBE: &str = r#"{
  "step": "get",
  "summary": "Read any generated field by (class, field) with string-encoded addressing keys.",
  "unix_only": true,
  "args": [
    { "name": "--input", "kind": "input",  "type": "path",   "required": true,  "description": "input .odb design" },
    { "name": "--class", "kind": "select", "type": "string", "required": true,  "description": "dbClass, e.g. dbInst" },
    { "name": "--field", "kind": "select", "type": "string", "required": true,  "description": "field name, e.g. get_orient" },
    { "name": "--key",   "kind": "key",    "type": "string", "required": false, "description": "addressing key (repeatable, in order)" }
  ],
  "output": "the field value as JSON on stdout"
}"#;

const SET_DESCRIBE: &str = r#"{
  "step": "set",
  "summary": "Apply a generated setter by (class, field). Requires a --features gen-write build (L2/write).",
  "unix_only": true,
  "level": "L2",
  "args": [
    { "name": "--input",  "kind": "input",  "type": "path",   "required": true,  "description": "input .odb design" },
    { "name": "--output", "kind": "output", "type": "path",   "required": true,  "description": "output .odb" },
    { "name": "--class",  "kind": "select", "type": "string", "required": true,  "description": "dbClass" },
    { "name": "--field",  "kind": "select", "type": "string", "required": true,  "description": "setter field, e.g. set_weight" },
    { "name": "--key",    "kind": "key",    "type": "string", "required": false, "description": "addressing key (repeatable, in order)" },
    { "name": "--value",  "kind": "value",  "type": "string", "required": false, "description": "value to set (repeatable, in order)" }
  ],
  "output": "writes the edited .odb; a one-line confirmation on stderr"
}"#;

/// `fields [--class <dbClass>] [--writable] | --describe` — discovery over the generated surface.
fn fields(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut class, mut writable) = (None, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--class" => class = args.next(),
            "--writable" => writable = true,
            "--describe" => {
                println!("{FIELDS_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb fields [--class <dbClass>] [--writable]");
                return Ok(());
            }
            other => return Err(format!("fields: unknown argument: {other}").into()),
        }
    }
    if writable {
        return list_write_fields(class.as_deref());
    }
    let items: Vec<_> = vyges_opendb::registry::FIELDS
        .iter()
        .filter(|f| class.as_deref().is_none_or(|c| c == f.class))
        .map(|f| serde_json::json!({ "class": f.class, "field": f.field, "value": f.value, "keys": f.keys }))
        .collect();
    println!("{}", serde_json::to_string_pretty(&items)?);
    Ok(())
}

#[cfg(feature = "gen-write")]
fn list_write_fields(class: Option<&str>) -> Result<(), Fail> {
    let items: Vec<_> = vyges_opendb::registry::WRITE_FIELDS
        .iter()
        .filter(|f| class.is_none_or(|c| c == f.class))
        .map(|f| serde_json::json!({ "class": f.class, "field": f.field, "values": f.values, "keys": f.keys }))
        .collect();
    println!("{}", serde_json::to_string_pretty(&items)?);
    Ok(())
}

#[cfg(not(feature = "gen-write"))]
fn list_write_fields(_class: Option<&str>) -> Result<(), Fail> {
    Err("writable fields require a build with --features gen-write (L2/write governance gate)".into())
}

/// `get --input <f.odb> --class <c> --field <f> [--key <k>]... | --describe`.
fn get(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut class, mut field, mut keys) = (None, None, None, Vec::new());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--class" => class = args.next(),
            "--field" => field = args.next(),
            "--key" => {
                if let Some(k) = args.next() {
                    keys.push(k);
                }
            }
            "--describe" => {
                println!("{GET_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb get --input <f.odb> --class <c> --field <f> [--key <k>]...");
                return Ok(());
            }
            other => return Err(format!("get: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("get: --input <f.odb> required")?;
    let class = class.ok_or("get: --class <dbClass> required")?;
    let field = field.ok_or("get: --field <name> required")?;
    let db = Db::open(&input)?;
    let value = vyges_opendb::registry::get(&db, &class, &field, &keys)?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

/// `set --input <in.odb> --output <out.odb> --class <c> --field <f> [--key <k>]... [--value <v>]...`
/// Gated behind `gen-write` (L2/write governance).
#[cfg(feature = "gen-write")]
fn set(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    let (mut input, mut output, mut class, mut field) = (None, None, None, None);
    let (mut keys, mut values): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--input" | "-i" => input = args.next(),
            "--output" | "-o" => output = args.next(),
            "--class" => class = args.next(),
            "--field" => field = args.next(),
            "--key" => {
                if let Some(k) = args.next() {
                    keys.push(k);
                }
            }
            "--value" => {
                if let Some(v) = args.next() {
                    values.push(v);
                }
            }
            "--describe" => {
                println!("{SET_DESCRIBE}");
                return Ok(());
            }
            "-h" | "--help" => {
                diag!("usage: vyges-opendb set --input <in> --output <out> --class <c> --field <f> [--key <k>]... [--value <v>]...");
                return Ok(());
            }
            other => return Err(format!("set: unknown argument: {other}").into()),
        }
    }
    let input = input.ok_or("set: --input <in.odb> required")?;
    let output = output.ok_or("set: --output <out.odb> required")?;
    let class = class.ok_or("set: --class <dbClass> required")?;
    let field = field.ok_or("set: --field <name> required")?;
    let mut db = Db::open(&input)?;
    vyges_opendb::registry::set(&mut db, &class, &field, &keys, &values)?;
    db.write(&output)?;
    diag!("set: {class}.{field} <- {values:?} -> {output}");
    Ok(())
}

#[cfg(not(feature = "gen-write"))]
fn set(mut args: impl Iterator<Item = String>) -> Result<(), Fail> {
    if args.any(|a| a == "--describe") {
        println!("{SET_DESCRIBE}");
        return Ok(());
    }
    Err("`set` requires a build with --features gen-write (L2/write governance gate)".into())
}

#[cfg(test)]
mod surface_tests {
    //! ⛔ **A subcommand that dispatches but is not in `--help` does not exist to the user, and
    //! does not exist to the docs** — `vyges-cli`'s mdbook pages are generated FROM `--help`.
    //! `import` shipped in v0.1.34 dispatching correctly and documented nowhere; it was found by
    //! a person reading the help, which is not a gate. This is the gate.

    use super::{TOOL_DESCRIBE, USAGE};

    /// LibreLane's 21 `Odb.*` steps -> the subcommand here that performs it, or `None`.
    ///
    /// 🔑 **This is the libodb-applier target list**, and it is pinned here rather than counted
    /// in a document because the count is a claim ABOUT THIS BINARY. A doc saying "15 of 21"
    /// cannot notice a subcommand being renamed; this test fails the moment one is.
    ///
    /// ⚠️ **Two of ours each cover TWO of theirs.** LibreLane splits obstruction handling by which
    /// config key it reads (`Add`/`RemovePDNObstructions` vs `Add`/`RemoveRoutingObstructions`);
    /// ours takes the rects from the config, so one command serves both. That is a difference in
    /// step granularity, not in capability, and counting them as one each is what made the
    /// standing "15 of 21" a slight undercount — measured 2026-09-02 it was 16, and
    /// `check-antenna-properties` took it to 18 and `place-diodes` to **21 — all of them**.
    const LIBRELANE_ODB_STEPS: &[(&str, Option<&str>)] = &[
        ("AddPDNObstructions", Some("add-obstructions")),
        ("AddRoutingObstructions", Some("add-obstructions")),
        ("ApplyDEFTemplate", Some("apply-def-template")),
        ("CellFrequencyTables", Some("cell-frequency-tables")),
        ("CustomIOPlacement", Some("custom-io-placement")),
        ("DiodesOnPorts", Some("diodes-on-ports")),
        ("InsertECOBuffers", Some("insert-eco-buffers")),
        ("InsertECODiodes", Some("insert-eco-diodes")),
        ("ManualGlobalPlacement", Some("manual-global-placement")),
        ("ManualMacroPlacement", Some("manual-macro-placement")),
        ("RemovePDNObstructions", Some("remove-obstructions")),
        ("RemoveRoutingObstructions", Some("remove-obstructions")),
        ("ReportDisconnectedPins", Some("report-disconnected-pins")),
        ("ReportWireLength", Some("report-wire-length")),
        ("SetPowerConnections", Some("set-power-connections")),
        ("WriteVerilogHeader", Some("write-verilog-header")),
        // ✅ **Both added 2026-09-02, and reading the reference CORRECTED our own scoping.** These
        // were filed as "antenna-driven" and therefore blocked on `vyges-ant`. They are not:
        // `check_antenna_properties.py` performs NO antenna analysis — it asks whether the LEF
        // states a gate/diffusion area for each pin at all. Pure property inspection, and the
        // cheapest two of the five.
        ("CheckDesignAntennaProperties", Some("check-antenna-properties")),
        ("CheckMacroAntennaProperties", Some("check-antenna-properties")),
        // ✅ **All three closed 2026-09-02** by `place-diodes`, correlated at 648 of 648 diodes
        // against LibreLane 2.4.6 on `skywater130_caravel`'s golden DEF.
        ("FuzzyDiodePlacement", Some("place-diodes")),
        ("PortDiodePlacement", Some("place-diodes")),
        ("HeuristicDiodeInsertion", Some("place-diodes")),
        // ⛔ **CORRECTED 2026-09-02, second time in this table.** The three above were filed as
        // needing antenna analysis. They do not. `FuzzyDiodePlacement` and `PortDiodePlacement`
        // both invoke `librelane/scripts/odbpy/diodes.py place`, which is a **geometric
        // heuristic**: `span = net_manhattan_distance / dbu`, skip anything under a threshold
        // (default `200 * minimum site width`), otherwise insert a diode on each iterm — plus a
        // `--port-protect` rule that always diodes I/O-connected nets. There is no PAR/CAR/PSR/CSR
        // anywhere in it, and no LEF antenna rule is read. `HeuristicDiodeInsertion` and
        // `DiodesOnPorts` are `CompositeStep`s over those two.
        //
        // 🔑 **So NONE of the five ever needed `ant`**, and the label survived two rounds of
        // scheduling because nobody had opened the script. ⚠️ Antenna REPAIR — deciding a diode
        // from a computed ratio — is `OpenROAD.RepairAntennas`, a different step that is genuinely
        // `ant`-adjacent and is not in this list.
    ];

    #[test]
    fn every_claimed_librelane_odb_step_names_a_subcommand_that_exists() {
        assert_eq!(LIBRELANE_ODB_STEPS.len(), 21, "LibreLane ships 21 `Odb.*` steps");
        let have = dispatched();
        for (step, sub) in LIBRELANE_ODB_STEPS {
            if let Some(name) = sub {
                assert!(
                    have.iter().any(|d| d == name),
                    "Odb.{step} is claimed as covered by `{name}`, which run() does not dispatch"
                );
                assert!(
                    USAGE.contains(name),
                    "Odb.{step} is claimed as covered by `{name}`, which is not in --help"
                );
            }
        }
    }

    #[test]
    fn the_librelane_odb_coverage_count_is_what_we_say_it_is() {
        // ⛔ Distinct subcommands, not rows: two rows share `add-obstructions` and two share
        // `remove-obstructions`, so counting rows would claim 16 commands where there are 14.
        let covered: std::collections::BTreeSet<_> =
            LIBRELANE_ODB_STEPS.iter().filter_map(|(_, s)| *s).collect();
        let steps_covered = LIBRELANE_ODB_STEPS.iter().filter(|(_, s)| s.is_some()).count();
        assert_eq!(steps_covered, 21, "ALL 21 of LibreLane's Odb.* steps are covered");
        assert_eq!(covered.len(), 16, "by 16 distinct subcommands");
        // ⛔ **Nothing is uncovered any more.** If a row ever goes back to `None`, that is a
        // REGRESSION rather than a known gap, and it should be argued for rather than assumed.
        assert!(
            LIBRELANE_ODB_STEPS.iter().all(|(_, s)| s.is_some()),
            "an Odb.* step lost its subcommand — coverage was complete on 2026-09-02"
        );
    }

    /// Every `"name" => fn(args)` arm of `run()`'s dispatch, minus the flag arms.
    fn dispatched() -> Vec<String> {
        let src = include_str!("vyges-opendb.rs");
        let body = src
            .split_once("fn run() -> Result<(), Fail> {")
            .expect("run() moved")
            .1;
        body.lines()
            .take_while(|l| !l.contains("\"-V\""))
            .filter_map(|l| {
                let l = l.trim();
                let name = l.strip_prefix('"')?.split_once("\" => ")?.0;
                // ⚠️ Only real command names: skip anything that is not a plain word.
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                    .then(|| name.to_string())
            })
            .collect()
    }

    #[test]
    fn every_dispatched_subcommand_is_in_the_help_text() {
        let missing: Vec<_> = dispatched()
            .into_iter()
            .filter(|c| !USAGE.contains(&format!("\n  {c} ")) && !USAGE.contains(&format!("\n  {c}\n")))
            .collect();
        assert!(missing.is_empty(), "not documented in --help: {missing:?}");
    }

    #[test]
    fn every_dispatched_subcommand_is_in_the_describe_list() {
        let missing: Vec<_> = dispatched()
            .into_iter()
            .filter(|c| !TOOL_DESCRIBE.contains(&format!("\"{c}\"")))
            .collect();
        assert!(missing.is_empty(), "not listed by --describe: {missing:?}");
    }

    #[test]
    fn the_gate_fires_on_an_undocumented_name() {
        // 🔑 A check that cannot fail proves nothing: confirm it rejects a name nobody documented.
        assert!(!USAGE.contains("\n  frobnicate "));
        assert!(!TOOL_DESCRIBE.contains("\"frobnicate\""));
    }
}
