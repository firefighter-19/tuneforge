//! Сравнение двух ROM по одному определению: `tuneforge_rom::diff`.

use std::path::PathBuf;

use tuneforge_core::Address;
use tuneforge_defs::{parse_file, parse_str, resolve, ResolvedRom};
use tuneforge_rom::diff::{
    compare, matches_definition, BitDiff, ByteRangeDiff, CellDiff, RomDiff, TableChange, TableDiff,
};
use tuneforge_rom::RomImage;

const DEF: &str = r#"
<roms>
  <rom>
    <romid>
      <xmlid>TEST0001</xmlid>
      <internalidaddress>0</internalidaddress>
      <internalidstring>TEST0001</internalidstring>
    </romid>
    <table type="Switch" name="(P0420) CAT EFFICIENCY" category="DTC" sizey="1" storageaddress="0x10">
      <state name="on" data="01"/>
      <state name="off" data="00"/>
    </table>
    <table type="Switch" name="(P0458) PURGE VALVE" category="DTC" sizey="1" storageaddress="0x11">
      <state name="on" data="01"/>
      <state name="off" data="00"/>
    </table>
    <table type="2D" name="Idle Speed" category="Idle" storagetype="uint16" endian="big" sizey="4" storageaddress="0x20">
      <scaling units="RPM" expression="x*0.5" to_byte="x*2" format="0"/>
      <table type="Y Axis" name="Coolant" storagetype="uint8" endian="big" storageaddress="0x30"/>
    </table>
    <table type="BitwiseSwitch" name="Flags" category="Misc" sizey="1" storageaddress="0x40">
      <bit name="CEL" position="0"/>
      <bit name="Purge" position="1"/>
    </table>
    <table type="2D" name="Other Market Only" category="Idle" storagetype="uint8" endian="big" sizey="4"/>
  </rom>
</roms>
"#;

fn def() -> ResolvedRom {
    resolve(&parse_str(DEF).unwrap()).unwrap().remove(0)
}

/// «Заводской» образ: оба кода включены, холостой ход 700, бит CEL взведён.
fn stock_bytes() -> Vec<u8> {
    let mut b = vec![0u8; 0x50];
    b[0..8].copy_from_slice(b"TEST0001");
    b[0x10] = 1;
    b[0x11] = 1;
    for cell in b[0x20..0x28].chunks_mut(2) {
        cell.copy_from_slice(&1400u16.to_be_bytes());
    }
    b[0x30..0x34].copy_from_slice(&[10, 20, 30, 40]);
    b[0x40] = 0b0000_0001;
    b
}

fn stock() -> RomImage {
    RomImage::from_bytes(stock_bytes())
}

/// Заводской образ с правками `(адрес, байты)`.
fn edited(edits: &[(usize, &[u8])]) -> RomImage {
    let mut b = stock_bytes();
    for (at, bytes) in edits {
        b[*at..*at + bytes.len()].copy_from_slice(bytes);
    }
    RomImage::from_bytes(b)
}

/// Сравнение, в котором отличаться должна ровно одна таблица.
fn only_table(diff: RomDiff) -> TableDiff {
    let names: Vec<&str> = diff.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names.len(),
        1,
        "expected one differing table, got {names:?}"
    );
    diff.tables.into_iter().next().unwrap()
}

#[test]
fn switch_reports_state_names_of_base_and_current() {
    let t = only_table(compare(&edited(&[(0x10, &[0])]), &stock(), &def()));
    assert_eq!(t.name, "(P0420) CAT EFFICIENCY");
    assert_eq!(t.category.as_deref(), Some("DTC"));
    assert_eq!(
        t.change,
        TableChange::Switch {
            base: Some("on".into()),
            current: Some("off".into()),
        }
    );
}

#[test]
fn switch_bytes_matching_no_state_have_no_name() {
    let t = only_table(compare(&edited(&[(0x10, &[0x7F])]), &stock(), &def()));
    assert_eq!(
        t.change,
        TableChange::Switch {
            base: Some("on".into()),
            current: None,
        }
    );
}

#[test]
fn table_lists_only_changed_cells_in_real_units() {
    let current = edited(&[(0x22, &1450u16.to_be_bytes())]);
    let t = only_table(compare(&current, &stock(), &def()));
    assert_eq!(t.name, "Idle Speed");
    let TableChange::Cells(cells) = t.change else {
        panic!("expected a cell change, got {:?}", t.change);
    };
    assert_eq!(cells.total, 4);
    assert_eq!(cells.units.as_deref(), Some("RPM"));
    assert_eq!(
        cells.changed,
        [CellDiff {
            index: 1,
            base: 700.0,
            current: 725.0,
        }]
    );
    assert!(t.axes.is_empty());
}

#[test]
fn bitwise_switch_lists_only_flipped_bits() {
    let t = only_table(compare(
        &edited(&[(0x40, &[0b0000_0011])]),
        &stock(),
        &def(),
    ));
    assert_eq!(
        t.change,
        TableChange::Bits(vec![BitDiff {
            name: "Purge".into(),
            base: false,
            current: true,
        }])
    );
}

#[test]
fn changed_axis_is_reported_on_its_table() {
    let t = only_table(compare(&edited(&[(0x31, &[25])]), &stock(), &def()));
    assert_eq!(t.name, "Idle Speed");
    let TableChange::Cells(cells) = &t.change else {
        panic!("expected cells, got {:?}", t.change);
    };
    assert!(cells.changed.is_empty(), "only the axis changed");
    assert_eq!(t.axes.len(), 1);
    assert_eq!(t.axes[0].name, "Coolant");
    assert_eq!(
        t.axes[0].cells.changed,
        [CellDiff {
            index: 1,
            base: 20.0,
            current: 25.0,
        }]
    );
}

#[test]
fn bytes_outside_known_tables_are_grouped_into_ranges() {
    let current = edited(&[(0x10, &[0]), (0x48, &[0x25, 0x08, 0x23, 0x01])]);
    let diff = compare(&current, &stock(), &def());
    assert_eq!(
        diff.unmapped,
        [ByteRangeDiff {
            address: Address::new(0x48),
            base: vec![0; 4],
            current: vec![0x25, 0x08, 0x23, 0x01],
        }]
    );
    assert_eq!(
        diff.byte_count, 5,
        "one switch byte plus four unmapped ones"
    );
}

#[test]
fn shorter_base_compares_the_common_part_without_losing_bytes() {
    // Base обрывается посреди «Idle Speed»: таблицу прочитать нельзя, но её
    // изменённый байт не должен пропасть из списка.
    let base = RomImage::from_bytes(stock_bytes()[..0x24].to_vec());
    let current = edited(&[(0x10, &[0]), (0x21, &[0xFF])]);
    let diff = compare(&current, &base, &def());
    let names: Vec<&str> = diff.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["(P0420) CAT EFFICIENCY"]);
    assert_eq!(diff.unmapped.len(), 1);
    assert_eq!(diff.unmapped[0].address, Address::new(0x21));
}

#[test]
fn rom_with_another_internal_id_does_not_match_the_definition() {
    assert!(matches_definition(&stock(), &def()));
    assert!(!matches_definition(&edited(&[(0, b"OTHER002")]), &def()));
}

#[test]
fn definition_without_internal_id_cannot_reject_a_rom() {
    let mut def = def();
    def.romid.internal_id_string = None;
    assert!(matches_definition(&edited(&[(0, b"OTHER002")]), &def));
}

#[test]
fn real_forester_dump_against_stock() {
    // Дамп, сток и полный ecu_defs.xml лежат в .gitignore — без них пропускаем
    // (то же правило, что и в tests/checksum.rs).
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let def_path = root.join("defs/ecu_defs.xml");
    let dump = root.join("fixtures/forester-xt-2007-4E42504007.bin");
    let stock = root.join("fixtures/forester-xt-2007-A8DK100P-stock.bin");
    if !def_path.exists() || !dump.exists() || !stock.exists() {
        eprintln!("skipping real-ROM diff test: gitignored assets not present");
        return;
    }
    let roms = resolve(&parse_file(&def_path).unwrap()).unwrap();
    let def = roms.iter().find(|r| r.xml_id == "A8DK100P").unwrap();
    let dump = RomImage::open(&dump).unwrap();
    let stock = RomImage::open(&stock).unwrap();
    assert!(matches_definition(&dump, def) && matches_definition(&stock, def));

    let diff = compare(&dump, &stock, def);

    assert_eq!(diff.byte_count, 54);
    let in_category = |c: &str| {
        diff.tables
            .iter()
            .filter(|t| t.category.as_deref() == Some(c))
            .count()
    };
    assert_eq!(in_category("Diagnostic Trouble Codes"), 26);
    assert_eq!(in_category("Idle Control"), 3);
    assert_eq!(in_category("Miscellaneous - Thresholds"), 2);
    assert_eq!(in_category("Checksum Fix"), 1);
    assert_eq!(diff.tables.len(), 32, "and nothing else");
    assert_eq!(diff.unmapped.len(), 1);
    assert_eq!(diff.unmapped[0].address, Address::new(0xFFC4C));
    assert_eq!(diff.unmapped[0].current, [0x25, 0x08, 0x23, 0x01]);
}
