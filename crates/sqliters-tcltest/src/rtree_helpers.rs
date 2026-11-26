//! RTree geometry callbacks from SQLite's test fixture.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use sqliters_core::{Connection, RTreeGeometryCallback, RTreeGeometryState, rtree_geometry_argument};
use sqliters_types::{ErrorCode, FunctionFlags, Result, SqliteError};

use crate::harness::{eval_global_in_active_interp, format_tcl_double};
use crate::list::{format_list, parse_list};

fn logic_error() -> SqliteError {
    SqliteError::new(ErrorCode::Error, "SQL logic error")
}

fn register(
    conn: &Connection,
    name: &str,
    callback: impl Fn(&mut RTreeGeometryState, &[f64]) -> Result<bool> + Send + Sync + 'static,
) -> Result<()> {
    let callback: Arc<RTreeGeometryCallback> = Arc::new(callback);
    conn.register_scalar_function(name, -1, FunctionFlags::NONE, move |args| {
        Ok(rtree_geometry_argument(args, Arc::clone(&callback)))
    })
}

pub(crate) fn register_cube(conn: &Connection) -> Result<()> {
    register(conn, "cube", |state, coords| {
        let [x, y, z, width, height, depth] = state.parameters.as_slice() else {
            return Err(logic_error());
        };
        let [xmin, xmax, ymin, ymax, zmin, zmax] = coords else {
            return Err(logic_error());
        };
        if *width <= 0.0 || *height <= 0.0 || *depth <= 0.0 {
            return Err(logic_error());
        }
        Ok(*xmin <= x + width && xmax >= x
            && *ymin <= y + height && ymax >= y
            && *zmin <= z + depth && zmax >= z)
    })
}

pub(crate) fn register_circle(conn: &Connection) -> Result<()> {
    register(conn, "circle", |state, coords| {
        let [cx, cy, radius] = state.parameters.as_slice() else {
            return Err(logic_error());
        };
        let &[xmin, xmax, ymin, ymax] = coords else {
            return Err(logic_error());
        };
        if *radius < 0.0 {
            return Err(logic_error());
        }
        for x in [xmin, xmax] {
            for y in [ymin, ymax] {
                let dx = x - cx;
                let dy = y - cy;
                if dx * dx + dy * dy < radius * radius {
                    return Ok(true);
                }
            }
        }
        Ok((xmin <= *cx && xmax >= *cx && ymin <= cy + radius && ymax >= cy - radius)
            || (xmin <= cx + radius && xmax >= cx - radius && ymin <= *cy && ymax >= *cy))
    })
}

fn next_callback_id() -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    format!("0x{:x}", NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

fn double_list(values: &[f64]) -> String {
    format_list(&values.iter().copied().map(format_tcl_double).collect::<Vec<_>>())
}

struct TclBoxState {
    id: String,
    parameter_count: usize,
    finalizer: Option<String>,
}

impl Drop for TclBoxState {
    fn drop(&mut self) {
        if let Some(script) = self.finalizer.as_deref() {
            let _ = eval_global_in_active_interp(script);
        }
    }
}

pub(crate) fn register_box(conn: &Connection, proc: &str) -> Result<String> {
    let proc = parse_list(proc).map_err(|_| logic_error())?;
    let context_id = next_callback_id();
    let callback_context_id = context_id.clone();
    register(conn, "box", move |scan, coords| {
        let cached = scan.user_data.get_or_insert_with(|| Box::new(TclBoxState {
            id: next_callback_id(),
            parameter_count: scan.parameters.len(),
            finalizer: None,
        }));
        let state = cached.downcast_mut::<TclBoxState>().ok_or_else(logic_error)?;
        let matching_dimensions = state.parameter_count == coords.len();
        let mut words = proc.clone();
        words.extend([
            "box".to_owned(),
            callback_context_id.clone(),
            double_list(&scan.parameters[..state.parameter_count]),
            double_list(coords),
            state.id.clone(),
        ]);
        let (result, _) = eval_global_in_active_interp(&format_list(&words)).ok_or_else(logic_error)?;
        let result = result.map_err(|_| logic_error())?;
        let words = parse_list(&result).map_err(|_| logic_error())?;
        match words.first().map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("zero") => {
                if let Some(first) = scan.parameters.first_mut() {
                    *first = 0.0;
                    state.parameter_count = 1;
                }
            }
            Some("user") => {
                if state.finalizer.is_some() {
                    return Err(logic_error());
                }
                state.finalizer = Some(format_list(&words[1..]));
            }
            Some("user_is_zero") if state.finalizer.is_some() => return Err(logic_error()),
            _ => {}
        }
        if !matching_dimensions {
            return Err(logic_error());
        }
        Ok(coords.chunks_exact(2).zip(scan.parameters.chunks_exact(2)).all(|(bounds, query)| {
            !(bounds[0] > query[1] || bounds[1] < query[0])
        }))
    })?;
    Ok(context_id)
}
