//! Statement-owned auxiliary data for scalar SQL function callbacks.

use std::any::Any;

struct Entry {
    instruction: usize,
    argument: usize,
    value: Box<dyn Any + Send + Sync>,
}

/// One `sqlite3_stmt` or trigger frame's `AuxData` list.
#[derive(Default)]
#[doc(hidden)]
pub struct FunctionAuxDataStore {
    entries: Vec<Entry>,
    /// `OP_Once` results of factored constant function calls, by instruction.
    once: Vec<(usize, Box<dyn Any + Send + Sync>)>,
}

impl FunctionAuxDataStore {
    pub fn for_call(&mut self, instruction: usize, constant_mask: u32) -> FunctionAuxData<'_> {
        FunctionAuxData {
            store: self,
            instruction,
            constant_mask,
            changed: false,
        }
    }

    pub fn clear(&mut self) {
        // The C list releases the newest entry first.
        while let Some(entry) = self.entries.pop() {
            drop(entry);
        }
        self.once.clear();
    }

    /// The value the factored call at `instruction` computed in this run, if any.
    pub fn once_value(&self, instruction: usize) -> Option<&(dyn Any + Send + Sync)> {
        self.once.iter().find(|(i, _)| *i == instruction).map(|(_, v)| v.as_ref())
    }

    /// Keeps the value of the factored call at `instruction` until the statement is reset.
    pub fn set_once_value(&mut self, instruction: usize, value: Box<dyn Any + Send + Sync>) {
        self.once.push((instruction, value));
    }
}

impl Drop for FunctionAuxDataStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Auxiliary data accessed through the current `sqlite3_context` (`sqlite3_get_auxdata`
/// and `sqlite3_set_auxdata`). Each value is owned until overwritten or discarded by SQLite's
/// call-site and statement lifecycle.
#[doc(hidden)]
pub struct FunctionAuxData<'stmt> {
    store: &'stmt mut FunctionAuxDataStore,
    instruction: usize,
    constant_mask: u32,
    changed: bool,
}

impl FunctionAuxData<'_> {
    pub fn get<T: Any>(&self, argument: usize) -> Option<&T> {
        self.store.entries.iter().rev()
            .find(|entry| entry.instruction == self.instruction && entry.argument == argument)?
            .value.downcast_ref()
    }

    pub fn set<T: Any + Send + Sync>(&mut self, argument: usize, value: T) {
        let value = Box::new(value);
        if let Some(entry) = self.store.entries.iter_mut().rev().find(|entry| {
            entry.instruction == self.instruction && entry.argument == argument
        }) {
            entry.value = value;
        } else {
            self.store.entries.push(Entry { instruction: self.instruction, argument, value });
        }
        self.changed = true;
    }
}

impl Drop for FunctionAuxData<'_> {
    fn drop(&mut self) {
        if self.changed {
            // vdbeaux.c sqlite3VdbeDeleteAuxData: retain only this instruction's constant
            // argument slots. Other call sites remain untouched.
            for index in (0..self.store.entries.len()).rev() {
                let entry = &self.store.entries[index];
                if entry.instruction == self.instruction
                    && (entry.argument >= u32::BITS as usize
                        || self.constant_mask & (1 << entry.argument) == 0)
                {
                    self.store.entries.remove(index);
                }
            }
        }
    }
}
