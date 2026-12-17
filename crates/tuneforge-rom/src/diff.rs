//! Сравнение двух ROM-образов по одному определению.
//!
//! Отвечает на вопрос «чем эта прошивка отличается от той»: какие таблицы
//! (включая `Switch`-флаги кодов ошибок) и оси изменились и какие байты
//! отличаются **вне** всех известных таблиц. Вместе они покрывают каждый
//! отличающийся байт, поэтому при одинаковом размере образов пустой результат
//! значит «прошивки совпадают».

use tuneforge_core::Address;
use tuneforge_defs::{ResolvedRom, ResolvedTable, TableKind};

use crate::image::RomImage;

/// Отличия открытого ROM (`current`) от эталона (`base`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RomDiff {
    /// Сколько байт отличается. Каждый байт считается один раз, даже если
    /// входит в несколько таблиц.
    pub byte_count: usize,
    /// Отличающиеся таблицы в порядке определения.
    pub tables: Vec<TableDiff>,
    /// Непрерывные отличающиеся участки, не входящие ни в одну таблицу.
    pub unmapped: Vec<ByteRangeDiff>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableDiff {
    pub name: String,
    pub category: Option<String>,
    /// Сколько байт отличается в данных самой таблицы (без осей).
    pub byte_count: usize,
    pub change: TableChange,
    /// Изменившиеся оси таблицы.
    pub axes: Vec<AxisDiff>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableChange {
    /// `Switch`: имена состояний. `None` — байты не совпали ни с одним `<state>`.
    Switch {
        base: Option<String>,
        current: Option<String>,
    },
    /// `BitwiseSwitch`: только переключённые биты.
    Bits(Vec<BitDiff>),
    /// Обычная таблица.
    Cells(CellsDiff),
}

/// Изменения в ячейках таблицы или оси, в реальных единицах.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CellsDiff {
    pub changed: Vec<CellDiff>,
    /// Сколько ячеек всего.
    pub total: usize,
    pub units: Option<String>,
    /// Формат чисел из определения (`"0.00"`), как у первой шкалы таблицы.
    pub format: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellDiff {
    pub index: usize,
    pub base: f64,
    pub current: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitDiff {
    pub name: String,
    pub base: bool,
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AxisDiff {
    pub name: String,
    pub cells: CellsDiff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteRangeDiff {
    pub address: Address,
    pub base: Vec<u8>,
    pub current: Vec<u8>,
}

/// Сравнить `current` с `base`. При разных размерах сравнивается общая часть.
#[must_use]
pub fn compare(current: &RomImage, base: &RomImage, def: &ResolvedRom) -> RomDiff {
    let mut comparison = Comparison::new(current, base);
    let tables = def
        .tables
        .iter()
        .filter_map(|t| comparison.table(t))
        .collect();
    RomDiff {
        byte_count: comparison.changed.len(),
        tables,
        unmapped: comparison.unmapped(),
    }
}

/// Та ли это прошивка, для которой написано определение (по внутреннему ID).
/// `true`, если определение внутренний ID не задаёт: проверить нечем.
#[must_use]
pub fn matches_definition(rom: &RomImage, def: &ResolvedRom) -> bool {
    let address = def.romid.internal_id_address.as_deref();
    let (Some(address), Some(id)) = (
        address.and_then(|a| a.parse::<Address>().ok()),
        def.romid.internal_id_string.as_deref().map(str::trim),
    ) else {
        return true;
    };
    rom.read(address, id.len())
        .is_ok_and(|bytes| bytes == id.as_bytes())
}

struct Comparison<'a> {
    current: &'a RomImage,
    base: &'a RomImage,
    /// Адреса отличающихся байт общей части, по возрастанию.
    changed: Vec<usize>,
    /// `claimed[i]`: байт `changed[i]` входит хотя бы в одну таблицу или ось.
    claimed: Vec<bool>,
}

impl<'a> Comparison<'a> {
    fn new(current: &'a RomImage, base: &'a RomImage) -> Self {
        // Сравниваемые прошивки обычно почти одинаковы, поэтому сначала идём
        // кусками (`==` на срезах — это memcmp) и только внутри разошедшихся
        // ищем отдельные байты.
        const CHUNK: usize = 256;
        let chunks = current.raw().chunks(CHUNK).zip(base.raw().chunks(CHUNK));
        let mut changed = Vec::new();
        for (n, (cur, old)) in chunks.enumerate() {
            if cur != old {
                let bytes = cur.iter().zip(old).enumerate();
                changed.extend(
                    bytes
                        .filter(|(_, (c, o))| c != o)
                        .map(|(i, _)| n * CHUNK + i),
                );
            }
        }
        let claimed = vec![false; changed.len()];
        Self {
            current,
            base,
            changed,
            claimed,
        }
    }

    /// Байты `[at, at + len)` из base и current. `None`, если участок не
    /// помещается хотя бы в один из образов.
    fn read(&self, at: Address, len: usize) -> Option<(&'a [u8], &'a [u8])> {
        let base = self.base.read(at, len).ok()?;
        let current = self.current.read(at, len).ok()?;
        Some((base, current))
    }

    /// Сколько отличающихся байт лежит в `[at, at + len)`. Помечает их как
    /// объяснённые таблицей, чтобы они не попали в `unmapped`.
    fn claim(&mut self, at: Address, len: usize) -> Option<usize> {
        self.read(at, len)?;
        let start = at.raw() as usize;
        let from = self.changed.partition_point(|&o| o < start);
        let to = self.changed.partition_point(|&o| o < start + len);
        self.claimed[from..to].fill(true);
        Some(to - from)
    }

    fn table(&mut self, table: &ResolvedTable) -> Option<TableDiff> {
        let at = table.storage_address?;
        let len = data_len(table)?;
        let byte_count = self.claim(at, len)?;
        let axes: Vec<AxisDiff> = table
            .axes
            .iter()
            .filter_map(|axis| self.axis(table, axis))
            .collect();
        if byte_count == 0 && axes.is_empty() {
            return None;
        }
        let (base, current) = self.read(at, len)?;
        let change = match table.kind {
            Some(TableKind::Switch) => TableChange::Switch {
                base: state_name(table, base).map(Into::into),
                current: state_name(table, current).map(Into::into),
            },
            Some(TableKind::BitwiseSwitch) => {
                TableChange::Bits(flipped_bits(table, base[0], current[0]))
            }
            _ => TableChange::Cells(self.cells(table, cell_count(table)?)?),
        };
        Some(TableDiff {
            name: table.name.clone(),
            category: table.category.clone(),
            byte_count,
            change,
            axes,
        })
    }

    fn axis(&mut self, table: &ResolvedTable, axis: &ResolvedTable) -> Option<AxisDiff> {
        let count = match axis.kind? {
            TableKind::XAxis => table.size_x?,
            TableKind::YAxis => table.size_y?,
            _ => return None,
        } as usize;
        if self.claim(axis.storage_address?, cells_len(axis, count)?)? == 0 {
            return None;
        }
        Some(AxisDiff {
            name: axis.name.clone(),
            cells: self.cells(axis, count)?,
        })
    }

    fn cells(&self, table: &ResolvedTable, total: usize) -> Option<CellsDiff> {
        let base = self.base.read_cells(table, total).ok()?;
        let current = self.current.read_cells(table, total).ok()?;
        let scaling = table.scalings.first();
        let compiled = scaling.and_then(|s| s.compile().ok());
        let real = |v: f64| compiled.as_ref().map_or(v, |c| c.to_real(v));
        // Сравниваем сырые значения по битам: так не теряются NaN.
        let changed = base
            .into_iter()
            .zip(current)
            .enumerate()
            .filter(|(_, (b, c))| b.to_bits() != c.to_bits())
            .map(|(index, (b, c))| CellDiff {
                index,
                base: real(b),
                current: real(c),
            })
            .collect();
        Some(CellsDiff {
            changed,
            total,
            units: scaling.and_then(|s| s.units.clone()),
            format: scaling.and_then(|s| s.format.clone()),
        })
    }

    fn unmapped(&self) -> Vec<ByteRangeDiff> {
        let (base, current) = (self.base.raw(), self.current.raw());
        let mut ranges: Vec<ByteRangeDiff> = Vec::new();
        let mut end = None;
        for (&at, _) in self
            .changed
            .iter()
            .zip(&self.claimed)
            .filter(|(_, &claimed)| !claimed)
        {
            match ranges.last_mut() {
                Some(range) if end == Some(at) => {
                    range.base.push(base[at]);
                    range.current.push(current[at]);
                }
                _ => ranges.push(ByteRangeDiff {
                    address: Address::new(at as u32),
                    base: vec![base[at]],
                    current: vec![current[at]],
                }),
            }
            end = Some(at + 1);
        }
        ranges
    }
}

/// Сколько байт занимают данные таблицы. `None`, если их не прочитать: тогда
/// отличия внутри неё остаются в `unmapped` и не теряются.
fn data_len(table: &ResolvedTable) -> Option<usize> {
    match table.kind {
        // У `Switch` нет storagetype: длину данных задают состояния.
        Some(TableKind::Switch) => table
            .states
            .iter()
            .find_map(|s| s.data_bytes().ok().filter(|d| !d.is_empty()))
            .map(|d| d.len()),
        Some(TableKind::BitwiseSwitch) => Some(1),
        _ => cells_len(table, cell_count(table)?),
    }
}

fn cells_len(table: &ResolvedTable, count: usize) -> Option<usize> {
    table.endian?;
    table.storage_type?.byte_size().checked_mul(count)
}

/// Число ячеек в данных таблицы — как их показывает редактор.
fn cell_count(table: &ResolvedTable) -> Option<usize> {
    let (x, y) = (table.size_x, table.size_y);
    let count = match table.kind {
        Some(TableKind::ThreeD) => x?.checked_mul(y?)?,
        Some(TableKind::StaticXAxis | TableKind::StaticYAxis) => return None,
        _ => x.or(y).unwrap_or(1),
    };
    Some(count as usize)
}

/// Имя состояния `Switch`-таблицы, которому соответствуют `bytes`.
#[must_use]
pub fn state_name<'t>(table: &'t ResolvedTable, bytes: &[u8]) -> Option<&'t str> {
    table
        .states
        .iter()
        .find(|s| s.data_bytes().is_ok_and(|d| d == bytes))
        .map(|s| s.name.as_str())
}

fn flipped_bits(table: &ResolvedTable, base: u8, current: u8) -> Vec<BitDiff> {
    table
        .bits
        .iter()
        .filter_map(|bit| {
            let mask = 1u8.checked_shl(u32::from(bit.bit_position().ok()?))?;
            let (base, current) = (base & mask != 0, current & mask != 0);
            (base != current).then(|| BitDiff {
                name: bit.name.clone(),
                base,
                current,
            })
        })
        .collect()
}
