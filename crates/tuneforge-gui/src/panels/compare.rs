//! Compare-режим: общий список отличий открытого ROM от base-ROM.
//!
//! Что именно отличается, считает [`tuneforge_rom::diff`]; здесь — короткие
//! описания изменений и окно со списком.

use std::collections::BTreeMap;

use tuneforge_core::{bytes::hex_dump, Address};
use tuneforge_defs::ResolvedRom;
use tuneforge_rom::diff::{
    compare, matches_definition, ByteRangeDiff, CellsDiff, RomDiff, TableChange, TableDiff,
};
use tuneforge_rom::RomImage;

use super::editor::precision_from_format;

/// Столько участков вне таблиц показываем. Больше бывает, только если
/// сравнивают разные прошивки, и тогда сами байты уже ничего не скажут.
const MAX_UNMAPPED_ROWS: usize = 200;

/// Результат сравнения вместе с тем, из чего он посчитан: пересчитывается,
/// только когда меняются байты одного из образов или выбранное определение.
pub struct CachedDiff {
    diff: RomDiff,
    /// Почему списку нельзя верить полностью (не та прошивка, разный размер).
    warnings: Vec<String>,
    rom_id: String,
    current: Vec<u8>,
    base: Vec<u8>,
}

impl CachedDiff {
    pub fn new(current: &RomImage, base: &RomImage, def: &ResolvedRom) -> Self {
        let mut warnings = Vec::new();
        for (rom, name) in [(current, "The open ROM"), (base, "Base ROM")] {
            if !matches_definition(rom, def) {
                warnings.push(format!(
                    "{name} is not {}: its tables may be at other addresses, \
                     so this list can be wrong.",
                    def.xml_id
                ));
            }
        }
        if current.size() != base.size() {
            warnings.push(format!(
                "ROM sizes differ ({} and {} bytes): only the common part is compared.",
                base.size(),
                current.size()
            ));
        }
        Self {
            diff: compare(current, base, def),
            warnings,
            rom_id: def.xml_id.clone(),
            current: current.raw().to_vec(),
            base: base.raw().to_vec(),
        }
    }

    pub fn is_fresh(&self, current: &RomImage, base: &RomImage, def: &ResolvedRom) -> bool {
        self.rom_id == def.xml_id && self.current == current.raw() && self.base == base.raw()
    }

    /// Сколько строк в списке отличий.
    pub fn entry_count(&self) -> usize {
        self.diff.tables.len() + self.diff.unmapped.len()
    }

    /// Отличие таблицы `name`, если она отличается.
    pub fn table(&self, name: &str) -> Option<&TableDiff> {
        self.diff.tables.iter().find(|t| t.name == name)
    }
}

/// Что изменилось в таблице, одной строкой: `on → off`,
/// `4 of 16 cells, 700 → 725`.
pub fn describe(table: &TableDiff) -> String {
    let mut parts = Vec::new();
    match &table.change {
        TableChange::Switch {
            base: None,
            current: None,
        } => parts.push(bytes_differ(table)),
        TableChange::Switch { base, current } => {
            // `None` — байты не совпали ни с одним состоянием из определения.
            let name = |state: &Option<String>| state.clone().unwrap_or("custom".into());
            parts.push(format!("{} → {}", name(base), name(current)));
        }
        TableChange::Bits(bits) if bits.is_empty() => parts.push(bytes_differ(table)),
        TableChange::Bits(bits) => {
            let bits: Vec<String> = bits
                .iter()
                .map(|b| format!("{}: {} → {}", b.name, on_off(b.base), on_off(b.current)))
                .collect();
            parts.push(bits.join(", "));
        }
        TableChange::Cells(cells) => parts.extend(describe_cells(cells)),
    }
    for axis in &table.axes {
        if let Some(cells) = describe_cells(&axis.cells) {
            parts.push(format!("{} axis: {cells}", axis.name));
        }
    }
    parts.join("; ")
}

pub fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

/// Байты в hex; длинные (например, таблица контрольных сумм) обрезаются.
pub fn hex_preview(bytes: &[u8]) -> String {
    const SHOWN: usize = 16;
    if bytes.len() <= SHOWN {
        hex_dump(bytes)
    } else {
        format!("{} …", hex_dump(&bytes[..SHOWN]))
    }
}

fn bytes_differ(table: &TableDiff) -> String {
    match table.byte_count {
        1 => "1 byte differs".into(),
        n => format!("{n} bytes differ"),
    }
}

/// `None`, если ни одна ячейка не изменилась (отличается только ось).
fn describe_cells(cells: &CellsDiff) -> Option<String> {
    let first = cells.changed.first()?;
    let precision = visible_precision(cells);
    let number = |v: f64| format!("{v:.precision$}");
    let counted = format!("{} of {} cells", cells.changed.len(), cells.total);

    let values = |base: f64, current: f64| (number(base), number(current));
    let (base, current) = values(first.base, first.current);
    if cells
        .changed
        .iter()
        .all(|c| values(c.base, c.current) == (base.clone(), current.clone()))
    {
        return Some(if cells.total == 1 {
            format!("{base} → {current}")
        } else {
            format!("{counted}, {base} → {current}")
        });
    }

    let shifts: Vec<f64> = cells.changed.iter().map(|c| c.current - c.base).collect();
    if shifts.iter().any(|s| !s.is_finite()) {
        return Some(counted);
    }
    let min = shifts.iter().copied().fold(f64::INFINITY, f64::min);
    let max = shifts.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let (min, max) = (format!("{min:+.precision$}"), format!("{max:+.precision$}"));
    Some(if min == max {
        format!("{counted}, {min} each")
    } else {
        format!("{counted}, {min} to {max}")
    })
}

/// Знаков после запятой: сколько велит определение, но не меньше, чем нужно,
/// чтобы у каждой ячейки «было» и «стало» выглядели по-разному.
fn visible_precision(cells: &CellsDiff) -> usize {
    const MAX: usize = 6;
    let wanted = precision_from_format(cells.format.as_deref());
    (wanted..MAX)
        .find(|&p| {
            cells
                .changed
                .iter()
                .all(|c| format!("{:.p$}", c.base) != format!("{:.p$}", c.current))
        })
        .unwrap_or(wanted.max(MAX))
}

/// `0xFFC4C–0xFFC4F`.
fn address_range(range: &ByteRangeDiff) -> String {
    let last = range.address.raw() + range.base.len() as u32 - 1;
    if last == range.address.raw() {
        range.address.to_string()
    } else {
        format!("{}–{}", range.address, Address::new(last))
    }
}

/// `1 table`, `32 tables`.
fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// Окно с общим списком отличий. Клик по таблице выбирает её в редакторе.
pub fn differences_window(
    ctx: &egui::Context,
    open: &mut bool,
    cached: Option<&CachedDiff>,
    selected_table: &mut Option<String>,
) {
    // Открываем справа внизу: так список не закрывает ни строку состояния, ни
    // дерево таблиц, ни начало таблицы, открытой из него кликом.
    const SIZE: egui::Vec2 = egui::vec2(680.0, 380.0);
    const FRAME: egui::Vec2 = egui::vec2(24.0, 56.0);
    egui::Window::new("Differences from base ROM")
        .open(open)
        .default_pos(ctx.screen_rect().right_bottom() - SIZE - FRAME)
        .default_size(SIZE)
        .show(ctx, |ui| match cached {
            Some(cached) => differences_list(ui, cached, selected_table),
            None => {
                ui.label("Open a definition and pick the ROM ID to list the differences by table.");
            }
        });
}

fn differences_list(ui: &mut egui::Ui, cached: &CachedDiff, selected_table: &mut Option<String>) {
    for warning in &cached.warnings {
        ui.colored_label(egui::Color32::YELLOW, warning);
    }
    let diff = &cached.diff;
    if cached.entry_count() == 0 {
        ui.label("No differences.");
        return;
    }

    let mut heading = format!(
        "{}: {}",
        count(diff.byte_count, "differing byte"),
        count(diff.tables.len(), "table")
    );
    if !diff.unmapped.is_empty() {
        heading += &format!(", {} outside them", count(diff.unmapped.len(), "area"));
    }
    ui.heading(heading);
    ui.label(egui::RichText::new("base → open ROM. Click a table to open it.").weak());
    ui.separator();

    let mut by_category: BTreeMap<&str, Vec<&TableDiff>> = BTreeMap::new();
    for table in &diff.tables {
        let category = table.category.as_deref().unwrap_or("Uncategorized");
        by_category.entry(category).or_default().push(table);
    }
    egui::ScrollArea::both()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (category, tables) in by_category {
                section(ui, category, &tables.len().to_string(), |ui| {
                    for table in tables {
                        let selected = selected_table.as_deref() == Some(table.name.as_str());
                        if ui.selectable_label(selected, &table.name).clicked() {
                            *selected_table = Some(table.name.clone());
                        }
                        ui.label(describe(table));
                        if let TableChange::Cells(CellsDiff { units: Some(u), .. }) = &table.change
                        {
                            ui.label(egui::RichText::new(u).weak());
                        }
                        ui.end_row();
                    }
                });
            }
            if diff.unmapped.is_empty() {
                return;
            }
            let rows = match diff.unmapped.len() {
                n if n > MAX_UNMAPPED_ROWS => format!("{n}, first {MAX_UNMAPPED_ROWS} shown"),
                n => n.to_string(),
            };
            section(ui, "Outside known tables", &rows, |ui| {
                for range in diff.unmapped.iter().take(MAX_UNMAPPED_ROWS) {
                    ui.monospace(address_range(range));
                    ui.monospace(format!(
                        "{} → {}",
                        hex_preview(&range.base),
                        hex_preview(&range.current)
                    ));
                    ui.end_row();
                }
            });
        });
}

/// Сворачиваемая группа строк. Состояние привязано к названию, а не к счётчику,
/// чтобы правка ROM не разворачивала свёрнутое.
fn section(ui: &mut egui::Ui, title: &str, rows: &str, add_rows: impl FnOnce(&mut egui::Ui)) {
    egui::CollapsingHeader::new(format!("{title} ({rows})"))
        .id_salt(title)
        .default_open(true)
        .show(ui, |ui| {
            egui::Grid::new(title)
                .striped(true)
                .spacing([16.0, 4.0])
                .show(ui, add_rows);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuneforge_rom::diff::{AxisDiff, BitDiff, CellDiff, CellsDiff, TableChange};

    fn table(change: TableChange) -> TableDiff {
        TableDiff {
            name: "t".into(),
            category: None,
            byte_count: 8,
            change,
            axes: Vec::new(),
        }
    }

    /// `total` ячеек, из которых изменились перечисленные `(base, current)`.
    fn cells(total: usize, format: &str, changed: &[(f64, f64)]) -> CellsDiff {
        CellsDiff {
            changed: changed
                .iter()
                .enumerate()
                .map(|(index, &(base, current))| CellDiff {
                    index,
                    base,
                    current,
                })
                .collect(),
            total,
            units: None,
            format: Some(format.into()),
        }
    }

    fn switch(base: Option<&str>, current: Option<&str>) -> TableChange {
        TableChange::Switch {
            base: base.map(Into::into),
            current: current.map(Into::into),
        }
    }

    #[test]
    fn switch_is_described_by_its_states() {
        assert_eq!(
            describe(&table(switch(Some("on"), Some("off")))),
            "on → off"
        );
        assert_eq!(describe(&table(switch(Some("on"), None))), "on → custom");
    }

    #[test]
    fn switch_without_named_states_is_described_by_size() {
        // «Checksum Fix»: ни одно из состояний не совпадает с реальной суммой.
        assert_eq!(describe(&table(switch(None, None))), "8 bytes differ");
    }

    #[test]
    fn flipped_bits_are_listed_by_name() {
        let bit = |name: &str, current: bool| BitDiff {
            name: name.into(),
            base: !current,
            current,
        };
        let t = table(TableChange::Bits(vec![
            bit("CEL", false),
            bit("Purge", true),
        ]));
        assert_eq!(describe(&t), "CEL: on → off, Purge: off → on");
    }

    #[test]
    fn cells_with_one_common_change_show_both_values() {
        let c = cells(16, "#", &[(700.0, 725.0); 4]);
        assert_eq!(
            describe(&table(TableChange::Cells(c))),
            "4 of 16 cells, 700 → 725"
        );
    }

    #[test]
    fn cells_shifted_by_the_same_amount_show_the_shift() {
        let c = cells(4, "0.0", &[(195.8, 192.2), (203.0, 199.4)]);
        assert_eq!(
            describe(&table(TableChange::Cells(c))),
            "2 of 4 cells, -3.6 each"
        );
    }

    #[test]
    fn cells_changed_differently_show_the_range_of_shifts() {
        let c = cells(16, "0.0", &[(10.0, 7.0), (10.0, 12.5), (10.0, 11.0)]);
        assert_eq!(
            describe(&table(TableChange::Cells(c))),
            "3 of 16 cells, -3.0 to +2.5"
        );
    }

    #[test]
    fn single_value_table_shows_only_the_values() {
        let c = cells(1, "0", &[(6700.0, 7000.0)]);
        assert_eq!(describe(&table(TableChange::Cells(c))), "6700 → 7000");
    }

    #[test]
    fn change_smaller_than_the_display_format_stays_visible() {
        let c = cells(1, "0.0", &[(14.7, 14.72)]);
        assert_eq!(describe(&table(TableChange::Cells(c))), "14.70 → 14.72");
    }

    #[test]
    fn non_finite_values_do_not_produce_a_nonsense_range() {
        let c = cells(16, "0.0", &[(f64::INFINITY, 14.7), (14.7, 12.0)]);
        assert_eq!(describe(&table(TableChange::Cells(c))), "2 of 16 cells");
    }

    #[test]
    fn changed_axis_is_described_after_the_cells() {
        let axis = AxisDiff {
            name: "Coolant".into(),
            cells: cells(16, "0", &[(20.0, 25.0)]),
        };
        let mut t = table(TableChange::Cells(cells(16, "0", &[(700.0, 725.0)])));
        t.axes.push(axis.clone());
        assert_eq!(
            describe(&t),
            "1 of 16 cells, 700 → 725; Coolant axis: 1 of 16 cells, 20 → 25"
        );

        let mut axis_only = table(TableChange::Cells(cells(16, "0", &[])));
        axis_only.axes.push(axis);
        assert_eq!(describe(&axis_only), "Coolant axis: 1 of 16 cells, 20 → 25");
    }
}
