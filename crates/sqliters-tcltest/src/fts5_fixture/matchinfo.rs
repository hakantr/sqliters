//! SQLite's FTS5 test-fixture `matchinfo()` auxiliary function.

use std::sync::atomic::{AtomicU8, Ordering};

use sqliters_core::Fts5TestAuxContext;
use sqliters_types::{ErrorCode, Result, SQLITE_MAX_LENGTH, SqliteError, Value};

#[derive(Default)]
pub(crate) struct MatchinfoAllocationFault(AtomicU8);

impl MatchinfoAllocationFault {
    const IDLE: u8 = 0;
    const ARMED: u8 = 1;
    const HIT: u8 = 2;

    pub(crate) fn configure(&self, armed: bool) -> bool {
        let next = if armed { Self::ARMED } else { Self::IDLE };
        self.0.swap(next, Ordering::Relaxed) == Self::HIT
    }

    fn reserve_values(&self, count: usize) -> Result<Vec<u32>> {
        let no_mem = || SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str());
        if count != 0
            && self
                .0
                .compare_exchange(Self::ARMED, Self::HIT, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            return Err(no_mem());
        }
        let mut values = Vec::new();
        values.try_reserve_exact(count).map_err(|_| no_mem())?;
        Ok(values)
    }
}

#[derive(Clone)]
struct Matchinfo {
    format: String,
    sections: Vec<(u8, usize)>,
    values: Vec<u32>,
    columns: usize,
    phrases: usize,
}

impl Matchinfo {
    fn new(
        context: &mut Fts5TestAuxContext<'_>,
        format: String,
        allocation: &MatchinfoAllocationFault,
    ) -> Result<Self> {
        let columns = context.column_count() as usize;
        let phrases = context.phrase_count() as usize;
        let mut sections = Vec::new();
        let mut total = 0usize;
        for flag in format.bytes() {
            let length = match flag {
                b'p' | b'c' | b'n' => 1,
                b'a' | b'l' | b's' => columns,
                b'x' => columns.saturating_mul(phrases).saturating_mul(3),
                b'y' => columns.saturating_mul(phrases),
                b'b' => columns.div_ceil(32).saturating_mul(phrases),
                _ => {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("unrecognized matchinfo flag: {}", char::from(flag)),
                    ));
                }
            };
            total = total
                .checked_add(length)
                .filter(|count| *count <= SQLITE_MAX_LENGTH / 4)
                .ok_or_else(|| SqliteError::new(ErrorCode::TooBig, ErrorCode::TooBig.as_str()))?;
            sections.push((flag, length));
        }
        let mut values = allocation.reserve_values(total)?;
        values.resize(total, 0);
        let mut remaining = values.as_mut_slice();
        for &(flag, length) in &sections {
            let (out, tail) = remaining.split_at_mut(length);
            remaining = tail;
            match flag {
                b'p' => out[0] = phrases as u32,
                b'c' => out[0] = columns as u32,
                b'n' => out[0] = context.row_count()? as u32,
                b'a' => {
                    let rows = i128::from(context.row_count()?);
                    if rows != 0 {
                        for (column, result) in out.iter_mut().enumerate() {
                            let tokens = i128::from(context.column_total_size(column as i32)?);
                            *result = ((2 * tokens + rows) / (2 * rows)) as u32;
                        }
                    }
                }
                b'x' => {
                    for (phrase, counts) in out.chunks_exact_mut((columns * 3).max(1)).enumerate() {
                        context.query_phrase(phrase as i32, |matched| {
                            let mut previous = None;
                            for (column, _) in matched.phrase_positions(0)? {
                                let column = column_index(column, columns)?;
                                let count = &mut counts[column * 3..][..3];
                                count[1] = count[1].wrapping_add(1);
                                if previous != Some(column) {
                                    count[2] = count[2].wrapping_add(1);
                                    previous = Some(column);
                                }
                            }
                            Ok(true)
                        })?;
                    }
                }
                _ => {}
            }
        }
        Ok(Self {
            format,
            sections,
            values,
            columns,
            phrases,
        })
    }

    fn update_row(&mut self, context: &mut Fts5TestAuxContext<'_>) -> Result<()> {
        let mut remaining = self.values.as_mut_slice();
        for &(flag, length) in &self.sections {
            let (out, tail) = remaining.split_at_mut(length);
            remaining = tail;
            match flag {
                b'b' => {
                    let stride = self.columns.div_ceil(32);
                    out.fill(0);
                    for phrase in 0..self.phrases {
                        for column in context.phrase_columns(phrase as i32)? {
                            let column = column_index(column, self.columns)?;
                            out[phrase * stride + column / 32] |= 1 << (column % 32);
                        }
                    }
                }
                b'x' | b'y' => {
                    let stride = if flag == b'x' { 3 } else { 1 };
                    for local in out.iter_mut().step_by(stride) {
                        *local = 0;
                    }
                    for phrase in 0..self.phrases {
                        for (column, _) in context.phrase_positions(phrase as i32)? {
                            let column = column_index(column, self.columns)?;
                            let local = &mut out[(phrase * self.columns + column) * stride];
                            *local = local.wrapping_add(1);
                        }
                    }
                }
                b'l' => {
                    for (column, result) in out.iter_mut().enumerate() {
                        *result = context.column_size(column as i32)? as u32;
                    }
                }
                b's' => longest_sequences(context, out)?,
                _ => {}
            }
        }
        Ok(())
    }
}

fn column_index(column: i32, columns: usize) -> Result<usize> {
    usize::try_from(column)
        .ok()
        .filter(|&column| column < columns)
        .ok_or_else(|| SqliteError::new(ErrorCode::Corrupt, ErrorCode::Corrupt.as_str()))
}

fn longest_sequences(context: &mut Fts5TestAuxContext<'_>, output: &mut [u32]) -> Result<()> {
    output.fill(0);
    let instances = (0..context.instance_count()?)
        .map(|index| context.instance(index))
        .collect::<Result<Vec<_>>>()?;
    for (index, &(phrase, column, offset)) in instances.iter().enumerate() {
        let mut next_phrase = phrase + 1;
        let mut next_offset = i64::from(offset) + i64::from(context.phrase_size(0));
        let mut length = 1;
        for &(following, candidate_column, candidate_offset) in &instances[index + 1..] {
            let candidate_offset = i64::from(candidate_offset);
            if candidate_column != column || candidate_offset > next_offset {
                break;
            }
            if following == next_phrase && candidate_offset == next_offset {
                length += 1;
                next_phrase = following + 1;
                next_offset = candidate_offset + i64::from(context.phrase_size(following));
            }
        }
        let index = column_index(column, output.len())?;
        output[index] = output[index].max(length);
    }
    Ok(())
}

pub(crate) fn evaluate(
    context: &mut Fts5TestAuxContext<'_>,
    args: &[Value],
    allocation: &MatchinfoAllocationFault,
) -> Result<Value> {
    let format = args
        .first()
        .map_or_else(|| "pcx".to_owned(), Value::to_text_lossy);
    let format = format.split('\0').next().unwrap_or_default();
    let mut data = match context.auxdata::<Matchinfo>(true) {
        Some(previous) if previous.format.eq_ignore_ascii_case(format) => previous,
        _ => Matchinfo::new(context, format.to_owned(), allocation)?,
    };
    let result = data.update_row(context).map(|()| {
        Value::Blob(
            data.values
                .iter()
                .flat_map(|value| value.to_ne_bytes())
                .collect(),
        )
    });
    context.set_auxdata(Box::new(data));
    result
}
