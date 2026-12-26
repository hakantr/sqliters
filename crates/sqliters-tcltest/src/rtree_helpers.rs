//! RTree geometry callbacks from SQLite's test fixture.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use sqliters_core::{
    Connection, RTreeGeometryCallback, RTreeGeometryState, RTreeQueryCallback, RTreeQueryInfo,
    RTreeWithin, rtree_geometry_argument, rtree_query_argument,
};
use sqliters_syntax::{TokenKind, is_empty_or_comment, scan_sql_parameters, split_first_statement, tokenize};
use sqliters_types::{
    ErrorCode, FunctionFlags, Result, SQLITE_MAX_VARIABLE_NUMBER, SqliteError, VTabHostContext,
    Value, parse_leading_f64,
};

use crate::expr::parse_tcl_float;
use crate::harness::{
    eval_global_in_active_interp, format_tcl_double, sqlite_err_text, tcl_sql_parameter_value,
    value_to_tcl_scalar, with_active_interp,
};
use crate::interp::{ScopedTclCommand, TclControl, TclInterp, TclResult};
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

fn register_query(
    conn: &Connection,
    name: &str,
    callback: impl Fn(&mut dyn VTabHostContext, &mut RTreeGeometryState, &mut RTreeQueryInfo<'_>) -> Result<()>
        + Send + Sync + 'static,
) -> Result<()> {
    let callback: Arc<RTreeQueryCallback> = Arc::new(callback);
    conn.register_scalar_function(name, -1, FunctionFlags::NONE, move |args| {
        Ok(rtree_query_argument(args, Arc::clone(&callback)))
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

fn circle_hits([xmin, xmax, ymin, ymax]: [f64; 4], cx: f64, cy: f64, radius: f64) -> usize {
    let mut n_inside = 0;
    for x in [xmin, xmax] {
        for y in [ymin, ymax] {
            let dx = x - cx;
            let dy = y - cy;
            if dx * dx + dy * dy < radius * radius {
                n_inside += 1;
            }
        }
    }
    if n_inside == 0 && ((xmin <= cx && xmax >= cx && ymin <= cy + radius && ymax >= cy - radius)
        || (xmin <= cx + radius && xmax >= cx - radius && ymin <= cy && ymax >= cy))
    {
        n_inside = 1;
    }
    n_inside
}

#[derive(Default)]
struct ScoredCircle {
    cx: f64,
    cy: f64,
    radius: f64,
    score_type: i32,
}

impl ScoredCircle {
    fn from_parameters(state: &RTreeGeometryState) -> Result<Self> {
        let circle = match state.parameters.as_slice() {
            &[cx, cy, radius, score_type] => Self { cx, cy, radius, score_type: score_type as i32 },
            [_] => {
                let mut circle = Self::default();
                let text = match &state.sql_parameters[0] {
                    Value::Text(s) => std::borrow::Cow::Borrowed(s.as_str()),
                    Value::Blob(bytes) => String::from_utf8_lossy(bytes),
                    _ => std::borrow::Cow::Borrowed(""),
                };
                for word in text.split('\0').next().unwrap_or_default().split(' ') {
                    let Some((field, value)) = word.split_once(':') else { continue; };
                    match field {
                        "x" => circle.cx = parse_leading_f64(value),
                        "y" => circle.cy = parse_leading_f64(value),
                        "r" => circle.radius = parse_leading_f64(value),
                        "e" => circle.score_type = parse_leading_f64(value) as i32,
                        _ => {}
                    }
                }
                circle
            }
            _ => return Err(logic_error()),
        };
        if circle.radius < 0.0 {
            return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
        }
        Ok(circle)
    }
}

fn qcircle(state: &mut RTreeGeometryState, query: &mut RTreeQueryInfo<'_>) -> Result<()> {
    let bounds: [f64; 4] = query.coordinates.try_into().map_err(|_| logic_error())?;
    if state.user_data.is_none() {
        state.user_data = Some(Box::new(ScoredCircle::from_parameters(state)?));
    }
    let circle = state.user_data.as_deref().and_then(|state| state.downcast_ref::<ScoredCircle>())
        .ok_or_else(logic_error)?;
    let mut n_inside = circle_hits(bounds, circle.cx, circle.cy, circle.radius);
    let level = f64::from(query.level);
    query.score = match circle.score_type {
        1 => level,
        2 => 100.0 - level,
        3 if query.level == 1 => {
            let [xmin, xmax, ymin, ymax] = bounds;
            let score = 1.0 - (xmax - xmin) * (ymax - ymin) / 40000.0;
            if score < 0.01 { 0.01 } else { score }
        }
        3 => 0.0,
        score_type => {
            if query.rowid & 1 != 0 {
                n_inside = 0;
            }
            if score_type == 4 { level } else { 100.0 - level }
        }
    };
    query.within = match n_inside {
        0 => RTreeWithin::Not,
        4 => RTreeWithin::Fully,
        _ => RTreeWithin::Partly,
    };
    Ok(())
}

fn breadthfirstsearch(state: &mut RTreeGeometryState, query: &mut RTreeQueryInfo<'_>) -> Result<()> {
    let &[bx0, bx1, by0, by1] = state.parameters.as_slice() else { return Err(logic_error()); };
    let &[x0, x1, y0, y1, ..] = query.coordinates else { return Err(logic_error()); };
    query.score = 100.0 - f64::from(query.level);
    query.within = if query.parent_within == RTreeWithin::Fully
        || (x0 >= bx0 && x1 <= bx1 && y0 >= by0 && y1 <= by1)
    {
        RTreeWithin::Fully
    } else if x1 >= bx0 && x0 <= bx1 && y1 >= by0 && y0 <= by1 {
        RTreeWithin::Partly
    } else {
        RTreeWithin::Not
    };
    Ok(())
}

pub(crate) fn register_circle(conn: &Connection) -> Result<()> {
    register(conn, "circle", |state, coords| {
        let &[cx, cy, radius] = state.parameters.as_slice() else { return Err(logic_error()); };
        let bounds = coords.try_into().map_err(|_| logic_error())?;
        if radius < 0.0 {
            return Err(logic_error());
        }
        Ok(circle_hits(bounds, cx, cy, radius) != 0)
    })?;
    register_query(conn, "Qcircle", |_, state, query| qcircle(state, query))?;
    register_query(conn, "breadthfirstsearch", |_, state, query| breadthfirstsearch(state, query))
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

/// The active RTree callback can read ordinary SQL through its borrowed connection context.
struct QueryConnection<'a> {
    name: &'a str,
    host: &'a mut dyn VTabHostContext,
}

impl ScopedTclCommand for QueryConnection<'_> {
    fn accepts(&self, name: &str) -> bool {
        name == self.name
    }

    fn invoke(
        &mut self,
        interp: &mut TclInterp<'_>,
        _name: &str,
        args: &[String],
        _bytearrays: &[bool],
    ) -> TclResult<String> {
        let wrong_args = || TclControl::Error(format!("wrong # args: should be \"{} one SQL\"", self.name));
        let [method, sql] = args else { return Err(wrong_args()); };
        if !matches!(method.as_str(), "one" | "onecolumn") {
            return Err(wrong_args());
        }
        let sql_error = |error| TclControl::Error(sqlite_err_text(&error));
        let (first_sql, tail) = split_first_statement(sql);
        if is_empty_or_comment(first_sql) || !is_empty_or_comment(tail) {
            return Err(wrong_args());
        }
        let tokens = tokenize(first_sql).map_err(sql_error)?;
        let first_kind = tokens
            .iter()
            .find(|t| !matches!(t.kind, TokenKind::Semi))
            .map(|t| t.kind);
        if !matches!(first_kind, Some(TokenKind::Select | TokenKind::Values | TokenKind::With)) {
            return Err(wrong_args());
        }
        self.host.validate_ordinary_sql(sql).map_err(sql_error)?;
        let (count, named) = scan_sql_parameters(first_sql).map_err(sql_error)?;
        if count > SQLITE_MAX_VARIABLE_NUMBER {
            return Err(TclControl::Error("variable number out of range".to_owned()));
        }
        let mut bindings = vec![Value::Null; count];
        for (name, index) in named {
            if let Some(value) = tcl_sql_parameter_value(interp, &name) {
                bindings[index - 1] = value;
            }
        }
        let query = first_sql.trim_end().trim_end_matches(';');
        let sql = format!("SELECT * FROM (\n{query}\n) LIMIT 1");
        let rows = self.host.query_sql(&sql, &bindings).map_err(sql_error)?;
        let value = rows.first().and_then(|row| row.first()).unwrap_or(&Value::Null);
        let value = value_to_tcl_scalar(value, "");
        interp.last_result_is_bytearray = value.bytearray;
        Ok(value.text)
    }
}

fn within_name(within: RTreeWithin) -> &'static str {
    match within {
        RTreeWithin::Not => "not",
        RTreeWithin::Partly => "partly",
        RTreeWithin::Fully => "fully",
    }
}

pub(crate) fn register_box_query(conn: &Connection, db_name: String, proc: &str) -> Result<()> {
    let db_name = db_name.strip_prefix("::").unwrap_or(&db_name).to_owned();
    let proc = parse_list(proc).map_err(|_| logic_error())?;
    register_query(conn, "qbox", move |host, state, query| {
        let queue = format_list(&query.queue_counts.iter().map(u32::to_string).collect::<Vec<_>>());
        let fields = format_list(&[
            "aParam".to_owned(), double_list(&state.parameters),
            "aCoord".to_owned(), double_list(query.coordinates),
            "anQueue".to_owned(), queue,
            "iLevel".to_owned(), query.level.to_string(),
            "mxLevel".to_owned(), query.max_level.to_string(),
            "iRowid".to_owned(), query.rowid.to_string(),
            "rParentScore".to_owned(), format_tcl_double(query.parent_score),
            "eParentWithin".to_owned(), within_name(query.parent_within).to_owned(),
        ]);
        let mut words = proc.clone();
        words.push(fields);
        let result = with_active_interp(|interp| {
            let frame = interp.frame_idx_internal();
            interp.set_frame_idx_internal(0);
            let mut connection = QueryConnection { name: &db_name, host };
            let result = interp.with_scoped_command(&mut connection, |interp| interp.dispatch_command(&words));
            interp.set_frame_idx_internal(frame);
            result
        }).ok_or_else(logic_error)?.map_err(|_| logic_error())?;
        let result = parse_list(&result).map_err(|_| logic_error())?;
        let [within, score] = result.as_slice() else { return Err(logic_error()); };
        query.score = parse_tcl_float(score.trim()).filter(|score| !score.is_nan()).ok_or_else(logic_error)?;
        // test_rtreedoc.c's box_query updates eParentWithin after the callback.
        query.parent_within = [RTreeWithin::Not, RTreeWithin::Partly, RTreeWithin::Fully]
            .into_iter()
            .find(|value| !within.is_empty() && within_name(*value).starts_with(within.as_str()))
            .ok_or_else(logic_error)?;
        Ok(())
    })
}
