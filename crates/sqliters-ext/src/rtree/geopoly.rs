//! The `geopoly` module and the `geopoly_*` SQL functions (`SQLITE_ENABLE_GEOPOLY`).
//!
//! A port of `sqlite/ext/rtree/geopoly.c`, which C `#include`s onto the end of `rtree.c`: a
//! geopoly table is an R-Tree whose cells are the bounding boxes of polygons, so it shares the
//! tree code of [`super`] (`Rtree`, `RtreeCell`, the search queue) and replaces only
//! `xFilter`, `xBestIndex`, `xColumn`, `xUpdate` and `xFindFunction`.

use super::*;

/// `SQLITE_INDEX_CONSTRAINT_FUNCTION`
const SQLITE_INDEX_CONSTRAINT_FUNCTION: u8 = 150;
const SQLITE_ERROR: i32 = 1;
const SQLITE_NOMEM: i32 = 7;

/// The text form `sqlite3_str_appendf` gives a `double` for the format `fmt` (`%g`, `%!0.17g`):
/// the caller supplies the printf of the core.
pub type Printf<'a> = &'a dyn Fn(&[u8], f64) -> Vec<u8>;

// ---------------------------------------------------------------------------------------------
// Polygons
// ---------------------------------------------------------------------------------------------

/// `struct GeoPoly`: the vertexes, `a[2*i]` = X (`GeoX`) and `a[2*i+1]` = Y (`GeoY`). The
/// on-disk header (little-endian, `hdr[0]==1`) is rebuilt by [`GeoPoly::blob`].
#[derive(Debug, Clone)]
pub struct GeoPoly {
    a: Vec<f32>,
}

impl GeoPoly {
    /// `nVertex`
    #[inline]
    fn n(&self) -> usize {
        self.a.len() / 2
    }

    /// `GeoX(p,i)`
    #[inline]
    fn x(&self, i: usize) -> f32 {
        self.a[i * 2]
    }

    /// `GeoY(p,i)`
    #[inline]
    fn y(&self, i: usize) -> f32 {
        self.a[i * 2 + 1]
    }

    /// `sqlite3_result_blob(context, p->hdr, 4+8*p->nVertex, ..)`: `hdr` (the host byte order
    /// marker 1, then `nVertex` as three big-endian bytes) followed by the coordinates in host
    /// (little-endian) byte order.
    fn blob(&self) -> Vec<u8> {
        let n = self.n();
        let mut out = Vec::with_capacity(4 + 8 * n);
        out.push(1);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
        for v in &self.a {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }
}

/// The argument of `geopolyFuncParam`: `sqlite3_value_type()` and the bytes of a BLOB or TEXT.
#[derive(Clone, Copy)]
pub enum Param<'a> {
    Other,
    Blob(&'a [u8]),
    Text(&'a [u8]),
}

impl<'a> Param<'a> {
    pub fn of_value(v: &'a Value) -> Self {
        match v {
            Value::Blob(b) => Param::Blob(b),
            Value::Text(s) => Param::Text(s.as_bytes()),
            Value::RawText(b) => Param::Text(b),
            _ => Param::Other,
        }
    }

    pub fn of_runtime(v: &'a RuntimeValue) -> Self {
        match &v.value {
            Value::Text(s) => Param::Text(v.raw_utf8_text().unwrap_or(s.as_bytes())),
            other => Self::of_value(other),
        }
    }
}

/// `GeoParse`: the state of a parse of a GeoJSON input. `z` is the NUL-terminated text.
struct GeoParse<'a> {
    z: &'a [u8],
    pos: usize,
    n_vertex: usize,
    n_alloc: usize,
    a: Vec<f32>,
}

/// `fast_isspace`: geopolyIsSpace[] is 1 for tab, newline, carriage return and space.
#[inline]
fn fast_isspace(c: u8) -> bool {
    matches!(c, 9 | 10 | 13 | 32)
}

impl GeoParse<'_> {
    /// `p->z[i]` (0 at and after the end of the string)
    #[inline]
    fn at(&self, i: usize) -> u8 {
        self.z.get(i).copied().unwrap_or(0)
    }

    /// `p->z[i-1]`
    #[inline]
    fn before(&self, i: usize) -> u8 {
        i.checked_sub(1).map_or(0, |j| self.at(j))
    }

    /// `geopolySkipSpace`: skip whitespace; return the next non-whitespace character.
    fn skip_space(&mut self) -> u8 {
        while fast_isspace(self.at(self.pos)) {
            self.pos += 1;
        }
        self.at(self.pos)
    }

    /// `geopolyParseNumber`: parse out a number; `store` is the index of `a[]` that receives
    /// it (`pVal`). Returns non-zero on success (-1 for the second `e` of a number) and zero if
    /// the next token is not a number.
    fn parse_number(&mut self, store: Option<usize>) -> i32 {
        let mut c = self.skip_space();
        let base = self.pos;
        let mut j = 0usize;
        let mut seen_dp = false;
        let mut seen_e = false;
        if c == b'-' {
            j = 1;
            c = self.at(base + j);
        }
        // geopoly.c:173 (trunk ae381e0): reject coordinates with no leading digit or decimal point.
        if !c.is_ascii_digit() && c != b'.' {
            return 0;
        }
        if c == b'0' && self.at(base + j + 1).is_ascii_digit() {
            return 0;
        }
        loop {
            c = self.at(base + j);
            if c.is_ascii_digit() {
                j += 1;
                continue;
            }
            if c == b'.' {
                if self.before(base + j) == b'-' {
                    return 0;
                }
                if seen_dp {
                    return 0;
                }
                seen_dp = true;
                j += 1;
                continue;
            }
            if c == b'e' || c == b'E' {
                if self.before(base + j) < b'0' {
                    return 0;
                }
                if seen_e {
                    return -1;
                }
                seen_dp = true;
                seen_e = true;
                c = self.at(base + j + 1);
                if c == b'+' || c == b'-' {
                    j += 1;
                    c = self.at(base + j + 1);
                }
                if !c.is_ascii_digit() {
                    return 0;
                }
                j += 1;
                continue;
            }
            break;
        }
        if self.before(base + j) < b'0' {
            return 0;
        }
        if let Some(idx) = store {
            // SQLITE_AMALGAMATION: sqlite3AtoF() then (GeoCoord)
            let (r, _) = sqliters_types::sqlite_atof(&self.z[base.min(self.z.len())..]);
            self.a[idx] = r as f32;
        }
        self.pos += j;
        1
    }
}

/// `geopolyParseJson`: a well-formed JSON array of coordinates with at least four coordinates
/// (the last one repeating the first), each a two-value array, as a polygon; `Err(rc)` otherwise.
fn parse_json(z: &[u8]) -> std::result::Result<GeoPoly, i32> {
    let z = &z[..z.iter().position(|&c| c == 0).unwrap_or(z.len())];
    let mut s = GeoParse { z, pos: 0, n_vertex: 0, n_alloc: 0, a: Vec::new() };
    if s.skip_space() != b'[' {
        return Err(SQLITE_ERROR);
    }
    s.pos += 1;
    while s.skip_space() == b'[' {
        let mut ii = 0usize;
        s.pos += 1;
        if s.n_vertex >= s.n_alloc {
            let new_alloc = s.n_alloc * 2 + 16;
            let bytes = new_alloc
                .checked_mul(2 * std::mem::size_of::<f32>())
                .ok_or(SQLITE_NOMEM)?;
            let _guard = sqliters_types::membudget::charge(bytes, sqliters_types::membudget::Kind::Heap)
                .map_err(|_| SQLITE_NOMEM)?;
            let target_len = new_alloc * 2;
            s.a.try_reserve(target_len.saturating_sub(s.a.len()))
                .map_err(|_| SQLITE_NOMEM)?;
            s.n_alloc = new_alloc;
            s.a.resize(target_len, 0.0);
        }
        loop {
            let store = if ii <= 1 { Some(s.n_vertex * 2 + ii) } else { None };
            if s.parse_number(store) == 0 {
                break;
            }
            ii += 1;
            if ii == 2 {
                s.n_vertex += 1;
            }
            let c = s.skip_space();
            s.pos += 1;
            if c == b',' {
                continue;
            }
            if c == b']' && ii >= 2 {
                break;
            }
            return Err(SQLITE_ERROR);
        }
        if s.skip_space() == b',' {
            s.pos += 1;
            continue;
        }
        break;
    }
    let ok = s.skip_space() == b']'
        && s.n_vertex >= 4
        && s.n_vertex < 16_777_216
        && s.a[0] == s.a[s.n_vertex * 2 - 2]
        && s.a[1] == s.a[s.n_vertex * 2 - 1]
        && {
            s.pos += 1;
            s.skip_space() == 0
        };
    if !ok {
        return Err(SQLITE_ERROR);
    }
    // Remove the redundant vertex at the end
    s.n_vertex -= 1;
    let out_bytes = s
        .n_vertex
        .checked_mul(2 * std::mem::size_of::<f32>())
        .and_then(|b| b.checked_add(4))
        .ok_or(SQLITE_NOMEM)?;
    let _out_guard = sqliters_types::membudget::charge(out_bytes, sqliters_types::membudget::Kind::Heap)
        .map_err(|_| SQLITE_NOMEM)?;
    s.a.truncate(s.n_vertex * 2);
    Ok(GeoPoly { a: s.a })
}

/// `geopolyFuncParam`: interpret a function parameter as a polygon, either in the binary format
/// or JSON text. `Err(rc)` is what C leaves in `*pRc` (the functions ignore it).
fn func_param(v: Param<'_>) -> std::result::Result<GeoPoly, i32> {
    match v {
        // 4+6*sizeof(GeoCoord)
        Param::Blob(a) if a.len() >= 28 => {
            let n_vertex = ((a[1] as usize) << 16) + ((a[2] as usize) << 8) + a[3] as usize;
            if (a[0] == 0 || a[0] == 1) && n_vertex * 2 * 4 + 4 == a.len() {
                let mut out = Vec::with_capacity(n_vertex * 2);
                for chunk in a[4..].chunks_exact(4) {
                    let b = [chunk[0], chunk[1], chunk[2], chunk[3]];
                    // a[0]==0: big-endian (geopolySwab32), a[0]==1: the host's byte order
                    out.push(if a[0] == 1 { f32::from_le_bytes(b) } else { f32::from_be_bytes(b) });
                }
                Ok(GeoPoly { a: out })
            } else {
                Err(SQLITE_ERROR)
            }
        }
        Param::Text(z) => parse_json(z),
        _ => Err(SQLITE_ERROR),
    }
}

/// `geopolyBBox` with `pPoly != 0`: the bounding box `[mnX, mxX, mnY, mxY]` of a polygon
/// (`aCoord`). `Err(rc)` when the argument is not a polygon (C zeroes `aCoord`).
fn bbox_of(v: Param<'_>) -> std::result::Result<[f32; 4], i32> {
    let p = func_param(v)?;
    let mut mn_x = p.x(0);
    let mut mx_x = mn_x;
    let mut mn_y = p.y(0);
    let mut mx_y = mn_y;
    for ii in 1..p.n() {
        let r = f64::from(p.x(ii));
        if r < f64::from(mn_x) {
            mn_x = r as f32;
        } else if r > f64::from(mx_x) {
            mx_x = r as f32;
        }
        let r = f64::from(p.y(ii));
        if r < f64::from(mn_y) {
            mn_y = r as f32;
        } else if r > f64::from(mx_y) {
            mx_y = r as f32;
        }
    }
    Ok([mn_x, mx_x, mn_y, mx_y])
}

/// `geopolyBBox` with `aCoord == 0`, or `pPoly == 0 && aCoord != 0` (the `geopolyBboxFill`
/// path): the polygon of a bounding box.
fn bbox_poly(c: [f32; 4]) -> GeoPoly {
    let [mn_x, mx_x, mn_y, mx_y] = c;
    GeoPoly { a: vec![mn_x, mn_y, mx_x, mn_y, mx_x, mx_y, mn_x, mx_y] }
}

/// `geopolyArea`: the area enclosed by the polygon (negative for a clockwise one).
fn area(p: &GeoPoly) -> f64 {
    let mut r_area = 0.0f64;
    let mut ii = 0;
    while ii + 1 < p.n() {
        r_area += (f64::from(p.x(ii)) - f64::from(p.x(ii + 1))) * (f64::from(p.y(ii)) + f64::from(p.y(ii + 1))) * 0.5;
        ii += 1;
    }
    r_area += (f64::from(p.x(ii)) - f64::from(p.x(0))) * (f64::from(p.y(ii)) + f64::from(p.y(0))) * 0.5;
    r_area
}

/// Exact `GEOPOLY_PI` literal from `sqlite/ext/rtree/geopoly.c:567`.
#[allow(clippy::approx_constant)]
const GEOPOLY_PI: f64 = 3.141_592_653_589_793_238_5;

/// `geopolySine`: fast approximation for sine(X) for X between -0.5*pi and 2*pi
fn sine(mut r: f64) -> f64 {
    if r >= 1.5 * GEOPOLY_PI {
        r -= 2.0 * GEOPOLY_PI;
    }
    if r >= 0.5 * GEOPOLY_PI {
        -sine(r - GEOPOLY_PI)
    } else {
        let r2 = r * r;
        let r3 = r2 * r;
        let r5 = r3 * r2;
        0.9996949 * r - 0.1656700 * r3 + 0.0075134 * r5
    }
}

/// `pointBeneathLine`: is point (x0,y0) beneath line segment (x1,y1)->(x2,y2): 2 on the
/// segment, 1 beneath it, 0 otherwise.
fn point_beneath_line(x0: f64, y0: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> i32 {
    if x0 == x1 && y0 == y1 {
        return 2;
    }
    if x1 < x2 {
        if x0 <= x1 || x0 > x2 {
            return 0;
        }
    } else if x1 > x2 {
        if x0 <= x2 || x0 > x1 {
            return 0;
        }
    } else {
        // Vertical line segment
        if x0 != x1 {
            return 0;
        }
        if y0 < y1 && y0 < y2 {
            return 0;
        }
        if y0 > y1 && y0 > y2 {
            return 0;
        }
        return 2;
    }
    let y = y1 + (y2 - y1) * (x0 - x1) / (x2 - x1);
    if y0 == y {
        return 2;
    }
    if y0 < y {
        return 1;
    }
    0
}

// ---------------------------------------------------------------------------------------------
// geopolyOverlap
// ---------------------------------------------------------------------------------------------

/// `struct GeoEvent`
struct GeoEvent {
    x: f64,
    /// 0 for ADD, 1 for REMOVE
    e_type: i32,
    seg: usize,
    next: Option<usize>,
}

/// `struct GeoSegment`
struct GeoSegment {
    c: f64,
    b: f64,
    y: f64,
    y0: f32,
    /// Final x and y coordinates (`geopoly.c:905`, trunk `5bd24af`).
    x1: f32,
    y1: f32,
    /// 1 for p1, 2 for p2
    side: u8,
    next: Option<usize>,
}

struct GeoOverlap {
    events: Vec<GeoEvent>,
    segs: Vec<GeoSegment>,
}

impl GeoOverlap {
    /// `geopolyAddOneSegment`
    fn add_one_segment(&mut self, mut x0: f32, mut y0: f32, mut x1: f32, mut y1: f32, side: u8) {
        if x0 == x1 {
            return; // Ignore vertical segments
        }
        if x0 > x1 {
            std::mem::swap(&mut x0, &mut x1);
            std::mem::swap(&mut y0, &mut y1);
        }
        let c = (f64::from(y1) - f64::from(y0)) / (f64::from(x1) - f64::from(x0));
        let seg = self.segs.len();
        self.segs.push(GeoSegment {
            c,
            b: f64::from(y1) - f64::from(x1) * c,
            y: 0.0,
            y0,
            x1,
            y1,
            side,
            next: None,
        });
        self.events.push(GeoEvent { x: f64::from(x0), e_type: 0, seg, next: None });
        self.events.push(GeoEvent { x: f64::from(x1), e_type: 1, seg, next: None });
    }

    /// `geopolyAddSegments`
    fn add_segments(&mut self, p: &GeoPoly, side: u8) {
        let n = p.n();
        for i in 0..n - 1 {
            self.add_one_segment(p.x(i), p.y(i), p.x(i + 1), p.y(i + 1), side);
        }
        self.add_one_segment(p.x(n - 1), p.y(n - 1), p.a[0], p.a[1], side);
    }

    /// `geopolyEventMerge`: merge two lists of sorted events by X coordinate
    fn event_merge(&mut self, mut left: Option<usize>, mut right: Option<usize>) -> Option<usize> {
        let mut head: Option<usize> = None;
        let mut last: Option<usize> = None;
        let link = |ev: &mut Vec<GeoEvent>, head: &mut Option<usize>, last: &mut Option<usize>, n: usize| {
            match *last {
                None => *head = Some(n),
                Some(l) => ev[l].next = Some(n),
            }
            *last = Some(n);
        };
        while let (Some(r), Some(l)) = (right, left) {
            if self.events[r].x <= self.events[l].x {
                link(&mut self.events, &mut head, &mut last, r);
                right = self.events[r].next;
            } else {
                link(&mut self.events, &mut head, &mut last, l);
                left = self.events[l].next;
            }
        }
        let rest = if right.is_some() { right } else { left };
        match last {
            None => head = rest,
            Some(l) => self.events[l].next = rest,
        }
        head
    }

    /// `geopolySortEventsByX`
    fn sort_events_by_x(&mut self) -> Option<usize> {
        let mut mx = 0usize;
        let mut a: [Option<usize>; 50] = [None; 50];
        for i in 0..self.events.len() {
            let mut p = Some(i);
            self.events[i].next = None;
            let mut j = 0;
            while j < mx && a[j].is_some() {
                p = self.event_merge(a[j], p);
                a[j] = None;
                j += 1;
            }
            a[j] = p;
            if j >= mx {
                mx = j + 1;
            }
        }
        let mut p = None;
        for slot in a.iter().take(mx) {
            p = self.event_merge(*slot, p);
        }
        p
    }

    /// `geopolySegmentMerge`: merge two lists of sorted segments by Y, and then by C
    fn segment_merge(&mut self, mut left: Option<usize>, mut right: Option<usize>) -> Option<usize> {
        let mut head: Option<usize> = None;
        let mut last: Option<usize> = None;
        let link = |sg: &mut Vec<GeoSegment>, head: &mut Option<usize>, last: &mut Option<usize>, n: usize| {
            match *last {
                None => *head = Some(n),
                Some(l) => sg[l].next = Some(n),
            }
            *last = Some(n);
        };
        while let (Some(r), Some(l)) = (right, left) {
            let mut d = self.segs[r].y - self.segs[l].y;
            if d == 0.0 {
                d = self.segs[r].c - self.segs[l].c;
            }
            if d < 0.0 {
                link(&mut self.segs, &mut head, &mut last, r);
                right = self.segs[r].next;
            } else {
                link(&mut self.segs, &mut head, &mut last, l);
                left = self.segs[l].next;
            }
        }
        let rest = if right.is_some() { right } else { left };
        match last {
            None => head = rest,
            Some(l) => self.segs[l].next = rest,
        }
        head
    }

    /// `geopolySortSegmentsByYAndC`: sort a list of segments in order of increasing Y and, in
    /// the event of a tie, increasing C (slope)
    fn sort_segments_by_y_and_c(&mut self, mut list: Option<usize>) -> Option<usize> {
        let mut mx = 0usize;
        let mut a: [Option<usize>; 50] = [None; 50];
        while let Some(n) = list {
            let mut p = Some(n);
            list = self.segs[n].next;
            self.segs[n].next = None;
            let mut i = 0;
            while i < mx && a[i].is_some() {
                p = self.segment_merge(a[i], p);
                a[i] = None;
                i += 1;
            }
            a[i] = p;
            if i >= mx {
                mx = i + 1;
            }
        }
        let mut p = None;
        for slot in a.iter().take(mx) {
            p = self.segment_merge(*slot, p);
        }
        p
    }
}

/// `geopolyOverlap`: determine the overlap between two polygons: 0 disjoint, 1 overlap, 2 p1 is
/// contained in p2, 3 p2 is contained in p1, 4 the same polygon.
fn overlap(p1: &GeoPoly, p2: &GeoPoly) -> i32 {
    let mut o = GeoOverlap { events: Vec::new(), segs: Vec::new() };
    o.add_segments(p1, 1);
    o.add_segments(p2, 2);
    let mut this_event = o.sort_events_by_x();
    let mut need_sort = false;
    let mut active: Option<usize> = None;
    let mut r_x = match this_event {
        Some(e) if o.events[e].x == 0.0 => -1.0,
        _ => 0.0,
    };
    let mut a_overlap = [false; 4];
    while let Some(ev) = this_event {
        if o.events[ev].x != r_x {
            let mut prev: Option<usize> = None;
            let mut i_mask = 0usize;
            r_x = o.events[ev].x;
            if need_sort {
                active = o.sort_segments_by_y_and_c(active);
                need_sort = false;
            }
            let mut seg = active;
            while let Some(s) = seg {
                if let Some(pv) = prev
                    && o.segs[pv].y != o.segs[s].y
                {
                    a_overlap[i_mask] = true;
                }
                i_mask ^= usize::from(o.segs[s].side);
                prev = Some(s);
                seg = o.segs[s].next;
            }
            prev = None;
            // (iMask is not reset between the two loops, as in C)
            let mut seg = active;
            while let Some(s) = seg {
                // geopoly.c:1130-1136 (trunk 5bd24af): use exact right endpoint y
                // to avoid floating-point rounding making meeting edges appear to cross.
                let y = if r_x == f64::from(o.segs[s].x1) {
                    f64::from(o.segs[s].y1)
                } else {
                    o.segs[s].c * r_x + o.segs[s].b
                };
                o.segs[s].y = y;
                if let Some(pv) = prev {
                    if o.segs[pv].y > o.segs[s].y && o.segs[pv].side != o.segs[s].side {
                        return 1;
                    } else if o.segs[pv].y != o.segs[s].y {
                        a_overlap[i_mask] = true;
                    }
                }
                i_mask ^= usize::from(o.segs[s].side);
                prev = Some(s);
                seg = o.segs[s].next;
            }
        }
        if o.events[ev].e_type == 0 {
            // Add a segment
            let s = o.events[ev].seg;
            o.segs[s].y = f64::from(o.segs[s].y0);
            o.segs[s].next = active;
            active = Some(s);
            need_sort = true;
        } else {
            // Remove a segment
            let target = o.events[ev].seg;
            if active == Some(target) {
                active = o.segs[target].next;
            } else {
                let mut seg = active;
                while let Some(s) = seg {
                    if o.segs[s].next == Some(target) {
                        o.segs[s].next = o.segs[target].next;
                        break;
                    }
                    seg = o.segs[s].next;
                }
            }
        }
        this_event = o.events[ev].next;
    }
    if !a_overlap[3] {
        0
    } else if a_overlap[1] && !a_overlap[2] {
        3
    } else if !a_overlap[1] && a_overlap[2] {
        2
    } else if !a_overlap[1] && !a_overlap[2] {
        4
    } else {
        1
    }
}

// ---------------------------------------------------------------------------------------------
// SQL functions
// ---------------------------------------------------------------------------------------------

/// `aFunc[]` of `sqlite3_geopoly_init`: (name, nArg, bPure). The functions are registered
/// `SQLITE_UTF8|SQLITE_DETERMINISTIC|SQLITE_INNOCUOUS` (pure) or `SQLITE_UTF8|SQLITE_DIRECTONLY`.
pub const GEOPOLY_FUNCS: [(&str, i32, bool); 12] = [
    ("geopoly_area", 1, true),
    ("geopoly_blob", 1, true),
    ("geopoly_json", 1, true),
    ("geopoly_svg", -1, true),
    ("geopoly_within", 2, true),
    ("geopoly_contains_point", 3, true),
    ("geopoly_overlap", 2, true),
    ("geopoly_debug", 1, false),
    ("geopoly_bbox", 1, true),
    ("geopoly_xform", 7, true),
    ("geopoly_regular", 4, true),
    ("geopoly_ccw", 1, true),
];

fn null() -> RuntimeValue {
    RuntimeValue::plain(Value::Null)
}

fn blob_result(p: &GeoPoly) -> RuntimeValue {
    RuntimeValue::plain(Value::Blob(p.blob()))
}

fn int_result(i: i32) -> RuntimeValue {
    RuntimeValue::plain(Value::Integer(i64::from(i)))
}

/// The polygon of argument `i` (`geopolyFuncParam`, `geopoly.c:314-353`, trunk `7c44f5b`):
/// returns `Ok(None)` when the argument is not a valid polygon, or `Err(NoMem)` on OOM.
fn arg_poly(args: &[RuntimeValue], i: usize) -> Result<Option<GeoPoly>> {
    match func_param(Param::of_runtime(&args[i])) {
        Ok(p) => Ok(Some(p)),
        Err(rc) if rc == SQLITE_NOMEM => Err(SqliteError::new(ErrorCode::NoMem, "out of memory")),
        Err(_) => Ok(None),
    }
}

/// `geopolyOverlapFunc` / `geopolyWithinFunc`
fn overlap_func(args: &[RuntimeValue], within: bool) -> Result<RuntimeValue> {
    let p1 = arg_poly(args, 0)?;
    let p2 = arg_poly(args, 1)?;
    Ok(match (p1, p2) {
        (Some(p1), Some(p2)) => {
            let x = overlap(&p1, &p2);
            int_result(if within {
                match x {
                    2 => 1,
                    4 => 2,
                    _ => 0,
                }
            } else {
                x
            })
        }
        _ => null(),
    })
}

/// `sqlite3_value_text(pVal)` of an argument (`None` for NULL)
fn value_text(v: &RuntimeValue) -> Option<Vec<u8>> {
    match &v.value {
        Value::Null => None,
        Value::Text(s) => Some(v.raw_utf8_text().map_or_else(|| s.as_bytes().to_vec(), <[u8]>::to_vec)),
        Value::RawText(b) | Value::Blob(b) => Some(b.clone()),
        other => Some(other.to_text_lossy().into_bytes()),
    }
}

/// Calls the SQL function `name` of [`GEOPOLY_FUNCS`].
pub fn call_function(name: &str, args: &[RuntimeValue], printf: Printf<'_>) -> Result<RuntimeValue> {
    Ok(match name {
        // geopolyBlobFunc
        "geopoly_blob" => arg_poly(args, 0)?.map_or_else(null, |p| blob_result(&p)),
        // geopolyJsonFunc: "[%!0.17g,%!0.17g],"
        "geopoly_json" => match arg_poly(args, 0)? {
            None => null(),
            Some(p) => {
                let mut x = b"[".to_vec();
                for i in 0..p.n() {
                    x.push(b'[');
                    x.extend(printf(b"%!0.17g", f64::from(p.x(i))));
                    x.push(b',');
                    x.extend(printf(b"%!0.17g", f64::from(p.y(i))));
                    x.extend_from_slice(b"],");
                }
                x.push(b'[');
                x.extend(printf(b"%!0.17g", f64::from(p.x(0))));
                x.push(b',');
                x.extend(printf(b"%!0.17g", f64::from(p.y(0))));
                x.extend_from_slice(b"]]");
                RuntimeValue::from_utf8_text(x)
            }
        },
        // geopolySvgFunc
        "geopoly_svg" => {
            if args.is_empty() {
                return Ok(null());
            }
            match arg_poly(args, 0)? {
                None => null(),
                Some(p) => {
                    let mut x = b"<polyline points=".to_vec();
                    let mut c_sep = b'\'';
                    for i in 0..p.n() {
                        x.push(c_sep);
                        x.extend(printf(b"%g", f64::from(p.x(i))));
                        x.push(b',');
                        x.extend(printf(b"%g", f64::from(p.y(i))));
                        c_sep = b' ';
                    }
                    x.push(b' ');
                    x.extend(printf(b"%g", f64::from(p.x(0))));
                    x.push(b',');
                    x.extend(printf(b"%g", f64::from(p.y(0))));
                    x.push(b'\'');
                    for a in &args[1..] {
                        if let Some(z) = value_text(a) {
                            // "z && z[0]", the text of a C string stops at a NUL
                            let z = &z[..z.iter().position(|&c| c == 0).unwrap_or(z.len())];
                            if !z.is_empty() {
                                x.push(b' ');
                                x.extend_from_slice(z);
                            }
                        }
                    }
                    x.extend_from_slice(b"></polyline>");
                    RuntimeValue::from_utf8_text(x)
                }
            }
        }
        // geopolyXformFunc
        "geopoly_xform" => {
            let p = arg_poly(args, 0)?;
            let [a, b, c, d, e, f] = [1, 2, 3, 4, 5, 6].map(|i| args[i].value.to_real_lossy());
            match p {
                None => null(),
                Some(mut p) => {
                    for ii in 0..p.n() {
                        let x0 = f64::from(p.x(ii));
                        let y0 = f64::from(p.y(ii));
                        p.a[ii * 2] = (a * x0 + b * y0 + e) as f32;
                        p.a[ii * 2 + 1] = (c * x0 + d * y0 + f) as f32;
                    }
                    blob_result(&p)
                }
            }
        }
        // geopolyAreaFunc
        "geopoly_area" => arg_poly(args, 0)?.map_or_else(null, |p| RuntimeValue::plain(Value::real(area(&p)))),
        // geopolyCcwFunc
        "geopoly_ccw" => match arg_poly(args, 0)? {
            None => null(),
            Some(mut p) => {
                if area(&p) < 0.0 {
                    let (mut ii, mut jj) = (1usize, p.n() - 1);
                    while ii < jj {
                        p.a.swap(ii * 2, jj * 2);
                        p.a.swap(ii * 2 + 1, jj * 2 + 1);
                        ii += 1;
                        jj -= 1;
                    }
                }
                blob_result(&p)
            }
        },
        // geopolyRegularFunc
        "geopoly_regular" => {
            let x = args[0].value.to_real_lossy();
            let y = args[1].value.to_real_lossy();
            let r = args[2].value.to_real_lossy();
            let mut n = args[3].value.to_integer_lossy();
            if n < 3 || r <= 0.0 || r >= 1e300 {
                return Ok(null());
            }
            if n > 1000 {
                n = 1000;
            }
            let mut a = Vec::with_capacity(2 * n as usize);
            for i in 0..n {
                let r_angle = 2.0 * GEOPOLY_PI * (i as f64) / (n as f64);
                a.push((x - r * sine(r_angle - 0.5 * GEOPOLY_PI)) as f32);
                a.push((y + r * sine(r_angle)) as f32);
            }
            blob_result(&GeoPoly { a })
        }
        // geopolyBBoxFunc
        "geopoly_bbox" => match bbox_of(Param::of_runtime(&args[0])) {
            Ok(c) => blob_result(&bbox_poly(c)),
            Err(rc) if rc == SQLITE_NOMEM => {
                return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
            }
            Err(_) => null(),
        },
        // geopolyContainsPointFunc
        "geopoly_contains_point" => {
            let p1 = arg_poly(args, 0)?;
            let x0 = args[1].value.to_real_lossy();
            let y0 = args[2].value.to_real_lossy();
            let Some(p1) = p1 else { return Ok(null()) };
            let mut v = 0;
            let mut cnt = 0;
            let mut ii = 0;
            while ii + 1 < p1.n() {
                v = point_beneath_line(
                    x0,
                    y0,
                    f64::from(p1.x(ii)),
                    f64::from(p1.y(ii)),
                    f64::from(p1.x(ii + 1)),
                    f64::from(p1.y(ii + 1)),
                );
                if v == 2 {
                    break;
                }
                cnt += v;
                ii += 1;
            }
            if v != 2 {
                v = point_beneath_line(x0, y0, f64::from(p1.x(ii)), f64::from(p1.y(ii)), f64::from(p1.x(0)), f64::from(p1.y(0)));
            }
            if v == 2 {
                int_result(1)
            } else if ((v + cnt) & 1) == 0 {
                int_result(0)
            } else {
                int_result(2)
            }
        }
        "geopoly_within" => overlap_func(args, true)?,
        "geopoly_overlap" => overlap_func(args, false)?,
        // geopolyDebugFunc: no result
        _ => null(),
    })
}

/// `GeoBBox`, the state of the `geopoly_group_bbox()` aggregate.
#[derive(Debug, Default)]
pub struct GeoBBox {
    /// `isInit`
    init: bool,
    a: [f32; 4],
}

impl GeoBBox {
    /// `geopolyBBoxStep`: polygons that are not valid are ignored
    pub fn step(&mut self, arg: &RuntimeValue) {
        let Ok(a) = bbox_of(Param::of_runtime(arg)) else { return };
        if !self.init {
            self.init = true;
            self.a = a;
        } else {
            if a[0] < self.a[0] {
                self.a[0] = a[0];
            }
            if a[1] > self.a[1] {
                self.a[1] = a[1];
            }
            if a[2] < self.a[2] {
                self.a[2] = a[2];
            }
            if a[3] > self.a[3] {
                self.a[3] = a[3];
            }
        }
    }

    /// `geopolyBBoxFinal`: NULL when no polygon was stepped
    pub fn finish(&self) -> RuntimeValue {
        if self.init { blob_result(&bbox_poly(self.a)) } else { null() }
    }
}

// ---------------------------------------------------------------------------------------------
// The virtual table
// ---------------------------------------------------------------------------------------------

/// The `geopoly` virtual table module (`geopolyModule`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GeopolyModule;

impl VirtualTableModule for GeopolyModule {
    fn name(&self) -> &str {
        "geopoly"
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::Innocuous
    }

    fn is_eponymous(&self) -> bool {
        false
    }

    /// `rtreeShadowName`
    fn shadow_table_suffixes(&self) -> &[&str] {
        &["node", "rowid", "parent"]
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        RTreeTable::init_geopoly(ctx, args, true).map(|t| Box::new(t) as Box<dyn VirtualTable>)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        RTreeTable::init_geopoly(ctx, args, false).map(|t| Box::new(t) as Box<dyn VirtualTable>)
    }
}

impl RTreeTable {
    /// `geopolyInit`: xCreate and xConnect
    pub(super) fn init_geopoly(ctx: &mut dyn VTabHostContext, args: &[String], is_create: bool) -> Result<Self> {
        // argc>=RTREE_MAX_AUX_COLUMN+4 (argv[0..3] are the module, database and table names)
        if args.len() + 3 >= RTREE_MAX_AUX_COLUMN + 4 {
            return Err(SqliteError::new(ErrorCode::Error, "Too many columns for a geopoly table"));
        }
        ctx.set_vtab_config(VTabConfigOption::ConstraintSupport)?;
        ctx.set_vtab_config(VTabConfigOption::Innocuous)?;
        let db_name = ctx.db_name().to_owned();
        let table_name = ctx.table_name().to_owned();

        // "CREATE TABLE x(_shape" + ",%s" per column; the _shape column is always not-null
        let mut declare_sql = String::from("CREATE TABLE x(_shape");
        let mut col_names = vec!["_shape".to_owned()];
        let mut n_aux = 1;
        for arg in args {
            n_aux += 1;
            let _ = write!(declare_sql, ",{arg}");
            col_names.push(dequote_ident(rtree_token_prefix(arg.trim_start())));
        }
        declare_sql.push_str(");");
        ctx.declare_vtab(&declare_sql)?;
        Self::init_tail(ctx, is_create, db_name, table_name, false, 2, 4, n_aux, col_names, true)
    }

    /// `geopolyBestIndex`
    pub(super) fn geopoly_best_index(&self, info: &mut VTabIndexInfo) {
        let mut i_rowid_term: Option<usize> = None;
        let mut i_func_term: Option<usize> = None;
        let mut idx_num = 0;
        for (ii, p) in info.constraints.iter().enumerate() {
            if !p.usable {
                continue;
            }
            if p.i_column < 0 && p.op == VTabConstraintOp::Eq {
                i_rowid_term = Some(ii);
                break;
            }
            if p.i_column == 0
                && let VTabConstraintOp::Function(op) = p.op
                && op >= SQLITE_INDEX_CONSTRAINT_FUNCTION
            {
                // op==FUNCTION for geopoly_overlap(), FUNCTION+1 for geopoly_within()
                i_func_term = Some(ii);
                idx_num = i32::from(op - SQLITE_INDEX_CONSTRAINT_FUNCTION) + 2;
            }
        }
        if let Some(t) = i_rowid_term {
            info.idx_num = 1;
            info.idx_str = Some("rowid".to_owned());
            info.constraint_usage[t].argv_index = 1;
            info.constraint_usage[t].omit = true;
            info.estimated_cost = 30.0;
            info.estimated_rows = 1;
            info.idx_flags = 1; // SQLITE_INDEX_SCAN_UNIQUE
            return;
        }
        if let Some(t) = i_func_term {
            info.idx_num = idx_num;
            info.idx_str = Some("rtree".to_owned());
            info.constraint_usage[t].argv_index = 1;
            info.constraint_usage[t].omit = false;
            info.estimated_cost = 300.0;
            info.estimated_rows = 10;
            return;
        }
        info.idx_num = 4;
        info.idx_str = Some("fullscan".to_owned());
        info.estimated_cost = 3_000_000.0;
        info.estimated_rows = 100_000;
    }
}

impl Rtree {
    /// The normal case of `geopolyFilter` (idxNum 2, 3 or 4), positioned on the first row.
    pub(super) fn geopoly_search_start(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        cur: &mut RtreeSearch,
        idx_num: i32,
        argv: &[Value],
    ) -> Result<()> {
        let root = self.node_acquire(ctx, 1, NIL)?;
        if idx_num <= 3 {
            let bbox = match bbox_of(Param::of_value(argv.first().unwrap_or(&Value::Null))) {
                Ok(b) => b,
                Err(rc) => {
                    self.search_node_release(root);
                    // geopoly.c:1430 (trunk 7c44f5b): for invalid argv[0],
                    // geopoly_overlap() and geopoly_within() are NULL for every row.
                    if rc == SQLITE_ERROR {
                        return Ok(());
                    }
                    return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
                }
            };
            // (op, iCoord, bbox index): an overlap query (2) or a within query (3). 'B' is
            // RTREE_LE and 'D' is RTREE_GE.
            let terms: [(u8, usize, usize); 4] = if idx_num == 2 {
                [(RTREE_LE, 0, 1), (RTREE_GE, 1, 0), (RTREE_LE, 2, 3), (RTREE_GE, 3, 2)]
            } else {
                [(RTREE_GE, 0, 0), (RTREE_LE, 1, 1), (RTREE_GE, 2, 2), (RTREE_LE, 3, 3)]
            };
            for (op, i_coord, b) in terms {
                cur.a_constraint.push(RtreeSearchConstraint::Coordinate(RtreeConstraint {
                    i_coord,
                    op,
                    r_value: f64::from(bbox[b]),
                }));
            }
        }
        let lvl = (self.depth + 1) as u8;
        cur.max_level = lvl;
        let loc = self.search_point_new(cur, 0.0, lvl);
        debug_assert!(matches!(loc, PointLoc::SPoint));
        cur.s_point.id = 1;
        cur.s_point.i_cell = 0;
        cur.s_point.e_within = RTreeWithin::Partly;
        cur.a_node[0] = root;
        self.step_to_leaf(ctx, cur)
    }

    /// `geopolyUpdate`. `old` is `aData[0]`, `new_rowid` is `aData[1]`; `values` are
    /// `aData[2..]` when `nData > 1`.
    pub(super) fn geopoly_update(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        old: &Value,
        new_rowid: &Value,
        values: Option<&[Value]>,
    ) -> Result<Option<i64>> {
        let mut cell = RtreeCell::zero();
        let mut rc: Result<()> = Ok(());
        let old_rowid_valid = !old.is_null();
        let old_rowid = if old_rowid_valid { value_to_i64(old) } else { 0 };
        let n_data_gt1 = values.is_some();
        let new_rowid_valid = n_data_gt1 && !new_rowid.is_null();
        let new_rowid_v = if new_rowid_valid { value_to_i64(new_rowid) } else { 0 };
        cell.rowid = new_rowid_v;

        // pShape: the new _shape value (aData[2]), or the current one read from %_rowid
        let mut shape: Option<Value> = None;
        let mut shape_nochange = false;
        if let Some(vals) = values {
            shape_nochange = ctx.vtab_nochange(0);
            shape = Some(vals.first().cloned().unwrap_or(Value::Null));
            if old_rowid_valid && old_rowid != new_rowid_v && shape_nochange {
                // The rowid changes but _shape does not. aData[2] holds no value in this
                // case, so read the current _shape from the %_rowid table.
                // geopoly.c:1659-1672: prepare zReadAuxSql, bind, step once, finalize
                let row = self.read_aux_row(ctx, old_rowid)?;
                if let Some(row) = row {
                    shape = Some(row.get(2).cloned().unwrap_or(Value::Null));
                    shape_nochange = false;
                }
            }
        }

        let mut coord_change = false;
        if let Some(pshape) = shape.as_ref()
            && (!old_rowid_valid || !shape_nochange || old_rowid != new_rowid_v)
        {
            match bbox_of(Param::of_value(pshape)) {
                Ok(b) => {
                    for (i, v) in b.iter().enumerate() {
                        cell.c[i] = v.to_bits();
                    }
                }
                Err(rc_code) => {
                    return Err(if rc_code == SQLITE_ERROR {
                        SqliteError::new(ErrorCode::Error, "_shape does not contain a valid polygon")
                    } else {
                        SqliteError::new(ErrorCode::NoMem, "out of memory")
                    });
                }
            }
            coord_change = true;

            // If a rowid value was supplied, check if it is already present in the table. If
            // so, the constraint has failed.
            if new_rowid_valid && (!old_rowid_valid || old_rowid != cell.rowid) {
                let exists = self.stmt_ok(2) && self.stmt_read_int(ctx, 2, cell.rowid)?.is_some();
                if exists {
                    if ctx.vtab_on_conflict() == VTabConflictMode::Replace {
                        rc = self.rtree_delete_rowid(ctx, cell.rowid);
                    } else {
                        return Err(self.constraint_error(0));
                    }
                }
            }
        }

        // If aData[0] is not an SQL NULL value, it is the rowid of a record to delete from the
        // r-tree table.
        if rc.is_ok() && (!n_data_gt1 || (coord_change && old_rowid_valid)) {
            rc = self.rtree_delete_rowid(ctx, old_rowid);
        }

        // If the aData[] array contains more than one element, elements
        // (aData[2]..aData[argc-1]) contain a new record to insert into the r-tree structure.
        let mut out = None;
        if rc.is_ok() && n_data_gt1 && coord_change {
            if !new_rowid_valid {
                match self.rtree_new_rowid(ctx) {
                    Ok(r) => cell.rowid = r,
                    Err(e) => rc = Err(e),
                }
            }
            out = Some(cell.rowid);
            if rc.is_ok() {
                match self.choose_leaf(ctx, &cell, 0) {
                    Ok(leaf) => {
                        rc = self.rtree_insert_cell(ctx, leaf, &cell, 0);
                        let rc2 = self.node_release(ctx, leaf);
                        if rc.is_ok() {
                            rc = rc2;
                        }
                    }
                    Err(e) => rc = Err(e),
                }
            }
        }

        // Change the data
        if rc.is_ok()
            && let Some(vals) = values
        {
            let mut params = Vec::with_capacity(self.n_aux + 1);
            params.push(Value::Integer(cell.rowid));
            let mut n_change = 0;
            if shape_nochange {
                params.push(Value::Null);
            } else {
                let pshape = shape.as_ref().unwrap_or(&Value::Null);
                // a TEXT _shape is stored as the BLOB form of the polygon
                let bound = match pshape {
                    Value::Text(_) | Value::RawText(_) => match func_param(Param::of_value(pshape)) {
                        Ok(p) => Value::Blob(p.blob()),
                        Err(_) => pshape.clone(),
                    },
                    other => other.clone(),
                };
                params.push(bound);
                n_change = 1;
            }
            for jj in 1..vals.len() {
                n_change += 1;
                params.push(vals[jj].clone());
            }
            if n_change != 0 {
                sqliters_types::dtrace!("TR|rt|w|tbl=aux k={}", cell.rowid);
                rc = ctx.execute_sql_counted(&self.write_aux_sql, &params).map(|_| ());
            }
        }
        rc.map(|()| out)
    }
}

/// `geopolyFindFunction`: `geopoly_overlap()` and `geopoly_within()` are overloaded functions
/// suitable for use in xBestIndex.
pub(super) fn find_function(name: &str) -> Option<VTabScalarFunction> {
    if name.eq_ignore_ascii_case("geopoly_overlap") {
        return Some(VTabScalarFunction::new(i32::from(SQLITE_INDEX_CONSTRAINT_FUNCTION), |args| {
            overlap_func(args, false)
        }));
    }
    if name.eq_ignore_ascii_case("geopoly_within") {
        return Some(VTabScalarFunction::new(i32::from(SQLITE_INDEX_CONSTRAINT_FUNCTION) + 1, |args| {
            overlap_func(args, true)
        }));
    }
    None
}
